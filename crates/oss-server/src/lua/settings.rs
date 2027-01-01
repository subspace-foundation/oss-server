//! A module's manifest, `module.toml`, and its typed settings
//! (`lua-server-api` 0.4.0, "Module manifest"): parsing the manifest,
//! checking its settings schema, and reading each setting from the arena's
//! `[<module>]` section ([`read`], the `parse_settings` operation).

use std::collections::{BTreeMap, BTreeSet};

use oss_sandbox::Value;

/// The `lua-server-api` version this host implements. It has 0.11.0's
/// grants and 0.13.0's staff levels, but only part of 0.10.0's NPCs
/// (`npc` and `rpg`, oss-server#549, with `npc.roll_loot` and `h:damage`,
/// oss-server#649), so it stays 0.9.0 until the rest lands: `quest`
/// (oss-server#550) and the NPC module's hook tap (oss-server#561).
/// Whichever of those two lands last bumps it.
pub const API: (u64, u64, u64) = (0, 9, 0);
/// The most settings a manifest declares.
pub const MAX_SETTINGS: usize = 64;

/// Why a manifest or its settings refuse to load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsError {
    /// The manifest is not valid TOML or breaks a rule.
    BadManifest(String),
    /// A map-bound setting has no valid value and no valid default.
    Unbound(String),
}

impl SettingsError {
    /// The spec's error code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadManifest(_) => "bad_manifest",
            Self::Unbound(_) => "unbound",
        }
    }
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadManifest(why) => write!(f, "bad module.toml: {why}"),
            Self::Unbound(key) => write!(f, "setting {key} has no valid value for this map"),
        }
    }
}

fn bad<T>(why: impl Into<String>) -> Result<T, SettingsError> {
    Err(SettingsError::BadManifest(why.into()))
}

/// A setting's type, with its resolved range keys.
#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// `int`.
    Int { min: i64, max: i64 },
    /// `number`.
    Number { min: f64, max: f64 },
    /// `bool`.
    Bool,
    /// `choice`.
    Choice(Vec<String>),
    /// `text`, at most `max` bytes.
    Text { max: usize },
    /// `freq`.
    Freq,
    /// `region`.
    Region,
    /// `regions`.
    Regions { min: usize, max: usize },
    /// `staged_regions`.
    Staged { min: usize, max: usize },
    /// `point`.
    Point,
    /// `path`.
    Path { min: usize, max: usize },
    /// `stops` of the path setting `path`.
    Stops {
        path: String,
        min: usize,
        max: usize,
    },
}

impl Kind {
    /// Whether the type is map-bound.
    pub fn map_bound(&self) -> bool {
        matches!(
            self,
            Self::Region
                | Self::Regions { .. }
                | Self::Staged { .. }
                | Self::Point
                | Self::Path { .. }
                | Self::Stops { .. }
        )
    }
}

/// One declared setting.
#[derive(Clone, Debug)]
pub struct Setting {
    /// Its key, as the manifest spells it.
    pub key: String,
    /// Its type.
    pub kind: Kind,
    /// What a wizard shows.
    pub label: String,
    /// Its help line.
    pub help: String,
    /// Its group.
    pub group: String,
    /// The default, in TOML form.
    pub default: Option<toml::Value>,
    /// Hidden until asked.
    pub advanced: bool,
}

/// A parsed `module.toml`.
#[derive(Clone, Debug)]
pub struct Manifest {
    /// The module's name.
    pub id: String,
    /// What a wizard shows.
    pub name: String,
    /// The module's version.
    pub version: String,
    /// The API version it is written for.
    pub api: String,
    /// One line on what it does.
    pub summary: String,
    /// Its default pack.
    pub pack: Option<String>,
    /// Its default HUD pack.
    pub hud: Option<String>,
    /// Its settings, in manifest order.
    pub settings: Vec<Setting>,
    /// What it asks the zone for (0.8.0): `"matchmaking"` only, so far.
    pub uses: Vec<String>,
}

/// The uses a manifest may ask for (0.8.0).
pub const USES: [&str; 1] = ["matchmaking"];

/// The settings of a loaded module.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Read {
    /// Key (the manifest's spelling) → value.
    pub values: BTreeMap<String, Value>,
    /// `(key, problem)`: `invalid` in manifest order, then `unknown` sorted.
    pub warnings: Vec<(String, &'static str)>,
}

fn semver(s: &str) -> Option<(u64, u64, u64)> {
    let mut it = s.split('.');
    let mut part = || {
        let p = it.next()?;
        if p.is_empty()
            || !p.bytes().all(|b| b.is_ascii_digit())
            || (p.len() > 1 && p.starts_with('0'))
        {
            return None;
        }
        p.parse().ok()
    };
    let v = (part()?, part()?, part()?);
    it.next().is_none().then_some(v)
}

fn get_str(
    t: &toml::Table,
    k: &str,
    lo: usize,
    hi: usize,
    required: bool,
) -> Result<String, SettingsError> {
    match t.get(k) {
        None if !required => Ok(String::new()),
        Some(toml::Value::String(s)) if (lo..=hi).contains(&s.len()) => Ok(s.clone()),
        _ => bad(format!("{k} must be text of {lo} to {hi} bytes")),
    }
}

fn get_int(t: &toml::Table, k: &str, lo: i64, hi: i64, default: i64) -> Result<i64, SettingsError> {
    match t.get(k) {
        None => Ok(default),
        Some(toml::Value::Integer(i)) if (lo..=hi).contains(i) => Ok(*i),
        _ => bad(format!("{k} must be a whole number {lo} to {hi}")),
    }
}

fn count_range(
    t: &toml::Table,
    lo: i64,
    hi: i64,
    dmin: i64,
    dmax: i64,
) -> Result<(usize, usize), SettingsError> {
    let (min, max) = (
        get_int(t, "min", lo, hi, dmin)?,
        get_int(t, "max", lo, hi, dmax)?,
    );
    if min > max {
        return bad("min is above max");
    }
    Ok((min as usize, max as usize))
}

fn kind(t: &toml::Table, ty: &str) -> Result<Kind, SettingsError> {
    let k = match ty {
        "int" => {
            let (lo, hi) = (i64::from(i32::MIN), i64::from(i32::MAX));
            let (min, max) = (
                get_int(t, "min", lo, hi, lo)?,
                get_int(t, "max", lo, hi, hi)?,
            );
            if min > max {
                return bad("min is above max");
            }
            Kind::Int { min, max }
        }
        "number" => {
            let num = |k: &str, d: f64| match t.get(k) {
                None => Ok(d),
                Some(v) => match toml_num(v) {
                    Some(n) if (-1e9..=1e9).contains(&n) => Ok(n),
                    _ => bad(format!("{k} must be a number within ±1000000000")),
                },
            };
            let (min, max) = (num("min", -1e9)?, num("max", 1e9)?);
            if min > max {
                return bad("min is above max");
            }
            Kind::Number { min, max }
        }
        "bool" => Kind::Bool,
        "choice" => {
            let Some(toml::Value::Array(a)) = t.get("choices") else {
                return bad("a choice needs choices");
            };
            if a.is_empty() || a.len() > 32 {
                return bad("a choice has 1 to 32 choices");
            }
            let mut out = Vec::new();
            let mut seen = BTreeSet::new();
            for c in a {
                match c {
                    toml::Value::String(s) if (1..=32).contains(&s.len()) => {
                        if !seen.insert(s.to_lowercase()) {
                            return bad("two choices differ only in case");
                        }
                        out.push(s.clone());
                    }
                    _ => return bad("a choice is text of 1 to 32 bytes"),
                }
            }
            Kind::Choice(out)
        }
        "text" => Kind::Text {
            max: get_int(t, "max", 1, 200, 64)? as usize,
        },
        "freq" => Kind::Freq,
        "region" => Kind::Region,
        "regions" => {
            let (min, max) = count_range(t, 1, 16, 1, 16)?;
            Kind::Regions { min, max }
        }
        "staged_regions" => {
            let (min, max) = count_range(t, 1, 16, 1, 16)?;
            Kind::Staged { min, max }
        }
        "point" => Kind::Point,
        "path" => {
            let (min, max) = count_range(t, 2, 64, 2, 64)?;
            Kind::Path { min, max }
        }
        "stops" => {
            let Some(toml::Value::String(path)) = t.get("path") else {
                return bad("stops need the key of a path setting");
            };
            let (min, max) = count_range(t, 0, 16, 0, 16)?;
            Kind::Stops {
                path: path.clone(),
                min,
                max,
            }
        }
        other => return bad(format!("unknown setting type {other:?}")),
    };
    if matches!(k, Kind::Int { .. } | Kind::Number { .. }) && t.contains_key("unit") {
        get_str(t, "unit", 0, 16, true)?;
    }
    Ok(k)
}

fn toml_num(v: &toml::Value) -> Option<f64> {
    match v {
        toml::Value::Integer(i) => Some(*i as f64),
        toml::Value::Float(f) if f.is_finite() => Some(*f),
        _ => None,
    }
}

fn valid_key(k: &str) -> bool {
    (1..=64).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Parses `module.toml` and checks its schema.
pub fn parse_manifest(text: &str) -> Result<Manifest, SettingsError> {
    manifest(text, Some(API))
}

/// [`parse_manifest`] for a zone that reports API `api` (a test zone's
/// `features::ServerApi`): `api` takes the place of this server's.
pub fn parse_manifest_for(text: &str, api: (u64, u64, u64)) -> Result<Manifest, SettingsError> {
    manifest(text, Some(api))
}

/// [`parse_manifest`] without the check of `api` against this server's: a
/// feature bundle's module manifest is checked so (feature-bundle, step
/// 11.2), and the zone's `server_api` decides at install whether it runs.
pub fn parse_manifest_any_api(text: &str) -> Result<Manifest, SettingsError> {
    manifest(text, None)
}

/// The module manifest's NPC fields (lua-server-api 0.10.0).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NpcFields {
    /// `npc`: the server half of an NPC pack.
    pub npc: bool,
    /// `npcs`: the other NPC packs whose NPCs the module uses.
    pub npcs: Vec<String>,
    /// `npc_access`: what it may change; `["spawn"]` when absent.
    pub npc_access: Vec<String>,
}

/// The names `npc_access` may hold.
pub const NPC_ACCESS: [&str; 3] = ["spawn", "rewards", "quests"];

/// Reads and checks `module.toml`'s `npc`, `npcs` and `npc_access`.
pub fn npc_fields(text: &str) -> Result<NpcFields, SettingsError> {
    let m: toml::Table = match text.parse() {
        Ok(m) => m,
        Err(e) => return bad(format!("not valid TOML: {}", e.message())),
    };
    let npc = match m.get("npc") {
        None => false,
        Some(toml::Value::Boolean(b)) => *b,
        Some(_) => return bad("npc must be true or false"),
    };
    let names =
        |k: &str, ok: &dyn Fn(&str) -> bool| -> Result<Option<Vec<String>>, SettingsError> {
            let Some(v) = m.get(k) else {
                return Ok(None);
            };
            let toml::Value::Array(a) = v else {
                return bad(format!("{k} must be an array of names"));
            };
            let mut out: Vec<String> = Vec::new();
            for x in a {
                let Some(x) = x.as_str().filter(|x| ok(x)) else {
                    return bad(format!("{k} holds a value it may not"));
                };
                if out.iter().any(|o| o == x) {
                    return bad(format!("{x} is listed twice in {k}"));
                }
                out.push(x.to_owned());
            }
            Ok(Some(out))
        };
    let npcs = names("npcs", &|x| crate::modules::pack_archive::is_pack_id(x))?.unwrap_or_default();
    if npcs.len() > 16 {
        return bad("npcs lists more than 16 packs");
    }
    let npc_access = names("npc_access", &|x| NPC_ACCESS.contains(&x))?
        .unwrap_or_else(|| vec!["spawn".to_owned()]);
    Ok(NpcFields {
        npc,
        npcs,
        npc_access,
    })
}

/// Reads and checks a manifest; its `api` against `host` (none: not
/// checked).
fn manifest(text: &str, host: Option<(u64, u64, u64)>) -> Result<Manifest, SettingsError> {
    let m: toml::Table = match text.parse() {
        Ok(m) => m,
        Err(e) => return bad(format!("not valid TOML: {}", e.message())),
    };
    let id = get_str(&m, "id", 1, 32, true)?;
    if !id
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return bad("id is lower-case letters, digits, - and _");
    }
    let name = get_str(&m, "name", 1, 64, true)?;
    let version = get_str(&m, "version", 1, 64, true)?;
    let api = get_str(&m, "api", 1, 64, true)?;
    if semver(&version).is_none() {
        return bad("version must be MAJOR.MINOR.PATCH");
    }
    let Some(a) = semver(&api) else {
        return bad("api must be MAJOR.MINOR.PATCH");
    };
    if let Some(h) = host
        && (a.0 != h.0 || (a.0, a.1) > (h.0, h.1))
    {
        return bad(format!(
            "api {api} is newer than this server's {}.{}.{}",
            h.0, h.1, h.2
        ));
    }
    let summary = get_str(&m, "summary", 0, 200, false)?;
    // pack ids, as the pack format has them
    let opt = |k: &str| -> Result<Option<String>, SettingsError> {
        match m.get(k) {
            None => Ok(None),
            Some(toml::Value::String(v))
                if (1..=64).contains(&v.len())
                    && v.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b)
                    }) =>
            {
                Ok(Some(v.clone()))
            }
            Some(_) => bad(format!(
                "{k} must be a pack id: lower-case letters, digits, '.', '_' or '-' (at most 64)"
            )),
        }
    };
    let (pack, hud) = (opt("pack")?, opt("hud")?);
    // unlike an unknown key, an unknown use is refused: the module would
    // run without something it needs
    let uses = match m.get("uses") {
        None => Vec::new(),
        Some(toml::Value::Array(a)) => {
            let mut out: Vec<String> = Vec::new();
            for u in a {
                let Some(u) = u.as_str() else {
                    return bad("uses must be an array of names");
                };
                if !USES.contains(&u) {
                    return bad(format!("unknown use {u:?}"));
                }
                if out.iter().any(|o| o == u) {
                    return bad(format!("{u} is listed twice in uses"));
                }
                out.push(u.to_owned());
            }
            out
        }
        Some(_) => return bad("uses must be an array of names"),
    };
    let list = match m.get("setting") {
        None => Vec::new(),
        Some(toml::Value::Array(a)) => a.clone(),
        Some(_) => return bad("setting must be an array of tables"),
    };
    if list.len() > MAX_SETTINGS {
        return bad(format!("more than {MAX_SETTINGS} settings"));
    }
    let mut settings = Vec::new();
    let mut seen = BTreeSet::new();
    for s in &list {
        let toml::Value::Table(t) = s else {
            return bad("each setting is a table");
        };
        let key = match t.get("key") {
            Some(toml::Value::String(k)) if valid_key(k) => k.clone(),
            _ => return bad("a setting key is 1 to 64 letters, digits or _"),
        };
        if !seen.insert(key.to_ascii_lowercase()) {
            return bad(format!("two settings are called {key}"));
        }
        let ty = match t.get("type") {
            Some(toml::Value::String(ty)) => ty.clone(),
            _ => return bad(format!("{key} has no type")),
        };
        let kind = kind(t, &ty).map_err(|e| match e {
            SettingsError::BadManifest(w) => SettingsError::BadManifest(format!("{key}: {w}")),
            e => e,
        })?;
        let advanced = match t.get("advanced") {
            None => false,
            Some(toml::Value::Boolean(b)) => *b,
            _ => return bad(format!("{key}: advanced must be true or false")),
        };
        settings.push(Setting {
            label: get_str(t, "label", 1, 64, true)?,
            help: get_str(t, "help", 0, 200, false)?,
            group: get_str(t, "group", 0, 32, false)?,
            default: t.get("default").cloned(),
            advanced,
            key,
            kind,
        });
    }
    // cross-checks: show_if, stops' paths, defaults
    for (s, raw) in settings.iter().zip(&list) {
        let t = raw.as_table().expect("checked above");
        if let Some(si) = t.get("show_if") {
            // another setting, and a value of its type
            let ok = si.as_table().is_some_and(|si| {
                let target = si
                    .get("key")
                    .and_then(toml::Value::as_str)
                    .filter(|k| *k != s.key)
                    .and_then(|k| settings.iter().find(|o| o.key == k));
                match (target, si.get("equals")) {
                    (Some(o), Some(eq)) if o.kind.map_bound() => toml_shape(&o.kind, eq).is_some(),
                    (Some(o), Some(eq)) => {
                        from_toml(&o.kind, eq, &BTreeSet::new(), &BTreeMap::new()).is_some()
                    }
                    _ => false,
                }
            });
            if !ok {
                return bad(format!(
                    "{}: show_if must name another setting and a value",
                    s.key
                ));
            }
        }
        if let Kind::Stops { path, .. } = &s.kind
            && !settings
                .iter()
                .any(|o| &o.key == path && matches!(o.kind, Kind::Path { .. }))
        {
            return bad(format!("{}: {path} is not a path setting", s.key));
        }
        match &s.default {
            None if !s.kind.map_bound() => return bad(format!("{} needs a default", s.key)),
            Some(d) if !default_ok(&s.kind, d) => {
                return bad(format!("{}: the default is not a valid value", s.key));
            }
            _ => {}
        }
    }
    // its NPC fields (0.10.0) are read apart ([`npc_fields`]), but a bad
    // one is a bad manifest
    npc_fields(text)?;
    Ok(Manifest {
        id,
        name,
        version,
        api,
        summary,
        pack,
        hud,
        settings,
        uses,
    })
}

/// Whether a default has its type's TOML form and is within the range keys.
/// Map-bound defaults are checked against the map when the module loads.
fn default_ok(kind: &Kind, d: &toml::Value) -> bool {
    if !kind.map_bound() {
        return from_toml(kind, d, &BTreeSet::new(), &BTreeMap::new()).is_some();
    }
    let Some(shape) = toml_shape(kind, d) else {
        return false;
    };
    let tile_ok = |p: &[i64; 2]| p.iter().all(|c| (0..=1023).contains(c));
    match (kind, &shape) {
        (Kind::Regions { min, max }, Shape::Names(n)) => (*min..=*max).contains(&n.len()),
        (Kind::Staged { min, max }, Shape::Stages(s)) => {
            (*min..=*max).contains(&s.len()) && s.iter().all(|x| (1..=8).contains(&x.len()))
        }
        (Kind::Point, Shape::Points(p)) => p.iter().all(tile_ok),
        (Kind::Path { min, max }, Shape::Points(p)) => {
            (*min..=*max).contains(&p.len()) && p.iter().all(tile_ok)
        }
        (Kind::Stops { min, max, .. }, Shape::Ints(v)) => {
            (*min..=*max).contains(&v.len())
                && v.iter().all(|e| *e >= 0)
                && v.windows(2).all(|w| w[0] < w[1])
        }
        (Kind::Region, Shape::Name(_)) => true,
        _ => false,
    }
}

/// A map-bound value before it is checked against the map.
#[derive(Debug)]
enum Shape {
    Name(String),
    Names(Vec<String>),
    Stages(Vec<Vec<String>>),
    Points(Vec<[i64; 2]>),
    Ints(Vec<i64>),
}

fn toml_shape(kind: &Kind, v: &toml::Value) -> Option<Shape> {
    let strs = |v: &toml::Value| -> Option<Vec<String>> {
        v.as_array()?
            .iter()
            .map(|e| e.as_str().map(str::to_owned))
            .collect()
    };
    let pt = |v: &toml::Value| -> Option<[i64; 2]> {
        match v.as_array()?.as_slice() {
            [toml::Value::Integer(x), toml::Value::Integer(y)] => Some([*x, *y]),
            _ => None,
        }
    };
    Some(match kind {
        Kind::Region => Shape::Name(v.as_str()?.to_owned()),
        Kind::Regions { .. } => Shape::Names(strs(v)?),
        Kind::Staged { .. } => {
            Shape::Stages(v.as_array()?.iter().map(strs).collect::<Option<_>>()?)
        }
        Kind::Point => Shape::Points(vec![pt(v)?]),
        Kind::Path { .. } => Shape::Points(v.as_array()?.iter().map(pt).collect::<Option<_>>()?),
        Kind::Stops { .. } => Shape::Ints(
            v.as_array()?
                .iter()
                .map(toml::Value::as_integer)
                .collect::<Option<_>>()?,
        ),
        _ => return None,
    })
}

fn num(n: impl Into<f64>) -> Value {
    Value::Number(n.into())
}

fn tile(p: [i64; 2]) -> Value {
    Value::Object(BTreeMap::from([
        ("x".to_owned(), num((16 * p[0] + 8) as f64)),
        ("y".to_owned(), num((16 * p[1] + 8) as f64)),
    ]))
}

fn names_value(n: &[String]) -> Value {
    Value::Array(n.iter().map(|x| Value::str(x)).collect())
}

/// Checks a map-bound shape against its range keys and the map.
fn bound(
    kind: &Kind,
    shape: Shape,
    regions: &BTreeSet<String>,
    paths: &BTreeMap<String, usize>,
) -> Option<Value> {
    let names_ok = |n: &[String], lo: usize, hi: usize| {
        (lo..=hi).contains(&n.len())
            && n.iter().collect::<BTreeSet<_>>().len() == n.len()
            && n.iter().all(|x| regions.contains(x))
    };
    let tile_ok = |p: &[i64; 2]| p.iter().all(|c| (0..=1023).contains(c));
    match (kind, shape) {
        (Kind::Region, Shape::Name(n)) => regions.contains(&n).then(|| Value::str(&n)),
        (Kind::Regions { min, max }, Shape::Names(n)) => {
            names_ok(&n, *min, *max).then(|| names_value(&n))
        }
        (Kind::Staged { min, max }, Shape::Stages(s)) => ((*min..=*max).contains(&s.len())
            && s.iter().all(|x| names_ok(x, 1, 8)))
        .then(|| Value::Array(s.iter().map(|x| names_value(x)).collect())),
        (Kind::Point, Shape::Points(p)) if p.len() == 1 => tile_ok(&p[0]).then(|| tile(p[0])),
        (Kind::Path { min, max }, Shape::Points(p)) => ((*min..=*max).contains(&p.len())
            && p.iter().all(tile_ok))
        .then(|| Value::Array(p.into_iter().map(tile).collect())),
        (Kind::Stops { path, min, max }, Shape::Ints(v)) => {
            let n = *paths.get(path)? as i64;
            ((*min..=*max).contains(&v.len())
                && v.iter().all(|e| (0..n).contains(e))
                && v.windows(2).all(|w| w[0] < w[1]))
            .then(|| Value::Array(v.into_iter().map(|e| num(e as f64)).collect()))
        }
        _ => None,
    }
}

fn from_toml(
    kind: &Kind,
    v: &toml::Value,
    regions: &BTreeSet<String>,
    paths: &BTreeMap<String, usize>,
) -> Option<Value> {
    match kind {
        Kind::Int { min, max } => {
            let i = v.as_integer()?;
            (*min..=*max).contains(&i).then(|| num(i as f64))
        }
        Kind::Number { min, max } => {
            let n = toml_num(v)?;
            (*min..=*max).contains(&n).then(|| num(n))
        }
        Kind::Bool => v.as_bool().map(Value::Bool),
        Kind::Choice(c) => {
            let s = v.as_str()?;
            c.iter().any(|x| x == s).then(|| Value::str(s))
        }
        Kind::Text { max } => {
            let s = v.as_str()?;
            (s.len() <= *max).then(|| Value::str(s))
        }
        Kind::Freq => {
            let i = v.as_integer()?;
            (0..=9999).contains(&i).then(|| num(i as f64))
        }
        k => bound(k, toml_shape(k, v)?, regions, paths),
    }
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn split(s: &str, sep: char) -> Vec<&str> {
    s.split(sep).map(|p| p.trim_matches(' ')).collect()
}

fn from_text(
    kind: &Kind,
    text: &str,
    regions: &BTreeSet<String>,
    paths: &BTreeMap<String, usize>,
) -> Option<Value> {
    let s = text.trim_matches(' ');
    let names = |x: &str| -> Option<Vec<String>> {
        let n = split(x, ',');
        n.iter()
            .all(|e| !e.is_empty())
            .then(|| n.iter().map(|e| (*e).to_owned()).collect())
    };
    let pt = |x: &str| -> Option<[i64; 2]> {
        match split(x, ',').as_slice() {
            [a, b] if digits(a) && digits(b) => Some([a.parse().ok()?, b.parse().ok()?]),
            _ => None,
        }
    };
    let shape = match kind {
        Kind::Int { min, max } => {
            let d = s.strip_prefix('-').unwrap_or(s);
            if !digits(d) {
                return None;
            }
            let i: i64 = s.parse().ok()?;
            return (*min..=*max).contains(&i).then(|| num(i as f64));
        }
        Kind::Number { min, max } => {
            let d = s.strip_prefix('-').unwrap_or(s);
            let ok = match d.split_once('.') {
                Some((a, b)) => digits(a) && digits(b),
                None => digits(d),
            };
            if !ok {
                return None;
            }
            let n: f64 = s.parse().ok()?;
            return (*min..=*max).contains(&n).then(|| num(n));
        }
        Kind::Bool => {
            return match s.to_ascii_lowercase().as_str() {
                "1" | "yes" | "true" | "on" => Some(Value::Bool(true)),
                "0" | "no" | "false" | "off" => Some(Value::Bool(false)),
                _ => None,
            };
        }
        Kind::Choice(c) => {
            return c
                .iter()
                .find(|x| x.to_lowercase() == s.to_lowercase())
                .map(|x| Value::str(x));
        }
        Kind::Text { max } => return (s.len() <= *max).then(|| Value::str(s)),
        Kind::Freq => {
            if !digits(s) {
                return None;
            }
            let i: i64 = s.parse().ok()?;
            return (i <= 9999).then(|| num(i as f64));
        }
        Kind::Region => (!s.is_empty()).then(|| Shape::Name(s.to_owned()))?,
        Kind::Regions { .. } => Shape::Names(names(s)?),
        Kind::Staged { .. } => Shape::Stages(
            split(s, ';')
                .into_iter()
                .map(names)
                .collect::<Option<_>>()?,
        ),
        Kind::Point => Shape::Points(vec![pt(s)?]),
        Kind::Path { .. } => {
            Shape::Points(split(s, ';').into_iter().map(pt).collect::<Option<_>>()?)
        }
        Kind::Stops { .. } => {
            if s.is_empty() {
                Shape::Ints(Vec::new())
            } else {
                let e = split(s, ',');
                if !e.iter().all(|x| digits(x)) {
                    return None;
                }
                Shape::Ints(e.iter().map(|x| x.parse().ok()).collect::<Option<_>>()?)
            }
        }
    };
    bound(kind, shape, regions, paths)
}

/// Reads the manifest's settings from `config` (the arena's section, keys
/// in any case) against the map's `regions`.
pub fn read(
    m: &Manifest,
    config: &BTreeMap<String, String>,
    regions: &BTreeSet<String>,
) -> Result<Read, SettingsError> {
    let by_lower: BTreeMap<String, &str> = m
        .settings
        .iter()
        .map(|s| (s.key.to_ascii_lowercase(), s.key.as_str()))
        .collect();
    let mut conf: BTreeMap<&str, &str> = BTreeMap::new();
    let mut unknown = Vec::new();
    // in bytewise order: a key spelled two ways is read by its first
    // spelling, and the others are unknown
    for (k, v) in config {
        match by_lower.get(&k.to_ascii_lowercase()) {
            Some(key) if !conf.contains_key(key) => {
                conf.insert(key, v);
            }
            _ => unknown.push(k.clone()),
        }
    }
    let mut out = Read::default();
    let mut paths = BTreeMap::new();
    let mut invalid = BTreeSet::new();
    // stops after the paths they name
    let order = m
        .settings
        .iter()
        .filter(|s| !matches!(s.kind, Kind::Stops { .. }))
        .chain(
            m.settings
                .iter()
                .filter(|s| matches!(s.kind, Kind::Stops { .. })),
        );
    for s in order {
        let mut v = None;
        if let Some(text) = conf.get(s.key.as_str()) {
            v = from_text(&s.kind, text, regions, &paths);
            if v.is_none() {
                invalid.insert(s.key.clone());
            }
        }
        if v.is_none() {
            v = s
                .default
                .as_ref()
                .and_then(|d| from_toml(&s.kind, d, regions, &paths));
        }
        let Some(v) = v else {
            return Err(SettingsError::Unbound(s.key.clone()));
        };
        if let (Kind::Path { .. }, Value::Array(a)) = (&s.kind, &v) {
            paths.insert(s.key.clone(), a.len());
        }
        out.values.insert(s.key.clone(), v);
    }
    out.warnings = m
        .settings
        .iter()
        .filter(|s| invalid.contains(&s.key))
        .map(|s| (s.key.clone(), "invalid"))
        .collect();
    unknown.sort();
    out.warnings
        .extend(unknown.into_iter().map(|k| (k, "unknown")));
    Ok(out)
}

/// The `parse_settings` operation: a manifest, the arena's section and the
/// map's region names in; values and warnings out.
pub fn parse_settings(
    manifest: &str,
    config: &BTreeMap<String, String>,
    regions: &BTreeSet<String>,
) -> Result<Read, SettingsError> {
    read(&parse_manifest(manifest)?, config, regions)
}
