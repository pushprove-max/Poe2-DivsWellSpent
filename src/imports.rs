//! Reads a PoB 2 export or one copied item into drafts. The input is untrusted: each limit is
//! checked before the work it bounds, and nothing is run, fetched or written.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

use base64::Engine;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use flate2::read::ZlibDecoder;
use quick_xml::Reader;
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesRef, BytesStart, Event};

use crate::Selection;
use crate::domain::{BuildFields, BuildSnapshot, Gem, Item, Rarity, Skill, Socket, WeaponSet};

/// Largest PoB code accepted, in bytes.
const MAX_CODE_BYTES: usize = 4 * 1024 * 1024;
/// Largest XML accepted, raw or inflated from a code, in bytes.
const MAX_XML_BYTES: usize = 16 * 1024 * 1024;
/// Largest copied item accepted, in bytes.
const MAX_ITEM_BYTES: usize = 64 * 1024;
/// Deepest element nesting accepted. The root is depth 1.
const MAX_XML_DEPTH: usize = 64;
/// The only root element a PoB 2 export may have.
const POB2_ROOT: &str = "PathOfBuilding2";
/// Socket colours the game shows.
const SOCKET_COLOURS: &str = "RGBWAD";
/// Requirement lines an item may carry, as the game labels them.
const REQUIREMENTS: [&str; 5] = ["Level", "Str", "Dex", "Int", "Spirit"];

/// URL-safe base64, padded or not, as PoB writes its codes.
const CODE_ENCODING: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Whether an import is the build the player wears or a target they want to reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Equipped,
    Target,
}

/// Why an import was refused. Each message says what to do next.
#[derive(Debug, PartialEq, Eq)]
pub enum ImportError {
    Empty,
    NotUtf8,
    TooLarge { what: &'static str, limit: usize },
    BadEncoding(String),
    WrongRoot(String),
    Refused(&'static str),
    TooDeep,
    Malformed { line: usize, why: String },
    Missing(String),
    Unknown(&'static str),
    Unsupported(String),
    Unbound,
    TargetDraft,
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "the paste is empty: copy the PoB code or the item text first"),
            Self::NotUtf8 => write!(f, "the paste is not UTF-8 text: copy it again as plain text"),
            Self::TooLarge { what, limit } => {
                write!(f, "the {what} is over {limit} bytes: copy one build or one item only")
            }
            Self::BadEncoding(why) => {
                write!(f, "the PoB code could not be decoded ({why}): copy the whole code again")
            }
            Self::WrongRoot(found) => {
                write!(f, "the XML root is <{found}>, not <PathOfBuilding2>: export the build from PoB 2")
            }
            Self::Refused(what) => {
                write!(f, "{what} is refused: export the build again without editing it")
            }
            Self::TooDeep => {
                write!(f, "the XML nests deeper than {MAX_XML_DEPTH} levels: export the build again")
            }
            Self::Malformed { line, why } => {
                write!(f, "line {line}: {why}; copy it again without editing it")
            }
            Self::Missing(what) => write!(f, "{what} is missing: copy it again without editing it"),
            Self::Unknown(what) => write!(
                f,
                "the {what} is not set in this export, so the build cannot be matched: set it in PoB 2 and export again"
            ),
            Self::Unsupported(part) => write!(
                f,
                "{part} is not read by this version, so the build cannot be matched yet: wait for a version that reads it"
            ),
            Self::Unbound => {
                write!(f, "choose the character and league first: a PoB export does not name them")
            }
            Self::TargetDraft => write!(
                f,
                "a target build cannot replace equipped gear: import it as an equipped build to use it"
            ),
        }
    }
}

/// A build read from a PoB 2 export. A field the export does not give is `None`, and nothing is
/// granted to fill it. Its fields are private, so `equipped_snapshot` is the only way an import
/// becomes a snapshot, and it refuses a target and any part this version does not read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildDraft {
    role: Role,
    /// The character and league the user chose. `None` leaves the draft unbound.
    selection: Option<Selection>,
    level: Option<u8>,
    class: Option<String>,
    patch: Option<String>,
    tree: Option<String>,
    passives: BTreeSet<u32>,
    gear: BTreeMap<String, Item>,
    sets: Vec<WeaponSet>,
    skills: Vec<Skill>,
    assumptions: BTreeMap<String, String>,
    /// Parts of the export this version does not read, each named as the export names it.
    unsupported: Vec<String>,
}

impl BuildDraft {
    /// Makes the snapshot that matching and simulation read. Only an equipped draft with a bound
    /// selection, every required field known, a main skill and no unsupported part gets one.
    pub fn equipped_snapshot(
        self,
        engine: &str,
        id: &str,
        source: &str,
        time: u64,
    ) -> Result<BuildSnapshot, ImportError> {
        if self.role == Role::Target {
            return Err(ImportError::TargetDraft);
        }
        let selection = self.selection.ok_or(ImportError::Unbound)?;
        let level = self.level.ok_or(ImportError::Unknown("character level"))?;
        let class = self.class.ok_or(ImportError::Unknown("class"))?;
        let patch = self.patch.ok_or(ImportError::Unknown("patch (targetVersion)"))?;
        let tree = self.tree.ok_or(ImportError::Unknown("tree version"))?;
        if !self.skills.iter().any(|skill| skill.main) {
            return Err(ImportError::Unknown("main skill"));
        }
        if let Some(part) = self.unsupported.first() {
            return Err(ImportError::Unsupported(part.clone()));
        }
        Ok(BuildSnapshot::new(
            engine,
            BuildFields {
                id: id.to_string(),
                source: source.to_string(),
                selection,
                level,
                class,
                patch,
                tree,
                gear: self.gear,
                sets: self.sets,
                passives: self.passives,
                skills: self.skills,
                assumptions: self.assumptions,
                time,
            },
        ))
    }
}

/// A synthetic PoB 2 export with invented names and ids. It is not a real build and holds no game data.
pub const EXAMPLE_BUILD_XML: &str = r#"<PathOfBuilding2>
<Build level="90" className="Example Class" targetVersion="example-patch" mainSocketGroup="1"/>
<Tree activeSpec="1"><Spec treeVersion="example-tree" nodes="1001,1002"/></Tree>
<Items activeItemSet="1">
<ItemSet id="1" useSecondWeaponSet="false">
<Slot name="Helmet" itemId="1"/>
<Slot name="Weapon 1" itemId="2"/>
<Slot name="Weapon 1 Swap" itemId="3"/>
</ItemSet>
<Item id="1">Rarity: Rare
Example Rare Helmet
Example Helmet
Quality: +20%
Sockets: R-G B
Level: 60
+10 to Example Stat</Item>
<Item id="2">Rarity: Unique
Example Unique Sword
Example Sword
Sockets: G-G
+30 to Example Stat</Item>
<Item id="3">Rarity: Normal
Example Bow
</Item>
</Items>
<Skills activeSkillSet="1">
<SkillSet id="1">
<Skill enabled="true">
<Gem nameSpec="Example Skill" skillId="ExampleSkill" enabled="true"/>
<Gem nameSpec="Example Support" skillId="SupportExample" enabled="true"/>
</Skill>
</SkillSet>
</Skills>
<Config>
<Input name="enemyLevel" number="84"/>
</Config>
</PathOfBuilding2>"#;

/// Reads a PoB 2 export: URL-safe base64 of zlib-compressed XML, or the XML itself. `chosen` is the
/// character and league the user picked; `None` leaves the draft unbound. On error nothing is returned.
pub fn parse_build(
    input: &[u8],
    role: Role,
    chosen: Option<Selection>,
) -> Result<BuildDraft, ImportError> {
    let text = std::str::from_utf8(input)
        .map_err(|_| ImportError::NotUtf8)?
        .trim();
    if text.is_empty() {
        return Err(ImportError::Empty);
    }
    let xml = if text.starts_with('<') {
        check_len(text.len(), MAX_XML_BYTES, "XML")?;
        Cow::Borrowed(text)
    } else {
        Cow::Owned(decode_code(text)?)
    };
    let root = read_root(&xml)?;
    if root.name != POB2_ROOT {
        return Err(ImportError::WrongRoot(root.name));
    }
    draft_from_root(&root, role, chosen)
}

/// Reads one item copied from the game or PoB. The name for rare and unique items comes right after the
/// Rarity line, then the base type. Every other line is read in order, and a line this parser does not
/// map stays in `raw_mods`.
pub fn parse_item(input: &[u8], instance: &str) -> Result<Item, ImportError> {
    check_len(input.len(), MAX_ITEM_BYTES, "item text")?;
    let text = std::str::from_utf8(input).map_err(|_| ImportError::NotUtf8)?;
    let lines: Vec<(usize, &str)> = text
        .lines()
        .enumerate()
        .map(|(index, line)| (index + 1, line.trim()))
        .filter(|(_, line)| !line.is_empty() && !is_separator(line))
        .collect();
    if lines.is_empty() {
        return Err(ImportError::Empty);
    }
    let rarity_at = lines
        .iter()
        .position(|(_, line)| line.starts_with("Rarity:"))
        .ok_or_else(|| ImportError::Missing("the Rarity line".to_string()))?;
    let (rarity_line, rarity_text) = lines[rarity_at];
    let rarity = parse_rarity(rarity_line, rarity_text["Rarity:".len()..].trim())?;
    let (name, base_at) = if matches!(rarity, Rarity::Rare | Rarity::Unique) {
        let (_, name) = text_line(&lines, rarity_at + 1, "the item name")?;
        (Some(name.to_string()), rarity_at + 2)
    } else {
        (None, rarity_at + 1)
    };
    let (_, base) = text_line(&lines, base_at, "the base type")?;
    let mut item = Item {
        instance: instance.to_string(),
        rarity,
        name,
        base: base.to_string(),
        variants: Vec::new(),
        raw_mods: Vec::new(),
        quality: 0,
        corrupted: false,
        requirements: BTreeMap::new(),
        augments: Vec::new(),
        sockets: Vec::new(),
        art: None,
    };
    let mut seen = BTreeSet::new();
    for (index, &(line, text)) in lines.iter().enumerate() {
        // The rarity, name and base lines are read above. A heading has no value to keep.
        if (rarity_at..=base_at).contains(&index) || text == "Requirements:" {
            continue;
        }
        read_item_line(&mut item, &mut seen, line, text)?;
    }
    Ok(item)
}

/// Decodes a PoB code to its XML. The code and the inflated stream are each read under a limit.
fn decode_code(code: &str) -> Result<String, ImportError> {
    check_len(code.len(), MAX_CODE_BYTES, "PoB code")?;
    let compressed = CODE_ENCODING
        .decode(code)
        .map_err(|error| ImportError::BadEncoding(error.to_string()))?;
    let mut xml = Vec::new();
    // One byte past the limit is enough to tell an over-limit stream from one that fits.
    ZlibDecoder::new(compressed.as_slice())
        .take(MAX_XML_BYTES as u64 + 1)
        .read_to_end(&mut xml)
        .map_err(|error| ImportError::BadEncoding(error.to_string()))?;
    check_len(xml.len(), MAX_XML_BYTES, "decoded XML")?;
    String::from_utf8(xml).map_err(|_| ImportError::NotUtf8)
}

pub fn check_len(len: usize, limit: usize, what: &'static str) -> Result<(), ImportError> {
    if len > limit {
        Err(ImportError::TooLarge { what, limit })
    } else {
        Ok(())
    }
}

/// One element of an export: its name, the line it starts on, its attributes, its child elements
/// and its text.
#[derive(Debug)]
struct Node {
    name: String,
    line: usize,
    attrs: BTreeMap<String, String>,
    children: Vec<Node>,
    text: String,
}

impl Node {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).map(String::as_str)
    }

    fn required(&self, name: &'static str) -> Result<&str, ImportError> {
        self.attr(name)
            .ok_or_else(|| bad(self, format!("<{}> has no {name} attribute", self.name)))
    }

    fn children_named(&self, name: &'static str) -> impl Iterator<Item = &Node> {
        self.children.iter().filter(move |child| child.name == name)
    }

    /// The one child named `name`. A second one is refused, so a repeated section is never read in place of another.
    fn child(&self, name: &'static str) -> Result<&Node, ImportError> {
        let mut found = self.children_named(name);
        let first = found
            .next()
            .ok_or_else(|| ImportError::Missing(format!("the <{name}> section")))?;
        match found.next() {
            Some(second) => Err(bad(second, format!("a second <{name}> section"))),
            None => Ok(first),
        }
    }

    /// The one child named `name` whose `id` is `id`. A second with the same id is refused, as in `child`.
    fn child_with_id(&self, name: &'static str, id: &str) -> Result<&Node, ImportError> {
        let mut found = self
            .children_named(name)
            .filter(|node| node.attr("id") == Some(id));
        let first = found
            .next()
            .ok_or_else(|| ImportError::Missing(format!("<{name} id=\"{id}\">")))?;
        match found.next() {
            Some(second) => Err(bad(second, format!("a second <{name}> with id {id}"))),
            None => Ok(first),
        }
    }

    /// Reads an element's name and attributes. `script` is refused here: it is the one element that can run.
    fn open(start: &BytesStart, line: usize) -> Result<Node, ImportError> {
        let name = utf8(start.name().as_ref(), line)?;
        if name.eq_ignore_ascii_case("script") {
            return Err(ImportError::Refused("a script element"));
        }
        let mut attrs = BTreeMap::new();
        for attribute in start.attributes() {
            let attribute = attribute.map_err(|error| malformed(line, error.to_string()))?;
            let key = utf8(attribute.key.as_ref(), line)?;
            let value = attribute
                .unescape_value()
                .map_err(|error| malformed(line, error.to_string()))?;
            attrs.insert(key, value.into_owned());
        }
        Ok(Node {
            name,
            line,
            attrs,
            children: Vec::new(),
            text: String::new(),
        })
    }
}

/// Maps byte offsets in the XML to line numbers. The reader only moves forward, so each call counts
/// just the bytes since the last one.
struct Lines<'a> {
    bytes: &'a [u8],
    offset: usize,
    line: usize,
}

impl<'a> Lines<'a> {
    fn new(xml: &'a str) -> Self {
        Self {
            bytes: xml.as_bytes(),
            offset: 0,
            line: 1,
        }
    }

    /// The line that `offset` falls on. Offsets must not go back.
    fn at(&mut self, offset: usize) -> usize {
        self.line += self.bytes[self.offset..offset]
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count();
        self.offset = offset;
        self.line
    }
}

/// Reads the XML into one element tree. Nothing that could run, reach out or nest too deep gets past it.
fn read_root(xml: &str) -> Result<Node, ImportError> {
    let mut reader = Reader::from_str(xml);
    let mut lines = Lines::new(xml);
    let mut open: Vec<Node> = Vec::new();
    let mut root: Option<Node> = None;
    loop {
        let line = lines.at(reader.buffer_position() as usize);
        let event = reader
            .read_event()
            .map_err(|error| malformed(line, error.to_string()))?;
        match event {
            Event::Start(start) => {
                check_depth(open.len())?;
                open.push(Node::open(&start, line)?);
            }
            Event::Empty(start) => {
                check_depth(open.len())?;
                let node = Node::open(&start, line)?;
                attach(&mut open, &mut root, node, line)?;
            }
            Event::End(_) => {
                let node = open
                    .pop()
                    .ok_or_else(|| malformed(line, "a closing tag has no open element"))?;
                attach(&mut open, &mut root, node, line)?;
            }
            Event::Text(text) => {
                let content = text
                    .xml10_content()
                    .map_err(|error| malformed(line, error.to_string()))?;
                add_text(&mut open, line, &content)?;
            }
            Event::CData(data) => {
                let content = data
                    .decode()
                    .map_err(|error| malformed(line, error.to_string()))?;
                add_text(&mut open, line, &content)?;
            }
            Event::GeneralRef(reference) => {
                let content = resolve_reference(&reference).map_err(|why| malformed(line, why))?;
                add_text(&mut open, line, &content)?;
            }
            // A DOCTYPE is where entities are declared, so refusing it refuses every entity.
            Event::DocType(_) => {
                return Err(ImportError::Refused("a DOCTYPE or entity declaration"));
            }
            Event::PI(_) => return Err(ImportError::Refused("a processing instruction")),
            Event::Decl(_) | Event::Comment(_) => {}
            Event::Eof => break,
        }
    }
    if let Some(unclosed) = open.last() {
        return Err(malformed(
            unclosed.line,
            format!("<{}> is never closed", unclosed.name),
        ));
    }
    root.ok_or_else(|| ImportError::Missing("the root element".to_string()))
}

/// The text of a general reference such as `&amp;` or `&#x41;`. Unknown names are refused: with no
/// DOCTYPE, nothing can define them.
fn resolve_reference(reference: &BytesRef) -> Result<String, String> {
    if let Some(ch) = reference.resolve_char_ref().map_err(|error| error.to_string())? {
        return Ok(ch.to_string());
    }
    let name = reference.decode().map_err(|error| error.to_string())?;
    resolve_predefined_entity(&name)
        .map(str::to_string)
        .ok_or_else(|| format!("undefined entity &{name};"))
}

fn check_depth(open: usize) -> Result<(), ImportError> {
    if open >= MAX_XML_DEPTH {
        Err(ImportError::TooDeep)
    } else {
        Ok(())
    }
}

/// Adds a finished element to its open parent, or makes it the root when nothing is open.
fn attach(
    open: &mut [Node],
    root: &mut Option<Node>,
    node: Node,
    line: usize,
) -> Result<(), ImportError> {
    if let Some(parent) = open.last_mut() {
        parent.children.push(node);
    } else if root.is_none() {
        *root = Some(node);
    } else {
        return Err(malformed(line, "a second root element"));
    }
    Ok(())
}

fn add_text(open: &mut [Node], line: usize, content: &str) -> Result<(), ImportError> {
    match open.last_mut() {
        Some(node) => {
            node.text.push_str(content);
            Ok(())
        }
        None if content.trim().is_empty() => Ok(()),
        None => Err(malformed(line, "text sits outside the root element")),
    }
}

fn utf8(bytes: &[u8], line: usize) -> Result<String, ImportError> {
    std::str::from_utf8(bytes)
        .map(str::to_string)
        .map_err(|error| malformed(line, error.to_string()))
}

fn malformed(line: usize, why: impl Into<String>) -> ImportError {
    ImportError::Malformed {
        line,
        why: why.into(),
    }
}

fn bad(node: &Node, why: impl Into<String>) -> ImportError {
    malformed(node.line, why)
}

fn draft_from_root(
    root: &Node,
    role: Role,
    chosen: Option<Selection>,
) -> Result<BuildDraft, ImportError> {
    let build = root.child("Build")?;
    let level = build
        .attr("level")
        .map(|value| parse_level(build, value))
        .transpose()?;
    let class = non_empty_attr(build, "className");
    let patch = non_empty_attr(build, "targetVersion");
    let main_group = build
        .attr("mainSocketGroup")
        .map(|value| parse_position(build, value))
        .transpose()?;

    let tree = root.child("Tree")?;
    let spec_position = parse_position(tree, tree.required("activeSpec")?)?;
    let spec = tree
        .children_named("Spec")
        .nth(spec_position - 1)
        .ok_or_else(|| ImportError::Missing(format!("tree spec {spec_position}")))?;
    let passives = parse_node_ids(spec, spec.required("nodes")?)?;
    // An attribute or child this version does not read may change the build, so it blocks the match rather than being dropped.
    let mut unsupported = unread_parts(root, &[], &["Build", "Tree", "Items", "Skills", "Config"]);
    unsupported.extend(unread_parts(
        build,
        &["level", "className", "targetVersion", "mainSocketGroup"],
        &[],
    ));
    // The tree link repeats the node list. Any other child, such as jewel sockets, is not read here.
    unsupported.extend(unread_parts(tree, &["activeSpec"], &["Spec"]));
    unsupported.extend(unread_parts(spec, &["treeVersion", "nodes"], &["URL"]));

    let mut assumptions = BTreeMap::new();
    let (gear, sets) = read_items(root.child("Items")?, &mut assumptions, &mut unsupported)?;
    let skills = read_skills(
        root.child("Skills")?,
        main_group,
        &mut assumptions,
        &mut unsupported,
    )?;
    read_config(root.child("Config")?, &mut assumptions, &mut unsupported)?;

    Ok(BuildDraft {
        role,
        selection: chosen,
        level,
        class,
        patch,
        tree: non_empty_attr(spec, "treeVersion"),
        passives,
        gear,
        sets,
        skills,
        assumptions,
        unsupported,
    })
}

/// The attributes of `node` that this version does not read, each named as `<Element> attribute name`.
fn unread_attributes(node: &Node, read: &[&str]) -> Vec<String> {
    node.attrs
        .keys()
        .filter(|key| !read.contains(&key.as_str()))
        .map(|key| format!("<{}> attribute {key}", node.name))
        .collect()
}

/// The attributes and children of `node` that this version does not read, each named as `<Element> attribute name`
/// or `<Element> child name`.
fn unread_parts(node: &Node, attrs: &[&str], children: &[&str]) -> Vec<String> {
    let mut unread = unread_attributes(node, attrs);
    unread.extend(
        node.children
            .iter()
            .filter(|child| !children.contains(&child.name.as_str()))
            .map(|child| format!("<{}> child <{}>", node.name, child.name)),
    );
    unread
}

/// An attribute's value, or `None` when it is missing or empty. An empty value is an unset one.
fn non_empty_attr(node: &Node, name: &str) -> Option<String> {
    node.attr(name)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Reads the active item set: its gear by slot and its two weapon sets. Each item's text goes to `parse_item`.
fn read_items(
    items: &Node,
    assumptions: &mut BTreeMap<String, String>,
    unsupported: &mut Vec<String>,
) -> Result<(BTreeMap<String, Item>, Vec<WeaponSet>), ImportError> {
    let active = items.required("activeItemSet")?;
    let set = items.child_with_id("ItemSet", active)?;
    unsupported.extend(unread_parts(items, &["activeItemSet"], &["ItemSet", "Item"]));
    unsupported.extend(unread_parts(set, &["id", "useSecondWeaponSet"], &["Slot"]));
    if let Some(value) = set.attr("useSecondWeaponSet") {
        let flag = parse_flag(set, value)?;
        assumptions.insert("use_second_weapon_set".to_string(), flag.to_string());
    }

    let mut texts: BTreeMap<&str, &Node> = BTreeMap::new();
    for item in items.children_named("Item") {
        let id = item.required("id")?;
        if texts.insert(id, item).is_some() {
            return Err(bad(item, format!("item {id} is listed twice")));
        }
    }

    let mut gear = BTreeMap::new();
    let mut main_weapons = BTreeMap::new();
    let mut swap_weapons = BTreeMap::new();
    for slot in set.children_named("Slot") {
        let name = slot.required("name")?;
        let id = slot.required("itemId")?;
        unsupported.extend(unread_parts(slot, &["name", "itemId"], &[]));
        // An empty slot is written with item id 0.
        if id == "0" {
            continue;
        }
        let text = texts
            .get(id)
            .ok_or_else(|| bad(slot, format!("{name} uses item {id}, which the export does not list")))?;
        unsupported.extend(unread_parts(text, &["id"], &[]));
        let item = parse_item(text.text.as_bytes(), id).map_err(|error| relocate(error, text.line))?;
        match weapon_slot(name) {
            Some((false, key)) => insert_unique(&mut main_weapons, key.to_string(), item, slot)?,
            Some((true, key)) => insert_unique(&mut swap_weapons, key.to_string(), item, slot)?,
            None => insert_unique(&mut gear, slot_id(name), item, slot)?,
        }
    }

    let mut sets = Vec::new();
    if !main_weapons.is_empty() {
        sets.push(WeaponSet {
            id: "main".to_string(),
            weapons: main_weapons,
        });
    }
    if !swap_weapons.is_empty() {
        sets.push(WeaponSet {
            id: "alternate".to_string(),
            weapons: swap_weapons,
        });
    }
    Ok((gear, sets))
}

/// A weapon slot's set (`true` for the swap set) and its key inside the set.
fn weapon_slot(name: &str) -> Option<(bool, &'static str)> {
    match name {
        "Weapon 1" => Some((false, "weapon_1")),
        "Weapon 2" => Some((false, "weapon_2")),
        "Weapon 1 Swap" => Some((true, "weapon_1")),
        "Weapon 2 Swap" => Some((true, "weapon_2")),
        _ => None,
    }
}

/// The key a gear slot goes under, such as `body_armour` for `Body Armour`.
fn slot_id(name: &str) -> String {
    name.to_ascii_lowercase().replace(' ', "_")
}

fn insert_unique(
    map: &mut BTreeMap<String, Item>,
    key: String,
    item: Item,
    slot: &Node,
) -> Result<(), ImportError> {
    if map.contains_key(&key) {
        return Err(bad(slot, format!("{key} is filled twice")));
    }
    map.insert(key, item);
    Ok(())
}

/// Moves an item-text line number to its line in the XML. The item text starts on its tag's line.
pub(crate) fn relocate(error: ImportError, first_line: usize) -> ImportError {
    match error {
        ImportError::Malformed { line, why } => ImportError::Malformed {
            line: first_line + line - 1,
            why,
        },
        other => other,
    }
}

/// Reads the active skill set. The main skill is the group that `mainSocketGroup` names. A group with
/// more than one active gem does not say which gem it means, so it is left out and noted in `assumptions`.
fn read_skills(
    skills: &Node,
    main_group: Option<usize>,
    assumptions: &mut BTreeMap<String, String>,
    unsupported: &mut Vec<String>,
) -> Result<Vec<Skill>, ImportError> {
    let active = skills.required("activeSkillSet")?;
    let set = skills.child_with_id("SkillSet", active)?;
    unsupported.extend(unread_parts(skills, &["activeSkillSet"], &["SkillSet"]));
    unsupported.extend(unread_parts(set, &["id"], &["Skill"]));
    let mut out = Vec::new();
    for (index, group) in set.children_named("Skill").enumerate() {
        if !is_enabled(group)? {
            continue;
        }
        unsupported.extend(unread_parts(group, &["enabled"], &["Gem"]));
        let mut active_gems = Vec::new();
        let mut supports = Vec::new();
        for gem in group.children_named("Gem") {
            if !is_enabled(gem)? {
                continue;
            }
            unsupported.extend(unread_parts(
                gem,
                &["nameSpec", "skillId", "enabled", "level", "quality"],
                &[],
            ));
            let parsed = read_gem(gem)?;
            if gem.required("skillId")?.starts_with("Support") {
                supports.push(parsed);
            } else {
                active_gems.push(parsed);
            }
        }
        let gem = match active_gems.as_slice() {
            // A group of supports alone grants no skill.
            [] => continue,
            [gem] => gem.clone(),
            // Left out, not refused: if it is the main group the snapshot refuses, and other groups still read.
            _ => {
                let names: Vec<&str> = active_gems.iter().map(|gem| gem.name.as_str()).collect();
                assumptions.insert(
                    format!("skill_group_{}", index + 1),
                    format!("unresolved: {}", names.join(", ")),
                );
                continue;
            }
        };
        out.push(Skill {
            gem,
            supports,
            main: main_group == Some(index + 1),
        });
    }
    Ok(out)
}

/// Reads a gem's name, level and quality. A level or quality the export does not give is `None`.
fn read_gem(gem: &Node) -> Result<Gem, ImportError> {
    let name = gem.required("nameSpec")?.to_string();
    let level = gem
        .attr("level")
        .map(|value| parse_level(gem, value))
        .transpose()?;
    let quality = gem
        .attr("quality")
        .map(|value| {
            value
                .parse::<u32>()
                .map_err(|_| bad(gem, format!("gem quality '{value}' is not a number")))
        })
        .transpose()?;
    Ok(Gem {
        name,
        level,
        quality,
    })
}

fn read_config(
    config: &Node,
    assumptions: &mut BTreeMap<String, String>,
    unsupported: &mut Vec<String>,
) -> Result<(), ImportError> {
    unsupported.extend(unread_parts(config, &[], &["Input"]));
    for input in config.children_named("Input") {
        unsupported.extend(unread_parts(
            input,
            &["name", "number", "string", "boolean"],
            &[],
        ));
        let name = input.required("name")?;
        let values: Vec<&str> = ["number", "string", "boolean"]
            .iter()
            .filter_map(|key| input.attr(key))
            .collect();
        let [value] = values.as_slice() else {
            return Err(bad(
                input,
                format!("input {name} needs exactly one of number, string or boolean"),
            ));
        };
        if assumptions
            .insert(name.to_string(), value.to_string())
            .is_some()
        {
            return Err(bad(input, format!("input {name} is listed twice")));
        }
    }
    Ok(())
}

fn is_enabled(node: &Node) -> Result<bool, ImportError> {
    match node.attr("enabled") {
        None => Ok(true),
        Some(value) => parse_flag(node, value),
    }
}

fn parse_level(node: &Node, value: &str) -> Result<u8, ImportError> {
    value
        .parse::<u8>()
        .ok()
        .filter(|level| (1..=100).contains(level))
        .ok_or_else(|| bad(node, format!("level '{value}' is not 1 to 100")))
}

fn parse_position(node: &Node, value: &str) -> Result<usize, ImportError> {
    value
        .parse::<usize>()
        .ok()
        .filter(|position| *position >= 1)
        .ok_or_else(|| bad(node, format!("'{value}' is not a position counted from 1")))
}

fn parse_flag(node: &Node, value: &str) -> Result<bool, ImportError> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(bad(node, format!("'{value}' is not true or false"))),
    }
}

/// Reads a comma-separated list of tree node ids. An empty list is no nodes.
fn parse_node_ids(node: &Node, value: &str) -> Result<BTreeSet<u32>, ImportError> {
    value
        .split(',')
        .filter(|id| !id.is_empty())
        .map(|id| {
            id.parse::<u32>()
                .map_err(|_| bad(node, format!("tree node '{id}' is not a number")))
        })
        .collect()
}

/// The line at `line` of an item text, which must exist and must not read like a `Key: value` line.
fn text_line<'a>(
    lines: &[(usize, &'a str)],
    index: usize,
    what: &str,
) -> Result<(usize, &'a str), ImportError> {
    let &(line, text) = lines
        .get(index)
        .ok_or_else(|| ImportError::Missing(format!("{what} line")))?;
    if text.contains(':') {
        return Err(malformed(line, format!("expected {what}, found '{text}'")));
    }
    Ok((line, text))
}

/// A line of dashes, which the game prints between the sections of an item.
fn is_separator(line: &str) -> bool {
    line.len() >= 3 && line.bytes().all(|byte| byte == b'-')
}

fn parse_rarity(line: usize, value: &str) -> Result<Rarity, ImportError> {
    match value.to_ascii_uppercase().as_str() {
        "NORMAL" => Ok(Rarity::Normal),
        "MAGIC" => Ok(Rarity::Magic),
        "RARE" => Ok(Rarity::Rare),
        "UNIQUE" => Ok(Rarity::Unique),
        _ => Err(malformed(
            line,
            format!("rarity '{value}' is not Normal, Magic, Rare or Unique"),
        )),
    }
}

/// Fails on a second line of the same kind, so a repeated field is never overwritten silently.
pub(crate) fn once(seen: &mut BTreeSet<&'static str>, label: &'static str, line: usize) -> Result<(), ImportError> {
    if seen.insert(label) {
        Ok(())
    } else {
        Err(malformed(line, format!("a second {label} line")))
    }
}

/// Reads one line after the base type into `item`. A line with no field of its own goes verbatim to `raw_mods`.
fn read_item_line(
    item: &mut Item,
    seen: &mut BTreeSet<&'static str>,
    line: usize,
    text: &str,
) -> Result<(), ImportError> {
    if let Some(value) = text.strip_prefix("Sockets:") {
        once(seen, "Sockets", line)?;
        item.sockets = parse_sockets(line, value)?;
    } else if let Some(value) = text.strip_prefix("Quality:") {
        once(seen, "Quality", line)?;
        item.quality = parse_quality(line, value)?;
    } else if let Some(value) = text.strip_prefix("Variant:") {
        item.variants.push(non_empty(line, value, "Variant")?);
    } else if let Some(value) = text.strip_prefix("Rune:") {
        item.augments.push(non_empty(line, value, "Rune")?);
    } else if text == "Corrupted" {
        item.corrupted = true;
    } else if let Some((key, value)) = text
        .split_once(':')
        .filter(|(key, _)| REQUIREMENTS.contains(key))
    {
        let number = value
            .trim()
            .parse::<u32>()
            .map_err(|_| malformed(line, format!("{key} requirement '{}' is not a number", value.trim())))?;
        if item
            .requirements
            .insert(key.to_ascii_lowercase(), number)
            .is_some()
        {
            return Err(malformed(line, format!("a second {key} requirement")));
        }
    } else {
        item.raw_mods.push(text.to_string());
    }
    Ok(())
}

/// Reads `R-G B`: groups are separated by spaces, and the sockets in one group are joined by `-`.
fn parse_sockets(line: usize, value: &str) -> Result<Vec<Socket>, ImportError> {
    let mut sockets = Vec::new();
    for (index, group) in value.split_whitespace().enumerate() {
        for token in group.split('-') {
            let mut letters = token.chars();
            let color = match (letters.next(), letters.next()) {
                (Some(color), None) if SOCKET_COLOURS.contains(color) => color,
                _ => {
                    return Err(malformed(
                        line,
                        format!("socket '{token}' is not one of {SOCKET_COLOURS}"),
                    ));
                }
            };
            sockets.push(Socket {
                group: index as u32 + 1,
                color: Some(color),
                contents: None,
            });
        }
    }
    Ok(sockets)
}

/// Reads `+N%`, the quality the game prints.
fn parse_quality(line: usize, value: &str) -> Result<u32, ImportError> {
    let value = value.trim();
    value
        .strip_prefix('+')
        .and_then(|rest| rest.strip_suffix('%'))
        .and_then(|digits| digits.parse::<u32>().ok())
        .ok_or_else(|| malformed(line, format!("quality '{value}' is not +N%")))
}

fn non_empty(line: usize, value: &str, label: &str) -> Result<String, ImportError> {
    let value = value.trim();
    if value.is_empty() {
        Err(malformed(line, format!("the {label} line is empty")))
    } else {
        Ok(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
    use flate2::Compression;
    use flate2::write::ZlibEncoder;

    use super::*;
    use crate::domain::{EXAMPLE_ENGINE, combat_key};
    use crate::selection;

    fn key() -> Selection {
        selection("Local", "Example League", "Example Character").expect("test keys are not blank")
    }

    /// The export as PoB writes its code: zlib-compressed XML in URL-safe base64.
    fn code(xml: &str, padded: bool) -> String {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(xml.as_bytes()).expect("test XML compresses");
        let compressed = encoder.finish().expect("test XML compresses");
        if padded {
            URL_SAFE.encode(compressed)
        } else {
            URL_SAFE_NO_PAD.encode(compressed)
        }
    }

    /// What a caller does with a paste: it replaces its draft only when the paste parses.
    fn paste(last_good: &mut BuildDraft, input: &[u8]) -> Result<(), ImportError> {
        parse_build(input, Role::Equipped, Some(key())).map(|draft| *last_good = draft)
    }

    fn socket(group: u32, color: char) -> Socket {
        Socket {
            group,
            color: Some(color),
            contents: None,
        }
    }

    fn raw(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|line| line.to_string()).collect()
    }

    fn rare_text() -> String {
        [
            "Item Class: Body Armours",
            "Rarity: Rare",
            "Doom Shell",
            "Example Plate",
            "--------",
            "Quality: +20%",
            "Sockets: R-G B",
            "--------",
            "Requirements:",
            "Level: 60",
            "Str: 100",
            "Spirit: 50",
            "--------",
            "Implicits: 1",
            "+50 to maximum Life",
            "--------",
            "+40 to maximum Life",
            "+40 to maximum Life",
        ]
        .join("\n")
    }

    fn unique_text() -> String {
        [
            "Rarity: Unique",
            "Example Unique Ring",
            "Example Ring",
            "Sockets: G-G",
            "Variant: Tier 2",
            "Variant: Tier 3",
            "Rune: Example Rune",
            "Corrupted",
            "+30% to Example Stat",
        ]
        .join("\n")
    }

    // Catches a code that reads differently from the XML it wraps, which would give one build two identities.
    #[test]
    fn equivalent_xml_and_codes_give_the_same_snapshot() {
        let from_xml = parse_build(EXAMPLE_BUILD_XML.as_bytes(), Role::Equipped, Some(key()))
            .expect("example XML parses");
        assert_eq!(from_xml.level, Some(90));
        assert_eq!(from_xml.tree.as_deref(), Some("example-tree"));
        assert_eq!(
            from_xml.gear["helmet"].name.as_deref(),
            Some("Example Rare Helmet")
        );
        let padded = parse_build(code(EXAMPLE_BUILD_XML, true).as_bytes(), Role::Equipped, Some(key()))
            .expect("padded code parses");
        let unpadded = parse_build(code(EXAMPLE_BUILD_XML, false).as_bytes(), Role::Equipped, Some(key()))
            .expect("unpadded code parses");
        assert_eq!(padded, from_xml);
        assert_eq!(unpadded, from_xml);

        let snapshot = from_xml
            .equipped_snapshot(EXAMPLE_ENGINE, "pob-1", "pob", 1_800_000_000)
            .expect("example equips");
        let from_code = padded
            .equipped_snapshot(EXAMPLE_ENGINE, "pob-1", "pob", 1_800_000_000)
            .expect("code equips");
        assert_eq!(from_code, snapshot);
        assert_eq!(combat_key(&from_code), combat_key(&snapshot));
    }

    // Catches a target draft that reaches the equipped snapshot, which would let a target replace actual gear.
    #[test]
    fn target_draft_cannot_replace_equipped_gear() {
        let target = parse_build(EXAMPLE_BUILD_XML.as_bytes(), Role::Target, Some(key()))
            .expect("example parses as a target");
        assert!(
            target.gear.contains_key("helmet"),
            "a target keeps its gear for comparison"
        );
        assert_eq!(
            target.equipped_snapshot(EXAMPLE_ENGINE, "pob-1", "pob", 0),
            Err(ImportError::TargetDraft)
        );
    }

    // Catches a build that matches with no character or league, or with a tree it cannot name.
    #[test]
    fn unbound_character_or_unknown_tree_blocks_the_match() {
        let unbound = parse_build(EXAMPLE_BUILD_XML.as_bytes(), Role::Equipped, None)
            .expect("example parses");
        assert_eq!(
            unbound.equipped_snapshot(EXAMPLE_ENGINE, "pob-1", "pob", 0),
            Err(ImportError::Unbound)
        );

        let no_tree = EXAMPLE_BUILD_XML.replace(r#" treeVersion="example-tree""#, "");
        let unknown = parse_build(no_tree.as_bytes(), Role::Equipped, Some(key()))
            .expect("an export without a tree version parses");
        assert_eq!(
            unknown.equipped_snapshot(EXAMPLE_ENGINE, "pob-1", "pob", 0),
            Err(ImportError::Unknown("tree version"))
        );
    }

    // Catches a group with two active gems refusing the whole import, instead of being left out and noted.
    #[test]
    fn a_skill_group_with_two_active_gems_is_left_out_and_noted() {
        let two_gems = EXAMPLE_BUILD_XML.replace(
            "</SkillSet>",
            r#"<Skill enabled="true"><Gem nameSpec="Example Gem A" skillId="ExampleA" enabled="true"/><Gem nameSpec="Example Gem B" skillId="ExampleB" enabled="true"/></Skill></SkillSet>"#,
        );
        let draft = parse_build(two_gems.as_bytes(), Role::Equipped, Some(key()))
            .expect("two active gems in a group that is not main do not refuse the import");
        assert_eq!(
            draft.skills,
            vec![Skill {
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
            }]
        );
        assert_eq!(draft.assumptions["skill_group_2"], "unresolved: Example Gem A, Example Gem B");

        // When the unresolved group is the main one, the snapshot refuses rather than guess its gem.
        let main_unresolved = two_gems.replace(r#"mainSocketGroup="1""#, r#"mainSocketGroup="2""#);
        let draft = parse_build(main_unresolved.as_bytes(), Role::Equipped, Some(key()))
            .expect("an unresolved main group still parses");
        assert_eq!(
            draft.equipped_snapshot(EXAMPLE_ENGINE, "pob-1", "pob", 0),
            Err(ImportError::Unknown("main skill"))
        );
    }

    // Catches a gem's level or quality left out of the build, so two builds that differ only by one share a combat key.
    #[test]
    fn a_gem_level_and_quality_change_the_combat_key() {
        let with_gem = |level: &str| {
            EXAMPLE_BUILD_XML.replace(
                r#"nameSpec="Example Skill" skillId="ExampleSkill" enabled="true""#,
                &format!(r#"nameSpec="Example Skill" skillId="ExampleSkill" enabled="true" level="{level}" quality="20""#),
            )
        };
        let level_one = parse_build(with_gem("1").as_bytes(), Role::Equipped, Some(key()))
            .expect("a gem with a level parses");
        assert_eq!(
            level_one.skills[0].gem,
            Gem {
                name: "Example Skill".to_string(),
                level: Some(1),
                quality: Some(20),
            }
        );
        let level_twenty = parse_build(with_gem("20").as_bytes(), Role::Equipped, Some(key()))
            .expect("a gem with a level parses");
        let one = level_one
            .equipped_snapshot(EXAMPLE_ENGINE, "pob-1", "pob", 0)
            .expect("the example equips");
        let twenty = level_twenty
            .equipped_snapshot(EXAMPLE_ENGINE, "pob-1", "pob", 0)
            .expect("the example equips");
        assert_ne!(combat_key(&one), combat_key(&twenty));
    }

    // Catches a tree child this version does not read being left out, so a snapshot passes with jewel sockets missing.
    #[test]
    fn a_tree_child_this_version_does_not_read_blocks_the_match() {
        let with_link = EXAMPLE_BUILD_XML.replace(
            r#"nodes="1001,1002"/>"#,
            r#"nodes="1001,1002"><URL>example</URL></Spec>"#,
        );
        parse_build(with_link.as_bytes(), Role::Equipped, Some(key()))
            .expect("the tree link parses")
            .equipped_snapshot(EXAMPLE_ENGINE, "pob-1", "pob", 0)
            .expect("the tree link does not block the match");

        let with_sockets = EXAMPLE_BUILD_XML.replace(
            r#"nodes="1001,1002"/>"#,
            r#"nodes="1001,1002"><Sockets><Socket nodeId="1001" itemId="2"/></Sockets></Spec>"#,
        );
        let draft = parse_build(with_sockets.as_bytes(), Role::Equipped, Some(key()))
            .expect("jewel sockets parse as a part this version does not read");
        assert_eq!(
            draft.equipped_snapshot(EXAMPLE_ENGINE, "pob-1", "pob", 0),
            Err(ImportError::Unsupported("<Spec> child <Sockets>".to_string()))
        );

        let with_override = EXAMPLE_BUILD_XML.replace(
            r#"<Tree activeSpec="1">"#,
            r#"<Tree activeSpec="1"><Override nodeId="1001"/>"#,
        );
        let draft = parse_build(with_override.as_bytes(), Role::Equipped, Some(key()))
            .expect("an override under the tree parses as a part this version does not read");
        assert_eq!(
            draft.equipped_snapshot(EXAMPLE_ENGINE, "pob-1", "pob", 0),
            Err(ImportError::Unsupported("<Tree> child <Override>".to_string()))
        );
    }

    // Catches a gem attribute this version does not read being dropped, so a gem quality variant matches as the plain gem.
    #[test]
    fn an_unread_gem_attribute_blocks_the_match() {
        let variant = EXAMPLE_BUILD_XML.replace(
            r#"nameSpec="Example Skill" skillId="ExampleSkill" enabled="true""#,
            r#"nameSpec="Example Skill" skillId="ExampleSkill" enabled="true" qualityId="Alternate""#,
        );
        let draft = parse_build(variant.as_bytes(), Role::Equipped, Some(key()))
            .expect("a gem attribute this version does not read parses");
        assert_eq!(
            draft.equipped_snapshot(EXAMPLE_ENGINE, "pob-1", "pob", 0),
            Err(ImportError::Unsupported("<Gem> attribute qualityId".to_string()))
        );
    }

    // Catches a blank class, patch or tree version read as a known value, which would match a build with no such setting.
    #[test]
    fn a_blank_class_patch_or_tree_version_is_unknown() {
        let cases = [
            (r#"className="Example Class""#, r#"className="""#, "class"),
            (r#"targetVersion="example-patch""#, r#"targetVersion="""#, "patch (targetVersion)"),
            (r#"treeVersion="example-tree""#, r#"treeVersion="""#, "tree version"),
        ];
        for (from, to, unknown) in cases {
            let blank = EXAMPLE_BUILD_XML.replace(from, to);
            let draft = parse_build(blank.as_bytes(), Role::Equipped, Some(key()))
                .expect("a blank setting parses as an unset one");
            assert_eq!(
                draft.equipped_snapshot(EXAMPLE_ENGINE, "pob-1", "pob", 0),
                Err(ImportError::Unknown(unknown)),
                "blank {unknown} must be refused as unknown"
            );
        }
    }

    // Catches a Build or Spec attribute this version does not read being dropped, so a build whose ascendancy changes its stats matches as if it had none.
    #[test]
    fn an_unread_build_or_spec_attribute_blocks_the_match() {
        let ascendancy = EXAMPLE_BUILD_XML.replace(
            r#"className="Example Class""#,
            r#"className="Example Class" ascendClassName="Example Ascendancy""#,
        );
        let draft = parse_build(ascendancy.as_bytes(), Role::Equipped, Some(key()))
            .expect("an ascendancy attribute parses as a part this version does not read");
        assert_eq!(
            draft.equipped_snapshot(EXAMPLE_ENGINE, "pob-1", "pob", 0),
            Err(ImportError::Unsupported(
                "<Build> attribute ascendClassName".to_string()
            ))
        );

        let spec_ascendancy = EXAMPLE_BUILD_XML.replace(
            r#"treeVersion="example-tree""#,
            r#"treeVersion="example-tree" ascendClassId="2""#,
        );
        let draft = parse_build(spec_ascendancy.as_bytes(), Role::Equipped, Some(key()))
            .expect("a tree attribute parses as a part this version does not read");
        assert_eq!(
            draft.equipped_snapshot(EXAMPLE_ENGINE, "pob-1", "pob", 0),
            Err(ImportError::Unsupported(
                "<Spec> attribute ascendClassId".to_string()
            ))
        );
    }

    // Catches a repeated section or set id read in place of the copy that was refused, so one copy is ignored silently.
    #[test]
    fn a_repeated_section_or_set_id_is_refused() {
        let repeated_build = EXAMPLE_BUILD_XML.replace("<Tree ", "<Build level=\"1\"/>\n<Tree ");
        assert_eq!(
            parse_build(repeated_build.as_bytes(), Role::Equipped, Some(key())).unwrap_err(),
            ImportError::Malformed {
                line: 3,
                why: "a second <Build> section".to_string(),
            }
        );

        let repeated_set = EXAMPLE_BUILD_XML.replace("</Items>", "<ItemSet id=\"1\"/>\n</Items>");
        assert_eq!(
            parse_build(repeated_set.as_bytes(), Role::Equipped, Some(key())).unwrap_err(),
            ImportError::Malformed {
                line: 25,
                why: "a second <ItemSet> with id 1".to_string(),
            }
        );
    }

    // Catches raw lines merged or dropped, and socket groups or colours lost, on an unpriced rare and unique.
    #[test]
    fn rare_and_unique_items_keep_each_raw_line_and_socket() {
        let rare = parse_item(rare_text().as_bytes(), "rare-1").expect("rare parses");
        assert_eq!(
            rare,
            Item {
                instance: "rare-1".to_string(),
                rarity: Rarity::Rare,
                name: Some("Doom Shell".to_string()),
                base: "Example Plate".to_string(),
                variants: Vec::new(),
                raw_mods: raw(&[
                    "Item Class: Body Armours",
                    "Implicits: 1",
                    "+50 to maximum Life",
                    "+40 to maximum Life",
                    "+40 to maximum Life",
                ]),
                quality: 20,
                corrupted: false,
                requirements: BTreeMap::from([
                    ("level".to_string(), 60),
                    ("str".to_string(), 100),
                    ("spirit".to_string(), 50),
                ]),
                augments: Vec::new(),
                sockets: vec![socket(1, 'R'), socket(1, 'G'), socket(2, 'B')],
                art: None,
            }
        );

        let unique = parse_item(unique_text().as_bytes(), "unique-1").expect("unique parses");
        assert_eq!(unique.name.as_deref(), Some("Example Unique Ring"));
        assert_eq!(unique.base, "Example Ring");
        assert_eq!(unique.sockets, vec![socket(1, 'G'), socket(1, 'G')]);
        assert_eq!(unique.variants, raw(&["Tier 2", "Tier 3"]));
        assert_eq!(unique.augments, raw(&["Example Rune"]));
        assert!(unique.corrupted);
        assert_eq!(unique.raw_mods, raw(&["+30% to Example Stat"]));
    }

    // Catches an empty or malformed paste that fails without saying what to copy again.
    #[test]
    fn empty_or_malformed_paste_says_what_to_copy_again() {
        let empty = parse_item(b" \n", "x").unwrap_err();
        assert_eq!(empty, ImportError::Empty);
        assert_eq!(
            parse_build(b"", Role::Equipped, None).unwrap_err(),
            ImportError::Empty
        );
        let bad_socket = parse_item(b"Rarity: Rare\nExample Ring\nExample Ring Base\nSockets: R-X", "x")
            .unwrap_err();
        assert_eq!(
            bad_socket,
            ImportError::Malformed {
                line: 4,
                why: "socket 'X' is not one of RGBWAD".to_string(),
            }
        );
        assert_eq!(
            parse_item(b"Example Ring", "x").unwrap_err(),
            ImportError::Missing("the Rarity line".to_string())
        );
        let missing_base = parse_item(b"Rarity: Rare\nExample Ring\nQuality: +20%", "x").unwrap_err();
        assert!(
            matches!(missing_base, ImportError::Malformed { line: 3, .. }),
            "{missing_base}"
        );
        for error in [empty, bad_socket, missing_base] {
            assert!(error.to_string().contains("copy"), "{error}");
        }
    }

    // Catches a refused paste that replaces the last good draft, or is refused for the wrong reason.
    #[test]
    fn over_limit_truncated_and_hostile_input_is_refused_and_keeps_the_last_good_draft() {
        let good = parse_build(EXAMPLE_BUILD_XML.as_bytes(), Role::Equipped, Some(key()))
            .expect("example parses");
        let mut last_good = good.clone();

        // About 16 KiB of code inflates past the XML limit.
        let mut inflation = ZlibEncoder::new(Vec::new(), Compression::fast());
        inflation
            .write_all(&vec![0u8; MAX_XML_BYTES + 1])
            .expect("test XML compresses");
        let bomb = URL_SAFE.encode(inflation.finish().expect("test XML compresses"));
        assert_eq!(
            paste(&mut last_good, bomb.as_bytes()),
            Err(ImportError::TooLarge {
                what: "decoded XML",
                limit: MAX_XML_BYTES,
            })
        );

        let oversized = vec![b'A'; MAX_CODE_BYTES + 1];
        assert_eq!(
            paste(&mut last_good, &oversized),
            Err(ImportError::TooLarge {
                what: "PoB code",
                limit: MAX_CODE_BYTES,
            })
        );

        // Cut on a base64 boundary, so the text decodes and the zlib stream ends early.
        let whole = code(EXAMPLE_BUILD_XML, true);
        let truncated = &whole[..whole.len() / 2 / 4 * 4];
        assert!(matches!(
            paste(&mut last_good, truncated.as_bytes()),
            Err(ImportError::BadEncoding(_))
        ));

        let wrong_root = EXAMPLE_BUILD_XML.replace("PathOfBuilding2", "PathOfBuilding");
        assert_eq!(
            paste(&mut last_good, wrong_root.as_bytes()),
            Err(ImportError::WrongRoot("PathOfBuilding".to_string()))
        );

        let script = EXAMPLE_BUILD_XML.replace("<Config>", "<Config><script>run()</script>");
        assert_eq!(
            paste(&mut last_good, script.as_bytes()),
            Err(ImportError::Refused("a script element"))
        );

        let declared = format!(
            "<!DOCTYPE PathOfBuilding2 [<!ENTITY boom \"x\">]>{EXAMPLE_BUILD_XML}"
        );
        assert_eq!(
            paste(&mut last_good, declared.as_bytes()),
            Err(ImportError::Refused("a DOCTYPE or entity declaration"))
        );

        // The root counts as one level, so 64 inner elements nest 65 deep.
        let deep = format!(
            "<PathOfBuilding2>{}{}</PathOfBuilding2>",
            "<a>".repeat(MAX_XML_DEPTH),
            "</a>".repeat(MAX_XML_DEPTH)
        );
        assert_eq!(paste(&mut last_good, deep.as_bytes()), Err(ImportError::TooDeep));

        assert_eq!(paste(&mut last_good, &[0xff, b'<']), Err(ImportError::NotUtf8));

        assert_eq!(
            parse_item(&vec![b'A'; MAX_ITEM_BYTES + 1], "big").unwrap_err(),
            ImportError::TooLarge {
                what: "item text",
                limit: MAX_ITEM_BYTES,
            }
        );

        assert_eq!(last_good, good);
    }
}
