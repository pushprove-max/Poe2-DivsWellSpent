//! Pure checks of a candidate change: slot rules, equip order and protected limits. Every input is
//! passed in, so nothing here reads a file, the network or the clock.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use rust_decimal::Decimal;

use crate::domain::{BuildFields, BuildSnapshot, Evaluation, Item, Price, Rarity, WeaponSet, combat_key};
use crate::pricing::{self, Ask, Cost, Wallet};

/// The most changed slots one plan may hold. The search visits every combination of them.
pub(crate) const MAX_STEPS: usize = 8;
const MAIN_HAND: &str = "Main Hand";
const OFF_HAND: &str = "Off Hand";
/// The requirement key for the character level. The level is a build field, not a metric.
const LEVEL: &str = "level";
/// Metric names the validator reads. Attribute metrics use the lowercase requirement keys.
const MOVEMENT: &str = "movement speed";
pub(crate) const EFFECTIVE_HEALTH: &str = "effective health";
const MAX_HIT: &str = "maximum hit";
const CHAOS_RESISTANCE: &str = "chaos resistance";
const ELEMENTAL_RESISTANCES: [&str; 3] = ["fire resistance", "cold resistance", "lightning resistance"];

/// Slot rules and resistance caps for one patch. A build from another patch is never checked
/// against them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchRules {
    pub patch: String,
    /// Allowed slots and two-hand use, keyed by item base.
    pub bases: BTreeMap<String, BaseRule>,
    /// Resistance caps, keyed by metric name.
    pub caps: BTreeMap<String, Decimal>,
}

/// Where an item base may go, and whether it takes both hands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseRule {
    pub slots: BTreeSet<String>,
    pub two_handed: bool,
}

/// One equip of the candidate change: `item` goes into `slot` of the gear (`set` is `None`) or of
/// weapon set `set`. Each `retained` augment must still be on the item. `ask` is the item's price.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub set: Option<String>,
    pub slot: String,
    pub item: Item,
    pub retained: Vec<String>,
    pub ask: Ask,
}

/// Limits set on top of the default protections. A lock names a slot in every weapon set.
#[derive(Clone, Debug, Default)]
pub struct Limits {
    /// Every elemental resistance must reach this value.
    pub all_elements: Option<Decimal>,
    /// Chaos resistance must reach this value.
    pub chaos: Option<Decimal>,
    /// Slot IDs the change must not touch.
    pub locks: BTreeSet<String>,
    /// Instance IDs of items the change must not replace.
    pub item_locks: BTreeSet<String>,
    pub forbidden_mods: BTreeSet<String>,
    /// The most each slot may cost, in the cap's currency.
    pub slot_caps: BTreeMap<String, Price>,
}

/// The outcome of a check.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// Every step is legal in this order: indexes into the steps, first equip first.
    Pass { order: Vec<usize> },
    /// No order is legal. Each blocker names the step that breaks it.
    Fail(Vec<Blocker>),
    /// A rule, reading, metric or price the decision needs is missing, so nothing passes.
    Unresolved(Unresolved),
}

/// A reason a change fails.
#[derive(Clone, Debug, PartialEq)]
pub enum Blocker {
    SlotNotAllowed { slot: String, base: String },
    Locked { slot: String },
    ItemLocked { slot: String, instance: String },
    ForbiddenMod { slot: String, text: String },
    MissingAugment { slot: String, augment: String },
    SlotPrice { slot: String, cap: Price, ask: Price },
    /// The item needs more of `key` than the reading before it gives. `set` is `None` for the
    /// character level.
    Requirement { slot: String, key: String, need: u32, have: Decimal, set: Option<String> },
    TwoHanded { set: String },
    DuplicateUnique { set: String, name: String },
    /// A rule violation that the reading after `step` reports and the current build does not.
    Violation { step: String, text: String },
    /// A value is below its floor in the state after `step`. In an intermediate state this is a
    /// temporary loss.
    Limit { set: String, metric: String, floor: Decimal, candidate: Decimal, step: String },
}

/// A reason the check cannot decide.
#[derive(Clone, Debug, PartialEq)]
pub enum Unresolved {
    /// No rules for the build's patch. `rules` is the patch of the rules given, if any.
    Patch { build: String, rules: Option<String> },
    TooManySteps { count: usize },
    /// Two steps fill one slot of the same gear or weapon set.
    DuplicateSlot { set: Option<String>, slot: String },
    NoWeaponSet,
    UnknownSet { set: String },
    UnknownBase { slot: String, base: String },
    /// A unique item has no name, so its duplicates cannot be checked.
    UniqueWithoutName { instance: String },
    /// No evaluation matches the state's `combat_key`.
    MissingReading { combat_key: String },
    /// Two evaluations of the same state give different values.
    ConflictingReadings { combat_key: String },
    Unsupported { text: String },
    MissingMetric { set: String, metric: String },
    PriceMissing { slot: String },
    PriceCurrency { slot: String, cap: String, ask: String },
    /// A step names a weapon slot in the gear (`set` is `None`), or a gear slot in a weapon set.
    SlotInWrongSet { set: Option<String>, slot: String },
    /// The wallet could not price a slot cap. `text` is the pricing error.
    Pricing { text: String },
}

/// Checks a candidate change against `limits` and the current build. Returns the first legal
/// equip order found, or the blockers that rule out every order.
pub fn validate(
    build: &BuildSnapshot,
    rules: Option<&PatchRules>,
    limits: &Limits,
    wallet: &Wallet,
    steps: &[Step],
    readings: &[Evaluation],
) -> Verdict {
    let fields = build.fields();
    let rules = match rules {
        Some(rules) if rules.patch == fields.patch => rules,
        other => {
            return Verdict::Unresolved(Unresolved::Patch {
                build: fields.patch.clone(),
                rules: other.map(|rules| rules.patch.clone()),
            });
        }
    };
    if let Err(unresolved) = check_shape(fields, steps).and_then(|()| check_readings(readings)) {
        return Verdict::Unresolved(unresolved);
    }
    let base_reading = match reading_for(build, readings, rules) {
        Ok(reading) => reading,
        Err(unresolved) => return Verdict::Unresolved(unresolved),
    };
    Search {
        base: build,
        base_reading,
        rules,
        limits,
        wallet,
        steps,
        readings,
    }
    .run()
}

/// Checks the plan's shape once. The helpers below trust it.
pub(crate) fn check_shape(fields: &BuildFields, steps: &[Step]) -> Result<(), Unresolved> {
    if steps.len() > MAX_STEPS {
        return Err(Unresolved::TooManySteps { count: steps.len() });
    }
    if fields.sets.is_empty() {
        return Err(Unresolved::NoWeaponSet);
    }
    let mut filled = BTreeSet::new();
    for step in steps {
        if let Some(set) = &step.set
            && !fields.sets.iter().any(|candidate| candidate.id == *set)
        {
            return Err(Unresolved::UnknownSet { set: set.clone() });
        }
        if is_weapon_slot(&step.slot) != step.set.is_some() {
            return Err(Unresolved::SlotInWrongSet {
                set: step.set.clone(),
                slot: step.slot.clone(),
            });
        }
        if !filled.insert((step.set.clone(), step.slot.clone())) {
            return Err(Unresolved::DuplicateSlot {
                set: step.set.clone(),
                slot: step.slot.clone(),
            });
        }
    }
    Ok(())
}

/// Whether `slot` is a weapon slot, which belongs to a weapon set and never to the gear.
fn is_weapon_slot(slot: &str) -> bool {
    slot == MAIN_HAND || slot == OFF_HAND
}

/// Two readings of one state must agree. Otherwise the choice between them would decide the result.
fn check_readings(readings: &[Evaluation]) -> Result<(), Unresolved> {
    let mut by_key: BTreeMap<&str, &Evaluation> = BTreeMap::new();
    for reading in readings {
        match by_key.get(reading.combat_key.as_str()) {
            Some(first) if *first != reading => {
                return Err(Unresolved::ConflictingReadings {
                    combat_key: reading.combat_key.clone(),
                });
            }
            Some(_) => {}
            None => {
                by_key.insert(reading.combat_key.as_str(), reading);
            }
        }
    }
    Ok(())
}

/// The reading for the state `build`. It must exist, report no unsupported part and give every
/// limit metric for every weapon set.
pub(crate) fn reading_for<'a>(
    build: &BuildSnapshot,
    readings: &'a [Evaluation],
    rules: &PatchRules,
) -> Result<&'a Evaluation, Unresolved> {
    let key = combat_key(build);
    let reading = readings
        .iter()
        .find(|reading| reading.combat_key == key)
        .ok_or(Unresolved::MissingReading { combat_key: key })?;
    if let Some(text) = reading.unsupported.first() {
        return Err(Unresolved::Unsupported { text: text.clone() });
    }
    for set in &build.fields().sets {
        metric_value(reading, &set.id, MOVEMENT)?;
        metric_value(reading, &set.id, EFFECTIVE_HEALTH)?;
        metric_value(reading, &set.id, MAX_HIT)?;
        for metric in rules.caps.keys() {
            metric_value(reading, &set.id, metric)?;
        }
    }
    Ok(reading)
}

/// One set's value of `metric`. A missing set or metric is an error, never a default.
pub(crate) fn metric_value(reading: &Evaluation, set: &str, metric: &str) -> Result<Decimal, Unresolved> {
    reading
        .sets
        .iter()
        .find(|entry| entry.set == set)
        .and_then(|entry| entry.metrics.get(metric))
        .and_then(|pair| pair.candidate)
        .ok_or_else(|| Unresolved::MissingMetric {
            set: set.to_string(),
            metric: metric.to_string(),
        })
}

/// The item now in `slot`: of the gear when `set` is `None`, otherwise of weapon set `set`.
fn equipped<'b>(fields: &'b BuildFields, set: Option<&str>, slot: &str) -> Option<&'b Item> {
    match set {
        None => fields.gear.get(slot),
        // `check_shape` has confirmed that the weapon set exists.
        Some(id) => fields
            .sets
            .iter()
            .find(|set| set.id == id)
            .expect("check_shape confirmed the weapon set")
            .weapons
            .get(slot),
    }
}

/// The snapshot with the steps in `mask` equipped. Bit `i` of `mask` is step `i`.
pub(crate) fn build_for(base: &BuildSnapshot, steps: &[Step], mask: usize) -> BuildSnapshot {
    let mut fields = base.fields().clone();
    for (i, step) in steps.iter().enumerate() {
        if mask & (1 << i) == 0 {
            continue;
        }
        match &step.set {
            None => {
                fields.gear.insert(step.slot.clone(), step.item.clone());
            }
            Some(id) => {
                // `check_shape` has confirmed that the weapon set exists.
                let set = fields
                    .sets
                    .iter_mut()
                    .find(|set| set.id == *id)
                    .expect("check_shape confirmed the weapon set");
                set.weapons.insert(step.slot.clone(), step.item.clone());
            }
        }
    }
    BuildSnapshot::new(base.engine(), fields)
}

/// Why a step cannot follow a state: blockers that rule it out, or a missing input that leaves
/// the question open.
enum Failure {
    Blocked(Vec<Blocker>),
    Unknown(Unresolved),
}

impl From<Unresolved> for Failure {
    fn from(unresolved: Unresolved) -> Self {
        Failure::Unknown(unresolved)
    }
}

/// The search over equip orders. A state is the set of steps already equipped, as a bit mask.
struct Search<'a> {
    base: &'a BuildSnapshot,
    base_reading: &'a Evaluation,
    rules: &'a PatchRules,
    limits: &'a Limits,
    wallet: &'a Wallet,
    steps: &'a [Step],
    readings: &'a [Evaluation],
}

impl<'a> Search<'a> {
    /// Breadth-first over the states from nothing equipped to every step equipped. The first path
    /// that reaches the full state is the equip order.
    fn run(&self) -> Verdict {
        let full = (1usize << self.steps.len()) - 1;
        let mut seen = vec![false; full + 1];
        let mut came_from: Vec<Option<(usize, usize)>> = vec![None; full + 1];
        seen[0] = true;
        let mut queue = VecDeque::from([(0usize, self.base_reading)]);
        let mut blockers = Vec::new();
        let mut unknown = None;
        while let Some((mask, before)) = queue.pop_front() {
            for i in 0..self.steps.len() {
                let next = mask | (1 << i);
                if next == mask || seen[next] {
                    continue;
                }
                match self.transition(before, mask, i) {
                    Ok(after) => {
                        seen[next] = true;
                        came_from[next] = Some((mask, i));
                        queue.push_back((next, after));
                    }
                    Err(Failure::Blocked(found)) => {
                        for blocker in found {
                            if !blockers.contains(&blocker) {
                                blockers.push(blocker);
                            }
                        }
                    }
                    Err(Failure::Unknown(reason)) => unknown = unknown.or(Some(reason)),
                }
            }
        }
        if seen[full] {
            return Verdict::Pass {
                order: order_to(&came_from, full),
            };
        }
        match unknown {
            Some(reason) => Verdict::Unresolved(reason),
            None => Verdict::Fail(blockers),
        }
    }

    /// Checks equipping step `i` on the state `mask`, whose reading is `before`. Returns the
    /// reading of the state after it.
    fn transition(&self, before: &Evaluation, mask: usize, i: usize) -> Result<&'a Evaluation, Failure> {
        let step = &self.steps[i];
        let mut found = Vec::new();
        self.step_checks(step, &mut found)?;
        self.requirements(step, before, &mut found)?;
        if !found.is_empty() {
            return Err(Failure::Blocked(found));
        }
        let (build, after) = self.state(mask | (1 << i))?;
        self.state_checks(&build, after, &step.slot, &mut found)?;
        if found.is_empty() {
            Ok(after)
        } else {
            Err(Failure::Blocked(found))
        }
    }

    /// The snapshot and reading of the state `mask`.
    fn state(&self, mask: usize) -> Result<(BuildSnapshot, &'a Evaluation), Unresolved> {
        let build = build_for(self.base, self.steps, mask);
        let reading = reading_for(&build, self.readings, self.rules)?;
        Ok((build, reading))
    }

    /// Checks that depend on the slot and the item alone.
    fn step_checks(&self, step: &Step, found: &mut Vec<Blocker>) -> Result<(), Unresolved> {
        let rule = self.rules.bases.get(&step.item.base).ok_or_else(|| Unresolved::UnknownBase {
            slot: step.slot.clone(),
            base: step.item.base.clone(),
        })?;
        if !rule.slots.contains(&step.slot) {
            found.push(Blocker::SlotNotAllowed {
                slot: step.slot.clone(),
                base: step.item.base.clone(),
            });
        }
        if let Some(current) = equipped(self.base.fields(), step.set.as_deref(), &step.slot)
            && self.limits.item_locks.contains(&current.instance)
        {
            found.push(Blocker::ItemLocked {
                slot: step.slot.clone(),
                instance: current.instance.clone(),
            });
        }
        if self.limits.locks.contains(&step.slot) {
            found.push(Blocker::Locked {
                slot: step.slot.clone(),
            });
        }
        for text in &step.item.raw_mods {
            if self.limits.forbidden_mods.contains(text) {
                found.push(Blocker::ForbiddenMod {
                    slot: step.slot.clone(),
                    text: text.clone(),
                });
            }
        }
        for augment in &step.retained {
            if !step.item.augments.contains(augment) {
                found.push(Blocker::MissingAugment {
                    slot: step.slot.clone(),
                    augment: augment.clone(),
                });
            }
        }
        if let Some(cap) = self.limits.slot_caps.get(&step.slot) {
            match &step.ask {
                Ask::Free => {}
                Ask::Missing => return Err(Unresolved::PriceMissing { slot: step.slot.clone() }),
                Ask::Priced(ask) if ask.currency != cap.currency => {
                    return Err(Unresolved::PriceCurrency {
                        slot: step.slot.clone(),
                        cap: cap.currency.clone(),
                        ask: ask.currency.clone(),
                    });
                }
                Ask::Priced(ask) => self.check_cap(step, cap, ask, found)?,
            }
        }
        Ok(())
    }

    /// Records a blocker when the ask of `step` is above `cap`. `quote` checks the cap before the
    /// wallet, so its CapBinds verdict is this check. Its other verdicts say whether verified funds
    /// cover the ask: that is affordability, not a slot cap, so they block nothing here.
    fn check_cap(&self, step: &Step, cap: &Price, ask: &Price, found: &mut Vec<Blocker>) -> Result<(), Unresolved> {
        let cost = Cost {
            asks: vec![step.ask.clone()],
            new_augments: BTreeMap::new(),
        };
        // The build only names the quote's combat key, which the verdict does not read.
        // No rates: only an estimate reads them, and an estimate is not a cap.
        let priced = pricing::quote(self.base, self.wallet, &cost, Some(cap), &[])
            .map_err(|error| Unresolved::Pricing { text: error.to_string() })?;
        match priced.verdict {
            pricing::Verdict::Rejected(pricing::Rejection::CapBinds { .. }) => found.push(Blocker::SlotPrice {
                slot: step.slot.clone(),
                cap: cap.clone(),
                ask: ask.clone(),
            }),
            pricing::Verdict::Unknown(pricing::Unknown::PriceMissing) => {
                return Err(Unresolved::PriceMissing {
                    slot: step.slot.clone(),
                });
            }
            pricing::Verdict::Unknown(pricing::Unknown::NoSpendCap { .. }) => {
                return Err(Unresolved::PriceCurrency {
                    slot: step.slot.clone(),
                    cap: cap.currency.clone(),
                    ask: ask.currency.clone(),
                });
            }
            pricing::Verdict::Free
            | pricing::Verdict::Exact
            | pricing::Verdict::Estimate { .. }
            | pricing::Verdict::Rejected(pricing::Rejection::Shortfall { .. })
            | pricing::Verdict::Unknown(pricing::Unknown::WalletUnobserved(_)) => {}
        }
        Ok(())
    }

    /// The item's requirements, checked against the reading before it goes on. The item's own
    /// stats are not in that reading, so they cannot meet its requirements.
    fn requirements(&self, step: &Step, before: &Evaluation, found: &mut Vec<Blocker>) -> Result<(), Unresolved> {
        let fields = self.base.fields();
        let scope: Vec<&str> = match &step.set {
            Some(set) => vec![set.as_str()],
            None => fields.sets.iter().map(|set| set.id.as_str()).collect(),
        };
        for (key, need) in &step.item.requirements {
            let need_value = Decimal::from(*need);
            if key.as_str() == LEVEL {
                let have = Decimal::from(fields.level);
                if have < need_value {
                    found.push(Blocker::Requirement {
                        slot: step.slot.clone(),
                        key: key.clone(),
                        need: *need,
                        have,
                        set: None,
                    });
                }
                continue;
            }
            for set in &scope {
                let have = metric_value(before, set, key)?;
                if have < need_value {
                    found.push(Blocker::Requirement {
                        slot: step.slot.clone(),
                        key: key.clone(),
                        need: *need,
                        have,
                        set: Some(set.to_string()),
                    });
                }
            }
        }
        Ok(())
    }

    /// Checks the state after `step`: its new violations, its sets and its limits.
    fn state_checks(
        &self,
        build: &BuildSnapshot,
        after: &Evaluation,
        step: &str,
        found: &mut Vec<Blocker>,
    ) -> Result<(), Unresolved> {
        for text in &after.violations {
            if !self.base_reading.violations.contains(text) {
                found.push(Blocker::Violation {
                    step: step.to_string(),
                    text: text.clone(),
                });
            }
        }
        for set in &build.fields().sets {
            self.set_rules(build.fields(), set, found)?;
            self.limits_for(&set.id, after, step, found)?;
        }
        Ok(())
    }

    /// Unique items and hands within one weapon set, with the shared gear.
    fn set_rules(&self, fields: &BuildFields, set: &WeaponSet, found: &mut Vec<Blocker>) -> Result<(), Unresolved> {
        let mut names = BTreeSet::new();
        for item in fields.gear.values().chain(set.weapons.values()) {
            if item.rarity != Rarity::Unique {
                continue;
            }
            let name = item.name.as_ref().ok_or_else(|| Unresolved::UniqueWithoutName {
                instance: item.instance.clone(),
            })?;
            if !names.insert(name) {
                found.push(Blocker::DuplicateUnique {
                    set: set.id.clone(),
                    name: name.clone(),
                });
            }
        }
        if let Some(main) = set.weapons.get(MAIN_HAND) {
            let rule = self.rules.bases.get(&main.base).ok_or_else(|| Unresolved::UnknownBase {
                slot: MAIN_HAND.to_string(),
                base: main.base.clone(),
            })?;
            if rule.two_handed && set.weapons.contains_key(OFF_HAND) {
                found.push(Blocker::TwoHanded {
                    set: set.id.clone(),
                });
            }
        }
        Ok(())
    }

    /// The protected limits of one set, against the current build's reading. Movement and maximum
    /// hit must not fall below their current value, and effective health may fall to 95% of it.
    /// Each resistance keeps min(current, cap), raised by an explicit all-element or chaos floor.
    fn limits_for(&self, set: &str, after: &Evaluation, step: &str, found: &mut Vec<Blocker>) -> Result<(), Unresolved> {
        let movement = metric_value(self.base_reading, set, MOVEMENT)?;
        require(after, set, MOVEMENT, movement, step, found)?;
        let hit = metric_value(self.base_reading, set, MAX_HIT)?;
        require(after, set, MAX_HIT, hit, step, found)?;
        let health = metric_value(self.base_reading, set, EFFECTIVE_HEALTH)?;
        require(after, set, EFFECTIVE_HEALTH, health * Decimal::new(95, 2), step, found)?;
        for (metric, cap) in &self.rules.caps {
            let current = metric_value(self.base_reading, set, metric)?;
            let mut floor = current.min(*cap);
            let explicit = if metric.as_str() == CHAOS_RESISTANCE {
                self.limits.chaos
            } else if ELEMENTAL_RESISTANCES.contains(&metric.as_str()) {
                self.limits.all_elements
            } else {
                None
            };
            if let Some(explicit) = explicit {
                floor = floor.max(explicit);
            }
            require(after, set, metric, floor, step, found)?;
        }
        Ok(())
    }
}

/// The equip order that reaches `full`, first equip first.
fn order_to(came_from: &[Option<(usize, usize)>], full: usize) -> Vec<usize> {
    let mut order = Vec::new();
    let mut mask = full;
    while let Some((previous, i)) = came_from[mask] {
        order.push(i);
        mask = previous;
    }
    order.reverse();
    order
}

/// Records a limit blocker when the set's value after `step` is below `floor`.
fn require(
    after: &Evaluation,
    set: &str,
    metric: &str,
    floor: Decimal,
    step: &str,
    found: &mut Vec<Blocker>,
) -> Result<(), Unresolved> {
    let candidate = metric_value(after, set, metric)?;
    if candidate < floor {
        found.push(Blocker::Limit {
            set: set.to_string(),
            metric: metric.to_string(),
            floor,
            candidate,
            step: step.to_string(),
        });
    }
    Ok(())
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Verdict::Pass { order } => write!(f, "legal, equip order {order:?}"),
            Verdict::Fail(found) => {
                let text: Vec<String> = found.iter().map(ToString::to_string).collect();
                write!(f, "not legal: {}", text.join("; "))
            }
            Verdict::Unresolved(reason) => write!(f, "unresolved: {reason}"),
        }
    }
}

impl fmt::Display for Blocker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Blocker::SlotNotAllowed { slot, base } => write!(f, "{base} does not fit {slot}"),
            Blocker::Locked { slot } => write!(f, "{slot} is locked"),
            Blocker::ItemLocked { slot, instance } => write!(f, "{slot} holds locked item {instance}"),
            Blocker::ForbiddenMod { slot, text } => write!(f, "{slot} has forbidden mod '{text}'"),
            Blocker::MissingAugment { slot, augment } => {
                write!(f, "{slot} lost retained augment '{augment}'")
            }
            Blocker::SlotPrice { slot, cap, ask } => write!(
                f,
                "{slot} asks {} {}, above its cap of {} {}",
                ask.amount, ask.currency, cap.amount, cap.currency
            ),
            Blocker::Requirement { slot, key, need, have, set: Some(set) } => {
                write!(f, "{slot} needs {need} {key}; set {set} has {have} before it goes on")
            }
            Blocker::Requirement { slot, key, need, have, set: None } => {
                write!(f, "{slot} needs {key} {need}; the character has {have}")
            }
            Blocker::TwoHanded { set } => {
                write!(f, "set {set} has a two-handed weapon with an off-hand item")
            }
            Blocker::DuplicateUnique { set, name } => write!(f, "set {set} equips unique '{name}' twice"),
            Blocker::Violation { step, text } => write!(f, "after {step}: {text}"),
            Blocker::Limit { set, metric, floor, candidate, step } => write!(
                f,
                "after {step}, set {set} {metric} is {candidate}, below its floor of {floor}"
            ),
        }
    }
}

impl fmt::Display for Unresolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unresolved::Patch { build, rules: Some(rules) } => {
                write!(f, "build patch {build} has no rules; the rules are for {rules}")
            }
            Unresolved::Patch { build, rules: None } => write!(f, "no rules for build patch {build}"),
            Unresolved::TooManySteps { count } => {
                write!(f, "{count} changed slots; at most {MAX_STEPS} can be checked")
            }
            Unresolved::DuplicateSlot { set: Some(set), slot } => {
                write!(f, "two steps fill {slot} of set {set}")
            }
            Unresolved::DuplicateSlot { set: None, slot } => write!(f, "two steps fill {slot}"),
            Unresolved::NoWeaponSet => {
                write!(f, "the build has no weapon set, so its limits cannot be checked")
            }
            Unresolved::UnknownSet { set } => write!(f, "the build has no weapon set {set}"),
            Unresolved::UnknownBase { slot, base } => {
                write!(f, "{base} has no rule for {slot} in this patch")
            }
            Unresolved::UniqueWithoutName { instance } => {
                write!(f, "unique item {instance} has no name, so its duplicates cannot be checked")
            }
            Unresolved::MissingReading { combat_key } => {
                write!(f, "no evaluation for state {combat_key}")
            }
            Unresolved::ConflictingReadings { combat_key } => {
                write!(f, "two different evaluations for state {combat_key}")
            }
            Unresolved::Unsupported { text } => write!(f, "the engine does not support: {text}"),
            Unresolved::MissingMetric { set, metric } => write!(f, "set {set} has no {metric} value"),
            Unresolved::PriceMissing { slot } => write!(f, "{slot} has a price cap but no price"),
            Unresolved::PriceCurrency { slot, cap, ask } => {
                write!(f, "{slot} is priced in {ask} but capped in {cap}")
            }
            Unresolved::SlotInWrongSet { set: Some(set), slot } => {
                write!(f, "{slot} is a gear slot, so it cannot be in weapon set {set}")
            }
            Unresolved::SlotInWrongSet { set: None, slot } => {
                write!(f, "{slot} is a weapon slot, so it cannot be gear")
            }
            Unresolved::Pricing { text } => write!(f, "the slot price could not be checked: {text}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{EXAMPLE_ENGINE, MetricPair, RECORD_VERSION, SetMetrics};
    use crate::storage::Store;
    use std::path::Path;

    const PATCH: &str = "example-patch";

    fn d(value: i64) -> Decimal {
        Decimal::from(value)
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

    fn equip(set: Option<&str>, slot: &str, item: Item) -> Step {
        Step {
            set: set.map(str::to_string),
            slot: slot.to_string(),
            item,
            retained: Vec::new(),
            ask: Ask::Free,
        }
    }

    /// A build with a ring and a helmet in gear, and two weapon sets that each hold a sword and a
    /// shield. `edit` changes the fields before the snapshot is made.
    fn base_with(edit: impl FnOnce(&mut BuildFields)) -> BuildSnapshot {
        let selection = crate::selection("Local", "Example League", "Example Character")
            .expect("the example selection is not blank");
        let weapon_set = |id: &str| WeaponSet {
            id: id.to_string(),
            weapons: BTreeMap::from([
                (MAIN_HAND.to_string(), item("Example Sword", Rarity::Normal, None)),
                (OFF_HAND.to_string(), item("Example Shield", Rarity::Normal, None)),
            ]),
        };
        let mut fields = BuildFields {
            id: "synthetic-build".to_string(),
            source: "synthetic".to_string(),
            selection,
            level: 90,
            class: "Synthetic Class".to_string(),
            patch: PATCH.to_string(),
            tree: "synthetic-tree".to_string(),
            gear: BTreeMap::from([
                ("Ring 1".to_string(), item("Gold Ring", Rarity::Rare, None)),
                ("Helmet".to_string(), item("Example Helmet", Rarity::Normal, None)),
            ]),
            sets: vec![weapon_set("1"), weapon_set("2")],
            passives: BTreeSet::new(),
            skills: Vec::new(),
            assumptions: BTreeMap::new(),
            time: 1_800_000_000,
        };
        edit(&mut fields);
        BuildSnapshot::new(EXAMPLE_ENGINE, fields)
    }

    fn base() -> BuildSnapshot {
        base_with(|_| {})
    }

    fn slots(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn rules() -> PatchRules {
        let rule = |names: &[&str], two_handed| BaseRule {
            slots: slots(names),
            two_handed,
        };
        PatchRules {
            patch: PATCH.to_string(),
            bases: BTreeMap::from([
                ("Gold Ring".to_string(), rule(&["Ring 1", "Ring 2"], false)),
                ("Example Quiver".to_string(), rule(&["Quiver"], false)),
                ("Example Helmet".to_string(), rule(&["Helmet"], false)),
                ("Example Boots".to_string(), rule(&["Boots"], false)),
                ("Example Sword".to_string(), rule(&[MAIN_HAND], false)),
                ("Example Two-Hander".to_string(), rule(&[MAIN_HAND], true)),
                ("Example Shield".to_string(), rule(&[OFF_HAND], false)),
            ]),
            caps: BTreeMap::from([
                ("fire resistance".to_string(), d(75)),
                ("cold resistance".to_string(), d(75)),
                ("lightning resistance".to_string(), d(75)),
                (CHAOS_RESISTANCE.to_string(), d(75)),
            ]),
        }
    }

    /// The current build's values, with `changes` replacing some of them.
    fn values(changes: &[(&'static str, Decimal)]) -> BTreeMap<&'static str, Decimal> {
        let mut values = BTreeMap::from([
            ("str", d(50)),
            ("dex", d(50)),
            ("int", d(50)),
            (MOVEMENT, d(100)),
            (EFFECTIVE_HEALTH, d(4820)),
            (MAX_HIT, d(2000)),
            ("fire resistance", d(75)),
            ("cold resistance", d(75)),
            ("lightning resistance", d(75)),
            (CHAOS_RESISTANCE, d(75)),
        ]);
        values.extend(changes.iter().copied());
        values
    }

    /// A reading of `build` with the same values in every weapon set.
    fn reading(build: &BuildSnapshot, values: &BTreeMap<&'static str, Decimal>) -> Evaluation {
        let metrics: BTreeMap<String, MetricPair> = values
            .iter()
            .map(|(metric, value)| {
                (
                    metric.to_string(),
                    MetricPair {
                        original: Some(*value),
                        candidate: Some(*value),
                    },
                )
            })
            .collect();
        Evaluation {
            version: RECORD_VERSION,
            engine: EXAMPLE_ENGINE.to_string(),
            combat_key: combat_key(build),
            price_key: String::new(),
            sets: build
                .fields()
                .sets
                .iter()
                .map(|set| SetMetrics {
                    set: set.id.clone(),
                    metrics: metrics.clone(),
                })
                .collect(),
            violations: Vec::new(),
            unsupported: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// The reading of state `mask` of `steps`, with `changes` applied to the current values.
    fn at(base: &BuildSnapshot, steps: &[Step], mask: usize, changes: &[(&'static str, Decimal)]) -> Evaluation {
        reading(&build_for(base, steps, mask), &values(changes))
    }

    /// A wallet with no observed funds. The slot cap reads only the price, so no funds are needed.
    fn wallet() -> Wallet {
        let store = Store::open(Path::new(":memory:")).expect("open an in-memory store");
        Wallet::open(&store, base().selection(), BTreeMap::new()).expect("an empty wallet opens")
    }

    fn check(base: &BuildSnapshot, steps: &[Step], readings: &[Evaluation]) -> Verdict {
        validate(base, Some(&rules()), &Limits::default(), &wallet(), steps, readings)
    }

    fn blockers(verdict: Verdict) -> Vec<Blocker> {
        match verdict {
            Verdict::Fail(found) => found,
            other => panic!("expected the change to fail, got {other:?}"),
        }
    }

    #[test]
    fn a_requirement_is_not_met_by_the_items_own_stats() {
        let base = base();
        let mut ring = item("Gold Ring", Rarity::Rare, None);
        ring.requirements.insert("str".to_string(), 100);
        let steps = vec![equip(None, "Ring 2", ring)];
        let readings = [at(&base, &steps, 0, &[]), at(&base, &steps, 1, &[("str", d(150))])];
        let found = blockers(check(&base, &steps, &readings));
        assert!(
            found.contains(&Blocker::Requirement {
                slot: "Ring 2".to_string(),
                key: "str".to_string(),
                need: 100,
                have: d(50),
                set: Some("1".to_string()),
            }),
            "{found:?}"
        );
    }

    #[test]
    fn a_level_requirement_is_checked_against_the_character_level() {
        let base = base();
        let mut helmet = item("Example Helmet", Rarity::Rare, None);
        helmet.requirements.insert("level".to_string(), 95);
        let steps = vec![equip(None, "Helmet", helmet)];
        let readings = [at(&base, &steps, 0, &[]), at(&base, &steps, 1, &[])];
        assert_eq!(
            blockers(check(&base, &steps, &readings)),
            vec![Blocker::Requirement {
                slot: "Helmet".to_string(),
                key: "level".to_string(),
                need: 95,
                have: d(90),
                set: None,
            }]
        );
    }

    #[test]
    fn a_unique_cannot_be_equipped_twice_in_one_set() {
        let base = base_with(|fields| {
            fields.gear.insert("Ring 1".to_string(), item("Gold Ring", Rarity::Unique, Some("Example Unique")));
        });
        let steps = vec![equip(None, "Ring 2", item("Gold Ring", Rarity::Unique, Some("Example Unique")))];
        let readings = [at(&base, &steps, 0, &[]), at(&base, &steps, 1, &[])];
        let found = blockers(check(&base, &steps, &readings));
        assert!(
            found.contains(&Blocker::DuplicateUnique {
                set: "1".to_string(),
                name: "Example Unique".to_string(),
            }),
            "{found:?}"
        );
    }

    #[test]
    fn a_unique_without_a_name_is_unresolved_not_passed() {
        let base = base_with(|fields| {
            fields.gear.insert("Ring 1".to_string(), item("Gold Ring", Rarity::Unique, None));
        });
        let steps = vec![equip(None, "Helmet", item("Example Helmet", Rarity::Rare, None))];
        let readings = [at(&base, &steps, 0, &[]), at(&base, &steps, 1, &[])];
        assert_eq!(
            check(&base, &steps, &readings),
            Verdict::Unresolved(Unresolved::UniqueWithoutName {
                instance: "Gold Ring-instance".to_string(),
            })
        );
    }

    #[test]
    fn a_two_handed_weapon_cannot_join_an_off_hand_item() {
        let base = base();
        let steps = vec![equip(Some("1"), MAIN_HAND, item("Example Two-Hander", Rarity::Normal, None))];
        let readings = [at(&base, &steps, 0, &[]), at(&base, &steps, 1, &[])];
        let found = blockers(check(&base, &steps, &readings));
        assert!(found.contains(&Blocker::TwoHanded { set: "1".to_string() }), "{found:?}");
    }

    #[test]
    fn an_equip_that_disables_a_skill_is_refused_but_an_existing_violation_is_not_new() {
        let base = base();
        let steps = vec![equip(None, "Helmet", item("Example Helmet", Rarity::Rare, None))];
        let mut after = at(&base, &steps, 1, &[]);
        after.violations.push("Example Skill is disabled".to_string());
        let readings = [at(&base, &steps, 0, &[]), after];
        assert_eq!(
            blockers(check(&base, &steps, &readings)),
            vec![Blocker::Violation {
                step: "Helmet".to_string(),
                text: "Example Skill is disabled".to_string(),
            }]
        );
        let mut current = at(&base, &steps, 0, &[]);
        current.violations.push("Example Skill is disabled".to_string());
        let mut still = at(&base, &steps, 1, &[]);
        still.violations.push("Example Skill is disabled".to_string());
        assert!(matches!(
            check(&base, &steps, &[current, still]),
            Verdict::Pass { .. }
        ));
    }

    #[test]
    fn an_equip_that_drops_a_retained_augment_is_refused() {
        let base = base();
        let mut helmet = equip(None, "Helmet", item("Example Helmet", Rarity::Rare, None));
        helmet.retained = vec!["Example Augment".to_string()];
        let steps = vec![helmet];
        let readings = [at(&base, &steps, 0, &[]), at(&base, &steps, 1, &[])];
        assert_eq!(
            blockers(check(&base, &steps, &readings)),
            vec![Blocker::MissingAugment {
                slot: "Helmet".to_string(),
                augment: "Example Augment".to_string(),
            }]
        );
    }

    #[test]
    fn permuted_rings_pass_only_in_the_legal_order() {
        let base = base();
        let mut ring_a = item("Gold Ring", Rarity::Rare, None);
        ring_a.requirements.insert("str".to_string(), 100);
        let steps = vec![
            equip(None, "Ring 1", ring_a),
            equip(None, "Ring 2", item("Gold Ring", Rarity::Rare, None)),
        ];
        // Ring 2 grants 60 strength, so ring 1 is legal only after it.
        let readings = [
            at(&base, &steps, 0, &[]),
            at(&base, &steps, 1, &[]),
            at(&base, &steps, 2, &[("str", d(110))]),
            at(&base, &steps, 3, &[("str", d(110))]),
        ];
        assert_eq!(check(&base, &steps, &readings), Verdict::Pass { order: vec![1, 0] });
    }

    #[test]
    fn permuted_rings_fail_when_no_order_meets_the_requirements() {
        let base = base();
        let mut ring_a = item("Gold Ring", Rarity::Rare, None);
        ring_a.requirements.insert("str".to_string(), 100);
        let mut ring_b = item("Gold Ring", Rarity::Rare, None);
        ring_b.requirements.insert("str".to_string(), 100);
        let steps = vec![equip(None, "Ring 1", ring_a), equip(None, "Ring 2", ring_b)];
        let readings = [
            at(&base, &steps, 0, &[]),
            at(&base, &steps, 1, &[]),
            at(&base, &steps, 2, &[]),
            at(&base, &steps, 3, &[]),
        ];
        let found = blockers(check(&base, &steps, &readings));
        for slot in ["Ring 1", "Ring 2"] {
            assert!(
                found.iter().any(|blocker| matches!(
                    blocker,
                    Blocker::Requirement { slot: blocked, .. } if blocked == slot
                )),
                "{slot} should be blocked: {found:?}"
            );
        }
    }

    #[test]
    fn a_quiver_needs_the_ring_that_grants_its_dexterity_first() {
        let base = base();
        let mut quiver = item("Example Quiver", Rarity::Normal, None);
        quiver.requirements.insert("dex".to_string(), 60);
        let steps = vec![
            equip(None, "Quiver", quiver),
            equip(None, "Ring 2", item("Gold Ring", Rarity::Rare, None)),
        ];
        let readings = [
            at(&base, &steps, 0, &[]),
            at(&base, &steps, 1, &[]),
            at(&base, &steps, 2, &[("dex", d(80))]),
            at(&base, &steps, 3, &[("dex", d(80))]),
        ];
        assert_eq!(check(&base, &steps, &readings), Verdict::Pass { order: vec![1, 0] });
    }

    #[test]
    fn a_resistance_just_under_its_cap_fails_and_overcap_may_fall_to_the_cap() {
        let base = base();
        let steps = vec![equip(None, "Helmet", item("Example Helmet", Rarity::Rare, None))];
        let current = [("fire resistance", d(80))];
        let under = [at(&base, &steps, 0, &current), at(&base, &steps, 1, &[("fire resistance", Decimal::new(7499, 2))])];
        assert!(
            blockers(check(&base, &steps, &under)).contains(&Blocker::Limit {
                set: "1".to_string(),
                metric: "fire resistance".to_string(),
                floor: d(75),
                candidate: Decimal::new(7499, 2),
                step: "Helmet".to_string(),
            })
        );
        let at_cap = [at(&base, &steps, 0, &current), at(&base, &steps, 1, &[("fire resistance", d(75))])];
        assert_eq!(check(&base, &steps, &at_cap), Verdict::Pass { order: vec![0] });
    }

    #[test]
    fn an_uncapped_resistance_cannot_fall_below_its_current_value() {
        let base = base();
        let steps = vec![equip(None, "Helmet", item("Example Helmet", Rarity::Rare, None))];
        let current = [("fire resistance", d(43))];
        let falls = [at(&base, &steps, 0, &current), at(&base, &steps, 1, &[("fire resistance", d(42))])];
        assert!(
            blockers(check(&base, &steps, &falls)).contains(&Blocker::Limit {
                set: "1".to_string(),
                metric: "fire resistance".to_string(),
                floor: d(43),
                candidate: d(42),
                step: "Helmet".to_string(),
            })
        );
        let holds = [at(&base, &steps, 0, &current), at(&base, &steps, 1, &current)];
        assert_eq!(check(&base, &steps, &holds), Verdict::Pass { order: vec![0] });
    }

    #[test]
    fn a_boot_roll_cannot_cover_a_character_speed_loss() {
        let base = base();
        let mut boots = item("Example Boots", Rarity::Rare, None);
        boots.raw_mods.push("+10% to Movement Speed".to_string());
        let steps = vec![equip(None, "Boots", boots)];
        let readings = [at(&base, &steps, 0, &[]), at(&base, &steps, 1, &[(MOVEMENT, d(99))])];
        assert!(
            blockers(check(&base, &steps, &readings)).contains(&Blocker::Limit {
                set: "1".to_string(),
                metric: MOVEMENT.to_string(),
                floor: d(100),
                candidate: d(99),
                step: "Boots".to_string(),
            })
        );
    }

    #[test]
    fn effective_health_may_fall_to_95_percent_of_current() {
        let base = base();
        let steps = vec![equip(None, "Helmet", item("Example Helmet", Rarity::Rare, None))];
        let passes = [at(&base, &steps, 0, &[]), at(&base, &steps, 1, &[(EFFECTIVE_HEALTH, d(4579))])];
        assert_eq!(check(&base, &steps, &passes), Verdict::Pass { order: vec![0] });
        let fails = [at(&base, &steps, 0, &[]), at(&base, &steps, 1, &[(EFFECTIVE_HEALTH, d(4578))])];
        assert!(
            blockers(check(&base, &steps, &fails)).contains(&Blocker::Limit {
                set: "1".to_string(),
                metric: EFFECTIVE_HEALTH.to_string(),
                floor: d(4579),
                candidate: d(4578),
                step: "Helmet".to_string(),
            })
        );
    }

    #[test]
    fn maximum_hit_cannot_fall_in_any_set() {
        let base = base();
        let steps = vec![equip(None, "Helmet", item("Example Helmet", Rarity::Rare, None))];
        // Only the second set's maximum hit falls, by one.
        let mut after = at(&base, &steps, 1, &[]);
        after
            .sets
            .iter_mut()
            .find(|entry| entry.set == "2")
            .expect("the reading has set 2")
            .metrics
            .get_mut(MAX_HIT)
            .expect("the reading has maximum hit")
            .candidate = Some(d(1999));
        let readings = [at(&base, &steps, 0, &[]), after];
        assert_eq!(
            blockers(check(&base, &steps, &readings)),
            vec![Blocker::Limit {
                set: "2".to_string(),
                metric: MAX_HIT.to_string(),
                floor: d(2000),
                candidate: d(1999),
                step: "Helmet".to_string(),
            }]
        );
    }

    #[test]
    fn explicit_all_element_and_chaos_floors_are_stricter_than_the_default() {
        let base = base();
        let steps = vec![equip(None, "Helmet", item("Example Helmet", Rarity::Rare, None))];
        let low_fire = [("fire resistance", d(43))];
        let readings = [at(&base, &steps, 0, &low_fire), at(&base, &steps, 1, &low_fire)];
        let all_elements = Limits {
            all_elements: Some(d(60)),
            ..Limits::default()
        };
        let verdict = validate(&base, Some(&rules()), &all_elements, &wallet(), &steps, &readings);
        assert!(
            matches!(verdict, Verdict::Fail(ref listed) if listed.contains(&Blocker::Limit {
                set: "1".to_string(),
                metric: "fire resistance".to_string(),
                floor: d(60),
                candidate: d(43),
                step: "Helmet".to_string(),
            })),
            "{verdict:?}"
        );
        let chaos_readings = [at(&base, &steps, 0, &[]), at(&base, &steps, 1, &[])];
        let chaos = Limits {
            chaos: Some(d(80)),
            ..Limits::default()
        };
        let verdict = validate(&base, Some(&rules()), &chaos, &wallet(), &steps, &chaos_readings);
        assert!(
            matches!(verdict, Verdict::Fail(ref listed) if listed.contains(&Blocker::Limit {
                set: "1".to_string(),
                metric: CHAOS_RESISTANCE.to_string(),
                floor: d(80),
                candidate: d(75),
                step: "Helmet".to_string(),
            })),
            "{verdict:?}"
        );
    }

    #[test]
    fn a_locked_slot_is_refused_alone() {
        let base = base();
        let steps = vec![equip(None, "Helmet", item("Example Helmet", Rarity::Rare, None))];
        let readings = [at(&base, &steps, 0, &[]), at(&base, &steps, 1, &[])];
        let limits = Limits {
            locks: BTreeSet::from(["Helmet".to_string()]),
            ..Limits::default()
        };
        assert_eq!(
            validate(&base, Some(&rules()), &limits, &wallet(), &steps, &readings),
            Verdict::Fail(vec![Blocker::Locked {
                slot: "Helmet".to_string(),
            }])
        );
    }

    #[test]
    fn a_locked_item_is_refused_alone() {
        let base = base();
        let locked = base.fields().gear["Helmet"].instance.clone();
        let mut replacement = item("Example Helmet", Rarity::Rare, None);
        replacement.instance = "Example Replacement".to_string();
        let steps = vec![equip(None, "Helmet", replacement)];
        let readings = [at(&base, &steps, 0, &[]), at(&base, &steps, 1, &[])];
        let limits = Limits {
            item_locks: BTreeSet::from([locked.clone()]),
            ..Limits::default()
        };
        assert_eq!(
            validate(&base, Some(&rules()), &limits, &wallet(), &steps, &readings),
            Verdict::Fail(vec![Blocker::ItemLocked {
                slot: "Helmet".to_string(),
                instance: locked,
            }])
        );
    }

    #[test]
    fn a_forbidden_mod_is_refused_alone() {
        let base = base();
        let mut helmet = item("Example Helmet", Rarity::Rare, None);
        helmet.raw_mods.push("Example forbidden mod".to_string());
        let steps = vec![equip(None, "Helmet", helmet)];
        let readings = [at(&base, &steps, 0, &[]), at(&base, &steps, 1, &[])];
        let limits = Limits {
            forbidden_mods: BTreeSet::from(["Example forbidden mod".to_string()]),
            ..Limits::default()
        };
        assert_eq!(
            validate(&base, Some(&rules()), &limits, &wallet(), &steps, &readings),
            Verdict::Fail(vec![Blocker::ForbiddenMod {
                slot: "Helmet".to_string(),
                text: "Example forbidden mod".to_string(),
            }])
        );
    }

    #[test]
    fn a_slot_price_above_its_cap_is_refused_alone() {
        let base = base();
        let price = |amount: i64| Price {
            amount: d(amount),
            currency: "divine".to_string(),
        };
        let mut helmet = equip(None, "Helmet", item("Example Helmet", Rarity::Rare, None));
        let readings = [at(&base, &[helmet.clone()], 0, &[]), at(&base, &[helmet.clone()], 1, &[])];
        let limits = Limits {
            slot_caps: BTreeMap::from([("Helmet".to_string(), price(10))]),
            ..Limits::default()
        };
        helmet.ask = Ask::Priced(price(12));
        assert_eq!(
            validate(&base, Some(&rules()), &limits, &wallet(), &[helmet.clone()], &readings),
            Verdict::Fail(vec![Blocker::SlotPrice {
                slot: "Helmet".to_string(),
                cap: price(10),
                ask: price(12),
            }])
        );
        helmet.ask = Ask::Priced(price(10));
        assert_eq!(
            validate(&base, Some(&rules()), &limits, &wallet(), &[helmet.clone()], &readings),
            Verdict::Pass { order: vec![0] }
        );
        helmet.ask = Ask::Missing;
        assert_eq!(
            validate(&base, Some(&rules()), &limits, &wallet(), &[helmet.clone()], &readings),
            Verdict::Unresolved(Unresolved::PriceMissing {
                slot: "Helmet".to_string(),
            })
        );
        helmet.ask = Ask::Priced(Price {
            amount: d(1),
            currency: "exalted".to_string(),
        });
        assert_eq!(
            validate(&base, Some(&rules()), &limits, &wallet(), &[helmet], &readings),
            Verdict::Unresolved(Unresolved::PriceCurrency {
                slot: "Helmet".to_string(),
                cap: "divine".to_string(),
                ask: "exalted".to_string(),
            })
        );
    }

    #[test]
    fn a_reading_for_another_tree_cannot_enter_the_default_plan() {
        let base = base();
        let steps = vec![equip(None, "Helmet", item("Example Helmet", Rarity::Rare, None))];
        let other_tree = base_with(|fields| fields.tree = "alternate-tree".to_string());
        let readings = [
            at(&base, &steps, 0, &[]),
            reading(&build_for(&other_tree, &steps, 1), &values(&[])),
        ];
        assert_eq!(
            check(&base, &steps, &readings),
            Verdict::Unresolved(Unresolved::MissingReading {
                combat_key: combat_key(&build_for(&base, &steps, 1)),
            })
        );
    }

    #[test]
    fn unknown_patch_or_base_rules_are_unresolved() {
        let base = base();
        let steps = vec![equip(None, "Helmet", item("Example Helmet", Rarity::Rare, None))];
        let readings = [at(&base, &steps, 0, &[]), at(&base, &steps, 1, &[])];
        assert_eq!(
            validate(&base, None, &Limits::default(), &wallet(), &steps, &readings),
            Verdict::Unresolved(Unresolved::Patch {
                build: PATCH.to_string(),
                rules: None,
            })
        );
        let mut other = rules();
        other.patch = "other-patch".to_string();
        assert_eq!(
            validate(&base, Some(&other), &Limits::default(), &wallet(), &steps, &readings),
            Verdict::Unresolved(Unresolved::Patch {
                build: PATCH.to_string(),
                rules: Some("other-patch".to_string()),
            })
        );
        let mystery = vec![equip(None, "Helmet", item("Mystery Amulet", Rarity::Normal, None))];
        assert_eq!(
            check(&base, &mystery, &readings),
            Verdict::Unresolved(Unresolved::UnknownBase {
                slot: "Helmet".to_string(),
                base: "Mystery Amulet".to_string(),
            })
        );
    }

    #[test]
    fn missing_readings_never_pass() {
        let base = base();
        let steps = vec![equip(None, "Helmet", item("Example Helmet", Rarity::Rare, None))];
        assert_eq!(
            check(&base, &steps, &[]),
            Verdict::Unresolved(Unresolved::MissingReading {
                combat_key: combat_key(&base),
            })
        );
        let readings = [at(&base, &steps, 0, &[]), at(&base, &steps, 1, &[])];
        let mut after = readings[1].clone();
        after.sets.retain(|entry| entry.set == "1");
        assert_eq!(
            check(&base, &steps, &[readings[0].clone(), after]),
            Verdict::Unresolved(Unresolved::MissingMetric {
                set: "2".to_string(),
                metric: MOVEMENT.to_string(),
            })
        );
        let mut no_hit = readings[1].clone();
        no_hit
            .sets
            .iter_mut()
            .find(|entry| entry.set == "2")
            .expect("the reading has set 2")
            .metrics
            .remove(MAX_HIT);
        assert_eq!(
            check(&base, &steps, &[readings[0].clone(), no_hit]),
            Verdict::Unresolved(Unresolved::MissingMetric {
                set: "2".to_string(),
                metric: MAX_HIT.to_string(),
            })
        );
        let mut unsupported = readings[1].clone();
        unsupported.unsupported.push("Example unsupported part".to_string());
        assert_eq!(
            check(&base, &steps, &[readings[0].clone(), unsupported]),
            Verdict::Unresolved(Unresolved::Unsupported {
                text: "Example unsupported part".to_string(),
            })
        );
    }

    #[test]
    fn two_readings_of_one_state_that_disagree_are_unresolved() {
        let base = base();
        let steps = vec![equip(None, "Helmet", item("Example Helmet", Rarity::Rare, None))];
        let readings = [
            at(&base, &steps, 0, &[]),
            at(&base, &steps, 0, &[(EFFECTIVE_HEALTH, d(1))]),
        ];
        assert_eq!(
            check(&base, &steps, &readings),
            Verdict::Unresolved(Unresolved::ConflictingReadings {
                combat_key: combat_key(&base),
            })
        );
    }

    #[test]
    fn a_plan_that_fills_one_slot_twice_or_names_no_set_is_unresolved() {
        let base = base();
        let helmet = || equip(None, "Helmet", item("Example Helmet", Rarity::Rare, None));
        assert_eq!(
            check(&base, &[helmet(), helmet()], &[]),
            Verdict::Unresolved(Unresolved::DuplicateSlot {
                set: None,
                slot: "Helmet".to_string(),
            })
        );
        let unknown = vec![equip(Some("9"), MAIN_HAND, item("Example Sword", Rarity::Normal, None))];
        assert_eq!(
            check(&base, &unknown, &[]),
            Verdict::Unresolved(Unresolved::UnknownSet { set: "9".to_string() })
        );
        // A weapon slot cannot be gear, and a gear slot cannot be in a weapon set.
        let two_hander_in_gear = vec![equip(None, MAIN_HAND, item("Example Two-Hander", Rarity::Normal, None))];
        assert_eq!(
            check(&base, &two_hander_in_gear, &[]),
            Verdict::Unresolved(Unresolved::SlotInWrongSet {
                set: None,
                slot: MAIN_HAND.to_string(),
            })
        );
        let helmet_in_set = vec![equip(Some("1"), "Helmet", item("Example Helmet", Rarity::Rare, None))];
        assert_eq!(
            check(&base, &helmet_in_set, &[]),
            Verdict::Unresolved(Unresolved::SlotInWrongSet {
                set: Some("1".to_string()),
                slot: "Helmet".to_string(),
            })
        );
        let no_sets = base_with(|fields| fields.sets.clear());
        assert_eq!(
            check(&no_sets, &[helmet()], &[]),
            Verdict::Unresolved(Unresolved::NoWeaponSet)
        );
        let too_many: Vec<Step> = (0..=MAX_STEPS)
            .map(|n| equip(None, &format!("Slot {n}"), item("Example Helmet", Rarity::Rare, None)))
            .collect();
        assert_eq!(
            check(&base, &too_many, &[]),
            Verdict::Unresolved(Unresolved::TooManySteps { count: MAX_STEPS + 1 })
        );
    }
}
