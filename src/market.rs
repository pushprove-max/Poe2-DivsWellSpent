//! Reads manual listings from one paste and classifies the link each listing may open. The paste is
//! text the user copied. Nothing here sends a request, and a handoff is a value for the caller to act on.

use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::Decimal;

use crate::domain::{Availability, Item, Listing, ListingKind, Price, RECORD_VERSION};
use crate::imports::{self, ImportError};

/// Largest paste read, in bytes. Blocks from the first one past it are not read.
const MAX_BULK_BYTES: usize = 256 * 1024;
/// The source every pasted listing has.
const MANUAL: &str = "manual";
/// The prefix of the IDs given to blocks that name no listing. A pasted `Listing:` ID may not use it.
const LOCAL_PREFIX: &str = "local-";
/// The labels a block may give as fields, each at most once.
const FIELDS: [&str; 4] = ["League", "Ask", "Link", "Listing"];
/// The only host a trade link may name.
const TRADE_HOST: &str = "www.pathofexile.com";
/// The path every trade link must sit under, with the slash as its boundary.
const TRADE_PATH: &str = "/trade2/";
/// The time given to the sample paste, in Unix seconds.
const SAMPLE_OBSERVED_AT: u64 = 1_800_000_000;

/// A rare ring with two mods, as the item text of a paste block.
const RING: &str = "Rarity: Rare\nExample Ring\nExample Gold Ring\n+10 to Example Stat\n+5 to Example Stat Two";
/// A trade search link on the official host, as a paste gives it.
const SEARCH_LINK: &str = "https://www.pathofexile.com/trade2/search/poe2/Example%20League/example-search";

/// One listing from a paste. Its league, amount and currency may be missing. Such a row is kept so the
/// user can fill them in, and it is not spendable until they do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// Always `manual` for a paste.
    pub source: String,
    /// The pasted `Listing:` ID, or a local ID made from the block's place in the paste.
    pub listing_id: String,
    pub league: Option<String>,
    pub item: Item,
    pub amount: Option<Decimal>,
    pub currency: Option<String>,
    /// The pasted link, which is a search unless trusted evidence binds it to the listing.
    pub link: Option<String>,
    pub observed_at: u64,
}

impl Row {
    /// The listing this row can be spent as, or `None` while its league, amount or currency is missing.
    /// A paste does not say how its listing sells, so it is an Instant Buyout: only trusted evidence
    /// can make its link an exact action.
    pub fn listing(&self) -> Option<Listing> {
        Some(Listing {
            version: RECORD_VERSION,
            source: self.source.clone(),
            id: self.listing_id.clone(),
            league: self.league.clone()?,
            item: self.item.clone(),
            ask: Price {
                amount: self.amount?,
                currency: self.currency.clone()?,
            },
            observed_at: self.observed_at,
            // A paste gives no listing URL of its own, so the pasted link stands in, and is empty when none was given.
            url: self.link.clone().unwrap_or_default(),
            kind: ListingKind::InstantBuyout,
            availability: Availability::Available,
        })
    }
}

/// A block the paste could not read. `line` is its line in the paste, counted from 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowError {
    pub line: usize,
    pub why: String,
}

/// Counts for one slot's paste. `raw` counts the blocks read, `rejected` the blocks refused, `unique` the
/// rows kept, `evaluated` the spendable rows and `pending` the rows that are not spendable yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counts {
    pub raw: usize,
    pub unique: usize,
    pub evaluated: usize,
    pub rejected: usize,
    pub pending: usize,
}

/// Why reading stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// Every block was read.
    Complete,
    /// The paste passed its size limit, so the blocks from there on were not read.
    InputLimit,
}

/// What one paste for one slot gave: the rows it kept and the blocks it refused. A partial paste keeps its
/// usable rows, and each refused block is reported at its line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pool {
    pub slot: String,
    pub rows: Vec<Row>,
    pub row_errors: Vec<RowError>,
    pub counts: Counts,
    /// When the paste was observed. Every row carries it.
    pub observed_at: u64,
    /// The pasted links of the kept rows, in order. A paste sends no request, so each link is a search or a
    /// listing to open by hand.
    pub queries: Vec<String>,
    /// Blocks not read because the paste passed its limit. Each block is one page of the paste.
    pub remaining_pages: usize,
    pub stop: Stop,
}

/// Reads a manual paste for `slot`. Blocks are separated by blank lines. Each block is one item, with
/// optional `League:`, `Ask:`, `Link:` and `Listing:` lines, which are read apart from the item text.
/// A block that cannot be read is a row error, and the rest of the paste is kept. Only a blank or
/// non-text paste is refused as a whole.
pub fn prepare(bulk: &[u8], slot: &str, observed_at: u64) -> Result<Pool, ImportError> {
    let text = std::str::from_utf8(bulk).map_err(|_| ImportError::NotUtf8)?;
    if text.trim().is_empty() {
        return Err(ImportError::Empty);
    }
    let blocks = item_blocks(text);
    let mut rows: Vec<Row> = Vec::new();
    let mut row_errors = Vec::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut read_bytes = 0;
    let mut read = 0;
    let mut stop = Stop::Complete;
    let mut remaining_pages = 0;
    for (number, block) in blocks.iter().enumerate() {
        if read_bytes + block.bytes > MAX_BULK_BYTES {
            stop = Stop::InputLimit;
            remaining_pages = blocks.len() - number;
            break;
        }
        read_bytes += block.bytes;
        read += 1;
        let row = match read_block(block, number + 1, observed_at) {
            Ok(row) => row,
            Err(error) => {
                row_errors.push(error);
                continue;
            }
        };
        match seen.get(&row.listing_id).copied() {
            Some(index) if rows[index] != row => row_errors.push(RowError {
                line: block.first_line,
                why: format!(
                    "listing {} is given twice with different details: the first one is kept",
                    row.listing_id
                ),
            }),
            // An identical copy collapses into the row already kept.
            Some(_) => {}
            None => {
                seen.insert(row.listing_id.clone(), rows.len());
                rows.push(row);
            }
        }
    }
    let evaluated = rows.iter().filter(|row| row.listing().is_some()).count();
    Ok(Pool {
        slot: slot.to_string(),
        counts: Counts {
            raw: read,
            unique: rows.len(),
            evaluated,
            rejected: row_errors.len(),
            pending: rows.len() - evaluated,
        },
        queries: rows.iter().filter_map(|row| row.link.clone()).collect(),
        rows,
        row_errors,
        observed_at,
        remaining_pages,
        stop,
    })
}

/// One item block: the paste line it starts on, its trimmed lines and its size in bytes.
struct Block<'a> {
    first_line: usize,
    lines: Vec<&'a str>,
    bytes: usize,
}

/// Splits the paste at blank lines. Each block keeps the line numbers it has in the paste.
fn item_blocks(text: &str) -> Vec<Block<'_>> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut open = false;
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            open = false;
            continue;
        }
        if !open {
            blocks.push(Block {
                first_line: index + 1,
                lines: Vec::new(),
                bytes: 0,
            });
            open = true;
        }
        if let Some(block) = blocks.last_mut() {
            block.lines.push(line);
            block.bytes += raw.len() + 1;
        }
    }
    blocks
}

/// Reads one block into a row, or says which line refused it. `number` is the block's place in the paste,
/// counted from 1. It names the block's local ID when the block gives no listing ID.
fn read_block(block: &Block<'_>, number: usize, observed_at: u64) -> Result<Row, RowError> {
    let mut seen = BTreeSet::new();
    let mut fields: BTreeMap<&'static str, (usize, &str)> = BTreeMap::new();
    let mut item_lines = Vec::new();
    for (offset, &line) in block.lines.iter().enumerate() {
        let line_no = block.first_line + offset;
        match field(line) {
            Some((label, value)) => {
                imports::once(&mut seen, label, line_no).map_err(|error| refusal(error, block.first_line))?;
                fields.insert(label, (line_no, value));
                // A blank line keeps the item text's line numbers.
                item_lines.push("");
            }
            None => item_lines.push(line),
        }
    }
    if item_lines.iter().all(|line| line.is_empty()) {
        return Err(RowError {
            line: block.first_line,
            why: "the block has no item text under its fields".to_string(),
        });
    }
    let listing_id = match fields.get("Listing") {
        Some((line, value)) if value.starts_with(LOCAL_PREFIX) => {
            return Err(RowError {
                line: *line,
                why: format!("the listing ID {value} uses {LOCAL_PREFIX}, which is kept for blocks that name no listing"),
            });
        }
        Some((_, value)) if !value.is_empty() => value.to_string(),
        _ => format!("{LOCAL_PREFIX}{number}"),
    };
    let item = imports::parse_item(item_lines.join("\n").as_bytes(), &listing_id)
        .map_err(|error| refusal(imports::relocate(error, block.first_line), block.first_line))?;
    let (amount, currency) = match fields.get("Ask") {
        Some((line, value)) => parse_ask(value).map_err(|why| RowError { line: *line, why })?,
        None => (None, None),
    };
    Ok(Row {
        source: MANUAL.to_string(),
        listing_id,
        league: optional(&fields, "League"),
        item,
        amount,
        currency,
        link: optional(&fields, "Link"),
        observed_at,
    })
}

/// The field a line gives, with its trimmed value, or `None` for a line of item text.
fn field(line: &str) -> Option<(&'static str, &str)> {
    FIELDS.iter().find_map(|label| {
        line.strip_prefix(*label)?
            .strip_prefix(':')
            .map(|value| (*label, value.trim()))
    })
}

/// The value of an optional field, or `None` when the block does not give it or gives it blank.
fn optional(fields: &BTreeMap<&'static str, (usize, &str)>, label: &str) -> Option<String> {
    fields
        .get(label)
        .map(|(_, value)| value)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string())
}

/// Reads `<amount> <currency>`. A blank ask is no ask, and an amount alone has no currency. Text after the
/// currency is refused with its words, so it is seen and not dropped.
fn parse_ask(value: &str) -> Result<(Option<Decimal>, Option<String>), String> {
    let mut words = value.split_whitespace();
    let Some(amount_text) = words.next() else {
        return Ok((None, None));
    };
    let amount: Decimal = amount_text
        .parse()
        .map_err(|_| format!("the ask amount '{amount_text}' is not a number"))?;
    if amount < Decimal::ZERO {
        return Err(format!("the ask amount {amount} is negative"));
    }
    let currency = words.next();
    if let Some(word) = currency
        && !word.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(format!("'{word}' is not a currency name"));
    }
    let extra: Vec<&str> = words.collect();
    if !extra.is_empty() {
        return Err(format!(
            "text after the currency, '{}', is not read: remove it so the ask is exact",
            extra.join(" ")
        ));
    }
    Ok((Some(amount), currency.map(str::to_string)))
}

/// The row error for an import error. An error that names a line in the paste keeps that line, and any
/// other error is reported at the block's first line.
fn refusal(error: ImportError, first_line: usize) -> RowError {
    match error {
        ImportError::Malformed { line, why } => RowError { line, why },
        other => RowError {
            line: first_line,
            why: other.to_string(),
        },
    }
}

/// Evidence a trusted source gave about one listing. Only this can make a link an exact action. It comes
/// from the trusted source, never from the pasted text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub listing_id: String,
    pub league: String,
    pub item: Item,
    /// The price the source displays now.
    pub displayed: Price,
    pub availability: Availability,
}

/// What a listing's link lets the user do. Each variant is a different action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Handoff {
    /// Open the exact listing. Trusted evidence binds it to this listing, league, item and price.
    TrustedExact { url: String },
    /// Open a trade search. It does not promise the listing is still there. `why` says why the exact action was not offered.
    SearchOnly { url: String, why: String },
    /// Open the listing page to contact the seller. No travel is promised.
    WebsiteContact { url: String },
    /// Open nothing. No link was given, or the link was refused, and `why` says what failed.
    NoLink { why: String },
}

/// Classifies `link` for `listing`. A pasted link is a search unless `evidence` binds the listing exactly.
pub fn handoff(listing: &Listing, link: Option<&str>, evidence: Option<&Evidence>) -> Handoff {
    let Some(link) = link.map(str::trim).filter(|link| !link.is_empty()) else {
        return Handoff::NoLink {
            why: "no link was given".to_string(),
        };
    };
    if let Err(why) = check_trade_link(link) {
        return Handoff::NoLink { why };
    }
    let url = link.to_string();
    if listing.kind == ListingKind::Contact {
        return Handoff::WebsiteContact { url };
    }
    match exact_block(listing, evidence) {
        None => Handoff::TrustedExact { url },
        Some(why) => Handoff::SearchOnly { url, why },
    }
}

/// Why `evidence` does not bind `listing` exactly, or `None` when it does.
fn exact_block(listing: &Listing, evidence: Option<&Evidence>) -> Option<String> {
    let Some(evidence) = evidence else {
        return Some("no trusted evidence binds this listing".to_string());
    };
    for availability in [listing.availability, evidence.availability] {
        match availability {
            Availability::Available => {}
            Availability::Sold => return Some("the listing is sold".to_string()),
            Availability::Removed => return Some("the listing is removed".to_string()),
        }
    }
    if evidence.listing_id != listing.id {
        return Some("the evidence is for another listing ID".to_string());
    }
    if evidence.league != listing.league {
        return Some("the evidence is for another league".to_string());
    }
    if !same_item(&evidence.item, &listing.item) {
        return Some("the evidence shows another item".to_string());
    }
    if evidence.displayed != listing.ask {
        return Some("the displayed price differs from the listing's ask, so the price is stale".to_string());
    }
    None
}

/// Whether two items are the same physical item. The local instance ID and the art reference do not count.
fn same_item(shown: &Item, listed: &Item) -> bool {
    let mut listed = listed.clone();
    listed.instance = shown.instance.clone();
    listed.art = shown.art.clone();
    *shown == listed
}

/// Checks that `link` is an HTTPS link on www.pathofexile.com under /trade2/, with no userinfo and no port
/// other than 443. Only printable ASCII without a backslash is read, so no space, control character or
/// escape can move the host or the path. A refusal says what failed.
fn check_trade_link(link: &str) -> Result<(), String> {
    if !link.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("the link has a space, a control character or non-ASCII text".to_string());
    }
    if link.contains('\\') {
        return Err("the link has a backslash, which some browsers read as a slash".to_string());
    }
    let rest = match link.get(..8) {
        Some(scheme) if scheme.eq_ignore_ascii_case("https://") => &link[8..],
        _ => return Err("the scheme is not https".to_string()),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    if authority.contains('@') {
        return Err("the link has userinfo before the host".to_string());
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if let Some(port) = port
        && port != "443"
    {
        return Err(format!("the link names port {port}, not 443"));
    }
    if !host.eq_ignore_ascii_case(TRADE_HOST) {
        return Err(format!("the host is {host}, not {TRADE_HOST}"));
    }
    if !path.starts_with(TRADE_PATH) {
        return Err(format!("the path is not under {TRADE_PATH}"));
    }
    let plain_path = &path[..path.find(['?', '#']).unwrap_or(path.len())];
    if plain_path.split('/').any(|segment| segment == "." || segment == "..") {
        return Err("the path has a '.' or '..' segment".to_string());
    }
    if path.to_ascii_lowercase().contains("%2e") {
        return Err("the path has an encoded dot (%2e)".to_string());
    }
    Ok(())
}

/// Runs the sample paste and the handoff through the real code, and returns the first check that fails.
/// `main` calls it at start-up; it prints nothing.
pub fn self_check() -> Result<(), &'static str> {
    let paste = format!(
        "{RING}\nLeague: Example League\nListing: example-ring-1\nAsk: 2 divine\nLink: {SEARCH_LINK}\n\n\
         {RING}\nLeague: Example League\nAsk: 2\n\nRarity: Bogus\nExample Ring"
    );
    let pool = prepare(paste.as_bytes(), "ring", SAMPLE_OBSERVED_AT)
        .map_err(|_| "the sample paste is refused")?;
    let counts = pool.counts;
    check(
        counts.raw == 3
            && counts.unique == 2
            && counts.evaluated == 1
            && counts.rejected == 1
            && counts.pending == 1,
        "the sample counts differ",
    )?;
    check(
        pool.row_errors.len() == 1 && pool.row_errors[0].line == 19 && pool.row_errors[0].why.contains("Bogus"),
        "the refused block is not reported at its line",
    )?;
    check(
        pool.stop == Stop::Complete && pool.remaining_pages == 0,
        "the sample was not read to its end",
    )?;
    check(pool.queries == [SEARCH_LINK], "the sample's link is not kept")?;
    check(
        pool.slot == "ring" && pool.observed_at == SAMPLE_OBSERVED_AT,
        "the sample's slot or time is not kept",
    )?;
    check(
        pool.rows.get(1).is_some_and(|row| row.listing().is_none()),
        "a row with no currency is spendable",
    )?;
    let row = pool.rows.first().ok_or("the sample kept no row")?;
    let listing = row.listing().ok_or("the sample's first row is not spendable")?;
    let link = row.link.as_deref();
    let Handoff::SearchOnly { url, why } = handoff(&listing, link, None) else {
        return Err("a pasted link without evidence is not a search");
    };
    check(
        url == SEARCH_LINK && why == "no trusted evidence binds this listing",
        "the search only's link or reason differs",
    )?;
    let evidence = Evidence {
        listing_id: listing.id.clone(),
        league: listing.league.clone(),
        item: listing.item.clone(),
        displayed: listing.ask.clone(),
        availability: Availability::Available,
    };
    let Handoff::TrustedExact { url } = handoff(&listing, link, Some(&evidence)) else {
        return Err("bound evidence does not give the exact action");
    };
    check(url == SEARCH_LINK, "the exact action's link differs")?;
    let mut contact = listing.clone();
    contact.kind = ListingKind::Contact;
    let Handoff::WebsiteContact { url } = handoff(&contact, link, None) else {
        return Err("a contact listing does not give website contact");
    };
    check(url == SEARCH_LINK, "the website contact's link differs")?;
    let Handoff::NoLink { why } = handoff(&listing, None, None) else {
        return Err("a listing with no link does not give no link");
    };
    check(why == "no link was given", "the no-link reason differs")
}

/// Returns `what` as the error when `holds` is false.
fn check(holds: bool, what: &'static str) -> Result<(), &'static str> {
    if holds { Ok(()) } else { Err(what) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain;

    const OBSERVED: u64 = 1_800_000_000;

    fn paste(blocks: &[&str]) -> String {
        blocks.join("\n\n")
    }

    // Catches a discovery step that drops a two-mod winner, a one-mod repair or an expensive item.
    #[test]
    fn discovery_keeps_the_two_mod_winner_the_repair_and_the_expensive_item() {
        let winner = format!("{RING}\nLeague: Example League\nListing: winner-1\nAsk: 2 divine");
        let repair = "Rarity: Magic\nExample Fire Ring\n+30% to Fire Resistance\nLeague: Example League\nListing: repair-1\nAsk: 1 exalted";
        let expensive = "Rarity: Rare\nExample Ring\nExample Gold Ring\n+40 to maximum Life\nLeague: Example League\nListing: expensive-1\nAsk: 500 divine";
        let pool = prepare(paste(&[&winner, repair, expensive]).as_bytes(), "ring", OBSERVED)
            .expect("the paste is readable");
        assert!(pool.row_errors.is_empty(), "{:?}", pool.row_errors);
        assert_eq!(pool.rows.len(), 3);
        assert_eq!(pool.rows[0].item.raw_mods, ["+10 to Example Stat", "+5 to Example Stat Two"]);
        assert_eq!(pool.rows[1].item.raw_mods, ["+30% to Fire Resistance"]);
        assert_eq!(pool.rows[2].amount, Some(Decimal::new(500, 0)));
        assert_eq!(pool.rows[2].currency.as_deref(), Some("divine"));
        assert_eq!(
            pool.counts,
            Counts { raw: 3, unique: 3, evaluated: 3, rejected: 0, pending: 0 }
        );
    }

    // Catches a repeated listing ID that adds a second row, and an unnamed ring merged with its identical copy.
    #[test]
    fn a_repeated_listing_id_collapses_and_identical_rings_without_ids_stay_apart() {
        let ring = format!("{RING}\nLeague: Example League\nListing: ring-1\nAsk: 2 divine");
        let unnamed = format!("{RING}\nLeague: Example League\nAsk: 2 divine");
        let pool = prepare(paste(&[&ring, &ring, &unnamed, &unnamed]).as_bytes(), "ring", OBSERVED)
            .expect("the paste is readable");
        let ids: Vec<&str> = pool.rows.iter().map(|row| row.listing_id.as_str()).collect();
        assert_eq!(ids, ["ring-1", "local-3", "local-4"]);
        assert!(pool.row_errors.is_empty(), "{:?}", pool.row_errors);
        assert_eq!(
            pool.counts,
            Counts { raw: 4, unique: 3, evaluated: 3, rejected: 0, pending: 0 }
        );
    }

    // Catches a repeated listing ID with another ask, which would replace the price the user saw first.
    #[test]
    fn a_repeated_listing_id_with_another_ask_is_a_row_error_and_the_first_is_kept() {
        let first = format!("{RING}\nLeague: Example League\nListing: ring-1\nAsk: 2 divine");
        let second = format!("{RING}\nLeague: Example League\nListing: ring-1\nAsk: 3 divine");
        let pool = prepare(paste(&[&first, &second]).as_bytes(), "ring", OBSERVED)
            .expect("the paste is readable");
        assert_eq!(pool.rows.len(), 1);
        assert_eq!(pool.rows[0].amount, Some(Decimal::new(2, 0)));
        assert_eq!(pool.row_errors.len(), 1);
        assert_eq!(pool.row_errors[0].line, 10);
        assert!(pool.row_errors[0].why.contains("given twice"), "{}", pool.row_errors[0].why);
        assert_eq!(pool.counts.rejected, 1);
    }

    // Catches a missing currency that is priced as zero or dropped, and one that cannot be fixed afterwards.
    #[test]
    fn a_missing_currency_is_kept_pending_and_spendable_only_once_edited() {
        let no_currency = format!("{RING}\nLeague: Example League\nListing: ring-2\nAsk: 2");
        let no_ask = format!("{RING}\nLeague: Example League\nListing: ring-3");
        let pool = prepare(paste(&[&no_currency, &no_ask]).as_bytes(), "ring", OBSERVED)
            .expect("the paste is readable");
        assert_eq!(pool.rows.len(), 2);
        assert_eq!(pool.rows[0].amount, Some(Decimal::new(2, 0)));
        assert_eq!(pool.rows[0].currency, None);
        assert_eq!(pool.rows[1].amount, None);
        assert_eq!(
            pool.counts,
            Counts { raw: 2, unique: 2, evaluated: 0, rejected: 0, pending: 2 }
        );
        assert!(pool.rows[0].listing().is_none());
        let mut edited = pool.rows[0].clone();
        edited.currency = Some("divine".to_string());
        let listing = edited.listing().expect("the edited row is spendable");
        assert_eq!(listing.id, "ring-2");
        assert_eq!(
            listing.ask,
            Price {
                amount: Decimal::new(2, 0),
                currency: "divine".to_string()
            }
        );
    }

    // Catches a bad block that stops the paste, loses the good row or is reported at the wrong line.
    #[test]
    fn a_bad_block_is_a_row_error_at_its_line_and_the_other_rows_are_kept() {
        let good = format!("{RING}\nLeague: Example League\nListing: ring-1\nAsk: 2 divine");
        let suffix = format!("{RING}\nLeague: Example League\nListing: ring-4\nAsk: 2 divine later");
        let bogus = "Rarity: Bogus\nExample Ring";
        let negative = format!("{RING}\nLeague: Example League\nListing: ring-5\nAsk: -1 divine");
        let pool = prepare(paste(&[&good, &suffix, bogus, &negative]).as_bytes(), "ring", OBSERVED)
            .expect("the paste is readable");
        assert_eq!(pool.rows.len(), 1);
        assert_eq!(pool.rows[0].listing_id, "ring-1");
        let lines: Vec<usize> = pool.row_errors.iter().map(|error| error.line).collect();
        assert_eq!(lines, [17, 19, 29]);
        assert!(pool.row_errors[0].why.contains("later"), "{}", pool.row_errors[0].why);
        assert!(pool.row_errors[1].why.contains("Bogus"), "{}", pool.row_errors[1].why);
        assert!(pool.row_errors[2].why.contains("negative"), "{}", pool.row_errors[2].why);
        assert_eq!(pool.counts.rejected, 3);
    }

    // Catches a field given twice, where the second value would silently replace the first.
    #[test]
    fn a_repeated_field_line_is_refused_at_the_second_line() {
        let text = format!("{RING}\nLeague: Example League\nLeague: Other League\nAsk: 2 divine");
        let pool = prepare(text.as_bytes(), "ring", OBSERVED).expect("the paste is readable");
        assert!(pool.rows.is_empty());
        assert_eq!(pool.row_errors.len(), 1);
        assert_eq!(pool.row_errors[0].line, 7);
        assert!(pool.row_errors[0].why.contains("a second League line"), "{}", pool.row_errors[0].why);
    }

    // Catches a listing ID that takes the prefix reserved for local IDs, which could collide with one.
    #[test]
    fn a_pasted_listing_id_may_not_use_the_local_prefix() {
        let text = format!("{RING}\nLeague: Example League\nListing: local-7\nAsk: 2 divine");
        let pool = prepare(text.as_bytes(), "ring", OBSERVED).expect("the paste is readable");
        assert!(pool.rows.is_empty());
        assert_eq!(pool.row_errors[0].line, 7);
        assert!(pool.row_errors[0].why.contains("local-"), "{}", pool.row_errors[0].why);
    }

    // Catches a paste read past its limit, and a limit that drops the rows read before it.
    #[test]
    fn a_paste_past_its_limit_keeps_the_rows_read_and_counts_the_rest() {
        // Each block is 61 bytes of lines with one newline after each line: 65 bytes in all.
        let block = "Rarity: Normal\nExample Ring\nLeague: Example League\nAsk: 1 divine";
        let blocks = vec![block; 5000];
        let pool = prepare(blocks.join("\n\n").as_bytes(), "ring", OBSERVED).expect("the paste is readable");
        let read = MAX_BULK_BYTES / 65;
        assert_eq!(read, 4032);
        assert_eq!(pool.stop, Stop::InputLimit);
        assert_eq!(pool.counts.raw, read);
        assert_eq!(pool.rows.len(), read);
        assert_eq!(pool.remaining_pages, 5000 - read);
    }

    // Catches a blank or non-text paste that is read as an empty pool instead of being refused.
    #[test]
    fn a_blank_or_non_text_paste_is_refused() {
        assert!(matches!(prepare(b" \n\n\t\n", "ring", OBSERVED), Err(ImportError::Empty)));
        assert!(matches!(prepare(&[0xff, 0xfe], "ring", OBSERVED), Err(ImportError::NotUtf8)));
    }

    // Catches a missing link that is shown as a search, and a blank one that is not refused.
    #[test]
    fn no_link_or_a_blank_link_gives_no_link() {
        let listing = domain::example().listing;
        for link in [None, Some(""), Some("   ")] {
            assert_eq!(
                handoff(&listing, link, None),
                Handoff::NoLink {
                    why: "no link was given".to_string()
                }
            );
        }
    }

    // Catches a link that would open another scheme, host, account or path, or that hides one.
    #[test]
    fn a_link_that_is_not_an_official_trade_link_is_refused_with_its_reason() {
        let listing = domain::example().listing;
        for (link, reason) in [
            ("http://www.pathofexile.com/trade2/search/poe2/x", "not https"),
            ("https://www.example.com/trade2/search/poe2/x", "not www.pathofexile.com"),
            ("https://www.pathofexile.com.example.net/trade2/search/poe2/x", "not www.pathofexile.com"),
            ("https://user@www.pathofexile.com/trade2/search/poe2/x", "userinfo"),
            ("https://www.pathofexile.com:8443/trade2/search/poe2/x", "port 8443"),
            ("https://www.pathofexile.com/trade2evil/search/poe2/x", "not under /trade2/"),
            ("https://www.pathofexile.com/trade2/../account", "'.' or '..'"),
            ("https://www.pathofexile.com/trade2/..?x", "'.' or '..'"),
            ("https://www.pathofexile.com/trade2/%2e%2e/account", "%2e"),
            ("https://www.pathofexile.com\\@example.net/trade2/x", "backslash"),
            ("https://www.pathofexile.com/trade2/x y", "space"),
        ] {
            match handoff(&listing, Some(link), None) {
                Handoff::NoLink { why } => assert!(why.contains(reason), "{link}: {why}"),
                other => panic!("{link} gave {other:?}"),
            }
        }
    }

    // Catches a pasted official link that is taken as an exact listing when no trusted evidence binds it.
    #[test]
    fn a_pasted_official_link_without_evidence_is_a_search_only() {
        let listing = domain::example().listing;
        assert_eq!(
            handoff(&listing, Some(SEARCH_LINK), None),
            Handoff::SearchOnly {
                url: SEARCH_LINK.to_string(),
                why: "no trusted evidence binds this listing".to_string(),
            }
        );
    }

    // Catches evidence that is ignored, an item compared by its local instance ID, and a refused link that
    // gives the exact action because the evidence matches.
    #[test]
    fn trusted_evidence_that_binds_the_listing_gives_the_exact_action() {
        let listing = domain::example().listing;
        let mut shown = listing.item.clone();
        shown.instance = "site-copy-9".to_string();
        let evidence = Evidence {
            listing_id: listing.id.clone(),
            league: listing.league.clone(),
            item: shown,
            displayed: listing.ask.clone(),
            availability: Availability::Available,
        };
        assert_eq!(
            handoff(&listing, Some(SEARCH_LINK), Some(&evidence)),
            Handoff::TrustedExact {
                url: SEARCH_LINK.to_string()
            }
        );
        assert!(matches!(
            handoff(&listing, Some(listing.url.as_str()), Some(&evidence)),
            Handoff::NoLink { .. }
        ));
    }

    // Catches stale, sold, removed or mismatched evidence that still gives the exact action.
    #[test]
    fn stale_sold_removed_or_mismatched_identity_blocks_the_exact_action() {
        let listing = domain::example().listing;
        let bound = Evidence {
            listing_id: listing.id.clone(),
            league: listing.league.clone(),
            item: listing.item.clone(),
            displayed: listing.ask.clone(),
            availability: Availability::Available,
        };
        let mut other_item = listing.item.clone();
        other_item.base = "Other Bow".to_string();
        let mut removed = listing.clone();
        removed.availability = Availability::Removed;
        let cases = [
            (
                listing.clone(),
                Evidence {
                    displayed: Price {
                        amount: Decimal::new(1500, 2),
                        currency: "exalted".to_string(),
                    },
                    ..bound.clone()
                },
                "stale",
            ),
            (
                listing.clone(),
                Evidence {
                    availability: Availability::Sold,
                    ..bound.clone()
                },
                "sold",
            ),
            (
                listing.clone(),
                Evidence {
                    listing_id: "other-listing".to_string(),
                    ..bound.clone()
                },
                "listing ID",
            ),
            (
                listing.clone(),
                Evidence {
                    league: "Other League".to_string(),
                    ..bound.clone()
                },
                "league",
            ),
            (
                listing.clone(),
                Evidence {
                    item: other_item,
                    ..bound.clone()
                },
                "item",
            ),
            (removed, bound.clone(), "removed"),
        ];
        for (listing, evidence, reason) in cases {
            match handoff(&listing, Some(SEARCH_LINK), Some(&evidence)) {
                Handoff::SearchOnly { why, .. } => assert!(why.contains(reason), "{why}"),
                other => panic!("expected a search only for {reason}, got {other:?}"),
            }
        }
    }

    // Catches a contact listing offered as a travel target, and a refused link that still opens the site.
    #[test]
    fn a_contact_listing_gets_website_contact_only_with_an_official_link() {
        let mut listing = domain::example().listing;
        listing.kind = ListingKind::Contact;
        assert_eq!(
            handoff(&listing, Some(SEARCH_LINK), None),
            Handoff::WebsiteContact {
                url: SEARCH_LINK.to_string()
            }
        );
        assert!(matches!(
            handoff(&listing, Some("https://example.invalid/listing/x"), None),
            Handoff::NoLink { .. }
        ));
    }

    // Catches a start-up check that fails, which would stop the app before it starts.
    #[test]
    fn the_start_up_self_check_passes() {
        assert_eq!(self_check(), Ok(()));
    }
}
