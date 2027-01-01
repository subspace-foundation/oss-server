//! An arena's NPCs: its `oss_npc` world, the packs it came from, and the fake
//! players of each living NPC.
//!
//! A world is built only for an arena with `[Npc] Packs`, when the arena is
//! created (with its `[Npc] SpawnN` NPCs) or when staff spawn an NPC into it.
//! Each tick the arena's players are passed in, the world steps, and its
//! events are acted on: `spawn` makes the NPC's fake players, `pos` moves
//! them, `emit` fires from them, `death` sends its kill and ends them, and
//! `say`, `bark` and `encounter` send their messages ([`outputs`]), at most
//! [`dialogue::BARKS_PER_SECOND`] barks a second; dialogue's events go to
//! [`dialogue`]. Every event about an NPC also goes to [`hud`], which sets
//! its HUD unit once the tick's events are done, and those the arena's
//! quest host wants to [`quest`]. A world
//! with no NPC for [`TEARDOWN_TICKS`] is dropped.
//!
//! The world is in a shared cell ([`SharedWorld`]) that the arena's Lua
//! `npc.roll_loot` rolls on ([`EngineRoller`]), also from a handler run
//! inside the step (a kill's, say), so it is borrowed only for one engine
//! call at a time ([`SharedWorld::run`]), never across a zone event or a
//! Lua call.
//!
//! [`outputs`]: super::outputs
//! [`quest`]: super::quest

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::{Rc, Weak};
use std::time::Instant;

use oss_npc::check::{CheckContext, NpcPack, PACK_MAX_UNPACKED, SettingDecl, standard_settings};
use oss_npc::engine::{PlayerState, Region, ShipFlight, WorldOptions};
use oss_npc::{Value, World};

use crate::arena::ArenaId;
use crate::lua::npc::{LootRoll, LootRoller, RollRefused};
use crate::lua::settings::{self, Kind, Manifest, Setting};
use crate::player::{ClientKind, PlayerId};
use crate::time::Ticks;
use crate::zone::Zone;

use super::combat::{Estimates, Tap, Target};
use super::dialogue;
use super::encounter;
use super::hud;
use super::limits::{self, Limits, TEARDOWN_TICKS};
use super::music;
use super::outputs::{self, EmitCounts};
use super::players::{self, NpcDef, NpcFakes};
use super::quest;
use super::rpg;

thread_local! {
    /// How many NPC worlds this thread has borrowed now ([`held`]).
    static HELD: Cell<u32> = const { Cell::new(0) };
}

/// Whether an NPC world is borrowed on this thread now: true only inside
/// [`SharedWorld::run`] and a roll. The Lua host checks that it is false
/// before each Lua call (in debug builds), so that no borrow is held across
/// one.
pub fn held() -> bool {
    HELD.with(|h| h.get() > 0)
}

/// A borrow of a world, counted for [`held`] while it lives.
struct Hold;

impl Hold {
    fn new() -> Self {
        HELD.with(|h| h.set(h.get() + 1));
        Hold
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        HELD.with(|h| h.set(h.get().saturating_sub(1)));
    }
}

/// An arena's engine world, shared with its [`EngineRoller`]s.
pub struct SharedWorld(Rc<RefCell<World>>);

impl SharedWorld {
    /// Shares `world`.
    pub fn new(world: World) -> Self {
        SharedWorld(Rc::new(RefCell::new(world)))
    }

    /// Runs the engine call `f` on the world, borrowed for `f` alone; `f`
    /// calls the engine only, never the zone or Lua. `None`, with a warning,
    /// if the world is borrowed already, which no host path does: a debug
    /// build stops there.
    pub fn run<R>(&self, f: impl FnOnce(&mut World) -> R) -> Option<R> {
        let Ok(mut w) = self.0.try_borrow_mut() else {
            debug_assert!(false, "npc: an NPC world borrowed twice");
            tracing::warn!(target: "npc", "an NPC engine call skipped: the world is busy");
            return None;
        };
        let _hold = Hold::new();
        Some(f(&mut w))
    }
}

/// `npc.roll_loot`'s roller for one arena (oss-server#649): the engine's
/// `roll_loot` host call on its world, at once. It holds the world weakly,
/// so a roll after the world is dropped or rebuilt finds no table; one made
/// while the world is borrowed (from inside another engine call) is
/// [`RollRefused::Busy`], never a panic.
#[derive(Debug)]
pub struct EngineRoller {
    world: Weak<RefCell<World>>,
    /// Each loot table the world has, `<pack_id>/<id>`, with its id in the
    /// engine (the file's stem under `server/loot/`).
    tables: Rc<BTreeMap<String, String>>,
}

impl LootRoller for EngineRoller {
    fn roll(&self, table: &str, pid: u16) -> Result<Vec<LootRoll>, RollRefused> {
        let world = self.world.upgrade().ok_or(RollRefused::Unknown)?;
        let mut w = world.try_borrow_mut().map_err(|_| RollRefused::Busy)?;
        let _hold = Hold::new();
        let id = self.tables.get(table).ok_or(RollRefused::Unknown)?;
        let events = w
            .roll_loot(id, i64::from(pid))
            .map_err(|_| RollRefused::Unknown)?;
        Ok(events.iter().filter_map(loot_roll).collect())
    }
}

/// A `loot` event's row, as `npc.roll_loot` answers it.
fn loot_roll(ev: &oss_npc::engine::Event) -> Option<LootRoll> {
    let kind = ev.get("kind").as_str()?;
    if !matches!(kind, "points" | "credits" | "item") {
        return None;
    }
    Some(LootRoll {
        kind: kind.to_owned(),
        amount: ev.get("amount").as_int().unwrap_or(0),
        item: ev.get("item").as_str().map(str::to_owned),
        roll: ev.get("roll").as_int().unwrap_or(0),
        need: ev.get("need").as_int().unwrap_or(0),
        won: matches!(ev.get("won"), Value::Bool(true)),
    })
}

/// The loot tables of a world built from files of `file_packs`:
/// `<pack_id>/<id>` and the engine's id.
fn loot_tables(file_packs: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    file_packs
        .iter()
        .filter_map(|(path, pack)| {
            let id = path.strip_prefix("server/loot/")?.strip_suffix(".toml")?;
            Some((format!("{pack}/{id}"), id.to_owned()))
        })
        .collect()
}

/// One arena's NPC world.
pub struct ArenaNpcs {
    /// The world.
    pub world: SharedWorld,
    /// [`loot_tables`] of its files, for its rollers.
    tables: Rc<BTreeMap<String, String>>,
    /// The pack directories it was built from.
    pub packs: Vec<String>,
    /// The pack id of each of its files, by path ([`Inputs::file_packs`]).
    pub file_packs: BTreeMap<String, String>,
    /// The NPC definitions, by id.
    pub defs: BTreeMap<String, NpcDef>,
    /// Each living NPC's fake players, by NPC index.
    pub fakes: BTreeMap<usize, NpcFakes>,
    /// The arena's limits.
    pub limits: Limits,
    /// The next engine tick.
    pub t: i64,
    /// The players passed in at the last step.
    pub players: BTreeSet<i64>,
    /// When the world last had no NPC, if it has none now.
    pub empty_since: Option<Ticks>,
    /// Each living NPC's damage taken, by player pid.
    pub damage: BTreeMap<usize, BTreeMap<i64, i64>>,
    /// The players spectating now, by pid, as last fed.
    pub spectating: BTreeSet<i64>,
    /// For each living NPC, the players who went into spectator mode or left
    /// the arena during its life and have not hit it again since, by pid:
    /// they get no share of its kill (#688). Their damage to it is kept here,
    /// with their name, for their return: a hit on it from a ship.
    pub forfeit: BTreeMap<usize, BTreeMap<i64, Forfeit>>,
    /// Its emits so far.
    pub emits: EmitCounts,
    /// Each living NPC's id and position, from its events.
    pub at: BTreeMap<usize, (String, (i64, i64))>,
    /// The weapon tap's copy of the arena, from the first shot near an NPC
    /// or by one.
    pub tap: Option<Tap>,
    /// Hits NPCs' shots are estimated to have made, waiting on the
    /// players' own reports ([`combat`](super::combat)).
    pub estimates: Estimates,
    /// How many estimated hits no report answered each player has had,
    /// each passed to the quest host as a `hit_taken`
    /// ([`quest::hit_estimated`]), while they are in the arena.
    pub estimated: BTreeMap<i64, u64>,
    /// What dialogue needs of each NPC, by id.
    pub talk: BTreeMap<String, dialogue::Talker>,
    /// The NPCs on the game HUD.
    pub hud: hud::ArenaHud,
    /// The bricks of encounters' locks and of `bricks` steps.
    pub bricks: encounter::ArenaBricks,
    /// NPCs' `[music]`, played from their encounters' events.
    pub music: music::ArenaMusic,
    /// The ids its spawners spawned at its last step, for the spawn queue.
    pub tried: BTreeSet<String>,
    /// NPCs the host spawned since its last step, whose fake players come
    /// at the next.
    pub pending: usize,
    /// Whether its spawners try again after a refusal: not when the arena
    /// sets the pack's `RespawnScale` to 0.
    pub spawners_retry: bool,
    /// The ids of the pack's quests.
    pub quest_ids: BTreeSet<String>,
    /// The NPCs the arena's quests spawned: each one's index in the quest
    /// engine, by NPC index.
    pub quest_spawns: BTreeMap<usize, usize>,
    /// Time spent in its step and in hit tracking, since the world was
    /// built ([`timings`]).
    pub timings: Timings,
}

/// The time one arena's NPC world has taken since it was built, for the
/// NPC benchmark (docs/benchmarks/npc.md): cumulative, so a reader takes
/// the difference between two reads. Only an arena with a world steps, so
/// one with no NPC pack has none and takes no time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Timings {
    /// Nanoseconds in the npc tick: the world's whole [`step`] (players fed
    /// in, the weapon tap's hits, the engine's step with its behaviours,
    /// skills and emits, and the step's events acted on).
    pub tick_ns: u64,
    /// Its steps.
    pub ticks: u64,
    /// Nanoseconds in hit tracking: the weapon tap taking a player's shot
    /// near an NPC ([`combat::on_position`](super::combat::on_position), from
    /// the arena's lookup on), and the tap's step of the shots in flight,
    /// which the npc tick also counts.
    pub track_ns: u64,
    /// The shots the tap took, and its steps with shots in flight.
    pub track_calls: u64,
}

/// Nanoseconds since `start`.
pub(super) fn ns_since(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// `arena`'s [`Timings`] since its world was built; all zero while it has
/// none (no NPC pack, or the world dropped as idle).
pub fn timings(zone: &Zone, arena: ArenaId) -> Timings {
    super::with(zone, |n| n.arenas.get(&arena).map(|st| st.timings))
        .flatten()
        .unwrap_or_default()
}

impl ArenaNpcs {
    /// A roller for `npc.roll_loot` on this world.
    pub fn roller(&self) -> Rc<dyn LootRoller> {
        Rc::new(EngineRoller {
            world: Rc::downgrade(&self.world.0),
            tables: self.tables.clone(),
        })
    }

    /// Fake players the arena's NPCs fly now.
    pub fn fake_count(&self) -> usize {
        self.fakes.values().map(|f| 1 + f.emitters.len()).sum()
    }

    /// Living NPCs.
    pub fn alive(&self) -> usize {
        self.fakes.len()
    }

    /// Living NPCs, and those the host spawned since its last step: what
    /// counts against the limits.
    pub fn counted(&self) -> usize {
        self.fakes.len() + self.pending
    }
}

/// Why an arena has no world.
#[derive(Debug, Clone, PartialEq)]
pub enum BuildError {
    /// It has no `[Npc] Packs`.
    NoPacks,
    /// A pack could not be read, or is invalid: the problems, one a line.
    Pack(Vec<String>),
}

/// Reads a pack directory's `server/` files, as pack paths.
fn read_pack_dir(dir: &Path, files: &mut BTreeMap<String, String>) -> Result<(), String> {
    fn walk(
        base: &Path,
        rel: &str,
        files: &mut BTreeMap<String, String>,
        bytes: &mut u64,
    ) -> Result<(), String> {
        let rd = std::fs::read_dir(base.join(rel)).map_err(|e| format!("{rel}: {e}"))?;
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let path = format!("{rel}/{name}");
            match e.file_type() {
                Ok(t) if t.is_dir() => walk(base, &path, files, bytes)?,
                Ok(t) if t.is_file() => {
                    let data =
                        std::fs::read(base.join(&path)).map_err(|e| format!("{path}: {e}"))?;
                    *bytes += data.len() as u64;
                    if *bytes > PACK_MAX_UNPACKED {
                        return Err("the pack unpacks to more than 16 MiB".into());
                    }
                    let text =
                        String::from_utf8(data).map_err(|_| format!("{path}: not UTF-8 text"))?;
                    if files.insert(path.clone(), text).is_some() {
                        return Err(format!("{path}: in more than one pack"));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
    let mut bytes = 0;
    walk(dir, "server", files, &mut bytes)
}

/// A safe pack directory: relative, without `..`.
fn safe_dir(p: &str) -> bool {
    let path = Path::new(p);
    !path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// The map's regions, exactly as their tiles.
pub(super) fn regions(zone: &Zone, arena: ArenaId) -> BTreeMap<String, Region> {
    let Some(map) = super::super::mapdata::arena_map(zone, arena) else {
        return BTreeMap::new();
    };
    regions_of(map)
}

/// The regions of the map of the arena named `arena`: its running map, else
/// the one its `arena.conf` names, read from disk.
fn regions_by_name(zone: &Zone, arena: &str) -> BTreeMap<String, Region> {
    use crate::config::search;
    use crate::modules::mapdata::{self, ArenaMap};
    if let Some(id) = zone.arenas.find(arena)
        && let Some(m) = mapdata::arena_map(zone, id)
    {
        return regions_of(m);
    }
    let src = zone.cfg.source();
    let map = crate::config::ConfigFile::load(src, Some(arena), "arena.conf")
        .and_then(|c| c.get("General", "Map").map(str::to_owned))
        .filter(|m| m.ends_with(".lvl") && search::is_valid_path(m))
        .and_then(|m| src.find(search::LVL_SEARCH_PATH, &[('b', arena), ('m', &m)]))
        .and_then(|p| src.read(Path::new(&p)));
    regions_of(&ArenaMap::from_bytes(map.as_deref().unwrap_or_default()))
}

/// A map's regions, exactly as their tiles.
fn regions_of(map: &crate::modules::mapdata::ArenaMap) -> BTreeMap<String, Region> {
    map.regions
        .iter()
        .filter(|r| !r.name.is_empty())
        .filter_map(|r| match Region::from_bitmap(&r.tiles) {
            Ok(region) => Some((r.name.clone(), region)),
            Err(e) => {
                tracing::warn!(target: "npc", region = %r.name, "region not usable for NPCs: {e}");
                None
            }
        })
        .collect()
}

/// The pack's declared settings, for the checker, and the arena's values
/// for them and for the engine's standard block, by key.
#[derive(Debug, Default)]
pub struct PackSettings {
    /// The settings `server/module.toml` declares, that a setting reference
    /// may name.
    pub decls: Vec<SettingDecl>,
    /// The arena's valid values, by key as declared. A key the arena leaves
    /// unset is absent, so each reference keeps its own default.
    pub values: BTreeMap<String, Value>,
    /// What of the arena's section was not used, as `(key, problem)`:
    /// `invalid` (a value not valid for its setting or the map) or `unknown`
    /// (a key that names no setting, or a second spelling of one). Each is
    /// logged when the settings are read.
    pub warnings: Vec<(String, &'static str)>,
}

/// The manifest path of a pack with a module.
const MANIFEST: &str = "server/module.toml";

/// Reads the arena's values (`section`, key → text, keys in any case) for
/// the settings of the pack of `files`: its module manifest's, and the
/// engine's standard block, by the module API's rules. A value that isn't
/// valid for its setting, and a key that names none, is left out with a
/// warning, so the default applies.
///
/// A `region`, `point` or `path` setting, which a place field may refer to,
/// is read from the map as the module API reads it, and reaches the engine
/// in map pixels (npc spec, Setting references): a region's name, a point
/// as `[x, y]` at the centre of its tile (`16 × t + 8`), a path as a list
/// of them. Its value is the arena's if valid, else the setting's own
/// default; with neither, it has none, and a reference to it is as if not
/// given. No place field refers to a `regions`, `staged_regions` or `stops`
/// setting, so their values are not read; they are declared to the checker
/// only, which refuses a reference to one (`setting_type`).
pub fn pack_settings(
    files: &BTreeMap<String, String>,
    section: &BTreeMap<String, String>,
    regions: &BTreeSet<String>,
) -> Result<PackSettings, BuildError> {
    let own = match files.get(MANIFEST) {
        Some(text) => {
            settings::parse_manifest(text)
                .map_err(|e| BuildError::Pack(vec![format!("{MANIFEST}: {e}")]))?
                .settings
        }
        None => Vec::new(),
    };
    let decls = own.iter().filter_map(decl).collect();
    let (own, map_bound): (Vec<Setting>, Vec<Setting>) =
        own.into_iter().partition(|s| !s.kind.map_bound());
    // the map-bound settings are read on their own, below: their keys are
    // not unknown to this read
    let map_keys: BTreeSet<String> = map_bound
        .iter()
        .map(|s| s.key.to_ascii_lowercase())
        .collect();
    let scalar: BTreeMap<String, String> = section
        .iter()
        .filter(|(k, _)| !map_keys.contains(&k.to_ascii_lowercase()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut all = standard(files);
    all.extend(own);
    let m = Manifest {
        id: String::new(),
        name: String::new(),
        version: String::new(),
        api: String::new(),
        summary: String::new(),
        pack: None,
        hud: None,
        settings: all,
        uses: Vec::new(),
    };
    let read = settings::read(&m, &scalar, regions)
        .map_err(|e| BuildError::Pack(vec![format!("{MANIFEST}: {e}")]))?;
    let mut warnings = read.warnings.clone();
    // a value not valid for its setting; a second spelling of a key (unknown)
    // leaves the first spelling's value standing
    let bad: BTreeSet<String> = warnings
        .iter()
        .filter(|(_, problem)| *problem == "invalid")
        .map(|(k, _)| k.to_ascii_lowercase())
        .collect();
    // only what the arena sets: a reference's own default stands for the rest
    let set: BTreeSet<String> = section.keys().map(|k| k.to_ascii_lowercase()).collect();
    let values = read
        .values
        .iter()
        .filter(|(k, _)| {
            let k = k.to_ascii_lowercase();
            set.contains(&k) && !bad.contains(&k)
        })
        .map(|(k, v)| (k.clone(), npc_value(v)))
        .collect::<BTreeMap<_, _>>();
    let mut values = values;
    for s in map_bound {
        if let Some(v) = map_value(&s, section, regions, &mut warnings) {
            values.insert(s.key.clone(), v);
        }
    }
    for (key, problem) in &warnings {
        tracing::warn!(target: "npc", key = %key, problem, "{}", warning_text(problem));
    }
    Ok(PackSettings {
        decls,
        values,
        warnings,
    })
}

/// What a settings warning means, for the log. An `invalid` value is not
/// used: a scalar reference takes its own default, a map-bound setting its
/// default if it has one, else none.
fn warning_text(problem: &str) -> &'static str {
    match problem {
        "invalid" => "pack setting value not valid for its setting or the map: not used",
        _ => "pack setting key not used: no setting has it, or another spelling of it is read",
    }
}

/// The value of the map-bound setting `s` that a place field may refer to
/// (`region`, `point`, `path`): the arena's, if valid for it and the map,
/// else its own default; `None` with neither, and for any other kind. What
/// of the section it could not use is added to `warnings`: an `invalid`
/// value, under the setting's declared key as every `invalid` warning is,
/// and a second spelling of its key as `unknown`, under that spelling (the
/// first, in bytewise order, is the one read, as the module API reads it).
fn map_value(
    s: &Setting,
    section: &BTreeMap<String, String>,
    regions: &BTreeSet<String>,
    warnings: &mut Vec<(String, &'static str)>,
) -> Option<Value> {
    if !matches!(s.kind, Kind::Region | Kind::Point | Kind::Path { .. }) {
        return None;
    }
    // this setting's key alone, so the others are not reported unknown
    let mine: BTreeMap<String, String> = section
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(&s.key))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let m = Manifest {
        id: String::new(),
        name: String::new(),
        version: String::new(),
        api: String::new(),
        summary: String::new(),
        pack: None,
        hud: None,
        settings: vec![s.clone()],
        uses: Vec::new(),
    };
    match settings::read(&m, &mine, regions) {
        Ok(read) => {
            warnings.extend(read.warnings);
            read.values.get(&s.key).map(npc_value)
        }
        // no valid value and no default
        Err(_) => {
            if mine.is_empty() {
                // the arena set nothing: nothing to report on each build
                tracing::debug!(target: "npc", key = %s.key, "pack setting has no value and no default: references to it are as if not given");
            } else {
                // its first spelling is the one read; any other is unknown
                warnings.push((s.key.clone(), "invalid"));
                warnings.extend(mine.keys().skip(1).map(|k| (k.clone(), "unknown")));
            }
            None
        }
    }
}

/// A declared setting as the checker reads it.
fn decl(s: &Setting) -> Option<SettingDecl> {
    let (kind, min, max) = match &s.kind {
        Kind::Int { min, max } => ("int", Some(*min as f64), Some(*max as f64)),
        Kind::Number { min, max } => ("number", Some(*min), Some(*max)),
        Kind::Bool => ("bool", None, None),
        Kind::Choice(_) => ("choice", None, None),
        Kind::Text { .. } => ("text", None, None),
        Kind::Region => ("region", None, None),
        Kind::Point => ("point", None, None),
        Kind::Path { .. } => ("path", None, None),
        Kind::Regions { .. } => ("regions", None, None),
        Kind::Staged { .. } => ("staged_regions", None, None),
        Kind::Stops { .. } => ("stops", None, None),
        _ => return None,
    };
    Some(SettingDecl {
        key: s.key.clone(),
        kind: kind.to_owned(),
        min,
        max,
    })
}

/// The engine's standard block for the NPCs of `files`, as settings.
fn standard(files: &BTreeMap<String, String>) -> Vec<Setting> {
    let setting = |key: String, kind: Kind, default: toml::Value| Setting {
        key,
        kind,
        label: String::new(),
        help: String::new(),
        group: String::new(),
        default: Some(default),
        advanced: false,
    };
    let mut out: Vec<Setting> = standard_settings()
        .iter()
        .filter_map(|d| {
            let key = d["key"].as_str()?.to_owned();
            let f = |k: &str| d[k].as_f64();
            let (kind, default) = match d["type"].as_str()? {
                "choice" => (
                    Kind::Choice(
                        d["choices"]
                            .as_array()?
                            .iter()
                            .filter_map(|c| c.as_str().map(str::to_owned))
                            .collect(),
                    ),
                    toml::Value::String(d["default"].as_str()?.to_owned()),
                ),
                "bool" => (Kind::Bool, toml::Value::Boolean(d["default"].as_bool()?)),
                "int" => (
                    Kind::Int {
                        min: f("min")? as i64,
                        max: f("max")? as i64,
                    },
                    toml::Value::Integer(f("default")? as i64),
                ),
                _ => (
                    Kind::Number {
                        min: f("min")?,
                        max: f("max")?,
                    },
                    toml::Value::Float(f("default")?),
                ),
            };
            Some(setting(key, kind, default))
        })
        .collect();
    let ids: Vec<&str> = files
        .keys()
        .filter_map(|p| p.strip_prefix("server/npcs/")?.strip_suffix(".npc.toml"))
        .filter(|id| !id.contains('/'))
        .collect();
    // the default stands for the NPC's own, the arena's value being left out
    // when unset
    for id in &ids {
        out.push(setting(
            format!("Prominence.{id}"),
            Kind::Int { min: 0, max: 4 },
            toml::Value::Integer(0),
        ));
    }
    for id in &ids {
        out.push(setting(
            format!("Enabled.{id}"),
            Kind::Bool,
            toml::Value::Boolean(true),
        ));
    }
    out
}

fn spawners_retry(values: &BTreeMap<String, Value>) -> bool {
    !values.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("RespawnScale") && oss_npc::engine::ppm(value) == 0
    })
}

#[test]
fn a_spectator_has_ship_nine_in_the_world() {
    use crate::player::Ship;
    // ships 1-8 are one more than the game's 0-7
    assert_eq!(world_ship(Ship(0)), 1);
    assert_eq!(world_ship(Ship(7)), 8);
    // a spectator is 9, not the Shark
    assert_eq!(world_ship(Ship(8)), 9);
}

#[test]
fn spawners_retry_uses_engine_ppm() {
    for (value, retry) in [
        (Value::Int(0), false),
        (Value::Float(0.0), false),
        (Value::Str("0".into()), false),
        (Value::Float(0.0000001), false),
        (Value::Float(0.000001), true),
    ] {
        let values = BTreeMap::from([("RespawnScale".into(), value)]);
        assert_eq!(spawners_retry(&values), retry, "{values:?}");
    }
}

/// A settings value as the engine takes it.
fn npc_value(v: &oss_sandbox::Value) -> Value {
    use oss_sandbox::Value as S;
    match v {
        S::Bool(b) => Value::Bool(*b),
        S::Number(n) if n.fract() == 0.0 && n.abs() < 9e15 => Value::Int(*n as i64),
        S::Number(n) => Value::Float(*n),
        S::String(b) => Value::Str(String::from_utf8_lossy(b).into_owned()),
        // a map-bound point, already in pixels: `[x, y]`, as a place's
        S::Object(o) => match (o.get("x"), o.get("y")) {
            (Some(x), Some(y)) => Value::List(vec![npc_value(x), npc_value(y)]),
            _ => Value::Null,
        },
        // a path: its points in order
        S::Array(a) => Value::List(a.iter().map(npc_value).collect()),
        _ => Value::Null,
    }
}

/// What a world and the arena's quest engine are built from: the arena's
/// packs, read and checked against its settings.
pub struct Inputs {
    /// The pack directories.
    pub packs: Vec<String>,
    /// The pack's files.
    pub pack: NpcPack,
    /// The pack id of each file, by path: that of the directory it came
    /// from ([`dialogue::dir_pack`]), so that each pack keeps its players'
    /// standings, flags and quest state under its own id.
    pub file_packs: BTreeMap<String, String>,
    /// The map's regions.
    pub regions: BTreeMap<String, Region>,
    /// The pack's settings and the arena's values for them.
    pub ps: PackSettings,
    /// The arena's reserved ships, 0–7.
    pub reserved: [bool; 8],
    /// The arena's limits.
    pub lim: Limits,
    /// The random seed.
    pub seed: u64,
    /// Each ship's flight settings, from the arena's settings: NPCs fly as
    /// players' ships do there.
    pub ships: BTreeMap<i64, ShipFlight>,
}

/// Whether the arena named `arena` could build its world with the config
/// `cfg` (the arena's config as it would be): its `[Npc] Packs`, in their
/// order, with the pack `fresh` (its directory and its `server/` files)
/// read from those files, not from disk. A throwaway build, read as
/// [`inputs`] reads a running arena's, with its map's regions. It catches a
/// file that two packs both have, the packs' limits together, reserved
/// ships and settings, and a reference the merged pack cannot resolve. An
/// arena whose packs do not list `fresh` passes. The problems, one a line.
pub fn check_packs(
    zone: &Zone,
    arena: &str,
    cfg: &crate::config::ConfigFile,
    fresh: (&str, &BTreeMap<String, String>),
) -> Result<(), Vec<String>> {
    let packs = limits::packs(cfg);
    if !packs.iter().any(|p| p == fresh.0) {
        return Ok(());
    }
    let into = |e: BuildError| match e {
        BuildError::NoPacks => vec!["no NPC packs".to_owned()],
        BuildError::Pack(p) => p,
    };
    let inputs = read_inputs(
        zone,
        cfg,
        packs,
        regions_by_name(zone, arena),
        Some(fresh),
        0,
    )
    .map_err(into)?;
    build_from(ArenaId(u32::MAX), inputs)
        .map(|_| ())
        .map_err(into)
}

/// Reads what `arena`'s world is built from.
pub fn inputs(zone: &Zone, arena: ArenaId) -> Result<Inputs, BuildError> {
    let a = zone.arenas.get(arena).ok_or(BuildError::NoPacks)?;
    let cfg = a.cfg.clone();
    let packs = limits::packs(&cfg);
    if packs.is_empty() {
        return Err(BuildError::NoPacks);
    }
    let seed = u64::from(arena.0) ^ zone.now().0;
    read_inputs(zone, &cfg, packs, regions(zone, arena), None, seed)
}

/// What a world is built from, as [`inputs`] and [`check_packs`] both read
/// it: the files of `packs` in their order (`fresh`'s from memory), checked
/// against the arena config `cfg` and `regions`.
fn read_inputs(
    zone: &Zone,
    cfg: &crate::config::ConfigFile,
    packs: Vec<String>,
    regions: BTreeMap<String, Region>,
    fresh: Option<(&str, &BTreeMap<String, String>)>,
    seed: u64,
) -> Result<Inputs, BuildError> {
    let root = zone.dir.as_ref().map(|d| d.root().to_path_buf());
    let mut files = BTreeMap::new();
    let mut file_packs = BTreeMap::new();
    for p in &packs {
        if let Some((_, given)) = fresh.filter(|(dir, _)| dir == p) {
            for (path, text) in given {
                if files.insert(path.clone(), text.clone()).is_some() {
                    return Err(BuildError::Pack(vec![format!(
                        "{p}: {path}: in more than one pack"
                    )]));
                }
            }
        } else {
            let Some(root) = root.as_ref().filter(|_| safe_dir(p)) else {
                return Err(BuildError::Pack(vec![format!(
                    "{p}: not a directory inside the zone"
                )]));
            };
            read_pack_dir(&root.join(p), &mut files)
                .map_err(|e| BuildError::Pack(vec![format!("{p}: {e}")]))?;
        }
        // no file is in two packs, so the files new since the last are
        // this one's
        let id = dialogue::dir_pack(p);
        for path in files.keys() {
            file_packs.entry(path.clone()).or_insert_with(|| id.clone());
        }
    }
    let pack = NpcPack { files };
    if let Err(problem) = pack.within_limits() {
        return Err(BuildError::Pack(vec![problem.message]));
    }
    let names: BTreeSet<String> = regions.keys().cloned().collect();
    let ps = pack_settings(&pack.files, &limits::pack_section(cfg), &names)?;
    Ok(Inputs {
        packs,
        pack,
        file_packs,
        regions,
        ps,
        reserved: limits::reserved_ships(cfg),
        lim: Limits::read(zone.cfg.global(), cfg),
        seed,
        ships: ships(cfg),
    })
}

/// The arena's ships' flight settings, from its client settings (as sent to
/// players, without overrides). NPCs read them when they spawn. A setting
/// the arena leaves at 0 (unset) takes the engine's default, so an NPC in a
/// ship the arena does not configure still flies.
pub fn ships(cfg: &crate::config::ConfigFile) -> BTreeMap<i64, ShipFlight> {
    let block = crate::clientset::load(cfg).block;
    let cs = match oss_proto::ClientSettings::decode(block.as_bytes()) {
        Ok(cs) => cs,
        Err(e) => {
            tracing::warn!(target: "npc", error = ?e, "the arena's client settings do not decode; NPC ships fly with the engine's defaults");
            return BTreeMap::new();
        }
    };
    let d = ShipFlight::default();
    let or = |v: i64, default: i64| if v > 0 { v } else { default };
    ShipFlight::from_arena(&oss_sim::ArenaSettings::from_client_settings(&cs))
        .into_iter()
        .map(|(k, s)| {
            let s = ShipFlight {
                initial_rotation: or(s.initial_rotation, d.initial_rotation),
                maximum_rotation: or(s.maximum_rotation, d.maximum_rotation),
                initial_thrust: or(s.initial_thrust, d.initial_thrust),
                maximum_thrust: or(s.maximum_thrust, d.maximum_thrust),
                initial_speed: or(s.initial_speed, d.initial_speed),
                maximum_speed: or(s.maximum_speed, d.maximum_speed),
            };
            (k, s)
        })
        .collect()
}

/// Builds the world for `arena` from its config.
pub fn build(zone: &Zone, arena: ArenaId) -> Result<ArenaNpcs, BuildError> {
    build_from(arena, inputs(zone, arena)?)
}

/// Builds the world for `arena` from `inputs`.
pub fn build_from(arena: ArenaId, inputs: Inputs) -> Result<ArenaNpcs, BuildError> {
    let Inputs {
        packs,
        pack,
        file_packs,
        regions,
        ps,
        reserved,
        lim,
        seed,
        ships,
    } = inputs;
    let names: BTreeSet<String> = regions.keys().cloned().collect();
    let cx = CheckContext {
        settings: ps.decls.clone(),
        regions: Some(names),
        reserved_ships: (0..8)
            .filter(|&s| reserved[s])
            .map(|s| Value::Int(s as i64 + 1))
            .collect(),
        ..CheckContext::default()
    };
    let opts = WorldOptions {
        seed,
        pack_id: dialogue::pack_id(&packs),
        file_packs: file_packs.clone(),
        zone: lim.engine(),
        regions,
        values: ps.values.clone(),
        sample_every: limits::SAMPLE_EVERY,
        ships,
        ..WorldOptions::default()
    };
    let world = World::new(&pack, &cx, opts).map_err(|e| match e {
        oss_npc::engine::WorldError::InvalidPack(report) => BuildError::Pack(
            report
                .problems
                .iter()
                .filter(|p| p.severity == oss_npc::check::Severity::Error)
                .map(|p| {
                    format!(
                        "{}{}: {}",
                        p.file.as_deref().unwrap_or("(pack)"),
                        p.field
                            .as_deref()
                            .map(|f| format!(" {f}"))
                            .unwrap_or_default(),
                        p.message
                    )
                })
                .collect(),
        ),
        oss_npc::engine::WorldError::BadPackId => BuildError::Pack(vec!["bad pack id".into()]),
    })?;
    Ok(ArenaNpcs {
        defs: players::read_defs(&pack.files),
        talk: dialogue::talkers(&pack.files),
        hud: hud::ArenaHud::new(arena, hud::defs(&pack.files, &ps)),
        bricks: encounter::ArenaBricks::new(arena),
        music: music::ArenaMusic::new(arena, music::defs(&pack.files)),
        tried: BTreeSet::new(),
        pending: 0,
        spawners_retry: spawners_retry(&ps.values),
        quest_ids: quest::quest_ids(&pack.files),
        quest_spawns: BTreeMap::new(),
        world: SharedWorld::new(world),
        tables: Rc::new(loot_tables(&file_packs)),
        packs,
        file_packs,
        fakes: BTreeMap::new(),
        limits: lim,
        t: 0,
        players: BTreeSet::new(),
        empty_since: None,
        damage: BTreeMap::new(),
        spectating: BTreeSet::new(),
        forfeit: BTreeMap::new(),
        emits: EmitCounts::default(),
        at: BTreeMap::new(),
        tap: None,
        estimates: Estimates::default(),
        estimated: BTreeMap::new(),
        timings: Timings::default(),
    })
}

/// A spawn parameter's value: a whole number if it reads as one, else text.
fn param(v: &str) -> Value {
    v.parse::<i64>()
        .map_or_else(|_| Value::Str(v.to_owned()), Value::Int)
}

/// Spawn parameters from `key=value` pairs.
pub fn params(pairs: &[(String, String)]) -> BTreeMap<String, Value> {
    pairs.iter().map(|(k, v)| (k.clone(), param(v))).collect()
}

/// A player's ship as the world takes it: 1–8, one more than the game's
/// 0–7, and 9 for a spectator, the spectator ship, as the quest engine
/// reads it (npc 0.27.0). The engine stores it as given and reads it only
/// for the `ship` condition, so a condition such as `ship >= 9` holds for a
/// spectator in dialogue as in quests. Ship 9 alone takes a spectator out
/// of the world (npc 0.35.0), so no NPC targets them.
pub(crate) fn world_ship(ship: crate::player::Ship) -> i64 {
    if ship.is_spec() {
        9
    } else {
        i64::from(ship.0.min(7)) + 1
    }
}

/// Passes the arena's players to the world: real players present in it,
/// alive when not dead ([`super::is_dead`]), spectating or not: a
/// spectator's ship 9 takes them out of the world, and `alive` stays as it
/// is for when they take a ship (npc 0.35.0). Players gone since the last
/// step are removed.
fn feed_players(zone: &Zone, arena: ArenaId, st: &mut ArenaNpcs) {
    let mut now = BTreeSet::new();
    let prog = dialogue::progression(zone);
    for p in zone.players.in_arena(arena) {
        if p.kind == ClientKind::Fake {
            continue;
        }
        let pid = i64::from(p.id.0);
        now.insert(pid);
        // what a waiting estimate is checked against
        st.estimates.seen(
            pid,
            p.pos.time,
            (i64::from(p.pos.x), i64::from(p.pos.y)),
            (i64::from(p.pos.xspeed), i64::from(p.pos.yspeed)),
        );
        if p.ship.is_spec() {
            if st.spectating.insert(pid) {
                went_away(st, pid, &p.name);
            }
        } else {
            st.spectating.remove(&pid);
        }
        // read from the zone first: the engine call reads nothing else
        let state = PlayerState {
            name: p.name.clone(),
            x: i64::from(p.pos.x),
            y: i64::from(p.pos.y),
            ship: world_ship(p.ship),
            freq: i64::from(p.freq),
            level: dialogue::level_with(prog.as_deref(), zone, p.id),
            alive: !super::is_dead(zone, p.id),
            present: true,
        };
        st.world.run(|eng| eng.set_player(pid, state));
    }
    st.spectating.retain(|pid| now.contains(pid));
    for gone in st.players.difference(&now) {
        st.world.run(|eng| eng.remove_player(*gone));
        st.estimates.forget(*gone);
        st.estimated.remove(gone);
    }
    st.players = now;
}

/// A share of a living NPC's kill that a player gave up by going away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forfeit {
    /// The player's name when they went: a player given their id later is
    /// not them.
    pub name: String,
    /// Their damage to the NPC, out of its tally while they are away.
    pub damage: i64,
}

/// Player `pid`, named `name`, went away from the arena's NPCs: into
/// spectator mode (out of the NPC world, npc 0.35.0) or out of the arena
/// (#688). Their damage comes out of the tally of every living NPC they
/// hurt, so no kill is credited to them for it, and they get no share of
/// those NPCs' kills, which the engine still counts them in, until they hit
/// that NPC again from a ship ([`back_in`]). An NPC they never hurt is not
/// marked: a player given their id later loses nothing of it.
pub(super) fn went_away(st: &mut ArenaNpcs, pid: i64, name: &str) {
    for (&n, by) in &mut st.damage {
        // only an NPC they hurt: one who passed by or watched marks nothing,
        // so a player given their id later loses no share of it
        let Some(damage) = by.remove(&pid).filter(|&d| d > 0) else {
            continue;
        };
        let f = st
            .forfeit
            .entry(n)
            .or_default()
            .entry(pid)
            .or_insert_with(|| Forfeit {
                name: name.to_owned(),
                damage: 0,
            });
        if f.name.eq_ignore_ascii_case(name) {
            f.damage = f.damage.saturating_add(damage);
        }
    }
}

/// A hit of `amount` on NPC `n` from player `pid`, on a ship (a spectator's
/// hit does nothing in the engine): if they gave up their share of `n` by
/// going away, it is theirs again, with the damage they had done, so their
/// tally, their credit and the share their loot window shows are what the
/// engine pays on. A player given a leaver's id is not the leaver: their
/// hits count for credit, but the leaver's forfeit stands, so they never get
/// the leaver's share.
fn back_in(zone: &Zone, st: &mut ArenaNpcs, n: usize, pid: i64, amount: i64) {
    if amount <= 0 {
        return;
    }
    let Some(by) = st.forfeit.get_mut(&n) else {
        return;
    };
    let name = u16::try_from(pid)
        .ok()
        .and_then(|id| zone.players.get(PlayerId(id)))
        .map(|p| p.name.as_str());
    if by
        .get(&pid)
        .is_none_or(|f| !name.is_some_and(|name| f.name.eq_ignore_ascii_case(name)))
    {
        return;
    }
    if let Some(f) = by.remove(&pid)
        && f.damage > 0
    {
        let d = st.damage.entry(n).or_default().entry(pid).or_default();
        *d = d.saturating_add(f.damage);
    }
}

/// Whether the engine's `xp` or `loot` event `ev` of NPC `n`'s kill is for a
/// player who forfeited their share of it ([`went_away`]).
fn forfeited(st: &ArenaNpcs, n: usize, ev: &oss_npc::engine::Event) -> bool {
    ev.get("pid")
        .as_int()
        .is_some_and(|pid| st.forfeit.get(&n).is_some_and(|f| f.contains_key(&pid)))
}

/// Flies the shots an NPC just sent in the arena's copy, for the hit
/// estimate ([`combat`](super::combat)); builds the copy if the arena has
/// none yet and a player is there to take its settings from.
fn npc_shots(
    zone: &mut Zone,
    arena: ArenaId,
    st: &mut ArenaNpcs,
    shots: &[(PlayerId, oss_proto::position::C2SPosition)],
) {
    if shots.is_empty() {
        return;
    }
    if st.tap.is_none() {
        let Some(p) = zone
            .players
            .in_arena(arena)
            .find(|p| p.kind != ClientKind::Fake)
            .map(|p| p.id)
        else {
            return;
        };
        st.tap = Tap::new(zone, arena, p);
    }
    let Some(tap) = st.tap.as_mut() else {
        return;
    };
    for (pid, pkt) in shots {
        if let Some(f) = zone.players.get(*pid) {
            tap.fire_npc(*pid, f.ship.0.min(7), f.freq, pkt);
        }
    }
}

/// The living NPCs, as the weapon tap aims at them.
pub fn targets(st: &ArenaNpcs) -> Vec<Target> {
    st.at
        .iter()
        .filter_map(|(&n, (id, at))| Some(Target::of(n, st.defs.get(id)?, *at)))
        .collect()
}

/// True if a living NPC is within `TrackPx` of (`x`, `y`).
pub fn tracked(st: &ArenaNpcs, (x, y): (i64, i64)) -> bool {
    let r = st.limits.track_px;
    st.at
        .values()
        .any(|(_, (nx, ny))| (nx - x) * (nx - x) + (ny - y) * (ny - y) <= r * r)
}

/// Steps one arena's world a tick and acts on its events, after the hits
/// of players' shots in flight; the time it takes goes into its
/// [`Timings`].
pub fn step(zone: &mut Zone, arena: ArenaId, st: &mut ArenaNpcs, fakes_elsewhere: usize) {
    let start = Instant::now();
    step_world(zone, arena, st, fakes_elsewhere);
    st.timings.tick_ns = st.timings.tick_ns.saturating_add(ns_since(start));
    st.timings.ticks += 1;
}

/// [`step`]'s work.
fn step_world(zone: &mut Zone, arena: ArenaId, st: &mut ArenaNpcs, fakes_elsewhere: usize) {
    feed_players(zone, arena, st);
    // the copy follows the arena's bricks each tick, with nothing in flight
    // too, so it sees a lift at most a tick late (costing nothing while the
    // grid and the brick list are as they were)
    if let (Some(t), Some(g)) = (st.tap.as_mut(), super::combat::arena_grid(zone, arena)) {
        t.sync(&g, &super::combat::LiveBricks::of(zone, arena));
    }
    if st.tap.as_ref().is_some_and(|t| t.in_flight() > 0) {
        let tracking = Instant::now();
        let targets = targets(st);
        let victims = st
            .tap
            .as_ref()
            .map(|t| super::combat::victims(zone, arena, t))
            .unwrap_or_default();
        let stepped = st
            .tap
            .as_mut()
            .map(|t| t.step(&targets, &victims))
            .unwrap_or_default();
        let (now, wire) = (zone.now().0, zone.now().wire());
        for s in stepped.struck {
            st.estimates.struck(s, now, wire);
        }
        for h in stepped.hits {
            st.world
                .run(|eng| eng.hit(h.npc, h.pid, h.part.as_deref(), h.weapon, h.damage));
        }
        st.timings.track_ns = st.timings.track_ns.saturating_add(ns_since(tracking));
        st.timings.track_calls += 1;
    }
    if !st.estimates.is_empty() {
        for pid in st.estimates.due(zone.now().0) {
            *st.estimated.entry(pid).or_default() += 1;
            quest::hit_estimated(zone, arena, pid);
        }
    }
    let t = st.t;
    st.world.run(|eng| eng.step(t));
    st.t += 1;
    st.tried.clear();
    st.pending = 0;
    let mut spoils = rpg::Spoils::default();
    let mut hp_changed = BTreeSet::new();
    let mut warped = BTreeSet::new();
    for ev in st.world.run(|eng| eng.take_events()).unwrap_or_default() {
        let npc = ev.get("npc").as_int().and_then(|n| usize::try_from(n).ok());
        let at = (
            ev.get("x").as_int().unwrap_or(0),
            ev.get("y").as_int().unwrap_or(0),
        );
        let hp = ev.get("hp").as_int();
        if let Some(n) = npc {
            hud::on_event(zone, arena, st, n, &ev);
            encounter::on_event(zone, st, n, &ev);
            music::on_event(st, n, &ev);
            quest::on_world_event(zone, arena, st, n, &ev, &mut hp_changed);
        }
        if ev.ev == "spawn" && ev.get("by").as_int().is_none() && ev.get("respawn").is_null() {
            // neither a summon nor a respawn: a spawner's, in a step
            if let Some(id) = ev.get("id").as_str() {
                st.tried.insert(id.to_owned());
            }
        }
        if ev.ev == "call_refused" {
            // a queued call the engine turned down in this step: the asker
            // already had its answer, so this is only worth a debug line
            tracing::debug!(
                target: "npc",
                arena = ?arena,
                call = ev.get("do").as_str().unwrap_or(""),
                npc = ev.get("npc").as_int(),
                number = ev.get("number").as_int(),
                why = ev.get("why").as_str().unwrap_or(""),
                "engine refused a queued call"
            );
        }
        match (ev.ev, npc) {
            ("spawn", Some(n)) => on_spawn(
                zone,
                arena,
                st,
                n,
                ev.get("id").as_str(),
                at,
                hp,
                fakes_elsewhere,
            ),
            ("death", Some(n)) => {
                let who = quest::npc_of(st, n);
                let killer = ev.get("killer").as_int();
                let to = outputs::credit(zone, arena, st.damage.get(&n), killer);
                quest::npc_died(zone, arena, st, n, who, to);
                let name = st
                    .at
                    .remove(&n)
                    .and_then(|(id, _)| st.defs.get(&id).map(|d| d.name.clone()))
                    .unwrap_or_default();
                let tally = st.damage.remove(&n);
                spoils.death(n, &name, tally.as_ref());
                if let Some(f) = st.fakes.remove(&n) {
                    dialogue::npc_gone(zone, f.body);
                    outputs::kill(zone, &f, to);
                    players::end(zone, &f);
                }
            }
            ("hit", Some(n)) => {
                outputs::hit(&mut st.damage, &ev);
                if let (Some(pid), Some(amount)) =
                    (ev.get("pid").as_int(), ev.get("amount").as_int())
                {
                    back_in(zone, st, n, pid, amount);
                }
            }
            ("emit", Some(n)) => {
                if let Some(f) = st.fakes.get_mut(&n) {
                    let shots = outputs::emit(zone, f, &ev, &mut st.emits);
                    npc_shots(zone, arena, st, &shots);
                } else {
                    st.emits.dropped += ev
                        .get("dropped")
                        .as_int()
                        .and_then(|d| u64::try_from(d).ok())
                        .unwrap_or(0);
                }
            }
            ("xp", Some(n))
                if ev.get("reason").as_str() == Some("kill") && forfeited(st, n, &ev) => {}
            ("loot", Some(n)) if forfeited(st, n, &ev) => {}
            ("xp", Some(n)) if ev.get("reason").as_str() == Some("kill") => spoils.xp(n, &ev),
            ("loot", Some(n)) => spoils.loot(n, &ev),
            ("bark", Some(_)) if !dialogue::bark_allowed(zone, arena) => {}
            ("dialog" | "dialog_close" | "action" | "xp", Some(n)) => {
                dialogue::on_event(zone, arena, st, n, &ev);
            }
            ("say" | "bark" | "encounter", Some(n)) => {
                let name = st
                    .world
                    .run(|eng| eng.summary())
                    .unwrap_or_default()
                    .as_array()
                    .and_then(|a| a.iter().find(|x| x["npc"].as_u64() == Some(n as u64)))
                    .and_then(|x| x["id"].as_str().map(str::to_owned))
                    .and_then(|id| st.defs.get(&id).map(|d| d.name.clone()))
                    .unwrap_or_default();
                let at = st.fakes.get(&n).and_then(NpcFakes::position);
                outputs::message(zone, arena, &ev, &name, at);
            }
            ("pos", Some(n)) | ("warp", Some(n)) => {
                // the position itself goes out below, from the engine's motion
                if ev.ev == "warp" {
                    warped.insert(n);
                }
                if let (Some(f), Some(hp)) = (st.fakes.get_mut(&n), hp) {
                    f.hp = hp;
                }
            }
            _ => {}
        }
    }
    // a kill's shares come in its tick; an NPC gone by its end forfeits no more
    let ArenaNpcs {
        forfeit,
        at,
        damage,
        ..
    } = &mut *st;
    forfeit.retain(|n, _| at.contains_key(n) || damage.contains_key(n));
    send_motion(zone, st, t, &warped);
    quest::hp_changes(zone, arena, st, &hp_changed);
    rpg::settle(zone, arena, spoils);
    encounter::tick(zone, st);
    music::tick(zone, st);
    hud::refresh(zone, arena, st);
}

/// Each living NPC's motion after the tick `t`: where shots are tested
/// against it, and its position packet when one is due (see
/// [`players::send_position`]). A dead NPC is skipped, as its motion keeps
/// the velocity it died with.
fn send_motion(zone: &mut Zone, st: &mut ArenaNpcs, t: i64, warped: &BTreeSet<usize>) {
    let hz = st.limits.position_hz;
    for (&n, f) in st.fakes.iter_mut() {
        let Some(m) = st
            .world
            .run(|eng| eng.motion(n))
            .flatten()
            .filter(|m| m.alive)
        else {
            continue;
        };
        let warp = warped.contains(&n);
        let mo = players::Motion::of(f, &m, warp);
        if let Some(e) = st.at.get_mut(&n) {
            e.1 = mo.at;
        }
        let hp = f.hp;
        players::send_position(zone, f, mo, hp, t, warp, hz);
    }
}

#[allow(clippy::too_many_arguments)]
fn on_spawn(
    zone: &mut Zone,
    arena: ArenaId,
    st: &mut ArenaNpcs,
    n: usize,
    id: Option<&str>,
    at: (i64, i64),
    hp: Option<i64>,
    fakes_elsewhere: usize,
) {
    if let Some(old) = st.fakes.remove(&n) {
        // a respawn of an NPC whose fakes are still up
        dialogue::npc_gone(zone, old.body);
        players::end(zone, &old);
    }
    st.damage.remove(&n);
    st.forfeit.remove(&n);
    st.at.remove(&n);
    let Some(def) = id.and_then(|id| st.defs.get(id)).cloned() else {
        // no body to show
        hud::gone(zone, st, n);
        return;
    };
    let room = st.limits.max_npc_fake as usize;
    if fakes_elsewhere + st.fake_count() + def.fakes() > room {
        tracing::warn!(target: "npc", npc = n, id = id.unwrap_or(""), "MaxNpcFake reached; NPC removed");
        st.world.run(|eng| eng.despawn(n));
        hud::gone(zone, st, n);
        return;
    }
    let hp = hp.unwrap_or(1);
    match players::create(zone, arena, &def, hp, st.t) {
        Some(mut f) => {
            let m = st
                .world
                .run(|eng| eng.motion(n))
                .flatten()
                .filter(|m| m.alive)
                .map_or(
                    players::Motion {
                        at,
                        v: (0, 0),
                        rot: 0,
                    },
                    |m| players::Motion::of(&mut f, &m, true),
                );
            players::send_position(zone, &mut f, m, hp, st.t, true, st.limits.position_hz);
            st.fakes.insert(n, f);
            if let Some(id) = id {
                st.at.insert(n, (id.to_owned(), at));
            }
        }
        None => {
            tracing::warn!(target: "npc", npc = n, "no free player slot; NPC removed");
            st.world.run(|eng| eng.despawn(n));
            hud::gone(zone, st, n);
        }
    }
}

/// Removes NPC `n` now, without a death.
pub fn despawn(zone: &mut Zone, arena: ArenaId, st: &mut ArenaNpcs, n: usize) {
    quest::npc_gone(zone, arena, st, n);
    st.world.run(|eng| eng.despawn(n));
    hud::gone(zone, st, n);
    music::gone(zone, st, n);
    encounter::lift(zone, st, n);
    st.at.remove(&n);
    st.damage.remove(&n);
    st.forfeit.remove(&n);
    st.quest_spawns.remove(&n);
    if let Some(f) = st.fakes.remove(&n) {
        dialogue::npc_gone(zone, f.body);
        players::end(zone, &f);
    }
}

/// Ends every fake player of the arena's NPCs.
pub fn end_all(zone: &mut Zone, st: &mut ArenaNpcs) {
    hud::gone_all(zone, st);
    music::gone_all(zone, st);
    encounter::lift_all(zone, st);
    for (_, f) in std::mem::take(&mut st.fakes) {
        dialogue::npc_gone(zone, f.body);
        players::end(zone, &f);
    }
}

/// True once the world has had no NPC for [`TEARDOWN_TICKS`].
pub fn idle_long_enough(zone: &Zone, st: &mut ArenaNpcs) -> bool {
    let listed = st
        .world
        .run(|eng| eng.summary())
        .unwrap_or_default()
        .as_array()
        .is_some_and(|a| !a.is_empty());
    if listed {
        st.empty_since = None;
        return false;
    }
    let now = zone.now();
    let since = *st.empty_since.get_or_insert(now);
    now.0.saturating_sub(since.0) >= TEARDOWN_TICKS
}

/// The fake players of `arena`'s NPCs, for tests.
pub fn fakes_of(zone: &Zone, arena: ArenaId) -> Vec<PlayerId> {
    super::with(zone, |n| {
        n.arenas.get(&arena).map(|a| {
            a.fakes
                .values()
                .flat_map(|f| f.all().collect::<Vec<_>>())
                .collect()
        })
    })
    .flatten()
    .unwrap_or_default()
}

#[cfg(test)]
mod map_settings {
    //! An arena's map-bound pack settings reach the world (#385).
    use super::*;
    use crate::config::ConfigFile;

    /// The pack's manifest: a `path` setting with no default, a `path`
    /// setting with one, a `point`, a `region` and a `regions` setting.
    const MANIFEST: &str = r#"id = "yard"
name = "Yard"
version = "1.0.0"
api = "0.4.0"

[[setting]]
key = "Route"
type = "path"
label = "Patrol route"

[[setting]]
key = "Lap"
type = "path"
label = "Lap"
default = [[5, 5], [6, 5]]

[[setting]]
key = "Post"
type = "point"
label = "Post"
default = [10, 10]

[[setting]]
key = "Yard"
type = "region"
label = "Yard"

[[setting]]
key = "Zones"
type = "regions"
label = "Zones"
"#;

    /// NPC `p`, a drone patrolling the path its `path` field gives, once.
    pub(super) fn npc(path: &str) -> String {
        format!(
            "format = 1\nid = \"p\"\nname = \"P\"\nattitude = \"hostile\"\nflight = \"drone\"\n\n\
             [stats]\nhp = 100\nship = 3\nspeed = 200\n[behaviour]\ninitial = \"w\"\n\
             states = [ {{ id = \"w\", kind = \"patrol\", path = {path}, speed = 200, loop = \"once\" }} ]\n"
        )
    }

    /// The pack of `npc` with the manifest, and the map's one region `pen`.
    fn pack(npc: &str) -> (BTreeMap<String, String>, BTreeMap<String, Region>) {
        let files = BTreeMap::from([
            (super::MANIFEST.to_owned(), MANIFEST.to_owned()),
            ("server/npcs/p.npc.toml".to_owned(), npc.to_owned()),
        ]);
        let pen = Region::from_tile_rects(&[(100, 100, 4, 4)]).expect("region");
        (files, BTreeMap::from([("pen".to_owned(), pen)]))
    }

    fn section(text: &str) -> BTreeMap<String, String> {
        text.lines()
            .filter_map(|l| l.split_once(" = "))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    /// The world of `npc` under the arena values `values`.
    pub(super) fn build_with(npc: &str, values: &str) -> Result<ArenaNpcs, BuildError> {
        let (files, regions) = pack(npc);
        let names = regions.keys().cloned().collect();
        let ps = pack_settings(&files, &section(values), &names)?;
        let empty = ConfigFile::from_text("");
        build_from(
            ArenaId(0),
            Inputs {
                packs: vec!["yard.npcs".to_owned()],
                pack: NpcPack { files },
                file_packs: BTreeMap::new(),
                regions,
                ps,
                reserved: [false; 8],
                lim: Limits::read(&empty, &empty),
                seed: 1,
                ships: BTreeMap::new(),
            },
        )
    }

    /// Where `p`, spawned at the pixel (168, 168), is after 5 seconds.
    fn end_of_patrol(npc: &str, values: &str) -> (i64, i64) {
        let st = build_with(npc, values).expect("the world builds");
        st.world.run(|eng| eng.step(0));
        st.world
            .run(|eng| eng.spawn("p", (168, 168), BTreeMap::new()))
            .flatten()
            .expect("spawned");
        for t in 1..=500 {
            st.world.run(|eng| eng.step(t));
        }
        let s = &st.world.run(|eng| eng.summary()).unwrap_or_default()[0];
        (s["x"].as_i64().expect("x"), s["y"].as_i64().expect("y"))
    }

    #[test]
    fn an_npc_patrols_the_arena_s_path() {
        // tiles (10, 10) and (20, 10): pixels (168, 168) and (328, 168)
        let route = npc(r#"{ setting = "Route" }"#);
        assert_eq!(end_of_patrol(&route, "Route = 10,10;20,10"), (328, 168));
        // the key in any case, and another path
        assert_eq!(end_of_patrol(&route, "route = 10,10;10,30"), (168, 488));
    }

    #[test]
    fn a_value_not_valid_takes_the_setting_s_default() {
        // one point is below a path's two: Lap's default, tiles (5, 5), (6, 5)
        let lap = npc(r#"{ setting = "Lap" }"#);
        assert_eq!(end_of_patrol(&lap, "Lap = 10,10"), (104, 88));
        assert_eq!(end_of_patrol(&lap, ""), (104, 88));
        assert_eq!(end_of_patrol(&lap, "Lap = 10,10;20,10"), (328, 168));
    }

    #[test]
    fn values_reach_the_engine_in_pixels() {
        let (files, regions) = pack(&npc("[[0, 0], [16, 0]]"));
        let names = regions.keys().cloned().collect();
        let ps = pack_settings(
            &files,
            &section("Route = 0,0;1023,1023\nPost = 3,4\nYard = pen\nZones = pen"),
            &names,
        )
        .expect("read");
        let pt = |x: i64, y: i64| Value::List(vec![Value::Int(x), Value::Int(y)]);
        assert_eq!(
            ps.values.get("Route"),
            Some(&Value::List(vec![pt(8, 8), pt(16376, 16376)]))
        );
        assert_eq!(ps.values.get("Post"), Some(&pt(56, 72)));
        assert_eq!(ps.values.get("Yard"), Some(&Value::Str("pen".to_owned())));
        // no place field refers to a regions setting: not read
        assert_eq!(ps.values.get("Zones"), None);
        // a region the map lacks, and no default: no value
        let ps = pack_settings(&files, &section("Yard = moat"), &names).expect("read");
        assert_eq!(ps.values.get("Yard"), None);
        assert_eq!(ps.values.get("Route"), None);
        // Post's default, though the arena gives none
        assert_eq!(ps.values.get("Post"), Some(&pt(168, 168)));
    }

    /// The warnings of reading the section `values`.
    fn warnings(values: &str) -> Vec<(String, &'static str)> {
        let (files, regions) = pack(&npc("[[0, 0], [16, 0]]"));
        let names = regions.keys().cloned().collect();
        pack_settings(&files, &section(values), &names)
            .expect("read")
            .warnings
    }

    #[test]
    fn valid_map_bound_values_are_not_reported() {
        // set, in any case, and valid: no warning; a key no setting has is
        // still unknown, and unset settings with no default say nothing
        assert_eq!(
            warnings("route = 10,10;20,10\nPost = 3,4\nYard = pen\nZones = pen\nNoSuch = 1"),
            [("NoSuch".to_owned(), "unknown")]
        );
        assert_eq!(warnings(""), []);
    }

    #[test]
    fn a_value_not_valid_is_invalid_and_a_second_spelling_unknown() {
        assert_eq!(
            warnings("Route = 10,10\nYard = moat"),
            [
                ("Route".to_owned(), "invalid"),
                ("Yard".to_owned(), "invalid")
            ]
        );
        // with a default
        assert_eq!(warnings("Lap = 10,10"), [("Lap".to_owned(), "invalid")]);
        // Lap, first in bytewise order, is read; lap is not
        assert_eq!(
            warnings("Lap = 10,10;20,10\nlap = 1,1;2,2"),
            [("lap".to_owned(), "unknown")]
        );
        assert_eq!(
            warnings("Route = 10,10\nroute = 1,1;2,2"),
            [
                ("Route".to_owned(), "invalid"),
                ("route".to_owned(), "unknown")
            ]
        );
        let lap = npc(r#"{ setting = "Lap" }"#);
        assert_eq!(
            end_of_patrol(&lap, "Lap = 10,10;20,10\nlap = 1,1;2,2"),
            (328, 168)
        );
        // an invalid value is named by the declared key, with a default or
        // without one, however the arena spells it
        assert_eq!(warnings("route = 10,10"), [("Route".to_owned(), "invalid")]);
        assert_eq!(warnings("lap = 10,10"), [("Lap".to_owned(), "invalid")]);
    }

    #[test]
    fn a_scalar_key_spelled_twice_keeps_the_first_spelling_s_value() {
        let (files, regions) = pack(&npc("[[0, 0], [16, 0]]"));
        let names = regions.keys().cloned().collect();
        // HpScale sorts before hpScale and hpscale: it is the one read
        let ps = pack_settings(&files, &section("HpScale = 2\nhpscale = 3"), &names).expect("read");
        assert_eq!(ps.values.get("HpScale"), Some(&Value::Int(2)));
        assert_eq!(ps.warnings, [("hpscale".to_owned(), "unknown")]);
        // an invalid first spelling still drops the value
        let ps =
            pack_settings(&files, &section("HpScale = lots\nhpscale = 3"), &names).expect("read");
        assert_eq!(ps.values.get("HpScale"), None);
    }

    #[test]
    fn the_log_says_what_was_not_used() {
        // neither promises a default: a map-bound setting may have none
        for p in ["invalid", "unknown"] {
            assert!(!warning_text(p).contains("default"), "{p}");
        }
        assert!(warning_text("invalid").contains("not valid"));
        assert!(warning_text("unknown").contains("spelling"));
    }

    #[test]
    fn a_reference_to_a_regions_setting_is_refused() {
        let zones = npc(r#"{ setting = "Zones" }"#);
        match build_with(&zones, "Zones = pen") {
            Err(BuildError::Pack(why)) => {
                assert!(why.iter().any(|w| w.contains("Zones")), "{why:?}");
            }
            Err(e) => panic!("{e:?}"),
            Ok(_) => panic!("built"),
        }
    }
}

#[cfg(test)]
mod tap_sync {
    //! The arena's step brings the arena's grid into an existing weapon tap
    //! each tick, not only when a new one is made (oss-server#672).
    use super::map_settings::{build_with, npc};
    use super::*;
    use crate::config::{ConfigManager, MemSource};
    use crate::modules::mapdata::{ArenaMap, TILE_BRICK, arena_map, arena_map_mut};

    #[test]
    fn each_step_brings_the_arena_s_grid_into_the_existing_copy() {
        let cfg = ConfigManager::new(MemSource::new([("conf/global.conf", "")])).expect("cfg");
        let mut zone = Zone::new(cfg, crate::module::ModuleCatalog::default());
        let arena = zone.arenas.create("yard");
        zone.arenas
            .get_mut(arena)
            .expect("arena")
            .ext
            .insert(ArenaMap::from_bytes(&[]));
        let mut st = build_with(&npc(r#"{ setting = "Lap" }"#), "").expect("the world builds");
        let grid = arena_map(&zone, arena).expect("map").grid.clone();
        st.tap = Some(Tap::for_test(grid));
        step(&mut zone, arena, &mut st, 0);
        let tap = st.tap.as_ref().expect("tap");
        assert_eq!((tap.tile(65, 60), tap.tile(66, 60)), (0, 0), "open");

        // after the copy exists: a wall, and a brick tile no brick lists
        let map = arena_map_mut(&mut zone, arena).expect("map");
        map.set_tile(66, 60, 1);
        map.set_tile(65, 60, TILE_BRICK);
        step(&mut zone, arena, &mut st, 0);
        let tap = st
            .tap
            .as_ref()
            .expect("the same copy: nothing made a new one");
        assert_eq!(tap.tile(66, 60), 1, "the wall reached the copy");
        assert_eq!(tap.tile(65, 60), TILE_BRICK, "the unlisted brick tile too");
    }
}

#[cfg(test)]
mod spectators {
    //! A spectator reaches the world on ship 9 with `alive` as their death
    //! state says, so the engine takes them out of it (npc 0.35.0,
    //! oss-server#654).
    use super::map_settings::build_with;
    use super::*;
    use crate::config::{ConfigManager, MemSource};
    use crate::player::{PlayerStatus, Ship};
    use serde_json::{Value as J, json};

    /// NPC `p`: hostile, holding still, taking any player within 2000.
    const HOSTILE: &str = "format = 1\nid = \"p\"\nname = \"P\"\nattitude = \"hostile\"\n\
        flight = \"drone\"\n\n[stats]\nhp = 1000\nship = 3\nspeed = 200\n\
        [behaviour]\ninitial = \"w\"\naggro_radius = 2000\n\
        states = [ { id = \"w\", kind = \"idle\" } ]\n";

    /// A zone with the arena `yard` and a real player in it at (200, 168).
    fn zone_with_player() -> (Zone, ArenaId, PlayerId) {
        let cfg = ConfigManager::new(MemSource::new([("conf/global.conf", "")])).expect("cfg");
        let mut zone = Zone::new(cfg, crate::module::ModuleCatalog::default());
        let arena = zone.arenas.create("yard");
        let now = zone.now();
        let id = zone
            .players
            .alloc(ClientKind::Vie, now)
            .expect("a player slot");
        let p = zone.players.get_mut(id).expect("player");
        p.name = "Pilot".into();
        p.ship = Ship(0);
        p.arena = Some(arena);
        p.status = PlayerStatus::Playing;
        p.pos.x = 200;
        p.pos.y = 168;
        (zone, arena, id)
    }

    fn set_ship(zone: &mut Zone, id: PlayerId, ship: u8) {
        zone.players.get_mut(id).expect("player").ship = Ship(ship);
    }

    /// The player's ship, `alive` and whether they are in the world, as fed
    /// (the world takes a player's state at its next step).
    fn fed(st: &ArenaNpcs, id: PlayerId) -> (i64, bool, bool) {
        st.world
            .run(|eng| {
                eng.players()
                    .iter()
                    .find(|p| p.pid == i64::from(id.0))
                    .map(|p| (p.ship, p.alive, p.in_world()))
            })
            .flatten()
            .expect("fed to the world")
    }

    fn npc(st: &ArenaNpcs, key: &str) -> J {
        st.world.run(|eng| eng.summary()).unwrap_or_default()[0][key].clone()
    }

    #[test]
    fn going_into_spectator_mode_clears_the_tally_and_passes_the_credit_over() {
        let (mut zone, arena, id) = zone_with_player();
        let pid = i64::from(id.0);
        let mut st = build_with(HOSTILE, "").expect("the world builds");
        st.world
            .run(|eng| eng.spawn("p", (168, 168), BTreeMap::new()))
            .flatten()
            .expect("spawned");
        feed_players(&zone, arena, &mut st);
        st.damage.insert(0, BTreeMap::from([(pid, 50)]));
        assert_eq!(
            outputs::credit(&zone, arena, st.damage.get(&0), Some(pid)),
            Some(id),
            "on a ship: theirs"
        );

        set_ship(&mut zone, id, 8);
        feed_players(&zone, arena, &mut st);
        assert_eq!(st.damage.get(&0), Some(&BTreeMap::new()), "tally cleared");
        assert_eq!(
            st.forfeit[&0].get(&pid),
            Some(&Forfeit {
                name: "Pilot".into(),
                damage: 50
            }),
            "no share of the kill; the damage kept for their return"
        );
        assert_eq!(
            outputs::credit(&zone, arena, Some(&BTreeMap::from([(pid, 50)])), Some(pid)),
            None,
            "a spectator is passed over, as the top damage and as the killer"
        );

        set_ship(&mut zone, id, 0);
        feed_players(&zone, arena, &mut st);
        assert!(
            st.forfeit[&0].contains_key(&pid),
            "a ship alone lifts nothing"
        );
        back_in(&zone, &mut st, 0, pid, 0);
        assert!(st.forfeit[&0].contains_key(&pid), "nor a hit of no damage");
        st.damage.get_mut(&0).expect("tally").insert(pid, 5);
        back_in(&zone, &mut st, 0, pid, 5);
        assert!(!st.forfeit[&0].contains_key(&pid), "a hit from a ship does");
        assert_eq!(st.damage[&0][&pid], 55, "their damage from before, back");
        assert_eq!(
            outputs::credit(&zone, arena, st.damage.get(&0), Some(pid)),
            Some(id),
            "back on a ship: theirs again"
        );
    }

    #[test]
    fn a_forfeit_is_not_lifted_by_another_given_the_id() {
        let (mut zone, arena, id) = zone_with_player();
        let pid = i64::from(id.0);
        let mut st = build_with(HOSTILE, "").expect("the world builds");
        st.world
            .run(|eng| eng.spawn("p", (168, 168), BTreeMap::new()))
            .flatten()
            .expect("spawned");
        feed_players(&zone, arena, &mut st);
        st.damage.insert(0, BTreeMap::from([(pid, 50)]));
        went_away(&mut st, pid, "Pilot");
        zone.players.get_mut(id).expect("player").name = "Other".into();
        st.damage.get_mut(&0).expect("tally").insert(pid, 5);
        back_in(&zone, &mut st, 0, pid, 5);
        assert!(
            st.forfeit[&0].contains_key(&pid),
            "the leaver's forfeit stands"
        );
        assert_eq!(st.damage[&0][&pid], 5, "only their own damage counts");
    }

    #[test]
    fn leaving_the_arena_forgets_spectating_and_forfeits_the_share() {
        let (mut zone, arena, id) = zone_with_player();
        let pid = i64::from(id.0);
        let mut st = build_with(HOSTILE, "").expect("the world builds");
        st.world
            .run(|eng| eng.spawn("p", (168, 168), BTreeMap::new()))
            .flatten()
            .expect("spawned");
        set_ship(&mut zone, id, 8);
        feed_players(&zone, arena, &mut st);
        assert!(st.spectating.contains(&pid));
        st.forfeit.clear();
        st.damage.insert(0, BTreeMap::from([(pid, 40)]));
        let mut npcs = super::super::Npcs::default();
        npcs.arenas.insert(arena, st);
        super::super::remove_player(&mut npcs, id, "Pilot");
        let st = &npcs.arenas[&arena];
        assert!(!st.spectating.contains(&pid), "spectating forgotten");
        assert!(!st.players.contains(&pid), "out of the world");
        assert_eq!(st.damage[&0].get(&pid), None, "out of the tally");
        assert_eq!(
            st.forfeit[&0].get(&pid),
            Some(&Forfeit {
                name: "Pilot".into(),
                damage: 40
            }),
            "their share forfeited, their damage kept for a return"
        );
    }

    #[test]
    fn going_away_without_having_hurt_an_npc_marks_nothing() {
        let (mut zone, arena, id) = zone_with_player();
        let pid = i64::from(id.0);
        let mut st = build_with(HOSTILE, "").expect("the world builds");
        st.world
            .run(|eng| eng.spawn("p", (168, 168), BTreeMap::new()))
            .flatten()
            .expect("spawned");
        feed_players(&zone, arena, &mut st);
        st.damage.insert(0, BTreeMap::from([(pid + 1, 30)]));
        set_ship(&mut zone, id, 8);
        feed_players(&zone, arena, &mut st);
        assert!(st.forfeit.is_empty(), "spectating: {:?}", st.forfeit);
        let mut npcs = super::super::Npcs::default();
        npcs.arenas.insert(arena, st);
        super::super::remove_player(&mut npcs, id, "Pilot");
        assert!(npcs.arenas[&arena].forfeit.is_empty(), "leaving");
    }

    #[test]
    fn a_forfeit_is_lifted_by_its_player_whatever_the_case_of_the_name() {
        let (mut zone, arena, id) = zone_with_player();
        let pid = i64::from(id.0);
        let mut st = build_with(HOSTILE, "").expect("the world builds");
        feed_players(&zone, arena, &mut st);
        st.damage.insert(0, BTreeMap::from([(pid, 50)]));
        went_away(&mut st, pid, "Pilot");
        zone.players.get_mut(id).expect("player").name = "PILOT".into();
        back_in(&zone, &mut st, 0, pid, 5);
        assert!(!st.forfeit[&0].contains_key(&pid), "lifted");
        assert_eq!(st.damage[&0][&pid], 50, "the damage back");
    }

    #[test]
    fn a_despawn_forgets_its_forfeits() {
        let (zone, arena, id) = zone_with_player();
        let pid = i64::from(id.0);
        let mut st = build_with(HOSTILE, "").expect("the world builds");
        let mut zone = zone;
        st.world
            .run(|eng| eng.spawn("p", (168, 168), BTreeMap::new()))
            .flatten()
            .expect("spawned");
        feed_players(&zone, arena, &mut st);
        st.damage.insert(0, BTreeMap::from([(pid, 50)]));
        went_away(&mut st, pid, "Pilot");
        assert!(st.forfeit.contains_key(&0));
        despawn(&mut zone, arena, &mut st, 0);
        assert!(!st.forfeit.contains_key(&0), "forfeit gone");
        assert!(!st.damage.contains_key(&0), "tally gone");
    }

    #[test]
    fn a_spectator_is_fed_on_ship_nine_with_alive_as_their_death_says() {
        let (mut zone, arena, id) = zone_with_player();
        let mut st = build_with(HOSTILE, "").expect("the world builds");
        feed_players(&zone, arena, &mut st);
        st.world.run(|eng| eng.step(0));
        assert_eq!(fed(&st, id), (1, true, true), "on a ship, alive");

        set_ship(&mut zone, id, 8);
        feed_players(&zone, arena, &mut st);
        st.world.run(|eng| eng.step(1));
        assert_eq!(
            fed(&st, id),
            (9, true, false),
            "spectating: ship 9, still alive, out of the world"
        );

        let until = crate::time::Ticks(zone.now().0 + 1000);
        zone.players
            .get_mut(id)
            .expect("player")
            .ext
            .insert(super::super::DeadUntil(until));
        feed_players(&zone, arena, &mut st);
        st.world.run(|eng| eng.step(2));
        assert_eq!(fed(&st, id), (9, false, false), "dead while spectating");

        set_ship(&mut zone, id, 0);
        feed_players(&zone, arena, &mut st);
        st.world.run(|eng| eng.step(3));
        assert_eq!(fed(&st, id), (1, false, false), "on a ship, still dead");
    }

    #[test]
    fn an_npc_drops_a_spectator_ignores_their_hit_and_takes_them_on_a_ship() {
        let (mut zone, arena, id) = zone_with_player();
        let pid = i64::from(id.0);
        let mut st = build_with(HOSTILE, "").expect("the world builds");
        st.world
            .run(|eng| eng.spawn("p", (168, 168), BTreeMap::new()))
            .flatten()
            .expect("spawned");
        let mut t = 0;
        let mut run = |zone: &Zone, st: &mut ArenaNpcs, ticks: i64| {
            for _ in 0..ticks {
                feed_players(zone, arena, st);
                st.world.run(|eng| eng.step(t));
                t += 1;
            }
        };
        run(&zone, &mut st, 20);
        assert_eq!(npc(&st, "target"), json!(pid), "a player in range is taken");

        set_ship(&mut zone, id, 8);
        run(&zone, &mut st, 2);
        assert_eq!(npc(&st, "target"), J::Null, "the NPC drops the spectator");
        let hp = npc(&st, "hp");
        st.world.run(|eng| eng.hit(0, pid, None, "bullet", 50));
        run(&zone, &mut st, 40);
        assert_eq!(npc(&st, "hp"), hp, "their hit does nothing");
        assert_eq!(npc(&st, "target"), J::Null, "nor are they taken again");

        set_ship(&mut zone, id, 0);
        run(&zone, &mut st, 40);
        assert_eq!(npc(&st, "target"), json!(pid), "on a ship again, they are");
    }

    #[test]
    fn a_roll_while_the_world_is_borrowed_is_busy_and_held_says_so() {
        let st = build_with(HOSTILE, "").expect("the world builds");
        let roller = st.roller();
        assert!(!held(), "nothing borrowed");
        let inside = st
            .world
            .run(|_| (held(), roller.roll("example/none", 1)))
            .expect("the world is free");
        assert_eq!(
            inside,
            (true, Err(RollRefused::Busy)),
            "a roll inside a run"
        );
        assert!(!held(), "let go after the run");
        assert_eq!(roller.roll("example/none", 1), Err(RollRefused::Unknown));
        drop(st);
        assert_eq!(
            roller.roll("example/none", 1),
            Err(RollRefused::Unknown),
            "no world"
        );
    }
}
