//! Reads one experimental version-one guide: a single JSON Build object. The input is untrusted: each
//! limit is checked before the work it bounds. The guide is only read. Nothing is run, fetched or
//! opened, and links and markup stay text.

use serde::Serialize;
use serde_json::{Map, Value};

use crate::domain::digest;
use crate::imports::check_len;

/// Largest guide accepted, in bytes. The check runs before anything is parsed.
const MAX_GUIDE_BYTES: usize = 2 * 1024 * 1024;
/// Deepest JSON nesting accepted. The root object is depth 1.
const MAX_DEPTH: usize = 32;
/// Most array elements and object members accepted across the whole guide.
const MAX_ENTRIES: usize = 10_000;
/// The schema and parser revision. It is part of the fingerprint, so a change in reading gives new fingerprints.
const REVISION: u32 = 1;
/// The highest character level a guide may name. Levels start at 1.
const MAX_LEVEL: u8 = 100;

/// A guide that names only itself. It is not a real guide and holds no game data.
pub const EXAMPLE_GUIDE_JSON: &str = r#"{"name": "Example Guide"}"#;

/// The keys a guide may have. Any other key is a warning, and the rest of the guide is read.
const ROOT_FIELDS: [&str; 8] = [
    "name",
    "author",
    "description",
    "link",
    "ascendancy",
    "passives",
    "skills",
    "inventory_slots",
];
/// The keys of a passive or support object.
const ENTRY_FIELDS: [&str; 3] = ["id", "level_interval", "additional_text"];
/// The keys of a skill object.
const SKILL_FIELDS: [&str; 5] = [
    "id",
    "weapon_set",
    "level_interval",
    "additional_text",
    "support_skills",
];
/// The keys of an inventory slot object.
const SLOT_FIELDS: [&str; 5] = ["inventory_id", "slot_x", "slot_y", "unique_name", "notes"];

/// Why a guide was refused. Each message says what to do next.
#[derive(Debug, PartialEq, Eq)]
pub enum GuideError {
    Empty,
    NotUtf8,
    TooLarge { limit: usize },
    /// The line and column are where the JSON stopped being valid. `eof` means it ended too soon.
    Syntax { line: usize, column: usize, eof: bool },
    TooDeep { limit: usize },
    TooManyEntries { limit: usize },
    NotObject,
    /// The name is missing, not text or blank. The text says which.
    Name(&'static str),
}

impl std::fmt::Display for GuideError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "the guide is empty: copy the whole guide first"),
            Self::NotUtf8 => write!(f, "the guide is not UTF-8 text: save it as UTF-8 and load it again"),
            Self::TooLarge { limit } => {
                write!(f, "the guide is over {limit} bytes: load one guide only")
            }
            Self::Syntax { line, column, eof } => {
                let why = if *eof {
                    "the guide ends before its JSON is complete"
                } else {
                    "the guide JSON has a syntax error"
                };
                write!(f, "line {line}, column {column}: {why}; copy the whole guide again")
            }
            Self::TooDeep { limit } => {
                write!(f, "the guide nests deeper than {limit} levels: simplify it and load it again")
            }
            Self::TooManyEntries { limit } => {
                write!(f, "the guide has more than {limit} entries: split it and load one part at a time")
            }
            Self::NotObject => {
                write!(f, "the guide root is not a JSON object: it must be one Build object")
            }
            Self::Name(why) => write!(
                f,
                "the guide name {why}: give the guide a non-blank \"name\" and load it again"
            ),
        }
    }
}

/// What a guide says. Its digest is the fingerprint, so it holds no diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GuideContent {
    pub revision: u32,
    pub name: String,
    pub author: Option<String>,
    pub description: Option<String>,
    pub link: Option<String>,
    pub ascendancy: Option<String>,
    pub passives: Vec<Entry>,
    pub skills: Vec<Skill>,
    pub slot_hints: Vec<SlotHint>,
}

/// A passive or a support: its ID, and the levels and text the guide gives for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub id: String,
    pub level_interval: Option<Interval>,
    pub additional_text: Option<String>,
}

/// A skill, its weapon set and the supports nested under it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Skill {
    pub id: String,
    pub weapon_set: Option<u8>,
    pub level_interval: Option<Interval>,
    pub additional_text: Option<String>,
    pub supports: Vec<Entry>,
}

/// The levels an entry applies to: one level, or a pair `[from, to]` with `from` no higher than `to`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Interval {
    Level(u8),
    Pair(u8, u8),
}

/// An inventory slot the guide names, kept apart from passives and skills. A coordinate the guide
/// omits is 0.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SlotHint {
    pub inventory_id: String,
    pub slot_x: u32,
    pub slot_y: u32,
    pub unique_name: Option<String>,
    pub notes: Option<String>,
}

/// One part of the guide that was left out or not read. `path` names it, for example
/// `skills[2].support_skills[0].id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Warning {
    pub path: String,
    pub why: String,
}

impl Warning {
    fn new(path: impl Into<String>, why: &str) -> Self {
        Self {
            path: path.into(),
            why: why.to_string(),
        }
    }
}

impl std::fmt::Display for Warning {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}: {}", self.path, self.why)
    }
}

/// A candidate guide. Nothing holds it until the caller chooses to keep it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuideSnapshot {
    /// SHA-256 of the content. Equal content gives an equal fingerprint.
    pub fingerprint: String,
    pub content: GuideContent,
    /// What was left out or not read, each with its path. Not part of the fingerprint.
    pub warnings: Vec<Warning>,
}

/// Reads one guide from the bytes of one file. It changes no state and reads nothing else. On error
/// no guide is returned.
pub fn parse_guide(input: &[u8]) -> Result<GuideSnapshot, GuideError> {
    // check_len refuses only by size, so its one error is the size refusal at this limit.
    check_len(input.len(), MAX_GUIDE_BYTES, "guide")
        .map_err(|_| GuideError::TooLarge { limit: MAX_GUIDE_BYTES })?;
    let text = std::str::from_utf8(input).map_err(|_| GuideError::NotUtf8)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.trim().is_empty() {
        return Err(GuideError::Empty);
    }
    // Before parsing: serde_json refuses nesting past its own limit of 128 with a syntax error, which
    // would send the user to copy the guide again.
    if nests_too_deep(text) {
        return Err(GuideError::TooDeep { limit: MAX_DEPTH });
    }
    let document: Value = serde_json::from_str(text).map_err(|error| GuideError::Syntax {
        line: error.line(),
        column: error.column(),
        eof: error.is_eof(),
    })?;
    let entries = count_entries(&document);
    if entries > MAX_ENTRIES {
        return Err(GuideError::TooManyEntries { limit: MAX_ENTRIES });
    }
    let Value::Object(root) = document else {
        return Err(GuideError::NotObject);
    };
    let mut warnings = Vec::new();
    let content = read_content(&root, &mut warnings)?;
    let fingerprint = digest(&content);
    Ok(GuideSnapshot {
        fingerprint,
        content,
        warnings,
    })
}

/// True when the brackets of `text` nest deeper than `MAX_DEPTH`. Brackets inside strings do not count.
fn nests_too_deep(text: &str) -> bool {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for byte in text.bytes() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'[' | b'{' => {
                    depth += 1;
                    if depth > MAX_DEPTH {
                        return true;
                    }
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    false
}

/// The number of array elements and object members in `value`, at every depth. Its recursion is
/// bounded by `MAX_DEPTH`, which `nests_too_deep` checks before the guide is parsed.
fn count_entries(value: &Value) -> usize {
    match value {
        Value::Array(items) => items.len() + items.iter().map(count_entries).sum::<usize>(),
        Value::Object(members) => {
            members.len() + members.values().map(count_entries).sum::<usize>()
        }
        _ => 0,
    }
}

/// Reads the root object. The name is required. Every other field is optional and is kept only if
/// it reads; a field that does not read is a warning.
fn read_content(
    root: &Map<String, Value>,
    warnings: &mut Vec<Warning>,
) -> Result<GuideContent, GuideError> {
    check_known(root, "", &ROOT_FIELDS, warnings);
    let name = read_name(root)?;
    Ok(GuideContent {
        revision: REVISION,
        name,
        author: keep(optional_text(root, "", "author"), warnings).flatten(),
        description: keep(optional_text(root, "", "description"), warnings).flatten(),
        link: keep(optional_text(root, "", "link"), warnings).flatten(),
        ascendancy: keep(optional_text(root, "", "ascendancy"), warnings).flatten(),
        passives: read_list(root, "", "passives", warnings, read_entry),
        skills: read_list(root, "", "skills", warnings, read_skill),
        slot_hints: read_list(root, "", "inventory_slots", warnings, read_slot),
    })
}

/// The guide name: required, text, and not blank. Each refusal says which.
fn read_name(root: &Map<String, Value>) -> Result<String, GuideError> {
    match root.get("name") {
        None => Err(GuideError::Name("is missing")),
        Some(Value::String(name)) if name.trim().is_empty() => Err(GuideError::Name("is blank")),
        Some(Value::String(name)) => Ok(name.clone()),
        Some(_) => Err(GuideError::Name("is not text")),
    }
}

/// Reads a passive or support: an ID text, or an object with an ID and optional interval and text.
fn read_entry(value: &Value, path: &str, warnings: &mut Vec<Warning>) -> Result<Entry, Warning> {
    match value {
        Value::String(id) => Ok(Entry {
            id: non_blank(id, path)?,
            level_interval: None,
            additional_text: None,
        }),
        Value::Object(map) => {
            check_known(map, path, &ENTRY_FIELDS, warnings);
            let id = required_text(map, path, "id")?;
            // An interval says when the entry applies, so one that does not read drops the entry.
            let level_interval = read_interval(map, path)?;
            let additional_text =
                keep(optional_text(map, path, "additional_text"), warnings).flatten();
            Ok(Entry {
                id,
                level_interval,
                additional_text,
            })
        }
        _ => Err(Warning::new(path, "must be an ID text or an object")),
    }
}

/// Reads a skill: an ID text, or an object that may name its weapon set, interval, text and supports.
fn read_skill(value: &Value, path: &str, warnings: &mut Vec<Warning>) -> Result<Skill, Warning> {
    match value {
        Value::String(id) => Ok(Skill {
            id: non_blank(id, path)?,
            weapon_set: None,
            level_interval: None,
            additional_text: None,
            supports: Vec::new(),
        }),
        Value::Object(map) => {
            check_known(map, path, &SKILL_FIELDS, warnings);
            let id = required_text(map, path, "id")?;
            // A weapon set or interval says where the skill applies, so one that does not read drops it.
            let weapon_set = read_weapon_set(map, path)?;
            let level_interval = read_interval(map, path)?;
            let additional_text =
                keep(optional_text(map, path, "additional_text"), warnings).flatten();
            // Each nested support is read on its own, so one bad support does not drop the skill.
            let supports = read_list(map, path, "support_skills", warnings, read_entry);
            Ok(Skill {
                id,
                weapon_set,
                level_interval,
                additional_text,
                supports,
            })
        }
        _ => Err(Warning::new(path, "must be an ID text or an object")),
    }
}

/// Reads an inventory slot hint. Its inventory ID is required. Coordinates default to 0. A coordinate
/// that does not read drops the hint, since it would show in the wrong place.
fn read_slot(value: &Value, path: &str, warnings: &mut Vec<Warning>) -> Result<SlotHint, Warning> {
    let Value::Object(map) = value else {
        return Err(Warning::new(path, "must be an object with inventory_id"));
    };
    check_known(map, path, &SLOT_FIELDS, warnings);
    Ok(SlotHint {
        inventory_id: required_text(map, path, "inventory_id")?,
        slot_x: read_coordinate(map, path, "slot_x")?,
        slot_y: read_coordinate(map, path, "slot_y")?,
        unique_name: keep(optional_text(map, path, "unique_name"), warnings).flatten(),
        notes: keep(optional_text(map, path, "notes"), warnings).flatten(),
    })
}

/// The weapon set, 0, 1 or 2, kept as the guide gives it. Absent is `None`.
fn read_weapon_set(map: &Map<String, Value>, path: &str) -> Result<Option<u8>, Warning> {
    match map.get("weapon_set") {
        None => Ok(None),
        Some(value) => match value.as_u64() {
            Some(set @ 0..=2) => Ok(Some(set as u8)),
            _ => Err(Warning::new(child_path(path, "weapon_set"), "must be 0, 1 or 2")),
        },
    }
}

/// The level interval: one level, or a pair `[from, to]` with `from` no higher than `to`. Absent is
/// `None`.
fn read_interval(map: &Map<String, Value>, path: &str) -> Result<Option<Interval>, Warning> {
    let Some(value) = map.get("level_interval") else {
        return Ok(None);
    };
    let interval = match value {
        Value::Array(pair) => match pair.as_slice() {
            [from, to] => read_level(from)
                .zip(read_level(to))
                .filter(|(from, to)| from <= to)
                .map(|(from, to)| Interval::Pair(from, to)),
            _ => None,
        },
        single => read_level(single).map(Interval::Level),
    };
    interval.map(Some).ok_or_else(|| {
        Warning::new(
            child_path(path, "level_interval"),
            "must be a level from 1 to 100, or a pair of levels lowest first",
        )
    })
}

/// A character level from 1 to `MAX_LEVEL`, or `None`.
fn read_level(value: &Value) -> Option<u8> {
    value
        .as_u64()
        .and_then(|level| u8::try_from(level).ok())
        .filter(|level| (1..=MAX_LEVEL).contains(level))
}

/// A slot coordinate: a whole number, or 0 when the guide omits it.
fn read_coordinate(map: &Map<String, Value>, path: &str, key: &str) -> Result<u32, Warning> {
    match map.get(key) {
        None => Ok(0),
        Some(value) => value
            .as_u64()
            .and_then(|number| u32::try_from(number).ok())
            .ok_or_else(|| Warning::new(child_path(path, key), "must be a whole number")),
    }
}

/// Reads the list at `key`, keeping each entry that reads. An absent key is an empty list. A value
/// that is not a list is a warning.
fn read_list<T>(
    map: &Map<String, Value>,
    path: &str,
    key: &str,
    warnings: &mut Vec<Warning>,
    read: fn(&Value, &str, &mut Vec<Warning>) -> Result<T, Warning>,
) -> Vec<T> {
    let here = child_path(path, key);
    let items = match map.get(key) {
        None => return Vec::new(),
        Some(Value::Array(items)) => items,
        Some(_) => {
            warnings.push(Warning::new(here, "must be a list"));
            return Vec::new();
        }
    };
    let mut kept = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let entry = read(item, &format!("{here}[{index}]"), warnings);
        if let Some(entry) = keep(entry, warnings) {
            kept.push(entry);
        }
    }
    kept
}

/// Keeps a value that read. A failed read is added to `warnings` and left out.
fn keep<T>(read: Result<T, Warning>, warnings: &mut Vec<Warning>) -> Option<T> {
    match read {
        Ok(value) => Some(value),
        Err(warning) => {
            warnings.push(warning);
            None
        }
    }
}

/// Warns about each key of `map` that is not in `known`. Such a key is not read.
fn check_known(map: &Map<String, Value>, path: &str, known: &[&str], warnings: &mut Vec<Warning>) {
    for key in map.keys().filter(|key| !known.contains(&key.as_str())) {
        warnings.push(Warning::new(child_path(path, key), "is not a known field"));
    }
}

/// The text at `key`, or `None` when the key is absent. A value that is not text is a warning.
fn text_at<'a>(map: &'a Map<String, Value>, path: &str, key: &str) -> Result<Option<&'a str>, Warning> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(Warning::new(child_path(path, key), "must be text")),
    }
}

/// Optional text, kept exactly as written.
fn optional_text(map: &Map<String, Value>, path: &str, key: &str) -> Result<Option<String>, Warning> {
    Ok(text_at(map, path, key)?.map(str::to_string))
}

/// Required text: absent, not text or blank is a warning.
fn required_text(map: &Map<String, Value>, path: &str, key: &str) -> Result<String, Warning> {
    match text_at(map, path, key)? {
        None => Err(Warning::new(child_path(path, key), "is missing")),
        Some(text) => non_blank(text, &child_path(path, key)),
    }
}

/// The text itself, kept exactly as written, unless it is blank.
fn non_blank(text: &str, path: &str) -> Result<String, Warning> {
    if text.trim().is_empty() {
        Err(Warning::new(path, "is blank"))
    } else {
        Ok(text.to_string())
    }
}

/// The path of `key` inside the object at `path`. The root object has an empty path.
fn child_path(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Catches a byte order mark that is not skipped, and a name-only guide that is refused.
    #[test]
    fn name_only_guide_parses_with_and_without_a_bom() {
        for text in [EXAMPLE_GUIDE_JSON.to_string(), format!("\u{feff}{EXAMPLE_GUIDE_JSON}")] {
            let guide = parse_guide(text.as_bytes()).expect("a name-only guide parses");
            assert_eq!(guide.content.name, "Example Guide");
            assert!(guide.content.passives.is_empty());
            assert!(guide.warnings.is_empty(), "{:?}", guide.warnings);
        }
    }

    // Catches a string or object form read wrongly, an interval read from the wrong level or parent,
    // and an omitted field that is not None.
    #[test]
    fn string_and_object_forms_keep_exact_values() {
        let guide = parse_guide(
            br#"{
  "name": "Form Guide",
  "passives": ["100", {"id": "200", "level_interval": 42, "additional_text": "Take early"}],
  "skills": [
    "Fireball",
    {"id": "Cleave", "level_interval": [42, 59], "support_skills": [
      "Support A",
      {"id": "Support B", "level_interval": 60, "additional_text": "After the boss"}
    ]}
  ]
}"#,
        )
        .expect("the forms guide parses");
        assert!(guide.warnings.is_empty(), "{:?}", guide.warnings);
        assert_eq!(
            guide.content.passives,
            vec![
                Entry {
                    id: "100".to_string(),
                    level_interval: None,
                    additional_text: None,
                },
                Entry {
                    id: "200".to_string(),
                    level_interval: Some(Interval::Level(42)),
                    additional_text: Some("Take early".to_string()),
                },
            ]
        );
        assert_eq!(
            guide.content.skills,
            vec![
                Skill {
                    id: "Fireball".to_string(),
                    weapon_set: None,
                    level_interval: None,
                    additional_text: None,
                    supports: Vec::new(),
                },
                Skill {
                    id: "Cleave".to_string(),
                    weapon_set: None,
                    level_interval: Some(Interval::Pair(42, 59)),
                    additional_text: None,
                    supports: vec![
                        Entry {
                            id: "Support A".to_string(),
                            level_interval: None,
                            additional_text: None,
                        },
                        Entry {
                            id: "Support B".to_string(),
                            level_interval: Some(Interval::Level(60)),
                            additional_text: Some("After the boss".to_string()),
                        },
                    ],
                },
            ]
        );
    }

    // Catches a lost weapon set, wrong ring coordinates, a missing default of 0, a dropped named hint,
    // and notes that are trimmed or merged.
    #[test]
    fn weapon_sets_ring_coordinates_and_verbatim_notes_are_kept() {
        let guide = parse_guide(
            br#"{
  "name": "Set Guide",
  "skills": [
    {"id": "Cleave", "weapon_set": 1},
    {"id": "Bow Shot", "weapon_set": 2, "additional_text": "Swap in"}
  ],
  "inventory_slots": [
    {"inventory_id": "Ring 1", "slot_x": 2, "slot_y": 3, "unique_name": "Named Ring", "notes": "  keep  this\tas written  "},
    {"inventory_id": "Ring 2", "unique_name": "Plain"}
  ]
}"#,
        )
        .expect("the set guide parses");
        assert!(guide.warnings.is_empty(), "{:?}", guide.warnings);
        assert_eq!(guide.content.skills[0].weapon_set, Some(1));
        assert_eq!(guide.content.skills[1].weapon_set, Some(2));
        assert_eq!(
            guide.content.slot_hints,
            vec![
                SlotHint {
                    inventory_id: "Ring 1".to_string(),
                    slot_x: 2,
                    slot_y: 3,
                    unique_name: Some("Named Ring".to_string()),
                    notes: Some("  keep  this\tas written  ".to_string()),
                },
                SlotHint {
                    inventory_id: "Ring 2".to_string(),
                    slot_x: 0,
                    slot_y: 0,
                    unique_name: Some("Plain".to_string()),
                    notes: None,
                },
            ]
        );
    }

    // Catches an unknown field or a bad entry reported without its path, a valid sibling dropped with a
    // bad entry, a bad text field dropping its entry or its supports, and a bad scope field (weapon set,
    // interval or coordinate) kept without its scope.
    #[test]
    fn invalid_entries_report_paths_and_keep_valid_siblings() {
        let guide = parse_guide(
            br#"{
  "name": "Bad Guide",
  "colour": "blue",
  "passives": [{"id": "1", "extra": true}, 7, "2", {"id": "3", "additional_text": 5}],
  "skills": [{"id": "A"}, {"level_interval": 5}, {"id": "B", "weapon_set": 3, "support_skills": ["S1"]}, "C",
             {"id": "D", "support_skills": [{"id": "S2", "level_interval": [60, 42]}, "S3"]},
             {"id": "E", "additional_text": 5, "support_skills": ["S4"]}],
  "inventory_slots": [{"inventory_id": "Ring", "slot_x": "left"}, {"inventory_id": "Amulet"}, {"inventory_id": "Belt", "notes": 5}]
}"#,
        )
        .expect("a guide with bad entries still parses");
        let ids: Vec<&str> = guide.content.skills.iter().map(|skill| skill.id.as_str()).collect();
        assert_eq!(ids, ["A", "C", "D", "E"]);
        assert_eq!(guide.content.skills[2].supports.len(), 1);
        assert_eq!(guide.content.skills[2].supports[0].id, "S3");
        assert_eq!(guide.content.skills[3].additional_text, None);
        assert_eq!(guide.content.skills[3].supports[0].id, "S4");
        assert_eq!(guide.content.passives.len(), 3);
        assert_eq!(guide.content.passives[2].id, "3");
        assert_eq!(guide.content.passives[2].additional_text, None);
        assert_eq!(guide.content.slot_hints.len(), 2);
        assert_eq!(guide.content.slot_hints[0].inventory_id, "Amulet");
        assert_eq!(guide.content.slot_hints[1].inventory_id, "Belt");
        assert_eq!(guide.content.slot_hints[1].notes, None);
        let warnings: Vec<String> = guide.warnings.iter().map(ToString::to_string).collect();
        assert_eq!(
            warnings,
            [
                "colour: is not a known field",
                "passives[0].extra: is not a known field",
                "passives[1]: must be an ID text or an object",
                "passives[3].additional_text: must be text",
                "skills[1].id: is missing",
                "skills[2].weapon_set: must be 0, 1 or 2",
                "skills[4].support_skills[0].level_interval: must be a level from 1 to 100, or a pair of levels lowest first",
                "skills[5].additional_text: must be text",
                "inventory_slots[0].slot_x: must be a whole number",
                "inventory_slots[2].notes: must be text",
            ]
        );
    }

    // Catches a blank name, an array root, bad UTF-8 and empty input being read instead of refused.
    #[test]
    fn refused_guides_name_the_problem() {
        assert_eq!(
            parse_guide(br#"{"name": "  "}"#),
            Err(GuideError::Name("is blank"))
        );
        assert_eq!(parse_guide(br#"{"skills": []}"#), Err(GuideError::Name("is missing")));
        assert_eq!(parse_guide(br#"["Example Guide"]"#), Err(GuideError::NotObject));
        assert_eq!(
            parse_guide(b"{\"name\": \"\xff\"}"),
            Err(GuideError::NotUtf8)
        );
        assert_eq!(parse_guide(b" \n"), Err(GuideError::Empty));
    }

    // Catches a syntax error reported with the wrong line or column, and an unfinished guide not
    // marked as ending early.
    #[test]
    fn syntax_errors_give_line_and_column() {
        assert_eq!(
            parse_guide(b"{\n  \"name\": \"Example\",\n  \"skills\": [}\n}"),
            Err(GuideError::Syntax {
                line: 3,
                column: 14,
                eof: false,
            })
        );
        assert_eq!(
            parse_guide(br#"{"name": "A""#),
            Err(GuideError::Syntax {
                line: 1,
                column: 12,
                eof: true,
            })
        );
    }

    // Catches input over the size limit being parsed. Spaces alone would be refused as empty, so only
    // the size check can give TooLarge.
    #[test]
    fn oversized_input_is_refused_before_parsing() {
        let oversized = vec![b' '; MAX_GUIDE_BYTES + 1];
        assert_eq!(
            parse_guide(&oversized),
            Err(GuideError::TooLarge {
                limit: MAX_GUIDE_BYTES,
            })
        );
    }

    // Catches a guide nested past MAX_DEPTH, including past serde_json's own limit of 128 levels (which
    // it would report as a syntax error), or holding more than MAX_ENTRIES being read.
    #[test]
    fn nesting_and_entry_limits_refuse_the_guide() {
        let deep = format!(
            r#"{{"name": "Deep", "x": {}{}}}"#,
            "[".repeat(MAX_DEPTH),
            "]".repeat(MAX_DEPTH)
        );
        assert_eq!(
            parse_guide(deep.as_bytes()),
            Err(GuideError::TooDeep { limit: MAX_DEPTH })
        );
        let deeper = format!(
            r#"{{"name": "Deeper", "x": {}{}}}"#,
            "[".repeat(129),
            "]".repeat(129)
        );
        assert_eq!(
            parse_guide(deeper.as_bytes()),
            Err(GuideError::TooDeep { limit: MAX_DEPTH })
        );
        // The root's two members and the 10000 passives make 10002 entries.
        let wide = format!(
            r#"{{"name": "Wide", "passives": [{}"1"]}}"#,
            r#""1","#.repeat(MAX_ENTRIES - 1)
        );
        assert_eq!(
            parse_guide(wide.as_bytes()),
            Err(GuideError::TooManyEntries {
                limit: MAX_ENTRIES
            })
        );
    }

    // Catches markup or a link being altered, dropped, rejected or opened: each stays the text it was.
    #[test]
    fn markup_and_links_stay_inert_text() {
        let guide = parse_guide(
            br#"{
  "name": "Markup Guide",
  "description": "<script>run()</script> [url=https://example.invalid]go[/url]",
  "link": "https://example.invalid/guide?x=<b>",
  "passives": [{"id": "1", "additional_text": "<img src=x onerror=run()>"}]
}"#,
        )
        .expect("a guide with markup parses");
        assert!(guide.warnings.is_empty(), "{:?}", guide.warnings);
        assert_eq!(
            guide.content.description.as_deref(),
            Some("<script>run()</script> [url=https://example.invalid]go[/url]")
        );
        assert_eq!(
            guide.content.link.as_deref(),
            Some("https://example.invalid/guide?x=<b>")
        );
        assert_eq!(
            guide.content.passives[0].additional_text.as_deref(),
            Some("<img src=x onerror=run()>")
        );
    }

    // Catches duplicate content getting different fingerprints (formatting and a BOM must not matter),
    // and different content getting the same one.
    #[test]
    fn duplicate_content_has_one_fingerprint() {
        let compact = parse_guide(br#"{"name":"Twin","skills":["A"]}"#).expect("compact parses");
        let spaced = "\u{feff}{\n  \"name\": \"Twin\",\n  \"skills\": [ \"A\" ]\n}\n";
        let spaced = parse_guide(spaced.as_bytes()).expect("spaced parses");
        let changed = parse_guide(br#"{"name":"Twin","skills":["B"]}"#).expect("changed parses");
        assert_eq!(spaced.fingerprint, compact.fingerprint);
        assert_ne!(changed.fingerprint, compact.fingerprint);
    }
}
