//! A pack's look (extension spec page `pack-format` 0.5.0, "Look"): the
//! `[[variant]]` folders of art and sound a pack can switch between, and the
//! `[[setting]]` knobs a zone's staff, an arena's owner and, for readability,
//! a player may turn.
//!
//! [`load_look`] reads and checks both tables, as the spec's `load_look`
//! does; [`read_value`] reads a setting's value from its text form, as its
//! `read_look_value` does, and [`text_form`] gives a value's text form as a
//! writer writes it. [`Setting::room`] is the room a zone keeps for the
//! setting's `look.` key in the pack's settings store (spec page
//! `pack-settings`, "Zone keys").
//!
//! A table that breaks a rule never makes the pack invalid: the pack is left
//! with no variants or no settings, and [`Look::problems`] says why, for the
//! pack's author. The rules and messages are the spec's, word for word; the
//! spec's conformance vectors run against this module
//! (`tests/look_vectors.rs`). It follows the client's reading of a look.
//!
//! A [`Look`] serializes (serde) as the spec's `load_look` result without
//! `problems`: `{ "variants", "settings" }`, each setting with its range
//! keys and its default in the vectors' form, and deserializes from it.
//! Deserializing checks the form, not the spec's rules.

use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::modules::pack_archive::{PackError, is_pack_path};

/// Most variants a pack offers.
pub const MAX_VARIANTS: usize = 128;
/// Most variant sets a pack has.
pub const MAX_SETS: usize = 8;
/// Most variants in one set.
pub const MAX_SET_VARIANTS: usize = 16;
/// Most look settings a pack has.
pub const MAX_SETTINGS: usize = 32;
/// Most teams a `per_team` setting gives values for.
pub const MAX_TEAMS: i64 = 8;
/// Furthest an anchor's offset goes either way, in HUD units.
pub const MAX_OFFSET: i64 = 200;

/// One `[[variant]]`: a folder of files that restyles a set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Variant {
    /// The set it belongs to; a set's first variant is its default.
    pub set: String,
    /// Its id, unique within its set.
    pub id: String,
    /// The name shown to whoever picks a variant.
    pub name: String,
    /// An optional description.
    pub description: Option<String>,
    /// The folder holding the files it changes.
    pub dir: String,
    /// A `.png` still of it, for the pages that let a zone pick one.
    pub preview: Option<String>,
}

/// One of a `choice` setting's choices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// The value the setting takes.
    pub id: String,
    /// The name shown for it.
    pub name: String,
}

/// A setting's type, with its range keys (defaults filled in).
#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// A colour.
    Color {
        /// The only colours allowed, upper-case, if set.
        palette: Option<Vec<String>>,
    },
    /// Text of at most `max` bytes, using only `tokens` in braces.
    Text {
        /// Longest value, in bytes.
        max: usize,
        /// The tokens allowed in braces.
        tokens: Vec<String>,
    },
    /// A whole number from `min` to `max`, a whole number of `step`s above
    /// `min`.
    Int {
        /// Lowest value.
        min: i64,
        /// Highest value.
        max: i64,
        /// The step above `min`.
        step: i64,
        /// The unit shown beside it.
        unit: Option<String>,
    },
    /// A number from `min` to `max`, with at most 6 digits after the point.
    Number {
        /// Lowest value.
        min: f64,
        /// Highest value.
        max: f64,
        /// A hint for the control only.
        step: Option<f64>,
        /// The unit shown beside it.
        unit: Option<String>,
    },
    /// `true` or `false`.
    Bool,
    /// The id of one of `choices`.
    Choice {
        /// The choices, in the manifest's order.
        choices: Vec<Choice>,
    },
    /// The id of a variant of set `from`.
    Variant {
        /// The variant set.
        from: String,
    },
    /// A place on the screen and an offset.
    Anchor,
    /// A number from `min` to `max`, with at most 2 digits after the point.
    Scale {
        /// Lowest value.
        min: f64,
        /// Highest value.
        max: f64,
    },
    /// A whole number from 0 to 100.
    Volume,
}

impl Kind {
    /// The type's name in the manifest.
    pub fn name(&self) -> &'static str {
        match self {
            Kind::Color { .. } => "color",
            Kind::Text { .. } => "text",
            Kind::Int { .. } => "int",
            Kind::Number { .. } => "number",
            Kind::Bool => "bool",
            Kind::Choice { .. } => "choice",
            Kind::Variant { .. } => "variant",
            Kind::Anchor => "anchor",
            Kind::Scale { .. } => "scale",
            Kind::Volume => "volume",
        }
    }

    /// The longest text form of one value of the type, in bytes (spec page
    /// `pack-settings`, "Zone keys", Room).
    fn longest(&self) -> usize {
        match self {
            Kind::Color { .. } => 9,
            Kind::Text { max, .. } => *max,
            Kind::Int { .. } => 11,
            Kind::Number { .. } => 16,
            Kind::Bool => 1,
            Kind::Choice { .. } | Kind::Variant { .. } => 32,
            Kind::Anchor => 12,
            Kind::Scale { .. } => 4,
            Kind::Volume => 3,
        }
    }
}

/// Where an anchored element sits: one of nine places on the screen, then
/// moved by `dx` and `dy` HUD units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    /// `tl`, `tc`, `tr`, `ml`, `mc`, `mr`, `bl`, `bc` or `br`.
    pub anchor: String,
    /// Offset to the right.
    pub dx: i64,
    /// Offset downwards.
    pub dy: i64,
}

/// A look setting's value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// `#RRGGBB` or `#RRGGBBAA`, upper-case.
    Color(String),
    /// A `text` setting's text.
    Text(String),
    /// An `int` setting's value.
    Int(i64),
    /// A `number` setting's value.
    Number(f64),
    /// A `bool` setting's value.
    Bool(bool),
    /// A choice's or a variant's id.
    Id(String),
    /// An `anchor` setting's value.
    Anchor(Anchor),
    /// A `scale` setting's value.
    Scale(f64),
    /// A `volume` setting's value.
    Volume(i64),
    /// A `per_team` setting's values, the first for team 0.
    Teams(Vec<Value>),
}

/// `show_if`: show a setting only while another one has a value.
#[derive(Debug, Clone, PartialEq)]
pub struct ShowIf {
    /// The other setting's key.
    pub key: String,
    /// A `bool`, or a choice's or a variant's id.
    pub equals: Value,
}

/// One `[[setting]]`, checked, with its defaults filled in.
#[derive(Debug, Clone, PartialEq)]
pub struct Setting {
    /// Its key; the zone keeps its value under `look.` and the key.
    pub key: String,
    /// Its type and range keys.
    pub kind: Kind,
    /// The name shown to whoever sets it.
    pub name: String,
    /// The heading a page shows it under.
    pub group: Option<String>,
    /// Help text.
    pub help: Option<String>,
    /// A player may override it, for readability.
    pub player: bool,
    /// How many teams it gives a value for, if it is per team.
    pub per_team: Option<usize>,
    /// The value when nothing sets it: a [`Value::Teams`] of `per_team`
    /// values for a per-team setting.
    pub default: Value,
    /// When a page shows it.
    pub show_if: Option<ShowIf>,
}

impl Setting {
    /// The setting's key, without `look.`.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The setting's type name in the manifest: `color`, `text`, `int`,
    /// `number`, `bool`, `choice`, `variant`, `anchor`, `scale` or `volume`.
    pub fn type_name(&self) -> &'static str {
        self.kind.name()
    }

    /// How many teams a `per_team` setting gives a value for (1 to 8);
    /// `None` for a setting that is not per team.
    pub fn per_team(&self) -> Option<u8> {
        self.per_team.and_then(|n| u8::try_from(n).ok())
    }

    /// The setting's lowest value, for an `int`, a `number` or a `scale`;
    /// `None` for the other types.
    pub fn min(&self) -> Option<f64> {
        match &self.kind {
            Kind::Int { min, .. } => Some(*min as f64),
            Kind::Number { min, .. } | Kind::Scale { min, .. } => Some(*min),
            _ => None,
        }
    }

    /// The setting's highest value, for an `int`, a `number` or a `scale`;
    /// `None` for the other types.
    pub fn max(&self) -> Option<f64> {
        match &self.kind {
            Kind::Int { max, .. } => Some(*max as f64),
            Kind::Number { max, .. } | Kind::Scale { max, .. } => Some(*max),
            _ => None,
        }
    }

    /// A `choice` setting's choices; `None` for the other types.
    pub fn choices(&self) -> Option<&[Choice]> {
        match &self.kind {
            Kind::Choice { choices } => Some(choices),
            _ => None,
        }
    }

    /// A `choice` setting's choice ids, in order; empty for the other
    /// types.
    pub fn choice_ids(&self) -> Vec<&str> {
        self.choices()
            .map(|c| c.iter().map(|c| c.id.as_str()).collect())
            .unwrap_or_default()
    }

    /// A `variant` setting's variant set; `None` for the other types.
    pub fn from(&self) -> Option<&str> {
        match &self.kind {
            Kind::Variant { from } => Some(from),
            _ => None,
        }
    }

    /// The setting's store key: `look.` and its key.
    pub fn store_key(&self) -> String {
        format!("look.{}", self.key)
    }

    /// The setting's room in the pack's settings store: its store key's
    /// length and its longest text form, a `per_team` setting's being one
    /// value's a team and a `;` between each two (spec page `pack-settings`,
    /// "Zone keys").
    pub fn room(&self) -> usize {
        let teams = self.per_team.unwrap_or(1);
        let value = teams * self.kind.longest() + (teams - 1);
        "look.".len() + self.key.len() + value
    }
}

/// A pack's look: its variants and settings, in the manifest's order.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Look {
    /// The variants, or none if `[[variant]]` broke a rule.
    pub variants: Vec<Variant>,
    /// The settings, or none if `[[setting]]` broke a rule.
    pub settings: Vec<Setting>,
    /// `[[variant]]`'s first problem, then `[[setting]]`'s: none, one or
    /// both. A table with a problem gives no entries. Not serialized.
    #[serde(skip)]
    pub problems: Vec<PackError>,
}

impl Look {
    /// The look of a manifest's text, its variants checked against the
    /// archive's file paths (`manifest.toml` left out or not); `None` if the
    /// text is not TOML.
    pub fn from_text(manifest: &str, files: &[&str]) -> Option<Self> {
        let doc: toml::Table = manifest.parse().ok()?;
        Some(Self::from_table(&doc, files))
    }

    /// The look of a parsed manifest, its variants checked against the
    /// archive's file paths.
    pub fn from_table(manifest: &toml::Table, files: &[&str]) -> Self {
        load_look(manifest.get("variant"), manifest.get("setting"), files)
    }

    /// The setting whose key is `key`, without regard to ASCII case.
    pub fn find(&self, key: &str) -> Option<&Setting> {
        self.settings
            .iter()
            .find(|s| s.key.eq_ignore_ascii_case(key))
    }

    /// The ids of set `set`'s variants, in the manifest's order (its
    /// default first); empty for a set the look lacks.
    pub fn variant_ids(&self, set: &str) -> Vec<&str> {
        self.variants
            .iter()
            .filter(|v| v.set == set)
            .map(|v| v.id.as_str())
            .collect()
    }
}

/// The spec's `load_look`: the manifest's `variant` and `setting` values
/// (absent ones `None`) and the archive's file paths.
pub fn load_look(
    variant: Option<&toml::Value>,
    setting: Option<&toml::Value>,
    files: &[&str],
) -> Look {
    let mut look = Look::default();
    match read_variants(variant, files) {
        Ok(v) => look.variants = v,
        Err(e) => look.problems.push(e),
    }
    match read_settings(setting, &look.variants) {
        Ok(s) => look.settings = s,
        Err(e) => look.problems.push(e),
    }
    look
}

fn err(code: &'static str, at: String, message: String) -> PackError {
    PackError {
        code,
        at: Some(at),
        message,
    }
}

fn get<'a>(v: &'a toml::Value, key: &str) -> Option<&'a toml::Value> {
    v.as_table()?.get(key)
}

/// A finite number, whole or not.
fn number(v: &toml::Value) -> Option<f64> {
    match v {
        toml::Value::Integer(i) => Some(*i as f64),
        toml::Value::Float(f) if f.is_finite() => Some(*f),
        _ => None,
    }
}

/// The entries of a table list, or `None` if it is not a list of tables.
fn tables(v: &toml::Value) -> Option<&[toml::Value]> {
    match v {
        toml::Value::Array(l) if l.iter().all(toml::Value::is_table) => Some(l),
        _ => None,
    }
}

fn is_name(s: &str, max: usize) -> bool {
    (1..=max).contains(&s.len())
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn is_id(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn chars_within(s: &str, hi: usize) -> bool {
    (1..=hi).contains(&s.chars().count())
}

// ---- variants ----

const VARIANT_FIELDS: [&str; 6] = ["set", "id", "name", "description", "dir", "preview"];

fn variant_type() -> PackError {
    err(
        "variant_type",
        "variant".into(),
        "variant must be a list of tables, each with the text fields set, id, name and dir.".into(),
    )
}

fn read_variants(v: Option<&toml::Value>, files: &[&str]) -> Result<Vec<Variant>, PackError> {
    let Some(v) = v else {
        return Ok(Vec::new());
    };
    let list = tables(v).ok_or_else(variant_type)?;
    let typed = list.iter().all(|t| {
        VARIANT_FIELDS
            .iter()
            .all(|f| get(t, f).is_none_or(toml::Value::is_str))
    });
    if !typed {
        return Err(variant_type());
    }
    if !(1..=MAX_VARIANTS).contains(&list.len()) {
        return Err(err(
            "variant_count",
            "variant".into(),
            format!("variant must list 1 to {MAX_VARIANTS} variants."),
        ));
    }
    let mut out: Vec<Variant> = Vec::with_capacity(list.len());
    for (n, t) in list.iter().enumerate() {
        let i = n + 1;
        let at = |f: &str| format!("variant.{i}.{f}");
        let text = |f: &str| get(t, f).and_then(toml::Value::as_str).map(str::to_string);
        let need = |f: &str| {
            text(f).ok_or_else(|| {
                err(
                    "variant_missing",
                    at(f),
                    format!("variant {i} is missing the field \"{f}\"."),
                )
            })
        };
        let length = |f: &str, v: &str, hi: usize| {
            if chars_within(v, hi) {
                Ok(())
            } else {
                Err(err(
                    "variant_length",
                    at(f),
                    format!("variant {i} {f} must be 1 to {hi} characters long."),
                ))
            }
        };
        let set = need("set")?;
        if !is_name(&set, 24) {
            return Err(err(
                "variant_set",
                at("set"),
                format!(
                    "variant {i} set \"{set}\" is not valid: use lowercase letters, digits or \"_\", starting with a letter (at most 24)."
                ),
            ));
        }
        let in_set = out.iter().filter(|v| v.set == set).count();
        if in_set == 0 {
            let mut sets: Vec<&str> = Vec::new();
            for v in &out {
                if !sets.contains(&v.set.as_str()) {
                    sets.push(&v.set);
                }
            }
            if sets.len() >= MAX_SETS {
                return Err(err(
                    "variant_sets",
                    at("set"),
                    format!(
                        "variant {i} set \"{set}\" would be a ninth set: a pack has at most {MAX_SETS}."
                    ),
                ));
            }
        }
        let id = need("id")?;
        if !is_id(&id) {
            return Err(err(
                "variant_id",
                at("id"),
                format!(
                    "variant {i} id \"{id}\" is not valid: use lowercase letters, digits, \"_\" or \"-\" (at most 32)."
                ),
            ));
        }
        if out.iter().any(|v| v.set == set && v.id == id) {
            return Err(err(
                "variant_duplicate",
                at("id"),
                format!(
                    "variant {i} id \"{id}\" is already used by an earlier variant of set \"{set}\"."
                ),
            ));
        }
        if in_set >= MAX_SET_VARIANTS {
            return Err(err(
                "variant_set_full",
                at("id"),
                format!(
                    "variant {i} would be the 17th variant of set \"{set}\": a set has at most {MAX_SET_VARIANTS}."
                ),
            ));
        }
        let name = need("name")?;
        length("name", &name, 64)?;
        let description = text("description");
        if let Some(d) = &description {
            length("description", d, 280)?;
        }
        let dir = need("dir")?;
        let folder = format!("{dir}/");
        if !is_pack_path(&dir) || !files.iter().any(|f| f.starts_with(&folder)) {
            return Err(err(
                "variant_dir",
                at("dir"),
                format!("variant {i} dir \"{dir}\" is not a folder of the pack."),
            ));
        }
        let preview = text("preview");
        if let Some(p) = &preview
            && !(is_pack_path(p) && p.ends_with(".png") && files.contains(&p.as_str()))
        {
            return Err(err(
                "variant_preview",
                at("preview"),
                format!("variant {i} preview \"{p}\" is not a .png file of the pack."),
            ));
        }
        out.push(Variant {
            set,
            id,
            name,
            description,
            dir,
            preview,
        });
    }
    Ok(out)
}

// ---- settings ----

const TYPES: [&str; 10] = [
    "color", "text", "int", "number", "bool", "choice", "variant", "anchor", "scale", "volume",
];
const ANCHORS: [&str; 9] = ["tl", "tc", "tr", "ml", "mc", "mr", "bl", "bc", "br"];
const TOKENS: [&str; 3] = ["team", "player", "score"];
/// Furthest a `number` goes either way.
const NUMBER_LIMIT: f64 = 1_000_000_000.0;

fn setting_type() -> PackError {
    err(
        "setting_type",
        "setting".into(),
        "setting must be a list of tables, each with the text fields key, type and name.".into(),
    )
}

/// Digits after the point of a finite number as written shortest.
fn places(x: f64) -> usize {
    let s = format!("{x}");
    s.split_once('.').map_or(0, |(_, f)| f.len())
}

/// A colour as `#RRGGBB` or `#RRGGBBAA`, upper-case, if it is one.
fn color(s: &str) -> Option<String> {
    let hex = s.strip_prefix('#')?;
    (matches!(hex.len(), 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| s.to_ascii_uppercase())
}

/// Whether `s` is a valid value of a text setting: within `max` bytes, no
/// control character, and braces only around one of `tokens`.
fn text_ok(s: &str, max: usize, tokens: &[String]) -> bool {
    if s.len() > max
        || s.chars()
            .any(|c| matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}'))
    {
        return false;
    }
    let mut rest = s;
    while let Some(at) = rest.find(['{', '}']) {
        if rest[at..].starts_with('}') {
            return false;
        }
        let after = &rest[at + 1..];
        let Some(end) = after.find(['{', '}']) else {
            return false;
        };
        if !after[end..].starts_with('}') || !tokens.iter().any(|t| *t == after[..end]) {
            return false;
        }
        rest = &after[end + 1..];
    }
    true
}

/// One value of a setting (not per team), as written in the manifest.
fn value_of(kind: &Kind, v: &toml::Value, variants: &[Variant]) -> Option<Value> {
    match kind {
        Kind::Color { palette } => {
            let c = color(v.as_str()?)?;
            palette
                .as_ref()
                .is_none_or(|p| p.contains(&c))
                .then_some(Value::Color(c))
        }
        Kind::Text { max, tokens } => {
            let s = v.as_str()?;
            text_ok(s, *max, tokens).then(|| Value::Text(s.to_string()))
        }
        Kind::Int { min, max, step, .. } => match v {
            // in i128, so no bounds overflow; a step below 1 reads nothing
            toml::Value::Integer(i)
                if (min..=max).contains(&i)
                    && *step >= 1
                    && (i128::from(*i) - i128::from(*min)) % i128::from(*step) == 0 =>
            {
                Some(Value::Int(*i))
            }
            _ => None,
        },
        Kind::Number { min, max, .. } => {
            let x = number(v)?;
            ((*min..=*max).contains(&x) && places(x) <= 6).then_some(Value::Number(x))
        }
        Kind::Bool => v.as_bool().map(Value::Bool),
        Kind::Choice { choices } => {
            let s = v.as_str()?;
            choices
                .iter()
                .any(|c| c.id == s)
                .then(|| Value::Id(s.to_string()))
        }
        Kind::Variant { from } => {
            let s = v.as_str()?;
            variants
                .iter()
                .any(|x| x.set == *from && x.id == s)
                .then(|| Value::Id(s.to_string()))
        }
        Kind::Anchor => {
            let t = v.as_table()?;
            let anchor = t.get("anchor")?.as_str()?;
            let offset = |k: &str| match t.get(k) {
                None => Some(0),
                Some(toml::Value::Integer(d)) if (-MAX_OFFSET..=MAX_OFFSET).contains(d) => Some(*d),
                Some(_) => None,
            };
            if !ANCHORS.contains(&anchor) {
                return None;
            }
            Some(Value::Anchor(Anchor {
                anchor: anchor.to_string(),
                dx: offset("dx")?,
                dy: offset("dy")?,
            }))
        }
        Kind::Scale { min, max } => {
            let x = number(v)?;
            ((*min..=*max).contains(&x) && places(x) <= 2).then_some(Value::Scale(x))
        }
        Kind::Volume => match v {
            toml::Value::Integer(i) if (0..=100).contains(i) => Some(Value::Volume(*i)),
            _ => None,
        },
    }
}

/// A setting's value when its manifest gives no default, if it has one.
fn implied_default(kind: &Kind, variants: &[Variant]) -> Option<Value> {
    match kind {
        Kind::Bool => Some(Value::Bool(false)),
        Kind::Choice { choices } => choices.first().map(|c| Value::Id(c.id.clone())),
        Kind::Variant { from } => variants
            .iter()
            .find(|v| v.set == *from)
            .map(|v| Value::Id(v.id.clone())),
        Kind::Scale { .. } => Some(Value::Scale(1.0)),
        Kind::Volume => Some(Value::Volume(100)),
        _ => None,
    }
}

fn read_settings(v: Option<&toml::Value>, variants: &[Variant]) -> Result<Vec<Setting>, PackError> {
    let Some(v) = v else {
        return Ok(Vec::new());
    };
    let list = tables(v).ok_or_else(setting_type)?;
    let typed = list.iter().all(|t| {
        let is = |f: &str, ok: fn(&toml::Value) -> bool| get(t, f).is_none_or(ok);
        ["key", "type", "name", "group", "help"]
            .iter()
            .all(|f| is(f, toml::Value::is_str))
            && is("player", toml::Value::is_bool)
            && is("per_team", toml::Value::is_integer)
            && is("show_if", toml::Value::is_table)
    });
    if !typed {
        return Err(setting_type());
    }
    if !(1..=MAX_SETTINGS).contains(&list.len()) {
        return Err(err(
            "setting_count",
            "setting".into(),
            format!("setting must list 1 to {MAX_SETTINGS} settings."),
        ));
    }
    let mut out: Vec<Setting> = Vec::with_capacity(list.len());
    for (n, t) in list.iter().enumerate() {
        out.push(read_setting(n + 1, t, &out, variants)?);
    }
    for (n, t) in list.iter().enumerate() {
        let Some(s) = get(t, "show_if") else {
            continue;
        };
        let i = n + 1;
        let show_if = read_show_if(s, &out[n].key, &out, variants).ok_or_else(|| {
            err(
                "setting_show_if",
                format!("setting.{i}.show_if"),
                format!(
                    "setting {i} show_if must name another setting that is a bool, choice or variant, and one of its values."
                ),
            )
        })?;
        out[n].show_if = Some(show_if);
    }
    Ok(out)
}

fn read_show_if(
    s: &toml::Value,
    own: &str,
    settings: &[Setting],
    variants: &[Variant],
) -> Option<ShowIf> {
    let key = get(s, "key")?.as_str()?;
    let other = settings.iter().find(|o| o.key == key && o.key != own)?;
    if other.per_team.is_some()
        || !matches!(
            other.kind,
            Kind::Bool | Kind::Choice { .. } | Kind::Variant { .. }
        )
    {
        return None;
    }
    let equals = value_of(&other.kind, get(s, "equals")?, variants)?;
    Some(ShowIf {
        key: key.to_string(),
        equals,
    })
}

fn read_setting(
    i: usize,
    t: &toml::Value,
    earlier: &[Setting],
    variants: &[Variant],
) -> Result<Setting, PackError> {
    let at = |f: &str| format!("setting.{i}.{f}");
    let text = |f: &str| get(t, f).and_then(toml::Value::as_str).map(str::to_string);
    let missing = |f: &str| {
        err(
            "setting_missing",
            at(f),
            format!("setting {i} is missing the field \"{f}\"."),
        )
    };
    let length = |f: &str, v: &str, hi: usize| {
        if chars_within(v, hi) {
            Ok(())
        } else {
            Err(err(
                "setting_length",
                at(f),
                format!("setting {i} {f} must be 1 to {hi} characters long."),
            ))
        }
    };
    let key = text("key").ok_or_else(|| missing("key"))?;
    if !is_name(&key, 24) {
        return Err(err(
            "setting_key",
            at("key"),
            format!(
                "setting {i} key \"{key}\" is not valid: use lowercase letters, digits or \"_\", starting with a letter (at most 24)."
            ),
        ));
    }
    if earlier.iter().any(|s| s.key == key) {
        return Err(err(
            "setting_duplicate",
            at("key"),
            format!("setting {i} key \"{key}\" is already used by an earlier setting."),
        ));
    }
    let ty = text("type").ok_or_else(|| missing("type"))?;
    if !TYPES.contains(&ty.as_str()) {
        return Err(err(
            "setting_kind",
            at("type"),
            format!("setting {i} type \"{ty}\" is not a setting type."),
        ));
    }
    let name = text("name").ok_or_else(|| missing("name"))?;
    length("name", &name, 64)?;
    let group = text("group");
    if let Some(g) = &group {
        length("group", g, 32)?;
    }
    let help = text("help");
    if let Some(h) = &help {
        length("help", h, 200)?;
    }
    let player = matches!(get(t, "player"), Some(toml::Value::Boolean(true)));
    if player && !matches!(ty.as_str(), "color" | "bool" | "scale" | "volume") {
        return Err(err(
            "setting_player",
            at("player"),
            format!(
                "setting {i} player may be true only on a color, bool, scale or volume setting."
            ),
        ));
    }
    let per_team = match get(t, "per_team") {
        None => None,
        Some(toml::Value::Integer(n))
            if (1..=MAX_TEAMS).contains(n)
                && matches!(ty.as_str(), "color" | "bool" | "int" | "number") =>
        {
            Some(*n as usize)
        }
        Some(_) => {
            return Err(err(
                "setting_per_team",
                at("per_team"),
                format!(
                    "setting {i} per_team must be a whole number from 1 to 8, on a color, bool, int or number setting."
                ),
            ));
        }
    };
    let kind = read_kind(i, &ty, t, variants, &missing)?;
    let bad_default = || {
        err(
            "setting_default",
            at("default"),
            format!("setting {i} default is not a valid value for it."),
        )
    };
    let one = match get(t, "default") {
        Some(d) => {
            if let (Some(n), toml::Value::Array(l)) = (per_team, d) {
                if l.len() != n {
                    return Err(bad_default());
                }
                let values: Option<Vec<Value>> =
                    l.iter().map(|v| value_of(&kind, v, variants)).collect();
                let values = values.ok_or_else(bad_default)?;
                return Ok(Setting {
                    key,
                    kind,
                    name,
                    group,
                    help,
                    player,
                    per_team,
                    default: Value::Teams(values),
                    show_if: None,
                });
            }
            value_of(&kind, d, variants).ok_or_else(bad_default)?
        }
        None => match &kind {
            Kind::Color { .. }
            | Kind::Text { .. }
            | Kind::Int { .. }
            | Kind::Number { .. }
            | Kind::Anchor => return Err(missing("default")),
            Kind::Scale { min, max } if !(*min..=*max).contains(&1.0) => {
                return Err(bad_default());
            }
            _ => implied_default(&kind, variants).ok_or_else(bad_default)?,
        },
    };
    let default = match per_team {
        Some(n) => Value::Teams(vec![one; n]),
        None => one,
    };
    Ok(Setting {
        key,
        kind,
        name,
        group,
        help,
        player,
        per_team,
        default,
        show_if: None,
    })
}

/// A setting's type with its range keys, checked in the spec's order.
fn read_kind(
    i: usize,
    ty: &str,
    t: &toml::Value,
    variants: &[Variant],
    missing: &dyn Fn(&str) -> PackError,
) -> Result<Kind, PackError> {
    let range = |f: &str| {
        err(
            "setting_range",
            format!("setting.{i}.{f}"),
            format!("setting {i} {f} is not valid for a {ty} setting."),
        )
    };
    // A range key's value: `None` when absent, else it if `ok` of it.
    let key =
        |f: &str, ok: &dyn Fn(&toml::Value) -> bool| -> Result<Option<&toml::Value>, PackError> {
            match get(t, f) {
                None => Ok(None),
                Some(v) if ok(v) => Ok(Some(v)),
                Some(_) => Err(range(f)),
            }
        };
    let unit = |f: &str| -> Result<Option<String>, PackError> {
        Ok(key(f, &|v| {
            v.as_str().is_some_and(|s| (1..=16).contains(&s.len()))
        })?
        .and_then(toml::Value::as_str)
        .map(str::to_string))
    };
    Ok(match ty {
        "color" => {
            let palette = key("palette", &|v| {
                let Some(l) = v.as_array() else { return false };
                let cs: Option<Vec<String>> = l.iter().map(|c| color(c.as_str()?)).collect();
                cs.is_some_and(|cs| {
                    (1..=32).contains(&cs.len())
                        && cs.iter().enumerate().all(|(n, c)| !cs[..n].contains(c))
                })
            })?;
            Kind::Color {
                palette: palette.map(|p| {
                    p.as_array()
                        .map(|l| l.iter().filter_map(|c| color(c.as_str()?)).collect())
                        .unwrap_or_default()
                }),
            }
        }
        "text" => {
            let max = key("max", &|v| matches!(v, toml::Value::Integer(1..=64)))?;
            let tokens = key("tokens", &|v| {
                let Some(l) = v.as_array() else { return false };
                l.iter().enumerate().all(|(n, x)| {
                    x.as_str().is_some_and(|s| TOKENS.contains(&s)) && !l[..n].contains(x)
                })
            })?;
            Kind::Text {
                max: match max {
                    Some(toml::Value::Integer(m)) => *m as usize,
                    _ => 32,
                },
                tokens: tokens
                    .and_then(toml::Value::as_array)
                    .map(|l| {
                        l.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
            }
        }
        "int" => {
            // pack-format 0.9.0: the bounds fit 32 bits, so every value
            // fits the room pack-settings keeps for an int
            let whole = |v: &toml::Value| v.as_integer().is_some_and(|i| i32::try_from(i).is_ok());
            let as_int =
                |v: Option<&toml::Value>, d: i64| v.and_then(toml::Value::as_integer).unwrap_or(d);
            let min = as_int(key("min", &whole)?, i64::from(i32::MIN));
            let max = as_int(key("max", &whole)?, i64::from(i32::MAX));
            if min > max {
                return Err(range("max"));
            }
            let step = as_int(key("step", &|v| matches!(v, toml::Value::Integer(1..)))?, 1);
            Kind::Int {
                min,
                max,
                step,
                unit: unit("unit")?,
            }
        }
        "number" => {
            let bound = |v: &toml::Value| {
                number(v).is_some_and(|x| x.abs() <= NUMBER_LIMIT && places(x) <= 6)
            };
            let min = key("min", &bound)?
                .and_then(number)
                .unwrap_or(-NUMBER_LIMIT);
            let max = key("max", &bound)?.and_then(number).unwrap_or(NUMBER_LIMIT);
            if min > max {
                return Err(range("max"));
            }
            let step = key("step", &|v| {
                number(v).is_some_and(|x| x > 0.0 && places(x) <= 6)
            })?
            .and_then(number);
            Kind::Number {
                min,
                max,
                step,
                unit: unit("unit")?,
            }
        }
        "bool" => Kind::Bool,
        "choice" => {
            let list = get(t, "choices").ok_or_else(|| missing("choices"))?;
            let choices = read_choices(list).ok_or_else(|| range("choices"))?;
            Kind::Choice { choices }
        }
        "variant" => {
            let from = get(t, "from").ok_or_else(|| missing("from"))?;
            let from = from.as_str().ok_or_else(|| range("from"))?;
            if !variants.iter().any(|v| v.set == from) {
                return Err(err(
                    "setting_from",
                    format!("setting.{i}.from"),
                    format!("setting {i} from \"{from}\" names no variant set of the pack."),
                ));
            }
            Kind::Variant {
                from: from.to_string(),
            }
        }
        "anchor" => Kind::Anchor,
        "scale" => {
            let bound = |v: &toml::Value| {
                number(v).is_some_and(|x| (0.5..=2.0).contains(&x) && places(x) <= 2)
            };
            let min = key("min", &bound)?.and_then(number).unwrap_or(0.5);
            let max = key("max", &bound)?.and_then(number).unwrap_or(2.0);
            if min > max {
                return Err(range("max"));
            }
            Kind::Scale { min, max }
        }
        _ => Kind::Volume,
    })
}

fn read_choices(list: &toml::Value) -> Option<Vec<Choice>> {
    let l = list.as_array()?;
    if !(1..=16).contains(&l.len()) {
        return None;
    }
    let mut out: Vec<Choice> = Vec::with_capacity(l.len());
    for c in l {
        let id = get(c, "id")?.as_str()?;
        let name = get(c, "name")?.as_str()?;
        if !is_id(id) || !chars_within(name, 64) || out.iter().any(|o| o.id == id) {
            return None;
        }
        out.push(Choice {
            id: id.to_string(),
            name: name.to_string(),
        });
    }
    Some(out)
}

// ---- serde: the spec's `load_look` form ----

fn value_json(v: &Value) -> Json {
    match v {
        Value::Color(s) | Value::Text(s) | Value::Id(s) => json!(s),
        Value::Int(i) | Value::Volume(i) => json!(i),
        Value::Number(x) | Value::Scale(x) => json!(x),
        Value::Bool(b) => json!(b),
        Value::Anchor(a) => json!({ "anchor": a.anchor, "dx": a.dx, "dy": a.dy }),
        Value::Teams(v) => Json::Array(v.iter().map(value_json).collect()),
    }
}

/// One value of `kind` in the `load_look` form, its form only checked.
fn json_value(kind: &Kind, v: &Json) -> Option<Value> {
    let text = || v.as_str().map(str::to_string);
    Some(match kind {
        Kind::Color { .. } => Value::Color(text()?),
        Kind::Text { .. } => Value::Text(text()?),
        Kind::Choice { .. } | Kind::Variant { .. } => Value::Id(text()?),
        Kind::Int { .. } => Value::Int(v.as_i64()?),
        Kind::Volume => Value::Volume(v.as_i64()?),
        Kind::Number { .. } => Value::Number(v.as_f64()?),
        Kind::Scale { .. } => Value::Scale(v.as_f64()?),
        Kind::Bool => Value::Bool(v.as_bool()?),
        Kind::Anchor => Value::Anchor(Anchor {
            anchor: v.get("anchor")?.as_str()?.to_string(),
            dx: v.get("dx")?.as_i64()?,
            dy: v.get("dy")?.as_i64()?,
        }),
    })
}

impl Setting {
    fn to_json(&self) -> Json {
        let mut o = json!({
            "key": self.key,
            "type": self.kind.name(),
            "name": self.name,
            "group": self.group,
            "help": self.help,
            "player": self.player,
            "per_team": self.per_team,
            "default": value_json(&self.default),
            "show_if": self.show_if.as_ref().map(|i| json!({
                "key": i.key,
                "equals": value_json(&i.equals),
            })),
        });
        let range = match &self.kind {
            Kind::Color { palette } => json!({ "palette": palette }),
            Kind::Text { max, tokens } => json!({ "max": max, "tokens": tokens }),
            Kind::Int {
                min,
                max,
                step,
                unit,
            } => json!({ "min": min, "max": max, "step": step, "unit": unit }),
            Kind::Number {
                min,
                max,
                step,
                unit,
            } => json!({ "min": min, "max": max, "step": step, "unit": unit }),
            Kind::Choice { choices } => json!({
                "choices": choices
                    .iter()
                    .map(|c| json!({ "id": c.id, "name": c.name }))
                    .collect::<Vec<_>>(),
            }),
            Kind::Variant { from } => json!({ "from": from }),
            Kind::Scale { min, max } => json!({ "min": min, "max": max }),
            Kind::Bool | Kind::Anchor | Kind::Volume => json!({}),
        };
        if let (Json::Object(o), Json::Object(range)) = (&mut o, range) {
            o.extend(range);
        }
        o
    }

    fn of_json(v: &Json) -> Result<Self, String> {
        let field = |f: &str| v.get(f).filter(|x| !x.is_null());
        let text = |f: &str| -> Result<String, String> {
            field(f)
                .and_then(Json::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("look setting: \"{f}\" is not text"))
        };
        let opt_text =
            |f: &str| -> Result<Option<String>, String> { field(f).map(|_| text(f)).transpose() };
        let num = |f: &str| -> Result<f64, String> {
            field(f)
                .and_then(Json::as_f64)
                .ok_or_else(|| format!("look setting: \"{f}\" is not a number"))
        };
        let int = |f: &str| -> Result<i64, String> {
            field(f)
                .and_then(Json::as_i64)
                .ok_or_else(|| format!("look setting: \"{f}\" is not a whole number"))
        };
        let key = text("key")?;
        let ty = text("type")?;
        let kind = match ty.as_str() {
            "color" => Kind::Color {
                palette: match field("palette") {
                    None => None,
                    Some(p) => Some(
                        p.as_array()
                            .and_then(|l| {
                                l.iter()
                                    .map(|c| c.as_str().map(str::to_string))
                                    .collect::<Option<Vec<_>>>()
                            })
                            .ok_or("look setting: \"palette\" is not a list of text")?,
                    ),
                },
            },
            "text" => Kind::Text {
                max: usize::try_from(int("max")?)
                    .map_err(|_| "look setting: \"max\" is negative".to_string())?,
                tokens: field("tokens")
                    .and_then(Json::as_array)
                    .and_then(|l| {
                        l.iter()
                            .map(|t| t.as_str().map(str::to_string))
                            .collect::<Option<Vec<_>>>()
                    })
                    .ok_or("look setting: \"tokens\" is not a list of text")?,
            },
            "int" => Kind::Int {
                min: int("min")?,
                max: int("max")?,
                step: Some(int("step")?)
                    .filter(|s| *s >= 1)
                    .ok_or("look setting: \"step\" is below 1")?,
                unit: opt_text("unit")?,
            },
            "number" => Kind::Number {
                min: num("min")?,
                max: num("max")?,
                step: field("step").map(|_| num("step")).transpose()?,
                unit: opt_text("unit")?,
            },
            "bool" => Kind::Bool,
            "choice" => Kind::Choice {
                choices: field("choices")
                    .and_then(Json::as_array)
                    .and_then(|l| {
                        l.iter()
                            .map(|c| {
                                Some(Choice {
                                    id: c.get("id")?.as_str()?.to_string(),
                                    name: c.get("name")?.as_str()?.to_string(),
                                })
                            })
                            .collect::<Option<Vec<_>>>()
                    })
                    .ok_or("look setting: \"choices\" is not a list of { id, name }")?,
            },
            "variant" => Kind::Variant {
                from: text("from")?,
            },
            "anchor" => Kind::Anchor,
            "scale" => Kind::Scale {
                min: num("min")?,
                max: num("max")?,
            },
            "volume" => Kind::Volume,
            _ => return Err(format!("look setting: \"{ty}\" is not a setting type")),
        };
        let per_team = match field("per_team") {
            None => None,
            Some(n) => Some(
                n.as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| (1..=MAX_TEAMS as usize).contains(n))
                    .ok_or("look setting: \"per_team\" is not 1 to 8")?,
            ),
        };
        let bad_default = || format!("look setting: \"default\" is not a {ty} value");
        let d = field("default").ok_or_else(bad_default)?;
        let default = match per_team {
            Some(n) => {
                let l = d
                    .as_array()
                    .filter(|l| l.len() == n)
                    .ok_or_else(bad_default)?;
                Value::Teams(
                    l.iter()
                        .map(|x| json_value(&kind, x))
                        .collect::<Option<Vec<_>>>()
                        .ok_or_else(bad_default)?,
                )
            }
            None => json_value(&kind, d).ok_or_else(bad_default)?,
        };
        let show_if = match field("show_if") {
            None => None,
            Some(i) => {
                let bad = || "look setting: \"show_if\" is not { key, equals }".to_string();
                let key = i.get("key").and_then(Json::as_str).ok_or_else(bad)?;
                let equals = match i.get("equals").ok_or_else(bad)? {
                    Json::Bool(b) => Value::Bool(*b),
                    Json::String(s) => Value::Id(s.clone()),
                    _ => return Err(bad()),
                };
                Some(ShowIf {
                    key: key.to_string(),
                    equals,
                })
            }
        };
        let player = match field("player") {
            None => false,
            Some(p) => p
                .as_bool()
                .ok_or("look setting: \"player\" is not true or false")?,
        };
        Ok(Setting {
            key,
            kind,
            name: text("name")?,
            group: opt_text("group")?,
            help: opt_text("help")?,
            player,
            per_team,
            default,
            show_if,
        })
    }
}

impl Serialize for Setting {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Setting {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Json::deserialize(deserializer)?;
        Setting::of_json(&v).map_err(serde::de::Error::custom)
    }
}

// ---- values' text forms ----

/// An int's text form: an optional `-` and digits with no leading zero.
fn int_form(s: &str) -> Option<i64> {
    let digits = s.strip_prefix('-').unwrap_or(s);
    let ok = !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && (digits == "0" || !digits.starts_with('0'));
    if ok { s.parse().ok() } else { None }
}

/// A number with an int part as `int_form` and at most `places` digits
/// after an optional point.
fn decimal_form(s: &str, places: usize) -> Option<f64> {
    let (whole, frac) = match s.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (s, None),
    };
    int_form(whole)?;
    if let Some(f) = frac
        && !((1..=places).contains(&f.len()) && f.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    s.parse().ok()
}

/// One value of `kind` from its text form, as a manifest would write it,
/// unchecked against its rules.
fn parse_one(kind: &Kind, s: &str) -> Option<toml::Value> {
    Some(match kind {
        Kind::Color { .. } | Kind::Text { .. } | Kind::Choice { .. } | Kind::Variant { .. } => {
            toml::Value::String(s.to_string())
        }
        Kind::Int { .. } | Kind::Volume => toml::Value::Integer(int_form(s)?),
        Kind::Number { .. } => {
            if s.len() > 16 {
                return None;
            }
            toml::Value::Float(decimal_form(s, 6)?)
        }
        Kind::Scale { .. } => {
            if s.starts_with('-') {
                return None;
            }
            toml::Value::Float(decimal_form(s, 2)?)
        }
        Kind::Bool => match s {
            "1" => toml::Value::Boolean(true),
            "0" => toml::Value::Boolean(false),
            _ => return None,
        },
        Kind::Anchor => {
            let parts: Vec<&str> = s.split(',').collect();
            let mut t = toml::Table::new();
            t.insert("anchor".into(), toml::Value::String(parts[0].to_string()));
            match parts.as_slice() {
                [_] => {}
                [_, dx, dy] => {
                    t.insert("dx".into(), toml::Value::Integer(int_form(dx)?));
                    t.insert("dy".into(), toml::Value::Integer(int_form(dy)?));
                }
                _ => return None,
            }
            toml::Value::Table(t)
        }
    })
}

/// The look of a pack archive that passed the archive checks: its
/// manifest's `[[variant]]` and `[[setting]]`, the variants checked against
/// its files. A table that breaks a rule leaves the pack valid, without
/// that part of its look (pack-format 0.5.0); an archive that can't be read
/// has none.
pub fn of_archive(bytes: &[u8]) -> Look {
    use crate::modules::pack_archive::{central_directory, read_entry};
    let Some(entries) = central_directory(bytes) else {
        return Look::default();
    };
    let names: Vec<&str> = entries
        .iter()
        .map(|e| e.name.as_str())
        .filter(|n| !n.ends_with('/'))
        .collect();
    let manifest = entries
        .iter()
        .find(|e| e.name == "manifest.toml")
        .and_then(|e| read_entry(bytes, e).ok())
        .and_then(|b| String::from_utf8(b).ok());
    manifest
        .and_then(|m| Look::from_text(&m, &names))
        .unwrap_or_default()
}

impl Look {
    /// Whether the pack declares a look: a variant or a look setting that
    /// its manifest's tables gave.
    pub fn is_declared(&self) -> bool {
        !self.variants.is_empty() || !self.settings.is_empty()
    }

    /// The variants a setting reads its value from: those of its set for a
    /// `variant` setting, none for any other.
    pub fn variants_for(&self, setting: &Setting) -> Vec<Variant> {
        match &setting.kind {
            Kind::Variant { from } => self
                .variants
                .iter()
                .filter(|v| &v.set == from)
                .cloned()
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// The spec's `read_look_value`: `setting`'s value from its text form, or
/// `None` when `text` is not a value of it (a reader then uses the default).
/// `variants` are the look's, for a `variant` setting.
pub fn read_value(setting: &Setting, variants: &[Variant], text: &str) -> Option<Value> {
    let one = |s: &str| value_of(&setting.kind, &parse_one(&setting.kind, s)?, variants);
    match setting.per_team {
        Some(n) => {
            let parts: Vec<&str> = text.split(';').collect();
            if parts.len() != n {
                return None;
            }
            parts
                .into_iter()
                .map(one)
                .collect::<Option<Vec<_>>>()
                .map(Value::Teams)
        }
        None => one(text),
    }
}

/// A value's text form, as a writer writes it: colours upper-case, an
/// anchor alone when both offsets are 0, a number with no trailing zeros,
/// a per-team value's parts separated by `;`.
pub fn text_form(value: &Value) -> String {
    match value {
        Value::Color(c) => c.to_ascii_uppercase(),
        Value::Text(s) | Value::Id(s) => s.clone(),
        Value::Int(i) | Value::Volume(i) => i.to_string(),
        // Shortest form: `{}` never writes an exponent or trailing zeros.
        Value::Number(x) | Value::Scale(x) => format!("{x}"),
        Value::Bool(b) => if *b { "1" } else { "0" }.to_string(),
        Value::Anchor(a) if a.dx == 0 && a.dy == 0 => a.anchor.clone(),
        Value::Anchor(a) => format!("{},{},{}", a.anchor, a.dx, a.dy),
        Value::Teams(v) => v.iter().map(text_form).collect::<Vec<_>>().join(";"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(text: &str, files: &[&str]) -> Look {
        Look::from_text(text, files).expect("toml")
    }

    fn one(setting: &str) -> Result<Setting, PackError> {
        let mut l = look(&format!("[[setting]]\n{setting}\n"), &[]);
        match l.problems.pop() {
            Some(p) => Err(p),
            None => Ok(l.settings.remove(0)),
        }
    }

    fn code(setting: &str) -> &'static str {
        one(setting).unwrap_err().code
    }

    #[test]
    fn an_int_s_bounds_fit_32_bits() {
        let s = one("key = \"n\"\ntype = \"int\"\nmin = -2147483648\nmax = 2147483647\ndefault = 2147483647\nname = \"N\"")
            .expect("valid");
        assert_eq!(
            read_value(&s, &[], "2147483647"),
            Some(Value::Int(i64::from(i32::MAX)))
        );
        assert_eq!(text_form(&Value::Int(i64::from(i32::MIN))).len(), 11);
        assert_eq!(
            code(
                "key = \"n\"\ntype = \"int\"\nmin = -9223372036854775808\ndefault = 0\nname = \"N\""
            ),
            "setting_range"
        );
        assert_eq!(
            code("key = \"n\"\ntype = \"int\"\nmax = 2147483648\ndefault = 0\nname = \"N\""),
            "setting_range"
        );
    }

    #[test]
    fn a_stored_int_setting_with_a_step_below_1_is_refused() {
        let s = one("key = \"n\"\ntype = \"int\"\ndefault = 0\nname = \"N\"").expect("valid");
        let mut j = s.to_json();
        j["step"] = json!(0);
        assert!(Setting::of_json(&j).is_err());
        j["step"] = json!(-1);
        assert!(Setting::of_json(&j).is_err());
    }

    #[test]
    fn each_type_reads_its_text_form_and_writes_it_back() {
        let cases = [
            (
                "type = \"color\"\ndefault = \"#000000\"",
                "#46e0ee",
                "#46E0EE",
            ),
            (
                "type = \"text\"\ndefault = \"\"\ntokens = [\"team\"]",
                "{team} wins",
                "{team} wins",
            ),
            ("type = \"int\"\ndefault = 0\nmin = -10", "-4", "-4"),
            ("type = \"number\"\ndefault = 0", "0.25", "0.25"),
            ("type = \"bool\"", "1", "1"),
            (
                "type = \"choice\"\nchoices = [{ id = \"a\", name = \"A\" }]",
                "a",
                "a",
            ),
            (
                "type = \"anchor\"\ndefault = { anchor = \"tc\" }",
                "br,-16,8",
                "br,-16,8",
            ),
            (
                "type = \"anchor\"\ndefault = { anchor = \"tc\" }",
                "br,0,0",
                "br",
            ),
            ("type = \"scale\"", "1.25", "1.25"),
            ("type = \"volume\"", "40", "40"),
        ];
        for (body, text, written) in cases {
            let s = one(&format!("key = \"k\"\nname = \"K\"\n{body}")).unwrap();
            let v = read_value(&s, &[], text).unwrap_or_else(|| panic!("{body}: {text}"));
            assert_eq!(text_form(&v), written, "{body}");
            assert_eq!(read_value(&s, &[], &text_form(&v)), Some(v), "{body}");
        }
    }

    #[test]
    fn per_team_reads_one_value_a_team() {
        let s =
            one("key = \"k\"\nname = \"K\"\ntype = \"bool\"\nper_team = 2\nplayer = true").unwrap();
        assert_eq!(
            s.default,
            Value::Teams(vec![Value::Bool(false), Value::Bool(false)])
        );
        assert_eq!(
            read_value(&s, &[], "1;0"),
            Some(Value::Teams(vec![Value::Bool(true), Value::Bool(false)]))
        );
        assert_eq!(read_value(&s, &[], "1"), None);
        assert_eq!(read_value(&s, &[], "1;0;1"), None);
        assert_eq!(text_form(&s.default), "0;0");
        assert_eq!(
            code("key = \"k\"\nname = \"K\"\ntype = \"volume\"\nper_team = 2"),
            "setting_per_team"
        );
    }

    #[test]
    fn room_is_the_key_and_the_longest_text_form() {
        // The spec's own example (pack-settings, "Zone keys").
        let s = one(
            "key = \"team_colors\"\nname = \"T\"\ntype = \"color\"\nper_team = 2\ndefault = \"#000000\"",
        )
        .unwrap();
        assert_eq!(s.room(), 35);
        assert_eq!(s.store_key(), "look.team_colors");
        let k = "key = \"k\"\nname = \"K\"\n";
        let room = |body: &str| one(&format!("{k}{body}")).unwrap().room();
        assert_eq!(room("type = \"text\"\ndefault = \"\""), 6 + 32);
        assert_eq!(room("type = \"text\"\nmax = 4\ndefault = \"\""), 6 + 4);
        assert_eq!(room("type = \"int\"\ndefault = 0"), 6 + 11);
        assert_eq!(
            room("type = \"anchor\"\ndefault = { anchor = \"tc\" }"),
            6 + 12
        );
        assert_eq!(room("type = \"volume\""), 6 + 3);
        // The longest a setting can be: a per-team number of 8 teams under
        // a 24-byte key.
        let longest = one(&format!(
            "key = \"{}\"\nname = \"N\"\ntype = \"number\"\nper_team = 8\ndefault = 0",
            "n".repeat(24)
        ))
        .unwrap();
        assert_eq!(longest.room(), 29 + 135);
    }

    #[test]
    fn accessors_give_the_range_keys() {
        let k = "key = \"k\"\nname = \"K\"\n";
        let int = one(&format!(
            "{k}type = \"int\"\nmin = 0\nmax = 10\nstep = 5\ndefault = 5\nper_team = 3"
        ))
        .unwrap();
        assert_eq!((int.min(), int.max()), (Some(0.0), Some(10.0)));
        assert_eq!((int.key(), int.type_name()), ("k", "int"));
        assert_eq!(Setting::per_team(&int), Some(3));
        assert!(int.choices().is_none() && int.choice_ids().is_empty());
        let scale = one(&format!("{k}type = \"scale\"")).unwrap();
        assert_eq!((scale.min(), scale.max()), (Some(0.5), Some(2.0)));
        assert_eq!(Setting::per_team(&scale), None);
        let choice = one(&format!(
            "{k}type = \"choice\"\nchoices = [{{ id = \"a\", name = \"A\" }}, {{ id = \"b\", name = \"B\" }}]"
        ))
        .unwrap();
        assert_eq!(choice.choice_ids(), ["a", "b"]);
        assert!(choice.min().is_none() && choice.from().is_none());
        let l = look(
            "[[variant]]\nset = \"banner\"\nid = \"classic\"\nname = \"C\"\ndir = \"assets/c\"\n\
             [[variant]]\nset = \"banner\"\nid = \"neon\"\nname = \"N\"\ndir = \"assets/n\"\n\
             [[setting]]\nkey = \"Banner\"\nname = \"B\"\ntype = \"variant\"\nfrom = \"banner\"\n",
            &["assets/c/a.png", "assets/n/a.png"],
        );
        assert_eq!(l.problems.len(), 1, "a key is lower-case");
        let l = look(
            "[[variant]]\nset = \"banner\"\nid = \"classic\"\nname = \"C\"\ndir = \"assets/c\"\n\
             [[variant]]\nset = \"banner\"\nid = \"neon\"\nname = \"N\"\ndir = \"assets/n\"\n\
             [[setting]]\nkey = \"banner\"\nname = \"B\"\ntype = \"variant\"\nfrom = \"banner\"\n",
            &["assets/c/a.png", "assets/n/a.png"],
        );
        assert_eq!(l.variant_ids("banner"), ["classic", "neon"]);
        assert!(l.variant_ids("other").is_empty());
        let s = l.find("BANNER").unwrap();
        assert_eq!(s.from(), Some("banner"));
        assert_eq!(s.default, Value::Id("classic".into()));
    }

    #[test]
    fn a_look_survives_serde() {
        let l = look(
            "[[setting]]\nkey = \"colors\"\nname = \"C\"\ntype = \"color\"\nper_team = 2\ndefault = \"#ff0000\"\n\
             [[setting]]\nkey = \"panel\"\nname = \"P\"\ntype = \"anchor\"\ndefault = { anchor = \"br\", dx = -4 }\n\
             [[setting]]\nkey = \"on\"\nname = \"O\"\ntype = \"bool\"\nshow_if = { key = \"mode\", equals = \"a\" }\n\
             [[setting]]\nkey = \"mode\"\nname = \"M\"\ntype = \"choice\"\nchoices = [{ id = \"a\", name = \"A\" }]\n\
             [[setting]]\nkey = \"n\"\nname = \"N\"\ntype = \"number\"\nstep = 0.5\nunit = \"s\"\ndefault = 1.5\n",
            &[],
        );
        assert!(l.problems.is_empty(), "{:?}", l.problems);
        let v = serde_json::to_value(&l).unwrap();
        assert_eq!(v["settings"][0]["default"], json!(["#FF0000", "#FF0000"]));
        let back: Look = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(back, l);
        assert!(
            serde_json::from_value::<Look>(json!({ "variants": [], "settings": [{ "key": "k" }] }))
                .is_err()
        );
    }

    #[test]
    fn a_bad_table_leaves_only_itself_out() {
        let l = look(
            "[[variant]]\nset = \"Bad\"\nid = \"a\"\nname = \"A\"\ndir = \"assets/a\"\n\n\
             [[setting]]\nkey = \"k\"\nname = \"K\"\ntype = \"bool\"\n",
            &["assets/a/x.png"],
        );
        assert!(l.variants.is_empty());
        assert_eq!(l.settings.len(), 1);
        assert!(l.find("K").is_some());
        assert_eq!(l.problems.len(), 1);
        assert_eq!(l.problems[0].code, "variant_set");
        assert!(Look::from_text("not = = toml", &[]).is_none());
    }
}
