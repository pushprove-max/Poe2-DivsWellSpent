use std::collections::{BTreeMap, BTreeSet};

use crate::{Selection, selection};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};
use sha2::{Digest, Sha256};

/// What to do with the saved characters and the last key.
#[derive(Debug, PartialEq, Eq)]
pub enum Choice {
    /// Load this saved character without asking.
    Load(Selection),
    /// Ask the user to pick one of these saved characters.
    Pick(Vec<Selection>),
    /// Nothing saved matches: show an empty state that requests an import.
    NeedsImport,
}

/// Picks the character to load from `saved`. The last key wins while it is still saved.
/// Otherwise the candidates share the last key's realm and character, because its league
/// may be stale. With no last key, every saved character is a candidate.
pub fn choose(saved: &[Selection], last: Option<&Selection>) -> Choice {
    if let Some(key) = last
        && saved.contains(key)
    {
        return Choice::Load(key.clone());
    }
    let mut candidates: Vec<Selection> = saved
        .iter()
        .filter(|s| last.is_none_or(|k| s.realm == k.realm && s.character == k.character))
        .cloned()
        .collect();
    if candidates.len() > 1 {
        return Choice::Pick(candidates);
    }
    match candidates.pop() {
        Some(only) => Choice::Load(only),
        None => Choice::NeedsImport,
    }
}

/// The validated key the user switched to, and the choice derived from it.
/// `switch_key` is the only writer, so an old choice is never shown with a new key.
#[derive(Default)]
pub struct KeyState {
    key: Option<Selection>,
    choice: Option<Choice>,
}

impl KeyState {
    pub fn key(&self) -> Option<&Selection> {
        self.key.as_ref()
    }

    pub fn choice(&self) -> Option<&Choice> {
        self.choice.as_ref()
    }

    /// Replaces the key and its choice in one step. Resolving cannot fail here, so nothing
    /// is left half-switched.
    pub fn switch_key(&mut self, saved: &[Selection], key: Selection) {
        self.choice = Some(choose(saved, Some(&key)));
        self.key = Some(key);
    }
}

/// The record version this build reads and writes. Decoding and writing refuse any other version.
pub const RECORD_VERSION: u32 = 1;

/// The engine name the example's keys use. It stands in for the pinned calculation engine.
pub const EXAMPLE_ENGINE: &str = "example-engine";

/// Checks a record version against `RECORD_VERSION`.
fn checked_version(found: u32) -> Result<u32, String> {
    if found == RECORD_VERSION {
        Ok(found)
    } else {
        Err(format!("unsupported record version {found}, expected {RECORD_VERSION}"))
    }
}

/// Decodes a record version and refuses any value other than `RECORD_VERSION`.
fn current_version<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let found = u32::deserialize(deserializer)?;
    checked_version(found).map_err(de::Error::custom)
}

/// Writes a record version, and refuses one that `current_version` would refuse to read.
fn write_current_version<S: Serializer>(version: &u32, serializer: S) -> Result<S::Ok, S::Error> {
    checked_version(*version).map_err(ser::Error::custom)?;
    version.serialize(serializer)
}

/// SHA-256 of the canonical JSON of `fields`, as lowercase hex. Struct fields serialize in
/// declaration order and maps are sorted, so equal fields always give the same digest.
pub fn digest<T: Serialize>(fields: &T) -> String {
    // The digested values hold only strings, integers, decimals, options, vectors, sorted maps and
    // enums, never a versioned record, so serialization cannot fail.
    let json = serde_json::to_vec(fields).expect("record fields serialize to JSON");
    format!("{:x}", Sha256::digest(json))
}

/// Item rarity as the game shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rarity {
    Normal,
    Magic,
    Rare,
    Unique,
}

/// One socket on an item. `color` is the socket's colour letter, or `None` when the text does not
/// give one. `contents` is the socketed gem or rune, or `None` when empty.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Socket {
    pub group: u32,
    pub color: Option<char>,
    pub contents: Option<String>,
}

/// An item as the import kept it. Mods stay as raw text and the art is a reference only. `name`
/// is the rare or unique name, and `None` for normal and magic items.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub instance: String,
    pub rarity: Rarity,
    pub name: Option<String>,
    pub base: String,
    /// Every `Variant:` line in the order the item text gives them. Empty when there is none.
    pub variants: Vec<String>,
    pub raw_mods: Vec<String>,
    pub quality: u32,
    pub corrupted: bool,
    pub requirements: BTreeMap<String, u32>,
    pub augments: Vec<String>,
    pub sockets: Vec<Socket>,
    pub art: Option<String>,
}

/// One weapon set, keyed by its ID. A build's second set is its alternate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WeaponSet {
    pub id: String,
    pub weapons: BTreeMap<String, Item>,
}

/// A gem as the export gives it. Level and quality are `None` when the export does not give them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gem {
    pub name: String,
    pub level: Option<u8>,
    pub quality: Option<u32>,
}

/// A skill gem with its supports. `main` marks the skill the build is read by.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skill {
    pub gem: Gem,
    pub supports: Vec<Gem>,
    pub main: bool,
}

/// The fields of a build snapshot. Equipped items are keyed by slot ID; weapon sets are in `sets`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildFields {
    pub id: String,
    pub source: String,
    pub selection: Selection,
    pub level: u8,
    pub class: String,
    pub patch: String,
    pub tree: String,
    pub gear: BTreeMap<String, Item>,
    pub sets: Vec<WeaponSet>,
    pub passives: BTreeSet<u32>,
    pub skills: Vec<Skill>,
    pub assumptions: BTreeMap<String, String>,
    pub time: u64,
}

/// An immutable build snapshot. `new` sets `hash` from `engine` and `fields`, and nothing changes
/// them afterwards.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BuildSnapshot {
    version: u32,
    engine: String,
    hash: String,
    fields: BuildFields,
}

/// The stored form of a build snapshot. Decoding checks its version and its hash.
#[derive(Deserialize)]
struct StoredBuildSnapshot {
    #[serde(deserialize_with = "current_version")]
    version: u32,
    engine: String,
    hash: String,
    fields: BuildFields,
}

impl<'de> Deserialize<'de> for BuildSnapshot {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let stored = StoredBuildSnapshot::deserialize(deserializer)?;
        let expected = build_hash(&stored.engine, &stored.fields);
        if stored.hash != expected {
            return Err(de::Error::custom(format!(
                "build hash {} does not match its engine and fields (expected {expected})",
                stored.hash
            )));
        }
        Ok(Self {
            version: stored.version,
            engine: stored.engine,
            hash: stored.hash,
            fields: stored.fields,
        })
    }
}

/// The inputs of a build hash, in the order they are hashed.
#[derive(Serialize)]
struct BuildHashInput<'a> {
    engine: &'a str,
    fields: &'a BuildFields,
}

fn build_hash(engine: &str, fields: &BuildFields) -> String {
    digest(&BuildHashInput { engine, fields })
}

impl BuildSnapshot {
    pub fn new(engine: &str, fields: BuildFields) -> Self {
        Self {
            version: RECORD_VERSION,
            engine: engine.to_string(),
            hash: build_hash(engine, &fields),
            fields,
        }
    }

    pub fn hash(&self) -> &str {
        &self.hash
    }

    /// The validated selection this snapshot was taken for.
    pub fn selection(&self) -> &Selection {
        &self.fields.selection
    }

    /// The calculation engine the snapshot was taken with.
    pub fn engine(&self) -> &str {
        &self.engine
    }

    /// The snapshot's fields, including each item's raw mod text.
    pub fn fields(&self) -> &BuildFields {
        &self.fields
    }
}

/// An amount of one currency. Decimal scale is kept, so "12.50" stays two places.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Price {
    pub amount: Decimal,
    pub currency: String,
}

/// Whether a listing sells by contact or by Instant Buyout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ListingKind {
    Contact,
    InstantBuyout,
}

/// What the source showed when it was observed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Availability {
    Available,
    Sold,
    Removed,
}

/// One item listing from a source. `observed_at` is Unix seconds in UTC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing {
    #[serde(serialize_with = "write_current_version", deserialize_with = "current_version")]
    pub version: u32,
    pub source: String,
    pub id: String,
    pub league: String,
    pub item: Item,
    pub ask: Price,
    pub observed_at: u64,
    pub url: String,
    pub kind: ListingKind,
    pub availability: Availability,
}

/// A guide revision that a goal is bound to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuideBinding {
    pub guide: String,
    pub revision: u32,
}

/// What a search is asked to improve. Weights and constraints are keyed by name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchGoal {
    #[serde(serialize_with = "write_current_version", deserialize_with = "current_version")]
    pub version: u32,
    pub encounter: String,
    pub objective: String,
    pub weights: BTreeMap<String, Decimal>,
    pub constraints: BTreeMap<String, Decimal>,
    /// Slot IDs the plan must not change.
    pub locks: BTreeSet<String>,
    /// Slot IDs the search may change.
    pub slots: BTreeSet<String>,
    pub guide: Option<GuideBinding>,
    pub limit: u32,
    /// Manual exchange rates, keyed by currency.
    pub rates: BTreeMap<String, Decimal>,
    pub budget: Option<Price>,
}

/// One metric before and after a change. `None` means the engine did not report that value.
/// Unknown fields are refused, so a changed adapter reply is noticed rather than dropped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricPair {
    pub original: Option<Decimal>,
    pub candidate: Option<Decimal>,
}

/// Paired metrics for one weapon set, keyed by metric name. Unknown names are kept as given;
/// unknown fields of the set itself are refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetMetrics {
    pub set: String,
    pub metrics: BTreeMap<String, MetricPair>,
}

/// A whole-loadout result. Its two keys identify the simulation inputs and the price inputs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evaluation {
    #[serde(serialize_with = "write_current_version", deserialize_with = "current_version")]
    pub version: u32,
    pub engine: String,
    pub combat_key: String,
    pub price_key: String,
    pub sets: Vec<SetMetrics>,
    pub violations: Vec<String>,
    pub unsupported: Vec<String>,
    pub warnings: Vec<String>,
}

/// One equip action: put the listing into the slot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub slot: String,
    pub listing: String,
}

/// How many candidates the search evaluated out of the pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    pub evaluated: u64,
    pub candidates: u64,
}

/// A reversible plan of buys and equips, with totals before and after.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    #[serde(serialize_with = "write_current_version", deserialize_with = "current_version")]
    pub version: u32,
    pub build_hash: String,
    pub slots: Vec<String>,
    pub keeps: Vec<String>,
    /// Listing IDs in purchase order.
    pub buy: Vec<String>,
    /// Equip actions in the order they must run.
    pub equip: Vec<PlanStep>,
    pub original: BTreeMap<String, Decimal>,
    pub deltas: BTreeMap<String, Decimal>,
    /// Labels of the runner-up plans kept for comparison.
    pub alternatives: Vec<String>,
    pub coverage: Coverage,
    pub time: u64,
}

/// The inputs a calculation reads. Kept apart from the snapshot's id, source, time and hash.
#[derive(Serialize)]
pub struct CombatInput<'a> {
    engine: &'a str,
    selection: &'a Selection,
    level: u8,
    class: &'a str,
    patch: &'a str,
    tree: &'a str,
    gear: BTreeMap<&'a str, CombatItem<'a>>,
    sets: Vec<CombatSet<'a>>,
    passives: &'a BTreeSet<u32>,
    skills: &'a [Skill],
    assumptions: &'a BTreeMap<String, String>,
}

/// An item's simulation inputs. `instance` and `art` are left out: they name or show the item
/// and do not change a calculation.
#[derive(Serialize)]
struct CombatItem<'a> {
    rarity: Rarity,
    base: &'a str,
    variants: &'a [String],
    raw_mods: &'a [String],
    quality: u32,
    corrupted: bool,
    requirements: &'a BTreeMap<String, u32>,
    augments: &'a [String],
    sockets: &'a [Socket],
}

impl<'a> From<&'a Item> for CombatItem<'a> {
    fn from(item: &'a Item) -> Self {
        Self {
            rarity: item.rarity,
            base: &item.base,
            variants: &item.variants,
            raw_mods: &item.raw_mods,
            quality: item.quality,
            corrupted: item.corrupted,
            requirements: &item.requirements,
            augments: &item.augments,
            sockets: &item.sockets,
        }
    }
}

/// The simulation inputs of each item in a slot map.
fn combat_items(items: &BTreeMap<String, Item>) -> BTreeMap<&str, CombatItem<'_>> {
    items
        .iter()
        .map(|(slot, item)| (slot.as_str(), CombatItem::from(item)))
        .collect()
}

/// A weapon set's simulation inputs. Its items are given as `combat_items` gives them.
#[derive(Serialize)]
struct CombatSet<'a> {
    id: &'a str,
    weapons: BTreeMap<&'a str, CombatItem<'a>>,
}

impl<'a> From<&'a WeaponSet> for CombatSet<'a> {
    fn from(set: &'a WeaponSet) -> Self {
        Self {
            id: &set.id,
            weapons: combat_items(&set.weapons),
        }
    }
}

/// The simulation inputs of a build under the engine its snapshot was made with. These are the
/// only fields the calculation worker receives: no instance, art, snapshot id, source, time or hash.
pub fn combat_input(build: &BuildSnapshot) -> CombatInput<'_> {
    let fields = &build.fields;
    CombatInput {
        engine: &build.engine,
        selection: &fields.selection,
        level: fields.level,
        class: &fields.class,
        patch: &fields.patch,
        tree: &fields.tree,
        gear: combat_items(&fields.gear),
        sets: fields.sets.iter().map(CombatSet::from).collect(),
        passives: &fields.passives,
        skills: &fields.skills,
        assumptions: &fields.assumptions,
    }
}

/// Simulation identity of a build. Price, availability and budget are not inputs.
pub fn combat_key(build: &BuildSnapshot) -> String {
    digest(&combat_input(build))
}

/// The inputs that set how a listing ranks by price.
#[derive(Serialize)]
struct PriceInput<'a> {
    source: &'a str,
    id: &'a str,
    league: &'a str,
    ask: &'a Price,
    availability: Availability,
    budget: Option<&'a Price>,
    rates: &'a BTreeMap<String, Decimal>,
}

/// Price identity of a listing under a goal's budget and rates. It never reads the build.
pub fn price_key(listing: &Listing, goal: &SearchGoal) -> String {
    digest(&PriceInput {
        source: &listing.source,
        id: &listing.id,
        league: &listing.league,
        ask: &listing.ask,
        availability: listing.availability,
        budget: goal.budget.as_ref(),
        rates: &goal.rates,
    })
}

/// Synthetic records for the offline example. None of it is game data or a real character.
pub struct Example {
    pub build: BuildSnapshot,
    pub listing: Listing,
    pub goal: SearchGoal,
    pub evaluation: Evaluation,
    pub plan: Plan,
}

/// A sample item with one filled socket and one empty socket.
fn sample_item(instance: &str, base: &str) -> Item {
    Item {
        instance: instance.to_string(),
        rarity: Rarity::Rare,
        name: None,
        base: base.to_string(),
        variants: Vec::new(),
        raw_mods: vec!["Example mod".to_string()],
        quality: 20,
        corrupted: false,
        requirements: BTreeMap::from([("level".to_string(), 60)]),
        augments: vec!["Example augment".to_string()],
        sockets: vec![
            Socket {
                group: 1,
                color: Some('R'),
                contents: Some("Example gem".to_string()),
            },
            Socket {
                group: 1,
                color: Some('G'),
                contents: None,
            },
        ],
        art: Some("example-art-1".to_string()),
    }
}

pub fn example() -> Example {
    let chosen = selection("Local", "Example League", "Example Character")
        .expect("example selection is not blank");
    let build = BuildSnapshot::new(EXAMPLE_ENGINE, BuildFields {
        id: "example-build".to_string(),
        source: "example".to_string(),
        selection: chosen,
        level: 90,
        class: "Example Class".to_string(),
        patch: "example-patch".to_string(),
        tree: "example-tree".to_string(),
        gear: BTreeMap::from([(
            "helmet".to_string(),
            sample_item("example-helmet-1", "Example Helmet"),
        )]),
        sets: vec![
            WeaponSet {
                id: "main".to_string(),
                weapons: BTreeMap::from([(
                    "weapon".to_string(),
                    sample_item("example-sword-1", "Example Sword"),
                )]),
            },
            WeaponSet {
                id: "alternate".to_string(),
                weapons: BTreeMap::from([(
                    "weapon".to_string(),
                    sample_item("example-bow-1", "Example Bow"),
                )]),
            },
        ],
        passives: BTreeSet::from([1001, 1002]),
        skills: vec![Skill {
            gem: Gem {
                name: "Example Skill".to_string(),
                level: None,
                quality: None,
            },
            supports: vec![Gem {
                name: "Example Support".to_string(),
                level: None,
                quality: None,
            }],
            main: true,
        }],
        assumptions: BTreeMap::from([
            ("enemy_level".to_string(), "84".to_string()),
            ("enemy_resistance".to_string(), "75".to_string()),
        ]),
        time: 1_800_000_000,
    });
    let listing = Listing {
        version: RECORD_VERSION,
        source: "example".to_string(),
        id: "example-listing-1".to_string(),
        league: "Example League".to_string(),
        item: sample_item("example-bow-2", "Example Bow"),
        ask: Price {
            amount: Decimal::new(1250, 2),
            currency: "exalted".to_string(),
        },
        observed_at: 1_800_000_100,
        url: "https://example.invalid/listing/example-listing-1".to_string(),
        kind: ListingKind::InstantBuyout,
        availability: Availability::Available,
    };
    let goal = SearchGoal {
        version: RECORD_VERSION,
        encounter: "example-boss".to_string(),
        objective: "example-objective".to_string(),
        weights: BTreeMap::from([("life".to_string(), Decimal::new(5, 1))]),
        constraints: BTreeMap::from([("movement".to_string(), Decimal::new(35, 0))]),
        locks: BTreeSet::from(["helmet".to_string()]),
        slots: BTreeSet::from(["weapon".to_string()]),
        guide: Some(GuideBinding {
            guide: "example-guide".to_string(),
            revision: 2,
        }),
        limit: 100,
        rates: BTreeMap::from([("divine".to_string(), Decimal::new(500, 0))]),
        budget: Some(Price {
            amount: Decimal::new(5000, 2),
            currency: "exalted".to_string(),
        }),
    };
    let evaluation = Evaluation {
        version: RECORD_VERSION,
        engine: EXAMPLE_ENGINE.to_string(),
        combat_key: combat_key(&build),
        price_key: price_key(&listing, &goal),
        sets: vec![SetMetrics {
            set: "main".to_string(),
            metrics: BTreeMap::from([
                (
                    "life".to_string(),
                    MetricPair {
                        original: Some(Decimal::new(4000, 0)),
                        candidate: Some(Decimal::new(4200, 0)),
                    },
                ),
                (
                    "mystery_stat".to_string(),
                    MetricPair {
                        original: None,
                        candidate: None,
                    },
                ),
            ]),
        }],
        violations: Vec::new(),
        unsupported: vec!["example-mechanic".to_string()],
        warnings: Vec::new(),
    };
    let plan = Plan {
        version: RECORD_VERSION,
        build_hash: build.hash().to_string(),
        slots: vec!["weapon".to_string()],
        keeps: vec!["helmet".to_string()],
        buy: vec!["example-listing-1".to_string()],
        equip: vec![PlanStep {
            slot: "weapon".to_string(),
            listing: "example-listing-1".to_string(),
        }],
        original: BTreeMap::from([("life".to_string(), Decimal::new(4000, 0))]),
        deltas: BTreeMap::from([("life".to_string(), Decimal::new(200, 0))]),
        alternatives: vec!["example-alternative".to_string()],
        coverage: Coverage {
            evaluated: 10,
            candidates: 100,
        },
        time: 1_800_000_200,
    };
    Example {
        build,
        listing,
        goal,
        evaluation,
        plan,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;
    use serde_json::json;

    fn key(realm: &str, league: &str, character: &str) -> Selection {
        selection(realm, league, character).expect("test keys are not blank")
    }

    // Catches loading the first saved entry with the same name instead of the last key.
    #[test]
    fn choose_loads_the_last_key_when_two_characters_share_a_name() {
        let saved = [key("Local", "League A", "Bob"), key("Local", "League B", "Bob")];
        let last = key("Local", "League B", "Bob");
        assert_eq!(
            choose(&saved, Some(&last)),
            Choice::Load(key("Local", "League B", "Bob"))
        );
    }

    // Catches auto-loading the first match when the last key is stale.
    #[test]
    fn choose_lists_both_matches_for_a_stale_key() {
        let saved = [key("Local", "League A", "Bob"), key("Local", "League B", "Bob")];
        let stale = key("Local", "League C", "Bob");
        assert_eq!(
            choose(&saved, Some(&stale)),
            Choice::Pick(vec![
                key("Local", "League A", "Bob"),
                key("Local", "League B", "Bob"),
            ])
        );
    }

    // Catches treating a stale key as no match, which would request an import for one saved match.
    #[test]
    fn choose_loads_a_sole_match_for_a_stale_key() {
        let saved = [key("Local", "League B", "Bob")];
        let stale = key("Local", "League C", "Bob");
        assert_eq!(
            choose(&saved, Some(&stale)),
            Choice::Load(key("Local", "League B", "Bob"))
        );
    }

    // Catches inventing a default character or an empty picker when nothing is saved.
    #[test]
    fn choose_requests_import_for_empty_input() {
        assert_eq!(choose(&[], None), Choice::NeedsImport);
    }

    // Catches matching a saved character from another realm.
    #[test]
    fn choose_ignores_characters_from_another_realm() {
        let saved = [key("Other", "League B", "Bob")];
        let stale = key("Local", "League C", "Bob");
        assert_eq!(choose(&saved, Some(&stale)), Choice::NeedsImport);
    }

    // Catches keeping the old choice visible after a switch to a key with no match.
    #[test]
    fn switch_key_replaces_the_old_choice_when_the_new_key_has_no_match() {
        let saved = [key("Local", "League A", "Bob")];
        let mut state = KeyState::default();
        state.switch_key(&saved, key("Local", "League A", "Bob"));
        assert_eq!(
            state.choice(),
            Some(&Choice::Load(key("Local", "League A", "Bob")))
        );
        state.switch_key(&saved, key("Local", "League B", "Carol"));
        assert_eq!(state.key(), Some(&key("Local", "League B", "Carol")));
        assert_eq!(state.choice(), Some(&Choice::NeedsImport));
    }

    fn round_trip<T: Serialize + DeserializeOwned>(value: &T) -> T {
        let json = serde_json::to_string(value).expect("test records serialize");
        serde_json::from_str(&json).expect("test records decode")
    }

    // Catches a dropped socket, a lost weapon set, a decimal read back as a float (which drops
    // its scale) and an unknown metric discarded on decode.
    #[test]
    fn synthetic_records_round_trip_keeping_sockets_alternate_set_decimal_scale_and_unknown_metrics() {
        let ex = example();
        let build = round_trip(&ex.build);
        assert_eq!(build, ex.build);
        assert_eq!(
            build.fields.gear["helmet"].sockets,
            vec![
                Socket {
                    group: 1,
                    color: Some('R'),
                    contents: Some("Example gem".to_string()),
                },
                Socket {
                    group: 1,
                    color: Some('G'),
                    contents: None,
                },
            ]
        );
        assert_eq!(build.fields.sets[1].id, "alternate");
        let listing = round_trip(&ex.listing);
        assert_eq!(listing, ex.listing);
        assert_eq!(listing.ask.amount.to_string(), "12.50");
        assert_eq!(round_trip(&ex.goal), ex.goal);
        let evaluation = round_trip(&ex.evaluation);
        assert_eq!(evaluation, ex.evaluation);
        assert!(evaluation.sets[0].metrics.contains_key("mystery_stat"));
        assert_eq!(round_trip(&ex.plan), ex.plan);
    }

    fn assert_refuses_version_2<T: DeserializeOwned + std::fmt::Debug>(record: &impl Serialize) {
        let mut json = serde_json::to_value(record).expect("test records serialize");
        json["version"] = json!(2);
        let error = serde_json::from_value::<T>(json).expect_err("version 2 must be refused");
        assert!(
            error.to_string().contains("unsupported record version 2"),
            "{error}"
        );
    }

    // Catches a versioned record whose version is not checked when it is decoded.
    #[test]
    fn decoding_refuses_a_record_version_it_does_not_read() {
        let ex = example();
        assert_refuses_version_2::<BuildSnapshot>(&ex.build);
        assert_refuses_version_2::<Listing>(&ex.listing);
        assert_refuses_version_2::<SearchGoal>(&ex.goal);
        assert_refuses_version_2::<Evaluation>(&ex.evaluation);
        assert_refuses_version_2::<Plan>(&ex.plan);
    }

    fn assert_refuses_to_write<T: Serialize>(record: &T) {
        let error = serde_json::to_string(record).expect_err("version 2 must not be written");
        assert!(
            error.to_string().contains("unsupported record version 2"),
            "{error}"
        );
    }

    // Catches a record with a version it does not read being written, which leaves a file that
    // cannot be read back.
    #[test]
    fn writing_refuses_a_record_version_it_does_not_read() {
        let ex = example();
        let mut listing = ex.listing.clone();
        listing.version = 2;
        assert_refuses_to_write(&listing);
        let mut goal = ex.goal.clone();
        goal.version = 2;
        assert_refuses_to_write(&goal);
        let mut evaluation = ex.evaluation.clone();
        evaluation.version = 2;
        assert_refuses_to_write(&evaluation);
        let mut plan = ex.plan.clone();
        plan.version = 2;
        assert_refuses_to_write(&plan);
    }

    // Catches a stored build hash that no longer matches its fields, which keeps a stale identity.
    #[test]
    fn decoding_refuses_a_build_hash_that_does_not_match_its_fields() {
        let mut json = serde_json::to_value(&example().build).expect("test records serialize");
        json["fields"]["level"] = json!(91);
        let error = serde_json::from_value::<BuildSnapshot>(json)
            .expect_err("a stale build hash must be refused");
        assert!(error.to_string().contains("does not match"), "{error}");
    }

    // Catches a simulation input the key leaves out: each edit must move the key.
    #[test]
    fn combat_key_changes_with_each_simulation_input() {
        let base = example().build;
        let original = combat_key(&base);
        let other_engine = BuildSnapshot::new("other-engine", base.fields.clone());
        assert_ne!(
            combat_key(&other_engine),
            original,
            "combat_key ignored the engine"
        );
        type Edit = fn(&mut BuildFields);
        let edits: [(&str, Edit); 12] = [
            ("patch", |f| f.patch = "other-patch".to_string()),
            ("tree", |f| f.tree = "other-tree".to_string()),
            ("selection", |f| {
                f.selection = selection("Local", "Other League", "Example Character")
                    .expect("test keys are not blank")
            }),
            ("socket contents", |f| {
                f.gear.get_mut("helmet").expect("example helmet").sockets[1].contents =
                    Some("Other gem".to_string())
            }),
            ("socket colour", |f| {
                f.gear.get_mut("helmet").expect("example helmet").sockets[1].color = Some('B')
            }),
            ("passives", |f| {
                f.passives.remove(&1002);
            }),
            ("skill", |f| f.skills[0].gem.name = "Other skill".to_string()),
            ("skill level", |f| f.skills[0].gem.level = Some(2)),
            ("config", |f| {
                f.assumptions
                    .insert("enemy_level".to_string(), "85".to_string());
            }),
            ("gear slot", |f| {
                f.gear.remove("helmet");
            }),
            ("alternate set", |f| f.sets[1].weapons.clear()),
            ("level", |f| f.level = 91),
        ];
        for (input, edit) in edits {
            let mut fields = base.fields.clone();
            edit(&mut fields);
            let changed = BuildSnapshot::new(EXAMPLE_ENGINE, fields);
            assert_ne!(
                combat_key(&changed),
                original,
                "combat_key ignored {input}"
            );
        }
    }

    // Catches a key that depends on map insertion order or on the snapshot's id, source or time.
    #[test]
    fn combat_key_matches_reordered_maps_and_ignores_snapshot_metadata() {
        let base = example().build;
        let original = combat_key(&base);
        let mut fields = base.fields.clone();
        fields.assumptions = [("enemy_resistance", "75"), ("enemy_level", "84")]
            .into_iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        fields.id = "other-id".to_string();
        fields.source = "other-source".to_string();
        fields.time += 60;
        assert_eq!(
            combat_key(&BuildSnapshot::new(EXAMPLE_ENGINE, fields)),
            original
        );
    }

    // Catches an item's art or instance in the key: a presentation change would drop a valid
    // simulation.
    #[test]
    fn combat_key_ignores_item_art_and_instance() {
        let base = example().build;
        let original = combat_key(&base);
        let mut fields = base.fields.clone();
        let helmet = fields.gear.get_mut("helmet").expect("example helmet");
        helmet.art = Some("example-art-2".to_string());
        helmet.instance = "example-helmet-2".to_string();
        assert_eq!(
            combat_key(&BuildSnapshot::new(EXAMPLE_ENGINE, fields)),
            original,
            "combat_key read the art or instance"
        );
    }

    // Catches a build hash that ignores the engine, which would give equal builds under two
    // engines one identity.
    #[test]
    fn build_hash_changes_with_the_engine() {
        let base = example().build;
        let other_engine = BuildSnapshot::new("other-engine", base.fields.clone());
        assert_ne!(
            other_engine.hash(),
            base.hash(),
            "build hash ignored the engine"
        );
    }

    // Catches a price input the price key leaves out. combat_key takes no listing or goal,
    // so price, availability and budget cannot reach it.
    #[test]
    fn price_key_changes_with_price_availability_and_budget_only() {
        let ex = example();
        let original = price_key(&ex.listing, &ex.goal);
        let mut listing = ex.listing.clone();
        listing.ask.amount = Decimal::new(1300, 2);
        assert_ne!(
            price_key(&listing, &ex.goal),
            original,
            "price_key ignored the ask"
        );
        let mut listing = ex.listing.clone();
        listing.availability = Availability::Sold;
        assert_ne!(
            price_key(&listing, &ex.goal),
            original,
            "price_key ignored availability"
        );
        let mut goal = ex.goal.clone();
        goal.budget = Some(Price {
            amount: Decimal::new(6000, 2),
            currency: "exalted".to_string(),
        });
        assert_ne!(
            price_key(&ex.listing, &goal),
            original,
            "price_key ignored the budget"
        );
    }
}
