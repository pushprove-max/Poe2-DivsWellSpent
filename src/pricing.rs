//! Exact wallet feasibility and conversion estimates. Amounts stay in their own currencies, and a
//! conversion is only ever an estimate. The exchange GET is injected and runs off the caller's thread.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use rust_decimal::Decimal;
use serde::Deserialize;

use crate::Selection;
use crate::domain::{self, BuildSnapshot, Price};
use crate::storage::{RecordKind, Store, StorageError};

/// Seconds in one UTC hour.
const HOUR: u64 = 3_600;
/// The exchange page for one cursor. The cursor is the `next_change_id` the last response returned.
const EXCHANGE_BASE: &str = "https://web.poecdn.com/api/currency-exchange/poe2/";

/// Why a price, rate or request was refused. Each failure is returned; none is replaced by a default.
#[derive(Debug, PartialEq, Eq)]
pub enum PricingError {
    /// A count, reserve or price below zero. Names the source or currency.
    NegativeAmount(String),
    /// A checked decimal operation overflowed.
    Overflow,
    /// The cursor is not a plain path segment, so no request is made for it.
    Cursor(String),
    /// No approved app identity, so no request was sent.
    NoPermission,
    /// The transport refused or failed, with its message.
    Transport(String),
    /// The server asked for a pause: a 429 or 503, or a reply whose rate-limit headers show a rule at its
    /// limit or under a restriction (its `status` is then the 2xx). `wait` is the longer of the
    /// `Retry-After` in seconds (an HTTP date is counted from the request's `now`) and the rule's wait,
    /// or `None` when neither was sent. Nothing is retried.
    Throttled { status: u16, wait: Option<u64> },
    /// The exchange body is not the expected JSON.
    Parse(String),
    /// The local store refused a read or a write, with its message.
    Storage(String),
    /// The hour is not on an hour boundary, or is not completed at the given time.
    NotCompletedHour(u64),
    /// The response returned the cursor that was sent, so it did not advance.
    RepeatedCursor,
    /// No market in the league pairs both currencies.
    NoMarket { league: String, from: String, to: String },
    /// A currency has no traded volume in the market.
    MissingVolume(String),
    /// A currency's traded volume is zero or below.
    NotPositive(String),
}

impl fmt::Display for PricingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NegativeAmount(name) => write!(f, "{name} is negative"),
            Self::Overflow => write!(f, "a decimal amount overflowed"),
            Self::Cursor(cursor) => write!(f, "cursor {cursor:?} is not a plain path segment; nothing was sent"),
            Self::NoPermission => write!(f, "no approved app identity; nothing was sent"),
            Self::Transport(message) => write!(f, "transport failed: {message}"),
            Self::Throttled { status, wait: Some(seconds) } => write!(
                f,
                "HTTP {status}: wait {seconds} seconds before the next request; nothing was retried"
            ),
            Self::Throttled { status, wait: None } => {
                write!(f, "HTTP {status}: no Retry-After was given; nothing was retried")
            }
            Self::Parse(message) => write!(f, "exchange body is not valid: {message}"),
            Self::Storage(message) => write!(f, "the local store failed: {message}"),
            Self::NotCompletedHour(hour) => write!(f, "hour {hour} is not a completed UTC hour"),
            Self::RepeatedCursor => write!(f, "the response did not advance the cursor"),
            Self::NoMarket { league, from, to } => write!(f, "no {league} market pairs {from} with {to}"),
            Self::MissingVolume(currency) => write!(f, "no traded volume for {currency}"),
            Self::NotPositive(currency) => write!(f, "traded volume for {currency} is not positive"),
        }
    }
}

impl From<StorageError> for PricingError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error.to_string())
    }
}

/// One league's named wallet sources and reserves, saved under its selection. Observing a source
/// again replaces its count, so repeated observations never add up.
#[derive(Debug)]
pub struct Wallet {
    key: Selection,
    league: String,
    sources: BTreeMap<String, Price>,
    reserve: BTreeMap<String, Decimal>,
}

impl Wallet {
    /// The wallet of `key`'s league, with the sources saved under `key`; none are saved when nothing
    /// was observed yet. A currency with no reserve keeps none back.
    pub fn open(store: &Store, key: &Selection, reserve: BTreeMap<String, Decimal>) -> Result<Self, PricingError> {
        for (currency, amount) in &reserve {
            check_not_negative(currency, *amount)?;
        }
        let sources: Option<BTreeMap<String, Price>> = store.load_record(RecordKind::WalletSources, key)?;
        Ok(Self {
            key: key.clone(),
            league: key.league.clone(),
            sources: sources.unwrap_or_default(),
            reserve,
        })
    }

    /// Records the verified count of one named source and saves all of the wallet's sources. It
    /// replaces the source's last count. When the save fails, the wallet keeps its last sources.
    /// The counts are not plan edits, so they are not stored with `Store::apply`: that keeps a plan's
    /// undo history, and undoing a plan edit would also revert a wallet count.
    pub fn observe(&mut self, store: &Store, source: &str, count: Price) -> Result<(), PricingError> {
        check_not_negative(source, count.amount)?;
        let mut sources = self.sources.clone();
        sources.insert(source.to_string(), count);
        store.put_record(RecordKind::WalletSources, &self.key, &sources)?;
        self.sources = sources;
        Ok(())
    }

    /// The verified total in `currency`. `None` when no observed source holds that currency.
    fn verified(&self, currency: &str) -> Result<Option<Decimal>, PricingError> {
        let mut total = None;
        for count in self.sources.values().filter(|count| count.currency == currency) {
            total = Some(checked_add(total.unwrap_or(Decimal::ZERO), count.amount)?);
        }
        Ok(total)
    }

    /// What can be spent exactly in `currency`: verified minus reserve, never below zero. `None`
    /// when no observed source holds that currency.
    fn headroom(&self, currency: &str) -> Result<Option<Decimal>, PricingError> {
        let Some(verified) = self.verified(currency)? else {
            return Ok(None);
        };
        let reserve = self.reserve.get(currency).copied().unwrap_or(Decimal::ZERO);
        Ok(Some(checked_sub(verified, reserve)?.max(Decimal::ZERO)))
    }

    /// Every currency that some observed source holds.
    fn currencies(&self) -> BTreeSet<&str> {
        self.sources.values().map(|count| count.currency.as_str()).collect()
    }
}

/// One price in a plan: a free item, a known ask, or a listing whose price is not known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    Free,
    Priced(Price),
    Missing,
}

/// What a plan costs: each listing's ask, and each required new augment once, by name.
#[derive(Debug)]
pub struct Cost {
    pub asks: Vec<Ask>,
    pub new_augments: BTreeMap<String, Ask>,
}

/// Where a rate came from. A manual rate is the player's own and wins over an exchange rate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Basis {
    Manual,
    /// The completed UTC hour `hour` and the exchange page `source` it was read from.
    Exchange { hour: u64, source: String },
}

/// One directed rate in `league`: `per_from` units of `to` buy one unit of `from`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairRate {
    pub league: String,
    pub from: String,
    pub to: String,
    pub per_from: Decimal,
    pub basis: Basis,
}

impl PairRate {
    /// The basis in words, for display: "manual rate", or the completed hour and its source.
    pub fn basis_text(&self) -> String {
        match &self.basis {
            Basis::Manual => "manual rate".to_string(),
            Basis::Exchange { hour, source } => format!("exchange hour {hour}, from {source}"),
        }
    }
}

/// What a plan can cost in the wallet. `Exact` and `Rejected` use verified funds only. `Estimate`
/// is a conversion and is never shown as a quote.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// Nothing is paid: every price is free, or the plan has no prices.
    Free,
    /// Payable from verified funds in their own currency.
    Exact,
    /// Not payable from verified funds alone. `pay` of another observed currency covers the
    /// shortfall at `rate`.
    Estimate { pay: Price, rate: PairRate },
    Unknown(Unknown),
    Rejected(Rejection),
}

/// Why the answer is not known.
#[derive(Clone, Debug, PartialEq)]
pub enum Unknown {
    /// A listing has no known price. It is never counted as zero.
    PriceMissing,
    /// No spend cap covers the plan's currency. `examples` are spendable amounts by currency, not a
    /// verdict.
    NoSpendCap { examples: BTreeMap<String, Decimal> },
    /// No observed source holds this currency, so its count is not known.
    WalletUnobserved(String),
}

/// Why the plan is not payable.
#[derive(Clone, Debug, PartialEq)]
pub enum Rejection {
    /// The spend cap in this currency is below the spend. A conversion cannot lift it.
    CapBinds { currency: String, cap: Decimal, spend: Decimal },
    /// The spendable amount is short by `short`, and no rate covers the shortfall from another
    /// observed currency.
    Shortfall { currency: String, short: Decimal },
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Free => write!(f, "free: nothing to pay"),
            Self::Exact => write!(f, "exact: payable from verified funds"),
            Self::Estimate { pay, rate } => write!(
                f,
                "estimate: about {} {} covers the shortfall at {} {} per {} ({})",
                pay.amount,
                pay.currency,
                rate.per_from,
                rate.to,
                rate.from,
                rate.basis_text()
            ),
            Self::Unknown(Unknown::PriceMissing) => write!(f, "unknown: a price is missing"),
            Self::Unknown(Unknown::NoSpendCap { examples }) => {
                write!(f, "budget unknown: no spend cap for this plan; examples only: {examples:?}")
            }
            Self::Unknown(Unknown::WalletUnobserved(currency)) => {
                write!(f, "unknown: no verified {currency} count")
            }
            Self::Rejected(Rejection::CapBinds { currency, cap, spend }) => {
                write!(f, "rejected: spend {spend} {currency} is over the cap of {cap}")
            }
            Self::Rejected(Rejection::Shortfall { currency, short }) => {
                write!(f, "rejected: {short} {currency} short, and no rate covers it")
            }
        }
    }
}

/// A verdict, and the combat key of the build it was priced for. An evaluation with that same combat
/// key can be repriced by this verdict without running its simulation again.
#[derive(Clone, Debug, PartialEq)]
pub struct Quote {
    pub combat_key: String,
    pub verdict: Verdict,
}

/// What `cost` can be for `build` in `wallet`. `budget` is the spend cap, in one currency. `rates` are
/// directed rates; only the estimate reads them, and only rates for the wallet's league are used.
pub fn quote(
    build: &BuildSnapshot,
    wallet: &Wallet,
    cost: &Cost,
    budget: Option<&Price>,
    rates: &[PairRate],
) -> Result<Quote, PricingError> {
    Ok(Quote {
        combat_key: domain::combat_key(build),
        verdict: verdict(wallet, cost, budget, rates)?,
    })
}

/// The verdict for `cost` in `wallet`. Prices and the wallet decide it; the build does not.
fn verdict(
    wallet: &Wallet,
    cost: &Cost,
    budget: Option<&Price>,
    rates: &[PairRate],
) -> Result<Verdict, PricingError> {
    let mut totals: BTreeMap<String, Decimal> = BTreeMap::new();
    for ask in cost.asks.iter().chain(cost.new_augments.values()) {
        match ask {
            Ask::Free => {}
            Ask::Missing => return Ok(Verdict::Unknown(Unknown::PriceMissing)),
            Ask::Priced(price) => {
                check_not_negative(&price.currency, price.amount)?;
                let total = totals.entry(price.currency.clone()).or_insert(Decimal::ZERO);
                *total = checked_add(*total, price.amount)?;
            }
        }
    }
    if totals.is_empty() {
        return Ok(Verdict::Free);
    }
    let Some(budget) = budget else {
        return Ok(Verdict::Unknown(Unknown::NoSpendCap { examples: examples(wallet)? }));
    };
    let mut spends = totals.into_iter();
    let (currency, spend) = match (spends.next(), spends.next()) {
        (Some((currency, spend)), None) if currency == budget.currency => (currency, spend),
        _ => return Ok(Verdict::Unknown(Unknown::NoSpendCap { examples: examples(wallet)? })),
    };
    // The cap binds first: no verified count or conversion can lift it.
    if spend > budget.amount {
        return Ok(Verdict::Rejected(Rejection::CapBinds {
            currency,
            cap: budget.amount,
            spend,
        }));
    }
    let Some(headroom) = wallet.headroom(&currency)? else {
        return Ok(Verdict::Unknown(Unknown::WalletUnobserved(currency)));
    };
    if spend <= headroom {
        return Ok(Verdict::Exact);
    }
    let short = checked_sub(spend, headroom)?;
    for other in wallet.currencies() {
        if other == currency.as_str() {
            continue;
        }
        // Every currency from `currencies` has a headroom, so this only skips a currency with no rate.
        let Some(available) = wallet.headroom(other)? else {
            continue;
        };
        let Some(rate) = rate_for(rates, &wallet.league, &currency, other) else {
            continue;
        };
        let pay = short.checked_mul(rate.per_from).ok_or(PricingError::Overflow)?;
        if pay <= available {
            return Ok(Verdict::Estimate {
                pay: Price {
                    amount: pay,
                    currency: other.to_string(),
                },
                rate: rate.clone(),
            });
        }
    }
    Ok(Verdict::Rejected(Rejection::Shortfall { currency, short }))
}

/// Spendable amounts by currency, for the budget-unknown examples. Only observed currencies are listed.
fn examples(wallet: &Wallet) -> Result<BTreeMap<String, Decimal>, PricingError> {
    let mut examples = BTreeMap::new();
    for currency in wallet.currencies() {
        if let Some(headroom) = wallet.headroom(currency)? {
            examples.insert(currency.to_string(), headroom);
        }
    }
    Ok(examples)
}

/// The rate from `from` to `to` in `league`. A manual rate wins over an exchange rate. Among
/// exchange rates the first listed wins.
fn rate_for<'a>(rates: &'a [PairRate], league: &str, from: &str, to: &str) -> Option<&'a PairRate> {
    rates
        .iter()
        .filter(|rate| rate.league == league && rate.from == from && rate.to == to)
        .min_by_key(|rate| matches!(rate.basis, Basis::Exchange { .. }))
}

/// One exchange response, with the field names the issue gives.
#[derive(Clone, Debug, Deserialize)]
pub struct ExchangeResponse {
    pub completed_hour_id: u64,
    pub next_change_id: String,
    pub markets: Vec<Market>,
}

/// One market: its league, the two currency IDs it pairs, and the volume traded in each.
#[derive(Clone, Debug, Deserialize)]
pub struct Market {
    pub league: String,
    pub market_pair: [String; 2],
    pub volume_traded: BTreeMap<String, Decimal>,
}

/// What one GET returned: the HTTP status, the raw `Retry-After` header when it was sent, every
/// `X-Rate-Limit-*` header keyed by its lowercase name, and the body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub retry_after: Option<String>,
    pub rate_limits: BTreeMap<String, String>,
    pub body: String,
}

/// Makes one GET and returns its reply, whatever the status. `app` is the approved app identity the
/// request is sent under.
pub trait Transport: Send + Sync {
    fn get(&self, url: &str, app: &str) -> Result<Reply, PricingError>;
}

/// The transport used until an app identity is approved. It refuses every request.
pub struct DisabledTransport;

impl Transport for DisabledTransport {
    fn get(&self, url: &str, _app: &str) -> Result<Reply, PricingError> {
        Err(PricingError::Transport(format!("the transport is disabled; {url} was not requested")))
    }
}

/// Starts one GET of the exchange page for `cursor` on its own thread, and the reply is returned
/// when it finishes. With no approved app identity, nothing is requested.
pub fn spawn_exchange_get(
    transport: Arc<dyn Transport>,
    app: Option<String>,
    cursor: String,
) -> JoinHandle<Result<Reply, PricingError>> {
    thread::spawn(move || {
        let app = app.ok_or(PricingError::NoPermission)?;
        transport.get(&exchange_url(&cursor)?, &app)
    })
}

/// Reads the `from` to `to` rate in `league` from the exchange page for `cursor`. Waits for the
/// GET, checks its status with `body_of`, then checks the body with `pair_rate`.
pub fn exchange_rate(
    transport: Arc<dyn Transport>,
    app: Option<String>,
    cursor: &str,
    league: &str,
    from: &str,
    to: &str,
    now: u64,
) -> Result<PairRate, PricingError> {
    let reply = spawn_exchange_get(transport, app, cursor.to_string())
        .join()
        .map_err(|_| PricingError::Transport("the exchange thread panicked".to_string()))??;
    let body = body_of(reply, now)?;
    let response: ExchangeResponse =
        serde_json::from_str(&body).map_err(|error| PricingError::Parse(error.to_string()))?;
    pair_rate(&response, cursor, league, from, to, now)
}

/// The body of a reply that is not throttled. A 2xx reply whose rate-limit headers show a rule at its
/// limit, and any 429 or 503, is refused with the longer of its `Retry-After` wait and that rule's wait.
/// Any other status is refused with the status. Nothing is retried.
fn body_of(reply: Reply, now: u64) -> Result<String, PricingError> {
    let status = reply.status;
    if !matches!(status, 200..=299 | 429 | 503) {
        return Err(PricingError::Transport(format!("HTTP {status}")));
    }
    let limit = quota_wait(&reply.rate_limits)?;
    if (200..=299).contains(&status) && limit.is_none() {
        return Ok(reply.body);
    }
    let retry_after = retry_after_seconds(reply.retry_after.as_deref(), now)?;
    Err(PricingError::Throttled {
        status,
        wait: retry_after.into_iter().chain(limit).max(),
    })
}

/// The seconds a reply's rate-limit headers ask to wait, or `None` when no rule in `x-rate-limit-rules`
/// is at its limit or under a restriction. Each rule has its limits in `x-rate-limit-<rule>`, as
/// `max:period:restriction`, and its state in `x-rate-limit-<rule>-state`, as `current:period:active`;
/// all are seconds. A state at its limit waits one period, and an active restriction waits its seconds.
fn quota_wait(headers: &BTreeMap<String, String>) -> Result<Option<u64>, PricingError> {
    let Some(rules) = headers.get("x-rate-limit-rules") else {
        return Ok(None);
    };
    let mut wait = None;
    for rule in rules.split(',').map(|rule| rule.trim().to_ascii_lowercase()) {
        let limits = rate_limit_entries(headers, &format!("x-rate-limit-{rule}"))?;
        let state_name = format!("x-rate-limit-{rule}-state");
        for (current, period, active) in rate_limit_entries(headers, &state_name)? {
            let limit = limits
                .iter()
                .find(|(_, limit_period, _)| *limit_period == period)
                .ok_or_else(|| PricingError::Parse(format!("{state_name} has period {period} with no limit")))?;
            let at_limit = (current >= limit.0).then_some(period);
            let restricted = (active > 0).then_some(active);
            wait = [at_limit, restricted, wait].into_iter().flatten().max();
        }
    }
    Ok(wait)
}

/// The entries of the rate-limit header `name`, each `a:b:c` read as three whole numbers. A missing
/// header, or an entry that is not three whole numbers, is refused.
fn rate_limit_entries(headers: &BTreeMap<String, String>, name: &str) -> Result<Vec<(u64, u64, u64)>, PricingError> {
    let text = headers
        .get(name)
        .ok_or_else(|| PricingError::Parse(format!("{name} is missing")))?;
    text.split(',')
        .map(|entry| {
            let numbers: Option<Vec<u64>> = entry
                .split(':')
                .map(|part| plain_number(part).map(|number| number as u64))
                .collect();
            match numbers.as_deref() {
                Some(&[first, second, third]) => Ok((first, second, third)),
                _ => Err(PricingError::Parse(format!("{name} entry {entry:?} is not three whole numbers"))),
            }
        })
        .collect()
}

/// The seconds to wait for a `Retry-After` value read at `now`: whole seconds, or an IMF-fixdate
/// counted from `now` (0 when that date is not after `now`). Any other text is refused, not guessed.
fn retry_after_seconds(value: Option<&str>, now: u64) -> Result<Option<u64>, PricingError> {
    value
        .map(|text| -> Result<u64, PricingError> {
            match text.parse::<u64>() {
                Ok(seconds) => Ok(seconds),
                Err(_) => {
                    let date = imf_fixdate_epoch(text).ok_or_else(|| {
                        PricingError::Parse(format!("Retry-After {text:?} is neither whole seconds nor an HTTP date"))
                    })?;
                    Ok((date - now as i64).max(0) as u64)
                }
            }
        })
        .transpose()
}

/// The Unix second of an IMF-fixdate such as `Wed, 21 Oct 2015 07:28:00 GMT`. `None` for any other text,
/// a weekday name that is not one of the seven, a day the month does not have, or a time past 23:59:59.
fn imf_fixdate_epoch(text: &str) -> Option<i64> {
    const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let parts: Vec<&str> = text.split(' ').collect();
    let &[weekday, day, month, year, clock, zone] = parts.as_slice() else {
        return None;
    };
    if zone != "GMT" || !DAYS.contains(&weekday.strip_suffix(',')?) {
        return None;
    }
    let year = plain_number(year).filter(|_| year.len() == 4)?;
    let month = MONTHS.iter().position(|name| *name == month)? as i64 + 1;
    let day = plain_number(day)?;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if !(1..=days_in_month).contains(&day) {
        return None;
    }
    let clock: Vec<i64> = clock.split(':').map(plain_number).collect::<Option<_>>()?;
    let &[hour, minute, second] = clock.as_slice() else {
        return None;
    };
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// The number in `text` when it is only ASCII digits. A sign, a space or an empty text is not a number.
fn plain_number(text: &str) -> Option<i64> {
    if text.bytes().all(|byte| byte.is_ascii_digit()) {
        text.parse().ok()
    } else {
        None
    }
}

/// The days from 1970-01-01 to a proleptic Gregorian date with a month from 1 to 12.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let shifted_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Reads the `from` to `to` rate in `league` from `response`, which was fetched with `cursor`. Each
/// refusal is an error: no rate is returned and no amount is converted.
pub fn pair_rate(
    response: &ExchangeResponse,
    cursor: &str,
    league: &str,
    from: &str,
    to: &str,
    now: u64,
) -> Result<PairRate, PricingError> {
    let hour = response.completed_hour_id;
    let completed = hour.is_multiple_of(HOUR) && hour.checked_add(HOUR).is_some_and(|end| end <= now);
    if !completed {
        return Err(PricingError::NotCompletedHour(hour));
    }
    if response.next_change_id == cursor {
        return Err(PricingError::RepeatedCursor);
    }
    check_cursor(&response.next_change_id)?;
    let source = exchange_url(cursor)?;
    let market = response
        .markets
        .iter()
        .find(|market| {
            market.league == league
                && ((market.market_pair[0] == from && market.market_pair[1] == to)
                    || (market.market_pair[0] == to && market.market_pair[1] == from))
        })
        .ok_or_else(|| PricingError::NoMarket {
            league: league.to_string(),
            from: from.to_string(),
            to: to.to_string(),
        })?;
    let from_volume = traded_volume(market, from)?;
    let to_volume = traded_volume(market, to)?;
    let per_from = to_volume.checked_div(from_volume).ok_or(PricingError::Overflow)?;
    Ok(PairRate {
        league: league.to_string(),
        from: from.to_string(),
        to: to.to_string(),
        per_from,
        basis: Basis::Exchange { hour, source },
    })
}

/// The traded volume of `currency` in `market`. It must be present and above zero.
fn traded_volume(market: &Market, currency: &str) -> Result<Decimal, PricingError> {
    let volume = market
        .volume_traded
        .get(currency)
        .ok_or_else(|| PricingError::MissingVolume(currency.to_string()))?;
    if *volume <= Decimal::ZERO {
        return Err(PricingError::NotPositive(currency.to_string()));
    }
    Ok(*volume)
}

/// Checks that a cursor is a plain path segment: non-empty, with only ASCII letters, digits, `-` and `_`.
fn check_cursor(cursor: &str) -> Result<(), PricingError> {
    let plain = !cursor.is_empty()
        && cursor.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if plain {
        Ok(())
    } else {
        Err(PricingError::Cursor(cursor.to_string()))
    }
}

/// The exchange page for `cursor`.
fn exchange_url(cursor: &str) -> Result<String, PricingError> {
    check_cursor(cursor)?;
    Ok(format!("{EXCHANGE_BASE}{cursor}"))
}

/// Refuses a negative amount, naming what it belongs to.
fn check_not_negative(name: &str, amount: Decimal) -> Result<(), PricingError> {
    if amount < Decimal::ZERO {
        Err(PricingError::NegativeAmount(name.to_string()))
    } else {
        Ok(())
    }
}

fn checked_add(left: Decimal, right: Decimal) -> Result<Decimal, PricingError> {
    left.checked_add(right).ok_or(PricingError::Overflow)
}

fn checked_sub(left: Decimal, right: Decimal) -> Result<Decimal, PricingError> {
    left.checked_sub(right).ok_or(PricingError::Overflow)
}

fn price_of(amount: Decimal, currency: &str) -> Price {
    Price {
        amount,
        currency: currency.to_string(),
    }
}

/// Three synthetic plans in one league: an estimate through a manual rate, a plan with a missing
/// price, and a free plan. It is sample data, not the player's wallet.
pub fn example_quotes() -> Result<Vec<Quote>, PricingError> {
    let build = domain::example().build;
    // The sample keeps its wallet in memory, so it never reads or writes the player's store.
    let store = Store::open(Path::new(":memory:"))?;
    let key = build.selection().clone();
    let mut wallet = Wallet::open(
        &store,
        &key,
        BTreeMap::from([("divine".to_string(), Decimal::new(2, 0))]),
    )?;
    wallet.observe(&store, "example stash divine", price_of(Decimal::new(12, 0), "divine"))?;
    wallet.observe(&store, "example stash exalted", price_of(Decimal::ZERO, "exalted"))?;
    let budget = price_of(Decimal::new(50, 0), "exalted");
    let manual = PairRate {
        league: "Example League".to_string(),
        from: "exalted".to_string(),
        to: "divine".to_string(),
        per_from: Decimal::new(2, 3),
        basis: Basis::Manual,
    };
    let plan = |asks: Vec<Ask>| Cost {
        asks,
        new_augments: BTreeMap::new(),
    };
    Ok(vec![
        quote(
            &build,
            &wallet,
            &plan(vec![Ask::Priced(price_of(Decimal::new(20, 0), "exalted"))]),
            Some(&budget),
            &[manual],
        )?,
        quote(&build, &wallet, &plan(vec![Ask::Missing]), Some(&budget), &[])?,
        quote(&build, &wallet, &plan(vec![Ask::Free]), Some(&budget), &[])?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const LEAGUE: &str = "Example League";
    const EXCHANGE_HOUR: u64 = 1_800_000_000;

    /// A store that lives only in memory, so a test writes no file.
    fn memory_store() -> Store {
        Store::open(Path::new(":memory:")).expect("open an in-memory store")
    }

    /// 12 Divine observed under one source in `store`, with a reserve of 2 Divine.
    fn divine_wallet(store: &Store) -> Wallet {
        let key = build().selection().clone();
        let mut wallet = Wallet::open(
            store,
            &key,
            BTreeMap::from([("divine".to_string(), Decimal::new(2, 0))]),
        )
        .expect("the reserve is not negative");
        wallet
            .observe(store, "stash", price_of(Decimal::new(12, 0), "divine"))
            .expect("the count is not negative");
        wallet
    }

    fn plan(asks: Vec<Ask>) -> Cost {
        Cost {
            asks,
            new_augments: BTreeMap::new(),
        }
    }

    /// The synthetic build that every quote in these tests is for.
    fn build() -> BuildSnapshot {
        domain::example().build
    }

    /// The verdict `quote` gives for `cost` on the synthetic build.
    fn verdict_of(
        wallet: &Wallet,
        cost: &Cost,
        budget: Option<&Price>,
        rates: &[PairRate],
    ) -> Result<Verdict, PricingError> {
        quote(&build(), wallet, cost, budget, rates).map(|quoted| quoted.verdict)
    }

    fn exchange_basis() -> Basis {
        Basis::Exchange {
            hour: EXCHANGE_HOUR,
            source: "https://web.poecdn.com/api/currency-exchange/poe2/cursor-1".to_string(),
        }
    }

    fn market(league: &str, from: &str, to: &str, from_volume: i64, to_volume: i64) -> Market {
        Market {
            league: league.to_string(),
            market_pair: [from.to_string(), to.to_string()],
            volume_traded: BTreeMap::from([
                (from.to_string(), Decimal::new(from_volume, 0)),
                (to.to_string(), Decimal::new(to_volume, 0)),
            ]),
        }
    }

    // Catches a spend that ignores the reserve or the cap, a missing price read as zero, and a free
    // plan or augment that is priced wrongly.
    #[test]
    fn spend_cap_and_reserve_bound_the_exact_divine_spend() {
        let store = memory_store();
        let wallet = divine_wallet(&store);
        let budget = price_of(Decimal::new(15, 0), "divine");
        let ten = plan(vec![Ask::Priced(price_of(Decimal::new(10, 0), "divine"))]);
        assert_eq!(verdict_of(&wallet, &ten, Some(&budget), &[]), Ok(Verdict::Exact));

        let over = plan(vec![Ask::Priced(price_of(Decimal::new(1001, 2), "divine"))]);
        assert_eq!(
            verdict_of(&wallet, &over, Some(&budget), &[]),
            Ok(Verdict::Rejected(Rejection::Shortfall {
                currency: "divine".to_string(),
                short: Decimal::new(1, 2),
            }))
        );

        assert_eq!(
            verdict_of(&wallet, &ten, None, &[]),
            Ok(Verdict::Unknown(Unknown::NoSpendCap {
                examples: BTreeMap::from([("divine".to_string(), Decimal::new(10, 0))]),
            }))
        );

        let missing = plan(vec![
            Ask::Priced(price_of(Decimal::new(9, 0), "divine")),
            Ask::Missing,
        ]);
        assert_eq!(
            verdict_of(&wallet, &missing, Some(&budget), &[]),
            Ok(Verdict::Unknown(Unknown::PriceMissing))
        );

        assert_eq!(verdict_of(&wallet, &plan(vec![Ask::Free]), Some(&budget), &[]), Ok(Verdict::Free));

        // The augment adds to the 9.5 ask, so the total is 10.01 and fails.
        let with_augment = Cost {
            asks: vec![Ask::Priced(price_of(Decimal::new(95, 1), "divine"))],
            new_augments: BTreeMap::from([(
                "augment".to_string(),
                Ask::Priced(price_of(Decimal::new(51, 2), "divine")),
            )]),
        };
        assert_eq!(
            verdict_of(&wallet, &with_augment, Some(&budget), &[]),
            Ok(Verdict::Rejected(Rejection::Shortfall {
                currency: "divine".to_string(),
                short: Decimal::new(1, 2),
            }))
        );
    }

    // Catches a rate with the volumes swapped, and a refused response that still yields a rate.
    #[test]
    fn exchange_volumes_give_forward_and_reverse_rates() {
        let now = EXCHANGE_HOUR + HOUR;
        let response = ExchangeResponse {
            completed_hour_id: EXCHANGE_HOUR,
            next_change_id: "cursor-2".to_string(),
            markets: vec![market(LEAGUE, "divine", "exalted", 2, 40)],
        };
        let forward = pair_rate(&response, "cursor-1", LEAGUE, "divine", "exalted", now)
            .expect("the market pairs both currencies");
        assert_eq!(forward.per_from, Decimal::new(20, 0));
        assert_eq!(forward.basis, exchange_basis());
        let reverse = pair_rate(&response, "cursor-1", LEAGUE, "exalted", "divine", now)
            .expect("the market pairs both currencies");
        assert_eq!(reverse.per_from, Decimal::new(5, 2));

        let refuse = |response: &ExchangeResponse, cursor: &str, league: &str, to: &str, now: u64| {
            pair_rate(response, cursor, league, "divine", to, now)
                .expect_err("the response must be refused")
        };
        assert_eq!(
            refuse(&response, "cursor-1", "Other League", "exalted", now),
            PricingError::NoMarket {
                league: "Other League".to_string(),
                from: "divine".to_string(),
                to: "exalted".to_string(),
            }
        );
        assert_eq!(
            refuse(&response, "cursor-1", LEAGUE, "chaos", now),
            PricingError::NoMarket {
                league: LEAGUE.to_string(),
                from: "divine".to_string(),
                to: "chaos".to_string(),
            }
        );
        let zero = ExchangeResponse {
            markets: vec![market(LEAGUE, "divine", "exalted", 0, 40)],
            ..response.clone()
        };
        assert_eq!(
            refuse(&zero, "cursor-1", LEAGUE, "exalted", now),
            PricingError::NotPositive("divine".to_string())
        );
        let unpriced = ExchangeResponse {
            markets: vec![Market {
                volume_traded: BTreeMap::from([("divine".to_string(), Decimal::new(2, 0))]),
                ..market(LEAGUE, "divine", "exalted", 2, 40)
            }],
            ..zero
        };
        assert_eq!(
            refuse(&unpriced, "cursor-1", LEAGUE, "exalted", now),
            PricingError::MissingVolume("exalted".to_string())
        );
        let repeated = ExchangeResponse {
            next_change_id: "cursor-1".to_string(),
            markets: vec![market(LEAGUE, "divine", "exalted", 2, 40)],
            ..unpriced
        };
        assert_eq!(
            refuse(&repeated, "cursor-1", LEAGUE, "exalted", now),
            PricingError::RepeatedCursor
        );
        assert_eq!(
            refuse(&response, "cursor-1", LEAGUE, "exalted", EXCHANGE_HOUR + HOUR - 1),
            PricingError::NotCompletedHour(EXCHANGE_HOUR)
        );
    }

    // Catches a manual rate that changes an exact verdict, or that loses to the exchange rate.
    #[test]
    fn manual_rate_overrides_history_and_changes_only_the_estimate() {
        let store = memory_store();
        let mut wallet = divine_wallet(&store);
        wallet
            .observe(&store, "stash exalted", price_of(Decimal::ZERO, "exalted"))
            .expect("the count is not negative");
        let budget_divine = price_of(Decimal::new(15, 0), "divine");
        let exact = plan(vec![Ask::Priced(price_of(Decimal::new(10, 0), "divine"))]);
        let exchange = PairRate {
            league: LEAGUE.to_string(),
            from: "exalted".to_string(),
            to: "divine".to_string(),
            per_from: Decimal::new(4, 3),
            basis: exchange_basis(),
        };
        let manual = PairRate {
            per_from: Decimal::new(2, 3),
            basis: Basis::Manual,
            ..exchange.clone()
        };
        for rates in [vec![], vec![exchange.clone()], vec![manual.clone()]] {
            assert_eq!(
                verdict_of(&wallet, &exact, Some(&budget_divine), &rates),
                Ok(Verdict::Exact)
            );
        }

        let budget_exalted = price_of(Decimal::new(50, 0), "exalted");
        let twenty = plan(vec![Ask::Priced(price_of(Decimal::new(20, 0), "exalted"))]);
        assert_eq!(
            verdict_of(&wallet, &twenty, Some(&budget_exalted), std::slice::from_ref(&exchange)),
            Ok(Verdict::Estimate {
                pay: price_of(Decimal::new(8, 2), "divine"),
                rate: exchange.clone(),
            })
        );
        assert_eq!(
            verdict_of(&wallet, &twenty, Some(&budget_exalted), &[exchange, manual.clone()]),
            Ok(Verdict::Estimate {
                pay: price_of(Decimal::new(4, 2), "divine"),
                rate: manual,
            })
        );
    }

    // Catches an exact Exalted cap that a Divine equivalent lifts, with or without Exalted held.
    #[test]
    fn exalted_cap_binds_despite_divine_equivalent() {
        let held_store = memory_store();
        let mut held = divine_wallet(&held_store);
        held.observe(&held_store, "stash exalted", price_of(Decimal::new(100, 0), "exalted"))
            .expect("the count is not negative");
        let none_store = memory_store();
        let mut none = divine_wallet(&none_store);
        none.observe(&none_store, "stash exalted", price_of(Decimal::ZERO, "exalted"))
            .expect("the count is not negative");
        // 12 Divine at 0.002 Divine per Exalted would cover 60 Exalted several times over.
        let rate = PairRate {
            league: LEAGUE.to_string(),
            from: "exalted".to_string(),
            to: "divine".to_string(),
            per_from: Decimal::new(2, 3),
            basis: Basis::Manual,
        };
        let budget = price_of(Decimal::new(50, 0), "exalted");
        let sixty = plan(vec![Ask::Priced(price_of(Decimal::new(60, 0), "exalted"))]);
        let capped = Verdict::Rejected(Rejection::CapBinds {
            currency: "exalted".to_string(),
            cap: Decimal::new(50, 0),
            spend: Decimal::new(60, 0),
        });
        assert_eq!(
            verdict_of(&held, &sixty, Some(&budget), std::slice::from_ref(&rate)),
            Ok(capped.clone())
        );
        assert_eq!(
            verdict_of(&none, &sixty, Some(&budget), &[rate]),
            Ok(capped)
        );
    }

    // Catches a repeated observation of one source that adds to the spendable amount.
    #[test]
    fn repeated_wallet_observations_never_raise_the_budget() {
        let store = memory_store();
        let mut wallet = divine_wallet(&store);
        wallet
            .observe(&store, "stash", price_of(Decimal::new(12, 0), "divine"))
            .expect("the count is not negative");
        let budget = price_of(Decimal::new(15, 0), "divine");
        let twelve = plan(vec![Ask::Priced(price_of(Decimal::new(12, 0), "divine"))]);
        assert_eq!(
            verdict_of(&wallet, &twelve, Some(&budget), &[]),
            Ok(Verdict::Rejected(Rejection::Shortfall {
                currency: "divine".to_string(),
                short: Decimal::new(2, 0),
            }))
        );
        assert_eq!(
            wallet.observe(&store, "bad", price_of(Decimal::new(-1, 0), "divine")),
            Err(PricingError::NegativeAmount("bad".to_string()))
        );
    }

    // Catches a wallet whose counts live only in memory, and a save that drops the sources already
    // stored: a wallet opened later on the same store must see every source.
    #[test]
    fn saved_sources_are_read_back_and_a_new_source_keeps_them() {
        let store = memory_store();
        let key = build().selection().clone();
        divine_wallet(&store);
        let mut reopened = Wallet::open(&store, &key, BTreeMap::new()).expect("open the saved wallet");
        assert_eq!(reopened.verified("divine"), Ok(Some(Decimal::new(12, 0))));
        reopened
            .observe(&store, "other stash", price_of(Decimal::new(3, 0), "divine"))
            .expect("the count is not negative");
        let again = Wallet::open(&store, &key, BTreeMap::new()).expect("open the saved wallet again");
        assert_eq!(again.verified("divine"), Ok(Some(Decimal::new(15, 0))));
    }

    /// A transport that records each GET and returns a saved reply.
    struct FakeTransport {
        calls: Mutex<Vec<(String, String)>>,
        reply: Reply,
    }

    impl Transport for FakeTransport {
        fn get(&self, url: &str, app: &str) -> Result<Reply, PricingError> {
            self.calls
                .lock()
                .expect("the call log is not poisoned")
                .push((url.to_string(), app.to_string()));
            Ok(self.reply.clone())
        }
    }

    // Catches a GET sent without the returned cursor, a GET sent without permission, or a body read
    // into the wrong rate.
    #[test]
    fn exchange_get_sends_one_request_with_the_cursor_and_none_without_permission() {
        let body = r#"{"completed_hour_id":1800000000,"next_change_id":"cursor-2","markets":[{"league":"Example League","market_pair":["divine","exalted"],"volume_traded":{"divine":2,"exalted":40}}]}"#;
        let fake = Arc::new(FakeTransport {
            calls: Mutex::new(Vec::new()),
            reply: Reply {
                status: 200,
                retry_after: None,
                rate_limits: BTreeMap::new(),
                body: body.to_string(),
            },
        });
        let now = EXCHANGE_HOUR + HOUR;
        let rate = exchange_rate(
            fake.clone(),
            Some("approved-app".to_string()),
            "cursor-1",
            LEAGUE,
            "divine",
            "exalted",
            now,
        )
        .expect("the saved body reads as a rate");
        assert_eq!(rate.per_from, Decimal::new(20, 0));
        assert_eq!(
            *fake.calls.lock().expect("the call log is not poisoned"),
            vec![(
                "https://web.poecdn.com/api/currency-exchange/poe2/cursor-1".to_string(),
                "approved-app".to_string(),
            )]
        );

        let refused = exchange_rate(fake.clone(), None, "cursor-1", LEAGUE, "divine", "exalted", now);
        assert_eq!(refused, Err(PricingError::NoPermission));
        assert_eq!(
            fake.calls.lock().expect("the call log is not poisoned").len(),
            1,
            "no request is made without permission"
        );
    }

    // Catches a 429 read as a body to parse, a Retry-After that is not reported, an HTTP date read as a
    // parse error, and a throttled request that is sent again.
    #[test]
    fn throttled_reply_reports_its_retry_after_and_is_not_retried() {
        let now = EXCHANGE_HOUR + HOUR;
        let throttled = |retry_after: &str| {
            Arc::new(FakeTransport {
                calls: Mutex::new(Vec::new()),
                reply: Reply {
                    status: 429,
                    retry_after: Some(retry_after.to_string()),
                    rate_limits: BTreeMap::new(),
                    body: String::new(),
                },
            })
        };
        let fake = throttled("30");
        let refused = exchange_rate(
            fake.clone(),
            Some("approved-app".to_string()),
            "cursor-1",
            LEAGUE,
            "divine",
            "exalted",
            now,
        );
        assert_eq!(refused, Err(PricingError::Throttled { status: 429, wait: Some(30) }));
        assert_eq!(
            fake.calls.lock().expect("the call log is not poisoned").len(),
            1,
            "a throttled request is not sent again"
        );

        let dated = throttled("Fri, 15 Jan 2027 09:01:30 GMT");
        let refused = exchange_rate(
            dated,
            Some("approved-app".to_string()),
            "cursor-1",
            LEAGUE,
            "divine",
            "exalted",
            now,
        );
        assert_eq!(refused, Err(PricingError::Throttled { status: 429, wait: Some(90) }));
    }

    // Catches an HTTP-date Retry-After that is refused, one counted from the wrong time, and a date that
    // is not after the request time reported as a wait.
    #[test]
    fn retry_after_counts_seconds_or_an_http_date_from_now_and_refuses_other_text() {
        let now = EXCHANGE_HOUR + HOUR;
        assert_eq!(retry_after_seconds(Some("30"), now), Ok(Some(30)));
        assert_eq!(retry_after_seconds(Some("Fri, 15 Jan 2027 09:01:30 GMT"), now), Ok(Some(90)));
        assert_eq!(retry_after_seconds(Some("Fri, 15 Jan 2027 08:59:00 GMT"), now), Ok(Some(0)));
        assert_eq!(retry_after_seconds(None, now), Ok(None));
        for bad in ["Fri, 31 Feb 2027 09:01:30 GMT", "Fri, 15 Jan 2027 09:01:30 PST", ""] {
            let refused = retry_after_seconds(Some(bad), now);
            assert!(matches!(refused, Err(PricingError::Parse(_))), "{bad:?} gave {refused:?}");
        }
    }

    // Catches a reply whose rate-limit headers show a rule at its limit or under a restriction and are not
    // refused with the longer wait, a reply only near its limit that is refused, and a malformed
    // rate-limit header that is read as no limit.
    #[test]
    fn rate_limit_headers_refuse_at_the_limit_with_the_longer_wait() {
        let body = r#"{"completed_hour_id":1800000000,"next_change_id":"cursor-2","markets":[{"league":"Example League","market_pair":["divine","exalted"],"volume_traded":{"divine":2,"exalted":40}}]}"#;
        let body_for = |status: u16, retry_after: Option<&str>, headers: &[(&str, &str)]| {
            let rate_limits: BTreeMap<String, String> =
                headers.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect();
            let fake = Arc::new(FakeTransport {
                calls: Mutex::new(Vec::new()),
                reply: Reply {
                    status,
                    retry_after: retry_after.map(str::to_string),
                    rate_limits,
                    body: body.to_string(),
                },
            });
            exchange_rate(
                fake,
                Some("approved-app".to_string()),
                "cursor-1",
                LEAGUE,
                "divine",
                "exalted",
                EXCHANGE_HOUR + HOUR,
            )
        };
        let near = [
            ("x-rate-limit-rules", "Ip"),
            ("x-rate-limit-ip", "45:60:60"),
            ("x-rate-limit-ip-state", "44:60:0"),
        ];
        assert_eq!(body_for(200, None, &near).map(|rate| rate.per_from), Ok(Decimal::new(20, 0)));

        let at_limit = [
            ("x-rate-limit-rules", "Ip"),
            ("x-rate-limit-ip", "45:60:60"),
            ("x-rate-limit-ip-state", "45:60:0"),
        ];
        assert_eq!(body_for(200, None, &at_limit), Err(PricingError::Throttled { status: 200, wait: Some(60) }));
        assert_eq!(body_for(200, Some("90"), &at_limit), Err(PricingError::Throttled { status: 200, wait: Some(90) }));
        assert_eq!(body_for(429, Some("30"), &at_limit), Err(PricingError::Throttled { status: 429, wait: Some(60) }));

        let restricted = [
            ("x-rate-limit-rules", "Ip"),
            ("x-rate-limit-ip", "45:60:60,240:1800:1800"),
            ("x-rate-limit-ip-state", "2:60:0,3:1800:30"),
        ];
        assert_eq!(body_for(200, None, &restricted), Err(PricingError::Throttled { status: 200, wait: Some(30) }));

        let two_rules = [
            ("x-rate-limit-rules", "Ip, Account"),
            ("x-rate-limit-ip", "45:60:60"),
            ("x-rate-limit-ip-state", "44:60:0"),
            ("x-rate-limit-account", "100:3600:3600"),
            ("x-rate-limit-account-state", "100:3600:0"),
        ];
        assert_eq!(body_for(200, None, &two_rules), Err(PricingError::Throttled { status: 200, wait: Some(3600) }));

        let malformed = [
            ("x-rate-limit-rules", "Ip"),
            ("x-rate-limit-ip", "45:60:60"),
            ("x-rate-limit-ip-state", "45:60"),
        ];
        assert!(matches!(body_for(200, None, &malformed), Err(PricingError::Parse(_))));
    }

    // Catches a quote without its build's combat key, so a new price cannot be matched to the evaluation
    // it reprices, and a price change that moves the combat key.
    #[test]
    fn quote_carries_the_build_combat_key_and_a_new_price_keeps_it() {
        let example = domain::example();
        let store = memory_store();
        let budget = price_of(Decimal::new(15, 0), "divine");
        let free = quote(&example.build, &divine_wallet(&store), &plan(vec![Ask::Free]), None, &[])
            .expect("a free plan quotes");
        assert_eq!(free.combat_key, example.evaluation.combat_key);
        let priced = quote(
            &example.build,
            &divine_wallet(&store),
            &plan(vec![Ask::Priced(price_of(Decimal::new(10, 0), "divine"))]),
            Some(&budget),
            &[],
        )
        .expect("a priced plan quotes");
        assert_eq!(priced.combat_key, free.combat_key, "a new price does not change the combat key");
    }
}
