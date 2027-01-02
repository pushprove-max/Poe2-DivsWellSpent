//! Exhaustive search over the slot changes of an imported pool. A loadout is refused early only when a
//! provable rule rules it out: wrong league, sold or removed, invalid slot, more changes than one plan
//! may hold, repeated listing or a spend over the budget. Every other loadout goes in one batch to the
//! caller's evaluation and is judged by `constraints::validate`. The evaluation is a parameter, so tests
//! can use synthetic numbers.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use rust_decimal::Decimal;
use serde::Serialize;

use crate::constraints::{self, EFFECTIVE_HEALTH, Limits, PatchRules, Step, Unresolved};
use crate::domain::{
    Availability, BuildSnapshot, Coverage, Evaluation, PlanStep, Price, RECORD_VERSION, combat_key, digest,
};
use crate::pricing::{self, Ask, Cost, Wallet};
use crate::simulation::{Outcome, Published};

/// The objective the search maximises: damage in the first weapon set. The adapter's name for this
/// metric is not verified yet, so the name is an assumption.
const DAMAGE: &str = "damage per second";

/// The most loadouts one search checks. A larger pool is refused rather than searched in part.
const MAX_LOADOUTS: usize = 4096;

/// One listing that may fill a slot: the change it makes, and the listing it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub listing: String,
    pub league: String,
    pub availability: Availability,
    pub step: Step,
}

/// The imported pool and what it is judged against. `budget` is the spend cap, in one currency, and
/// `time` is the Unix time the plans are stamped with.
pub struct Pool<'a> {
    pub baseline: &'a BuildSnapshot,
    pub rules: Option<&'a PatchRules>,
    pub limits: &'a Limits,
    pub wallet: &'a Wallet,
    pub budget: &'a Price,
    pub offers: &'a [Offer],
    pub time: u64,
}

/// A change that fails on its own. The other changes of a plan must repair it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Shortfall {
    pub slot: String,
    pub listing: String,
    pub blockers: Vec<String>,
}

/// One feasible loadout: its changes in the order they must be equipped, with cost and measures.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Plan {
    pub equip: Vec<PlanStep>,
    pub shortfalls: Vec<Shortfall>,
    /// Total of the asks, in `currency`.
    pub cost: Decimal,
    pub currency: String,
    pub damage: Decimal,
    pub defense: Decimal,
    /// Damage gain over the baseline, in percent of the baseline damage.
    pub gain_percent: Decimal,
    /// Gain percentage points per unit of `currency`. `None` when nothing is paid.
    pub points_per_unit: Option<Decimal>,
    /// Unix seconds the search was run at.
    pub time: u64,
    pub coverage: Coverage,
}

/// What the search found. A change improves when its damage or defense is above the baseline.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Report {
    pub coverage: Coverage,
    /// Every feasible loadout with at least one change, improving or not.
    pub feasible: Vec<Plan>,
    /// True when no feasible change improves on the baseline, so the current gear is kept. The three
    /// picks below are then `None`.
    pub keep: bool,
    pub best_single: Option<Plan>,
    pub best_set: Option<Plan>,
    pub cheapest: Option<Plan>,
    /// The improving plans that no other improving plan beats on cost, damage and defense together.
    pub alternatives: Vec<Plan>,
}

/// The result of a search. Only `Exhaustive` claims that every feasible combination was checked.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub enum Enumeration {
    Exhaustive(Box<Report>),
    /// The batch did not finish, so nothing is claimed about the pool. The text says why.
    Interrupted(String),
}

/// Why a search cannot run or cannot be trusted. Nothing is defaulted.
#[derive(Debug, PartialEq)]
pub enum EnumerateError {
    /// The pool has more loadouts than one search checks.
    TooMany,
    /// A rule, reading or metric that a decision needs is missing or unsupported.
    Unresolved(Unresolved),
    /// A price or currency cannot be compared with the budget.
    Pricing(String),
    /// The reply does not answer the batch: loadout `index` has no matching answer.
    Reply { index: usize },
    /// The baseline has no damage, so a gain cannot be measured.
    NoBaselineDamage,
    /// A total or a gain is too large to represent.
    Overflow,
}

impl fmt::Display for EnumerateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EnumerateError::TooMany => write!(f, "the pool has more than {MAX_LOADOUTS} loadouts, so it is not searched"),
            EnumerateError::Unresolved(unresolved) => write!(f, "cannot decide: {unresolved}"),
            EnumerateError::Pricing(text) => write!(f, "cannot price the loadouts: {text}"),
            EnumerateError::Reply { index } => {
                write!(f, "the calculation reply does not answer loadout {index} of the batch")
            }
            EnumerateError::NoBaselineDamage => write!(f, "the baseline has no {DAMAGE}, so no gain can be measured"),
            EnumerateError::Overflow => write!(f, "a total or a gain is too large to represent"),
        }
    }
}

/// One loadout the rules did not rule out: the offers it takes, its steps and its build.
struct Loadout {
    chosen: Vec<usize>,
    steps: Vec<Step>,
    build: BuildSnapshot,
    key: String,
    price_key: String,
}

impl Loadout {
    fn of(pool: &Pool, chosen: Vec<usize>) -> Self {
        let steps: Vec<Step> = chosen.iter().map(|&index| pool.offers[index].step.clone()).collect();
        let build = constraints::build_for(pool.baseline, &steps, (1usize << steps.len()) - 1);
        Self {
            key: combat_key(&build),
            price_key: price_inputs_key(pool.offers, &chosen),
            chosen,
            steps,
            build,
        }
    }
}

/// Searches every combination of the pool's offers, where each slot keeps its item or takes one offer,
/// and reports the changes that improve on the baseline. `evaluate` receives one batch of whole
/// loadouts and must answer it in order, as `simulation::Host::evaluate` does through a `Request`.
pub fn enumerate(
    pool: &Pool,
    evaluate: impl FnOnce(Vec<BuildSnapshot>) -> Outcome,
) -> Result<Enumeration, EnumerateError> {
    let rules = patch_rules(pool)?;
    let (loadouts, candidates) = screen(pool)?;
    let batch = distinct(&loadouts);
    let coverage = Coverage {
        evaluated: batch.len() as u64,
        candidates: candidates as u64,
    };
    let builds = batch.iter().map(|loadout| loadout.build.clone()).collect();
    let published = match evaluate(builds) {
        Outcome::Complete(published) => published,
        other => return Ok(Enumeration::Interrupted(other.to_string())),
    };
    let readings = readings_of(&batch, published)?;
    let base = measures_of(rules, &readings, pool.baseline)?;
    let mut feasible = Vec::new();
    for loadout in loadouts.iter().filter(|loadout| !loadout.chosen.is_empty()) {
        if let constraints::Verdict::Pass { order } = verdict(pool, rules, &readings, &loadout.steps)? {
            feasible.push(plan_of(pool, rules, &readings, loadout, &order, base, coverage)?);
        }
    }
    Ok(Enumeration::Exhaustive(Box::new(report(feasible, base, coverage))))
}

/// The rules for the baseline's patch. Without them nothing can be judged, so the search is refused.
fn patch_rules<'a>(pool: &Pool<'a>) -> Result<&'a PatchRules, EnumerateError> {
    let patch = &pool.baseline.fields().patch;
    match pool.rules {
        Some(rules) if rules.patch == *patch => Ok(rules),
        other => Err(EnumerateError::Unresolved(Unresolved::Patch {
            build: patch.clone(),
            rules: other.map(|rules| rules.patch.clone()),
        })),
    }
}

/// The loadouts the rules do not rule out, and how many loadouts the pool holds in all.
fn screen(pool: &Pool) -> Result<(Vec<Loadout>, usize), EnumerateError> {
    constraints::check_shape(pool.baseline.fields(), &[]).map_err(EnumerateError::Unresolved)?;
    let admissible: Vec<usize> = (0..pool.offers.len())
        .filter(|&index| is_admissible(pool, &pool.offers[index]))
        .collect();
    let groups = slot_groups(pool.offers, &admissible);
    let lengths: Vec<usize> = groups.iter().map(Vec::len).collect();
    let count = lengths
        .iter()
        .try_fold(1usize, |count, &length| count.checked_mul(length + 1))
        .filter(|&count| count <= MAX_LOADOUTS)
        .ok_or(EnumerateError::TooMany)?;
    let mut loadouts = Vec::new();
    for choice in choices(&lengths, count) {
        let chosen: Vec<usize> = choice
            .iter()
            .zip(&groups)
            .filter_map(|(pick, group)| pick.map(|position| group[position]))
            .collect();
        if chosen.len() > constraints::MAX_STEPS
            || repeats_a_listing(pool.offers, &chosen)
            || !within_budget(pool, &chosen)?
        {
            continue;
        }
        loadouts.push(Loadout::of(pool, chosen));
    }
    Ok((loadouts, count))
}

/// Whether an offer can fill its slot at all. A wrong league, a sold or removed listing and an invalid
/// slot or set are provable impossibilities, so the offer is dropped before any loadout is built.
fn is_admissible(pool: &Pool, offer: &Offer) -> bool {
    offer.league == pool.baseline.selection().league
        && offer.availability == Availability::Available
        && constraints::check_shape(pool.baseline.fields(), std::slice::from_ref(&offer.step)).is_ok()
}

/// The admissible offers of each slot, in order of first appearance. Offers for one slot compete:
/// a loadout takes at most one of them.
fn slot_groups(offers: &[Offer], admissible: &[usize]) -> Vec<Vec<usize>> {
    let mut slots: Vec<(Option<&str>, &str)> = Vec::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for &index in admissible {
        let step = &offers[index].step;
        let slot = (step.set.as_deref(), step.slot.as_str());
        match slots.iter().position(|known| *known == slot) {
            Some(position) => groups[position].push(index),
            None => {
                slots.push(slot);
                groups.push(vec![index]);
            }
        }
    }
    groups
}

/// Every choice of one option per group, in order. `None` keeps the slot and `Some(k)` takes the group's
/// k-th offer. The first choice keeps every slot, so the baseline comes first.
fn choices(lengths: &[usize], count: usize) -> impl Iterator<Item = Vec<Option<usize>>> + '_ {
    (0..count).map(move |mut index| {
        lengths
            .iter()
            .map(|&length| {
                let digit = index % (length + 1);
                index /= length + 1;
                digit.checked_sub(1)
            })
            .collect()
    })
}

/// Whether two offers in `chosen` carry the same listing ID, which one listing cannot do.
fn repeats_a_listing(offers: &[Offer], chosen: &[usize]) -> bool {
    let mut listings = BTreeSet::new();
    chosen.iter().any(|&index| !listings.insert(offers[index].listing.as_str()))
}

/// Whether the asks of `chosen` fit the budget. Only a spend above the budget is refused here. An
/// unknown price or currency is an error, because it cannot be compared.
fn within_budget(pool: &Pool, chosen: &[usize]) -> Result<bool, EnumerateError> {
    let cost = Cost {
        asks: chosen.iter().map(|&index| pool.offers[index].step.ask.clone()).collect(),
        new_augments: BTreeMap::new(),
    };
    let quote = pricing::quote(pool.baseline, pool.wallet, &cost, Some(pool.budget), &[])
        .map_err(|error| EnumerateError::Pricing(error.to_string()))?;
    match quote.verdict {
        pricing::Verdict::Rejected(pricing::Rejection::CapBinds { .. }) => Ok(false),
        verdict @ pricing::Verdict::Unknown(pricing::Unknown::PriceMissing | pricing::Unknown::NoSpendCap { .. }) => {
            Err(EnumerateError::Pricing(verdict.to_string()))
        }
        pricing::Verdict::Free
        | pricing::Verdict::Exact
        | pricing::Verdict::Estimate { .. }
        | pricing::Verdict::Rejected(pricing::Rejection::Shortfall { .. })
        | pricing::Verdict::Unknown(pricing::Unknown::WalletUnobserved(_)) => Ok(true),
    }
}

/// One loadout per combat key: loadouts that differ only in instance or art share one evaluation.
fn distinct(loadouts: &[Loadout]) -> Vec<&Loadout> {
    let mut keys = BTreeSet::new();
    loadouts.iter().filter(|loadout| keys.insert(loadout.key.as_str())).collect()
}

/// The price inputs of one loadout: each listing with its ask. A missing ask never gets here, because
/// `within_budget` refuses it first.
fn price_inputs_key(offers: &[Offer], chosen: &[usize]) -> String {
    let asks: Vec<(&str, Option<&Price>)> = chosen
        .iter()
        .map(|&index| {
            let offer = &offers[index];
            let price = match &offer.step.ask {
                Ask::Priced(price) => Some(price),
                Ask::Free | Ask::Missing => None,
            };
            (offer.listing.as_str(), price)
        })
        .collect();
    digest(&asks)
}

/// The readings of one batch, each checked against the loadout it answers.
fn readings_of(batch: &[&Loadout], published: Published) -> Result<Vec<Evaluation>, EnumerateError> {
    let Published { engine, results, .. } = published;
    if results.len() != batch.len() {
        return Err(EnumerateError::Reply {
            index: results.len().min(batch.len()),
        });
    }
    batch
        .iter()
        .zip(results)
        .enumerate()
        .map(|(index, (loadout, answer))| {
            if answer.combat_key != loadout.key {
                return Err(EnumerateError::Reply { index });
            }
            Ok(Evaluation {
                version: RECORD_VERSION,
                engine: engine.clone(),
                combat_key: answer.combat_key,
                price_key: loadout.price_key.clone(),
                sets: answer.sets,
                violations: answer.violations,
                unsupported: answer.unsupported,
                warnings: answer.warnings,
            })
        })
        .collect()
}

/// The verdict of `steps` on the baseline. An unresolved check is an error, never a pass.
fn verdict(
    pool: &Pool,
    rules: &PatchRules,
    readings: &[Evaluation],
    steps: &[Step],
) -> Result<constraints::Verdict, EnumerateError> {
    match constraints::validate(pool.baseline, Some(rules), pool.limits, pool.wallet, steps, readings) {
        constraints::Verdict::Unresolved(unresolved) => Err(EnumerateError::Unresolved(unresolved)),
        verdict => Ok(verdict),
    }
}

/// The damage and defense of one build, read from the first weapon set: the set the search reads.
fn measures_of(
    rules: &PatchRules,
    readings: &[Evaluation],
    build: &BuildSnapshot,
) -> Result<(Decimal, Decimal), EnumerateError> {
    let reading = constraints::reading_for(build, readings, rules).map_err(EnumerateError::Unresolved)?;
    let set = build
        .fields()
        .sets
        .first()
        .ok_or(EnumerateError::Unresolved(Unresolved::NoWeaponSet))?
        .id
        .as_str();
    let damage = constraints::metric_value(reading, set, DAMAGE).map_err(EnumerateError::Unresolved)?;
    let defense = constraints::metric_value(reading, set, EFFECTIVE_HEALTH).map_err(EnumerateError::Unresolved)?;
    Ok((damage, defense))
}

/// The plan of one loadout that validates in `order`: its equips, shortfalls, cost and measures.
fn plan_of(
    pool: &Pool,
    rules: &PatchRules,
    readings: &[Evaluation],
    loadout: &Loadout,
    order: &[usize],
    base: (Decimal, Decimal),
    coverage: Coverage,
) -> Result<Plan, EnumerateError> {
    let (damage, defense) = measures_of(rules, readings, &loadout.build)?;
    let cost = loadout.chosen.iter().try_fold(Decimal::ZERO, |total, &index| {
        match &pool.offers[index].step.ask {
            Ask::Priced(price) => total.checked_add(price.amount).ok_or(EnumerateError::Overflow),
            Ask::Free => Ok(total),
            Ask::Missing => Err(EnumerateError::Pricing(format!(
                "{} has no known price",
                pool.offers[index].listing
            ))),
        }
    })?;
    let gain_percent = gain_over(damage, base.0)?;
    let points_per_unit = if cost.is_zero() {
        None
    } else {
        Some(gain_percent.checked_div(cost).ok_or(EnumerateError::Overflow)?)
    };
    let equip = order
        .iter()
        .map(|&position| PlanStep {
            slot: loadout.steps[position].slot.clone(),
            listing: pool.offers[loadout.chosen[position]].listing.clone(),
        })
        .collect();
    Ok(Plan {
        equip,
        shortfalls: shortfalls_of(pool, rules, readings, loadout)?,
        cost,
        currency: pool.budget.currency.clone(),
        damage,
        defense,
        gain_percent,
        points_per_unit,
        time: pool.time,
        coverage,
    })
}

/// Each change of the loadout that fails on its own, with the blockers it hits alone.
fn shortfalls_of(
    pool: &Pool,
    rules: &PatchRules,
    readings: &[Evaluation],
    loadout: &Loadout,
) -> Result<Vec<Shortfall>, EnumerateError> {
    let mut shortfalls = Vec::new();
    for (position, step) in loadout.steps.iter().enumerate() {
        let alone = match constraints::validate(
            pool.baseline,
            Some(rules),
            pool.limits,
            pool.wallet,
            std::slice::from_ref(step),
            readings,
        ) {
            constraints::Verdict::Unresolved(unresolved) => return Err(EnumerateError::Unresolved(unresolved)),
            verdict => verdict,
        };
        if let constraints::Verdict::Fail(blockers) = alone {
            shortfalls.push(Shortfall {
                slot: step.slot.clone(),
                listing: pool.offers[loadout.chosen[position]].listing.clone(),
                blockers: blockers.iter().map(ToString::to_string).collect(),
            });
        }
    }
    Ok(shortfalls)
}

/// Percent gain of `damage` over `base`. A zero baseline has no gain to measure.
fn gain_over(damage: Decimal, base: Decimal) -> Result<Decimal, EnumerateError> {
    if base.is_zero() {
        return Err(EnumerateError::NoBaselineDamage);
    }
    damage
        .checked_sub(base)
        .and_then(|gain| gain.checked_mul(Decimal::from(100)))
        .and_then(|gain| gain.checked_div(base))
        .ok_or(EnumerateError::Overflow)
}

/// Picks the improving plans and keeps the non-dominated ones.
fn report(feasible: Vec<Plan>, base: (Decimal, Decimal), coverage: Coverage) -> Report {
    let improving: Vec<&Plan> = feasible
        .iter()
        .filter(|plan| plan.damage > base.0 || plan.defense > base.1)
        .collect();
    let keep = improving.is_empty();
    let best_single = improving
        .iter()
        .copied()
        .filter(|plan| plan.equip.len() == 1)
        .max_by(|a, b| by_damage(a, b))
        .cloned();
    let best_set = improving.iter().copied().max_by(|a, b| by_damage(a, b)).cloned();
    let cheapest = improving
        .iter()
        .copied()
        .min_by(|a, b| a.cost.cmp(&b.cost).then_with(|| b.damage.cmp(&a.damage)))
        .cloned();
    let alternatives = improving
        .iter()
        .copied()
        .filter(|plan| !improving.iter().any(|other| dominates(other, plan)))
        .cloned()
        .collect();
    Report {
        coverage,
        feasible,
        keep,
        best_single,
        best_set,
        cheapest,
        alternatives,
    }
}

/// Higher damage first. At equal damage the cheaper plan comes first.
fn by_damage(a: &Plan, b: &Plan) -> Ordering {
    a.damage.cmp(&b.damage).then_with(|| b.cost.cmp(&a.cost))
}

/// Whether `other` costs no more and measures no less than `plan` on cost, damage and defense, and is
/// better on at least one of them.
fn dominates(other: &Plan, plan: &Plan) -> bool {
    other.cost <= plan.cost
        && other.damage >= plan.damage
        && other.defense >= plan.defense
        && (other.cost < plan.cost || other.damage > plan.damage || other.defense > plan.defense)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{BuildFields, EXAMPLE_ENGINE, Item, MetricPair, Rarity, SetMetrics, WeaponSet};
    use crate::simulation::{Failure, SwapResult};
    use crate::storage::Store;
    use std::path::Path;

    const PATCH: &str = "example-patch";
    const LEAGUE: &str = "Example League";
    const MAIN_HAND: &str = "Main Hand";
    const OFF_HAND: &str = "Off Hand";
    const NOW: u64 = 1_800_000_300;

    fn d(value: i64) -> Decimal {
        Decimal::from(value)
    }

    fn divine(amount: i64) -> Price {
        Price {
            amount: d(amount),
            currency: "Divine".to_string(),
        }
    }

    fn item(base: &str, rarity: Rarity, name: Option<&str>) -> Item {
        Item {
            instance: format!("{base}-instance"),
            rarity,
            name: name.map(str::to_string),
            base: base.to_string(),
            variants: Vec::new(),
            raw_mods: Vec::new(),
            quality: 0,
            corrupted: false,
            requirements: BTreeMap::new(),
            augments: Vec::new(),
            sockets: Vec::new(),
            art: None,
        }
    }

    /// A rare offer for `listing` in `set` (`None` for gear), priced in Divine.
    fn offer(listing: &str, set: Option<&str>, slot: &str, base: &str, price: i64) -> Offer {
        Offer {
            listing: listing.to_string(),
            league: LEAGUE.to_string(),
            availability: Availability::Available,
            step: Step {
                set: set.map(str::to_string),
                slot: slot.to_string(),
                item: item(base, Rarity::Rare, None),
                retained: Vec::new(),
                ask: Ask::Priced(divine(price)),
            },
        }
    }

    /// The baseline, rules, limits, wallet and budget that every test's pool shares.
    struct Fixtures {
        baseline: BuildSnapshot,
        rules: PatchRules,
        limits: Limits,
        wallet: Wallet,
        budget: Price,
    }

    impl Fixtures {
        fn new() -> Self {
            let weapon_set = |id: &str| WeaponSet {
                id: id.to_string(),
                weapons: BTreeMap::from([
                    (MAIN_HAND.to_string(), item("Example Sword", Rarity::Normal, None)),
                    (OFF_HAND.to_string(), item("Example Shield", Rarity::Normal, None)),
                ]),
            };
            let selection = crate::selection("Local", LEAGUE, "Example Character")
                .expect("the example selection is not blank");
            let baseline = BuildSnapshot::new(
                EXAMPLE_ENGINE,
                BuildFields {
                    id: "synthetic-build".to_string(),
                    source: "synthetic".to_string(),
                    selection,
                    level: 90,
                    class: "Synthetic Class".to_string(),
                    patch: PATCH.to_string(),
                    tree: "synthetic-tree".to_string(),
                    gear: BTreeMap::from([
                        ("Ring 1".to_string(), item("Plain Ring", Rarity::Rare, None)),
                        ("Gloves".to_string(), item("Plain Gloves", Rarity::Normal, None)),
                        ("Helmet".to_string(), item("Example Helmet", Rarity::Normal, None)),
                    ]),
                    sets: vec![weapon_set("1"), weapon_set("2")],
                    passives: BTreeSet::new(),
                    skills: Vec::new(),
                    assumptions: BTreeMap::new(),
                    time: 1_800_000_000,
                },
            );
            let rule = |names: &[&str], two_handed| constraints::BaseRule {
                slots: names.iter().map(|name| name.to_string()).collect(),
                two_handed,
            };
            let rules = PatchRules {
                patch: PATCH.to_string(),
                bases: BTreeMap::from([
                    ("Plain Ring".to_string(), rule(&["Ring 1", "Ring 2"], false)),
                    ("Gold Ring".to_string(), rule(&["Ring 1", "Ring 2"], false)),
                    ("Silver Ring".to_string(), rule(&["Ring 1", "Ring 2"], false)),
                    ("Plain Gloves".to_string(), rule(&["Gloves"], false)),
                    ("Example Gloves".to_string(), rule(&["Gloves"], false)),
                    ("Example Quiver".to_string(), rule(&["Quiver"], false)),
                    ("Example Helmet".to_string(), rule(&["Helmet"], false)),
                    ("Example Sword".to_string(), rule(&[MAIN_HAND], false)),
                    ("Example Bow".to_string(), rule(&[MAIN_HAND], false)),
                    ("Example Two-Hander".to_string(), rule(&[MAIN_HAND], true)),
                    ("Example Shield".to_string(), rule(&[OFF_HAND], false)),
                ]),
                caps: BTreeMap::from([
                    ("fire resistance".to_string(), d(75)),
                    ("cold resistance".to_string(), d(75)),
                    ("lightning resistance".to_string(), d(75)),
                    ("chaos resistance".to_string(), d(75)),
                ]),
            };
            let store = Store::open(Path::new(":memory:")).expect("an in-memory store opens");
            let wallet = Wallet::open(&store, baseline.selection(), BTreeMap::new()).expect("an empty wallet opens");
            Fixtures {
                baseline,
                rules,
                limits: Limits::default(),
                wallet,
                budget: divine(20),
            }
        }

        fn pool<'a>(&'a self, offers: &'a [Offer]) -> Pool<'a> {
            Pool {
                baseline: &self.baseline,
                rules: Some(&self.rules),
                limits: &self.limits,
                wallet: &self.wallet,
                budget: &self.budget,
                offers,
                time: NOW,
            }
        }
    }

    /// The kinds of change a set carries, sorted: a ring, a quiver, gloves, and a bow in its main hand.
    fn kinds_of(build: &BuildSnapshot, set: &WeaponSet) -> Vec<&'static str> {
        let gear = &build.fields().gear;
        let mut kinds = Vec::new();
        if gear.values().any(|item| matches!(item.base.as_str(), "Gold Ring" | "Silver Ring")) {
            kinds.push("ring");
        }
        if gear.values().any(|item| item.base == "Example Quiver") {
            kinds.push("quiver");
        }
        if gear.values().any(|item| item.base == "Example Gloves") {
            kinds.push("gloves");
        }
        if set.weapons.get(MAIN_HAND).is_some_and(|item| item.base == "Example Bow") {
            kinds.push("bow");
        }
        kinds.sort();
        kinds
    }

    /// One set's synthetic metrics. Lightning is 75, gains 30 from a ring and loses 30 to a quiver, so a
    /// quiver without a ring falls to 45. Damage is `damage` of the kinds the set carries.
    fn metrics_of(build: &BuildSnapshot, set: &WeaponSet, damage: fn(&[&str]) -> Decimal) -> BTreeMap<String, MetricPair> {
        let kinds = kinds_of(build, set);
        let ring = kinds.contains(&"ring");
        let quiver = kinds.contains(&"quiver");
        let boost = if ring { 30 } else { 0 };
        let drop = if quiver { 30 } else { 0 };
        let dex = if ring { 70 } else { 50 };
        let values = [
            ("str", d(50)),
            ("dex", d(dex)),
            ("int", d(50)),
            ("movement speed", d(100)),
            ("effective health", d(4820)),
            ("maximum hit", d(2000)),
            ("fire resistance", d(75)),
            ("cold resistance", d(75)),
            ("lightning resistance", d(75 + boost - drop)),
            ("chaos resistance", d(75)),
            (DAMAGE, damage(&kinds)),
        ];
        values
            .into_iter()
            .map(|(metric, value)| {
                (
                    metric.to_string(),
                    MetricPair {
                        original: Some(value),
                        candidate: Some(value),
                    },
                )
            })
            .collect()
    }

    /// The evaluator's answer to a batch: one result per loadout, in order, with the synthetic metrics.
    fn answer(loadouts: Vec<BuildSnapshot>, damage: fn(&[&str]) -> Decimal) -> Outcome {
        let results = loadouts
            .iter()
            .map(|build| SwapResult {
                combat_key: combat_key(build),
                sets: build
                    .fields()
                    .sets
                    .iter()
                    .map(|set| SetMetrics {
                        set: set.id.clone(),
                        metrics: metrics_of(build, set, damage),
                    })
                    .collect(),
                violations: Vec::new(),
                unsupported: Vec::new(),
                warnings: Vec::new(),
            })
            .collect();
        Outcome::Complete(Published {
            generation: 1,
            engine: EXAMPLE_ENGINE.to_string(),
            results,
        })
    }

    /// An explicit damage table for the first scenario. A loadout the budget refuses is never in it,
    /// so a table miss means the budget pruning failed, and the test fails.
    fn scenario_damage(kinds: &[&str]) -> Decimal {
        match kinds.join("+").as_str() {
            "" => d(100_000),
            "bow" => d(118_000),
            "quiver" => d(115_000),
            "ring" => d(107_000),
            "gloves" => d(111_000),
            "quiver+ring" => d(113_000),
            "gloves+ring" => d(120_000),
            "gloves+quiver" => d(126_000),
            "gloves+quiver+ring" => d(137_000),
            other => panic!("no synthetic damage for {other}: the budget should have refused this loadout"),
        }
    }

    /// A damage that depends only on how many kinds a set carries. The oracle test compares feasibility,
    /// so only the number of kinds matters there.
    fn count_damage(kinds: &[&str]) -> Decimal {
        d(100_000 + 1_000 * kinds.len() as i64)
    }

    fn listings(plan: &Plan) -> Vec<&str> {
        plan.equip.iter().map(|step| step.listing.as_str()).collect()
    }

    fn sorted(plan: &Plan) -> Vec<&str> {
        let mut ids = listings(plan);
        ids.sort();
        ids
    }

    fn listing_ids(plan: &Plan) -> Vec<String> {
        let mut ids: Vec<String> = plan.equip.iter().map(|step| step.listing.clone()).collect();
        ids.sort();
        ids
    }

    fn steps_of(chosen: &[&Offer]) -> Vec<Step> {
        chosen.iter().map(|offer| offer.step.clone()).collect()
    }

    /// An independent check over the whole Cartesian product, with no pruning of its own. Every loadout
    /// is built and its readings are made, refused or not. Distinct listings and the spend are summed by
    /// hand, and `validate` judges the order and the limits. Returns the listing IDs of each feasible
    /// loadout, the empty one included.
    fn oracle_feasible(fixtures: &Fixtures, offers: &[Offer]) -> BTreeSet<Vec<String>> {
        let league = fixtures.baseline.selection().league.clone();
        let mut slots: BTreeMap<(Option<String>, String), Vec<&Offer>> = BTreeMap::new();
        for offer in offers
            .iter()
            .filter(|offer| offer.league == league && offer.availability == Availability::Available)
        {
            slots
                .entry((offer.step.set.clone(), offer.step.slot.clone()))
                .or_default()
                .push(offer);
        }
        let mut loadouts: Vec<Vec<&Offer>> = vec![Vec::new()];
        for options in slots.values() {
            let mut next = Vec::new();
            for partial in &loadouts {
                next.push(partial.clone());
                for offer in options {
                    let mut with = partial.clone();
                    with.push(offer);
                    next.push(with);
                }
            }
            loadouts = next;
        }
        let builds: Vec<BuildSnapshot> = loadouts
            .iter()
            .map(|chosen| {
                let steps = steps_of(chosen);
                constraints::build_for(&fixtures.baseline, &steps, (1usize << steps.len()) - 1)
            })
            .collect();
        let Outcome::Complete(published) = answer(builds, count_damage) else {
            unreachable!("the synthetic answer is complete")
        };
        let readings: Vec<Evaluation> = published
            .results
            .into_iter()
            .map(|result| Evaluation {
                version: RECORD_VERSION,
                engine: EXAMPLE_ENGINE.to_string(),
                combat_key: result.combat_key,
                price_key: String::new(),
                sets: result.sets,
                violations: result.violations,
                unsupported: result.unsupported,
                warnings: result.warnings,
            })
            .collect();
        let mut feasible = BTreeSet::new();
        for chosen in &loadouts {
            let listings: BTreeSet<&str> = chosen.iter().map(|offer| offer.listing.as_str()).collect();
            let spend: Decimal = chosen
                .iter()
                .map(|offer| match &offer.step.ask {
                    Ask::Priced(price) => price.amount,
                    Ask::Free | Ask::Missing => Decimal::ZERO,
                })
                .sum();
            if listings.len() != chosen.len() || spend > fixtures.budget.amount {
                continue;
            }
            let steps = steps_of(chosen);
            if let constraints::Verdict::Pass { .. } = constraints::validate(
                &fixtures.baseline,
                Some(&fixtures.rules),
                &fixtures.limits,
                &fixtures.wallet,
                &steps,
                &readings,
            ) {
                feasible.insert(listings.iter().map(|id| id.to_string()).collect());
            }
        }
        feasible
    }

    // Catches a search that gives the wrong strongest single, the wrong strongest whole, the wrong
    // equip order or the wrong points per Divine for the quiver, ring and gloves repair.
    #[test]
    fn the_bow_is_the_strongest_single_and_the_ring_first_triple_the_strongest_whole() {
        let fixtures = Fixtures::new();
        let offers = [
            offer("ring-5", None, "Ring 1", "Gold Ring", 5),
            offer("quiver-8", None, "Quiver", "Example Quiver", 8),
            offer("gloves-7", None, "Gloves", "Example Gloves", 7),
            offer("bow-20", Some("1"), MAIN_HAND, "Example Bow", 20),
        ];
        let report = match enumerate(&fixtures.pool(&offers), |loadouts| answer(loadouts, scenario_damage)) {
            Ok(Enumeration::Exhaustive(report)) => *report,
            other => panic!("expected an exhaustive report, got {other:?}"),
        };
        assert!(!report.keep);
        let single = report.best_single.expect("the bow is the strongest single");
        assert_eq!(listings(&single), ["bow-20"]);
        assert_eq!(single.damage, d(118_000));
        let whole = report.best_set.expect("the triple is the strongest whole");
        assert_eq!(listings(&whole), ["ring-5", "quiver-8", "gloves-7"], "the ring is equipped first");
        assert_eq!(whole.damage, d(137_000));
        assert_eq!(whole.gain_percent, d(37));
        assert_eq!(whole.cost, d(20));
        assert_eq!(whole.points_per_unit, Some(Decimal::new(185, 2)));
        assert_eq!(whole.currency, "Divine");
        assert_eq!(whole.time, NOW);
        assert_eq!(whole.coverage, Coverage { evaluated: 9, candidates: 16 });
        assert_eq!(whole.shortfalls.len(), 1, "only the quiver fails on its own");
        assert_eq!(whole.shortfalls[0].listing, "quiver-8");
        assert!(whole.shortfalls[0].blockers.iter().any(|text| text.contains("lightning resistance")));
        let cheapest = report.cheapest.expect("the ring is the cheapest improvement");
        assert_eq!(listings(&cheapest), ["ring-5"]);
        assert_eq!(report.feasible.len(), 6);
        assert!(report.feasible.iter().all(|plan| listings(plan) != ["quiver-8"]));
        let mut alternatives: Vec<Vec<&str>> = report.alternatives.iter().map(sorted).collect();
        alternatives.sort();
        assert_eq!(
            alternatives,
            vec![
                vec!["gloves-7"],
                vec!["gloves-7", "quiver-8", "ring-5"],
                vec!["gloves-7", "ring-5"],
                vec!["ring-5"],
            ]
        );
    }

    // Catches a search that keeps a feasible loadout the oracle refuses, or drops one it accepts. The
    // pool has ring permutations, complementary dexterity, a two-handed conflict, duplicate unique names,
    // a locked slot, a duplicate listing ID, a wrong-league offer, a sold offer and an exact budget.
    #[test]
    fn the_search_agrees_with_a_brute_force_oracle_and_never_picks_an_infeasible_loadout() {
        let mut fixtures = Fixtures::new();
        fixtures.limits.locks.insert("Gloves".to_string());
        let mut quiver = offer("quiver-8", None, "Quiver", "Example Quiver", 8);
        quiver.step.item.requirements.insert("dex".to_string(), 60);
        let mut ash_ring = offer("ash-ring-3", None, "Ring 2", "Gold Ring", 3);
        ash_ring.step.item = item("Gold Ring", Rarity::Unique, Some("Ash Crown"));
        let mut ash_helm = offer("ash-helm-2", None, "Helmet", "Example Helmet", 2);
        ash_helm.step.item = item("Example Helmet", Rarity::Unique, Some("Ash Crown"));
        let mut far = offer("far-ring-1", None, "Ring 1", "Gold Ring", 1);
        far.league = "Other League".to_string();
        let mut sold = offer("sold-quiver-2", None, "Quiver", "Example Quiver", 2);
        sold.availability = Availability::Sold;
        let offers = [
            offer("gold-ring-5", None, "Ring 1", "Gold Ring", 5),
            offer("silver-ring-4", None, "Ring 1", "Silver Ring", 4),
            offer("gold-ring-5", None, "Ring 2", "Gold Ring", 5),
            ash_ring,
            quiver,
            sold,
            offer("gloves-7", None, "Gloves", "Example Gloves", 7),
            ash_helm,
            offer("two-hander-6", Some("1"), MAIN_HAND, "Example Two-Hander", 6),
            offer("staff-20", Some("2"), MAIN_HAND, "Example Sword", 20),
            far,
        ];
        let pool = fixtures.pool(&offers);
        let report = match enumerate(&pool, |loadouts| answer(loadouts, count_damage)) {
            Ok(Enumeration::Exhaustive(report)) => *report,
            other => panic!("expected an exhaustive report, got {other:?}"),
        };
        let oracle = oracle_feasible(&fixtures, &offers);
        let mut found: BTreeSet<Vec<String>> = report.feasible.iter().map(listing_ids).collect();
        found.insert(Vec::new());
        assert_eq!(found, oracle, "the feasible loadouts differ from the oracle");
        assert!(oracle.len() > 1, "the pool has feasible changes to compare");
        for plan in report
            .best_single
            .iter()
            .chain(&report.best_set)
            .chain(&report.cheapest)
            .chain(&report.alternatives)
        {
            assert!(oracle.contains(&listing_ids(plan)), "{plan:?} is not feasible");
        }
    }

    // Catches a search that sends a loadout with more changes than one plan may hold to validation, which
    // would refuse the whole pool. Nine slots each take one offer, giving 512 candidates; only the loadout
    // that changes all nine is over the limit, so it is pruned and the other 511 are searched.
    #[test]
    fn a_loadout_over_the_plan_limit_is_pruned_not_refused() {
        let fixtures = Fixtures::new();
        let offers = [
            offer("ring-1", None, "Ring 1", "Gold Ring", 1),
            offer("ring-2", None, "Ring 2", "Silver Ring", 1),
            offer("quiver-1", None, "Quiver", "Example Quiver", 1),
            offer("gloves-1", None, "Gloves", "Example Gloves", 1),
            offer("helmet-1", None, "Helmet", "Example Helmet", 1),
            offer("bow-1", Some("1"), MAIN_HAND, "Example Bow", 1),
            offer("shield-1", Some("1"), OFF_HAND, "Example Shield", 1),
            offer("sword-1", Some("2"), MAIN_HAND, "Example Sword", 1),
            offer("shield-2", Some("2"), OFF_HAND, "Example Shield", 1),
        ];
        let report = match enumerate(&fixtures.pool(&offers), |loadouts| answer(loadouts, count_damage)) {
            Ok(Enumeration::Exhaustive(report)) => *report,
            other => panic!("expected an exhaustive report, got {other:?}"),
        };
        assert_eq!(report.coverage.candidates, 512);
    }

    // Catches a batch that did not finish being reported as an exhaustive search.
    #[test]
    fn an_interrupted_batch_claims_no_exhaustive_coverage() {
        let fixtures = Fixtures::new();
        let offers = [offer("quiver-8", None, "Quiver", "Example Quiver", 8)];
        let result = enumerate(&fixtures.pool(&offers), |_| Outcome::Incomplete {
            pending: 1,
            reason: Failure::Deadline,
            last_success: None,
        });
        assert_eq!(
            result,
            Ok(Enumeration::Interrupted(
                "incomplete: 1 evaluation(s) pending; the adapter missed its deadline; no earlier result".to_string()
            ))
        );
    }

    // Catches a search that picks a change when no feasible change improves on the current gear.
    #[test]
    fn no_valid_improvement_keeps_the_current_gear_with_no_pick() {
        let fixtures = Fixtures::new();
        let offers = [offer("quiver-8", None, "Quiver", "Example Quiver", 8)];
        let report = match enumerate(&fixtures.pool(&offers), |loadouts| answer(loadouts, scenario_damage)) {
            Ok(Enumeration::Exhaustive(report)) => *report,
            other => panic!("expected an exhaustive report, got {other:?}"),
        };
        assert!(report.keep);
        assert!(report.best_single.is_none());
        assert!(report.best_set.is_none());
        assert!(report.cheapest.is_none());
        assert!(report.alternatives.is_empty());
        assert!(report.feasible.is_empty(), "the quiver alone fails the lightning floor");
        assert_eq!(report.coverage, Coverage { evaluated: 2, candidates: 2 });
    }

    // Catches a batch whose answer does not match its loadouts, which would pair readings with the wrong loadouts.
    #[test]
    fn a_reply_that_does_not_answer_the_batch_is_refused() {
        let fixtures = Fixtures::new();
        let offers = [offer("quiver-8", None, "Quiver", "Example Quiver", 8)];
        let result = enumerate(&fixtures.pool(&offers), |loadouts| {
            let Outcome::Complete(mut published) = answer(loadouts, scenario_damage) else {
                unreachable!("the synthetic answer is complete")
            };
            for result in &mut published.results {
                result.combat_key = "stale".to_string();
            }
            Outcome::Complete(published)
        });
        assert_eq!(result, Err(EnumerateError::Reply { index: 0 }));
    }
}
