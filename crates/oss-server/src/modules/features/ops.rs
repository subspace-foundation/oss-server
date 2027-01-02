//! The feature ops (zone-link Feature operations, without the link): check,
//! install, update, configure and remove a bundle, list what is installed,
//! and roll back an interrupted op at start.
//!
//! The bundle arrives already fetched: the zone link's `fetching` (sources,
//! the download) is the link's; the hash and the signature are checked
//! here. Each op runs the spec's stages in order and stops at the first
//! problem; an op that changes features writes one audit line, whatever its
//! result.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::arena::{ArenaId, ArenaStatus};
use crate::config::ConfigFile;
use crate::lua::host::{self, parse_modules};
use crate::lua::ledger::Access;
use crate::lua::settings;
use crate::modules::pack_archive::{self, hex, sha256};
use crate::modules::{arenaman, extension, look, packsettings};
use crate::zone::Zone;

use super::bundle::{self, CheckedBundle, Problem, Unmet, ZoneView};
use super::conf::{self, Stripped};
use super::graphics;
use super::sandbox::{self, SettingProblem};
use super::store::{
    self, AuditLine, Choice, Journal, LookChoice, MapChoice, Paths, Record, Records, Saved,
    SavedLive,
};
use super::{ModuleState, NativeCapabilities, StatusSource, Store};

/// How long `starting` waits for a module to report running: 10 seconds.
pub const START_WAIT_TICKS: u64 = 1000;
/// How often `starting` asks.
const POLL_TICKS: u64 = 10;
/// Most settings keys in a request.
const MAX_SETTINGS: usize = 128;
/// Longest settings value.
const MAX_VALUE: usize = 1024;

/// Who asked for an op: the zone-link binding and its player, or neither
/// for an op the zone ran itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Who {
    pub binding: Option<String>,
    pub player: Option<String>,
}

/// Where a feature runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// Every arena.
    Zone,
    /// These arenas.
    Arenas(Vec<String>),
}

/// A fetched bundle, with what the request said about it.
#[derive(Debug, Clone)]
pub struct Bundle {
    pub bytes: Vec<u8>,
    /// The request's SHA-256, hex.
    pub sha256: String,
    /// The signature file's text.
    pub signature: String,
}

/// `install_feature`.
#[derive(Debug, Clone)]
pub struct Install {
    pub id: String,
    pub version: String,
    pub bundle: Bundle,
    pub scope: Scope,
    pub settings: BTreeMap<String, String>,
    pub pack_required: bool,
}

/// `update_feature`. A `None` setting removes the key.
#[derive(Debug, Clone)]
pub struct Update {
    pub id: String,
    pub version: String,
    pub bundle: Bundle,
    pub settings: BTreeMap<String, Option<String>>,
}

/// `configure_feature`.
#[derive(Debug, Clone)]
pub struct Configure {
    pub id: String,
    /// `zone` or an arena name.
    pub target: String,
    pub settings: BTreeMap<String, Option<String>>,
    pub preview: bool,
}

/// `remove_feature`.
#[derive(Debug, Clone)]
pub struct Remove {
    pub id: String,
    pub delete_data: bool,
    pub confirm: Option<String>,
}

/// Told the name of each stage an install or update begins after
/// `fetching`: `checking`, `installing`, `starting`.
pub type StageHook = Arc<dyn Fn(&'static str) + Send + Sync>;

/// Sets (or, with `None`, clears) the hook told each stage of the next
/// install or update. The caller clears it when the op is done.
pub fn set_stage_hook(zone: &mut Zone, hook: Option<StageHook>) {
    if let Some(s) = zone.res.get_mut::<Store>() {
        s.stage = hook;
    }
}

fn stage(zone: &Zone, name: &'static str) {
    if let Some(h) = zone.res.get::<Store>().and_then(|s| s.stage.clone()) {
        h(name);
    }
}

/// A failed op: the spec's error object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpError {
    pub code: &'static str,
    pub message: String,
    /// The stage that failed, or `None` before the stages.
    pub stage: Option<&'static str>,
    /// Whether changes were made and rolled back.
    pub rolled_back: bool,
    /// The members only some errors have.
    pub detail: Box<Detail>,
}

/// An error object's members that only some errors have.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Detail {
    pub arena: Option<String>,
    pub check: Option<Problem>,
    pub unmet: Vec<Unmet>,
    pub settings: Vec<SettingProblem>,
    pub by: Vec<String>,
    /// For `limit_reached`: which limit.
    pub limit: Option<&'static str>,
    /// Feature graphics (zone-link 0.29.0): the slot an error is about
    /// (`unknown_slot`, `too_large`, `slot_clash`, a picture's fetch or
    /// check), and for `slot_clash` the object number or sheet both declare
    /// and the other feature's id.
    pub slot: Option<String>,
    pub object: Option<u16>,
    pub sheet: Option<String>,
    pub with: Option<String>,
}

impl OpError {
    fn new(code: &'static str, stage: Option<&'static str>, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            stage,
            rolled_back: false,
            detail: Box::default(),
        }
    }

    fn bad(message: impl Into<String>) -> Self {
        Self::new("bad_request", None, message)
    }

    fn internal(stage: Option<&'static str>, e: impl std::fmt::Display) -> Self {
        Self::new("internal", stage, format!("The zone failed: {e}"))
    }
}

impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// What a settings change did to one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub key: String,
    pub old: Option<String>,
    pub new: Option<String>,
}

/// The answer to an op, when it is done.
pub type Done<T> = Box<dyn FnOnce(&mut Zone, Result<T, OpError>) + Send>;

// ---- the zone ----------------------------------------------------------------

/// The store's paths in this zone.
pub fn paths(zone: &Zone) -> Paths {
    let root = zone
        .dir
        .as_ref()
        .map(|d| d.root().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let g = zone.cfg.global();
    let dir = |section: &str, default: &str| {
        let v = g
            .get(section, "Directory")
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or(default);
        root.join(v)
    };
    Paths {
        lua_dir: dir("Lua", "lua"),
        pack_dir: dir("Packs", crate::modules::extension::DEFAULT_PACK_DIR),
        root,
    }
}

/// The Foundation's feature-signing public key: the one the official
/// bundles on subspacefoundation.com are signed with, and the zone's
/// `[Features] Keys` when its config sets none (zone-link, Signatures and
/// keys).
pub const FOUNDATION_KEY: &str = "acdb59af9c06a1dff83ebb60cc0e84ea889315a8454078b15c985de3b0d80aad";

/// `[Features] OwnerLookText` (zone-link 0.18.0): whether owners may set
/// the `text` look settings that a bundle's `[owner]` names. `on` unless it
/// is `off`; any other value is `on`, and the zone says so in its log.
pub fn owner_look_text(zone: &Zone) -> bool {
    let Some(v) = zone.cfg.global().get("Features", "OwnerLookText") else {
        return true;
    };
    match v.trim().to_ascii_lowercase().as_str() {
        "on" => true,
        "off" => false,
        _ => {
            tracing::warn!(target: "features", value = v, "[Features] OwnerLookText is not on or off: treated as on");
            true
        }
    }
}

/// The trusted publisher keys, `[Features] Keys`: [`FOUNDATION_KEY`] when
/// the key is not set at all. A list replaces the default (name it too to
/// keep it), and `Keys =` with nothing trusts no one. Entries that are not
/// 64 hex digits are skipped (and logged).
pub fn trusted_keys(zone: &Zone) -> Vec<[u8; 32]> {
    let list = zone
        .cfg
        .global()
        .get("Features", "Keys")
        .unwrap_or(FOUNDATION_KEY);
    list.split(',')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .filter_map(|k| {
            let key = bundle::parse_key(k);
            if key.is_none() {
                tracing::warn!(target: "features", entry = k, "[Features] Keys: not a key; ignored");
            }
            key
        })
        .collect()
}

fn valid_arena(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// `bad_request` for an arena scope that names an arena by a name other
/// than the folder it reads its config from (`arena::basename`): `duel1`
/// reads `arenas/duel/`, `0` reads `arenas/(public)/`, and a name over 19
/// characters reads the folder of its first 19, less any trailing digits. A feature written
/// for such a name would land in a folder no arena reads; writing the base
/// name's folder instead would widen it to every arena sharing it.
/// `install_arena_feature` has its own rule, [`numbered_arena`], which lets
/// `0` through (oss-server#583).
fn own_config_folder(arena: &str) -> Result<(), OpError> {
    let base = crate::arena::basename(arena);
    if base == arena {
        return Ok(());
    }
    Err(OpError::bad(if base == crate::arena::PUBLIC_BASENAME {
        format!(
            "Arena {arena} is a public arena: public arenas read their config from arenas/{base}/, so they take features only with scope \"zone\"."
        )
    } else if arena.chars().count() > 19 {
        format!(
            "Arena {arena} reads its config from arenas/{base}/, because an arena's config folder is named by at most its first 19 characters: install to {base} instead."
        )
    } else {
        format!(
            "Arena {arena} reads its config from arenas/{base}/, as every arena named {base} with a number does: install to {base} instead."
        )
    }))
}

/// An arena that has its own config: `arenas/<name>/arena.conf`.
fn arena_conf(p: &Paths, name: &str) -> PathBuf {
    p.root.join("arenas").join(name).join("arena.conf")
}

/// The arena folders with an `arena.conf`, `(default)` included, by name.
fn conf_arenas(p: &Paths) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(p.root.join("arenas"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| arena_conf(p, n).is_file())
        .collect();
    out.sort();
    out
}

pub(crate) fn is_public(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit())
}

/// The running arenas whose `[Lua] Modules` names `module`.
fn running_with(zone: &Zone, module: &str) -> Vec<(ArenaId, String)> {
    let mut out: Vec<(ArenaId, String)> = zone
        .arenas
        .iter()
        .filter(|a| a.status == ArenaStatus::Running)
        .filter(|a| parse_modules(a.cfg.get("Lua", "Modules").unwrap_or("")).contains_key(module))
        .map(|a| (a.id, a.name.clone()))
        .collect();
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

/// The arenas a feature runs in, for checking: its arenas, or for scope
/// zone every arena with its own config and every running arena (or
/// `(default)` when there are none).
fn arenas_of(zone: &Zone, p: &Paths, scope: &Scope) -> Vec<String> {
    match scope {
        Scope::Arenas(a) => {
            let mut a = a.clone();
            a.sort();
            a
        }
        Scope::Zone => {
            // template folders ((default), (public)) are not arenas; the
            // public arenas they configure count once they run
            let mut set: BTreeSet<String> = conf_arenas(p)
                .into_iter()
                .filter(|n| !n.starts_with('('))
                .collect();
            set.extend(
                zone.arenas
                    .iter()
                    .filter(|a| a.status == ArenaStatus::Running)
                    .map(|a| a.name.clone()),
            );
            if set.is_empty() {
                set.insert("(default)".into());
            }
            set.into_iter().collect()
        }
    }
}

/// The zone as resolving sees it.
/// What zone-link's `zone_info` reports under the `features` scope: the
/// facts `checking` tests a bundle's `[requires]` against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    /// `major.minor.patch`.
    pub server_api: String,
    /// Native capability → version.
    pub capabilities: BTreeMap<String, u32>,
    /// Every module the zone runs, by id, with the feature that installed it.
    pub modules: BTreeMap<String, Option<String>>,
}

/// The zone's [`Facts`].
pub fn facts(zone: &Zone) -> Facts {
    let p = paths(zone);
    let records = store::read_records(&p).unwrap_or_default();
    let v = zone_view(zone, &p, &records);
    let [a, b, c] = v.server_api;
    Facts {
        server_api: format!("{a}.{b}.{c}"),
        capabilities: v.capabilities,
        modules: v.modules,
    }
}

/// The settings sections this server's own code reads, lower case, beside
/// the client settings' sections ([`crate::clientset::names`]) and the
/// zone's native modules' names. See [`server_section`].
const SERVER_SECTIONS: &[&str] = &[
    "admin",
    "anticheat",
    "arenas",
    "assistant",
    "ban",
    "banners",
    "billing",
    "bots",
    "brick",
    "chat",
    "config",
    "cost",
    "directory",
    "extensions",
    "features",
    "flag",
    "general",
    "grants",
    "grouppasswords",
    "hill",
    "hud",
    "items",
    "kill",
    "king",
    "lag",
    "latency",
    "listen",
    "lua",
    "matchmaking",
    "message",
    "misc",
    "modules",
    "nameeffects",
    "net",
    "notify",
    "npc",
    "opensec",
    "owner",
    "ownersettingtext",
    "packs",
    "packsettings",
    "periodic",
    "persist",
    "prize",
    "redirects",
    "rewards",
    "rpg",
    "security",
    "shipvisual",
    "skins",
    "soccer",
    "spawn",
    "spectator",
    "squad",
    "staff",
    "team",
    "turfreward",
    "turfstats",
    "users",
    "voicemenu",
    "webstatus",
    "zonelink",
];

/// Whether a module `id` (any case) names one of the server's own settings
/// sections: one its code reads (a list kept beside this), a client settings
/// section (a ship's, `Bullet`, `Flag`, `Soccer`, `PrizeWeight` and the
/// rest), or a native module's. A feature module may not take such an id:
/// the op that adds a module clears the module's section in each arena it
/// adds it to (zone-link 0.27.0, Applying), which would take out the
/// staff's own settings of the server, and the module would read them as
/// its own.
pub fn server_section(zone: &Zone, id: &str) -> bool {
    code_section(id) || zone.modules.is_loaded(&id.to_ascii_lowercase())
}

/// Whether `id` (any case) is a section the server's code reads or a client
/// settings section: [`server_section`] without the native modules.
fn code_section(id: &str) -> bool {
    use crate::clientset::names;
    let client = names::LONG_NAMES
        .iter()
        .chain(names::SHORT_NAMES.iter())
        .chain(names::BYTE_NAMES.iter())
        .chain(names::PRIZEWEIGHT_NAMES.iter())
        .filter_map(|n| n.split_once(':').map(|(s, _)| s))
        .chain(names::SHIP_NAMES.iter().copied());
    SERVER_SECTIONS.iter().any(|s| s.eq_ignore_ascii_case(id))
        || client.into_iter().any(|s| s.eq_ignore_ascii_case(id))
}

/// [`bundle::resolve`], with `module_taken` for a module id that names one
/// of the server's own settings sections ([`server_section`]), as for a
/// native module (feature-bundle, Module identity): `have` is none, no
/// feature holds it. Not for a module this feature's installed version
/// already runs: an update that keeps it adds it nowhere, so clears
/// nothing, and a feature installed before this check stays updatable.
fn resolve(
    zone: &Zone,
    f: &bundle::Feature,
    module_id: Option<&str>,
    module_api: Option<&str>,
    view: &ZoneView,
    scope: &str,
) -> Vec<Unmet> {
    let mut unmet = bundle::resolve(f, module_id, module_api, view, scope);
    if let Some(id) = module_id
        && server_section(zone, id)
        && view.modules.get(id) != Some(&Some(f.id.clone()))
        && !unmet.iter().any(|u| u.kind == "module_taken")
    {
        // in the spec's order: after the API checks, where module_taken is
        let at = unmet
            .iter()
            .take_while(|u| matches!(u.kind, "server_api" | "module_api"))
            .count();
        unmet.insert(
            at,
            Unmet {
                kind: "module_taken",
                name: Some(id.into()),
                need: f.id.clone(),
                have: None,
            },
        );
    }
    unmet
}

fn zone_view(zone: &Zone, p: &Paths, records: &Records) -> ZoneView {
    let (a, b, c) = settings::API;
    let api = zone
        .res
        .get::<super::ServerApi>()
        .map_or([a as u32, b as u32, c as u32], |s| s.0);
    let owner = |m: &str| {
        records
            .values()
            .find(|r| r.module.as_deref() == Some(m))
            .map(|r| r.id.clone())
    };
    let mut modules: BTreeSet<String> = BTreeSet::new();
    let src = zone.cfg.source();
    for n in conf_arenas(p) {
        if let Some(f) = ConfigFile::load(src, Some(&n), "arena.conf") {
            modules.extend(parse_modules(f.get("Lua", "Modules").unwrap_or("")).into_keys());
        }
    }
    for a in zone.arenas.iter() {
        modules.extend(parse_modules(a.cfg.get("Lua", "Modules").unwrap_or("")).into_keys());
    }
    for e in std::fs::read_dir(&p.lua_dir)
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with('.') && e.path().is_dir() {
            modules.insert(name);
        }
    }
    ZoneView {
        server_api: api,
        capabilities: zone
            .res
            .get::<NativeCapabilities>()
            .map(|c| c.0.clone())
            .unwrap_or_default(),
        features: records
            .values()
            .map(|r| (r.id.clone(), r.version.clone()))
            .collect(),
        modules: modules
            .into_iter()
            .map(|m| (m.clone(), owner(&m)))
            .collect(),
    }
}

/// `settings` with `over` on top, keys matched without regard to case.
fn merged(
    base: Option<&BTreeMap<String, String>>,
    over: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    let mut out = base.cloned().unwrap_or_default();
    for (k, v) in over.into_iter().flatten() {
        out.retain(|o, _| !o.eq_ignore_ascii_case(k));
        out.insert(k.clone(), v.clone());
    }
    out
}

/// Applies `changes` to `settings`: `None` removes the key.
fn apply_changes(
    settings: &mut BTreeMap<String, String>,
    changes: &BTreeMap<String, Option<String>>,
) {
    for (k, v) in changes {
        settings.retain(|o, _| !o.eq_ignore_ascii_case(k));
        if let Some(v) = v {
            settings.insert(k.clone(), v.clone());
        }
    }
}

/// A bundle's pack choices (feature-bundle 0.5.0): key as `[pack_settings]`
/// spells it → what it chooses from: its pack's layouts, or (0.7.0) a point
/// or path on the arena's map.
fn choices_of(b: &CheckedBundle) -> BTreeMap<String, Choice> {
    let ids: Vec<String> = b
        .pack
        .as_ref()
        .map(|p| {
            p.checked
                .manifest
                .layouts
                .iter()
                .map(|l| l.id.clone())
                .collect()
        })
        .unwrap_or_default();
    let mut out: BTreeMap<String, Choice> = b
        .feature
        .pack_settings
        .iter()
        .map(|(k, c)| (k.clone(), Choice::of(*c, &ids)))
        .collect();
    // zone-link 0.18.0: each look setting of the pack, as `look.<key>`
    if let Some(look) = look_of(b) {
        for (i, s) in look.settings.iter().enumerate() {
            out.insert(s.store_key(), Choice::Look(LookChoice::of(&look, i, s)));
        }
    }
    out
}

/// The look of a bundle's pack (pack-format 0.5.0), when it declares one.
pub fn look_of(b: &CheckedBundle) -> Option<crate::modules::look::Look> {
    let p = b.pack.as_ref()?;
    Some(crate::modules::look::of_archive(&p.archive)).filter(|l| l.is_declared())
}

fn is_choice(choices: &BTreeMap<String, Choice>, key: &str) -> bool {
    choices.keys().any(|k| k.eq_ignore_ascii_case(key))
}

/// `values` without the pack choices: what the module sees.
fn without_choices(
    choices: &BTreeMap<String, Choice>,
    values: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    values
        .iter()
        .filter(|(k, _)| !is_choice(choices, k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// An arena's pack choice values that are not one of the ids they choose
/// from, compared exactly (zone-link 0.9.0, Settings), or (0.15.0) not a
/// point or path within the entry's range: `invalid`, in byte order of the
/// keys.
fn choice_problems(
    choices: &BTreeMap<String, Choice>,
    arena: &str,
    values: &BTreeMap<String, String>,
) -> Vec<SettingProblem> {
    store::check_order(choices)
        .into_iter()
        .filter_map(|(k, c)| {
            let (_, v) = values.iter().find(|(vk, _)| vk.eq_ignore_ascii_case(k))?;
            c.canonical(v).is_none().then(|| SettingProblem {
                arena: Some(arena.to_string()),
                key: k.clone(),
                problem: "invalid",
            })
        })
        .collect()
}

/// The [Settings](zone-link) checks with pack choices: the module's schema
/// checks every other key, and each arena's pack choices follow its module
/// settings.
fn check_all(
    manifest: Option<&settings::Manifest>,
    choices: &BTreeMap<String, Choice>,
    requested: &BTreeSet<String>,
    per_arena: &BTreeMap<String, (BTreeMap<String, String>, BTreeSet<String>)>,
) -> Vec<SettingProblem> {
    let requested: BTreeSet<String> = requested
        .iter()
        .filter(|k| !is_choice(choices, k))
        .cloned()
        .collect();
    let module_view = per_arena
        .iter()
        .map(|(a, (v, r))| (a.clone(), (without_choices(choices, v), r.clone())))
        .collect();
    let found = sandbox::check_settings(manifest, &requested, &module_view);
    let mut out: Vec<SettingProblem> = found
        .iter()
        .filter(|p| p.arena.is_none())
        .cloned()
        .collect();
    for (a, (v, _)) in per_arena {
        out.extend(
            found
                .iter()
                .filter(|p| p.arena.as_deref() == Some(a.as_str()))
                .cloned(),
        );
        out.extend(choice_problems(choices, a, v));
    }
    out
}

fn check_setting_args<'a>(
    keys: impl Iterator<Item = (&'a String, Option<&'a String>)>,
) -> Result<(), OpError> {
    let mut seen = BTreeSet::new();
    let mut n = 0;
    for (k, v) in keys {
        n += 1;
        if !seen.insert(k.to_ascii_lowercase()) {
            return Err(OpError::bad(format!(
                "settings has \"{k}\" twice, in different case."
            )));
        }
        if let Some(v) = v {
            let fits = v.chars().count() <= MAX_VALUE
                && !v.chars().any(|c| c.is_control() || u32::from(c) > 0xFF);
            // a key no config line can hold is no schema's either: the
            // settings checks find it `unknown` (zone-link 0.9.0 has
            // `feature.layout` so)
            if !fits || !crate::config::reads_back("key", "x", v) {
                return Err(OpError::bad(format!(
                    "settings value for \"{k}\" cannot be written to the zone's config."
                )));
            }
        }
    }
    if n > MAX_SETTINGS {
        return Err(OpError::bad("settings has more than 128 keys."));
    }
    Ok(())
}

/// A setting key in an owner's `settings`: 1–64 of letters, digits and
/// `_`, or since zone-link 0.18.0 a look setting's, `look.` and 1–24 of
/// them (an undeclared one is the settings checks' `unknown`).
pub(crate) fn valid_key(k: &str) -> bool {
    let word = |k: &str, max: usize| {
        (1..=max).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    match bundle::look_key(k) {
        Some(rest) => word(rest, 24),
        None => word(k, 64),
    }
}

pub(crate) fn check_version(v: &str) -> Result<(), OpError> {
    if pack_archive::is_version(v) {
        Ok(())
    } else {
        Err(OpError::bad(format!(
            "version \"{v}\" is not a version like \"1.0.0\"."
        )))
    }
}

pub(crate) fn check_id(id: &str) -> Result<(), OpError> {
    if pack_archive::is_pack_id(id) {
        Ok(())
    } else {
        Err(OpError::bad(format!("id \"{id}\" is not a feature id.")))
    }
}

/// Refuses every op that changes features while the zone is blocked or
/// another op is applying.
fn may_change(zone: &Zone, p: &Paths) -> Result<(), OpError> {
    if store::is_blocked(p) {
        return Err(OpError::new(
            "blocked",
            None,
            "The zone is blocked after a failed rollback; its operator must repair it and clear the state on the server.",
        ));
    }
    match zone.res.get::<Store>() {
        None => return Err(OpError::internal(None, "the features module is not loaded")),
        Some(s) if s.pending.is_some() => {
            return Err(OpError::new(
                "busy",
                None,
                "Another feature op is still applying.",
            ));
        }
        Some(_) => {}
    }
    // a journal without an op applying is one a rollback could not finish:
    // a new op would write over it
    if p.journal().exists() {
        return Err(OpError::new(
            "blocked",
            None,
            "An earlier op was not rolled back in full; its operator must resolve it (?features unblock).",
        ));
    }
    Ok(())
}

fn records(p: &Paths, stage: Option<&'static str>) -> Result<Records, OpError> {
    store::read_records(p)
        .map_err(|e| OpError::internal(stage, format!("can't read the installed features: {e}")))
}

// ---- fetching and checking ---------------------------------------------------

fn check_bundle_args(id: &str, version: &str, b: &Bundle) -> Result<(), OpError> {
    check_id(id)?;
    check_version(version)?;
    if !(b.sha256.len() == 64
        && b.sha256
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)))
    {
        return Err(OpError::bad("sha256 must be 64 lower-case hex digits."));
    }
    if b.signature.len() > bundle::MAX_SIGNATURE {
        return Err(OpError::bad("signature is longer than 512 characters."));
    }
    Ok(())
}

/// `fetching`'s checks on bytes already fetched: the hash, then the
/// signature against `[Features] Keys`.
fn fetched(zone: &Zone, b: &Bundle) -> Result<[u8; 32], OpError> {
    const STAGE: Option<&str> = Some("fetching");
    let hash = sha256(&b.bytes);
    if hex(&hash) != b.sha256 {
        return Err(OpError::new(
            "hash_mismatch",
            STAGE,
            "The fetched archive's SHA-256 is not the request's.",
        ));
    }
    bundle::verify_signature(&hash, &b.signature, &trusted_keys(zone)).map_err(|p| {
        let mut e = OpError::new("signature_rejected", STAGE, p.message.clone());
        e.detail.check = Some(p);
        e
    })?;
    Ok(hash)
}

/// What `checking` found good.
struct Checked {
    bundle: CheckedBundle,
    /// The settings each target will have.
    settings: BTreeMap<String, BTreeMap<String, String>>,
}

/// Settings by target (`zone` or an arena), key → value.
type Targets = BTreeMap<String, BTreeMap<String, String>>;

/// Checking step 2.3 (zone-link 0.8.0, Owner pack ids): a feature's pack id
/// never starts with `owner.`, which owner packs keep for themselves
/// (`pack_conflict`).
fn owner_pack_clash(checked: &CheckedBundle) -> Result<(), OpError> {
    let Some(pack) = &checked.feature.pack else {
        return Ok(());
    };
    if pack
        .id
        .starts_with(crate::modules::zonelink::writes::OWNER_PACK_PREFIX)
    {
        return Err(OpError::new(
            "pack_conflict",
            Some("checking"),
            format!(
                "The pack id {} starts with owner., which only arenas' owner packs use.",
                pack.id
            ),
        ));
    }
    Ok(())
}

/// Checking step 2.3 (zone-link 0.17.0, one pack per id): the zone's own
/// configuration, its global `[Packs]` without the store's lines, doesn't
/// list the feature's pack id at another version (`pack_conflict`). A
/// session's pack list can't lose the zone-wide one, and clients run every
/// pack on it, so the feature's copy would run beside it. The same version
/// is the archive the zone already serves, and the feature uses it.
fn zone_pack_clash(zone: &Zone, checked: &CheckedBundle) -> Result<(), OpError> {
    let Some(pack) = &checked.feature.pack else {
        return Ok(());
    };
    let own = ConfigFile::load(&conf::Stripped(zone.cfg.source()), None, "global.conf");
    let Some(g) = own else {
        return Ok(());
    };
    for key in ["Required", "Optional"] {
        for entry in g.get("Packs", key).unwrap_or("").split(',') {
            let mut w = entry.split_whitespace();
            if let (Some(id), Some(v)) = (w.next(), w.next())
                && id == pack.id
                && v != pack.version
            {
                return Err(OpError::new(
                    "pack_conflict",
                    Some("checking"),
                    format!(
                        "The zone already offers {id} {v} to every player ([Packs] {key} in global.conf), and this feature ships {id} {}; players would get both. Take {id} off the zone's [Packs] {key}, or install the feature version that ships {id} {v}.",
                        pack.version
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// `checking`, steps 1–5. `targets` gives the settings each target will
/// have from the checked bundle (for an update, after migrating).
#[allow(clippy::too_many_arguments)]
fn checking(
    zone: &Zone,
    p: &Paths,
    b: &Bundle,
    id: &str,
    version: &str,
    scope: &Scope,
    records: &Records,
    requested: &BTreeSet<String>,
    targets: &dyn Fn(&CheckedBundle) -> Targets,
) -> Result<Checked, OpError> {
    const STAGE: Option<&str> = Some("checking");
    let checked = bundle::check_feature(&b.bytes).map_err(|p| {
        let mut e = OpError::new("invalid_bundle", STAGE, p.message.clone());
        e.detail.check = Some(p);
        e
    })?;
    let f = &checked.feature;
    if f.id != id || f.version != version {
        return Err(OpError::new(
            "bundle_mismatch",
            STAGE,
            format!("The bundle is {} {}, not {id} {version}.", f.id, f.version),
        ));
    }
    owner_pack_clash(&checked)?;
    zone_pack_clash(zone, &checked)?;
    // an NPC pack's hooks need the Lua host's NPC calls (oss-server#305),
    // which this zone does not have yet: refused, not installed half-working
    npc_hooks(&checked)?;
    let scope_name = match scope {
        Scope::Zone => "zone",
        Scope::Arenas(_) => "arena",
    };
    let module = checked.module.as_ref().map(|m| &m.manifest);
    let unmet = resolve(
        zone,
        f,
        module.map(|m| m.id.as_str()),
        module.map(|m| m.api.as_str()),
        &zone_view(zone, p, records),
        scope_name,
    );
    if !unmet.is_empty() {
        let mut e = OpError::new(
            "unmet",
            STAGE,
            "The bundle does not resolve against the zone.",
        );
        e.detail.unmet = unmet;
        return Err(e);
    }
    let settings = targets(&checked);
    let arenas = arenas_of(zone, p, scope);
    let values = |a: &str| merged(settings.get("zone"), settings.get(a));
    let owner = checked.feature.owner.as_ref();
    let per_arena: BTreeMap<String, (BTreeMap<String, String>, BTreeSet<String>)> = arenas
        .iter()
        .map(|a| {
            let regions = sandbox::arena_regions(zone, a).into_keys().collect();
            let view = match module {
                Some(m) => with_rects(m, owner, values(a), regions),
                None => (values(a), regions),
            };
            (a.clone(), view)
        })
        .collect();
    let choices = choices_of(&checked);
    let problems = check_all(module, &choices, requested, &per_arena);
    if !problems.is_empty() {
        let mut e = OpError::new(
            "bad_settings",
            STAGE,
            "The settings do not fit the module's schema.",
        );
        e.detail.settings = problems;
        return Err(e);
    }
    if checked.npc_pack.is_some() {
        let record = match records.get(id) {
            Some(r) => {
                let mut r = r.clone();
                r.version = version.to_owned();
                r.npcs = true;
                r
            }
            None => new_record(
                &Checked {
                    bundle: checked.clone(),
                    settings: BTreeMap::new(),
                },
                scope,
                false,
            ),
        };
        npc_pack_clash(zone, p, &checked, records, record, &arenas)?;
    }
    if let Some(m) = &checked.module {
        let extra = zone
            .res
            .get::<super::LoadCheckSource>()
            .map(|s| s.0.clone());
        let sha = hex(&sha256(&b.bytes));
        for a in &arenas {
            let failed = match extra.as_ref().and_then(|c| c.check(zone, &sha, a)) {
                Some(why) => Err(why),
                None => sandbox::throwaway(
                    m,
                    a,
                    &without_choices(&choices, &values(a)),
                    sandbox::arena_regions(zone, a),
                ),
            };
            if let Err(why) = failed {
                let mut e = OpError::new(
                    "load_failed",
                    STAGE,
                    format!("The module failed in a throwaway host for arena {a}: {why}"),
                );
                e.detail.arena = Some(a.clone());
                return Err(e);
            }
        }
    }
    Ok(Checked {
        bundle: checked,
        settings,
    })
}

fn install_targets(
    scope: &Scope,
    settings: &BTreeMap<String, String>,
) -> BTreeMap<String, BTreeMap<String, String>> {
    // every target, with no keys when none are set (list_features shows
    // each target the feature runs in)
    match scope {
        Scope::Zone => BTreeMap::from([("zone".to_string(), settings.clone())]),
        Scope::Arenas(a) => a.iter().map(|n| (n.clone(), settings.clone())).collect(),
    }
}

fn check_install_args(
    zone: &Zone,
    p: &Paths,
    req: &Install,
    records: &Records,
) -> Result<(), OpError> {
    check_bundle_args(&req.id, &req.version, &req.bundle)?;
    check_setting_args(req.settings.iter().map(|(k, v)| (k, Some(v))))?;
    if records.contains_key(&req.id) {
        return Err(OpError::new(
            "already_installed",
            None,
            format!("{} is already installed; use update_feature.", req.id),
        ));
    }
    match &req.scope {
        Scope::Zone if req.pack_required => {
            Err(OpError::bad("pack_required is only for scope \"arena\"."))
        }
        Scope::Zone => Ok(()),
        Scope::Arenas(list) => {
            let unique: BTreeSet<&String> = list.iter().collect();
            if list.is_empty()
                || list.len() > 64
                || unique.len() != list.len()
                || !list.iter().all(|a| valid_arena(a))
            {
                return Err(OpError::bad(
                    "arenas must be 1 to 64 arena names, none repeated.",
                ));
            }
            for a in list {
                own_config_folder(a)?;
            }
            if let Some(a) = list
                .iter()
                .find(|a| !arena_conf(p, a).is_file() && zone.arenas.find(a).is_none())
            {
                return Err(OpError::new(
                    "not_found",
                    None,
                    format!("There is no arena {a}."),
                ));
            }
            if let Some(a) = list.iter().find(|a| !arena_conf(p, a).is_file()) {
                return Err(OpError::bad(format!(
                    "Arena {a} has no config of its own (arenas/{a}/arena.conf) for the feature's lines."
                )));
            }
            if req.pack_required && list.iter().any(|a| is_public(a)) {
                return Err(OpError::bad("A public arena never requires a pack."));
            }
            Ok(())
        }
    }
}

/// `check_feature`: the `fetching` and `checking` stages of an install,
/// changing nothing.
pub fn check(zone: &Zone, req: &Install) -> Result<(), OpError> {
    let p = paths(zone);
    let records = records(&p, None)?;
    check_install_args(zone, &p, req, &records)?;
    fetched(zone, &req.bundle)?;
    let requested = req.settings.keys().cloned().collect();
    checking(
        zone,
        &p,
        &req.bundle,
        &req.id,
        &req.version,
        &req.scope,
        &records,
        &requested,
        &|_| install_targets(&req.scope, &req.settings),
    )?;
    Ok(())
}

fn new_record(c: &Checked, scope: &Scope, pack_required: bool) -> Record {
    let f = &c.bundle.feature;
    Record {
        id: f.id.clone(),
        version: f.version.clone(),
        sha256: hex(&c.bundle.archive_sha256),
        name: f.name.clone(),
        module: c.bundle.module.as_ref().map(|m| m.manifest.id.clone()),
        pack: f.pack.as_ref().map(|p| store::PackRecord {
            id: p.id.clone(),
            version: p.version.clone(),
            sha256: p.sha256.clone(),
            required: pack_required,
            vouches: bundle::pack_signature(&c.bundle).signature.is_some(),
        }),
        scope: match scope {
            Scope::Zone => "zone".into(),
            Scope::Arenas(_) => "arena".into(),
        },
        arenas: match scope {
            Scope::Zone => Vec::new(),
            Scope::Arenas(a) => {
                let mut a = a.clone();
                a.sort();
                a
            }
        },
        requires_features: f.requires.features.clone(),
        uses: (&f.uses).into(),
        settings: c.settings.clone(),
        owner_arenas: Vec::new(),
        owner_order: BTreeMap::new(),
        pack_choices: choices_of(&c.bundle),
        look: look_of(&c.bundle).and_then(|l| serde_json::to_value(l).ok()),
        npcs: c.bundle.npc_pack.as_ref().is_some_and(|n| !n.hooks),
        graphics_slots: Some(f.graphics_slots.clone()),
        graphics: BTreeMap::new(),
    }
}

/// For a data-only NPC pack: whether some arena it reaches could not build
/// its world from its NPC packs with this one in them (in place of an
/// earlier version of it), as `[Npc] Packs` would list them. Two packs with
/// the same file (`server/places.toml`, `server/spawners.toml`, an NPC
/// file, ...), or together past the limits, or that the arena's map or
/// settings do not fit, are refused here with nothing changed: once
/// installed, the arena's world would not build, and it would lose its
/// NPCs and live quests.
///
/// The check reads each arena's config as the store would write it with
/// `record` installed among `records`: its `[Npc] Packs` in the order the
/// world reads them, with the zone-wide features' folders the store adds.
fn npc_pack_clash(
    zone: &Zone,
    p: &Paths,
    checked: &CheckedBundle,
    records: &Records,
    record: Record,
    arenas: &[String],
) -> Result<(), OpError> {
    let f = &checked.feature;
    let dir = format!("features/{}/{}", f.id, f.version);
    // an arena builds from its base name's folder ("0" from (public),
    // "duel2" from duel); a zone-wide pack reaches the public arenas
    // whether or not one runs, and whether or not (public) has a folder:
    // without one, loading it falls back to (default) as a public arena's
    // config does (oss-server#584)
    let mut folders: BTreeSet<String> = arenas.iter().map(|a| crate::arena::basename(a)).collect();
    if record.scope == "zone" {
        folders.insert(crate::arena::PUBLIC_BASENAME.to_owned());
    }
    let mut after = records.clone();
    after.insert(record.id.clone(), record);
    let written = render(zone, p, &after, &Edits::new(), None).map_err(|e| {
        OpError::new(
            "load_failed",
            Some("checking"),
            format!("The zone's config could not be read to check the NPC pack: {e}"),
        )
    })?;
    let src = Rendered {
        inner: zone.cfg.source(),
        root: &p.root,
        files: written.into_iter().collect(),
    };
    let files: BTreeMap<String, String> = checked
        .files
        .iter()
        .filter(|(k, _)| k.starts_with("server/"))
        .filter_map(|(k, v)| String::from_utf8(v.clone()).ok().map(|t| (k.clone(), t)))
        .collect();
    for a in &folders {
        let cfg = ConfigFile::load(&src, Some(a), "arena.conf").unwrap_or_default();
        if let Err(problems) =
            crate::modules::npc::world::check_packs(zone, a, &cfg, (&dir, &files))
        {
            let mut e = OpError::new(
                "load_failed",
                Some("checking"),
                format!(
                    "The NPC pack cannot run in arena {a} beside its other NPC packs: {}",
                    problems.join("; ")
                ),
            );
            e.detail.arena = Some(a.clone());
            return Err(e);
        }
    }
    Ok(())
}

/// The zone's config files as [`render`] would write them, over the rest:
/// a file it would write is found and read from what it would write, one it
/// would remove is neither, and any other comes from `inner`.
struct Rendered<'a> {
    inner: &'a dyn crate::config::ConfSource,
    root: &'a Path,
    files: BTreeMap<PathBuf, Option<Vec<u8>>>,
}

impl crate::config::ConfSource for Rendered<'_> {
    fn find(&self, search_path: &str, repls: &[(char, &str)]) -> Option<PathBuf> {
        // each place on the path in turn, so a file the install would
        // create (`arenas/(default)/arena.conf` for the first zone-wide
        // pack) is found where `inner` would find a later one or none
        search_path.split(':').find_map(|place| {
            let rel = crate::config::search::expand_template(place, repls)?;
            let full = self.root.join(&rel);
            match self.files.get(&full) {
                Some(Some(_)) => Some(full),
                Some(None) => None,
                None => self.inner.find(place, repls),
            }
        })
    }

    fn read(&self, path: &Path) -> Option<Vec<u8>> {
        match self.files.get(&self.root.join(path)) {
            Some(written) => written.clone(),
            None => self.inner.read(path),
        }
    }
}

/// An NPC pack's hooks need the Lua host's NPC calls (oss-server#305),
/// which this zone does not have yet: refused, not installed half-working.
fn npc_hooks(checked: &CheckedBundle) -> Result<(), OpError> {
    if checked.npc_pack.as_ref().is_some_and(|n| n.hooks) {
        return Err(OpError::new(
            "load_failed",
            Some("checking"),
            "This NPC pack has hooks (a module with npc = true), and this zone's Lua host cannot run NPC hooks yet. Only data-only NPC packs install here for now.",
        ));
    }
    Ok(())
}

/// A mode bundle's `arena/` map and level files (feature-bundle 0.9.0,
/// "Mode bundles"), which are not written into arenas yet (oss-server#305).
fn unwritten_arena_files(b: &CheckedBundle) -> Vec<String> {
    b.files
        .keys()
        .filter(|f| f.starts_with("arena/"))
        .cloned()
        .collect()
}

/// Once an install or update of `id` is done: says in the log that its
/// `arena/` files were not written, so an operator knows the mode runs
/// without them.
fn warn_unwritten(id: &str, files: &[String]) {
    if !files.is_empty() {
        tracing::warn!(
            target: "features",
            id,
            files = ?files,
            "the bundle's arena/ files are not written into its arenas: this zone does not write a mode's map and level files yet"
        );
    }
}

fn scope_of(r: &Record) -> Scope {
    if r.scope == "zone" {
        Scope::Zone
    } else {
        Scope::Arenas(r.arenas.clone())
    }
}

// ---- ops -------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn audit(
    p: &Paths,
    who: &Who,
    op: &str,
    id: &str,
    from: Option<&str>,
    to: Option<&str>,
    sha: Option<&str>,
    result: &str,
) {
    let line = AuditLine {
        time: store::now_secs(),
        binding: who.binding.clone(),
        player: who.player.clone(),
        op: op.into(),
        id: id.into(),
        from: from.map(str::to_string),
        to: to.map(str::to_string),
        sha256: sha.map(str::to_string),
        result: result.into(),
    };
    if let Err(e) = store::audit(p, &line) {
        tracing::error!(target: "features", "can't write the audit log: {e}");
    }
}

/// Answers a failure before the transaction, auditing it if it came in a
/// stage: an op refused before the stages did not pass zone-link's
/// Authorizing a request, and the audit log keeps only those that did.
#[allow(clippy::too_many_arguments)]
fn refuse<T>(
    zone: &mut Zone,
    p: &Paths,
    who: &Who,
    op: &str,
    id: &str,
    from: Option<&str>,
    to: Option<&str>,
    sha: Option<&str>,
    e: OpError,
    done: Done<T>,
) {
    if e.stage.is_some() {
        audit(p, who, op, id, from, to, sha, e.code);
    }
    done(zone, Err(e));
}

/// `install_feature`.
pub fn install(zone: &mut Zone, who: Who, req: Install, done: Done<Record>) {
    let p = paths(zone);
    let sha = Some(req.bundle.sha256.as_str());
    let result = (|| {
        may_change(zone, &p)?;
        let records = records(&p, None)?;
        check_install_args(zone, &p, &req, &records)?;
        fetched(zone, &req.bundle)?;
        stage(zone, "checking");
        let requested = req.settings.keys().cloned().collect();
        let c = checking(
            zone,
            &p,
            &req.bundle,
            &req.id,
            &req.version,
            &req.scope,
            &records,
            &requested,
            &|_| install_targets(&req.scope, &req.settings),
        )?;
        // zone-link 0.45.0: after the other checks
        let mut after = records.clone();
        let r = new_record(&c, &req.scope, req.pack_required);
        after.insert(r.id.clone(), r);
        gfx_too_large(
            zone,
            &p,
            &after,
            &records,
            Some("checking"),
            Some(&c.bundle),
        )?;
        Ok((records, c))
    })();
    let (mut records, c) = match result {
        Ok(v) => v,
        Err(e) => {
            return refuse(
                zone,
                &p,
                &who,
                "install_feature",
                &req.id,
                None,
                Some(&req.version),
                sha,
                e,
                done,
            );
        }
    };
    let record = new_record(&c, &req.scope, req.pack_required);
    let unwritten = unwritten_arena_files(&c.bundle);
    let sig_problem = bundle::pack_signature(&c.bundle).problem;
    let old = records.clone();
    records.insert(record.id.clone(), record.clone());
    let plan = plan_for(&p, &c.bundle, &record, &old, records, Vec::new());
    let tx = Tx {
        op: "install_feature",
        who,
        id: record.id.clone(),
        from: None,
        to: Some(record.version.clone()),
        sha256: Some(record.sha256.clone()),
        looks: Vec::new(),
        cleared: Vec::new(),
    };
    let r2 = record.clone();
    apply(
        zone,
        p,
        tx,
        plan,
        Box::new(move |z, r| {
            if r.is_ok() {
                warn_unwritten(&r2.id, &unwritten);
                warn_pack_signature(&r2.id, sig_problem);
            }
            done(z, r.map(|()| r2))
        }),
    );
}

/// `update_feature`'s checks on its arguments and the installed feature.
/// Sets `from` to the installed version once it is known.
fn update_args(
    req: &Update,
    records: &Records,
    from: &mut Option<String>,
) -> Result<Record, OpError> {
    check_bundle_args(&req.id, &req.version, &req.bundle)?;
    check_setting_args(req.settings.iter().map(|(k, v)| (k, v.as_ref())))?;
    let Some(installed) = records.get(&req.id).cloned() else {
        return Err(OpError::new(
            "not_installed",
            None,
            format!("{} is not installed.", req.id),
        ));
    };
    *from = Some(installed.version.clone());
    // an install from before arena scopes named config folders; owner
    // arenas (`install_arena_feature`) are named as the spec has them
    for a in installed
        .arenas
        .iter()
        .filter(|a| !installed.owner_arenas.contains(a))
    {
        own_config_folder(a)?;
    }
    let newer = bundle::version_parts(&req.version) > bundle::version_parts(&installed.version);
    if !newer {
        return Err(OpError::new(
            "not_newer",
            None,
            format!(
                "{} is not newer than the installed {}.",
                req.version, installed.version
            ),
        ));
    }
    Ok(installed)
}

/// The checks an install (`changes`) or `check_feature` makes before
/// `fetching`, for a caller that fetches the bundle itself: `req.bundle`'s
/// bytes are not looked at. Nothing is audited.
pub fn admit_install(zone: &Zone, req: &Install, changes: bool) -> Result<(), OpError> {
    let p = paths(zone);
    if changes {
        may_change(zone, &p)?;
    }
    let records = records(&p, None)?;
    check_install_args(zone, &p, req, &records)
}

/// The checks an update makes before `fetching`, as [`admit_install`].
/// Gives the installed version.
pub fn admit_update(zone: &Zone, req: &Update) -> Result<String, OpError> {
    let p = paths(zone);
    may_change(zone, &p)?;
    let records = records(&p, None)?;
    let mut from = None;
    update_args(req, &records, &mut from).map(|r| r.version)
}

/// Audits an install or update that failed in `fetching` before the store
/// saw the bundle (`source_denied`, `fetch_failed`).
#[allow(clippy::too_many_arguments)]
pub fn audit_fetch_failure(
    zone: &Zone,
    who: &Who,
    op: &str,
    id: &str,
    from: Option<&str>,
    to: &str,
    sha: &str,
    code: &str,
) {
    audit(&paths(zone), who, op, id, from, Some(to), Some(sha), code);
}

/// `update_feature`. The result has the new record and, per target, what
/// migrating did.
pub fn update(
    zone: &mut Zone,
    who: Who,
    req: Update,
    done: Done<(Record, BTreeMap<String, bundle::Migrated>)>,
) {
    let p = paths(zone);
    let sha = Some(req.bundle.sha256.as_str());
    let mut from = None;
    let result = (|| {
        may_change(zone, &p)?;
        let records = records(&p, None)?;
        let installed = update_args(&req, &records, &mut from)?;
        fetched(zone, &req.bundle)?;
        stage(zone, "checking");
        let scope = scope_of(&installed);
        let mut requested: BTreeSet<String> = req.settings.keys().cloned().collect();
        let migrated = std::cell::RefCell::new(BTreeMap::new());
        let notes: std::cell::RefCell<Vec<(String, String)>> = Default::default();
        let c = checking(
            zone,
            &p,
            &req.bundle,
            &req.id,
            &req.version,
            &scope,
            &records,
            &BTreeSet::new(),
            &|b| {
                let mut out = BTreeMap::new();
                let mut targets: BTreeSet<String> = installed.settings.keys().cloned().collect();
                if !req.settings.is_empty() {
                    match &scope {
                        Scope::Zone => {
                            targets.insert("zone".into());
                        }
                        Scope::Arenas(a) => targets.extend(a.iter().cloned()),
                    }
                }
                let choices = choices_of(b);
                let pack = b.pack.as_ref().map(|p| {
                    (
                        p.checked.manifest.pack_id.clone(),
                        p.checked.manifest.version.clone(),
                    )
                });
                for t in targets {
                    let before = installed.settings.get(&t).cloned().unwrap_or_default();
                    let mut m = bundle::migrate(&b.feature, &installed.version, &before);
                    // zone-link 0.9.0: a layout the new pack lacks falls
                    // back to its default; 0.15.0: a point or path whose
                    // type changed, or that no longer fits, to the pack's own
                    for (k, c) in store::check_order(&choices) {
                        let Some((sk, v)) = m
                            .settings
                            .iter()
                            .find(|(sk, _)| sk.eq_ignore_ascii_case(k))
                            .map(|(sk, v)| (sk.clone(), v.clone()))
                        else {
                            continue;
                        };
                        let was = installed
                            .pack_choice(k)
                            .map(|(_, o)| o.kind().map(|w| w.kind()));
                        let map = matches!(c, Choice::Map(_));
                        let same_type = !map || was.is_none_or(|w| w == c.kind().map(|w| w.kind()));
                        if same_type && c.canonical(&v).is_some() {
                            continue;
                        }
                        m.settings.remove(&sk);
                        m.dropped.push(sk.clone());
                        let (pid, pver) = pack.clone().unwrap_or_default();
                        let mut covered = if t == "zone" {
                            arenas_of(zone, &p, &Scope::Zone)
                        } else {
                            vec![t.clone()]
                        };
                        covered.sort();
                        for a in covered {
                            let note = if matches!(c, Choice::Look(_)) {
                                format!(
                                    "{sk} \"{v}\" does not fit {pid} {pver}; using the zone's or the default."
                                )
                            } else if map {
                                format!(
                                    "{sk} \"{v}\" does not fit {pid} {pver}; using the pack's own."
                                )
                            } else {
                                format!("layout \"{v}\" is not in {pid} {pver}; using the default.")
                            };
                            notes.borrow_mut().push((a, note));
                        }
                    }
                    // zone-link 0.18.0: a look setting the new pack no
                    // longer declares is dropped too, as a value it doesn't
                    // read
                    let gone: Vec<(String, String)> = m
                        .settings
                        .iter()
                        .filter(|(sk, _)| {
                            bundle::look_key(sk).is_some()
                                && !choices.keys().any(|k| k.eq_ignore_ascii_case(sk))
                        })
                        .map(|(sk, v)| (sk.clone(), v.clone()))
                        .collect();
                    for (sk, v) in gone {
                        m.settings.remove(&sk);
                        m.dropped.push(sk.clone());
                        let (pid, pver) = pack.clone().unwrap_or_default();
                        let mut covered = if t == "zone" {
                            arenas_of(zone, &p, &Scope::Zone)
                        } else {
                            vec![t.clone()]
                        };
                        covered.sort();
                        for a in covered {
                            notes.borrow_mut().push((
                                a,
                                format!(
                                    "{sk} \"{v}\" does not fit {pid} {pver}; using the zone's or the default."
                                ),
                            ));
                        }
                    }
                    let mut s = m.settings.clone();
                    apply_changes(&mut s, &req.settings);
                    migrated.borrow_mut().insert(t.clone(), m);
                    out.insert(t, s);
                }
                out
            },
        )?;
        // unknown keys: the request's and what migrating kept
        requested.extend(c.settings.values().flat_map(|s| s.keys().cloned()));
        let declared: BTreeSet<String> = c
            .bundle
            .module
            .as_ref()
            .map(|m| {
                m.manifest
                    .settings
                    .iter()
                    .map(|s| s.key.to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        let declared: BTreeSet<String> = declared
            .into_iter()
            .chain(
                choices_of(&c.bundle)
                    .into_keys()
                    .map(|k| k.to_ascii_lowercase()),
            )
            .collect();
        let unknown: Vec<SettingProblem> = requested
            .iter()
            .filter(|k| !declared.contains(&k.to_ascii_lowercase()))
            .map(|k| SettingProblem {
                arena: None,
                key: k.clone(),
                problem: "unknown",
            })
            .collect();
        if !unknown.is_empty() {
            let mut e = OpError::new(
                "bad_settings",
                Some("checking"),
                "The settings do not fit the module's schema.",
            );
            e.detail.settings = unknown;
            return Err(e);
        }
        // zone-link 0.45.0: the graphics files with the picks it keeps
        let record = updated_record(&p, &c, &installed);
        let mut after = records.clone();
        after.insert(record.id.clone(), record.clone());
        gfx_too_large(
            zone,
            &p,
            &after,
            &records,
            Some("checking"),
            Some(&c.bundle),
        )?;
        Ok((
            records,
            installed,
            c,
            record,
            migrated.into_inner(),
            notes.into_inner(),
        ))
    })();
    let (mut records, installed, c, record, migrated, notes) = match result {
        Ok(v) => v,
        Err(e) => {
            return refuse(
                zone,
                &p,
                &who,
                "update_feature",
                &req.id,
                from.as_deref(),
                Some(&req.version),
                sha,
                e,
                done,
            );
        }
    };
    let unwritten = unwritten_arena_files(&c.bundle);
    let sig_problem = bundle::pack_signature(&c.bundle).problem;
    let old = records.clone();
    records.insert(record.id.clone(), record.clone());
    // the old version's folder goes only once the new one runs
    let keep = vec![p.unpacked(&installed.id, &installed.version)];
    let plan = plan_for(&p, &c.bundle, &record, &old, records, keep);
    let tx = Tx {
        op: "update_feature",
        who,
        id: record.id.clone(),
        from: Some(installed.version.clone()),
        to: Some(record.version.clone()),
        sha256: Some(record.sha256.clone()),
        looks: Vec::new(),
        cleared: Vec::new(),
    };
    let r2 = record.clone();
    apply(
        zone,
        p,
        tx,
        plan,
        Box::new(move |z, r| {
            if r.is_ok() {
                for (arena, text) in notes {
                    super::note(z, &r2.id, &arena, "warn", text);
                }
                warn_unwritten(&r2.id, &unwritten);
                warn_pack_signature(&r2.id, sig_problem);
            }
            done(z, r.map(|()| (r2, migrated)))
        }),
    );
}

/// The record `update_feature` installs: the new version's, keeping the
/// installed feature's owner arenas and their order, and in each arena the
/// picks for a slot of the same id and kind in the new version that their
/// picture still fits (zone-link 0.29.0); the others are dropped.
fn updated_record(p: &Paths, c: &Checked, installed: &Record) -> Record {
    let mut record = new_record(
        c,
        &scope_of(installed),
        installed.pack.as_ref().is_some_and(|p| p.required),
    );
    // owner arenas stay owner arenas, their pack Optional (zone-link 0.5.0)
    record.owner_arenas = installed.owner_arenas.clone();
    record.owner_order = installed.owner_order.clone();
    let old_slots = slots_of(p, installed);
    let new_slots = &c.bundle.feature.graphics_slots;
    let fits = |slot: &bundle::GraphicsSlot, pick: &graphics::Pick| {
        std::fs::read(graphics::picture_path(&p.pictures(), pick))
            .is_ok_and(|data| graphics::check_pick(slot, pick.kind, &data).is_ok())
    };
    record.graphics = installed
        .graphics
        .iter()
        .map(|(arena, picks)| {
            (
                arena.clone(),
                graphics::kept(new_slots, picks, &old_slots, fits),
            )
        })
        .filter(|(_, picks)| !picks.is_empty())
        .collect();
    record
}

/// The next `owner_order` in `arena`: one past the last feature installed
/// there.
fn next_order(records: &Records, arena: &str) -> u64 {
    1 + records
        .values()
        .filter_map(|r| r.owner_order.get(arena))
        .max()
        .copied()
        .unwrap_or(0)
}

/// The other features running in `arena` than `id`, each with its graphics
/// slots.
fn others_in(
    p: &Paths,
    records: &Records,
    arena: &str,
    id: &str,
) -> Vec<(String, Vec<bundle::GraphicsSlot>)> {
    running_in(records, arena)
        .into_iter()
        .filter(|r| r.id != id)
        .map(|r| (r.id.clone(), slots_of(p, r)))
        .collect()
}

fn as_running(others: &[(String, Vec<bundle::GraphicsSlot>)]) -> Vec<graphics::Running<'_>> {
    others
        .iter()
        .map(|(id, slots)| graphics::Running { id, slots })
        .collect()
}

/// `slot_clash` (zone-link 0.29.0), with what both features declare.
fn clash_error(c: graphics::Clash, stage: Option<&'static str>) -> OpError {
    let what = match &c.what {
        graphics::Clashing::Object(n) => format!("object {n}"),
        graphics::Clashing::Sheet(s) => format!("sheet {s}"),
    };
    let mut e = OpError::new(
        "slot_clash",
        stage,
        format!(
            "Slot {} declares {what}, as {} running in the arena does.",
            c.slot, c.with
        ),
    );
    match c.what {
        graphics::Clashing::Object(n) => e.detail.object = Some(n),
        graphics::Clashing::Sheet(s) => e.detail.sheet = Some(s),
    }
    e.detail.slot = Some(c.slot);
    e.detail.with = Some(c.with);
    e
}

/// `name_taken` for feature `id`'s graphics file in `arena`: an older owner
/// file of its name there, or (0.47.0, when `entry` says to look) another
/// feature running there with slots whose graphics file has the same entry
/// name.
fn gfx_name_taken(
    zone: &Zone,
    id: &str,
    arena: &str,
    others: &[graphics::Running<'_>],
    entry: bool,
    stage: Option<&'static str>,
) -> Result<(), OpError> {
    let name = graphics::file_name(id);
    let owner_file = gfx_dir(zone, &crate::arena::basename(arena))
        .is_some_and(|dir| owner_file_names(&dir).contains(&name));
    if owner_file {
        return Err(OpError::new(
            "name_taken",
            stage,
            format!(
                "An owner file in arena {arena} is named {name}, the name of {id}'s graphics file there."
            ),
        ));
    }
    if let Some(other) = graphics::entry_name_clash(id, others).filter(|_| entry) {
        return Err(OpError::new(
            "name_taken",
            stage,
            format!(
                "{other}'s graphics file in arena {arena} would be listed under the same name as {id}'s."
            ),
        ));
    }
    Ok(())
}

/// `install_arena_feature`'s graphics checks at `checking`, after its
/// others: a slot whose object number or sheet a feature running in the
/// arena also declares (`slot_clash`, before any pick is made), then the
/// graphics file's name (`name_taken`), then the size of the file it would
/// build there (`file_too_large`).
fn owner_install_graphics(
    zone: &Zone,
    p: &Paths,
    records: &Records,
    checked: &CheckedBundle,
    installed: Option<&Record>,
    arena: &str,
) -> Result<(), OpError> {
    const STAGE: Option<&str> = Some("checking");
    let f = &checked.feature;
    let slots = &f.graphics_slots;
    let others = others_in(p, records, arena, &f.id);
    let running = as_running(&others);
    if let Some(c) = graphics::first_clash(slots, &running) {
        return Err(clash_error(c, STAGE));
    }
    if !slots.is_empty() {
        gfx_name_taken(zone, &f.id, arena, &running, true, STAGE)?;
    }
    let mut r = match installed {
        Some(r) => r.clone(),
        None => new_record(
            &Checked {
                bundle: checked.clone(),
                settings: BTreeMap::new(),
            },
            &Scope::Arenas(Vec::new()),
            false,
        ),
    };
    if !r.arenas.iter().any(|a| a == arena) {
        r.arenas.push(arena.to_owned());
    }
    r.owner_order
        .insert(arena.to_owned(), next_order(records, arena));
    let mut after = records.clone();
    after.insert(r.id.clone(), r);
    gfx_too_large(zone, p, &after, records, STAGE, Some(checked))
}

/// `configure_feature`: the changes, and with `preview` nothing else.
pub fn configure(zone: &mut Zone, who: Who, req: Configure, done: Done<(Vec<Change>, Record)>) {
    let p = paths(zone);
    let mut known: Option<(String, String)> = None;
    let result = (|| {
        if !req.preview {
            may_change(zone, &p)?;
        }
        let records = records(&p, None)?;
        check_setting_args(req.settings.iter().map(|(k, v)| (k, v.as_ref())))?;
        let Some(installed) = records.get(&req.id).cloned() else {
            return Err(OpError::new(
                "not_installed",
                None,
                format!("{} is not installed.", req.id),
            ));
        };
        known = Some((installed.version.clone(), installed.sha256.clone()));
        let placed = match installed.scope.as_str() {
            "zone" => {
                req.target == "zone" || arenas_of(zone, &p, &Scope::Zone).contains(&req.target)
            }
            _ => installed.arenas.contains(&req.target),
        };
        if !placed {
            return Err(OpError::new(
                "not_placed",
                None,
                format!("{} does not run in {}.", req.id, req.target),
            ));
        }
        let before = installed
            .settings
            .get(&req.target)
            .cloned()
            .unwrap_or_default();
        let mut after = before.clone();
        apply_changes(&mut after, &req.settings);
        let mut keys: BTreeSet<&String> = before.keys().collect();
        keys.extend(after.keys());
        let changes: Vec<Change> = keys
            .into_iter()
            .filter(|k| before.get(*k) != after.get(*k))
            .map(|k| Change {
                key: k.clone(),
                old: before.get(k).cloned(),
                new: after.get(k).cloned(),
            })
            .collect();
        let mut record = installed.clone();
        record.settings.insert(req.target.clone(), after);
        // the module's schema, from the unpacked bundle
        let manifest = installed.module.as_ref().and_then(|_| {
            std::fs::read_to_string(
                p.unpacked(&installed.id, &installed.version)
                    .join("server/module.toml"),
            )
            .ok()
            .and_then(|t| settings::parse_manifest(&t).ok())
        });
        let covered = if req.target == "zone" {
            arenas_of(zone, &p, &Scope::Zone)
        } else {
            vec![req.target.clone()]
        };
        let owner = installed_owner(&p, &installed);
        let per_arena = covered
            .iter()
            .map(|a| {
                let v = merged(record.settings.get("zone"), record.settings.get(a));
                let regions = sandbox::arena_regions(zone, a).into_keys().collect();
                let view = match &manifest {
                    Some(m) => with_rects(m, owner.as_ref(), v, regions),
                    None => (v, regions),
                };
                (a.clone(), view)
            })
            .collect();
        // a null only removes a key, so an undeclared key may go
        let requested = req
            .settings
            .iter()
            .filter(|(_, v)| v.is_some())
            .map(|(k, _)| k.clone())
            .collect();
        let problems = check_all(
            manifest.as_ref(),
            &installed.pack_choices,
            &requested,
            &per_arena,
        );
        if !problems.is_empty() {
            let mut e = OpError::new(
                "bad_settings",
                Some("checking"),
                "The settings do not fit the module's schema.",
            );
            e.detail.settings = problems;
            return Err(e);
        }
        Ok((records, changes, record))
    })();
    let (mut records, changes, record) = match result {
        Ok(v) => v,
        Err(e) if req.preview => return done(zone, Err(e)),
        Err(e) => {
            let (v, sha) = known.unzip();
            return refuse(
                zone,
                &p,
                &who,
                "configure_feature",
                &req.id,
                v.as_deref(),
                v.as_deref(),
                sha.as_deref(),
                e,
                done,
            );
        }
    };
    if req.preview {
        return done(zone, Ok((changes, record)));
    }
    records.insert(record.id.clone(), record.clone());
    let plan = Plan {
        edits: Edits::new(),
        records,
        unpack: None,
        archive: None,
        live: Vec::new(),
        module: record.module.clone(),
        remove_after: Vec::new(),
        old_live: BTreeMap::new(),
    };
    let tx = Tx {
        op: "configure_feature",
        who,
        id: record.id.clone(),
        from: Some(record.version.clone()),
        to: Some(record.version.clone()),
        sha256: Some(record.sha256.clone()),
        looks: Vec::new(),
        cleared: Vec::new(),
    };
    apply(
        zone,
        p,
        tx,
        plan,
        Box::new(move |z, r| done(z, r.map(|()| (changes, record)))),
    );
}

/// `remove_feature`: the module stops everywhere, its settings, pack
/// listing and record go, and its folder is deleted. The pack archive stays
/// until restart, and saved data stays unless `delete_data` (with `confirm`
/// equal to the id). The answer is whether saved data was deleted.
pub fn remove(zone: &mut Zone, who: Who, req: Remove, done: Done<bool>) {
    let p = paths(zone);
    let result = (|| {
        may_change(zone, &p)?;
        if req.delete_data && req.confirm.as_deref() != Some(req.id.as_str()) {
            return Err(OpError::bad(
                "delete_data needs confirm equal to the feature's id.",
            ));
        }
        let records = records(&p, None)?;
        let Some(installed) = records.get(&req.id).cloned() else {
            return Err(OpError::new(
                "not_installed",
                None,
                format!("{} is not installed.", req.id),
            ));
        };
        let by: Vec<String> = records
            .values()
            .filter(|r| {
                r.requires_features
                    .iter()
                    .filter_map(|e| bundle::feature_requirement(e))
                    .any(|(id, _)| id == req.id)
            })
            .map(|r| r.id.clone())
            .collect();
        if !by.is_empty() {
            let mut e = OpError::new(
                "in_use",
                None,
                format!("Other installed features require {}.", req.id),
            );
            e.detail.by = by;
            return Err(e);
        }
        Ok((records, installed))
    })();
    let (mut records, installed) = match result {
        Ok(v) => v,
        Err(e) => {
            return refuse(
                zone,
                &p,
                &who,
                "remove_feature",
                &req.id,
                None,
                None,
                None,
                e,
                done,
            );
        }
    };
    let old = records.clone();
    records.remove(&installed.id);
    let mut plan = Plan {
        edits: Edits::new(),
        records,
        unpack: None,
        archive: None,
        live: installed.module.iter().map(|m| (m.clone(), None)).collect(),
        module: None,
        remove_after: vec![p.unpacked(&installed.id, &installed.version)],
        old_live: BTreeMap::new(),
    };
    plan.old_live = old_live(&p, &old, &plan.live);
    let tx = Tx {
        op: "remove_feature",
        who,
        id: installed.id.clone(),
        from: Some(installed.version.clone()),
        to: None,
        sha256: Some(installed.sha256.clone()),
        looks: Vec::new(),
        cleared: Vec::new(),
    };
    let module = installed.module.clone();
    let delete = req.delete_data;
    apply(
        zone,
        p.clone(),
        tx,
        plan,
        Box::new(move |z, r| {
            let r = r.map(|()| {
                if delete && let Some(m) = &module {
                    delete_saved_data(z, m);
                }
                delete
            });
            done(z, r)
        }),
    );
}

/// Deletes a module's saved data in every arena (`[Lua] StoreDirectory`).
fn delete_saved_data(zone: &Zone, module: &str) {
    let root = paths(zone).root;
    let dir = root.join(
        zone.cfg
            .global()
            .get("Lua", "StoreDirectory")
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("data/lua"),
    );
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let f = e.path().join(format!("{module}.json"));
        if let Err(e) = store::remove_durably(&f) {
            tracing::error!(target: "features", file = %f.display(), "can't delete saved data: {e}");
        }
    }
}

// ---- owner features (zone-link 0.5.0) ------------------------------------

/// `install_arena_feature`: a feature in one owner's arena. `bundle.bytes`
/// is empty when the feature is installed already: a shared install
/// fetches nothing.
#[derive(Debug, Clone)]
pub struct OwnerInstall {
    pub arena: String,
    pub id: String,
    pub version: String,
    pub bundle: Bundle,
    pub settings: BTreeMap<String, String>,
}

/// `set_arena_feature_settings`. A `None` removes the key.
#[derive(Debug, Clone)]
pub struct OwnerSet {
    pub arena: String,
    pub id: String,
    pub settings: BTreeMap<String, Option<String>>,
}

/// `remove_arena_feature`.
#[derive(Debug, Clone)]
pub struct OwnerRemove {
    pub arena: String,
    pub id: String,
}

/// Whether the arena's record still lets the op happen, asked again in its
/// turn (`wrong_state` if not).
pub type StillOpen = Box<dyn Fn(&Zone) -> bool + Send>;

fn limit(which: &'static str, message: &str) -> OpError {
    let mut e = OpError::new("limit_reached", None, message);
    e.detail.limit = Some(which);
    e
}

/// `name_refused` for an owner feature in an arena whose name ends in a
/// digit, other than the public arena `0` (zone-link 0.44.0, "Numbered
/// arenas"). Such an arena loads its configuration by its base name, `duel2`
/// from `duel`'s and `1` from the public arenas', so the feature would run
/// in every arena of that base name; `0` is where every write to a public
/// arena goes.
fn numbered_arena(arena: &str) -> Result<(), OpError> {
    if arena == "0" || !arena.ends_with(|c: char| c.is_ascii_digit()) {
        return Ok(());
    }
    Err(OpError::new(
        "name_refused",
        None,
        format!(
            "{arena} loads its configuration by its base name, {}: owner features go only in an arena whose name does not end in a digit, or in 0.",
            crate::arena::basename(arena)
        ),
    ))
}

/// `install_arena_feature`'s own checks before any fetch, step 4: gives the
/// installed record, for a shared install.
fn owner_install_state(
    records: &Records,
    req: &OwnerInstall,
    features_max: u32,
) -> Result<Option<Record>, OpError> {
    numbered_arena(&req.arena)?;
    let installed = records.get(&req.id);
    if let Some(r) = installed
        && (r.scope == "zone" || r.arenas.contains(&req.arena))
    {
        return Err(OpError::new(
            "already_installed",
            None,
            format!("{} already runs in {}.", req.id, req.arena),
        ));
    }
    if let Some(r) = installed {
        if r.version != req.version || r.sha256 != req.bundle.sha256 {
            let mut e = OpError::new(
                "wrong_version",
                None,
                format!(
                    "{} is installed at {}; an owner adds their arena at that version and archive.",
                    r.id, r.version
                ),
            );
            e.detail.arena = None;
            return Err(e);
        }
        if r.arenas.len() >= 64 {
            return Err(limit(
                "arenas",
                "The feature runs in as many arenas as it may.",
            ));
        }
    }
    let n = records
        .values()
        .filter(|r| r.owner_arenas.contains(&req.arena))
        .count();
    if n >= features_max as usize {
        return Err(limit(
            "features",
            "The arena has as many owner features as it may.",
        ));
    }
    Ok(installed.cloned())
}

/// `owner_install_state` on the installed features now: the checks the
/// link makes before fetching. Gives whether the feature is installed (and
/// so needs no fetch).
pub fn admit_owner_install(
    zone: &Zone,
    req: &OwnerInstall,
    features_max: u32,
) -> Result<bool, OpError> {
    let p = paths(zone);
    let records = records(&p, None)?;
    owner_install_state(&records, req, features_max).map(|r| r.is_some())
}

/// The installed feature `id` if `arena` is one of its owner arenas
/// (`not_installed` otherwise).
fn owner_feature(records: &Records, id: &str, arena: &str) -> Result<Record, OpError> {
    records
        .get(id)
        .filter(|r| r.owner_arenas.iter().any(|a| a == arena))
        .cloned()
        .ok_or_else(|| {
            OpError::new(
                "not_installed",
                None,
                format!("{id} is not an owner feature of {arena}."),
            )
        })
}

/// The steps before an owner op's fetch or turn that need the features
/// store: `blocked`, then the op's own checks that read the installed
/// features (`not_installed`, `in_use`).
pub fn admit_owner(zone: &Zone, op: &str, id: &str, arena: &str) -> Result<(), OpError> {
    let p = paths(zone);
    may_change(zone, &p)?;
    // a zone pack (zone-link 0.41.0) is not a feature: its own checks are
    // set_arena_zone_pack's
    if op == "install_arena_feature" || op == "set_arena_zone_pack" {
        return Ok(());
    }
    let records = records(&p, None)?;
    let r = owner_feature(&records, id, arena)?;
    if op == "remove_arena_feature" && r.arenas.len() == 1 {
        in_use(&records, id)?;
    }
    Ok(())
}

/// `in_use`: other installed features require `id`.
fn in_use(records: &Records, id: &str) -> Result<(), OpError> {
    let by: Vec<String> = records
        .values()
        .filter(|r| {
            r.requires_features
                .iter()
                .filter_map(|e| bundle::feature_requirement(e))
                .any(|(rid, _)| rid == id)
        })
        .map(|r| r.id.clone())
        .collect();
    if by.is_empty() {
        return Ok(());
    }
    let mut e = OpError::new(
        "in_use",
        None,
        format!("Other installed features require {id}."),
    );
    e.detail.by = by;
    Err(e)
}

/// An installed feature's bundle, checked again from its unpacked folder.
fn installed_bundle(
    p: &Paths,
    r: &Record,
    stage: Option<&'static str>,
) -> Result<CheckedBundle, OpError> {
    let files = store::read_tree(&p.unpacked(&r.id, &r.version))
        .map_err(|e| OpError::internal(stage, format!("can't read the installed bundle: {e}")))?;
    let hash: [u8; 32] = from_hex(&r.sha256)
        .ok()
        .and_then(|h| h.try_into().ok())
        .unwrap_or_default();
    bundle::check_files(files, hash).map_err(|p| {
        let mut e = OpError::new("invalid_bundle", stage, p.message.clone());
        e.detail.check = Some(p);
        e
    })
}

/// An arena's settings and region names as the schema checks see them
/// (zone-link 0.5.0): the value of each `region` setting `[owner]` names
/// that is a rectangle, whoever wrote it, stands for a region of the
/// module's own, `<module id>:<key>`. Since zone-link 0.13.0 so does each
/// rectangle in the stages of a `staged_regions` setting `[owner]` names,
/// `<module id>:<key>:<stage>:<n>`.
fn with_rects(
    m: &settings::Manifest,
    owner: Option<&bundle::Owner>,
    mut values: BTreeMap<String, String>,
    mut regions: BTreeSet<String>,
) -> (BTreeMap<String, String>, BTreeSet<String>) {
    let Some(owner) = owner else {
        return (values, regions);
    };
    for s in &m.settings {
        let named = owner
            .settings
            .iter()
            .any(|(o, _)| o.eq_ignore_ascii_case(&s.key));
        if !named {
            continue;
        }
        if matches!(s.kind, settings::Kind::Staged { .. }) {
            let found = values
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&s.key))
                .and_then(|(k, v)| {
                    let (value, rects) =
                        crate::lua::map::staged_rects(&format!("{}:{}", m.id, s.key), v)?;
                    Some((k.clone(), value, rects))
                });
            if let Some((k, value, rects)) = found {
                regions.extend(rects.into_iter().map(|(name, _)| name));
                values.insert(k, value);
            }
            continue;
        }
        if s.kind != settings::Kind::Region {
            continue;
        }
        let rect = values
            .iter()
            .find(|(k, v)| {
                k.eq_ignore_ascii_case(&s.key) && crate::lua::map::parse_rect(v).is_some()
            })
            .map(|(k, _)| k.clone());
        if let Some(k) = rect {
            let name = format!("{}:{}", m.id, s.key);
            regions.insert(name.clone());
            values.insert(k, name);
        }
    }
    (values, regions)
}

/// The `[owner]` table of an installed feature's bundle.
fn installed_owner(p: &Paths, r: &Record) -> Option<bundle::Owner> {
    let text = std::fs::read_to_string(p.unpacked(&r.id, &r.version).join("feature.toml")).ok()?;
    bundle::parse_feature(&text).ok()?.owner
}

/// Whether an owner's value fits what `[owner]` lets them set (the schema
/// checks the rest).
fn owner_fits(kind: &settings::Kind, l: &bundle::OwnerLimits, value: &str) -> bool {
    use settings::Kind;
    let num_ok =
        |x: f64| l.min.is_none_or(|m| x >= m.as_f64()) && l.max.is_none_or(|m| x <= m.as_f64());
    match kind {
        Kind::Int { .. } => value.trim().parse::<i64>().is_ok_and(|x| num_ok(x as f64)),
        Kind::Number { .. } => value.trim().parse::<f64>().is_ok_and(num_ok),
        // bytes, as a text setting's own `max` (lua-server-api, Settings)
        Kind::Text { .. } => l.max.is_none_or(|m| value.len() as f64 <= m.as_f64()),
        Kind::Choice(_) => l
            .choices
            .as_ref()
            .is_none_or(|c| c.iter().any(|c| c.eq_ignore_ascii_case(value.trim()))),
        // how many stages; a rectangle has no `;` in it
        Kind::Staged { .. } => num_ok(value.split(';').count() as f64),
        _ => true,
    }
}

/// An owner's settings problems (zone-link, Owner feature settings): keys
/// the module does not declare (`unknown`), then keys `[owner]` does not
/// name (`not_owner`), each in byte order; then for the arena, in the
/// schema's order, what the schema refuses and what an owner gave outside
/// `[owner]`'s limits (`invalid`), and map-bound settings left with no
/// value (`unbound`). A rectangle is a region for a `region` setting
/// `[owner]` names.
fn owner_problems(
    zone: &Zone,
    manifest: Option<&settings::Manifest>,
    choices: &BTreeMap<String, Choice>,
    owner: &bundle::Owner,
    arena: &str,
    given: &BTreeMap<String, Option<String>>,
    after: &BTreeMap<String, String>,
) -> Vec<SettingProblem> {
    let declared = |k: &str| {
        manifest.is_some_and(|m| m.settings.iter().any(|s| s.key.eq_ignore_ascii_case(k)))
            || is_choice(choices, k)
    };
    // zone-link 0.18.0: with OwnerLookText off, a text look setting is as
    // one [owner] does not name
    let look_text = owner_look_text(zone);
    let named = |k: &str| {
        owner
            .settings
            .iter()
            .find(|(o, _)| o.eq_ignore_ascii_case(k))
            .filter(|_| {
                look_text
                    || !matches!(
                        choices.iter().find(|(c, _)| c.eq_ignore_ascii_case(k)),
                        Some((_, Choice::Look(l))) if l.read().is_some_and(|(s, _)| s.type_name() == "text")
                    )
            })
    };
    let mut out: Vec<SettingProblem> = Vec::new();
    for k in given.keys().filter(|k| !declared(k)) {
        out.push(SettingProblem {
            arena: None,
            key: k.clone(),
            problem: "unknown",
        });
    }
    for k in given.keys().filter(|k| declared(k) && named(k).is_none()) {
        out.push(SettingProblem {
            arena: None,
            key: k.clone(),
            problem: "not_owner",
        });
    }
    // a pack choice: not a layout, or not one of [owner]'s choices; a point
    // or path not within its entry's range, or a path's tiles outside
    // [owner]'s min and max
    let choice_problems = || {
        store::check_order(choices)
            .into_iter()
            .filter_map(|(k, c)| {
                let (_, v) = after.iter().find(|(a, _)| a.eq_ignore_ascii_case(k))?;
                let gave = given
                    .iter()
                    .any(|(g, gv)| g.eq_ignore_ascii_case(k) && gv.is_some());
                let fit = c.canonical(v);
                let outside = gave
                    && named(k).is_some_and(|(_, l)| {
                        if let Choice::Look(_) = c {
                            return fit.as_ref().is_some_and(|t| look_outside(l, t));
                        }
                        l.choices.as_ref().is_some_and(|c| !c.contains(v))
                            || fit.as_ref().is_some_and(|t| {
                                let n = t.split(';').count() as f64;
                                matches!(c, Choice::Map(MapChoice::Path { .. }))
                                    && (l.min.is_some_and(|m| n < m.as_f64())
                                        || l.max.is_some_and(|m| n > m.as_f64()))
                            })
                    });
                (fit.is_none() || outside).then(|| SettingProblem {
                    arena: Some(arena.to_string()),
                    key: k.clone(),
                    problem: "invalid",
                })
            })
    };
    let Some(m) = manifest else {
        out.extend(choice_problems());
        return out;
    };
    let after = &without_choices(choices, after);
    let regions = sandbox::arena_regions(zone, arena).into_keys().collect();
    let (values, regions) = with_rects(m, Some(owner), after.clone(), regions);
    let per_arena = BTreeMap::from([(arena.to_string(), (values, regions))]);
    let schema = sandbox::check_settings(Some(m), &BTreeSet::new(), &per_arena);
    for s in &m.settings {
        let problem = schema
            .iter()
            .find(|p| p.key == s.key)
            .map(|p| p.problem)
            .or_else(|| {
                let (gk, v) = given.iter().find(|(k, _)| k.eq_ignore_ascii_case(&s.key))?;
                let v = v.as_ref()?;
                let (_, l) = named(gk)?;
                (!owner_fits(&s.kind, l, v)).then_some("invalid")
            });
        if let Some(problem) = problem {
            out.push(SettingProblem {
                arena: Some(arena.to_string()),
                key: s.key.clone(),
                problem,
            });
        }
    }
    out.extend(choice_problems());
    out
}

/// Whether a look setting's value, in the writer's form, is outside an
/// `[owner]` entry's limits (zone-link 0.18.0): a `choice` or `variant` not
/// one of its `choices`, or an `int`, `number` or `scale` below its `min` or
/// above its `max`, for any team of a `per_team` value.
fn look_outside(l: &bundle::OwnerLimits, text: &str) -> bool {
    text.split(';').any(|part| {
        l.choices
            .as_ref()
            .is_some_and(|c| !c.iter().any(|x| x == part))
            || part.parse::<f64>().is_ok_and(|x| {
                l.min.is_some_and(|m| x < m.as_f64()) || l.max.is_some_and(|m| x > m.as_f64())
            })
    })
}

fn bad_settings(problems: Vec<SettingProblem>) -> OpError {
    let mut e = OpError::new(
        "bad_settings",
        Some("checking"),
        "The settings do not fit what an owner may set.",
    );
    e.detail.settings = problems;
    e
}

fn moved_on() -> OpError {
    OpError::new(
        "wrong_state",
        Some("installing"),
        "The arena's record changed while the op ran; it can no longer be changed.",
    )
}

/// `install_arena_feature`, from `fetching`'s checks on: the stages in this
/// arena only. The first owner installs the feature with scope `arena`;
/// later owners add their arena to the same install.
pub fn owner_install(
    zone: &mut Zone,
    who: Who,
    req: OwnerInstall,
    features_max: u32,
    still: StillOpen,
    done: Done<Record>,
) {
    let p = paths(zone);
    let op = "install_arena_feature";
    let mut from: Option<String> = None;
    let result = (|| {
        let records = records(&p, None)?;
        // the installed features may have changed while it fetched
        let installed = owner_install_state(&records, &req, features_max).map_err(|mut e| {
            e.stage = Some("installing");
            e
        })?;
        from = installed.as_ref().map(|r| r.version.clone());
        let checked = match &installed {
            None => {
                if req.bundle.bytes.is_empty() {
                    return Err(OpError::new(
                        "wrong_version",
                        Some("installing"),
                        "The feature was removed while the op ran; try again.",
                    ));
                }
                fetched(zone, &req.bundle)?;
                stage(zone, "checking");
                bundle::check_feature(&req.bundle.bytes).map_err(|p| {
                    let mut e = OpError::new("invalid_bundle", Some("checking"), p.message.clone());
                    e.detail.check = Some(p);
                    e
                })?
            }
            Some(r) => {
                // the zone holds the archive: its signature, against the keys now
                let hash: [u8; 32] = from_hex(&r.sha256)
                    .ok()
                    .and_then(|h| h.try_into().ok())
                    .unwrap_or_default();
                bundle::verify_signature(&hash, &req.bundle.signature, &trusted_keys(zone))
                    .map_err(|p| {
                        let mut e =
                            OpError::new("signature_rejected", Some("fetching"), p.message.clone());
                        e.detail.check = Some(p);
                        e
                    })?;
                stage(zone, "checking");
                installed_bundle(&p, r, Some("checking"))?
            }
        };
        const STAGE: Option<&str> = Some("checking");
        let f = &checked.feature;
        if f.id != req.id || f.version != req.version {
            return Err(OpError::new(
                "bundle_mismatch",
                STAGE,
                format!(
                    "The bundle is {} {}, not {} {}.",
                    f.id, f.version, req.id, req.version
                ),
            ));
        }
        let Some(owner) = f.owner.clone() else {
            return Err(OpError::new(
                "not_for_owners",
                STAGE,
                "The bundle has no [owner] table: it is for the zone's staff only.",
            ));
        };
        npc_hooks(&checked)?;
        if installed.is_none() {
            owner_pack_clash(&checked)?;
            zone_pack_clash(zone, &checked)?;
        }
        let module = checked.module.as_ref().map(|m| &m.manifest);
        if installed.is_none() {
            let unmet = resolve(
                zone,
                f,
                module.map(|m| m.id.as_str()),
                module.map(|m| m.api.as_str()),
                &zone_view(zone, &p, &records),
                "arena",
            );
            if !unmet.is_empty() {
                let mut e = OpError::new(
                    "unmet",
                    STAGE,
                    "The bundle does not resolve against the zone.",
                );
                e.detail.unmet = unmet;
                return Err(e);
            }
        } else if let Some(id) = module.map(|m| m.id.as_str())
            && server_section(zone, id)
        {
            // a feature installed before [`resolve`] refused such an id:
            // adding its module to one more arena would clear the section
            // there, the staff's own settings of the server
            let mut e = OpError::new(
                "unmet",
                STAGE,
                "The bundle does not resolve against the zone.",
            );
            e.detail.unmet = vec![Unmet {
                kind: "module_taken",
                name: Some(id.into()),
                need: f.id.clone(),
                have: None,
            }];
            return Err(e);
        }
        let given: BTreeMap<String, Option<String>> = req
            .settings
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect();
        let choices = choices_of(&checked);
        let problems = owner_problems(
            zone,
            module,
            &choices,
            &owner,
            &req.arena,
            &given,
            &req.settings,
        );
        if !problems.is_empty() {
            return Err(bad_settings(problems));
        }
        if let Some(m) = &checked.module {
            let extra = zone
                .res
                .get::<super::LoadCheckSource>()
                .map(|s| s.0.clone());
            let sha = hex(&checked.archive_sha256);
            let a = &req.arena;
            let failed = match extra.as_ref().and_then(|c| c.check(zone, &sha, a)) {
                Some(why) => Err(why),
                None => sandbox::throwaway(
                    m,
                    a,
                    &without_choices(&choices, &req.settings),
                    sandbox::arena_regions(zone, a),
                ),
            };
            if let Err(why) = failed {
                let mut e = OpError::new(
                    "load_failed",
                    STAGE,
                    format!("The module failed in a throwaway host for arena {a}: {why}"),
                );
                e.detail.arena = Some(a.clone());
                return Err(e);
            }
        }
        if checked.npc_pack.is_some() {
            let a = req.arena.clone();
            let record = match &installed {
                Some(r) => {
                    let mut r = r.clone();
                    r.arenas.push(a.clone());
                    r.owner_arenas.push(a.clone());
                    r
                }
                None => {
                    let c = Checked {
                        bundle: checked.clone(),
                        settings: BTreeMap::new(),
                    };
                    let mut r = new_record(&c, &Scope::Arenas(vec![a.clone()]), false);
                    r.owner_arenas = vec![a.clone()];
                    r
                }
            };
            npc_pack_clash(zone, &p, &checked, &records, record, &[a])?;
        }
        owner_install_graphics(zone, &p, &records, &checked, installed.as_ref(), &req.arena)?;
        if !still(zone) {
            return Err(moved_on());
        }
        Ok((records, installed, checked))
    })();
    let (mut records, installed, checked) = match result {
        Ok(v) => v,
        Err(e) => {
            return refuse(
                zone,
                &p,
                &who,
                op,
                &req.id,
                from.as_deref(),
                Some(&req.version),
                Some(&req.bundle.sha256),
                e,
                done,
            );
        }
    };
    let old = records.clone();
    let arena = req.arena.clone();
    let next = next_order(&records, &arena);
    // a first install fetched the bundle and keeps its pack's signature; one
    // more arena for an installed feature fetched nothing and leaves it
    let sig_problem = installed
        .is_none()
        .then(|| bundle::pack_signature(&checked).problem)
        .flatten();
    let (record, plan) = match &installed {
        None => {
            let c = Checked {
                bundle: checked,
                settings: BTreeMap::from([(arena.clone(), req.settings.clone())]),
            };
            let mut r = new_record(&c, &Scope::Arenas(vec![arena.clone()]), false);
            r.owner_arenas = vec![arena.clone()];
            r.owner_order = BTreeMap::from([(arena.clone(), next)]);
            records.insert(r.id.clone(), r.clone());
            let plan = plan_for(&p, &c.bundle, &r, &old, records, Vec::new());
            (r, plan)
        }
        Some(installed) => {
            let mut r = installed.clone();
            r.arenas.push(arena.clone());
            r.owner_arenas.push(arena.clone());
            r.owner_order.insert(arena.clone(), next);
            r.settings.insert(arena.clone(), req.settings.clone());
            records.insert(r.id.clone(), r.clone());
            let plan = Plan {
                edits: Edits::new(),
                records,
                unpack: None,
                archive: None,
                live: Vec::new(),
                module: r.module.clone(),
                remove_after: Vec::new(),
                old_live: BTreeMap::new(),
            };
            (r, plan)
        }
    };
    let tx = Tx {
        op,
        who,
        id: record.id.clone(),
        from: installed.map(|r| r.version),
        to: Some(record.version.clone()),
        sha256: Some(record.sha256.clone()),
        looks: Vec::new(),
        cleared: Vec::new(),
    };
    let r2 = record.clone();
    apply(
        zone,
        p,
        tx,
        plan,
        Box::new(move |z, r| {
            if r.is_ok() {
                warn_pack_signature(&r2.id, sig_problem);
            }
            done(z, r.map(|()| r2))
        }),
    );
}

/// What `set_arena_feature_settings` checks: the installed features, the
/// owner feature, its settings in the arena before and after the request,
/// the keys whose text changes, and what Owner feature settings finds
/// wrong (empty when the write passes `checking`).
struct SetChecked {
    records: Records,
    installed: Record,
    after: BTreeMap<String, String>,
    changes: Vec<Change>,
    problems: Vec<SettingProblem>,
}

/// The checks of `set_arena_feature_settings` up to `checking`, for the
/// write and its dry run alike. `known` gets the feature's version and
/// SHA-256 once it is found, for the audit entry of a refusal.
fn owner_set_checked(
    zone: &Zone,
    p: &Paths,
    req: &OwnerSet,
    known: &mut Option<(String, String)>,
) -> Result<SetChecked, OpError> {
    let records = records(p, None)?;
    let installed = owner_feature(&records, &req.id, &req.arena)?;
    *known = Some((installed.version.clone(), installed.sha256.clone()));
    let before = installed
        .settings
        .get(&req.arena)
        .cloned()
        .unwrap_or_default();
    let mut after = before.clone();
    apply_changes(&mut after, &req.settings);
    let mut keys: BTreeSet<&String> = before.keys().collect();
    keys.extend(after.keys());
    let changes: Vec<Change> = keys
        .into_iter()
        .filter(|k| before.get(*k) != after.get(*k))
        .map(|k| Change {
            key: k.clone(),
            old: before.get(k).cloned(),
            new: after.get(k).cloned(),
        })
        .collect();
    let b = installed_bundle(p, &installed, Some("checking"))?;
    // a version without [owner] lets the owner only remove it
    let owner = b.feature.owner.clone().unwrap_or_default();
    let problems = owner_problems(
        zone,
        b.module.as_ref().map(|m| &m.manifest),
        &choices_of(&b),
        &owner,
        &req.arena,
        &req.settings,
        &after,
    );
    Ok(SetChecked {
        records,
        installed,
        after,
        changes,
        problems,
    })
}

/// A dry run of `set_arena_feature_settings` (zone-link 0.30.0): the
/// write's checks, nothing applied, logged or audited. The changes the
/// write would make, leaving out each key a problem names, and every
/// problem, in the order `bad_settings` lists them. An error is one the
/// write would answer before `checking` (`not_installed`, a bundle that no
/// longer checks).
pub fn owner_set_dry_run(
    zone: &Zone,
    req: &OwnerSet,
) -> Result<(Vec<Change>, Vec<SettingProblem>), OpError> {
    let p = paths(zone);
    let c = owner_set_checked(zone, &p, req, &mut None)?;
    let changes = c
        .changes
        .into_iter()
        .filter(|ch| {
            !c.problems
                .iter()
                .any(|pr| pr.key.eq_ignore_ascii_case(&ch.key))
        })
        .collect();
    Ok((changes, c.problems))
}

/// `set_arena_feature_settings`: the arena's own settings for one of its
/// owner features, as `configure_feature` sets them, checked as an owner's.
pub fn owner_set(
    zone: &mut Zone,
    who: Who,
    req: OwnerSet,
    still: StillOpen,
    done: Done<(Vec<Change>, Record)>,
) {
    let p = paths(zone);
    let op = "set_arena_feature_settings";
    let mut known: Option<(String, String)> = None;
    let result = (|| {
        let c = owner_set_checked(zone, &p, &req, &mut known)?;
        if !c.problems.is_empty() {
            return Err(bad_settings(c.problems));
        }
        if !still(zone) {
            return Err(moved_on());
        }
        let mut record = c.installed;
        record.settings.insert(req.arena.clone(), c.after);
        Ok((c.records, c.changes, record))
    })();
    let (mut records, changes, record) = match result {
        Ok(v) => v,
        Err(e) => {
            let (v, sha) = known.unzip();
            return refuse(
                zone,
                &p,
                &who,
                op,
                &req.id,
                v.as_deref(),
                v.as_deref(),
                sha.as_deref(),
                e,
                done,
            );
        }
    };
    records.insert(record.id.clone(), record.clone());
    let plan = Plan {
        edits: Edits::new(),
        records,
        unpack: None,
        archive: None,
        live: Vec::new(),
        module: record.module.clone(),
        remove_after: Vec::new(),
        old_live: BTreeMap::new(),
    };
    let tx = Tx {
        op,
        who,
        id: record.id.clone(),
        from: Some(record.version.clone()),
        to: Some(record.version.clone()),
        sha256: Some(record.sha256.clone()),
        looks: Vec::new(),
        cleared: Vec::new(),
    };
    apply(
        zone,
        p,
        tx,
        plan,
        Box::new(move |z, r| done(z, r.map(|()| (changes, record)))),
    );
}

/// `set_arena_feature_graphics` (zone-link 0.29.0): an arena's picks for
/// the graphics slots of one of its owner features.
pub struct OwnerGraphics {
    pub arena: String,
    pub id: String,
    /// Slot id → its new picture, or `None` for the slot's stock picture.
    pub picks: BTreeMap<String, Option<graphics::PickRequest>>,
}

/// Steps 1 to 6 of `set_arena_feature_graphics`, in order, against the
/// installed features now: the owner feature, each key a slot of its
/// bundle, each picture's declared size, the size of the file the arena's
/// picks afterwards would build, clashes with the features running there,
/// and the graphics file's name. Asked before the op's fetches (`stage`
/// `None`) and again at `installing`. Gives the installed records, the
/// feature's record and its bundle's slots.
pub fn owner_graphics_steps(
    zone: &Zone,
    req: &OwnerGraphics,
    stage: Option<&'static str>,
) -> Result<(Records, Record, Vec<bundle::GraphicsSlot>), OpError> {
    let p = paths(zone);
    let records = records(&p, stage)?;
    // 1.
    let installed = owner_feature(&records, &req.id, &req.arena).map_err(|mut e| {
        e.stage = stage;
        e
    })?;
    let slots = slots_of(&p, &installed);
    // 2. and 3., in byte order of the keys
    for slot in req.picks.keys() {
        if !slots.iter().any(|s| &s.id == slot) {
            let mut e = OpError::new(
                "unknown_slot",
                stage,
                format!("{} has no graphics slot {slot}.", req.id),
            );
            e.detail.slot = Some(slot.clone());
            return Err(e);
        }
    }
    for (slot, pick) in &req.picks {
        if pick
            .as_ref()
            .is_some_and(|pk| pk.size > graphics::MAX_PICTURE)
        {
            let mut e = OpError::new(
                "too_large",
                stage,
                format!("The picture for slot {slot} is larger than 1 MiB."),
            );
            e.detail.slot = Some(slot.clone());
            return Err(e);
        }
    }
    let others = others_in(&p, &records, &req.arena, &req.id);
    let running = as_running(&others);
    // 4. the file the picks afterwards would build, new picks by the size
    // the request declares
    let picks = picks_after(&installed, req);
    let left = graphics::left_out(&slots, &running);
    let wearing = graphics::wearing(&slots, &picks, &left);
    let total = graphics::total(&wearing, |path| stock_size(&p, &installed, path, None));
    if !graphics::within_limit(total) {
        let mut e = OpError::new(
            "file_too_large",
            stage,
            format!(
                "The graphics file in arena {} would hold more than 7 MiB of pictures.",
                req.arena
            ),
        );
        e.detail.arena = Some(req.arena.clone());
        return Err(e);
    }
    // 5. each picture's slot
    for (slot, _) in req.picks.iter().filter(|(_, pk)| pk.is_some()) {
        let Some(s) = slots.iter().find(|s| &s.id == slot) else {
            continue;
        };
        if let Some(c) = graphics::slot_clash(s, &running) {
            return Err(clash_error(c, stage));
        }
    }
    // 6. the name, and since 0.47.1 the entry name only for a new picture
    let new_picture = req.picks.values().any(Option::is_some);
    gfx_name_taken(zone, &req.id, &req.arena, &running, new_picture, stage)?;
    Ok((records, installed, slots))
}

/// The arena's picks for the feature once `req`'s are applied.
fn picks_after(installed: &Record, req: &OwnerGraphics) -> BTreeMap<String, graphics::Pick> {
    let mut picks = installed
        .graphics
        .get(&req.arena)
        .cloned()
        .unwrap_or_default();
    for (slot, pick) in &req.picks {
        match pick {
            Some(pk) => {
                picks.insert(slot.clone(), pk.pick());
            }
            None => {
                picks.remove(slot);
            }
        }
    }
    picks
}

/// `set_arena_feature_graphics` at its turn: `fetched` is what its fetches
/// and checks gave, the checked bytes by slot id, or the error they ended
/// with. Steps 1 to 6 and each picture's check are asked again against the
/// bundle installed now (`installing`), then the pictures are kept and the
/// arena's graphics file rebuilt in one config transaction. The module is
/// not reloaded.
pub fn owner_graphics(
    zone: &mut Zone,
    who: Who,
    req: OwnerGraphics,
    fetched: Result<BTreeMap<String, Vec<u8>>, OpError>,
    still: StillOpen,
    done: Done<Record>,
) {
    let p = paths(zone);
    let op = "set_arena_feature_graphics";
    let mut known: Option<(String, String)> = None;
    let result = (|| {
        const STAGE: Option<&str> = Some("installing");
        // what the op's fetches found came first
        if let Ok(records) = store::read_records(&p)
            && let Some(r) = records.get(&req.id)
        {
            known = Some((r.version.clone(), r.sha256.clone()));
        }
        let pictures = fetched?;
        let (records, installed, slots) = owner_graphics_steps(zone, &req, STAGE)?;
        known = Some((installed.version.clone(), installed.sha256.clone()));
        crate::modules::zonelink::graphics::check_picks(&slots, &req.picks, &pictures)
            .map_err(|e| pick_error(e, STAGE))?;
        if !still(zone) {
            return Err(moved_on());
        }
        Ok((records, installed, pictures))
    })();
    let (mut records, installed, pictures) = match result {
        Ok(v) => v,
        Err(e) => {
            let (v, sha) = known.unzip();
            return refuse(
                zone,
                &p,
                &who,
                op,
                &req.id,
                v.as_deref(),
                v.as_deref(),
                sha.as_deref(),
                e,
                done,
            );
        }
    };
    // the pictures, kept by their SHA-256 before the transaction that names
    // them: one nothing names is deleted when the zone next starts
    for (slot, data) in &pictures {
        let Some(Some(pk)) = req.picks.get(slot) else {
            continue;
        };
        let path = graphics::picture_path(&p.pictures(), &pk.pick());
        if !path.is_file()
            && let Err(e) = store::write_durably(&path, data)
        {
            let e = OpError::internal(Some("installing"), format!("can't keep a picture: {e}"));
            return refuse(
                zone,
                &p,
                &who,
                op,
                &req.id,
                Some(&installed.version),
                Some(&installed.version),
                Some(&installed.sha256),
                e,
                done,
            );
        }
    }
    let mut record = installed;
    let picks = picks_after(&record, &req);
    if picks.is_empty() {
        record.graphics.remove(&req.arena);
    } else {
        record.graphics.insert(req.arena.clone(), picks);
    }
    records.insert(record.id.clone(), record.clone());
    let plan = Plan {
        edits: Edits::new(),
        records,
        unpack: None,
        archive: None,
        live: Vec::new(),
        module: None,
        remove_after: Vec::new(),
        old_live: BTreeMap::new(),
    };
    let tx = Tx {
        op,
        who,
        id: record.id.clone(),
        from: Some(record.version.clone()),
        to: Some(record.version.clone()),
        sha256: Some(record.sha256.clone()),
        looks: Vec::new(),
        cleared: Vec::new(),
    };
    apply(
        zone,
        p,
        tx,
        plan,
        Box::new(move |z, r| done(z, r.map(|()| record))),
    );
}

/// A picture's fetch or check that failed, as the op's error.
pub fn pick_error(
    e: crate::modules::zonelink::graphics::PickError,
    stage: Option<&'static str>,
) -> OpError {
    let mut o = OpError::new(e.code, stage.or(Some(e.stage)), e.message);
    o.detail.slot = Some(e.slot);
    o.detail.check = e.check.map(|c| *c);
    o
}

/// `remove_arena_feature`: the arena loses one of its owner features; with
/// the last arena the feature goes, as `remove_feature` without
/// `delete_data`, its saved data kept.
pub fn owner_remove(zone: &mut Zone, who: Who, req: OwnerRemove, still: StillOpen, done: Done<()>) {
    let p = paths(zone);
    let op = "remove_arena_feature";
    let result = (|| {
        let records = records(&p, None)?;
        let installed = owner_feature(&records, &req.id, &req.arena)?;
        let last = installed.arenas.len() == 1;
        if last {
            in_use(&records, &req.id)?;
        }
        if !still(zone) {
            let mut e = moved_on();
            e.stage = None;
            return Err(e);
        }
        Ok((records, installed, last))
    })();
    let (mut records, installed, last) = match result {
        Ok(v) => v,
        Err(e) => return refuse(zone, &p, &who, op, &req.id, None, None, None, e, done),
    };
    let old = records.clone();
    let plan = if last {
        records.remove(&installed.id);
        let live: Vec<(String, Option<PathBuf>)> =
            installed.module.iter().map(|m| (m.clone(), None)).collect();
        Plan {
            edits: Edits::new(),
            old_live: old_live(&p, &old, &live),
            records,
            unpack: None,
            archive: None,
            live,
            module: None,
            remove_after: vec![p.unpacked(&installed.id, &installed.version)],
        }
    } else {
        let mut r = installed.clone();
        r.arenas.retain(|a| a != &req.arena);
        r.owner_arenas.retain(|a| a != &req.arena);
        r.owner_order.remove(&req.arena);
        r.settings.remove(&req.arena);
        // its picks there go with it (zone-link 0.29.0)
        r.graphics.remove(&req.arena);
        records.insert(r.id.clone(), r);
        Plan {
            edits: Edits::new(),
            records,
            unpack: None,
            archive: None,
            live: Vec::new(),
            module: None,
            remove_after: Vec::new(),
            old_live: BTreeMap::new(),
        }
    };
    let tx = Tx {
        op,
        who,
        id: installed.id.clone(),
        from: Some(installed.version.clone()),
        to: None,
        sha256: Some(installed.sha256.clone()),
        looks: Vec::new(),
        cleared: Vec::new(),
    };
    apply(zone, p, tx, plan, done);
}

/// What an owner sees of their arena's owner features (zone-link, owner
/// feature entries), by id.
/// The arena's owner features, in the order they were first installed in
/// it, each with its state there.
pub fn owner_entries(zone: &Zone, arena: &str) -> Vec<(Record, ArenaState)> {
    let Ok(l) = list(zone) else {
        return Vec::new();
    };
    let p = paths(zone);
    let records: Records = l
        .features
        .iter()
        .map(|(r, _)| (r.id.clone(), r.clone()))
        .collect();
    let built: BTreeMap<String, String> = gfx_plan(zone, &p, &records, None)
        .into_iter()
        .filter(|f| f.base == crate::arena::basename(arena) && f.built())
        .map(|f| (f.id, f.name))
        .collect();
    let mut features = l.features;
    features.sort_by_key(|(r, _)| r.owner_order.get(arena).copied().unwrap_or(u64::MAX));
    features
        .into_iter()
        .filter(|(r, _)| r.owner_arenas.iter().any(|a| a == arena))
        .map(|(r, states)| {
            let mut st = states
                .into_iter()
                .find(|s| s.arena == arena)
                .unwrap_or(ArenaState {
                    arena: arena.to_string(),
                    state: "stopped",
                    error: None,
                    graphics_name: None,
                });
            st.graphics_name = built.get(&r.id).cloned();
            (r, st)
        })
        .collect()
}

/// The pack of the installed feature that runs `module` in `arena`: the Lua
/// host's HUD messages go to it when neither the arena's `[Lua] HudPack` nor
/// the module's manifest names a HUD pack (oss-server#264), so a mode's own
/// HUD draws without either. A feature installed in the arena comes before
/// one installed zone-wide; `None` for a module no installed feature with a
/// pack carries, or when the records can't be read.
pub fn module_pack(zone: &Zone, arena: &str, module: &str) -> Option<String> {
    let records = store::read_records(&paths(zone)).ok()?;
    let carries = |r: &&Record| {
        r.pack.is_some()
            && r.module
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case(module))
    };
    let here = || {
        records
            .values()
            .filter(carries)
            .find(|r| r.arenas.iter().any(|a| a.eq_ignore_ascii_case(arena)))
    };
    let zone_wide = || records.values().filter(carries).find(|r| r.scope == "zone");
    here()
        .or_else(zone_wide)
        .and_then(|r| r.pack.as_ref())
        .map(|p| p.id.clone())
}

// ---- listing ---------------------------------------------------------------

/// One arena's state for a feature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArenaState {
    pub arena: String,
    /// `running`, `stopped` (the arena is not running), `failed`, or
    /// `unknown` when the server cannot tell.
    pub state: &'static str,
    pub error: Option<String>,
    /// The name of the feature's graphics file in the arena when the zone
    /// builds it there (zone-link 0.29.0), for an owner feature entry's
    /// `graphics_name`; filled by [`owner_entries`].
    pub graphics_name: Option<String>,
}

/// What `?features` and `list_features` show.
pub struct Listing {
    pub blocked: bool,
    pub features: Vec<(Record, Vec<ArenaState>)>,
}

pub fn list(zone: &Zone) -> Result<Listing, OpError> {
    let p = paths(zone);
    let records = records(&p, None)?;
    let status = zone.res.get::<StatusSource>().map(|s| s.0.clone());
    let features = records
        .into_values()
        .map(|r| {
            let arenas = arenas_of(zone, &p, &scope_of(&r));
            let states = arenas
                .into_iter()
                .filter(|a| a != "(default)")
                .map(|a| {
                    let running = zone.arenas.find(&a).filter(|id| {
                        zone.arenas
                            .get(*id)
                            .is_some_and(|x| x.status == ArenaStatus::Running)
                    });
                    let m = r.module.as_deref();
                    let (state, error) = match (running, &status, m) {
                        (None, _, _) => ("stopped", None),
                        // nothing to start: it runs where its arena runs
                        (Some(_), _, None) => ("running", None),
                        (Some(_), None, _) => ("unknown", None),
                        (Some(id), Some(s), Some(m)) => match s.state(zone, id, m) {
                            Some(ModuleState {
                                running: true,
                                last_error,
                            }) => ("running", last_error),
                            Some(ModuleState {
                                running: false,
                                last_error,
                            }) => ("failed", last_error),
                            None => ("failed", None),
                        },
                    };
                    ArenaState {
                        arena: a,
                        state,
                        error,
                        graphics_name: None,
                    }
                })
                .collect();
            (r, states)
        })
        .collect();
    Ok(Listing {
        blocked: store::is_blocked(&p),
        features,
    })
}

// ---- the transaction ---------------------------------------------------------

/// Who and what an op is, for the audit line.
struct Tx {
    op: &'static str,
    who: Who,
    id: String,
    from: Option<String>,
    to: Option<String>,
    sha256: Option<String>,
    /// The look writes it makes (zone-link 0.18.0), logged when it
    /// succeeds: each store's arena base name, pack and changed `look.`
    /// keys.
    looks: Vec<(String, String, Vec<String>)>,
    /// The module sections it clears (zone-link 0.27.0), logged when it
    /// succeeds.
    cleared: Vec<Cleared>,
}

/// A module's section cleared in an arena the op adds the module to
/// (zone-link 0.27.0, Applying): the keys the arena's own configuration
/// held there, and those its owner had set.
struct Cleared {
    arena: String,
    module: String,
    own: Vec<String>,
    owner: Vec<String>,
}

/// What an op will change.
struct Plan {
    /// The installed features after the op.
    records: Records,
    /// The bundle to unpack, and where.
    unpack: Option<Unpack>,
    /// The pack archive to add, and its signature file.
    archive: Option<PackWrite>,
    /// Live copies to set: module → the unpacked `server/` folder, or
    /// `None` to remove it.
    live: Vec<(String, Option<PathBuf>)>,
    /// Where each of those modules' live copy came from before the op.
    old_live: BTreeMap<String, Option<PathBuf>>,
    /// The module whose start `starting` waits for.
    module: Option<String>,
    /// Folders to delete once the op has succeeded.
    remove_after: Vec<PathBuf>,
    /// Config files whose own text (without the store's block) the op
    /// changes, with that new text: a zone pack's look values.
    edits: Edits,
}

/// Config files' new own text (without the store's block), by path.
type Edits = BTreeMap<PathBuf, Vec<u8>>;

/// An install's or update's pack archive, and what becomes of the pack
/// signature file beside it (zone-link 0.42.0).
struct PackWrite {
    /// Where the archive goes, and its bytes.
    path: PathBuf,
    bytes: Vec<u8>,
    /// The signature file's write: its path, and its new bytes or `None` to
    /// remove it, or `None` to leave it as it is. Journaled and snapshotted
    /// with the config writes, so a rollback puts the file back as it was.
    signature: Option<(PathBuf, Option<Vec<u8>>)>,
}

/// The signature file write for `b`'s pack, with `records` the installed
/// features after the op: the verified signature the bundle carries,
/// replacing the file there; otherwise the file's removal, unless another
/// installed feature using the archive vouches for it. The op's own record
/// in `records` vouches only when the bundle's signature verified, so it
/// never keeps a file its bundle didn't bring.
fn signature_write(
    p: &Paths,
    b: &CheckedBundle,
    records: &Records,
) -> Option<(PathBuf, Option<Vec<u8>>)> {
    let m = &b.pack.as_ref()?.checked.manifest;
    let path = p.pack_signature(&m.pack_id, &m.version);
    if let Some(text) = bundle::pack_signature(b).signature {
        return Some((path, Some(text.into_bytes())));
    }
    let vouched = records.values().any(|r| {
        r.pack
            .as_ref()
            .is_some_and(|pk| pk.vouches && pk.id == m.pack_id && pk.version == m.version)
    });
    (!vouched).then_some((path, None))
}

/// Once an install or update of `id` is done: says in the log why the pack
/// signature its bundle carried was not kept (`problem`, from
/// [`bundle::pack_signature`]), so an operator knows its pack is sent
/// unsigned. The op is never refused for it.
fn warn_pack_signature(id: &str, problem: Option<pack_archive::PackError>) {
    if let Some(problem) = problem {
        tracing::warn!(
            target: "features",
            id,
            "the bundle's pack signature is not kept beside the pack, which is sent unsigned: {}",
            problem.message
        );
    }
}

/// Where the live copies of `live`'s modules came from under `old`.
fn old_live(
    p: &Paths,
    old: &Records,
    live: &[(String, Option<PathBuf>)],
) -> BTreeMap<String, Option<PathBuf>> {
    live.iter()
        .map(|(m, _)| {
            let from = old
                .values()
                .find(|r| r.module.as_deref() == Some(m.as_str()))
                .map(|r| p.unpacked(&r.id, &r.version).join("server"))
                .filter(|_| p.live(m).exists());
            (m.clone(), from)
        })
        .collect()
}

fn plan_for(
    p: &Paths,
    b: &CheckedBundle,
    record: &Record,
    old: &Records,
    records: Records,
    remove_after: Vec<PathBuf>,
) -> Plan {
    let dir = p.unpacked(&record.id, &record.version);
    let live: Vec<(String, Option<PathBuf>)> = record
        .module
        .iter()
        .map(|m| (m.clone(), Some(dir.join("server"))))
        .collect();
    let archive = b.pack.as_ref().map(|pk| {
        let m = &pk.checked.manifest;
        PackWrite {
            path: p.pack_archive(&m.pack_id, &m.version),
            bytes: pk.archive.clone(),
            signature: signature_write(p, b, &records),
        }
    });
    Plan {
        edits: Edits::new(),
        old_live: old_live(p, old, &live),
        records,
        unpack: Some((dir, b.files.clone())),
        archive,
        live,
        module: record.module.clone(),
        remove_after,
    }
}

// ---- feature graphics (zone-link 0.29.0) ----------------------------------------

/// Why a feature that wears pictures in an arena has no graphics file there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unbuilt {
    /// An owner file in the arena has the file's name (an older one, from
    /// before 0.29.0).
    OwnerFile,
    /// A feature listed before it there has a graphics file of the same
    /// entry name (0.47.0).
    EntryName,
    /// Its pictures add up to more than 7 MiB (0.45.0).
    TooLarge,
}

/// Where one picture of a graphics file comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GfxSource {
    /// The arena's pick: the kept picture with this SHA-256.
    Pick(graphics::Pick),
    /// The slot's stock picture, a path in the feature's unpacked bundle.
    Stock(String),
}

/// One feature's graphics file in one arena, as the records decide it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GfxFile {
    /// The first name, in name order, of the arenas that read the folder
    /// the file goes in: for messages.
    arena: String,
    /// The base name of those arenas (`arena::basename`): one file per
    /// feature for all of them.
    base: String,
    /// Their folder, where the file goes.
    dir: PathBuf,
    id: String,
    version: String,
    /// `zlgfx-<16 hex digits>.lvz`.
    name: String,
    /// The pictures it holds, in slot order.
    pictures: Vec<(String, graphics::Kind, GfxSource)>,
    /// What they add up to.
    total: u64,
    unbuilt: Option<Unbuilt>,
}

impl GfxFile {
    /// Whether the zone builds this file: it has pictures and nothing keeps
    /// it out.
    fn built(&self) -> bool {
        !self.pictures.is_empty() && self.unbuilt.is_none()
    }

    fn path(&self) -> PathBuf {
        self.dir.join(&self.name)
    }
}

/// A record's graphics slots: those it keeps, or for a record from before
/// this zone built graphics files, its installed bundle's.
fn slots_of(p: &Paths, r: &Record) -> Vec<bundle::GraphicsSlot> {
    match &r.graphics_slots {
        Some(s) => s.clone(),
        None => installed_bundle(p, r, None)
            .map(|b| b.feature.graphics_slots)
            .unwrap_or_default(),
    }
}

/// The size of a stock picture of feature `r`: from `pending`, the bundle an
/// op is checking and has not unpacked yet, when it is that version; else
/// from its unpacked folder.
fn stock_size(p: &Paths, r: &Record, path: &str, pending: Option<&CheckedBundle>) -> u64 {
    if let Some(b) = pending.filter(|b| b.feature.id == r.id && b.feature.version == r.version) {
        return b.files.get(path).map_or(0, |d| d.len() as u64);
    }
    std::fs::metadata(p.unpacked(&r.id, &r.version).join(path)).map_or(0, |m| m.len())
}

/// The folders a feature with graphics slots runs in, by the base name of
/// the arenas that read each (`arena::basename`), with the names of those
/// arenas: each arena-scope feature's arenas, and for a zone-scope one
/// every arena the zone has. Arenas named alike (`turf`, `turf2`; `0`, `1`)
/// read one folder, so they share one graphics file per feature.
fn gfx_folders(
    zone: &Zone,
    p: &Paths,
    slots: &BTreeMap<String, Vec<bundle::GraphicsSlot>>,
    records: &Records,
    public: bool,
) -> BTreeMap<String, BTreeSet<String>> {
    let with = || {
        records
            .values()
            .filter(|r| slots.get(&r.id).is_some_and(|s| !s.is_empty()))
    };
    let mut names: BTreeSet<String> = with().flat_map(|r| r.arenas.iter().cloned()).collect();
    if with().any(|r| r.scope == "zone") {
        names.extend(existing_arenas(zone, p));
        if public {
            names.insert("0".to_owned());
        }
    }
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for n in names {
        out.entry(crate::arena::basename(&n)).or_default().insert(n);
    }
    out
}

/// The folder the graphics files of the arenas with base name `base` go
/// in: theirs, `arenas/<base>/`, when it has an `arena.conf`; for the
/// public arenas, `arenas/(public)/` even without one, since they run the
/// zone's features wherever their configuration is read from. `None` for
/// other arenas with no folder of their own.
fn gfx_dir(zone: &Zone, base: &str) -> Option<PathBuf> {
    if base == crate::arena::PUBLIC_BASENAME {
        crate::modules::arenaown::owner::stage_dir(zone, "0")
    } else {
        crate::modules::arenaown::owner::arena_dir(zone, base)
    }
}

/// The features that run in `arena`, and in every arena that reads its
/// folder (`arena::basename`), by the order they were first installed
/// there (`owner_order`; a feature placed there by staff, which has none,
/// after those, by id).
fn running_in<'a>(records: &'a Records, arena: &str) -> Vec<&'a Record> {
    let base = crate::arena::basename(arena);
    let here = |a: &String| crate::arena::basename(a) == base;
    let mut v: Vec<&Record> = records
        .values()
        .filter(|r| r.scope == "zone" || r.arenas.iter().any(here))
        .collect();
    v.sort_by(|a, b| {
        let at = |r: &Record| {
            r.owner_order
                .iter()
                .filter(|(a, _)| here(a))
                .map(|(_, n)| *n)
                .min()
                .unwrap_or(u64::MAX)
        };
        at(a).cmp(&at(b)).then_with(|| a.id.cmp(&b.id))
    });
    v
}

/// A feature's picks in the folder of arenas with base name `base`: those
/// kept under the arena of its own name, else under the first, in name
/// order, of the arenas that read it.
fn picks_in<'a>(r: &'a Record, base: &str) -> Option<&'a BTreeMap<String, graphics::Pick>> {
    r.graphics.get(base).or_else(|| {
        r.graphics
            .iter()
            .find(|(a, _)| crate::arena::basename(a) == base)
            .map(|(_, m)| m)
    })
}

/// The names of the arena's owner files: an older one may have a graphics
/// file's name.
fn owner_file_names(dir: &Path) -> BTreeSet<String> {
    crate::modules::arenaown::owner::load(dir)
        .files
        .into_iter()
        .map(|f| f.name)
        .collect()
}

/// Every graphics file the records decide, built or not, for each folder a
/// feature with slots runs in: one per feature and folder, however many
/// arenas read it; in name order of the folders' base names, and in each
/// by the order the features were first installed there.
/// `pending` is a bundle an op is checking, not unpacked yet.
fn gfx_plan(
    zone: &Zone,
    p: &Paths,
    records: &Records,
    pending: Option<&CheckedBundle>,
) -> Vec<GfxFile> {
    gfx_plan_in(zone, p, records, pending, false)
}

/// [`gfx_plan`], with `public` the public arenas' folder too even when no
/// public arena runs and it has no `arena.conf`: what such an arena would
/// read if it were made now.
fn gfx_plan_in(
    zone: &Zone,
    p: &Paths,
    records: &Records,
    pending: Option<&CheckedBundle>,
    public: bool,
) -> Vec<GfxFile> {
    let slots: BTreeMap<String, Vec<bundle::GraphicsSlot>> = records
        .values()
        .map(|r| (r.id.clone(), slots_of(p, r)))
        .collect();
    let mut out = Vec::new();
    for (base, names) in gfx_folders(zone, p, &slots, records, public) {
        let Some(dir) = gfx_dir(zone, &base) else {
            continue;
        };
        let Some(arena) = names.first().cloned() else {
            continue;
        };
        let owner_files = owner_file_names(&dir);
        let here: Vec<(&Record, &[bundle::GraphicsSlot])> = running_in(records, &base)
            .into_iter()
            .filter_map(|r| {
                let s = slots.get(&r.id)?;
                (!s.is_empty()).then_some((r, s.as_slice()))
            })
            .collect();
        for (k, (r, s)) in here.iter().enumerate() {
            let others: Vec<graphics::Running<'_>> = here
                .iter()
                .filter(|(o, _)| o.id != r.id)
                .map(|(o, os)| graphics::Running {
                    id: &o.id,
                    slots: os,
                })
                .collect();
            let left = graphics::left_out(s, &others);
            let none = BTreeMap::new();
            let picks = picks_in(r, &base).unwrap_or(&none);
            let wearing = graphics::wearing(s, picks, &left);
            let total = graphics::total(&wearing, |path| stock_size(p, r, path, pending));
            let pictures: Vec<(String, graphics::Kind, GfxSource)> = wearing
                .iter()
                .filter_map(|(slot, src)| {
                    let kind = src.kind()?;
                    let source = match src {
                        graphics::Source::Pick(pk) => GfxSource::Pick((*pk).clone()),
                        graphics::Source::Stock(path) => GfxSource::Stock((*path).to_owned()),
                    };
                    Some((slot.id.clone(), kind, source))
                })
                .collect();
            let name = graphics::file_name(&r.id);
            // the features listed before it there: the first of two with the
            // same entry name builds
            let before: Vec<graphics::Running<'_>> = here[..k]
                .iter()
                .map(|(o, os)| graphics::Running {
                    id: &o.id,
                    slots: os,
                })
                .collect();
            let unbuilt = if owner_files.contains(&name) {
                Some(Unbuilt::OwnerFile)
            } else if graphics::entry_name_clash(&r.id, &before).is_some() {
                Some(Unbuilt::EntryName)
            } else if !graphics::within_limit(total) {
                Some(Unbuilt::TooLarge)
            } else {
                None
            };
            out.push(GfxFile {
                arena: arena.clone(),
                base: base.clone(),
                dir: dir.clone(),
                id: r.id.clone(),
                version: r.version.clone(),
                name,
                pictures,
                total,
                unbuilt,
            });
        }
    }
    out
}

/// The bytes of a graphics file the records decide to build: its pictures
/// read from the store and the feature's unpacked bundle, built as
/// [`graphics::build`] builds them. `None` when a picture can't be read or
/// the file would not pass the graphics file check.
fn gfx_bytes(
    p: &Paths,
    records: &Records,
    f: &GfxFile,
    unpack: Option<&Unpack>,
) -> Option<Vec<u8>> {
    let r = records.get(&f.id)?;
    let slots = slots_of(p, r);
    let dir = p.unpacked(&f.id, &f.version);
    // the op's own bundle is unpacked after its writes are worked out
    let pending = unpack.filter(|(d, _)| *d == dir).map(|(_, files)| files);
    let mut data: Vec<(&bundle::GraphicsSlot, graphics::Kind, Vec<u8>)> = Vec::new();
    for (slot_id, kind, source) in &f.pictures {
        let slot = slots.iter().find(|s| &s.id == slot_id)?;
        let bytes = match source {
            GfxSource::Pick(pk) => std::fs::read(graphics::picture_path(&p.pictures(), pk)).ok()?,
            GfxSource::Stock(path) => match pending {
                Some(files) => files.get(path)?.clone(),
                None => std::fs::read(dir.join(path)).ok()?,
            },
        };
        data.push((slot, *kind, bytes));
    }
    let pictures: Vec<graphics::Picture<'_>> = data
        .iter()
        .map(|(slot, kind, bytes)| graphics::Picture {
            slot,
            kind: *kind,
            data: bytes,
        })
        .collect();
    graphics::build(&f.id, &pictures)
}

/// Tells the operator why a feature's graphics file in an arena is not
/// built.
fn gfx_warn(f: &GfxFile) {
    let why = match f.unbuilt {
        Some(Unbuilt::OwnerFile) => "an owner file in the arena has its name",
        Some(Unbuilt::EntryName) => {
            "another feature listed before it there has a graphics file the arena's entry listing could not tell from it"
        }
        Some(Unbuilt::TooLarge) => "its pictures add up to more than 7 MiB",
        None => "its pictures could not be read or built",
    };
    tracing::warn!(target: "features", feature = f.id, arena = f.arena, file = f.name, total = f.total, "the zone does not build this graphics file: {why}");
}

/// The graphics files that change when the records go from `old` to
/// `records`: each file the new records build whose pictures differ from
/// what `old` built there, or that is not on disk, with its bytes; and
/// `None` for each `zlgfx-` level file in an arena folder that they do not
/// build. Files the records keep out are logged for the operator when that
/// is new.
///
/// `outside` is for a build outside any op: then every file the records
/// keep out is logged.
fn gfx_writes(
    zone: &Zone,
    p: &Paths,
    records: &Records,
    old: &Records,
    outside: bool,
    unpack: Option<&Unpack>,
) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    let new = gfx_plan(zone, p, records, None);
    let before = gfx_plan(zone, p, old, None);
    let mut out = Vec::new();
    let mut keep: BTreeSet<PathBuf> = BTreeSet::new();
    let mut dirs: BTreeSet<PathBuf> = before.iter().map(|f| f.dir.clone()).collect();
    // the public arenas' folder may hold a file from when one ran
    dirs.extend(gfx_dir(zone, crate::arena::PUBLIC_BASENAME).filter(|d| d.is_dir()));
    for f in &new {
        dirs.insert(f.dir.clone());
        let same = before.iter().any(|b| b == f);
        if !f.built() {
            if f.unbuilt.is_some() && !f.pictures.is_empty() && (outside || !same) {
                gfx_warn(f);
            }
            continue;
        }
        let path = f.path();
        if same && path.is_file() {
            keep.insert(path);
            continue;
        }
        match gfx_bytes(p, records, f, unpack) {
            Some(bytes) => {
                if std::fs::read(&path).ok().as_deref() != Some(bytes.as_slice()) {
                    out.push((path.clone(), Some(bytes)));
                }
                keep.insert(path);
            }
            None => gfx_warn(f),
        }
    }
    for dir in dirs {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let path = e.path();
            if graphics::is_reserved(&name)
                && name.ends_with(".lvz")
                && path.is_file()
                && !keep.contains(&path)
            {
                out.push((path, None));
            }
        }
    }
    out
}

/// The graphics files the zone builds for the arena `name` (a running
/// arena's name), in the folder it reads (`arena::basename`), in listing
/// order: by the order their features were first
/// installed there. Those not on disk are left out. Each path has the file
/// name after its last `/`.
pub fn graphics_files(zone: &Zone, name: &str) -> Vec<PathBuf> {
    graphics_by_base(zone)
        .remove(&crate::arena::basename(name))
        .unwrap_or_default()
}

/// [`graphics_files`] for every folder (`arena::basename`) that has any,
/// from one plan. The public arenas' folder is planned as though a public
/// arena ran: one can be made at any time, and reads it then, so what it
/// would serve is known before it is made.
pub fn graphics_by_base(zone: &Zone) -> BTreeMap<String, Vec<PathBuf>> {
    let mut out: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    // a zone without the features module has none
    if zone.res.get::<Store>().is_none() {
        return out;
    }
    let p = paths(zone);
    let Ok(records) = store::read_records(&p) else {
        return out;
    };
    for f in gfx_plan_in(zone, &p, &records, None, true)
        .into_iter()
        .filter(|f| f.built() && f.path().is_file())
    {
        // joined with '/', as a level file on the search path is: a download
        // is named after the last '/' alone (ASSS), on every platform
        let mut path = f.dir.into_os_string();
        path.push("/");
        path.push(&f.name);
        out.entry(f.base).or_default().push(PathBuf::from(path));
    }
    out
}

/// Whether an op's journal is on disk: what the store's files hold may
/// still be rolled back.
pub fn op_under_way(zone: &Zone) -> bool {
    zone.res.get::<Store>().is_some() && paths(zone).journal().exists()
}

/// Whether a feature op under way (or one a crash left, not rolled back
/// yet) holds `file` in its journal: a rollback would put the file back as
/// it was before the op, so nothing else may write it meanwhile. An op
/// that clears a module's section holds the arena owner's files
/// (zone-link 0.27.0, Applying). A journal written only in part holds
/// nothing: its op changed nothing.
pub fn journal_holds(zone: &Zone, file: &Path) -> bool {
    if !op_under_way(zone) {
        return false;
    }
    match store::read_journal(&paths(zone)) {
        store::Found::Whole(j) => j.snapshot.iter().any(|s| s.path == file),
        store::Found::Partial | store::Found::None => false,
    }
}

/// `file_too_large` (0.45.0): the first arena, in name order, where a
/// graphics file the op would build, one that `old` did not decide the
/// same, holds pictures adding up to more than 7 MiB.
fn gfx_too_large(
    zone: &Zone,
    p: &Paths,
    records: &Records,
    old: &Records,
    stage: Option<&'static str>,
    pending: Option<&CheckedBundle>,
) -> Result<(), OpError> {
    let before = gfx_plan(zone, p, old, None);
    let over = gfx_plan(zone, p, records, pending)
        .into_iter()
        .filter(|f| f.unbuilt == Some(Unbuilt::TooLarge) && !f.pictures.is_empty())
        .filter(|f| !before.iter().any(|b| b == f))
        .map(|f| f.arena)
        .min();
    match over {
        None => Ok(()),
        Some(arena) => {
            let mut e = OpError::new(
                "file_too_large",
                stage,
                format!(
                    "The graphics file in arena {arena} would hold more than 7 MiB of pictures."
                ),
            );
            e.detail.arena = Some(arena);
            Err(e)
        }
    }
}

/// Writes the config files the store manages as the installed records
/// say, and reloads: for tests and the conformance vectors, which set
/// records up by hand.
#[doc(hidden)]
pub fn render_records(zone: &mut Zone) -> std::io::Result<()> {
    let p = paths(zone);
    let records = store::read_records(&p)?;
    let writes = render(zone, &p, &records, &Edits::new(), None)?;
    let stores = store_files(zone, writes.iter().map(|(path, _)| path.clone()));
    for (path, bytes) in writes {
        match bytes {
            Some(b) => store::write_durably(&path, &b)?,
            None => match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            },
        }
    }
    arenaman::reload_config(zone);
    sync_grants(zone, &records);
    packsettings::reload(zone, &stores);
    Ok(())
}

/// The config files the store manages, with their new bytes (`None`:
/// remove the file), for those that change; and the records file.
///
/// `unpack` is the op's bundle when it is not unpacked yet: its stock
/// pictures are read from it for the graphics files.
fn render(
    zone: &Zone,
    p: &Paths,
    records: &Records,
    edits: &Edits,
    unpack: Option<&Unpack>,
) -> std::io::Result<Vec<(PathBuf, Option<Vec<u8>>)>> {
    let mut out = render_conf(zone, p, records, edits, true)?;
    // the graphics files (zone-link 0.29.0): rebuilt in the transaction
    // of every change to a feature's pictures in an arena, removed with it
    let old = store::read_records(p)?;
    out.extend(gfx_writes(zone, p, records, &old, false, unpack));
    let new = store::records_bytes(records);
    let current = std::fs::read(p.records()).ok();
    if new != current {
        out.push((p.records(), new));
    }
    Ok(out)
}

/// [`render`]'s config files, and with `stores` the stores' files, without
/// the graphics files or the records file: what the zone's configuration
/// will read once an op's writes are made. Builds no pictures. Only the
/// stores' files read pack settings files, so without `stores` nothing is
/// logged for one that can't be read, and an op that renders twice logs it
/// once.
fn render_conf(
    zone: &Zone,
    p: &Paths,
    records: &Records,
    edits: &Edits,
    stores: bool,
) -> std::io::Result<Vec<(PathBuf, Option<Vec<u8>>)>> {
    let src = zone.cfg.source();
    let strip = Stripped(src);
    let mut out = Vec::new();
    let pushed: std::cell::RefCell<BTreeSet<PathBuf>> = Default::default();
    let mut push = |path: PathBuf, lines: Vec<(String, String, String)>| -> std::io::Result<()> {
        pushed.borrow_mut().insert(path.clone());
        let current = match std::fs::read(&path) {
            Ok(b) => Some(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let base = match edits.get(&path) {
            Some(b) => b.clone(),
            None => conf::strip(current.as_deref().unwrap_or_default()),
        };
        let new = conf::with_block(&base, &lines);
        let new = (!(new.is_empty() && current.as_ref().is_none_or(|c| conf::strip(c).is_empty())))
            .then_some(new);
        if new != current {
            out.push((path, new));
        }
        Ok(())
    };
    let pack_of = |r: &Record| {
        r.pack
            .as_ref()
            .map(|pk| (pk.id.clone(), pk.version.clone(), pk.required))
    };
    // global: every feature pack is in the catalogue
    let global_path = zone.cfg.global().path().to_path_buf();
    let gbase = ConfigFile::load(&strip, None, "global.conf");
    let gget = |k: &str| {
        gbase
            .as_ref()
            .and_then(|g| g.get("Packs", k))
            .unwrap_or("")
            .to_string()
    };
    let taken: Vec<String> = conf::pack_ids(&gget("Required"))
        .into_iter()
        .chain(conf::pack_ids(&gget("Optional")))
        .collect();
    // a pack that only owner arenas list is offered as theirs, never in the
    // zone's list (zone-link 0.5.0, arena-only packs)
    let packs: Vec<(String, String)> = records
        .values()
        .filter(|r| !r.arena_only_pack())
        .filter_map(pack_of)
        .map(|(i, v, _)| (i, v))
        .collect();
    let mut glines = Vec::new();
    let optional = conf::add_packs(&gget("Optional"), &packs, &taken);
    if optional != gget("Optional").trim() && !packs.iter().all(|(i, _)| taken.contains(i)) {
        glines.push(("Packs".into(), "Optional".into(), optional));
    }
    push(global_path, glines)?;
    // arenas
    let zone_recs: Vec<&Record> = records.values().filter(|r| r.scope == "zone").collect();
    for n in conf_arenas(p).into_iter().chain(
        // (default) gets lines even before it has a file
        (!arena_conf(p, "(default)").is_file() && !zone_recs.is_empty())
            .then(|| "(default)".to_string()),
    ) {
        let path = arena_conf(p, &n);
        let base = ConfigFile::load(&strip, Some(&n), "arena.conf").filter(|_| path.is_file());
        let get = |s: &str, k: &str| {
            base.as_ref()
                .and_then(|b| b.get(s, k))
                .unwrap_or("")
                .to_string()
        };
        let is_default = n == "(default)";
        let arena_recs: Vec<&Record> = records.values().filter(|r| r.arenas.contains(&n)).collect();
        let mut lines = Vec::new();
        let reach = |own: bool| -> Vec<&Record> {
            if is_default {
                zone_recs.clone()
            } else if own || !arena_recs.is_empty() {
                zone_recs.iter().chain(arena_recs.iter()).copied().collect()
            } else {
                Vec::new()
            }
        };
        let runs_here = reach(conf::sets_own(&path, "Lua", "Modules"));
        for r in &runs_here {
            lines.push((
                String::new(),
                String::new(),
                format!("feature {} {}", r.id, r.version),
            ));
        }
        let mods: Vec<String> = runs_here.iter().filter_map(|r| r.module.clone()).collect();
        if !mods.is_empty() {
            let v = conf::add_modules(&get("Lua", "Modules"), &mods);
            if v != get("Lua", "Modules").trim() {
                lines.push(("Lua".into(), "Modules".into(), v));
            }
        }
        // data-only NPC packs: their folders after the arena's own packs,
        // those already listed where they are (the first pack names the
        // arena's progress) and a newly added one after them
        let listed: Vec<String> = ConfigFile::load(src, Some(&n), "arena.conf")
            .and_then(|c| c.get("Npc", "Packs").map(str::to_owned))
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let mut npc_dirs: Vec<(usize, String)> = reach(conf::sets_own(&path, "Npc", "Packs"))
            .iter()
            .filter_map(|r| {
                let at = format!("features/{}/", r.id);
                let place = listed.iter().position(|d| d.starts_with(&at));
                r.npc_pack_dir().map(|d| (place.unwrap_or(usize::MAX), d))
            })
            .collect();
        npc_dirs.sort_by_key(|(place, _)| *place);
        let npc_dirs: Vec<String> = npc_dirs.into_iter().map(|(_, d)| d).collect();
        if !npc_dirs.is_empty() {
            let own = get("Npc", "Packs");
            let mut v: Vec<&str> = own.split_whitespace().collect();
            for d in &npc_dirs {
                if !v.contains(&d.as_str()) {
                    v.push(d);
                }
            }
            let v = v.join(" ");
            if v != get("Npc", "Packs").trim() {
                lines.push(("Npc".into(), "Packs".into(), v));
            }
        }
        let own_packs = conf::sets_own(&path, "Packs", "Required")
            || conf::sets_own(&path, "Packs", "Optional");
        let reached = reach(own_packs);
        let taken: Vec<String> = conf::pack_ids(&get("Packs", "Required"))
            .into_iter()
            .chain(conf::pack_ids(&get("Packs", "Optional")))
            .collect();
        for (key, required) in [("Required", true), ("Optional", false)] {
            // an owner arena lists a feature's pack Optional, always
            let list: Vec<(String, String)> = reached
                .iter()
                .filter_map(|r| {
                    pack_of(r).map(|(i, v, req)| (i, v, req && !r.owner_arenas.contains(&n)))
                })
                .filter(|(_, _, req)| *req == required)
                .map(|(i, v, _)| (i, v))
                .filter(|(i, _)| !taken.contains(i))
                .collect();
            if !list.is_empty() {
                lines.push((
                    "Packs".into(),
                    key.into(),
                    conf::add_packs(&get("Packs", key), &list, &taken),
                ));
            }
        }
        let target = if is_default { "zone" } else { n.as_str() };
        for r in records.values() {
            if let Some(m) = &r.module
                && r.settings.contains_key(target)
            {
                // a pack choice goes to the pack's store, not the module
                for (k, v) in r.module_settings(target) {
                    lines.push((m.clone(), k, v));
                }
            }
        }
        push(path, lines)?;
    }
    // an edited file the loop above did not write: a new arena file
    for path in edits.keys() {
        if !pushed.borrow().contains(path) {
            push(path.clone(), Vec::new())?;
        }
    }
    if stores {
        out.extend(store_writes(zone, p, records, edits)?);
    }
    Ok(out)
}

/// Each arena's pack choices, as `feature.<key>` keys of its pack's settings
/// store (zone-link 0.9.0, Pack choices in the store), and the zone packs'
/// look values (zone-link 0.23.0, Zone packs): the store files that
/// change, for the arenas of the zone's configuration, the running arenas
/// and those the features name. A key whose choice is unset is deleted,
/// and so are the keys of a feature that is gone. `edits` are config files'
/// new own text, read in place of the files.
fn store_writes(
    zone: &Zone,
    p: &Paths,
    records: &Records,
    edits: &Edits,
) -> std::io::Result<Vec<(PathBuf, Option<Vec<u8>>)>> {
    let old = store::read_records(p)?;
    store_writes_for(zone, p, records, &old, existing_arenas(zone, p), edits)
}

/// The arenas the zone has: those of its configuration (by folder,
/// `(default)` left out) and the running ones.
fn existing_arenas(zone: &Zone, p: &Paths) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = conf_arenas(p)
        .into_iter()
        .filter(|n| n != "(default)")
        .collect();
    names.extend(zone.arenas.iter().map(|a| a.name.clone()));
    names
}

/// [`store_writes`] for the arenas `names`, and those the features name.
fn store_writes_for(
    zone: &Zone,
    p: &Paths,
    records: &Records,
    old: &Records,
    mut names: BTreeSet<String>,
    edits: &Edits,
) -> std::io::Result<Vec<(PathBuf, Option<Vec<u8>>)>> {
    let Some(dir) = packsettings::store_dir(zone) else {
        return Ok(Vec::new());
    };
    let with_choices = || {
        records
            .values()
            .chain(old.values())
            .filter(|r| !r.pack_choices.is_empty())
    };
    let mut packs: BTreeSet<String> = with_choices()
        .filter_map(|r| r.pack.as_ref().map(|pk| pk.id.clone()))
        .collect();
    // stores that must be written: the feature pack choices', and those a
    // configure_zone_pack changes: the pack's in each arena reading the
    // edited file (every arena for the zone's)
    let choice_packs = packs.clone();
    let mut must_write: BTreeSet<(Option<String>, String)> = BTreeSet::new();
    let zone_file = look_file(p, "zone");
    for (path, text) in edits {
        let before = own_text(path, &Edits::new());
        let mut in_file = conf::look_packs(text);
        in_file.extend(conf::look_packs(&before));
        let base = (*path != zone_file).then(|| {
            names
                .iter()
                .find(|n| look_file(p, n) == *path)
                .map(|n| crate::arena::basename(n))
                .unwrap_or_default()
        });
        for pk in in_file {
            if conf::look_values(text, &pk) != conf::look_values(&before, &pk) {
                must_write.insert((base.clone(), pk));
            }
        }
    }
    let must = |base: &str, pack: &String| {
        choice_packs.contains(pack)
            || must_write.contains(&(None, pack.clone()))
            || must_write.contains(&(Some(base.to_string()), pack.clone()))
    };
    // the zone packs, and every pack the zone keeps look values for: a
    // pack off the list keeps its values, and its keys are deleted
    let zone_packs = zone_packs(zone);
    let zone_text = own_text(&look_file(p, "zone"), edits);
    let mut base_texts: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for n in &names {
        let base = crate::arena::basename(n);
        base_texts
            .entry(base)
            .or_insert_with(|| own_text(&look_file(p, n), edits));
    }
    packs.extend(zone_packs.iter().map(|z| z.pack_id.clone()));
    packs.extend(conf::look_packs(&zone_text));
    for t in base_texts.values() {
        packs.extend(conf::look_packs(t));
    }
    if packs.is_empty() {
        return Ok(Vec::new());
    }
    names.extend(with_choices().flat_map(|r| r.arenas.iter().cloned()));
    let mut want: BTreeMap<(String, String), BTreeMap<String, String>> = BTreeMap::new();
    for n in &names {
        let base = crate::arena::basename(n);
        for pack in &packs {
            want.entry((base.clone(), pack.clone())).or_default();
        }
        // a zone pack's values, where no feature with its pack runs
        for zp in &zone_packs {
            // by base name: arenas named alike share one store, and a
            // feature's look is never mixed with the zone pack's there
            let featured = records.values().any(|r| {
                r.pack.as_ref().is_some_and(|pk| pk.id == zp.pack_id)
                    && (r.scope == "zone"
                        || r.arenas.iter().any(|a| crate::arena::basename(a) == base))
            });
            if featured {
                continue;
            }
            let own = base_texts
                .get(&base)
                .map(|t| conf::look_values(t, &zp.pack_id))
                .unwrap_or_default();
            let keys = zone_pack_keys(zp, &conf::look_values(&zone_text, &zp.pack_id), &own);
            want.entry((base.clone(), zp.pack_id.clone()))
                .or_default()
                .extend(keys);
        }
        for r in records.values().filter(|r| !r.pack_choices.is_empty()) {
            let Some(pk) = &r.pack else { continue };
            if r.scope != "zone" && !r.arenas.contains(n) {
                continue;
            }
            let values = merged(r.settings.get("zone"), r.settings.get(n));
            let keys = want.entry((base.clone(), pk.id.clone())).or_default();
            for (k, c) in &r.pack_choices {
                // a point or path as the store writes it (pack-settings 0.3.0)
                if let Some(v) = values
                    .iter()
                    .find(|(vk, _)| vk.eq_ignore_ascii_case(k))
                    .and_then(|(_, v)| c.canonical(v))
                {
                    keys.insert(c.store_key(k), v);
                }
            }
        }
    }
    let mut out = Vec::new();
    for ((base, pack), keys) in want {
        let path = packsettings::settings_path(&dir, &base, &pack);
        let Some(current) = packsettings::read_file(&path) else {
            // a zone pack's store alone is left as it is, so it fails no
            // other op; one this op must write fails it
            if !must(&base, &pack) {
                tracing::error!(target: "features", file = %path.display(), "the pack settings file can't be read; its look values are not written");
                continue;
            }
            // the answer names the arena and the pack, never the path
            let why =
                format!("the pack settings file for arena {base} and pack {pack} can't be read");
            tracing::warn!(target: "features", file = %path.display(), "{why}");
            return Err(std::io::Error::other(why));
        };
        if let Some(bytes) = packsettings::zone_store_bytes(&current, &keys) {
            out.push((path, Some(bytes)));
        }
    }
    Ok(out)
}

/// An arena the zone creates (or loads) after the feature ops: the pack
/// choice keys that apply to it go into its packs' stores now, as an op
/// would write them, journaled. While an op applies, the arena waits for it
/// to finish; while the zone is blocked, it waits for the next op.
pub fn arena_keys(zone: &mut Zone, name: &str) {
    if let Some(s) = zone.res.get_mut::<Store>()
        && s.pending.is_some()
    {
        s.late.insert(name.to_string());
        return;
    }
    let p = paths(zone);
    if store::is_blocked(&p) || p.journal().exists() {
        return;
    }
    if let Err(e) = write_arena_keys(zone, &p, name) {
        tracing::error!(target: "features", arena = name, "can't write the pack choice keys: {e}");
    }
}

fn write_arena_keys(zone: &mut Zone, p: &Paths, name: &str) -> std::io::Result<()> {
    write_keys(zone, p, name, BTreeSet::from([name.to_string()]))
}

/// The zone keys of the arenas `names` written into their stores, as an op
/// would write them, journaled under id `id`.
fn write_keys(
    zone: &mut Zone,
    p: &Paths,
    id: &str,
    names: BTreeSet<String>,
) -> std::io::Result<()> {
    let records = store::read_records(p)?;
    let mut writes = store_writes_for(zone, p, &records, &records, names, &Edits::new())?;
    // a feature's graphics files in an arena made later (zone-link 0.29.0)
    writes.extend(gfx_writes(zone, p, &records, &records, true, None));
    write_outside(zone, p, "arena_keys", id, writes)
}

/// When the zone starts (zone-link 0.29.0): each record from before this
/// zone built graphics files gets its bundle's graphics slots, and every
/// graphics file the records decide that is not on disk is built, outside
/// any op, journaled as an op's writes are. One whose pictures add up to
/// more than 7 MiB is not built, and the log says so.
pub fn start_graphics(zone: &mut Zone) {
    let p = paths(zone);
    if store::is_blocked(&p) || p.journal().exists() {
        return;
    }
    let done = (|| {
        let old = store::read_records(&p)?;
        let mut records = old.clone();
        for r in records.values_mut().filter(|r| r.graphics_slots.is_none()) {
            match installed_bundle(&p, r, None) {
                Ok(b) => r.graphics_slots = Some(b.feature.graphics_slots),
                // looked up again at the next start
                Err(e) => {
                    tracing::warn!(target: "features", feature = r.id, "can't read the installed bundle for its graphics slots: {}", e.message)
                }
            }
        }
        let mut writes = gfx_writes(zone, &p, &records, &records, true, None);
        if records != old {
            writes.push((p.records(), store::records_bytes(&records)));
        }
        write_outside(zone, &p, "graphics", "", writes)
    })();
    if let Err(e) = done {
        tracing::error!(target: "features", "can't build the graphics files: {e}");
    }
}

/// Writes made outside any op (an arena's keys, the graphics files),
/// journaled so that a failure, or a crash, puts back what was there.
fn write_outside(
    zone: &mut Zone,
    p: &Paths,
    op: &str,
    id: &str,
    writes: Vec<(PathBuf, Option<Vec<u8>>)>,
) -> std::io::Result<()> {
    if writes.is_empty() {
        return Ok(());
    }
    let stores = store_files(zone, writes.iter().map(|(path, _)| path.clone()));
    let journal = Journal {
        op: op.into(),
        id: id.to_string(),
        snapshot: snapshot(&writes)?,
        live: Vec::new(),
        added_dirs: Vec::new(),
        added_archive: None,
        modules: Vec::new(),
        stores: stores.clone(),
    };
    // the graphics files as they are now are the settled ones
    crate::modules::mapnewsdl::hold_graphics(zone);
    store::write_journal(p, &journal)?;
    let written = writes.iter().try_for_each(|(path, bytes)| match bytes {
        Some(b) => store::write_durably(path, b),
        None => store::remove_durably(path),
    });
    if let Err(e) = written {
        // put back what was written; the journal stays if that fails too,
        // for the start to roll back
        undo(zone, p, &journal)?;
        return Err(e);
    }
    store::delete_journal(p)?;
    packsettings::reload(zone, &stores);
    // past rolling back: arenas serve the graphics files as written now
    crate::modules::mapnewsdl::settle_graphics(zone);
    Ok(())
}

/// The pack settings files among `paths`.
fn store_files(zone: &Zone, paths: impl Iterator<Item = PathBuf>) -> Vec<PathBuf> {
    match packsettings::store_dir(zone) {
        Some(dir) => paths.filter(|p| p.starts_with(&dir)).collect(),
        None => Vec::new(),
    }
}

fn snapshot(writes: &[(PathBuf, Option<Vec<u8>>)]) -> std::io::Result<Vec<Saved>> {
    writes
        .iter()
        .map(|(path, _)| {
            let old = match std::fs::read(path) {
                Ok(b) => Some(hex(&b)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            Ok(Saved {
                path: path.clone(),
                old,
            })
        })
        .collect()
}

fn from_hex(s: &str) -> std::io::Result<Vec<u8>> {
    (0..s.len())
        .step_by(2)
        .map(|i| {
            s.get(i..i + 2)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "bad hex in the journal")
                })
        })
        .collect()
}

/// The zone's write check, if any ([`super::WriteCheckSource`]).
fn write_check(zone: &Zone) -> Option<Arc<dyn super::WriteCheck>> {
    zone.res
        .get::<super::WriteCheckSource>()
        .map(|w| w.0.clone())
}

fn write_all(
    writes: &[(PathBuf, Option<Vec<u8>>)],
    check: &Option<Arc<dyn super::WriteCheck>>,
) -> std::io::Result<()> {
    for (path, bytes) in writes {
        if let Some(c) = check {
            c.check(path)?;
        }
        match bytes {
            Some(b) => store::write_durably(path, b)?,
            None => store::remove_durably(path)?,
        }
    }
    Ok(())
}

/// A bundle to unpack: its folder, and each file by its path in the bundle.
type Unpack = (PathBuf, BTreeMap<String, Vec<u8>>);

/// The installing stage: journal, then every change; then `starting`.
fn apply(zone: &mut Zone, p: Paths, mut tx: Tx, plan: Plan, finish: Done<()>) {
    let before = last_errors(zone, plan.module.as_deref());
    const STAGE: Option<&str> = Some("installing");
    stage(zone, "installing");
    let clears = store::read_records(&p)
        .map_err(|e| e.to_string())
        .and_then(|old| {
            let added = added_modules(zone, &p, &old, &plan.records, &plan.edits)?;
            section_clears(zone, &p, &added, &plan.edits)
        });
    let (edits, owner_writes, cleared) = match clears {
        Ok(v) => v,
        Err(e) => return fail(zone, &p, &tx, OpError::internal(STAGE, e), finish),
    };
    tx.cleared = cleared;
    let prepared = (|| {
        let mut writes = render(zone, &p, &plan.records, &edits, plan.unpack.as_ref())?;
        writes.extend(plan.archive.as_ref().and_then(|a| a.signature.clone()));
        writes.extend(owner_writes.into_iter().map(|(path, b)| (path, Some(b))));
        let old = store::read_records(&p)?;
        let mut modules: BTreeSet<String> = plan.live.iter().map(|(m, _)| m.clone()).collect();
        modules.extend(plan.module.clone());
        // configure_zone_pack's and set_arena_zone_pack's id is a pack's,
        // never a feature's
        let feature = !matches!(tx.op, "configure_zone_pack" | "set_arena_zone_pack");
        for r in [plan.records.get(&tx.id), old.get(&tx.id)]
            .into_iter()
            .filter(|_| feature)
            .flatten()
        {
            modules.extend(r.module.clone());
        }
        let journal = Journal {
            modules: modules.into_iter().collect(),
            op: tx.op.into(),
            id: tx.id.clone(),
            snapshot: snapshot(&writes)?,
            live: plan
                .old_live
                .iter()
                .map(|(m, from)| SavedLive {
                    module: m.clone(),
                    from: from.clone(),
                })
                .collect(),
            added_dirs: plan
                .unpack
                .iter()
                .map(|(d, _)| d.clone())
                // a new arena file's folder (a zone pack's look values)
                .chain(
                    edits
                        .keys()
                        .filter_map(|f| f.parent())
                        .filter(|d| !d.exists())
                        .map(Path::to_path_buf),
                )
                .collect(),
            added_archive: plan
                .archive
                .as_ref()
                .map(|a| a.path.clone())
                .filter(|a| !a.exists()),
            stores: store_files(zone, writes.iter().map(|(path, _)| path.clone())),
        };
        let looks = look_writes(zone, &p, &plan.records, &old, &writes);
        Ok::<_, std::io::Error>((writes, journal, looks))
    })();
    let (writes, journal, looks) = match prepared {
        Ok(v) => v,
        Err(e) => return fail(zone, &p, &tx, OpError::internal(STAGE, e), finish),
    };
    tx.looks = looks;
    // the graphics files as they are now are the settled ones
    crate::modules::mapnewsdl::hold_graphics(zone);
    if let Err(e) = store::write_journal(&p, &journal) {
        return fail(
            zone,
            &p,
            &tx,
            OpError::internal(STAGE, format!("can't write the journal: {e}")),
            finish,
        );
    }
    let changed = (|| {
        if let Some((dir, files)) = &plan.unpack {
            store::write_tree(dir, files)?;
        }
        if let Some(a) = &plan.archive
            && journal.added_archive.is_some()
        {
            store::write_durably(&a.path, &a.bytes)?;
        }
        for (m, from) in &plan.live {
            store::set_live(&p.live(m), from.as_deref())?;
        }
        write_all(&writes, &write_check(zone))
    })();
    sync_grants(zone, &plan.records);
    arenaman::reload_config(zone);
    let stores = store_files(zone, writes.iter().map(|(path, _)| path.clone()));
    packsettings::reload(zone, &stores);
    if let Err(e) = changed {
        let e = OpError::internal(STAGE, e);
        return roll_back(zone, &p, &tx, &journal, e, finish);
    }
    stage(zone, "starting");
    let Some(module) = plan.module.clone() else {
        return succeed(zone, &p, &tx, &plan.remove_after, finish);
    };
    let targets = running_with(zone, &module);
    if targets.is_empty() {
        return succeed(zone, &p, &tx, &plan.remove_after, finish);
    }
    let Some(owner) = zone.res.get::<Store>().map(|s| s.owner) else {
        return roll_back(
            zone,
            &p,
            &tx,
            &journal,
            OpError::internal(Some("starting"), "the features module is not loaded"),
            finish,
        );
    };
    let deadline = zone.now().0 + START_WAIT_TICKS;
    if let Some(s) = zone.res.get_mut::<Store>() {
        s.pending = Some(Pending {
            p,
            tx,
            journal,
            module,
            targets,
            before,
            deadline,
            remove_after: plan.remove_after,
            finish,
        });
    }
    // the host loads synchronously, so the first look usually answers
    if poll(zone) {
        zone.set_timer(owner, POLL_TICKS, POLL_TICKS, poll);
    }
}

/// An op in `starting`.
pub(super) struct Pending {
    p: Paths,
    tx: Tx,
    journal: Journal,
    module: String,
    targets: Vec<(ArenaId, String)>,
    /// Each running arena's last error for the module before the op.
    before: BTreeMap<ArenaId, Option<String>>,
    deadline: u64,
    remove_after: Vec<PathBuf>,
    finish: Done<()>,
}

/// The module's last error in each running arena that has it now.
fn last_errors(zone: &Zone, module: Option<&str>) -> BTreeMap<ArenaId, Option<String>> {
    let (Some(module), Some(status)) = (module, zone.res.get::<StatusSource>()) else {
        return BTreeMap::new();
    };
    let status = status.0.clone();
    running_with(zone, module)
        .into_iter()
        .filter_map(|(id, _)| status.state(zone, id, module).map(|s| (id, s.last_error)))
        .collect()
}

/// One look at the starting module; `true` while it should look again.
fn poll(zone: &mut Zone) -> bool {
    let Some(pending) = zone.res.get_mut::<Store>().and_then(|s| s.pending.take()) else {
        return false;
    };
    let status = zone.res.get::<StatusSource>().map(|s| s.0.clone());
    let Some(status) = status else {
        let mut e = OpError::new(
            "start_failed",
            Some("starting"),
            "This zone has no way to tell whether a Lua module started (no module status), so it does not start modules in running arenas.",
        );
        e.detail.arena = pending.targets.first().map(|(_, n)| n.clone());
        finish_pending(zone, pending, Err(e));
        return false;
    };
    let mut waiting = None;
    for (id, name) in &pending.targets {
        match status.state(zone, *id, &pending.module) {
            // the host keeps a module's last error across reloads, so an
            // error is this start's only when it differs from before
            Some(ModuleState {
                running,
                last_error,
            }) if running && last_error == pending.before.get(id).cloned().flatten() => {}
            Some(ModuleState { last_error, .. }) => {
                let why = last_error.unwrap_or_else(|| "the module is not running".into());
                let mut e = OpError::new(
                    "start_failed",
                    Some("starting"),
                    format!("The module did not start in arena {name}: {why}"),
                );
                e.detail.arena = Some(name.clone());
                finish_pending(zone, pending, Err(e));
                return false;
            }
            _ => {
                waiting.get_or_insert_with(|| name.clone());
            }
        }
    }
    match waiting {
        None => {
            finish_pending(zone, pending, Ok(()));
            false
        }
        Some(name) if zone.now().0 >= pending.deadline => {
            let mut e = OpError::new(
                "start_failed",
                Some("starting"),
                format!("The module did not report running in arena {name} within 10 seconds."),
            );
            e.detail.arena = Some(name);
            finish_pending(zone, pending, Err(e));
            false
        }
        Some(_) => {
            if let Some(s) = zone.res.get_mut::<Store>() {
                s.pending = Some(pending);
            }
            true
        }
    }
}

fn finish_pending(zone: &mut Zone, pending: Pending, result: Result<(), OpError>) {
    let Pending {
        p,
        tx,
        journal,
        remove_after,
        finish,
        ..
    } = pending;
    match result {
        Ok(()) => succeed(zone, &p, &tx, &remove_after, finish),
        Err(e) => roll_back(zone, &p, &tx, &journal, e, finish),
    }
    // the arenas that came while it applied
    let late = zone
        .res
        .get_mut::<Store>()
        .map(|s| std::mem::take(&mut s.late))
        .unwrap_or_default();
    for name in late {
        arena_keys(zone, &name);
    }
}

/// The `look.` keys each store write changes, by the arena base name and
/// pack the store is for: the arenas and packs [`store_writes`] writes for,
/// before the op and after it.
fn look_writes(
    zone: &Zone,
    p: &Paths,
    records: &Records,
    old: &Records,
    writes: &[(PathBuf, Option<Vec<u8>>)],
) -> Vec<(String, String, Vec<String>)> {
    let Some(dir) = packsettings::store_dir(zone) else {
        return Vec::new();
    };
    let all = || records.values().chain(old.values());
    let mut packs: BTreeSet<String> = all()
        .filter_map(|r| r.pack.as_ref().map(|pk| pk.id.clone()))
        .collect();
    packs.extend(zone_packs(zone).into_iter().map(|z| z.pack_id));
    let mut names: BTreeSet<String> = conf_arenas(p).into_iter().collect();
    names.extend(zone.arenas.iter().map(|a| a.name.clone()));
    names.extend(all().flat_map(|r| r.arenas.iter().cloned()));
    let bases: BTreeSet<String> = names.iter().map(|n| crate::arena::basename(n)).collect();
    let looks = |b: Option<&[u8]>| -> BTreeMap<String, Vec<u8>> {
        b.and_then(packsettings::decode_file)
            .map(|s| s.entries)
            .unwrap_or_default()
            .into_iter()
            .filter(|(k, _)| k.starts_with(packsettings::LOOK_PREFIX))
            .collect()
    };
    let mut out = Vec::new();
    for base in &bases {
        for pack in &packs {
            let path = packsettings::settings_path(&dir, base, pack);
            let Some((_, bytes)) = writes.iter().find(|(w, _)| *w == path) else {
                continue;
            };
            let old = std::fs::read(&path).ok();
            let (was, now) = (looks(old.as_deref()), looks(bytes.as_deref()));
            let changed: Vec<String> = was
                .keys()
                .chain(now.keys())
                .filter(|k| was.get(*k) != now.get(*k))
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if !changed.is_empty() {
                out.push((base.clone(), pack.clone(), changed));
            }
        }
    }
    out
}

fn succeed(zone: &mut Zone, p: &Paths, tx: &Tx, remove_after: &[PathBuf], finish: Done<()>) {
    // the arenas that lost keys to a module added there (zone-link 0.27.0):
    // an operator who wants a key a member of staff wrote sets it again
    for c in &tx.cleared {
        tracing::warn!(
            target: "features",
            op = tx.op,
            feature = %tx.id,
            arena = %c.arena,
            module = %c.module,
            keys = %c.own.join(","),
            owner_keys = %c.owner.join(","),
            "the module's section was cleared in the arena it was added to"
        );
    }
    // the record of every accepted look write (zone-link 0.18.0)
    for (arena, pack, keys) in &tx.looks {
        tracing::info!(
            target: "features",
            op = tx.op,
            feature = %tx.id,
            binding = tx.who.binding.as_deref().unwrap_or(""),
            player = tx.who.player.as_deref().unwrap_or(""),
            arena = %arena,
            pack = %pack,
            keys = %keys.join(","),
            "look written"
        );
    }
    // The journal goes first: until it is gone a crash rolls back, and the
    // rollback needs the old version's folder. A folder left over by a
    // crash after this is deleted at the next start.
    let gone = store::delete_journal(p);
    match &gone {
        Ok(()) => {
            // past rolling back: arenas serve the graphics files as written
            // now, and live swaps send what changed (zone-link, Live swap)
            crate::modules::mapnewsdl::settle_graphics(zone);
            for d in remove_after {
                if let Err(e) = store::remove_dir(d) {
                    tracing::warn!(target: "features", dir = %d.display(), "can't delete an old feature folder: {e}");
                }
            }
        }
        Err(e) => {
            tracing::error!(target: "features", "can't delete the journal, so the old version's folders stay: {e}")
        }
    }
    audit(
        p,
        &tx.who,
        tx.op,
        &tx.id,
        tx.from.as_deref(),
        tx.to.as_deref(),
        tx.sha256.as_deref(),
        "done",
    );
    tracing::info!(target: "features", op = tx.op, id = %tx.id, "done");
    finish(zone, Ok(()));
    // only now, past the point it could be rolled back (a journal left on
    // disk would be at the next start), are players in the zone told of a
    // pack it added (zone-link, Applying)
    if gone.is_ok()
        && matches!(
            tx.op,
            "install_feature" | "update_feature" | "install_arena_feature"
        )
    {
        crate::modules::extension::announce_catalogue(zone);
    }
}

fn fail(zone: &mut Zone, p: &Paths, tx: &Tx, e: OpError, finish: Done<()>) {
    audit(
        p,
        &tx.who,
        tx.op,
        &tx.id,
        tx.from.as_deref(),
        tx.to.as_deref(),
        tx.sha256.as_deref(),
        e.code,
    );
    finish(zone, Err(e));
}

/// Puts back everything `j` names: the files, the live copies, and the
/// added folders and archive; reloads; deletes the journal.
pub(super) fn undo(zone: &mut Zone, p: &Paths, j: &Journal) -> std::io::Result<()> {
    let stores = &j.stores;
    for s in &j.snapshot {
        let old = s.old.as_deref().map(from_hex).transpose()?;
        if stores.contains(&s.path) {
            // a store's keys go back as a new write: its revision never
            // goes back (pack-settings)
            if let Some(b) = packsettings::restored_bytes(&s.path, old.as_deref()) {
                store::write_durably(&s.path, &b)?;
            }
            continue;
        }
        match old {
            Some(b) => store::write_durably(&s.path, &b)?,
            None => store::remove_durably(&s.path)?,
        }
    }
    for l in &j.live {
        store::set_live(&p.live(&l.module), l.from.as_deref())?;
    }
    for d in &j.added_dirs {
        store::remove_dir(d)?;
    }
    if let Some(a) = &j.added_archive {
        store::remove_durably(a)?;
    }
    sync_grants(zone, &store::read_records(p)?);
    arenaman::reload_config(zone);
    packsettings::reload(zone, stores);
    store::delete_journal(p)?;
    // nothing is left to roll back: the graphics files as put back are
    // settled, and an arena whose files differ reads them again
    crate::modules::mapnewsdl::settle_graphics(zone);
    Ok(())
}

fn roll_back(zone: &mut Zone, p: &Paths, tx: &Tx, j: &Journal, mut e: OpError, finish: Done<()>) {
    match undo(zone, p, j) {
        Ok(()) => {
            e.rolled_back = true;
            tracing::warn!(target: "features", op = tx.op, id = %tx.id, code = e.code, "rolled back: {}", e.message);
            fail(zone, p, tx, e, finish);
        }
        Err(io) => {
            let why = format!("rolling back {} {} failed: {io}", tx.op, tx.id);
            if let Err(b) = store::set_blocked(p, &why) {
                tracing::error!(target: "features", "can't record blocked: {b}");
            }
            // zone-link: the feature's module stops in every arena
            hold(zone, &j.modules);
            tracing::error!(target: "features", "{why}; the zone is blocked until its operator repairs it and runs ?features unblock");
            let mut r = OpError::new(
                "rollback_failed",
                e.stage,
                format!("{}; then {why}. The zone is now blocked.", e.message),
            );
            r.detail.arena = e.detail.arena.clone();
            fail(zone, p, tx, r, finish);
        }
    }
}

// ---- zone packs ----------------------------------------------------------------

/// A pack on the zone's own list (zone-link 0.23.0, Zone packs): the
/// operator's global `[Packs]`, without the lines the store adds for
/// features' packs, each entry one the zone serves (its archive passed the
/// checks).
pub struct ZonePack {
    /// Pack id.
    pub pack_id: String,
    /// The version the zone serves.
    pub version: String,
    /// Its archive's SHA-256, lower-case hex.
    pub sha256: String,
    /// The list has it as Required.
    pub required: bool,
    /// Its look, empty when it declares none.
    pub look: look::Look,
}

/// The zone packs found served so far, by id and version: their hash and
/// look. The catalog only grows, so a pack once served stays so, and each
/// archive is read and hashed once, not at every arena's creation.
#[derive(Default)]
struct ServedPacks(std::sync::Mutex<BTreeMap<(String, String), (String, look::Look)>>);

/// The zone's own packs, sorted by pack id.
pub fn zone_packs(zone: &Zone) -> Vec<ZonePack> {
    let src = zone.cfg.source();
    let Some(global) = ConfigFile::load(&Stripped(src), None, "global.conf") else {
        return Vec::new();
    };
    let Ok(list) = extension::parse_packs_setting(
        global.get("Packs", "Required").unwrap_or(""),
        global.get("Packs", "Optional").unwrap_or(""),
    ) else {
        return Vec::new();
    };
    let dir = PathBuf::from(
        zone.cfg
            .global()
            .get("Packs", "Directory")
            .unwrap_or(extension::DEFAULT_PACK_DIR),
    );
    let mut out = Vec::new();
    let entries = list.required.iter().map(|r| (r, true));
    let cache = zone.res.get::<ServedPacks>();
    for (r, required) in entries.chain(list.optional.iter().map(|r| (r, false))) {
        let key = (r.pack_id.clone(), r.version.clone());
        let hit = cache.and_then(|c| c.0.lock().ok()?.get(&key).cloned());
        if let Some((sha256, look)) = hit {
            out.push(ZonePack {
                pack_id: r.pack_id.clone(),
                version: r.version.clone(),
                sha256,
                required,
                look,
            });
            continue;
        }
        let Some(zip) = src.read(&dir.join(format!("{}-{}.zip", r.pack_id, r.version))) else {
            continue;
        };
        // only a pack the zone serves: the catalog has it by this hash
        let sha = sha256(&zip);
        let Some(zip) = extension::read_pack_archive(zone, &sha) else {
            continue;
        };
        let (sha256, look) = (hex(&sha), look::of_archive(&zip));
        if let Some(mut c) = cache.and_then(|c| c.0.lock().ok()) {
            c.insert(key, (sha256.clone(), look.clone()));
        }
        out.push(ZonePack {
            pack_id: r.pack_id.clone(),
            version: r.version.clone(),
            sha256,
            required,
            look,
        });
    }
    out.sort_by(|a, b| a.pack_id.cmp(&b.pack_id));
    out
}

/// The config file a zone pack's look values for `target` are kept in:
/// `"zone"`'s in `(default)`'s, an arena's in its base name's folder.
fn look_file(p: &Paths, target: &str) -> PathBuf {
    if target == "zone" {
        arena_conf(p, "(default)")
    } else {
        arena_conf(p, &crate::arena::basename(target))
    }
}

/// The (arena, module) pairs an op adds (zone-link 0.27.0, Applying): a
/// module runs in an arena after it that it did not run in before. A
/// feature's module is a candidate in its arenas, or for scope `"zone"` in
/// every arena that scope covers now, the public arenas' `(public)`
/// included when it has a configuration of its own (the other template
/// folders are not arenas). A candidate is kept only where the arena's
/// configuration, as the op's config writes (`new` rendered over `edits`,
/// [`render_conf`]) leave it, names the module in `[Lua] Modules` and does
/// not now: an arena
/// whose own `Modules` the zone scope doesn't reach, or that includes no
/// file that names it, won't run the module, and nothing of it is cleared.
fn added_modules(
    zone: &Zone,
    p: &Paths,
    old: &Records,
    new: &Records,
    edits: &Edits,
) -> Result<BTreeSet<(String, String)>, String> {
    let now = zone.cfg.source();
    let next = Rendered {
        inner: now,
        root: &p.root,
        // the arenas' own configuration is all `runs_in` reads: the pack
        // settings stores are left to `render`, which logs their faults
        files: render_conf(zone, p, new, edits, false)
            .map_err(|e| e.to_string())?
            .into_iter()
            .collect(),
    };
    let runs_in = |src: &dyn crate::config::ConfSource, arena: &str, module: &str| {
        ConfigFile::load(src, Some(&crate::arena::basename(arena)), "arena.conf").is_some_and(|c| {
            parse_modules(c.get("Lua", "Modules").unwrap_or(""))
                .contains_key(&module.to_ascii_lowercase())
        })
    };
    let mut covered: Vec<String> = arenas_of(zone, p, &Scope::Zone)
        .into_iter()
        .filter(|a| !a.starts_with('('))
        .collect();
    let public = crate::arena::PUBLIC_BASENAME;
    if arena_conf(p, public).is_file() {
        covered.push(public.to_owned());
    }
    let runs = |records: &Records| -> BTreeSet<(String, String)> {
        let mut out = BTreeSet::new();
        for r in records.values() {
            let Some(m) = &r.module else { continue };
            let arenas = if r.scope == "zone" {
                &covered
            } else {
                &r.arenas
            };
            for a in arenas
                .iter()
                .filter(|a| !a.starts_with('(') || a.as_str() == public)
            {
                out.insert((a.clone(), m.clone()));
            }
        }
        out
    };
    let before = runs(old);
    Ok(runs(new)
        .into_iter()
        .filter(|pair| !before.contains(pair))
        .filter(|(arena, module)| runs_in(&next, arena, module) && !runs_in(now, arena, module))
        .collect())
}

/// What clearing the module's section in each arena of `added` changes
/// (zone-link 0.27.0, Applying): `edits` with each arena file's own text
/// cleared of the section, the writes of the arena owner's values without
/// it, and what was taken out. An arena is cleared in the folder it reads
/// its configuration from, a public arena's in `(public)`, each folder
/// once. The store's block is left alone: the op's own settings for the
/// module are written there.
fn section_clears(
    zone: &mut Zone,
    p: &Paths,
    added: &BTreeSet<(String, String)>,
    edits: &Edits,
) -> Result<
    (
        Edits,
        crate::modules::arenaown::owner::FileWrites,
        Vec<Cleared>,
    ),
    String,
> {
    let mut edits = edits.clone();
    let mut owner_writes = Vec::new();
    let mut cleared = Vec::new();
    let folders: BTreeSet<(String, String)> = added
        .iter()
        .map(|(arena, module)| {
            let base = crate::modules::arenaown::owner::folder_base(zone, arena)
                .unwrap_or_else(|| crate::modules::arenaown::owner::base_of(arena));
            (base, module.clone())
        })
        .collect();
    for (arena, module) in &folders {
        let path = arena_conf(p, arena);
        let mut own = Vec::new();
        if path.is_file() || edits.contains_key(&path) {
            let (text, keys) = conf::clear_section(&own_text(&path, &edits), module);
            if !keys.is_empty() {
                edits.insert(path, text);
                own = keys;
            }
        }
        let mut owner = Vec::new();
        if let Some((writes, keys)) =
            crate::modules::arenaown::owner::without_section(zone, arena, module)?
        {
            owner_writes.extend(writes);
            owner = keys;
        }
        if !own.is_empty() || !owner.is_empty() {
            cleared.push(Cleared {
                arena: arena.clone(),
                module: module.clone(),
                own,
                owner,
            });
        }
    }
    Ok((edits, owner_writes, cleared))
}

/// A config file's own text, without the store's block: `edits`' when it
/// has the file, else the file's; empty when there is none.
fn own_text(path: &Path, edits: &Edits) -> Vec<u8> {
    match edits.get(path) {
        Some(t) => t.clone(),
        None => std::fs::read(path)
            .map(|b| conf::strip(&b))
            .unwrap_or_default(),
    }
}

/// The look setting a value's key `look.<key>` names, without regard to
/// case.
fn look_setting<'a>(l: &'a look::Look, key: &str) -> Option<&'a look::Setting> {
    key.get(..5)
        .filter(|p| p.eq_ignore_ascii_case(packsettings::LOOK_PREFIX))
        .and_then(|_| l.find(&key[5..]))
}

/// A value's text form as the pack reads it, in the form a writer writes;
/// `None` for a value the pack does not read.
fn look_read(l: &look::Look, key: &str, value: &str) -> Option<String> {
    let s = look_setting(l, key)?;
    look::read_value(s, &l.variants_for(s), value).map(|v| look::text_form(&v))
}

/// The keys a zone pack's values give an arena's store: each look setting
/// the arena's own values or the zone's set (the arena's on top), keyed
/// `look.<key>` as the pack spells it.
fn zone_pack_keys(
    zp: &ZonePack,
    zone_values: &[(String, String)],
    own: &[(String, String)],
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for s in &zp.look.settings {
        let key = s.store_key();
        let read = |vals: &[(String, String)]| {
            vals.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&key))
                .and_then(|(k, v)| look_read(&zp.look, k, v))
        };
        if let Some(v) = read(own).or_else(|| read(zone_values)) {
            out.insert(key, v);
        }
    }
    out
}

/// The targets a zone pack's values may be kept for that exist: `"zone"`,
/// and each arena folder of the zone's configuration, with their files,
/// named as a target: the public arenas' folder as `0`, the name that
/// reaches it.
fn look_targets(p: &Paths) -> Vec<(String, PathBuf)> {
    std::iter::once(("zone".to_string(), look_file(p, "zone")))
        .chain(
            conf_arenas(p)
                .into_iter()
                .filter(|n| n != "(default)")
                .filter_map(|n| {
                    let f = arena_conf(p, &n);
                    let target = if n == crate::arena::PUBLIC_BASENAME {
                        "0".to_string()
                    } else if crate::arena::basename(&n) == n {
                        crate::modules::zonelink::ops::arena_name(&n)?
                    } else {
                        // a folder no arena reads (`duel2`, `0`): duel2
                        // reads duel's, and arena 0 the public arenas'
                        return None;
                    };
                    Some((target, f))
                }),
        )
        .collect()
}

/// A zone pack as `list_zone_packs` shows it.
pub fn zone_pack_entry(zone: &Zone, zp: &ZonePack) -> serde_json::Value {
    let p = paths(zone);
    let mut settings = serde_json::Map::new();
    for (target, file) in look_targets(&p) {
        let values: serde_json::Map<String, serde_json::Value> =
            conf::look_values(&own_text(&file, &Edits::new()), &zp.pack_id)
                .into_iter()
                .filter(|(k, v)| look_read(&zp.look, k, v).is_some())
                .map(|(k, v)| (k, v.into()))
                .collect();
        if !values.is_empty() {
            settings.insert(target, values.into());
        }
    }
    let mut entry = serde_json::json!({
        "pack_id": zp.pack_id,
        "version": zp.version,
        "sha256": zp.sha256,
        "required": zp.required,
        "settings": settings,
    });
    if zp.look.is_declared()
        && let (Ok(l), Some(e)) = (serde_json::to_value(&zp.look), entry.as_object_mut())
    {
        e.insert("look".into(), l);
    }
    entry
}

/// `list_zone_packs`' `packs`.
pub fn list_zone_packs(zone: &Zone) -> Vec<serde_json::Value> {
    zone_packs(zone)
        .iter()
        .map(|zp| zone_pack_entry(zone, zp))
        .collect()
}

/// A zone pack's kept look values for one target with `settings` on top:
/// the kept values the pack reads, each key of `settings` replacing the
/// one that matches it without regard to case (the same text under
/// another spelling changes nothing) or, with `None`, removing it; sorted.
fn look_after<'a>(
    zp: &ZonePack,
    before: &[(String, String)],
    settings: impl Iterator<Item = (&'a String, &'a Option<String>)>,
) -> Vec<(String, String)> {
    let mut after: Vec<(String, String)> = before
        .iter()
        .filter(|(k, v)| look_read(&zp.look, k, v).is_some())
        .cloned()
        .collect();
    for (k, v) in settings {
        let at = after.iter().position(|(o, _)| o.eq_ignore_ascii_case(k));
        match (at, v) {
            // the same text under another spelling changes nothing
            (Some(i), Some(t)) if after[i].1 == *t => {}
            (Some(i), _) => {
                after.remove(i);
                if let Some(t) = v {
                    after.push((k.clone(), t.clone()));
                }
            }
            (None, Some(t)) => after.push((k.clone(), t.clone())),
            (None, None) => {}
        }
    }
    after.sort();
    after
}

/// `invalid`, for `arena` (`None` for the zone's values), for each value of
/// `after` the pack does not read, or that the config would not keep as
/// given, in the order of the pack's look settings. Every value is written
/// again, so each must be one the file keeps, a kept one too: one that
/// reads as it does only as the file's last line would take the next line
/// in, so it is refused, not rewritten.
fn look_invalid(
    zp: &ZonePack,
    after: &[(String, String)],
    arena: Option<&str>,
) -> Vec<SettingProblem> {
    let mut out = Vec::new();
    for s in &zp.look.settings {
        let key = s.store_key();
        if let Some((k, v)) = after.iter().find(|(k, _)| k.eq_ignore_ascii_case(&key))
            && (look_read(&zp.look, k, v).is_none() || !conf::look_value_keeps(k, v))
        {
            out.push(SettingProblem {
                arena: arena.map(str::to_owned),
                key: k.clone(),
                problem: "invalid",
            });
        }
    }
    out
}

/// Each key, matched without regard to case, whose text differs between
/// `before` and `after`, spelled as `after` has it (else as `before`), in
/// byte order.
fn look_changes(before: &[(String, String)], after: &[(String, String)]) -> Vec<Change> {
    let lower: BTreeSet<String> = before
        .iter()
        .chain(after.iter())
        .map(|(k, _)| k.to_ascii_lowercase())
        .collect();
    let find = |list: &[(String, String)], l: &str| {
        list.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(l))
            .cloned()
    };
    let mut changes: Vec<Change> = lower
        .iter()
        .filter_map(|l| {
            let (old, new) = (find(before, l), find(after, l));
            (old.as_ref().map(|o| &o.1) != new.as_ref().map(|n| &n.1)).then(|| Change {
                key: new
                    .as_ref()
                    .or(old.as_ref())
                    .map(|e| e.0.clone())
                    .unwrap_or_default(),
                old: old.map(|o| o.1),
                new: new.map(|n| n.1),
            })
        })
        .collect();
    changes.sort_by(|a, b| a.key.cmp(&b.key));
    changes
}

/// `target`'s file `file`, its own text `text`, with `after` as the pack's
/// look values: an arena without a file of its own gets one that keeps the
/// configuration it has.
fn look_edited(
    zone: &Zone,
    target: &str,
    zp: &ZonePack,
    after: &[(String, String)],
    file: &Path,
    text: Vec<u8>,
) -> Vec<u8> {
    let text = if !file.is_file() && target != "zone" {
        new_arena_file(zone, target)
    } else {
        text
    };
    conf::set_look_values(&text, &zp.pack_id, after)
}

/// `arena_zone_packs`' `packs` (zone-link 0.41.0): the zone's own packs
/// that declare a look, by `pack_id`, each with the zone's values and
/// `arena`'s own that it reads.
pub fn arena_zone_packs(zone: &Zone, arena: &str) -> Vec<serde_json::Value> {
    let mut packs: Vec<ZonePack> = zone_packs(zone)
        .into_iter()
        .filter(|zp| zp.look.is_declared())
        .collect();
    packs.sort_by(|a, b| a.pack_id.cmp(&b.pack_id));
    packs
        .iter()
        .map(|zp| arena_zone_pack_entry(zone, zp, arena))
        .collect()
}

/// A zone pack as `arena_zone_packs` gives it for `arena`.
fn arena_zone_pack_entry(zone: &Zone, zp: &ZonePack, arena: &str) -> serde_json::Value {
    let p = paths(zone);
    // the values the pack reads, as they were given, keys in byte order
    let values = |target: &str| -> serde_json::Map<String, serde_json::Value> {
        let read: BTreeMap<String, String> = conf::look_values(
            &own_text(&look_file(&p, target), &Edits::new()),
            &zp.pack_id,
        )
        .into_iter()
        .filter(|(k, v)| look_read(&zp.look, k, v).is_some())
        .collect();
        read.into_iter().map(|(k, v)| (k, v.into())).collect()
    };
    // a feature of the pack's id running there wears its own look settings
    let feature = store::read_records(&p).is_ok_and(|records| {
        running_in(&records, arena)
            .iter()
            .any(|r| r.pack.as_ref().is_some_and(|pk| pk.id == zp.pack_id))
    });
    serde_json::json!({
        "pack_id": zp.pack_id,
        "version": zp.version,
        "sha256": zp.sha256,
        "required": zp.required,
        "zone": values("zone"),
        "arena": values(arena),
        "feature": feature,
        "look": serde_json::to_value(&zp.look).unwrap_or(serde_json::Value::Null),
    })
}

/// `set_arena_zone_pack`'s arguments (zone-link 0.41.0).
pub struct ArenaZonePack {
    pub arena: String,
    pub pack_id: String,
    /// `None` removes the key.
    pub settings: BTreeMap<String, Option<String>>,
    /// The player may set a `text` look setting whatever `[Features]
    /// OwnerLookText` says: their global group has `zonelink_arenas` or
    /// `zonelink_features`.
    pub look_text: bool,
}

/// `set_arena_zone_pack` after its own checks.
struct ArenaZonePackChecked {
    zp: ZonePack,
    file: PathBuf,
    edited: Vec<u8>,
    /// The write's, over the keys `problems` leaves out.
    changes: Vec<Change>,
    problems: Vec<SettingProblem>,
}

/// `set_arena_zone_pack`'s step 4, as for `configure_zone_pack` with the
/// arena as `target`: a numbered arena (`name_refused`), a pack that is not
/// one of the zone's own (`no_such_pack`), then each key the pack does not
/// have (`unknown`), each that names a `text` look setting while owners may
/// not set one (`not_owner`, in byte order), and each value that does not
/// fit (`invalid`).
fn arena_zone_pack_checked(
    zone: &Zone,
    p: &Paths,
    req: &ArenaZonePack,
    known: &mut Option<(String, String)>,
) -> Result<ArenaZonePackChecked, OpError> {
    numbered_arena(&req.arena)?;
    let Some(zp) = zone_packs(zone)
        .into_iter()
        .find(|z| z.pack_id == req.pack_id)
    else {
        return Err(OpError::new(
            "no_such_pack",
            None,
            format!("{} is not on the zone's own pack list.", req.pack_id),
        ));
    };
    *known = Some((zp.version.clone(), zp.sha256.clone()));
    let file = look_file(p, &req.arena);
    let text = own_text(&file, &Edits::new());
    let before = conf::look_values(&text, &zp.pack_id);
    let text_off = !req.look_text && !owner_look_text(zone);
    let mut problems: Vec<SettingProblem> = Vec::new();
    for (problem, text_only) in [("unknown", false), ("not_owner", true)] {
        for k in req.settings.keys() {
            let hit = match look_setting(&zp.look, k) {
                None => !text_only,
                Some(s) => text_only && text_off && s.type_name() == "text",
            };
            if hit {
                problems.push(SettingProblem {
                    arena: None,
                    key: k.clone(),
                    problem,
                });
            }
        }
    }
    let refused = |problems: &[SettingProblem], k: &str| {
        problems.iter().any(|s| s.key.eq_ignore_ascii_case(k))
    };
    let after = look_after(
        &zp,
        &before,
        req.settings.iter().filter(|(k, _)| !refused(&problems, k)),
    );
    let invalid = look_invalid(&zp, &after, Some(&req.arena));
    problems.extend(invalid);
    // the changes leave out every key refused, an invalid one too
    let after = look_after(
        &zp,
        &before,
        req.settings.iter().filter(|(k, _)| !refused(&problems, k)),
    );
    let changes = look_changes(&before, &after);
    let edited = look_edited(zone, &req.arena, &zp, &after, &file, text);
    Ok(ArenaZonePackChecked {
        zp,
        file,
        edited,
        changes,
        problems,
    })
}

/// `set_arena_zone_pack` with `dry_run` (zone-link 0.41.0): its step 4, the
/// problems answered as `refused` rather than `bad_settings`, nothing
/// written or audited.
pub fn arena_zone_pack_dry_run(
    zone: &Zone,
    req: &ArenaZonePack,
) -> Result<(Vec<Change>, Vec<SettingProblem>), OpError> {
    let c = arena_zone_pack_checked(zone, &paths(zone), req, &mut None)?;
    Ok((c.changes, c.problems))
}

/// `set_arena_zone_pack` (zone-link 0.41.0), an owner feature op from its
/// step 4 on: sets the arena's own values for one of the zone's packs, the
/// values `configure_zone_pack` sets with the arena as `target`, in one
/// config transaction. The answer is the changes and the pack's entry as
/// `arena_zone_packs` gives it afterwards.
pub fn set_arena_zone_pack(
    zone: &mut Zone,
    who: Who,
    req: ArenaZonePack,
    still: StillOpen,
    done: Done<(Vec<Change>, serde_json::Value)>,
) {
    let p = paths(zone);
    let op = "set_arena_zone_pack";
    let mut known: Option<(String, String)> = None;
    let result = (|| {
        let c = arena_zone_pack_checked(zone, &p, &req, &mut known)?;
        if !c.problems.is_empty() {
            let mut e = OpError::new(
                "bad_settings",
                Some("checking"),
                "The values do not fit the pack's look settings.",
            );
            e.detail.settings = c.problems;
            return Err(e);
        }
        if !still(zone) {
            return Err(moved_on());
        }
        let records = records(&p, Some("installing"))?;
        Ok((c, records))
    })();
    let (c, records) = match result {
        Ok(v) => v,
        Err(e) => {
            let (v, sha) = known.unzip();
            return refuse(
                zone,
                &p,
                &who,
                op,
                &req.pack_id,
                v.as_deref(),
                v.as_deref(),
                sha.as_deref(),
                e,
                done,
            );
        }
    };
    let plan = Plan {
        edits: Edits::from([(c.file, c.edited)]),
        records,
        unpack: None,
        archive: None,
        live: Vec::new(),
        module: None,
        remove_after: Vec::new(),
        old_live: BTreeMap::new(),
    };
    let tx = Tx {
        op,
        who,
        id: c.zp.pack_id.clone(),
        from: Some(c.zp.version.clone()),
        to: Some(c.zp.version.clone()),
        sha256: Some(c.zp.sha256.clone()),
        looks: Vec::new(),
        cleared: Vec::new(),
    };
    let (id, arena, changes) = (c.zp.pack_id, req.arena, c.changes);
    apply(
        zone,
        p,
        tx,
        plan,
        Box::new(move |z, r| {
            let entry = zone_packs(z)
                .iter()
                .find(|zp| zp.pack_id == id)
                .map_or(serde_json::Value::Null, |zp| {
                    arena_zone_pack_entry(z, zp, &arena)
                });
            done(z, r.map(|()| (changes, entry)))
        }),
    );
}

/// `configure_zone_pack`'s arguments.
pub struct ConfigureZonePack {
    pub pack_id: String,
    /// `"zone"` or an arena name.
    pub target: String,
    /// `None` removes the key.
    pub settings: BTreeMap<String, Option<String>>,
    pub preview: bool,
}

/// `configure_zone_pack` (zone-link 0.23.0): sets a zone pack's look values
/// for the zone or one arena. The answer is the changes and, unless a
/// preview, the pack's new entry.
pub fn configure_zone_pack(
    zone: &mut Zone,
    who: Who,
    req: ConfigureZonePack,
    done: Done<(Vec<Change>, serde_json::Value)>,
) {
    let p = paths(zone);
    let mut known: Option<(String, String)> = None;
    let result = (|| {
        if !req.preview {
            may_change(zone, &p)?;
        }
        let Some(zp) = zone_packs(zone)
            .into_iter()
            .find(|z| z.pack_id == req.pack_id)
        else {
            return Err(OpError::new(
                "no_such_pack",
                None,
                format!("{} is not on the zone's own pack list.", req.pack_id),
            ));
        };
        known = Some((zp.version.clone(), zp.sha256.clone()));
        let file = look_file(&p, &req.target);
        let text = own_text(&file, &Edits::new());
        let before = conf::look_values(&text, &zp.pack_id);
        let after = look_after(&zp, &before, req.settings.iter());
        let mut problems: Vec<SettingProblem> = req
            .settings
            .keys()
            .filter(|k| look_setting(&zp.look, k).is_none())
            .map(|k| SettingProblem {
                arena: None,
                key: k.clone(),
                problem: "unknown",
            })
            .collect();
        let arena = (req.target != "zone").then_some(req.target.as_str());
        problems.extend(look_invalid(&zp, &after, arena));
        if !problems.is_empty() {
            let mut e = OpError::new(
                "bad_settings",
                Some("checking"),
                "The values do not fit the pack's look settings.",
            );
            e.detail.settings = problems;
            return Err(e);
        }
        let changes = look_changes(&before, &after);
        let edited = look_edited(zone, &req.target, &zp, &after, &file, text);
        Ok((zp, file, edited, changes))
    })();
    let (zp, file, edited, changes) = match result {
        Ok(v) => v,
        Err(e) if req.preview => return done(zone, Err(e)),
        Err(e) => {
            let (v, sha) = known.unzip();
            return refuse(
                zone,
                &p,
                &who,
                "configure_zone_pack",
                &req.pack_id,
                v.as_deref(),
                v.as_deref(),
                sha.as_deref(),
                e,
                done,
            );
        }
    };
    if req.preview {
        return done(zone, Ok((changes, serde_json::Value::Null)));
    }
    let records = match records(&p, Some("installing")) {
        Ok(r) => r,
        Err(e) => {
            return refuse(
                zone,
                &p,
                &who,
                "configure_zone_pack",
                &zp.pack_id,
                Some(&zp.version),
                Some(&zp.version),
                Some(&zp.sha256),
                e,
                done,
            );
        }
    };
    let plan = Plan {
        edits: Edits::from([(file, edited)]),
        records,
        unpack: None,
        archive: None,
        live: Vec::new(),
        module: None,
        remove_after: Vec::new(),
        old_live: BTreeMap::new(),
    };
    let tx = Tx {
        op: "configure_zone_pack",
        who,
        id: zp.pack_id.clone(),
        from: Some(zp.version.clone()),
        to: Some(zp.version.clone()),
        sha256: Some(zp.sha256.clone()),
        looks: Vec::new(),
        cleared: Vec::new(),
    };
    let id = zp.pack_id;
    apply(
        zone,
        p,
        tx,
        plan,
        Box::new(move |z, r| {
            let entry = zone_packs(z)
                .iter()
                .find(|zp| zp.pack_id == id)
                .map_or(serde_json::Value::Null, |zp| zone_pack_entry(z, zp));
            done(z, r.map(|()| (changes, entry)))
        }),
    );
}

/// The own text of a new file for arena `name`: an include of the file its
/// configuration is read from now, so it keeps it.
fn new_arena_file(zone: &Zone, name: &str) -> Vec<u8> {
    let base = crate::arena::basename(name);
    let root = paths(zone).root;
    zone.cfg
        .source()
        .find(
            crate::config::search::CONFIG_SEARCH_PATH,
            &[('b', base.as_str()), ('n', "arena.conf")],
        )
        .and_then(|f| {
            let rel = f.strip_prefix(&root).unwrap_or(&f).to_path_buf();
            rel.to_str().map(|r| format!("#include {r}\n").into_bytes())
        })
        .unwrap_or_default()
}

/// At start: tells the operator of each zone pack value the served pack
/// does not read, then brings the stores of the zone's arenas into line.
fn start_zone_packs(zone: &mut Zone, p: &Paths) {
    let packs = zone_packs(zone);
    for zp in &packs {
        for (target, file) in look_targets(p) {
            for (k, v) in conf::look_values(&own_text(&file, &Edits::new()), &zp.pack_id) {
                if look_read(&zp.look, &k, &v).is_none() {
                    tracing::warn!(
                        target: "features",
                        pack = %zp.pack_id,
                        version = %zp.version,
                        target = %target,
                        key = %k,
                        "the zone pack does not read this look value; it is kept, and not written to the store"
                    );
                }
            }
        }
    }
    if packs.is_empty() && packsettings::store_dir(zone).is_none() {
        return;
    }
    let names = existing_arenas(zone, p);
    if let Err(e) = write_keys(zone, p, "start", names) {
        tracing::error!(target: "features", "can't write the zone keys at start: {e}");
    }
}

// ---- start-up ----------------------------------------------------------------

/// At start, before any Lua module loads: a partial journal is deleted; a
/// whole one is rolled back, unused unpacked folders deleted, and the
/// result audited as `rolled_back_at_start` (or `rollback_failed`, which
/// blocks the zone). Then, unless blocked, the zone packs' look values are
/// checked and written to the stores (zone-link 0.23.0, Zone packs).
pub fn recover(zone: &mut Zone) {
    zone.res.insert(ServedPacks::default());
    let p = paths(zone);
    if store::is_blocked(&p) {
        // left for a sysop: ?features unblock retries the rollback
        if let store::Found::Whole(j) = store::read_journal(&p) {
            hold(zone, &j.modules);
        }
        return;
    }
    match store::read_journal(&p) {
        store::Found::None => {
            // what a crash after an op's journal went may have left
            if let Err(e) = delete_unused(zone, &p, true) {
                tracing::warn!(target: "features", "can't delete unused feature folders: {e}");
            }
        }
        store::Found::Partial => {
            tracing::warn!(target: "features", "deleting a journal that was not written in full; nothing was changed");
            if let Err(e) = store::delete_journal(&p) {
                tracing::error!(target: "features", "can't delete the journal: {e}");
            }
        }
        store::Found::Whole(j) => {
            let who = Who::default();
            let result = undo(zone, &p, &j).and_then(|()| delete_unused(zone, &p, true));
            match result {
                Ok(()) => {
                    tracing::warn!(target: "features", op = %j.op, id = %j.id, "an op was interrupted; rolled back");
                    audit(
                        &p,
                        &who,
                        &j.op,
                        &j.id,
                        None,
                        None,
                        None,
                        "rolled_back_at_start",
                    );
                }
                Err(e) => {
                    let why = format!(
                        "rolling back the interrupted {} {} at start failed: {e}",
                        j.op, j.id
                    );
                    tracing::error!(target: "features", "{why}; the zone is blocked");
                    if let Err(b) = store::set_blocked(&p, &why) {
                        tracing::error!(target: "features", "can't record blocked: {b}");
                    }
                    audit(&p, &who, &j.op, &j.id, None, None, None, "rollback_failed");
                }
            }
        }
    }
    // the zone packs' look values (zone-link 0.23.0), before any player
    // enters: unless the zone is blocked now
    if !store::is_blocked(&p) {
        start_zone_packs(zone, &p);
        // the graphics files as recovery left them are settled
        crate::modules::mapnewsdl::settle_graphics(zone);
    }
}

/// Holds `modules` stopped in every arena (see [`host::hold_module`]).
fn hold(zone: &mut Zone, modules: &[String]) {
    for m in modules {
        host::hold_module(zone, m);
        if let Some(s) = zone.res.get_mut::<Store>() {
            s.held.insert(m.clone());
        }
    }
}

/// `?features unblock`: what a sysop runs after a failed rollback. A
/// journal the rollback kept is rolled back again; if that fails the zone
/// stays blocked, and the sysop repairs the files by hand (the journal
/// names every one, with its old bytes) and deletes the journal before
/// running it again. With no journal left, the blocked state is cleared and
/// the held modules start again. Returns what happened, for the sysop.
pub fn unblock(zone: &mut Zone, who: &Who) -> Result<String, OpError> {
    let p = paths(zone);
    if zone.res.get::<Store>().is_some_and(|s| s.pending.is_some()) {
        return Err(OpError::new(
            "busy",
            None,
            "A feature op is still applying.",
        ));
    }
    let what = match store::read_journal(&p) {
        store::Found::Whole(j) => {
            // the zone runs: pack archives stay (a player may be fetching one)
            if let Err(e) = undo(zone, &p, &j).and_then(|()| delete_unused(zone, &p, false)) {
                audit(
                    &p,
                    who,
                    "unblock",
                    &j.id,
                    None,
                    None,
                    None,
                    "rollback_failed",
                );
                return Err(OpError::new(
                    "rollback_failed",
                    None,
                    format!(
                        "Rolling back {} {} failed again: {e}. The zone stays blocked: restore the files the journal ({}) names, delete it, then ?features unblock.",
                        j.op,
                        j.id,
                        p.journal().display()
                    ),
                ));
            }
            audit(&p, who, "unblock", &j.id, None, None, None, "rolled_back");
            format!(
                "Rolled back {} {}; the features store is no longer blocked.",
                j.op, j.id
            )
        }
        store::Found::Partial => {
            store::delete_journal(&p).map_err(|e| OpError::internal(None, e))?;
            audit(&p, who, "unblock", "", None, None, None, "done");
            "The features store is no longer blocked.".into()
        }
        store::Found::None => {
            audit(&p, who, "unblock", "", None, None, None, "done");
            "The features store is no longer blocked.".into()
        }
    };
    store::clear_blocked(&p)
        .map_err(|e| OpError::internal(None, format!("can't clear blocked: {e}")))?;
    // no journal is left: the graphics files on disk are settled
    crate::modules::mapnewsdl::settle_graphics(zone);
    // the host's holds too: a features module reloaded while blocked has
    // none of its own on record (only this store holds modules)
    let mut held = zone
        .res
        .get_mut::<Store>()
        .map(|s| std::mem::take(&mut s.held))
        .unwrap_or_default();
    held.extend(host::held_modules(zone));
    for m in held {
        host::release_module(zone, &m);
    }
    Ok(what)
}

/// Tells the Lua host each installed module's ledger access: its bundle's
/// `[uses] ledger`, or none at all. A module no longer installed gets its
/// grant cleared, so the arena's own `[Ledger.<module>]` applies again.
pub(crate) fn sync_grants(zone: &mut Zone, records: &Records) {
    // the zone keys a pack's store keeps room for, each with its own room
    // (pack-settings 0.3.0)
    packsettings::set_rooms(
        zone,
        records
            .values()
            .filter_map(|r| {
                let pk = r.pack.as_ref()?;
                (!r.pack_choices.is_empty()).then(|| {
                    let rooms = r
                        .pack_choices
                        .iter()
                        .map(|(k, c)| (c.store_key(k), c.room(k)))
                        .collect();
                    (pk.id.clone(), rooms)
                })
            })
            .collect(),
    );
    let now: BTreeMap<String, Option<Access>> = records
        .values()
        .filter_map(|r| {
            let access = r.uses.ledger.as_ref().map(|l| Access {
                earn_per_player_hour: l.earn_per_player_hour,
                spend_per_player_hour: l.spend_per_player_hour,
                items: l.items.iter().cloned().collect(),
                items_per_player_hour: l.items_per_player_hour,
            });
            r.module.clone().map(|m| (m, access))
        })
        .collect();
    let before = zone
        .res
        .get_mut::<Store>()
        .map(|s| std::mem::take(&mut s.granted))
        .unwrap_or_default();
    for m in before.iter().filter(|m| !now.contains_key(*m)) {
        host::clear_ledger_grant(zone, m);
    }
    for (m, access) in &now {
        host::set_ledger_grant(zone, m, access.clone());
    }
    if let Some(s) = zone.res.get_mut::<Store>() {
        s.granted = now.into_keys().collect();
    }
}

/// Deletes unpacked folders under `features/` that no installed feature
/// uses, and, with `archives` (at start only), `.zip` archives in the pack
/// folder that no installed feature and no `[Packs]` entry (global or any
/// arena) names, each with its `.pack.sig` (zone-link 0.42.0).
fn delete_unused(zone: &Zone, p: &Paths, archives: bool) -> std::io::Result<()> {
    let records = store::read_records(p)?;
    // pack archives no feature and no [Packs] entry names: those an update
    // or remove left (kept while the zone ran, since a connected player may
    // still be fetching one) or a crash left
    let mut named: BTreeSet<String> = records
        .values()
        .filter_map(|r| r.pack.as_ref())
        .map(|pk| format!("{}-{}.zip", pk.id, pk.version))
        .collect();
    let src = zone.cfg.source();
    let arenas = conf_arenas(p);
    let files = std::iter::once(ConfigFile::load(src, None, "global.conf")).chain(
        arenas
            .iter()
            .map(|n| ConfigFile::load(src, Some(n), "arena.conf")),
    );
    for f in files.flatten() {
        for k in ["Required", "Optional"] {
            for e in f.get("Packs", k).unwrap_or("").split(',') {
                let mut w = e.split_whitespace();
                if let (Some(id), Some(v)) = (w.next(), w.next()) {
                    named.insert(format!("{id}-{v}.zip"));
                }
            }
        }
    }
    let pack_dir = archives.then_some(p.pack_dir.as_path());
    for e in pack_dir
        .map(std::fs::read_dir)
        .into_iter()
        .flatten()
        .flatten()
        .flatten()
    {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".zip") else {
            continue;
        };
        if e.path().is_file() && !named.contains(&name) {
            tracing::info!(target: "features", archive = %name, "deleting a pack archive nothing names");
            // its signature goes with it (zone-link 0.42.0, Applying), and
            // first: a crash between the two leaves an archive nothing names,
            // which the next start deletes, never a signature without one
            store::remove_durably(&e.path().with_file_name(format!("{stem}.pack.sig")))?;
            store::remove_durably(&e.path())?;
        }
    }
    for id_dir in std::fs::read_dir(p.features())
        .into_iter()
        .flatten()
        .flatten()
    {
        let id = id_dir.file_name().to_string_lossy().into_owned();
        for v in std::fs::read_dir(id_dir.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let version = v.file_name().to_string_lossy().into_owned();
            let used = records.get(&id).is_some_and(|r| r.version == version);
            if !used {
                store::remove_dir(&v.path())?;
            }
        }
        if std::fs::read_dir(id_dir.path())
            .map(|mut d| d.next().is_none())
            .unwrap_or(false)
        {
            std::fs::remove_dir(id_dir.path())?;
        }
    }
    // pictures no arena picks any more (zone-link 0.29.0)
    let picked: BTreeSet<PathBuf> = records
        .values()
        .flat_map(|r| r.graphics.values().flat_map(|m| m.values()))
        .map(|pk| graphics::picture_path(&p.pictures(), pk))
        .collect();
    for e in std::fs::read_dir(p.pictures())
        .into_iter()
        .flatten()
        .flatten()
    {
        if e.path().is_file() && !picked.contains(&e.path()) {
            store::remove_durably(&e.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every section the crate's code reads a setting of is one a module may
    /// not take ([`code_section`]): a section read by new code has to join
    /// the list too (oss-server#714). What it sees: a literal section as the
    /// first argument of `.get` and the typed getters, on the same line or
    /// the next, with a literal key after it; and every `const …SECTION…:
    /// &str` a section is named by. A section name built at run time
    /// (`Item<n>`, `Listen<n>`) it doesn't see; those are global-only.
    #[test]
    fn every_section_the_code_reads_is_a_server_section() {
        fn files(dir: &Path, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(dir).expect("src").flatten() {
                let path = e.path();
                if path.is_dir() {
                    files(&path, out);
                } else if path.extension().is_some_and(|x| x == "rs") {
                    out.push(path);
                }
            }
        }
        let mut all = Vec::new();
        files(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut all);
        let calls = [
            ".get(",
            ".get_int(",
            ".get_bool(",
            ".get_str(",
            ".get_u32(",
            ".get_i32(",
        ];
        let name_ok = |name: &str| {
            name.starts_with(|c: char| c.is_ascii_uppercase())
                && name.chars().all(|c| c.is_ascii_alphanumeric())
        };
        let mut read = BTreeSet::new();
        for path in &all {
            let text = std::fs::read_to_string(path).expect("source");
            for call in calls {
                for (at, _) in text.match_indices(call) {
                    // not in a comment
                    let line = text[..at].rsplit('\n').next().unwrap_or_default();
                    if line.trim_start().starts_with("//") {
                        continue;
                    }
                    let Some(rest) = text[at + call.len()..].trim_start().strip_prefix('"') else {
                        continue;
                    };
                    let Some(end) = rest.find('"') else { continue };
                    let name = &rest[..end];
                    let second = rest[end + 1..].trim_start();
                    if name_ok(name)
                        && second.starts_with(",")
                        && second[1..].trim_start().starts_with('"')
                    {
                        read.insert(name.to_owned());
                    }
                }
            }
            for line in text.lines() {
                let line = line.trim_start();
                let line = line.strip_prefix("pub ").unwrap_or(line);
                let Some((decl, value)) = line
                    .strip_prefix("const ")
                    .and_then(|l| l.split_once(": &str = \""))
                else {
                    continue;
                };
                let name = value.split('"').next().unwrap_or_default();
                if decl.contains("SECTION") && name_ok(name) {
                    read.insert(name.to_owned());
                }
            }
        }
        for seen in ["Flag", "General", "Rpg", "Staff", "Config"] {
            assert!(read.contains(seen), "{seen}: {read:?}");
        }
        let missing: Vec<&String> = read.iter().filter(|s| !code_section(s)).collect();
        assert!(missing.is_empty(), "not server sections: {missing:?}");
    }
    use crate::config::{ConfSource, MemSource};

    /// A file the install would remove is skipped: the search goes on to the
    /// next place on the path, where `inner` alone would have found it.
    #[test]
    fn rendered_find_skips_a_file_the_install_removes() {
        let inner = MemSource::new([
            ("arenas/turf/arena.conf", "[Misc]\n"),
            ("conf/arena.conf", "[Misc]\n"),
        ]);
        let root = Path::new("/zone");
        let src = Rendered {
            inner: &inner,
            root,
            files: BTreeMap::from([(root.join("arenas/turf/arena.conf"), None)]),
        };
        let repls = [('b', "turf"), ('n', "arena.conf")];
        assert_eq!(
            src.find(crate::config::search::CONFIG_SEARCH_PATH, &repls),
            Some(PathBuf::from("conf/arena.conf"))
        );
        assert_eq!(src.read(Path::new("arenas/turf/arena.conf")), None);
        // and with nothing later on the path, nothing is found
        let only = "arenas/%b/%n";
        assert_eq!(src.find(only, &repls), None);
        assert!(inner.find(only, &repls).is_some());
    }
}
