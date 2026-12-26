//! Feature bundles (extension spec page `feature-bundle` 0.4.0): the
//! manifest `feature.toml` with its `[owner]` table, the archive checks,
//! signatures, resolving a bundle against the zone, and moving settings from
//! one version to the next. A bundle with no module needs a pack (a
//! pack-only bundle, 0.3.0) or a native server half.
//!
//! Since 0.9.0 a bundle of `kind = "npcs"` is an NPC pack: its `server/`
//! holds NPC files, checked with `oss_npc`'s `check_npc_pack` (step 14). A
//! mode bundle may carry an `arena/` map and level files (step 15), checked
//! as the zone link checks them.
//!
//! The codes and messages are the spec's, word for word. The spec's
//! conformance vectors run against [`parse_feature`], [`check_feature`],
//! [`verify_signature`], [`resolve`] and [`migrate`]
//! (`tests/features_vectors.rs`). The zip rules are the pack format's, and
//! the reader is [`pack_archive`]'s.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::lua::settings;
use crate::modules::pack_archive::{self, CheckedPack, hex, sha256};

/// Largest bundle archive, in bytes (`too_large`).
pub const MAX_BUNDLE: usize = 8 * 1024 * 1024;
/// Most files in a bundle, `feature.toml` included (`too_many_files`).
pub const MAX_FILES: usize = 512;
/// Most files in `media/`.
pub const MAX_MEDIA_FILES: usize = 16;
/// Largest script in `server/`, declared size.
pub const MAX_SCRIPT: u64 = 256 * 1024;
/// Largest embedded pack archive, declared size.
pub const MAX_PACK: u64 = 4 * 1024 * 1024;
/// Largest `feature.toml`, `server/module.toml`, `README.md` or
/// `CHANGELOG.md`, declared size.
pub const MAX_TEXT_FILE: u64 = 64 * 1024;
/// Largest file in `media/`, declared size.
pub const MAX_MEDIA: u64 = 1024 * 1024;
/// Largest unpacked total, declared sizes.
pub const MAX_UNPACKED: u64 = 16 * 1024 * 1024;
/// Largest NPC pack file in `server/` (0.9.0), declared size.
pub const MAX_NPC_FILE: u64 = 64 * 1024;
/// Largest map in `arena/` (0.9.0), declared size.
pub const MAX_ARENA_MAP: u64 = 2 * 1024 * 1024;
/// Largest level file in `arena/` (0.9.0), declared size.
pub const MAX_ARENA_LVZ: u64 = 4 * 1024 * 1024;
/// Most files in `arena/` (0.9.0).
pub const MAX_ARENA_FILES: usize = 16;
/// Largest file in `graphics/` (0.12.0), declared size.
pub const MAX_GRAPHICS: u64 = 1024 * 1024;
/// Most files in `graphics/` (0.12.0).
pub const MAX_GRAPHICS_FILES: usize = 16;
/// Most `[[graphics_slot]]` entries (0.12.0).
pub const MAX_GRAPHICS_SLOTS: usize = 16;
/// Largest `max_width` or `max_height` of an object slot (0.12.0).
pub const MAX_GRAPHICS_SIDE: i64 = 2048;
/// Largest level-file object number an object slot may name (0.12.0).
pub const MAX_GRAPHICS_OBJECT: i64 = 32767;

/// The stock sheets a `sheet` slot may name (0.12.0), from both of the pack
/// format's tables ("Stock sheets", the HUD sheets since pack-format
/// 0.13.0), each with its width and height in pixels.
pub const STOCK_SHEETS: [(&str, u32, u32); 43] = [
    ("ships", 360, 1152),
    ("ship1", 360, 144),
    ("ship2", 360, 144),
    ("ship3", 360, 144),
    ("ship4", 360, 144),
    ("ship5", 360, 144),
    ("ship6", 360, 144),
    ("ship7", 360, 144),
    ("ship8", 360, 144),
    ("bullets", 20, 50),
    ("bombs", 160, 208),
    ("mines", 160, 128),
    ("shrapnel", 80, 48),
    ("prizes", 160, 16),
    ("explode0", 112, 16),
    ("explode1", 288, 288),
    ("powerb", 160, 48),
    ("goal", 144, 32),
    ("flag", 160, 32),
    ("warppnt", 160, 16),
    ("wall", 160, 32),
    ("gradient", 14, 8),
    ("explode2", 320, 880),
    ("empburst", 400, 160),
    ("warp", 288, 144),
    ("exhaust", 304, 32),
    ("trail", 160, 80),
    ("rocket", 312, 48),
    ("repel", 480, 192),
    ("shield", 160, 16),
    ("super", 160, 16),
    ("over1", 240, 32),
    ("over2", 320, 96),
    ("over3", 240, 32),
    ("over4", 480, 192),
    ("over5", 320, 480),
    ("hlthbar", 232, 28),
    ("engyfont", 160, 24),
    ("icons", 234, 144),
    ("icondoor", 132, 26),
    ("led", 70, 10),
    ("radarh", 75, 7),
    ("radarv", 7, 62),
];
/// Most banner packs in `[uses] banners` (0.9.0).
const MAX_BANNERS: usize = 16;
/// Longest bundle path, in bytes.
const MAX_PATH: usize = 128;
/// Largest signature file, in bytes.
pub const MAX_SIGNATURE: usize = 512;

/// A problem with a bundle or its signature: the spec's `code`, `where` it
/// is, the one-sentence `message`, and for `module_invalid` and
/// `pack_invalid` the inner problem's code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub code: &'static str,
    pub at: Option<String>,
    pub message: String,
    pub inner: Option<&'static str>,
}

impl Problem {
    fn new(code: &'static str, at: Option<&str>, message: String) -> Self {
        Self {
            code,
            at: at.map(str::to_string),
            message,
            inner: None,
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Problem {}

// ---- the manifest ---------------------------------------------------------

/// `pack`: the bundle's pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackDecl {
    pub id: String,
    pub version: String,
    pub sha256: String,
    pub cosmetic: bool,
}

impl PackDecl {
    /// The pack's path in the bundle: `pack/<id>-<version>.zip`.
    pub fn path(&self) -> String {
        format!("pack/{}-{}.zip", self.id, self.version)
    }

    /// Where the bundle may carry the pack's signature (0.13.0):
    /// `pack/<id>-<version>.pack.sig`.
    pub fn signature_path(&self) -> String {
        format!("pack/{}-{}.pack.sig", self.id, self.version)
    }
}

/// `[requires]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Requires {
    pub server_api: Option<String>,
    pub client_api: Option<String>,
    /// Capability requirements, as written.
    pub server: Vec<String>,
    /// Feature requirements, as written.
    pub features: Vec<String>,
}

/// `[uses] ledger`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ledger {
    pub earn_per_player_hour: u32,
    pub spend_per_player_hour: u32,
    pub items: Vec<String>,
    pub items_per_player_hour: u32,
}

/// `[uses]`: what the module may do in the zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uses {
    pub ledger: Option<Ledger>,
    /// `none` or `module`.
    pub store: String,
    /// `zone` and/or `arena`.
    pub scope: Vec<String>,
    /// The banner packs an NPC pack grants from (0.9.0); empty otherwise.
    pub banners: Vec<String>,
}

impl Default for Uses {
    fn default() -> Self {
        Self {
            ledger: None,
            store: "none".into(),
            scope: vec!["zone".into(), "arena".into()],
            banners: Vec::new(),
        }
    }
}

/// One `[migrate]` entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Migration {
    /// Old key → new key, in byte order of the old key.
    pub rename: Vec<(String, String)>,
    pub drop: Vec<String>,
}

/// A number in `[owner]`: a whole number or, for a `number` setting, a
/// float. Never NaN or infinite.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OwnerNum {
    Int(i64),
    Float(f64),
}

// Never NaN, so equality is total.
impl Eq for OwnerNum {}

impl OwnerNum {
    pub fn as_f64(self) -> f64 {
        match self {
            Self::Int(i) => i as f64,
            Self::Float(f) => f,
        }
    }
}

/// One `[owner] settings` entry: what an owner may set it to, narrowing the
/// module's own schema.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnerLimits {
    pub min: Option<OwnerNum>,
    pub max: Option<OwnerNum>,
    pub choices: Option<Vec<String>>,
}

/// `[owner]` (0.4.0): the publisher's consent to owners installing the
/// feature, and the settings they may set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Owner {
    /// Key as written → limits, in byte order of the keys.
    pub settings: Vec<(String, OwnerLimits)>,
}

/// A valid `feature.toml`, with the defaults filled in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feature {
    pub id: String,
    pub version: String,
    pub name: String,
    pub summary: String,
    pub license: String,
    pub authors: Vec<String>,
    pub homepage: Option<String>,
    /// `Some("server/")` when the bundle has a module.
    pub module: Option<String>,
    pub pack: Option<PackDecl>,
    pub requires: Requires,
    pub uses: Uses,
    /// Version → entry, in byte order of the versions.
    pub migrate: BTreeMap<String, Migration>,
    /// `[owner]`, when the bundle has one.
    pub owner: Option<Owner>,
    /// `[pack_settings]` (0.5.0): key as written → the pack choice, in byte
    /// order of the keys. Empty without the table.
    pub pack_settings: BTreeMap<String, PackChoice>,
    /// `kind` (0.9.0): `Some("npcs")` for an NPC pack.
    pub kind: Option<String>,
    /// `[[graphics_slot]]` (0.12.0), in the manifest's order. Empty without
    /// it.
    pub graphics_slots: Vec<GraphicsSlot>,
}

/// A graphics slot (feature-bundle 0.12.0): a picture an arena may pick for
/// the mode in place of the one it comes with. Exactly one of `sheet` and
/// `object` is set, and `max_width` and `max_height` with `object` only.
///
/// A feature's store record keeps its slots (zone-link 0.29.0), so the
/// zone builds its graphics files without reading the bundle again.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GraphicsSlot {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// The stock sheet the pick replaces for everyone in the arena.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet: Option<String>,
    /// The level-file object, 0–32767, that shows the picture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
    /// The slot's own picture, directly in `graphics/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stock: Option<String>,
}

impl GraphicsSlot {
    /// The largest picture the slot takes, and whether it must be exactly
    /// that size (a sheet) or at most it (an object).
    pub fn fits(&self) -> (u32, u32, bool) {
        match &self.sheet {
            Some(sheet) => {
                let (w, h) = stock_sheet(sheet).unwrap_or((0, 0));
                (w, h, true)
            }
            None => (
                self.max_width.unwrap_or(0),
                self.max_height.unwrap_or(0),
                false,
            ),
        }
    }
}

/// A stock sheet's width and height, if `name` is one.
pub fn stock_sheet(name: &str) -> Option<(u32, u32)> {
    STOCK_SHEETS
        .iter()
        .find(|(n, _, _)| *n == name)
        .map(|(_, w, h)| (*w, *h))
}

impl Feature {
    /// Whether the bundle is an NPC pack (`kind = "npcs"`, 0.9.0).
    pub fn is_npc_pack(&self) -> bool {
        self.kind.as_deref() == Some(KIND_NPCS)
    }
}

/// The one `kind` (0.9.0).
pub const KIND_NPCS: &str = "npcs";

/// A pack choice (feature-bundle 0.5.0, "Pack choices"): a setting the zone
/// passes to the bundle's pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackChoice {
    /// `{ type = "choice", from = "layouts" }`: one of the embedded pack's
    /// `[[layout]]` ids.
    Layout,
    /// `{ type = "point" }` (0.7.0): a tile of the arena's map.
    Point,
    /// `{ type = "path", min, max }` (0.7.0): `min` to `max` tiles in order.
    Path { min: usize, max: usize },
}

impl PackChoice {
    /// The entry's `type`, as the manifest writes it.
    pub fn kind(self) -> &'static str {
        match self {
            PackChoice::Layout => "choice",
            PackChoice::Point => "point",
            PackChoice::Path { .. } => "path",
        }
    }

    /// The entry's `from`, as the manifest writes it: a layout choice's only.
    pub fn source(self) -> Option<&'static str> {
        matches!(self, PackChoice::Layout).then_some("layouts")
    }

    /// A map-bound choice as the setting type it is checked as.
    pub fn setting_kind(self) -> Option<settings::Kind> {
        match self {
            PackChoice::Layout => None,
            PackChoice::Point => Some(settings::Kind::Point),
            PackChoice::Path { min, max } => Some(settings::Kind::Path { min, max }),
        }
    }

    /// The room the pack's settings store keeps for its zone key
    /// `feature.<key>` while unset (pack-settings 0.3.0): the key's length and
    /// its longest value, an id of 32 bytes, a point's 9 or a path's
    /// `10 × max − 1`.
    pub fn room(self, key: &str) -> usize {
        let longest = match self {
            PackChoice::Layout => 32,
            PackChoice::Point => 9,
            PackChoice::Path { max, .. } => 10 * max - 1,
        };
        "feature.".len() + key.len() + longest
    }
}

/// A pack choice key (feature-bundle 0.7.0): 1 to 24 of `a`–`z`, `0`–`9`
/// and `_`, beginning with a letter.
fn is_choice_key(k: &str) -> bool {
    (1..=24).contains(&k.len())
        && k.as_bytes()[0].is_ascii_lowercase()
        && k.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

impl Feature {
    /// The pack choice a setting key names, compared without regard to
    /// case, with its key as `[pack_settings]` spells it.
    pub fn pack_choice(&self, key: &str) -> Option<(&str, PackChoice)> {
        self.pack_settings
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(k, c)| (k.as_str(), *c))
    }
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

fn missing(f: &str) -> Problem {
    Problem::new(
        "missing_field",
        Some(f),
        format!("feature.toml is missing the required field \"{f}\"."),
    )
}

fn wrong_type(f: &str, t: &str) -> Problem {
    Problem::new("wrong_type", Some(f), format!("{f} must be {t}."))
}

fn bad_length(f: &str, at: &str, lo: usize, hi: usize) -> Problem {
    Problem::new(
        "bad_length",
        Some(at),
        format!("{f} must be {lo} to {hi} characters long."),
    )
}

fn invalid_id(f: &str, v: &str) -> Problem {
    Problem::new(
        "invalid_id",
        Some(f),
        format!(
            "{f} \"{v}\" is not a valid id: use lowercase letters, digits, \".\", \"_\" or \"-\" (at most 64)."
        ),
    )
}

fn invalid_version(f: &str, v: &str) -> Problem {
    Problem::new(
        "invalid_version",
        Some(f),
        format!("{f} \"{v}\" is not a version like \"1.0.0\" (each part at most 65535)."),
    )
}

fn too_many(f: &str, n: usize) -> Problem {
    Problem::new(
        "too_many",
        Some(f),
        format!("{f} may list at most {n} entries."),
    )
}

fn bad_range(f: &str, v: &str) -> Problem {
    Problem::new(
        "bad_range",
        Some(f),
        format!("{f} \"{v}\" is not a version range like \">=0.4, <1\"."),
    )
}

fn bad_requirement(f: &str, v: &str) -> Problem {
    Problem::new(
        "bad_requirement",
        Some(f),
        format!("{f} entry \"{v}\" is not a valid requirement, or repeats one."),
    )
}

fn bad_uses(f: &str, v: &str) -> Problem {
    Problem::new(
        "bad_uses",
        Some(f),
        format!("{f} \"{v}\" is not allowed in [uses]."),
    )
}

fn bad_owner(f: &str, v: &str) -> Problem {
    Problem::new(
        "bad_owner",
        Some("owner"),
        format!("{f} \"{v}\" is not allowed in [owner]."),
    )
}

fn owner_mismatch(k: &str, d: &str) -> Problem {
    Problem::new(
        "owner_mismatch",
        Some("owner.settings"),
        format!("[owner] settings \"{k}\" does not fit the module: {d}"),
    )
}

fn bad_migrate(v: &str, d: &str) -> Problem {
    Problem::new(
        "bad_migrate",
        Some("migrate"),
        format!("[migrate] \"{v}\" is not a valid entry: {d}"),
    )
}

/// A value as the manifest wrote it, for a message.
fn written(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        toml::Value::Integer(n) => n.to_string(),
        toml::Value::Float(n) => n.to_string(),
        toml::Value::Boolean(b) => b.to_string(),
        toml::Value::Datetime(d) => d.to_string(),
        toml::Value::Array(a) => {
            let items: Vec<String> = a.iter().map(written).collect();
            format!("[{}]", items.join(", "))
        }
        toml::Value::Table(_) => "{...}".into(),
    }
}

fn text(f: &str, v: &toml::Value) -> Result<String, Problem> {
    v.as_str()
        .map(str::to_string)
        .ok_or_else(|| wrong_type(f, "text"))
}

fn sized(f: &str, v: &toml::Value, lo: usize, hi: usize) -> Result<String, Problem> {
    let s = text(f, v)?;
    if !(lo..=hi).contains(&chars(&s)) {
        return Err(bad_length(f, f, lo, hi));
    }
    Ok(s)
}

fn text_list(f: &str, v: &toml::Value) -> Result<Vec<String>, Problem> {
    let list = v
        .as_array()
        .ok_or_else(|| wrong_type(f, "a list of text"))?;
    list.iter()
        .map(|i| i.as_str().map(str::to_string))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| wrong_type(f, "a list of text"))
}

/// A version of one to three decimal parts, no leading zeros, each at most
/// 65535; missing parts are 0.
fn short_version(s: &str) -> Option<[u32; 3]> {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let mut out = [0u32; 3];
    for (i, p) in parts.iter().enumerate() {
        if p.is_empty()
            || !p.bytes().all(|b| b.is_ascii_digit())
            || (p.len() > 1 && p.starts_with('0'))
            || p.len() > 5
        {
            return None;
        }
        let n: u32 = p.parse().ok()?;
        if n > 65535 {
            return None;
        }
        out[i] = n;
    }
    Some(out)
}

/// A full `major.minor.patch` version, as numbers.
pub fn version_parts(s: &str) -> Option<[u32; 3]> {
    if pack_archive::is_version(s) {
        short_version(s)
    } else {
        None
    }
}

/// A version range: one to four comparators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Range(Vec<(&'static str, [u32; 3])>);

impl Range {
    pub fn parse(s: &str) -> Option<Self> {
        let mut out = Vec::new();
        for c in s.split(',') {
            let c = c.trim_matches(' ');
            let (op, rest) = [">=", "<=", ">", "<", "="]
                .iter()
                .find_map(|op| c.strip_prefix(op).map(|r| (*op, r)))?;
            out.push((op, short_version(rest)?));
        }
        (1..=4).contains(&out.len()).then_some(Self(out))
    }

    /// Whether `v` is in the range.
    pub fn admits(&self, v: [u32; 3]) -> bool {
        self.0.iter().all(|(op, w)| match *op {
            ">=" => v >= *w,
            "<=" => v <= *w,
            ">" => v > *w,
            "<" => v < *w,
            _ => v == *w,
        })
    }
}

fn is_capability(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// A capability requirement: the name and the least version (0 for any).
pub fn capability_requirement(s: &str) -> Option<(String, u32)> {
    let (name, least) = match s.split_once(">=") {
        None => (s, 0),
        Some((n, v)) => {
            if v.is_empty()
                || !v.bytes().all(|b| b.is_ascii_digit())
                || (v.len() > 1 && v.starts_with('0'))
                || v.len() > 5
            {
                return None;
            }
            let v: u32 = v.parse().ok()?;
            if !(1..=65535).contains(&v) {
                return None;
            }
            (n, v)
        }
    };
    is_capability(name).then(|| (name.to_string(), least))
}

/// A feature requirement: the id and its range, if any.
pub fn feature_requirement(s: &str) -> Option<(String, Option<Range>)> {
    let end = s.find(['<', '>', '=']).unwrap_or(s.len());
    let (id, range) = s.split_at(end);
    if !pack_archive::is_pack_id(id) {
        return None;
    }
    if range.is_empty() {
        return Some((id.to_string(), None));
    }
    Some((id.to_string(), Some(Range::parse(range)?)))
}

/// A setting key: 1–64 of letters, digits and `_`.
fn is_setting_key(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The prefix of an `[owner] settings` key that names a look setting of the
/// bundle's pack (0.8.0), matched without regard to case.
pub const LOOK_PREFIX: &str = "look.";

/// The look setting key an `[owner] settings` key names, `look.` and the
/// rest without regard to case, or `None` for any other key.
pub fn look_key(key: &str) -> Option<&str> {
    let head = key.get(..LOOK_PREFIX.len())?;
    head.eq_ignore_ascii_case(LOOK_PREFIX)
        .then(|| &key[LOOK_PREFIX.len()..])
}

/// An `[owner] settings` key (0.8.0): a setting key, or `look.` and 1–24 of
/// letters, digits and `_`.
fn is_owner_key(s: &str) -> bool {
    match look_key(s) {
        Some(k) => {
            (1..=24).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        }
        None => is_setting_key(s),
    }
}

/// Parses `feature.toml`, stopping at the first problem in the spec's order.
pub fn parse_feature(text_: &str) -> Result<Feature, Problem> {
    let doc: toml::Table = text_.parse().map_err(|_| {
        Problem::new(
            "toml_syntax",
            Some("feature.toml"),
            "feature.toml is not valid TOML.".into(),
        )
    })?;
    let req = |f: &str| doc.get(f).ok_or_else(|| missing(f));

    let id = text("id", req("id")?)?;
    if !pack_archive::is_pack_id(&id) {
        return Err(invalid_id("id", &id));
    }
    let version = text("version", req("version")?)?;
    if !pack_archive::is_version(&version) {
        return Err(invalid_version("version", &version));
    }
    let name = sized("name", req("name")?, 1, 64)?;
    let summary = sized("summary", req("summary")?, 1, 200)?;
    let license = sized("license", req("license")?, 1, 64)?;
    let authors = match doc.get("authors") {
        None => Vec::new(),
        Some(v) => {
            let a = text_list("authors", v)?;
            if a.len() > 16 {
                return Err(too_many("authors", 16));
            }
            if a.iter().any(|x| !(1..=64).contains(&chars(x))) {
                return Err(bad_length("each of authors", "authors", 1, 64));
            }
            a
        }
    };
    let homepage = match doc.get("homepage") {
        None => None,
        Some(v) => {
            let h = sized("homepage", v, 1, 256)?;
            if !(h.starts_with("https://") || h.starts_with("http://")) {
                return Err(Problem::new(
                    "bad_homepage",
                    Some("homepage"),
                    "homepage must be a web address starting with https:// or http://.".into(),
                ));
            }
            Some(h)
        }
    };
    let module = match doc.get("module") {
        None => None,
        Some(v) => {
            let m = text("module", v)?;
            if m != "server/" {
                return Err(Problem::new(
                    "bad_module",
                    Some("module"),
                    "module must be \"server/\".".into(),
                ));
            }
            Some(m)
        }
    };
    let pack = match doc.get("pack") {
        None => None,
        Some(v) => Some(parse_pack(v)?),
    };
    let kind = match doc.get("kind") {
        None => None,
        Some(v) => {
            if text("kind", v)? != KIND_NPCS {
                return Err(Problem::new(
                    "bad_kind",
                    Some("kind"),
                    "kind must be \"npcs\".".into(),
                ));
            }
            Some(KIND_NPCS.to_string())
        }
    };
    let requires = parse_requires(doc.get("requires"), &id, module.is_some(), pack.is_some())?;
    let uses = match doc.get("uses") {
        None => Uses::default(),
        Some(v) => parse_uses(v, &requires, kind.is_some())?,
    };
    if kind.is_some() && !names_capability(&requires, "npc") {
        return Err(Problem::new(
            "npc_not_required",
            Some("requires.server"),
            "kind = \"npcs\" needs \"npc\" in [requires] server.".into(),
        ));
    }
    let migrate = match doc.get("migrate") {
        None => BTreeMap::new(),
        Some(v) => parse_migrate(v, &version)?,
    };
    let owner = match doc.get("owner") {
        None => None,
        Some(v) => Some(parse_owner(v)?),
    };
    let pack_settings = match doc.get("pack_settings") {
        None => BTreeMap::new(),
        Some(_) if pack.is_none() => return Err(bad_requires("pack_settings", "a pack")),
        Some(v) => parse_pack_settings(v)?,
    };
    // 0.12.0, after [pack_settings]
    let graphics_slots = match doc.get("graphics_slot") {
        None => Vec::new(),
        Some(v) => parse_graphics_slots(v, module.is_some())?,
    };
    Ok(Feature {
        id,
        version,
        name,
        summary,
        license,
        authors,
        homepage,
        module,
        pack,
        requires,
        uses,
        migrate,
        owner,
        pack_settings,
        kind,
        graphics_slots,
    })
}

fn bad_graphics_slot(f: &str, v: &str) -> Problem {
    Problem::new(
        "bad_graphics_slot",
        Some("graphics_slot"),
        format!("{f} \"{v}\" is not allowed in [[graphics_slot]]."),
    )
}

/// A slot id (0.12.0): 1–24 of `a`–`z`, `0`–`9` and `_`, beginning with a
/// letter.
fn is_slot_id(s: &str) -> bool {
    (1..=24).contains(&s.len())
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// The members of a graphics slot, in the order they are checked.
const SLOT_MEMBERS: [&str; 8] = [
    "id",
    "label",
    "hint",
    "sheet",
    "object",
    "max_width",
    "max_height",
    "stock",
];

/// `[[graphics_slot]]` (0.12.0, `bad_graphics_slot`), in the spec's order:
/// the array and its length, then each entry in order, and within a slot
/// its members in [`SLOT_MEMBERS`] order and an unknown member last. A
/// valid `object` without a module is `bad_requires` before the slot's
/// next member.
fn parse_graphics_slots(v: &toml::Value, has_module: bool) -> Result<Vec<GraphicsSlot>, Problem> {
    let list = v
        .as_array()
        .ok_or_else(|| bad_graphics_slot("graphics_slot", "graphics_slot"))?;
    if list.len() > MAX_GRAPHICS_SLOTS {
        return Err(bad_graphics_slot("graphics_slot", &list.len().to_string()));
    }
    let mut slots: Vec<GraphicsSlot> = Vec::new();
    for (i, entry) in list.iter().enumerate() {
        let n = i + 1;
        let t = entry
            .as_table()
            .ok_or_else(|| bad_graphics_slot("graphics_slot", &n.to_string()))?;
        let f = format!("graphics_slot[{n}]");
        let bad = |v: &str| bad_graphics_slot(&f, v);
        let text_member = |k: &str| -> Result<Option<&str>, Problem> {
            match t.get(k) {
                None => Ok(None),
                Some(v) => v.as_str().map(Some).ok_or_else(|| bad(k)),
            }
        };
        let id = text_member("id")?.ok_or_else(|| bad("id"))?;
        if !is_slot_id(id) || slots.iter().any(|s| s.id == id) {
            return Err(bad(id));
        }
        let label = text_member("label")?.ok_or_else(|| bad("label"))?;
        if !(1..=48).contains(&chars(label)) {
            return Err(bad(label));
        }
        let hint = text_member("hint")?;
        if let Some(h) = hint
            && !(1..=200).contains(&chars(h))
        {
            return Err(bad(h));
        }
        let sheet = text_member("sheet")?;
        if let Some(sh) = sheet {
            if stock_sheet(sh).is_none() || slots.iter().any(|s| s.sheet.as_deref() == Some(sh)) {
                return Err(bad(sh));
            }
        } else if !t.contains_key("object") {
            return Err(bad("sheet"));
        }
        let object = match t.get("object") {
            None => None,
            Some(_) if sheet.is_some() => return Err(bad("object")),
            Some(toml::Value::Integer(o)) => {
                if !(0..=MAX_GRAPHICS_OBJECT).contains(o)
                    || slots.iter().any(|s| s.object.map(i64::from) == Some(*o))
                {
                    return Err(bad(&o.to_string()));
                }
                if !has_module {
                    return Err(Problem::new(
                        "bad_requires",
                        Some("graphics_slot"),
                        format!("{f}.object is only for a bundle with a module."),
                    ));
                }
                Some(*o as u16)
            }
            Some(_) => return Err(bad("object")),
        };
        let side = |k: &str| -> Result<Option<u32>, Problem> {
            match (t.get(k), object) {
                (None, None) => Ok(None),
                (None, Some(_)) | (Some(_), None) => Err(bad(k)),
                (Some(toml::Value::Integer(n)), Some(_)) => {
                    if (1..=MAX_GRAPHICS_SIDE).contains(n) {
                        Ok(Some(*n as u32))
                    } else {
                        Err(bad(&n.to_string()))
                    }
                }
                (Some(_), Some(_)) => Err(bad(k)),
            }
        };
        let max_width = side("max_width")?;
        let max_height = side("max_height")?;
        let stock = text_member("stock")?;
        if let Some(p) = stock {
            let ok = is_bundle_path(p)
                && direct(p, "graphics/").is_some()
                && (p.ends_with(".png") || p.ends_with(".bmp"));
            if !ok {
                return Err(bad(p));
            }
        }
        if let Some(k) = t.keys().find(|k| !SLOT_MEMBERS.contains(&k.as_str())) {
            return Err(bad(k));
        }
        slots.push(GraphicsSlot {
            id: id.to_string(),
            label: label.to_string(),
            hint: hint.map(str::to_string),
            sheet: sheet.map(str::to_string),
            object,
            max_width,
            max_height,
            stock: stock.map(str::to_string),
        });
    }
    Ok(slots)
}

/// Whether `[requires] server` names the capability `name`.
fn names_capability(requires: &Requires, name: &str) -> bool {
    requires
        .server
        .iter()
        .filter_map(|e| capability_requirement(e))
        .any(|(n, _)| n == name)
}

fn bad_pack_settings(f: &str, v: &str) -> Problem {
    Problem::new(
        "bad_pack_settings",
        Some("pack_settings"),
        format!("{f} \"{v}\" is not allowed in [pack_settings]."),
    )
}

/// `[pack_settings]`'s shape (`bad_pack_settings`), in the spec's order:
/// the table, then each key in byte order (the key rule, at most 8), and
/// within an entry `type`, whether its kind fits the key, then `from`, or a
/// path's `min` and `max` and `min` over `max`, then an unknown member.
fn parse_pack_settings(v: &toml::Value) -> Result<BTreeMap<String, PackChoice>, Problem> {
    let t = v
        .as_table()
        .ok_or_else(|| bad_pack_settings("pack_settings", "pack_settings"))?;
    let mut keys: Vec<&String> = t.keys().collect();
    keys.sort();
    let mut out = BTreeMap::new();
    for (i, key) in keys.into_iter().enumerate() {
        if !is_choice_key(key) || i >= 8 {
            return Err(bad_pack_settings("pack_settings", key));
        }
        let e = t[key]
            .as_table()
            .ok_or_else(|| bad_pack_settings("pack_settings", key))?;
        let at = format!("pack_settings.{key}");
        let kind = match e.get("type") {
            None => return Err(bad_pack_settings(&at, "type")),
            Some(toml::Value::String(s)) if matches!(s.as_str(), "choice" | "point" | "path") => {
                s.as_str()
            }
            Some(other) => return Err(bad_pack_settings(&at, &written(other))),
        };
        if (kind == "choice") != (key == "layout") {
            return Err(bad_pack_settings("pack_settings", key));
        }
        let (choice, allowed): (PackChoice, &[&str]) = match kind {
            "choice" => {
                match e.get("from") {
                    None => return Err(bad_pack_settings(&at, "from")),
                    Some(toml::Value::String(s)) if s == "layouts" => {}
                    Some(other) => return Err(bad_pack_settings(&at, &written(other))),
                }
                (PackChoice::Layout, &["type", "from"])
            }
            "point" => (PackChoice::Point, &["type"]),
            _ => {
                let count = |m: &str, default: usize| match e.get(m) {
                    None => Ok(default),
                    Some(toml::Value::Integer(n)) if (2..=64).contains(n) => Ok(*n as usize),
                    Some(other) => Err(bad_pack_settings(&at, &written(other))),
                };
                let min = count("min", 2)?;
                let max = count("max", 64)?;
                if min > max {
                    return Err(bad_pack_settings(&at, &min.to_string()));
                }
                (PackChoice::Path { min, max }, &["type", "min", "max"])
            }
        };
        let mut members: Vec<&String> = e.keys().collect();
        members.sort();
        if let Some(m) = members.iter().find(|m| !allowed.contains(&m.as_str())) {
            return Err(bad_pack_settings(&at, m));
        }
        out.insert(key.clone(), choice);
    }
    Ok(out)
}

/// `[owner]`'s shape (`bad_owner`), in the spec's order: the table, its
/// keys, `settings`, then each entry in byte order of its key.
fn parse_owner(v: &toml::Value) -> Result<Owner, Problem> {
    let t = v.as_table().ok_or_else(|| bad_owner("owner", "owner"))?;
    let mut keys: Vec<&String> = t.keys().collect();
    keys.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    if let Some(k) = keys.iter().find(|k| k.as_str() != "settings") {
        return Err(bad_owner("owner", k));
    }
    let Some(st) = t.get("settings") else {
        return Ok(Owner::default());
    };
    let st = st
        .as_table()
        .ok_or_else(|| bad_owner("owner", "settings"))?;
    if st.len() > 64 {
        return Err(bad_owner("owner.settings", "{}"));
    }
    let mut entries: Vec<(&String, &toml::Value)> = st.iter().collect();
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut seen = BTreeSet::new();
    let mut settings = Vec::new();
    for (key, entry) in entries {
        if !is_owner_key(key) || !seen.insert(key.to_ascii_lowercase()) {
            return Err(bad_owner("owner.settings", key));
        }
        let e = entry
            .as_table()
            .ok_or_else(|| bad_owner("owner.settings", key))?;
        let at = format!("owner.settings.{key}");
        let mut members: Vec<&String> = e.keys().collect();
        members.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        if let Some(m) = members
            .iter()
            .find(|m| !matches!(m.as_str(), "min" | "max" | "choices"))
        {
            return Err(bad_owner(&at, m));
        }
        let num = |m: &str| -> Result<Option<OwnerNum>, Problem> {
            match e.get(m) {
                None => Ok(None),
                Some(toml::Value::Integer(i)) => Ok(Some(OwnerNum::Int(*i))),
                Some(toml::Value::Float(f)) if f.is_finite() => Ok(Some(OwnerNum::Float(*f))),
                Some(_) => Err(bad_owner(&at, m)),
            }
        };
        let min = num("min")?;
        let max = num("max")?;
        let choices = match e.get("choices") {
            None => None,
            Some(c) => {
                let list = c.as_array().ok_or_else(|| bad_owner(&at, "choices"))?;
                if list.is_empty() || list.len() > 32 {
                    return Err(bad_owner(&at, "choices"));
                }
                let mut out: Vec<String> = Vec::new();
                for item in list {
                    match item.as_str() {
                        Some(x) if (1..=32).contains(&chars(x)) && !out.iter().any(|o| o == x) => {
                            out.push(x.to_string());
                        }
                        _ => return Err(bad_owner(&at, &written(item))),
                    }
                }
                Some(out)
            }
        };
        settings.push((key.clone(), OwnerLimits { min, max, choices }));
    }
    Ok(Owner { settings })
}

/// A setting type's name as a module manifest writes it.
fn kind_name(k: &settings::Kind) -> &'static str {
    use settings::Kind;
    match k {
        Kind::Int { .. } => "int",
        Kind::Number { .. } => "number",
        Kind::Bool => "bool",
        Kind::Choice(_) => "choice",
        Kind::Text { .. } => "text",
        Kind::Freq => "freq",
        Kind::Region => "region",
        Kind::Regions { .. } => "regions",
        Kind::Staged { .. } => "staged_regions",
        Kind::Point => "point",
        Kind::Path { .. } => "path",
        Kind::Stops { .. } => "stops",
    }
}

/// `[owner] settings` against the module's schema (`owner_mismatch`): each
/// entry in byte order of its key, each in the order of the spec's Owner
/// section. A bundle without a module has no settings. Since 0.6.0 a
/// `staged_regions` setting may be one, its `min` and `max` counting stages.
pub fn check_owner(owner: &Owner, schema: Option<&[settings::Setting]>) -> Result<(), Problem> {
    use settings::Kind;
    for (key, lim) in &owner.settings {
        let Some(set) = schema
            .unwrap_or_default()
            .iter()
            .find(|s| s.key.eq_ignore_ascii_case(key))
        else {
            return Err(owner_mismatch(key, "the module has no such setting."));
        };
        let t = kind_name(&set.kind);
        let not_for =
            |m: &str| owner_mismatch(key, &format!("{m} is not allowed for a {t} setting."));
        // the setting's own range, as numbers; `None` when it has none
        let own: Option<(f64, f64)> = match &set.kind {
            Kind::Int { min, max } => Some((*min as f64, *max as f64)),
            Kind::Number { min, max } => Some((*min, *max)),
            Kind::Text { max } => Some((0.0, *max as f64)),
            Kind::Regions { min, max }
            | Kind::Staged { min, max }
            | Kind::Path { min, max }
            | Kind::Stops { min, max, .. } => Some((*min as f64, *max as f64)),
            _ => None,
        };
        let float_ok = matches!(set.kind, Kind::Number { .. });
        let min_ok = matches!(
            set.kind,
            Kind::Int { .. }
                | Kind::Number { .. }
                | Kind::Regions { .. }
                | Kind::Staged { .. }
                | Kind::Path { .. }
                | Kind::Stops { .. }
        );
        let max_ok = min_ok || matches!(set.kind, Kind::Text { .. });
        for (m, v, allowed) in [("min", lim.min, min_ok), ("max", lim.max, max_ok)] {
            let Some(v) = v else { continue };
            if !allowed || (!float_ok && matches!(v, OwnerNum::Float(_))) {
                return Err(not_for(m));
            }
            let (lo, hi) = own.unwrap_or_default();
            let x = v.as_f64();
            // min at least the setting's own min, max at most its own max
            let inside = if m == "min" { x >= lo } else { x <= hi };
            if !inside {
                return Err(owner_mismatch(
                    key,
                    &format!("{m} is outside the setting's own range."),
                ));
            }
        }
        if let Some(c) = &lim.choices {
            let Kind::Choice(own_choices) = &set.kind else {
                return Err(not_for("choices"));
            };
            if let Some(bad) = c.iter().find(|x| !own_choices.contains(x)) {
                return Err(owner_mismatch(
                    key,
                    &format!("\"{bad}\" is not one of the setting's choices."),
                ));
            }
        }
        if let Some((lo, hi)) = own {
            let a = lim.min.map_or(lo, OwnerNum::as_f64);
            let b = lim.max.map_or(hi, OwnerNum::as_f64);
            if a > b {
                return Err(owner_mismatch(key, "min is greater than max."));
            }
        }
    }
    Ok(())
}

fn parse_pack(v: &toml::Value) -> Result<PackDecl, Problem> {
    let t = v.as_table().ok_or_else(|| wrong_type("pack", "a table"))?;
    let req = |k: &str| t.get(k).ok_or_else(|| missing(&format!("pack.{k}")));
    let id = text("pack.id", req("id")?)?;
    if !pack_archive::is_pack_id(&id) {
        return Err(invalid_id("pack.id", &id));
    }
    let version = text("pack.version", req("version")?)?;
    if !pack_archive::is_version(&version) {
        return Err(invalid_version("pack.version", &version));
    }
    let sha = text("pack.sha256", req("sha256")?)?;
    if !(sha.len() == 64
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    {
        return Err(Problem::new(
            "bad_sha256",
            Some("pack.sha256"),
            "pack.sha256 must be a 64-character lowercase SHA-256.".into(),
        ));
    }
    let cosmetic = match t.get("cosmetic") {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| wrong_type("pack.cosmetic", "true or false"))?,
    };
    if let Some(k) = t
        .keys()
        .find(|k| !matches!(k.as_str(), "id" | "version" | "sha256" | "cosmetic"))
    {
        return Err(unknown_key("pack", k));
    }
    Ok(PackDecl {
        id,
        version,
        sha256: sha,
        cosmetic,
    })
}

fn unknown_key(f: &str, k: &str) -> Problem {
    Problem::new("unknown_key", Some(f), format!("{f} has no key \"{k}\"."))
}

fn bad_requires(f: &str, s: &str) -> Problem {
    Problem::new(
        "bad_requires",
        Some(f),
        format!("{f} is only for a bundle with {s}."),
    )
}

fn parse_requires(
    v: Option<&toml::Value>,
    own: &str,
    module: bool,
    pack: bool,
) -> Result<Requires, Problem> {
    let empty = toml::Table::new();
    let t = match v {
        None => &empty,
        Some(v) => v
            .as_table()
            .ok_or_else(|| wrong_type("requires", "a table"))?,
    };
    let server_api = match t.get("server_api") {
        None if module => return Err(missing("requires.server_api")),
        None => None,
        Some(v) => {
            let r = text("requires.server_api", v)?;
            if !module {
                return Err(bad_requires("requires.server_api", "a module"));
            }
            if Range::parse(&r).is_none() {
                return Err(bad_range("requires.server_api", &r));
            }
            Some(r)
        }
    };
    let client_api = match t.get("client_api") {
        None => None,
        Some(v) => {
            let r = text("requires.client_api", v)?;
            if !pack {
                return Err(bad_requires("requires.client_api", "a pack"));
            }
            if Range::parse(&r).is_none() {
                return Err(bad_range("requires.client_api", &r));
            }
            Some(r)
        }
    };
    let server = match t.get("server") {
        None => Vec::new(),
        Some(v) => {
            let list = text_list("requires.server", v)?;
            if list.len() > 16 {
                return Err(too_many("requires.server", 16));
            }
            let mut seen = BTreeSet::new();
            for e in &list {
                match capability_requirement(e) {
                    Some((name, _)) if seen.insert(name.clone()) => {}
                    _ => return Err(bad_requirement("requires.server", e)),
                }
            }
            list
        }
    };
    let features = match t.get("features") {
        None => Vec::new(),
        Some(v) => {
            let list = text_list("requires.features", v)?;
            if list.len() > 16 {
                return Err(too_many("requires.features", 16));
            }
            let mut seen = BTreeSet::new();
            for e in &list {
                let Some((id, _)) = feature_requirement(e) else {
                    return Err(bad_requirement("requires.features", e));
                };
                if id == own {
                    return Err(Problem::new(
                        "self_reference",
                        Some("requires.features"),
                        format!(
                            "requires.features entry cannot name this feature itself (\"{e}\")."
                        ),
                    ));
                }
                if !seen.insert(id) {
                    return Err(bad_requirement("requires.features", e));
                }
            }
            list
        }
    };
    if let Some(k) = t.keys().find(|k| {
        !matches!(
            k.as_str(),
            "server_api" | "client_api" | "server" | "features"
        )
    }) {
        return Err(unknown_key("requires", k));
    }
    Ok(Requires {
        server_api,
        client_api,
        server,
        features,
    })
}

fn amount(f: &str, v: &toml::Value, max: i64) -> Result<u32, Problem> {
    let n = v
        .as_integer()
        .ok_or_else(|| wrong_type(f, "a whole number"))?;
    if !(0..=max).contains(&n) {
        return Err(bad_uses(f, &written(v)));
    }
    Ok(n as u32)
}

fn parse_uses(v: &toml::Value, requires: &Requires, npc_pack: bool) -> Result<Uses, Problem> {
    let t = v.as_table().ok_or_else(|| wrong_type("uses", "a table"))?;
    let mut uses = Uses::default();
    if let Some(l) = t.get("ledger") {
        let lt = l
            .as_table()
            .ok_or_else(|| wrong_type("uses.ledger", "a table"))?;
        if !names_capability(requires, "ledger") {
            return Err(Problem::new(
                "ledger_not_required",
                Some("uses.ledger"),
                "[uses] ledger needs \"ledger\" in [requires] server.".into(),
            ));
        }
        let mut ledger = Ledger::default();
        if let Some(v) = lt.get("earn_per_player_hour") {
            ledger.earn_per_player_hour = amount("uses.ledger.earn_per_player_hour", v, 1_000_000)?;
        }
        if let Some(v) = lt.get("spend_per_player_hour") {
            ledger.spend_per_player_hour =
                amount("uses.ledger.spend_per_player_hour", v, 1_000_000)?;
        }
        if let Some(v) = lt.get("items") {
            let items = text_list("uses.ledger.items", v)?;
            if items.len() > 32 {
                return Err(too_many("uses.ledger.items", 32));
            }
            if let Some(bad) = items.iter().find(|i| !is_capability(i)) {
                return Err(bad_uses("uses.ledger.items", bad));
            }
            ledger.items = items;
        }
        if let Some(v) = lt.get("items_per_player_hour") {
            ledger.items_per_player_hour = amount("uses.ledger.items_per_player_hour", v, 1000)?;
        }
        if let Some(k) = lt.keys().find(|k| {
            !matches!(
                k.as_str(),
                "earn_per_player_hour"
                    | "spend_per_player_hour"
                    | "items"
                    | "items_per_player_hour"
            )
        }) {
            return Err(bad_uses("uses.ledger", k));
        }
        uses.ledger = Some(ledger);
    }
    if let Some(v) = t.get("store") {
        let s = text("uses.store", v)?;
        if !matches!(s.as_str(), "none" | "module") {
            return Err(bad_uses("uses.store", &s));
        }
        uses.store = s;
    }
    // 0.9.0: after store and before scope, even without kind = "npcs"
    if let Some(v) = t.get("banners") {
        if !npc_pack {
            return Err(Problem::new(
                "bad_uses",
                Some("uses.banners"),
                "uses \"banners\" is not allowed in [uses].".into(),
            ));
        }
        let list = text_list("uses.banners", v)?;
        if list.len() > MAX_BANNERS {
            return Err(too_many("uses.banners", MAX_BANNERS));
        }
        let mut seen = BTreeSet::new();
        for b in &list {
            if !pack_archive::is_pack_id(b) || !seen.insert(b.clone()) {
                return Err(bad_uses("uses.banners", b));
            }
        }
        uses.banners = list;
    }
    if let Some(v) = t.get("scope") {
        let list = text_list("uses.scope", v)?;
        if list.is_empty() {
            return Err(bad_uses("uses.scope", "[]"));
        }
        let mut seen = BTreeSet::new();
        for s in &list {
            if !matches!(s.as_str(), "zone" | "arena") || !seen.insert(s.clone()) {
                return Err(bad_uses("uses.scope", s));
            }
        }
        uses.scope = list;
    }
    if let Some(k) = t
        .keys()
        .find(|k| !matches!(k.as_str(), "ledger" | "store" | "banners" | "scope"))
    {
        return Err(bad_uses("uses", k));
    }
    Ok(uses)
}

fn parse_migrate(v: &toml::Value, version: &str) -> Result<BTreeMap<String, Migration>, Problem> {
    let t = v
        .as_table()
        .ok_or_else(|| wrong_type("migrate", "a table"))?;
    if t.len() > 32 {
        return Err(too_many("migrate", 32));
    }
    let mine = version_parts(version).unwrap_or_default();
    let mut out = BTreeMap::new();
    let mut entries: Vec<(&String, &toml::Value)> = t.iter().collect();
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    for (ver, entry) in entries {
        let Some(parts) = version_parts(ver) else {
            return Err(bad_migrate(ver, "it is not a version like \"1.0.0\"."));
        };
        let Some(e) = entry.as_table() else {
            return Err(bad_migrate(ver, "it has neither rename nor drop."));
        };
        if e.keys().any(|k| k != "rename" && k != "drop") {
            return Err(bad_migrate(
                ver,
                "it has a member other than rename and drop.",
            ));
        }
        if e.is_empty() {
            return Err(bad_migrate(ver, "it has neither rename nor drop."));
        }
        if parts > mine {
            return Err(bad_migrate(ver, "it is newer than the bundle's version."));
        }
        let renames = match e.get("rename") {
            None => Vec::new(),
            Some(r) => {
                let Some(rt) = r.as_table() else {
                    return Err(bad_migrate(
                        ver,
                        &format!("\"{}\" is not a valid setting key.", written(r)),
                    ));
                };
                let mut pairs: Vec<(String, &toml::Value)> =
                    rt.iter().map(|(k, v)| (k.clone(), v)).collect();
                pairs.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
                pairs
                    .into_iter()
                    .map(|(k, v)| (k, v.as_str().map(str::to_string), written(v)))
                    .collect::<Vec<_>>()
            }
        };
        let drops = match e.get("drop") {
            None => Vec::new(),
            Some(d) => match d.as_array() {
                Some(list) => list
                    .iter()
                    .map(|v| (v.as_str().map(str::to_string), written(v)))
                    .collect(),
                None => {
                    return Err(bad_migrate(
                        ver,
                        &format!("\"{}\" is not a valid setting key.", written(d)),
                    ));
                }
            },
        };
        if renames.len() > 64 || drops.len() > 64 {
            return Err(bad_migrate(ver, "it has more than 64 renames or 64 drops."));
        }
        let mut m = Migration::default();
        for (old, new, new_written) in renames {
            if !is_setting_key(&old) {
                return Err(bad_migrate(
                    ver,
                    &format!("\"{old}\" is not a valid setting key."),
                ));
            }
            let Some(new) = new.filter(|n| is_setting_key(n)) else {
                return Err(bad_migrate(
                    ver,
                    &format!("\"{new_written}\" is not a valid setting key."),
                ));
            };
            // keys match without regard to case
            if new.eq_ignore_ascii_case(&old) {
                return Err(bad_migrate(
                    ver,
                    &format!("\"{old}\" is renamed to itself."),
                ));
            }
            m.rename.push((old, new));
        }
        for (key, key_written) in drops {
            let Some(key) = key.filter(|k| is_setting_key(k)) else {
                return Err(bad_migrate(
                    ver,
                    &format!("\"{key_written}\" is not a valid setting key."),
                ));
            };
            m.drop.push(key);
        }
        out.insert(ver.clone(), m);
    }
    Ok(out)
}

// ---- the archive ------------------------------------------------------------

/// The module half of a checked bundle.
#[derive(Debug, Clone)]
pub struct ModuleHalf {
    /// The parsed `server/module.toml`.
    pub manifest: settings::Manifest,
    /// `server/main.lua`.
    pub main: Vec<u8>,
    /// `server/scripts/...`, keyed as the Lua host keys them
    /// (`scripts/<path>`).
    pub scripts: BTreeMap<String, Vec<u8>>,
    /// `server/module.toml`'s bytes.
    pub manifest_bytes: Vec<u8>,
    /// Its NPC fields (lua-server-api 0.10.0), read at step 11.2.
    pub npc: settings::NpcFields,
}

/// The pack half of a checked bundle.
#[derive(Debug, Clone)]
pub struct PackHalf {
    /// `pack/<id>-<version>.zip`.
    pub path: String,
    /// The archive, unchanged.
    pub archive: Vec<u8>,
    pub checked: CheckedPack,
}

/// A bundle that passed every check.
#[derive(Debug, Clone)]
pub struct CheckedBundle {
    pub archive_sha256: [u8; 32],
    pub feature: Feature,
    pub module: Option<ModuleHalf>,
    pub pack: Option<PackHalf>,
    /// Every file of the bundle, by path, for unpacking.
    pub files: BTreeMap<String, Vec<u8>>,
    /// What an NPC pack holds (0.9.0); `None` for any other bundle.
    pub npc_pack: Option<NpcPackHalf>,
}

/// What a zone keeps of the pack signature a bundle carries (0.13.0, "The
/// pack's signature"): the file's text when it verifies, or the problem
/// that kept it out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackSignatureCheck {
    /// The signature file, unchanged, when it verifies: the zone keeps it
    /// beside the pack's archive as `<pack_id>-<version>.pack.sig`.
    pub signature: Option<String>,
    /// Why one the bundle carries is kept out: `bad_signature_file` (a
    /// bundle signature in its place included) or `bad_signature`.
    pub problem: Option<pack_archive::PackError>,
}

/// Checks the pack signature a valid bundle carries, by the pack format's
/// Verifying, against the pack's archive hash, with the key the file names
/// as the one trusted key. That proves the file is well formed and signed
/// by that key, whoever signed the bundle and whether anyone did; whether
/// the key is trusted is each client's own decision.
///
/// No file is no signature and no problem. One that fails is kept out: the
/// zone tells its operator and installs the bundle as if its pack were
/// unsigned, never refusing it for this. Checking a bundle
/// ([`check_feature`]) never reads the file.
pub fn pack_signature(b: &CheckedBundle) -> PackSignatureCheck {
    let none = PackSignatureCheck {
        signature: None,
        problem: None,
    };
    let (Some(decl), Some(pack)) = (&b.feature.pack, &b.pack) else {
        return none;
    };
    let Some(bytes) = b.files.get(&decl.signature_path()) else {
        return none;
    };
    // a file that isn't UTF-8 is not a signature file either
    let checked = std::str::from_utf8(bytes)
        .map_err(|_| {
            pack_archive::parse_pack_signature("")
                .expect_err("an empty file is not a signature file")
        })
        .and_then(|text| {
            let key = pack_archive::parse_pack_signature(text)?.key;
            pack_archive::verify_pack_signature(&pack.checked.archive_sha256, text, &[key])?;
            Ok(text.to_string())
        });
    match checked {
        Ok(text) => PackSignatureCheck {
            signature: Some(text),
            problem: None,
        },
        Err(e) => PackSignatureCheck {
            signature: None,
            problem: Some(e),
        },
    }
}

/// What an NPC pack's files hold, as `check_npc_pack` gives it (0.9.0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NpcPackHalf {
    /// The valid NPCs' ids, in the checker's order.
    pub npcs: Vec<String>,
    /// The valid quests' ids, in the checker's order.
    pub quests: Vec<String>,
    /// Whether the pack has a module: `false` for a data-only pack.
    pub hooks: bool,
}

/// The spec's bundle path rules: a pack path, or one of the two root files
/// spelled with capitals.
fn is_bundle_path(s: &str) -> bool {
    s == "README.md"
        || s == "CHANGELOG.md"
        || (s.len() <= MAX_PATH && pack_archive::is_pack_path(s))
}

fn layout_ok(path: &str, is_dir: bool) -> bool {
    if is_dir {
        return matches!(
            path,
            "server" | "server/scripts" | "pack" | "media" | "arena" | "graphics"
        ) || path.starts_with("server/scripts/")
            || path.starts_with("media/")
            || path.starts_with("arena/")
            || path.starts_with("graphics/")
            || NPC_DIRS
                .iter()
                .any(|d| path == &d[..d.len() - 1] || path.starts_with(d));
    }
    match path {
        "feature.toml" | "README.md" | "CHANGELOG.md" => true,
        "server/module.toml" | "server/main.lua" => true,
        _ => {
            path.starts_with("server/scripts/")
                || path.starts_with("media/")
                || path.starts_with("arena/")
                || path.starts_with("graphics/")
                || is_npc_file(path)
                || (path.starts_with("pack/") && !path["pack/".len()..].contains('/'))
        }
    }
}

/// The folders of an NPC pack's files in `server/` (0.9.0).
const NPC_DIRS: [&str; 3] = ["server/npcs/", "server/loot/", "server/quests/"];
/// The single NPC pack files in `server/` (0.9.0).
const NPC_TOP_FILES: [&str; 3] = [
    "server/places.toml",
    "server/rewards.toml",
    "server/spawners.toml",
];

/// An NPC pack file (0.9.0): anything in its folders, or one of its single
/// files. The file type check holds each to its folder's ending.
pub fn is_npc_file(path: &str) -> bool {
    NPC_TOP_FILES.contains(&path) || NPC_DIRS.iter().any(|d| path.starts_with(d))
}

/// The name of a file directly in `dir`, if `path` is one.
fn direct<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    path.strip_prefix(dir).filter(|n| !n.contains('/'))
}

/// A pack signature file in `pack/` (0.13.0): a name ending `.pack.sig`.
fn is_pack_signature_path(path: &str) -> bool {
    path.starts_with("pack/") && path.ends_with(".pack.sig")
}

fn file_type_ok(path: &str) -> bool {
    let ext = path
        .rsplit('/')
        .next()
        .and_then(|n| n.rsplit_once('.'))
        .map(|(_, e)| e);
    match path {
        "feature.toml" | "README.md" | "CHANGELOG.md" | "server/module.toml"
        | "server/main.lua" => true,
        _ if NPC_TOP_FILES.contains(&path) => true,
        _ if path.starts_with("server/npcs/") => {
            direct(path, "server/npcs/").is_some_and(|n| n.ends_with(".npc.toml"))
        }
        _ if path.starts_with("server/loot/") => {
            direct(path, "server/loot/").is_some_and(|n| n.ends_with(".toml"))
        }
        _ if path.starts_with("server/quests/") => {
            direct(path, "server/quests/").is_some_and(|n| n.ends_with(".quest.toml"))
        }
        _ if path.starts_with("arena/") => {
            direct(path, "arena/").is_some() && matches!(ext, Some("lvl" | "lvz"))
        }
        // 0.12.0: stock pictures, directly in graphics/
        _ if path.starts_with("graphics/") => {
            direct(path, "graphics/").is_some() && matches!(ext, Some("png" | "bmp"))
        }
        _ if path.starts_with("server/scripts/") => ext == Some("lua"),
        // 0.13.0: also a name ending .pack.sig, the pack's signature
        _ if path.starts_with("pack/") => ext == Some("zip") || is_pack_signature_path(path),
        _ if path.starts_with("media/") => matches!(ext, Some("png" | "jpg")),
        _ => false,
    }
}

/// The limit for one file, and its code.
fn file_limit(path: &str) -> Option<(u64, &'static str)> {
    match path {
        "feature.toml" | "README.md" | "CHANGELOG.md" | "server/module.toml" => {
            Some((MAX_TEXT_FILE, "file_too_large"))
        }
        _ if is_npc_file(path) => Some((MAX_NPC_FILE, "file_too_large")),
        _ if path.starts_with("arena/") && path.ends_with(".lvl") => {
            Some((MAX_ARENA_MAP, "file_too_large"))
        }
        _ if path.starts_with("arena/") => Some((MAX_ARENA_LVZ, "file_too_large")),
        _ if path.starts_with("server/") => Some((MAX_SCRIPT, "script_too_large")),
        _ if path.starts_with("pack/") => Some((MAX_PACK, "file_too_large")),
        _ if path.starts_with("media/") => Some((MAX_MEDIA, "file_too_large")),
        _ if path.starts_with("graphics/") => Some((MAX_GRAPHICS, "file_too_large")),
        _ => None,
    }
}

/// Runs the spec's bundle checks on `bytes`, in order, stopping at the
/// first problem.
pub fn check_feature(bytes: &[u8]) -> Result<CheckedBundle, Problem> {
    if bytes.len() > MAX_BUNDLE {
        return Err(Problem::new(
            "too_large",
            None,
            format!(
                "The bundle is {} bytes; bundles may be at most 8 MiB (8388608 bytes).",
                bytes.len()
            ),
        ));
    }
    let entries = pack_archive::central_directory(bytes).ok_or_else(|| {
        Problem::new(
            "not_zip",
            None,
            "The bundle is not a readable zip archive.".into(),
        )
    })?;
    let count = entries.iter().filter(|e| !e.is_dir()).count();
    if count > MAX_FILES {
        return Err(Problem::new(
            "too_many_files",
            None,
            format!("The bundle has {count} files; bundles may have at most 512."),
        ));
    }
    let mut seen = BTreeSet::new();
    for e in &entries {
        let name = e.name.as_str();
        if !matches!(e.method, 0 | 8) || e.flags & 1 != 0 {
            return Err(Problem::new(
                "unsupported_zip",
                Some(name),
                format!(
                    "{name} is encrypted or uses a compression method other than stored or deflate."
                ),
            ));
        }
        if (e.external >> 16) & 0xF000 == 0xA000 {
            return Err(Problem::new(
                "symlink",
                Some(name),
                format!("{name} is a symbolic link; bundles may not contain links."),
            ));
        }
        let dir = e.is_dir();
        let path = if dir { &name[..name.len() - 1] } else { name };
        if !is_bundle_path(path) {
            return Err(Problem::new(
                "unsafe_path",
                Some(name),
                format!(
                    "{name} is not a valid bundle path: use relative paths with \"/\" and only lowercase letters, digits, \".\", \"_\" and \"-\"."
                ),
            ));
        }
        if !seen.insert(name.to_string()) {
            return Err(Problem::new(
                "duplicate_path",
                Some(name),
                format!("{name} appears more than once in the bundle."),
            ));
        }
        if !layout_ok(path, dir) {
            return Err(Problem::new(
                "unexpected_path",
                Some(name),
                format!(
                    "{name} is outside feature.toml, server/, pack/, media/, README.md and CHANGELOG.md."
                ),
            ));
        }
        if dir {
            continue;
        }
        if !file_type_ok(path) {
            return Err(Problem::new(
                "file_type",
                Some(name),
                format!("{name} has a file type bundles may not contain there."),
            ));
        }
        if let Some((max, code)) = file_limit(path)
            && e.size > max
        {
            let n = e.size;
            let message = if code == "script_too_large" {
                format!("{name} is {n} bytes; scripts may be at most 256 KiB (262144 bytes).")
            } else {
                format!("{name} is {n} bytes; it may be at most {max} bytes.")
            };
            return Err(Problem::new(code, Some(name), message));
        }
    }
    let media = entries
        .iter()
        .filter(|e| !e.is_dir() && e.name.starts_with("media/"))
        .count();
    if media > MAX_MEDIA_FILES {
        return Err(Problem::new(
            "too_many_files",
            Some("media/"),
            format!("The bundle has {media} files in media/; bundles may have at most 16 there."),
        ));
    }
    let arena = entries
        .iter()
        .filter(|e| !e.is_dir() && e.name.starts_with("arena/"))
        .count();
    if arena > MAX_ARENA_FILES {
        return Err(Problem::new(
            "too_many_files",
            Some("arena/"),
            format!("The bundle has {arena} files in arena/; bundles may have at most 16 there."),
        ));
    }
    let graphics = entries
        .iter()
        .filter(|e| !e.is_dir() && e.name.starts_with("graphics/"))
        .count();
    if graphics > MAX_GRAPHICS_FILES {
        return Err(Problem::new(
            "too_many_files",
            Some("graphics/"),
            format!(
                "The bundle has {graphics} files in graphics/; bundles may have at most 16 there."
            ),
        ));
    }
    let unpacked: u64 = entries.iter().filter(|e| !e.is_dir()).map(|e| e.size).sum();
    if unpacked > MAX_UNPACKED {
        return Err(Problem::new(
            "too_large_unpacked",
            None,
            format!(
                "The bundle unpacks to {unpacked} bytes; bundles may unpack to at most 16 MiB (16777216 bytes)."
            ),
        ));
    }
    if !entries.iter().any(|e| e.name == "feature.toml") {
        return Err(Problem::new(
            "missing_manifest",
            None,
            "The bundle has no feature.toml at its root.".into(),
        ));
    }
    let mut files = BTreeMap::new();
    let mut order = Vec::new();
    for e in entries.iter().filter(|e| !e.is_dir()) {
        let data = pack_archive::read_entry(bytes, e)
            .map_err(|p| Problem::new(p.code, p.at.as_deref(), p.message))?;
        files.insert(e.name.clone(), data);
        order.push(e.name.clone());
    }
    check_files_in(files, &order, sha256(bytes))
}

/// Steps 9 on of [`check_feature`], on a bundle's files already read: an
/// installed bundle's unpacked folder is checked again this way, its
/// archive's checks having passed when it was installed.
pub fn check_files(
    files: BTreeMap<String, Vec<u8>>,
    archive_sha256: [u8; 32],
) -> Result<CheckedBundle, Problem> {
    let order: Vec<String> = files.keys().cloned().collect();
    check_files_in(files, &order, archive_sha256)
}

/// [`check_files`], with the files' zip order, which the steps that report
/// a file "in zip order" follow.
fn check_files_in(
    files: BTreeMap<String, Vec<u8>>,
    order: &[String],
    archive_sha256: [u8; 32],
) -> Result<CheckedBundle, Problem> {
    let Some(manifest) = files.get("feature.toml") else {
        return Err(Problem::new(
            "missing_manifest",
            None,
            "The bundle has no feature.toml at its root.".into(),
        ));
    };
    let manifest_text = std::str::from_utf8(manifest).map_err(|_| {
        Problem::new(
            "toml_syntax",
            Some("feature.toml"),
            "feature.toml is not valid TOML.".into(),
        )
    })?;
    let feature = parse_feature(manifest_text)?;
    // an NPC pack's NPC files are not a module's (0.9.0)
    let server_files = files
        .keys()
        .any(|p| p.starts_with("server/") && !is_npc_file(p));
    // a .pack.sig never counts for pack_missing or pack_undeclared (0.13.0)
    let pack_files: Vec<&String> = files
        .keys()
        .filter(|p| p.starts_with("pack/") && !is_pack_signature_path(p))
        .collect();
    if feature.module.is_some() && !server_files {
        return Err(Problem::new(
            "module_missing",
            Some("module"),
            "feature.toml names a module, but the bundle has no server/ folder.".into(),
        ));
    }
    if feature.module.is_none() && server_files {
        return Err(Problem::new(
            "module_undeclared",
            Some("module"),
            "The bundle has a server/ folder, but feature.toml does not set module = \"server/\"."
                .into(),
        ));
    }
    if let Some(p) = &feature.pack {
        let path = p.path();
        if !files.contains_key(&path) {
            return Err(Problem::new(
                "pack_missing",
                Some(&path),
                format!(
                    "feature.toml names the pack {} {}, but the bundle has no {path}.",
                    p.id, p.version
                ),
            ));
        }
    }
    let named = feature.pack.as_ref().map(PackDecl::path);
    if let Some(other) = pack_files
        .iter()
        .find(|p| Some(p.as_str()) != named.as_deref())
    {
        return Err(Problem::new(
            "pack_undeclared",
            Some(other),
            format!("{other} is in pack/, but feature.toml does not name it as the bundle's pack."),
        ));
    }
    // a pack-only bundle (feature-bundle 0.3.0) is only its pack
    if feature.module.is_none() && feature.pack.is_none() && feature.requires.server.is_empty() {
        return Err(Problem::new(
            "no_server_half",
            Some("requires.server"),
            "The bundle has no module and no pack, so [requires] server must name the capability that is its server half.".into(),
        ));
    }
    // 10, 0.9.0: NPC files only in an NPC pack, arena files never in one
    if !feature.is_npc_pack()
        && let Some(p) = order.iter().find(|p| is_npc_file(p))
    {
        return Err(Problem::new(
            "npc_files_undeclared",
            Some(p),
            format!("{p} is an NPC pack file, but feature.toml does not set kind = \"npcs\"."),
        ));
    }
    if feature.is_npc_pack()
        && let Some(p) = order.iter().find(|p| p.starts_with("arena/"))
    {
        return Err(Problem::new(
            "arena_in_npc_pack",
            Some(p),
            format!("{p} is an arena file, which a bundle of kind \"npcs\" may not have."),
        ));
    }
    // 10, 0.12.0: each slot's stock in slot order, then each graphics/
    // file in zip order
    for slot in &feature.graphics_slots {
        if let Some(p) = &slot.stock
            && !files.contains_key(p)
        {
            return Err(Problem::new(
                "graphics_missing",
                Some(p),
                format!(
                    "graphics_slot \"{}\" names {p}, but the bundle has no such file.",
                    slot.id
                ),
            ));
        }
    }
    if let Some(p) = order.iter().find(|p| {
        p.starts_with("graphics/")
            && !feature
                .graphics_slots
                .iter()
                .any(|s| s.stock.as_deref() == Some(p.as_str()))
    }) {
        return Err(Problem::new(
            "graphics_undeclared",
            Some(p),
            format!("{p} is in graphics/, but no graphics slot names it."),
        ));
    }
    // 10, 0.13.0: a .pack.sig that isn't the bundle's pack's signature
    let signature = feature.pack.as_ref().map(PackDecl::signature_path);
    if let Some(p) = order
        .iter()
        .find(|p| is_pack_signature_path(p) && Some(p.as_str()) != signature.as_deref())
    {
        return Err(Problem::new(
            "pack_signature_undeclared",
            Some(p),
            format!("{p} is in pack/, but it is not the signature of the bundle's pack."),
        ));
    }
    let module = match &feature.module {
        None => None,
        Some(_) => Some(check_module(&feature, &files)?),
    };
    // 11.6 and 12: the entries that name a pack choice are checked at
    // 13.5, and with a pack those that name a look setting at 13.6
    if let Some(o) = &feature.owner {
        let module_only = Owner {
            settings: o
                .settings
                .iter()
                .filter(|(k, _)| feature.pack_choice(k).is_none())
                .filter(|(k, _)| feature.pack.is_none() || look_key(k).is_none())
                .cloned()
                .collect(),
        };
        check_owner(
            &module_only,
            module.as_ref().map(|m| m.manifest.settings.as_slice()),
        )?;
    }
    // 11.7: no module setting has a pack choice's key
    if let Some(m) = &module {
        for key in feature.pack_settings.keys() {
            if let Some(set) = m
                .manifest
                .settings
                .iter()
                .find(|s| s.key.eq_ignore_ascii_case(key))
            {
                return Err(Problem::new(
                    "pack_setting_clash",
                    Some("pack_settings"),
                    format!(
                        "pack_settings \"{key}\" has the name of the module setting \"{}\".",
                        set.key
                    ),
                ));
            }
        }
        check_module_npc(&feature, m)?;
    }
    let pack = match &feature.pack {
        None => None,
        Some(p) => Some(check_pack(p, &files)?),
    };
    if let Some(p) = &pack {
        check_pack_choices(&feature, p)?;
    }
    let npc_pack = if feature.is_npc_pack() {
        Some(check_npc_files(
            &feature,
            module.as_ref(),
            pack.as_ref(),
            &files,
        )?)
    } else {
        None
    };
    check_arena_files(order, &files)?;
    check_graphics(&feature, &files)?;
    Ok(CheckedBundle {
        archive_sha256,
        feature,
        module,
        pack,
        files,
        npc_pack,
    })
}

fn check_module(
    feature: &Feature,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<ModuleHalf, Problem> {
    let Some(manifest_bytes) = files.get("server/module.toml") else {
        return Err(Problem::new(
            "missing_module_manifest",
            Some("server/module.toml"),
            "The bundle has no server/module.toml.".into(),
        ));
    };
    let Some(main) = files.get("server/main.lua") else {
        return Err(Problem::new(
            "missing_main",
            Some("server/main.lua"),
            "The bundle has no server/main.lua.".into(),
        ));
    };
    let invalid = || Problem {
        code: "module_invalid",
        at: Some("server/module.toml".into()),
        message: "server/module.toml is not a valid module manifest (bad_manifest).".into(),
        inner: Some("bad_manifest"),
    };
    // every rule of the module manifest but its api against this server's
    let text = std::str::from_utf8(manifest_bytes).map_err(|_| invalid())?;
    let manifest = settings::parse_manifest_any_api(text).map_err(|_| invalid())?;
    let npc = settings::npc_fields(text).map_err(|_| invalid())?;
    if manifest.version != feature.version {
        return Err(Problem::new(
            "version_mismatch",
            Some("server/module.toml"),
            format!(
                "server/module.toml has version \"{}\", but the bundle is version \"{}\".",
                manifest.version, feature.version
            ),
        ));
    }
    let range = feature.requires.server_api.as_deref().unwrap_or_default();
    let admitted = short_version(&manifest.api)
        .zip(Range::parse(range))
        .is_some_and(|(v, r)| r.admits(v));
    if !admitted {
        return Err(Problem::new(
            "api_mismatch",
            Some("server/module.toml"),
            format!(
                "server/module.toml is written for server API {}, which [requires] server_api \"{range}\" does not admit.",
                manifest.api
            ),
        ));
    }
    if let (Some(mine), Some(p)) = (&manifest.pack, &feature.pack)
        && *mine != p.id
    {
        return Err(Problem::new(
            "module_pack_mismatch",
            Some("server/module.toml"),
            format!(
                "server/module.toml sends its data as pack \"{mine}\", but the bundle's pack is \"{}\".",
                p.id
            ),
        ));
    }
    let scripts = files
        .iter()
        .filter_map(|(p, d)| {
            p.strip_prefix("server/")
                .filter(|r| r.starts_with("scripts/"))
                .map(|r| (r.to_string(), d.clone()))
        })
        .collect();
    Ok(ModuleHalf {
        manifest,
        main: main.clone(),
        scripts,
        manifest_bytes: manifest_bytes.clone(),
        npc,
    })
}

/// Steps 11.8 and 11.9 (0.9.0), after 11.7: the module manifest sets
/// `npc = true` exactly in an NPC pack, and each NPC pack its `npcs` names
/// is a required feature, with `npc` in `[requires] server`.
fn check_module_npc(feature: &Feature, m: &ModuleHalf) -> Result<(), Problem> {
    let npc = &m.npc;
    if npc.npc != feature.is_npc_pack() {
        return Err(Problem::new(
            "npc_kind_mismatch",
            Some("server/module.toml"),
            "server/module.toml must set npc = true in a bundle of kind \"npcs\", and only there."
                .into(),
        ));
    }
    let required: Vec<String> = feature
        .requires
        .features
        .iter()
        .filter_map(|e| feature_requirement(e))
        .map(|(id, _)| id)
        .collect();
    if let Some(v) = npc.npcs.iter().find(|v| !required.contains(v)) {
        return Err(Problem::new(
            "npcs_not_required",
            Some("server/module.toml"),
            format!(
                "server/module.toml uses the NPC pack \"{v}\", which [requires] features does not name."
            ),
        ));
    }
    if !npc.npcs.is_empty() && !names_capability(&feature.requires, "npc") {
        return Err(Problem::new(
            "npc_not_required",
            Some("requires.server"),
            "A module with npcs needs \"npc\" in [requires] server.".into(),
        ));
    }
    Ok(())
}

/// Step 14 (0.9.0), in an NPC pack: a data-only pack's pack holds no
/// client scripts, the NPC files pass `check_npc_pack`, and `rewards.toml`
/// grants only from the banner packs `[uses] banners` lists.
fn check_npc_files(
    feature: &Feature,
    module: Option<&ModuleHalf>,
    pack: Option<&PackHalf>,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<NpcPackHalf, Problem> {
    if module.is_none()
        && let Some(p) = pack
    {
        let scripts = p.checked.manifest.entry.is_some()
            || pack_archive::central_directory(&p.archive).is_some_and(|es| {
                es.iter()
                    .any(|e| !e.is_dir() && e.name.starts_with("scripts/"))
            });
        if scripts {
            return Err(Problem::new(
                "npc_pack_scripts",
                Some(&p.path),
                format!(
                    "{} holds client scripts, which a data-only NPC pack's pack may not have.",
                    p.path
                ),
            ));
        }
    }
    // the files as text. An NPC file must be UTF-8 text (check_npc_pack:
    // wrong_type, "{path} must be text."), as the loader reads it; a script is only looked for by name.
    let mut server = BTreeMap::new();
    for (p, d) in files.iter().filter(|(p, _)| p.starts_with("server/")) {
        let text = match std::str::from_utf8(d) {
            Ok(t) => t.to_owned(),
            Err(_) if is_npc_file(p) => {
                return Err(Problem {
                    code: "npc_pack_invalid",
                    message: format!("{p} is not a valid NPC pack file: {p} must be text."),
                    at: Some(p.clone()),
                    inner: Some("wrong_type"),
                });
            }
            Err(_) => String::from_utf8_lossy(d).into_owned(),
        };
        server.insert(p.clone(), text);
    }
    let cx = oss_npc::check::CheckContext {
        settings: module
            .map(|m| m.manifest.settings.iter().map(setting_decl).collect())
            .unwrap_or_default(),
        ..Default::default()
    };
    let banners = rewards_banners(server.get("server/rewards.toml").map(String::as_str));
    let report = oss_npc::check::check_report(&oss_npc::check::parse_pack(server), &cx);
    if let Some(e) = report
        .problems
        .iter()
        .find(|p| p.severity == oss_npc::check::Severity::Error)
    {
        let at = e.file.clone().unwrap_or_else(|| "server/".into());
        return Err(Problem {
            code: "npc_pack_invalid",
            message: format!("{at} is not a valid NPC pack file: {}", e.message),
            at: Some(at),
            inner: Some(e.code),
        });
    }
    for b in banners {
        if !feature.uses.banners.contains(&b) {
            return Err(Problem::new(
                "banners_not_used",
                Some("server/rewards.toml"),
                format!(
                    "server/rewards.toml uses the banner pack \"{b}\", which [uses] banners does not list."
                ),
            ));
        }
    }
    Ok(NpcPackHalf {
        npcs: report.npcs.into_iter().map(|n| n.id).collect(),
        quests: report.quests.into_iter().map(|q| q.id).collect(),
        hooks: module.is_some(),
    })
}

/// A module setting as the NPC checker reads it: its key and type, and the
/// range of a number.
fn setting_decl(s: &settings::Setting) -> oss_npc::check::SettingDecl {
    use settings::Kind;
    let (kind, min, max) = match &s.kind {
        Kind::Int { min, max } => ("int", Some(*min as f64), Some(*max as f64)),
        Kind::Number { min, max } => ("number", Some(*min), Some(*max)),
        Kind::Bool => ("bool", None, None),
        Kind::Choice(_) => ("choice", None, None),
        Kind::Text { .. } => ("text", None, None),
        Kind::Freq => ("freq", None, None),
        Kind::Region => ("region", None, None),
        Kind::Regions { .. } => ("regions", None, None),
        Kind::Staged { .. } => ("staged_regions", None, None),
        Kind::Point => ("point", None, None),
        Kind::Path { .. } => ("path", None, None),
        Kind::Stops { .. } => ("stops", None, None),
    };
    oss_npc::check::SettingDecl {
        key: s.key.clone(),
        kind: kind.into(),
        min,
        max,
    }
}

/// `uses_banners` of `server/rewards.toml`'s text, in order; empty when it
/// has none. The text is the one the NPC checker passed.
fn rewards_banners(text: Option<&str>) -> Vec<String> {
    text.and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| t.get("uses_banners").cloned())
        .and_then(|v| v.as_array().cloned())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Step 15 (0.9.0): the `arena/` files in zip order: one map at most, and
/// each file's name and content pass the zone link's check for its kind.
fn check_arena_files(order: &[String], files: &BTreeMap<String, Vec<u8>>) -> Result<(), Problem> {
    use crate::modules::zonelink::writes;
    let mut maps = 0;
    for p in order.iter().filter(|p| p.starts_with("arena/")) {
        let name = &p["arena/".len()..];
        let data = files.get(p).map(Vec::as_slice).unwrap_or_default();
        let (t, ok) = if p.ends_with(".lvl") {
            maps += 1;
            if maps > 1 {
                return Err(Problem::new(
                    "too_many_maps",
                    Some(p),
                    format!("{p} is a second map; arena/ may hold one."),
                ));
            }
            let ok = writes::file_name(name, "lvl").is_some() && writes::check_map(data);
            ("map", ok)
        } else {
            let ok = writes::file_name(name, "lvz").is_some() && writes::check_lvz(data);
            ("level file", ok)
        };
        if !ok {
            return Err(Problem::new(
                "arena_file_invalid",
                Some(p),
                format!("{p} does not pass the zone link's check for a {t}."),
            ));
        }
    }
    Ok(())
}

/// A picture's width and height from its header (0.12.0, "Stock
/// pictures"), by its file's ending: only those bytes are read, and nothing
/// is decoded. `None` when the header isn't there or a side isn't at least
/// 1.
pub fn picture_size(path: &str, data: &[u8]) -> Option<(u32, u32)> {
    let be = |i: usize| u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
    let le = |i: usize| u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
    let (w, h) = if path.ends_with(".png") {
        if data.len() < 24
            || data[..8] != [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
            || &data[12..16] != b"IHDR"
        {
            return None;
        }
        (be(16), be(20))
    } else {
        if data.len() < 26 || &data[..2] != b"BM" || le(14) < 40 {
            return None;
        }
        let w = le(18) as i32;
        let h = le(22) as i32;
        // a negative height is stored top row first; i32::MIN has no
        // absolute value in 32 bits
        if w < 1 {
            return None;
        }
        (w as u32, h.checked_abs()? as u32)
    };
    (w >= 1 && h >= 1).then_some((w, h))
}

/// Step 16 (0.12.0): each slot's `stock`, in slot order: its header
/// (`graphics_image`), then whether it fits the slot (`graphics_size`).
fn check_graphics(feature: &Feature, files: &BTreeMap<String, Vec<u8>>) -> Result<(), Problem> {
    for slot in &feature.graphics_slots {
        let Some(p) = &slot.stock else { continue };
        let data = files.get(p).map(Vec::as_slice).unwrap_or_default();
        check_slot_picture(slot, p, data)?;
    }
    Ok(())
}

/// Step 16's check of one picture for `slot`, read as the file `path`: its
/// header (`graphics_image`), then whether it fits the slot
/// (`graphics_size`). zone-link 0.29.0 checks an owner's pick the same way,
/// as the file `graphics/<slot id>.<type>`.
pub fn check_slot_picture(slot: &GraphicsSlot, path: &str, data: &[u8]) -> Result<(), Problem> {
    let Some((w, h)) = picture_size(path, data) else {
        let t = if path.ends_with(".png") { "PNG" } else { "BMP" };
        return Err(Problem::new(
            "graphics_image",
            Some(path),
            format!("{path} is not a {t} image whose size can be read."),
        ));
    };
    let (mw, mh, exact) = slot.fits();
    let fits = if exact {
        (w, h) == (mw, mh)
    } else {
        w <= mw && h <= mh
    };
    if !fits {
        let d = if exact { "exactly" } else { "at most" };
        return Err(Problem::new(
            "graphics_size",
            Some(path),
            format!(
                "{path} is {w}\u{d7}{h}; graphics_slot \"{}\" takes {d} {mw}\u{d7}{mh}.",
                slot.id
            ),
        ));
    }
    Ok(())
}

/// Steps 13.4 to 13.6: each pack choice has what it chooses from, and the
/// `[owner] settings` entries that name one fit it, then (0.8.0) those that
/// name a look setting of the pack fit that.
fn check_pack_choices(feature: &Feature, pack: &PackHalf) -> Result<(), Problem> {
    let layouts = &pack.checked.manifest.layouts;
    for (key, choice) in &feature.pack_settings {
        match choice {
            PackChoice::Layout if layouts.is_empty() => {
                return Err(Problem::new(
                    "no_layouts",
                    Some("pack_settings"),
                    format!(
                        "pack_settings \"{key}\" takes its choices from the pack's layouts, but {} offers none.",
                        pack.path
                    ),
                ));
            }
            PackChoice::Layout | PackChoice::Point | PackChoice::Path { .. } => {}
        }
    }
    let Some(owner) = &feature.owner else {
        return Ok(());
    };
    for (key, lim) in &owner.settings {
        let Some((_, choice)) = feature.pack_choice(key) else {
            continue;
        };
        // a point or path is checked as that setting, its range its entry's
        if let Some(kind) = choice.setting_kind() {
            let as_setting = settings::Setting {
                key: key.clone(),
                kind,
                label: String::new(),
                help: String::new(),
                group: String::new(),
                default: None,
                advanced: false,
            };
            let one = Owner {
                settings: vec![(key.clone(), lim.clone())],
            };
            check_owner(&one, Some(std::slice::from_ref(&as_setting)))?;
            continue;
        }
        for (m, v) in [("min", lim.min), ("max", lim.max)] {
            if v.is_some() {
                return Err(owner_mismatch(
                    key,
                    &format!("{m} is not allowed for a choice setting."),
                ));
            }
        }
        if let Some(bad) = lim
            .choices
            .iter()
            .flatten()
            .find(|c| !layouts.iter().any(|l| &l.id == *c))
        {
            return Err(owner_mismatch(
                key,
                &format!("\"{bad}\" is not one of the pack's layouts."),
            ));
        }
    }
    check_owner_look(owner, pack)
}

/// Step 13.6 (0.8.0): each `[owner] settings` entry whose key starts with
/// `look.` fits the pack's look setting it names, in byte order of the
/// keys: the pack declares it; `choices` only for a `choice` setting (its
/// choices' ids) or a `variant` setting (ids of variants of its set); `min`
/// and `max` only for an `int`, `number` or `scale` setting, within its own
/// range; `min` at most `max`.
fn check_owner_look(owner: &Owner, pack: &PackHalf) -> Result<(), Problem> {
    let mut look = None;
    for (key, lim) in &owner.settings {
        let Some(k) = look_key(key) else { continue };
        let look = look.get_or_insert_with(|| crate::modules::look::of_archive(&pack.archive));
        let Some(set) = look.find(k) else {
            return Err(owner_mismatch(key, "the pack has no such look setting."));
        };
        let t = set.type_name();
        let not_for =
            |m: &str| owner_mismatch(key, &format!("{m} is not allowed for a {t} setting."));
        let ranged = matches!(t, "int" | "number" | "scale");
        let float_ok = matches!(t, "number" | "scale");
        let (lo, hi) = (set.min().unwrap_or_default(), set.max().unwrap_or_default());
        for (m, v) in [("min", lim.min), ("max", lim.max)] {
            let Some(v) = v else { continue };
            if !ranged || (!float_ok && matches!(v, OwnerNum::Float(_))) {
                return Err(not_for(m));
            }
            let x = v.as_f64();
            let inside = if m == "min" { x >= lo } else { x <= hi };
            if !inside {
                return Err(owner_mismatch(
                    key,
                    &format!("{m} is outside the setting's own range."),
                ));
            }
        }
        if let Some(c) = &lim.choices {
            match (t, set.from()) {
                ("choice", _) => {
                    let own = set.choice_ids();
                    if let Some(bad) = c.iter().find(|x| !own.contains(&x.as_str())) {
                        return Err(owner_mismatch(
                            key,
                            &format!("\"{bad}\" is not one of the setting's choices."),
                        ));
                    }
                }
                ("variant", Some(from)) => {
                    let own = look.variant_ids(from);
                    if let Some(bad) = c.iter().find(|x| !own.contains(&x.as_str())) {
                        return Err(owner_mismatch(
                            key,
                            &format!("\"{bad}\" is not a variant of the set \"{from}\"."),
                        ));
                    }
                }
                _ => return Err(not_for("choices")),
            }
        }
        if ranged {
            let a = lim.min.map_or(lo, OwnerNum::as_f64);
            let b = lim.max.map_or(hi, OwnerNum::as_f64);
            if a > b {
                return Err(owner_mismatch(key, "min is greater than max."));
            }
        }
    }
    Ok(())
}

fn check_pack(p: &PackDecl, files: &BTreeMap<String, Vec<u8>>) -> Result<PackHalf, Problem> {
    let path = p.path();
    let archive = files[&path].clone();
    if hex(&sha256(&archive)) != p.sha256 {
        return Err(Problem::new(
            "pack_hash",
            Some(&path),
            format!("{path} does not match pack.sha256 in feature.toml."),
        ));
    }
    let checked = pack_archive::check_archive(&archive, pack_archive::ANY, pack_archive::ANY)
        .map_err(|e| Problem {
            code: "pack_invalid",
            at: Some(path.clone()),
            message: format!("{path} is not a valid pack: {}", e.message),
            inner: Some(e.code),
        })?;
    let m = &checked.manifest;
    let differs = if m.pack_id != p.id {
        Some(("pack_id", m.pack_id.clone(), p.id.clone()))
    } else if m.version != p.version {
        Some(("version", m.version.clone(), p.version.clone()))
    } else if m.cosmetic != p.cosmetic {
        Some(("cosmetic", m.cosmetic.to_string(), p.cosmetic.to_string()))
    } else {
        None
    };
    if let Some((f, v, s)) = differs {
        return Err(Problem::new(
            "pack_mismatch",
            Some(&path),
            format!("{path} has {f} \"{v}\", but feature.toml says \"{s}\"."),
        ));
    }
    Ok(PackHalf {
        path,
        archive,
        checked,
    })
}

// ---- signatures -------------------------------------------------------------

fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

fn lower_hex(s: &str, len: usize) -> Option<Vec<u8>> {
    (s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| from_hex(s))
    .flatten()
}

/// A trusted key from configuration: 64 hex digits, either case.
pub fn parse_key(s: &str) -> Option<[u8; 32]> {
    (s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| from_hex(s))
        .flatten()
        .and_then(|k| k.try_into().ok())
}

/// Verifies a detached signature file over the archive's SHA-256 against
/// the trusted `keys`. Returns the key that signed it.
pub fn verify_signature(
    archive_sha256: &[u8; 32],
    signature: &str,
    keys: &[[u8; 32]],
) -> Result<[u8; 32], Problem> {
    let bad_file = || {
        Problem::new(
            "bad_signature_file",
            None,
            "The signature file is not a feature bundle signature.".into(),
        )
    };
    if signature.len() > MAX_SIGNATURE {
        return Err(bad_file());
    }
    let body = signature.strip_suffix('\n').ok_or_else(bad_file)?;
    let lines: Vec<&str> = body.split('\n').collect();
    let [head, key, sig] = lines[..] else {
        return Err(bad_file());
    };
    if head != "feature-bundle-signature 1" {
        return Err(bad_file());
    }
    let key = key
        .strip_prefix("key ")
        .and_then(|k| lower_hex(k, 64))
        .ok_or_else(bad_file)?;
    let sig = sig
        .strip_prefix("sig ")
        .and_then(|s| lower_hex(s, 128))
        .ok_or_else(bad_file)?;
    let key: [u8; 32] = key.try_into().map_err(|_| bad_file())?;
    if !keys.contains(&key) {
        return Err(Problem::new(
            "untrusted_key",
            None,
            "The bundle is signed with a key that is not trusted here.".into(),
        ));
    }
    let message = format!("feature-bundle/1 sign\n{}\n", hex(archive_sha256));
    // ring's Ed25519 checks RFC 8032 5.1.7, refusing S at or above the group
    // order; the spec's `s-plus-order` vector holds it to that.
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(message.as_bytes(), &sig)
        .map_err(|_| {
            Problem::new(
                "bad_signature",
                None,
                "The signature does not match the bundle.".into(),
            )
        })?;
    Ok(key)
}

// ---- resolving --------------------------------------------------------------

/// The zone as resolving sees it.
#[derive(Debug, Clone, Default)]
pub struct ZoneView {
    /// The Lua server module API the zone implements.
    pub server_api: [u32; 3],
    /// Native capability → version.
    pub capabilities: BTreeMap<String, u32>,
    /// Installed feature → version.
    pub features: BTreeMap<String, String>,
    /// Every module the zone runs, by id, with the feature that installed it.
    pub modules: BTreeMap<String, Option<String>>,
}

/// One unmet condition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unmet {
    pub kind: &'static str,
    pub name: Option<String>,
    pub need: String,
    pub have: Option<String>,
}

fn show(v: [u32; 3]) -> String {
    format!("{}.{}.{}", v[0], v[1], v[2])
}

/// Every condition that keeps `feature` (with module `module_id` written for
/// API `module_api`) from running in `zone` in `scope`, in the spec's order.
pub fn resolve(
    feature: &Feature,
    module_id: Option<&str>,
    module_api: Option<&str>,
    zone: &ZoneView,
    scope: &str,
) -> Vec<Unmet> {
    let mut out = Vec::new();
    if feature.module.is_some() {
        let range = feature.requires.server_api.as_deref().unwrap_or_default();
        if !Range::parse(range).is_some_and(|r| r.admits(zone.server_api)) {
            out.push(Unmet {
                kind: "server_api",
                name: None,
                need: range.into(),
                have: Some(show(zone.server_api)),
            });
        }
        let api = module_api.unwrap_or_default();
        let ok = short_version(api)
            .is_some_and(|v| v[0] == zone.server_api[0] && v[1] <= zone.server_api[1]);
        if !ok {
            out.push(Unmet {
                kind: "module_api",
                name: None,
                need: api.into(),
                have: Some(show(zone.server_api)),
            });
        }
    }
    if let Some(id) = module_id
        && let Some(owner) = zone.modules.get(id)
        && owner.as_deref() != Some(feature.id.as_str())
    {
        out.push(Unmet {
            kind: "module_taken",
            name: Some(id.into()),
            need: feature.id.clone(),
            have: owner.clone(),
        });
    }
    // an update: every module the installed version ran must be this one
    for (installed, _) in zone
        .modules
        .iter()
        .filter(|(_, f)| f.as_deref() == Some(feature.id.as_str()))
    {
        if Some(installed.as_str()) != module_id {
            out.push(Unmet {
                kind: "module_changed",
                name: None,
                need: installed.clone(),
                have: module_id.map(str::to_string),
            });
        }
    }
    for e in &feature.requires.server {
        let Some((name, least)) = capability_requirement(e) else {
            continue;
        };
        let have = zone.capabilities.get(&name);
        if !have.is_some_and(|v| *v >= least) {
            out.push(Unmet {
                kind: "capability",
                name: Some(name),
                need: e.clone(),
                have: have.map(u32::to_string),
            });
        }
    }
    for e in &feature.requires.features {
        let Some((id, range)) = feature_requirement(e) else {
            continue;
        };
        let have = zone.features.get(&id);
        let ok = have.is_some_and(|v| {
            range
                .as_ref()
                .is_none_or(|r| version_parts(v).is_some_and(|v| r.admits(v)))
        });
        if !ok {
            out.push(Unmet {
                kind: "feature",
                name: Some(id),
                need: e.clone(),
                have: have.cloned(),
            });
        }
    }
    if !feature.uses.scope.iter().any(|s| s == scope) {
        out.push(Unmet {
            kind: "scope",
            name: None,
            need: scope.into(),
            have: Some(feature.uses.scope.join(",")),
        });
    }
    out
}

// ---- migrating --------------------------------------------------------------

/// What [`migrate`] did to one section.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Migrated {
    /// The section after migrating.
    pub settings: BTreeMap<String, String>,
    /// `(from, to)`, `from` as the section spelled it.
    pub renamed: Vec<(String, String)>,
    pub dropped: Vec<String>,
    pub conflicts: Vec<String>,
}

/// Moves one section's settings from installed version `from` to
/// `feature`'s version, as the spec's Migrate says.
pub fn migrate(feature: &Feature, from: &str, settings: &BTreeMap<String, String>) -> Migrated {
    let mut out = Migrated {
        settings: settings.clone(),
        ..Migrated::default()
    };
    let (Some(from), Some(to)) = (version_parts(from), version_parts(&feature.version)) else {
        return out;
    };
    let mut steps: Vec<([u32; 3], &Migration)> = feature
        .migrate
        .iter()
        .filter_map(|(v, m)| version_parts(v).map(|p| (p, m)))
        .filter(|(p, _)| from < *p && *p <= to)
        .collect();
    steps.sort_by_key(|(p, _)| *p);
    let matching = |s: &BTreeMap<String, String>, key: &str| -> Vec<String> {
        // a BTreeMap iterates in byte order
        s.keys()
            .filter(|k| k.eq_ignore_ascii_case(key))
            .cloned()
            .collect()
    };
    for (_, m) in steps {
        for (old, new) in &m.rename {
            let olds = matching(&out.settings, old);
            if olds.is_empty() {
                continue;
            }
            let taken = !matching(&out.settings, new).is_empty();
            for (i, k) in olds.into_iter().enumerate() {
                let v = out.settings.remove(&k).unwrap_or_default();
                if i == 0 && !taken {
                    out.settings.insert(new.clone(), v);
                    out.renamed.push((k, new.clone()));
                } else {
                    out.conflicts.push(k);
                }
            }
        }
        for key in &m.drop {
            for k in matching(&out.settings, key) {
                out.settings.remove(&k);
                out.dropped.push(k);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::picture_size;

    fn png(w: u32, h: u32, chunk: &[u8; 4]) -> Vec<u8> {
        let mut d = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
        d.extend_from_slice(chunk);
        d.extend_from_slice(&w.to_be_bytes());
        d.extend_from_slice(&h.to_be_bytes());
        d
    }

    fn bmp(header: u32, w: i32, h: i32) -> Vec<u8> {
        let mut d = b"BM".to_vec();
        d.extend_from_slice(&[0; 12]);
        d.extend_from_slice(&header.to_le_bytes());
        d.extend_from_slice(&w.to_le_bytes());
        d.extend_from_slice(&h.to_le_bytes());
        d
    }

    #[test]
    fn a_png_size_is_read_from_its_ihdr_chunk_only() {
        assert_eq!(
            picture_size("graphics/a.png", &png(160, 32, b"IHDR")),
            Some((160, 32))
        );
        // the chunk's length is not looked at; its type is
        let mut any_length = png(5, 6, b"IHDR");
        any_length[8..12].copy_from_slice(&[0xFF; 4]);
        assert_eq!(picture_size("graphics/a.png", &any_length), Some((5, 6)));
        assert_eq!(picture_size("graphics/a.png", &png(160, 32, b"IDAT")), None);
        assert_eq!(picture_size("graphics/a.png", &png(0, 32, b"IHDR")), None);
        assert_eq!(
            picture_size("graphics/a.png", &png(160, 32, b"IHDR")[..23]),
            None
        );
    }

    #[test]
    fn a_bmp_size_is_read_from_its_info_header() {
        assert_eq!(
            picture_size("graphics/a.bmp", &bmp(40, 96, 96)),
            Some((96, 96))
        );
        assert_eq!(
            picture_size("graphics/a.bmp", &bmp(40, 96, -50)),
            Some((96, 50)),
            "top row first"
        );
        assert_eq!(
            picture_size("graphics/a.bmp", &bmp(124, 3, 4)),
            Some((3, 4))
        );
        assert_eq!(
            picture_size("graphics/a.bmp", &bmp(12, 3, 4)),
            None,
            "a core header"
        );
        assert_eq!(picture_size("graphics/a.bmp", &bmp(40, -3, 4)), None);
        assert_eq!(picture_size("graphics/a.bmp", &bmp(40, 3, i32::MIN)), None);
        assert_eq!(picture_size("graphics/a.bmp", &bmp(40, 3, 0)), None);
    }
}
