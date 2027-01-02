//! The `lua` module: runs each arena's Lua server modules in the zone.
//!
//! ```ini
//! ; global.conf (both optional)
//! [Lua]
//! Directory = lua            ; a module is <Directory>/<name>/main.lua, plus scripts/ for require
//! StoreDirectory = data/lua  ; its saved data is <StoreDirectory>/<arena>/<name>.json
//!
//! ; arena.conf
//! [Lua]
//! Modules = greeting hud:example.hud   ; name, or name:pack to tie it to a pack
//! ```
//!
//! `grants` (lua-server-api 0.11.0) reaches only the grant kinds the zone
//! lists in global.conf's `[Grants] ScriptKinds` (words separated by spaces,
//! say `banner skin`), which is empty by default: then every `grants` call
//! answers `not_allowed`. An arena's own configuration can't list a kind.
//!
//! Paths are relative to the zone directory. A module ties to at most one
//! pack: its `server.send` goes to players holding that pack, and that
//! pack's `DATA` reaches its `ext.data` handlers. A module without one sends
//! nothing.
//!
//! Modules start with their arena and stop with it. When the arena's
//! configuration changes, every module reloads from disk (a failed reload
//! keeps the running version), new names start and removed ones stop.
//! `?luareload [name]` reloads the arena's modules (or one) by hand, and
//! `?luastatus` lists them with their state and last error.
//!
//! An arena's owner scripts (zone-link, oss-server#312) run here too, beside
//! its modules, each as a module of its own keyed `@<script>`, with the
//! reduced API owner scripts have. They run from the arena's
//! `scripts.json` while owner scripts are on, the script is enabled and has
//! not failed, the arena's record is `active` (or it is a zone arena) and
//! the arena is running, and they are brought in line with that every
//! [`OWNER_CHECK`] ticks and whenever a script write lands. Each event reaches
//! the arena's modules first, then its owner scripts, `game` first, and a
//! script reads no locked setting. Their prints, errors and failures go to
//! the arena's script log, and their saved data to its script data, both
//! written back to `scripts.json` at most once a second, off the game
//! thread, and before a script op reads it ([`flush_owner_scripts`]). What
//! they share is in [`super::owner`].
//!
//! Lua states are tied to the thread that made them, so the modules live in
//! a table of the game thread, keyed by zone and arena; every handler and
//! timer of a zone runs on its game thread.

use crate::modules::features::NativeCapabilities;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_sandbox::Value;

use crate::arena::ArenaId;
use crate::commands::Invocation;
use crate::module::{Module, ModuleError};
use crate::player::{PlayerId, PlayerStatus, Ship};
use crate::registry::{Owner, Scope};
use crate::time::TICKS_PER_SECOND;
use crate::zone::Zone;

use crate::modules::arenaman::{ArenaAction, ArenaActionKind};
use crate::modules::balls::{self, Ball, BallFire, BallPickup, BallState, Goal};
use crate::modules::capman::{CAP_MOD_CHAT, Capabilities};
use crate::modules::chat::{self, Chat, ChatMessage};
use crate::modules::core::{Action, PlayerAction};
use crate::modules::extension::{self, ExtensionData};
use crate::modules::flagcore::{
    self, CARRY_ALL, Cleanup, FlagGain, FlagGame, FlagInfo, FlagLost, FlagResetDone, FlagState,
};
use crate::modules::game::{ChangeAdvisor, Kill, RegionChange, ShipFreqChange};
use crate::modules::matchmaking::{
    self as mm, EndReason, Events, MatchEnd, MatchId, MatchInfo, Mode,
};
use crate::modules::npc::rpg::{self, LevelUp};
use crate::modules::persist;
use crate::modules::stats::{Stats, stat};
use crate::modules::{anticheat, mapdata};
use crate::modules::{grants, items};
use crate::net::SendFlags;
use oss_proto::Packet;
use oss_proto::common::chat_type;
use oss_proto::s2c::{PrizeReceive, ShipReset, WarpTo};

use super::api::{
    BallView, FlagView, GroupFrom, LargeSends, Level, NpcAct, Out, PlayerInfo, RecordRole, Shared,
    Staff, Standing, Target,
};
use super::engine::{Engine, Step};
use super::grants::{GrantItem, GrantView};
use super::hud;
use super::ledger::{Access, Cap, PlayerStore, Store};
use super::map::{Region, Regions};
use super::matchmaking::{MatchStart, MmEvent};
use super::npc;
use super::settings::{self, Manifest, SettingsError};

/// The pack game HUD messages go to when nothing else names one: not the
/// arena's `[Lua] HudPack`, the module's manifest, or the feature that
/// installed it (docs/lua.md).
pub const DEFAULT_HUD_PACK: &str = "foundation.round-hud";
/// `print` lines kept per module for `?luastatus`.
const KEEP_LINES: usize = 5;
/// Lines kept per module for [`module_log`].
pub const LOG_LINES: usize = 200;
/// The longest text of a [`LogLine`], in characters.
pub const LOG_TEXT: usize = 300;
/// Longest module name.
const MAX_NAME: usize = 32;

/// One module in an arena.
struct Running {
    engine: Engine,
    pack: Option<String>,
    /// The HUD pack its manifest names (`hud`), for when the arena's
    /// `[Lua] HudPack` names none.
    hud: Option<String>,
    /// The pack of the installed feature bundle that carries it here, for
    /// when neither of those names one (oss-server#264).
    bundle_hud: Option<String>,
    store_path: Option<PathBuf>,
    lines: VecDeque<String>,
    /// Its prints, warnings and errors, for [`module_log`].
    log: VecDeque<LogLine>,
    last_error: Option<String>,
    /// The settings' warnings when the version running now loaded.
    warnings: Vec<String>,
    /// Staff were told this module stopped with the ledger in use.
    alerted: bool,
    /// For an owner script, the SHA-256 of the source it runs.
    owner: Option<String>,
}

/// An NPC or progress change a module asked for (0.10.0), made at the
/// host's next tick ([`npc_later`]). Never when the call returns: a call
/// may run inside the NPC module's step, which has taken the worlds (a
/// handler of a kill, of a level-up its rewards bring, or of an NPC's fake
/// player arriving), and a spawn or a handle action then would reach the
/// stand-in the step leaves, not the worlds.
struct Later {
    arena: ArenaId,
    module: String,
    /// The module's view when it asked: a spawn or an action of a module
    /// reloaded or stopped since is not made.
    view: std::rc::Weak<RefCell<npc::NpcView>>,
    /// For a grant, a flag, a loot roll's pay or a damage with a `pid`, the
    /// player's name when it asked: a player who left since, or another who
    /// took their id, is not paid or credited.
    player: Option<String>,
    out: Out,
}

#[derive(Default)]
struct ZoneLua {
    arenas: HashMap<ArenaId, BTreeMap<String, Running>>,
    /// The NPC and progress changes waiting for the next tick.
    later: Vec<Later>,
    /// Each arena's module spawners (0.17.0), shared by its modules' NPC
    /// views.
    spawner_books: HashMap<ArenaId, Rc<RefCell<npc::SpawnerBook>>>,
    /// Players killed and not yet back in play.
    dead: std::collections::HashSet<PlayerId>,
    /// The module running each arena's flags, and its flag game.
    flag_owner: HashMap<ArenaId, (String, Arc<dyn FlagGame>)>,
    /// The module commands registered for each arena: module → name →
    /// help and level (0.12.0; none: every player).
    commands: HashMap<ArenaId, ModuleCommands>,
    /// The game HUD state for each arena and HUD pack.
    hud: HashMap<(ArenaId, String), hud::Feed<PlayerId>>,
    /// Each arena map's regions, with the map's region list they came from
    /// (held, so it is compared by identity and never mistaken for another).
    regions: HashMap<ArenaId, (Arc<Vec<mapdata::MapRegion>>, Rc<Regions>)>,
    /// The game HUD markers and track for each arena and HUD pack.
    marks: HashMap<(ArenaId, String), hud::Marks<PlayerId>>,
    /// Each module's per-player data (zone-wide), players loaded so far.
    pstores: HashMap<String, Rc<RefCell<PlayerStore>>>,
    /// Staff alerts by module: when the last was sent (host ms) and how
    /// many were held back since.
    alerts: HashMap<String, (u64, u32)>,
    /// Every module's large sends, per player (0.7.0).
    large: Rc<RefCell<LargeSends>>,
    /// The match types Lua modules play, and which module in which arena
    /// plays each (0.8.0).
    modes: HashMap<String, (ArenaId, String)>,
    /// The game mode registered for each of those types. Matchmaking keeps
    /// its own copy, which a reload of it drops: a type is the module's only
    /// while matchmaking still has this one ([`plays`]).
    /// Each registration has a serial number, so a match started under an
    /// earlier one is never taken for the module's now.
    mode_refs: HashMap<String, (Arc<dyn Mode>, u64)>,
    /// The serial number of the last registration.
    last_serial: u64,
    /// Their matches being played: the module playing each, its type, and
    /// the serial number of the registration it started under.
    matches: HashMap<MatchId, (ArenaId, String, String, u64)>,
    /// The owner scripts kept in each arena folder that a running arena
    /// reads, as last read or changed here.
    owner_folders: HashMap<PathBuf, OwnerFolder>,
    /// Each running arena's owner scripts: where they are kept and what
    /// they share.
    owner_runs: HashMap<ArenaId, OwnerRun>,
    /// Whether the zone keeps up, for shedding owner scripts.
    pace: super::owner::Pace,
    /// The ticks at which owner scripts were last brought in line and
    /// their files last written.
    owner_checked: u64,
    owner_flushed: u64,
    /// When a folder of owner scripts that couldn't be read was last logged
    /// (host ms), so it is logged once a minute, not at every check.
    owner_unreadable: HashMap<PathBuf, u64>,
    /// The zone's score groups and the tick they were read at, so scripts
    /// starting in one tick read them once.
    score_groups: Option<(u64, Rc<ScoreGroups>)>,
    /// When unknown score groups were last logged (host ms), so it is
    /// logged once a minute while they last.
    score_unknown_told: u64,
    /// Each folder's resolution at the last clean read of the score groups,
    /// by folder name and whether it resolved as arenas with no folder do.
    score_resolved: HashMap<(String, bool), Rc<Resolved>>,
}

/// The owner scripts of one arena folder, from its `scripts.json`: the
/// scripts and their log, and the script data its arenas' scripts share.
struct OwnerFolder {
    /// The scripts and the log; the data is in `store`.
    scripts: crate::modules::zonelink::scripts::Scripts,
    /// Each script's SHA-256, worked out when the scripts are read.
    shas: BTreeMap<String, String>,
    store: Rc<RefCell<super::owner::Store>>,
    /// The log or a script's `failed` changed since the file was written.
    dirty: bool,
    /// A write of the file was given and how it went is not yet known.
    in_flight: bool,
    /// The background writes of the file that failed in a row, when the
    /// next may be made (host ms), and when the failure was last logged.
    failures: u32,
    retry_at: u64,
    told: u64,
}

impl OwnerFolder {
    /// The scripts, data and log of `scripts` as read from their file.
    fn new(mut scripts: crate::modules::zonelink::scripts::Scripts) -> Self {
        let data = std::mem::take(&mut scripts.data);
        let mut f = Self {
            scripts: crate::modules::zonelink::scripts::Scripts::default(),
            shas: BTreeMap::new(),
            store: Rc::new(RefCell::new(super::owner::Store::new(data, 0))),
            dirty: false,
            in_flight: false,
            failures: 0,
            retry_at: 0,
            told: 0,
        };
        f.set_scripts(scripts);
        f
    }

    /// The scripts and log are `scripts` now, as read again.
    fn set_scripts(&mut self, scripts: crate::modules::zonelink::scripts::Scripts) {
        self.shas = scripts
            .scripts
            .iter()
            .map(|x| {
                (
                    x.script.clone(),
                    crate::modules::zonelink::scripts::sha256(&x.source),
                )
            })
            .collect();
        self.scripts = scripts;
        self.dirty = false;
    }
}

/// One running arena's owner scripts.
#[derive(Default)]
struct OwnerRun {
    /// The folder its scripts are kept in, if it has one.
    folder: Option<PathBuf>,
    /// The message, sound and action limits its scripts share.
    limits: Rc<RefCell<super::api::OwnerLimits>>,
    /// Its scripts' work this second.
    second: super::owner::Second,
    overruns: super::owner::Overruns,
    /// Whether another arena shares its points, as last worked out
    /// ([`refresh_points_shared`]); `None` before it first is.
    points_shared: Option<bool>,
}

impl ZoneLua {
    /// `owner`'s HUD state, markers and track go: it stopped or reloaded.
    fn drop_hud(&mut self, arena: ArenaId, owner: &str) {
        for ((a, _), f) in &mut self.hud {
            if *a == arena {
                f.drop_owner(owner);
            }
        }
        for ((a, _), m) in &mut self.marks {
            if *a == arena {
                m.drop_owner(owner);
            }
        }
    }

    /// `p` left the arena: it gets the HUD again when it is back.
    fn forget_hud(&mut self, arena: ArenaId, p: PlayerId) {
        for ((a, _), f) in &mut self.hud {
            if *a == arena {
                f.forget(p);
            }
        }
        for ((a, _), m) in &mut self.marks {
            if *a == arena {
                m.forget(p);
            }
        }
    }
}

thread_local! {
    static ZONES: RefCell<HashMap<u64, ZoneLua>> = RefCell::new(HashMap::new());
}

static NEXT_KEY: AtomicU64 = AtomicU64::new(1);

/// This zone's key into the game thread's table, and the `lua` module's
/// owner id.
struct LuaKey(u64, Owner);

fn key(zone: &Zone) -> Option<u64> {
    zone.res.get::<LuaKey>().map(|k| k.0)
}

fn owner(zone: &Zone) -> Option<Owner> {
    zone.res.get::<LuaKey>().map(|k| k.1)
}

fn with_zone<R>(zone: &Zone, f: impl FnOnce(&mut ZoneLua) -> R) -> Option<R> {
    let k = key(zone)?;
    ZONES.with(|z| z.borrow_mut().get_mut(&k).map(f))
}

/// [`with_zone`], making the zone's table when it has none yet: an arena
/// with owner scripts and no module has nothing else that makes it.
fn with_lua<R>(zone: &Zone, f: impl FnOnce(&mut ZoneLua) -> R) -> Option<R> {
    let k = key(zone)?;
    Some(ZONES.with(|z| f(z.borrow_mut().entry(k).or_default())))
}

/// What `?luastatus` shows of one module of an arena.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleState {
    /// It is running: its top level ran, and it has not been stopped
    /// (unloaded, or disabled for overruns).
    pub running: bool,
    /// Its last error, if any: a load or handler error, or why it was
    /// disabled.
    pub last_error: Option<String>,
}

/// The state of module `name` in `arena`, as `?luastatus` shows it; `None`
/// if the arena has no such module (it was never started there, or the
/// arena is gone). Also `None` while the host is running Lua (from an event
/// a module's call fired), when the modules can't be read: ask again after.
pub fn module_state(zone: &Zone, arena: ArenaId, name: &str) -> Option<ModuleState> {
    let k = key(zone)?;
    ZONES.with(|z| {
        let z = z.try_borrow().ok()?;
        let r = z.get(&k)?.arenas.get(&arena)?.get(name)?;
        Some(ModuleState {
            running: r.engine.is_running(),
            last_error: r.last_error.clone(),
        })
    })
}

/// How serious a [`LogLine`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    /// What the module printed.
    Info,
    /// A warning about its settings.
    Warn,
    /// A load or handler error, or why it was disabled.
    Error,
}

impl LogLevel {
    /// `info`, `warn` or `error`, as zone-link's `feature_log` writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// One line a module wrote to the zone's log, or one of its errors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogLine {
    pub level: LogLevel,
    /// At most [`LOG_TEXT`] characters.
    pub text: String,
}

impl LogLine {
    fn new(level: LogLevel, text: &str) -> Self {
        Self {
            level,
            text: text.chars().take(LOG_TEXT).collect(),
        }
    }
}

/// The last [`LOG_LINES`] lines module `name` wrote in `arena`, and its
/// load, handler and overrun errors, oldest first; empty if the arena has no
/// such module. Kept while the module runs there, across reloads. It
/// borrows the host's zone table, so it is asked from timers and commands,
/// never from inside a Lua dispatch (where it answers empty).
pub fn module_log(zone: &Zone, arena: ArenaId, name: &str) -> Vec<LogLine> {
    let Some(k) = key(zone) else {
        return Vec::new();
    };
    ZONES.with(|z| {
        z.try_borrow()
            .ok()
            .and_then(|z| {
                z.get(&k)?
                    .arenas
                    .get(&arena)?
                    .get(name)
                    .map(|r| r.log.iter().cloned().collect())
            })
            .unwrap_or_default()
    })
}

fn now_ms(zone: &Zone) -> u64 {
    zone.now().0 * (1000 / TICKS_PER_SECOND)
}

fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= MAX_NAME
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// The `Modules` setting: `name` or `name:pack` entries, separated by spaces
/// or commas. Bad entries are skipped; a later repeat of a name wins.
pub fn parse_modules(setting: &str) -> BTreeMap<String, Option<String>> {
    let mut out = BTreeMap::new();
    for entry in setting.split([' ', ',', '\t']).filter(|e| !e.is_empty()) {
        let (name, pack) = match entry.split_once(':') {
            Some((n, p)) => (n, Some(p)),
            None => (entry, None),
        };
        let name = name.to_ascii_lowercase();
        if !valid_name(&name) {
            tracing::warn!(target: "lua", entry, "bad module name; skipped");
            continue;
        }
        let pack = match pack {
            Some(p) if extension::valid_pack_id(p) => Some(p.to_owned()),
            Some(p) => {
                tracing::warn!(target: "lua", entry, pack = p, "bad pack id; skipped");
                continue;
            }
            None => None,
        };
        out.insert(name, pack);
    }
    out
}

fn root(zone: &Zone) -> PathBuf {
    zone.dir
        .as_ref()
        .map(|d| d.root().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn global_dir(zone: &Zone, key: &str, default: &str) -> PathBuf {
    let v = zone
        .cfg
        .global()
        .get("Lua", key)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(default)
        .to_owned();
    root(zone).join(v)
}

/// A module's main chunk and its other files, path → bytes.
type Sources = (Vec<u8>, BTreeMap<String, Vec<u8>>);

/// The module's manifest, if it has one, checked against its name and
/// the API the zone reports: `features::ServerApi` when set, else this
/// server's ([`settings::API`]). Only tests set `ServerApi` (a test zone
/// that models another server, such as one with all of 0.10.0); a running
/// zone never does, so there a manifest is checked against `API`.
fn read_manifest(zone: &Zone, dir: &Path, name: &str) -> Option<Result<Manifest, SettingsError>> {
    let bad = |why: &str| Some(Err(SettingsError::BadManifest(why.to_owned())));
    let path = dir.join("module.toml");
    use std::io::Read as _;
    let bytes = match std::fs::File::open(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return bad(&format!("module.toml can't be read: {e}")),
        Ok(f) => {
            let mut bytes = Vec::new();
            // one byte past the cap tells a file that is too big
            if let Err(e) = f.take(MAX_MANIFEST + 1).read_to_end(&mut bytes) {
                return bad(&format!("module.toml can't be read: {e}"));
            }
            bytes
        }
    };
    if bytes.len() as u64 > MAX_MANIFEST {
        return bad("module.toml is over 64 KiB");
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return bad("module.toml is not UTF-8");
    };
    let parsed = match zone.res.get::<crate::modules::features::ServerApi>() {
        Some(a) => {
            let [maj, min, patch] = a.0.map(u64::from);
            settings::parse_manifest_for(&text, (maj, min, patch))
        }
        None => settings::parse_manifest(&text),
    };
    Some(parsed.and_then(|m| {
        if m.id == name {
            Ok(m)
        } else {
            Err(SettingsError::BadManifest(format!(
                "its id is {:?}, not the module's name",
                m.id
            )))
        }
    }))
}

/// The largest `module.toml` read.
const MAX_MANIFEST: u64 = 64 * 1024;

/// The module's main chunk and its `scripts/` files.
fn read_module(dir: &Path) -> std::io::Result<Sources> {
    let main = std::fs::read(dir.join("main.lua"))?;
    let mut files = BTreeMap::new();
    fn walk(base: &Path, rel: &str, files: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(rd) = std::fs::read_dir(base.join(rel)) else {
            return;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let path = format!("{rel}/{name}");
            match e.file_type() {
                Ok(t) if t.is_dir() => walk(base, &path, files),
                Ok(t) if t.is_file() => {
                    if let Ok(b) = std::fs::read(base.join(&path)) {
                        files.insert(path, b);
                    }
                }
                _ => {}
            }
        }
    }
    walk(dir, "scripts", &mut files);
    Ok((main, files))
}

fn safe_part(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn load_store(path: Option<&Path>) -> BTreeMap<String, String> {
    let Some(path) = path else {
        return BTreeMap::new();
    };
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
            tracing::warn!(target: "lua", path = %path.display(), error = %e, "unreadable saved data; starting empty");
            BTreeMap::new()
        }),
        Err(_) => BTreeMap::new(),
    }
}

fn save_store(r: &Running) {
    let mut sh = r.engine.shared().borrow_mut();
    if !sh.store_dirty {
        return;
    }
    sh.store_dirty = false;
    let Some(path) = &r.store_path else {
        return;
    };
    let write = || -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&sh.store).unwrap_or_default())?;
        std::fs::rename(&tmp, path)
    };
    if let Err(e) = write() {
        tracing::warn!(target: "lua", path = %path.display(), error = %e, "saving module data");
    }
}

fn players(zone: &Zone, arena: ArenaId, except: Option<PlayerId>) -> Vec<PlayerInfo> {
    let dead = with_zone(zone, |zl| zl.dead.clone()).unwrap_or_default();
    let mut v: Vec<PlayerInfo> = zone
        .players
        .in_arena(arena)
        .filter(|p| Some(p.id) != except && p.status == PlayerStatus::Playing)
        .map(|p| {
            let mut i = info(p);
            i.alive &= !dead.contains(&p.id);
            i
        })
        .collect();
    v.sort_by_key(|p| p.pid);
    v
}

fn info(p: &crate::player::Player) -> PlayerInfo {
    let coord = |c: i16| c.clamp(0, 16383) as u16;
    PlayerInfo {
        pid: p.id.0,
        name: p.name.clone(),
        ship: p.ship.0.min(8),
        freq: p.freq,
        x: coord(p.pos.x),
        y: coord(p.pos.y),
        alive: !p.ship.is_spec(),
        flags: p.flags_carried.max(0) as u16,
        points: i64::from(p.score.kill_points) + i64::from(p.score.flag_points),
        bot: p.kind == crate::player::ClientKind::Fake,
        npc: None,
    }
}

/// Flag `fid` as a module sees it: positions in world pixels.
fn flag_view(fid: usize, f: &FlagInfo) -> FlagView {
    let on_map = f.state == FlagState::OnMap;
    FlagView {
        id: fid as u16,
        pos: on_map.then(|| {
            (
                (i32::from(f.x) * 16).clamp(0, 16383) as u16,
                (i32::from(f.y) * 16).clamp(0, 16383) as u16,
            )
        }),
        freq: (f.state != FlagState::None && f.freq >= 0).then_some(f.freq as u16),
        carrier: f
            .carrier
            .filter(|_| f.state == FlagState::Carried)
            .map(|c| c.0),
    }
}

fn ball_view(id: usize, b: &Ball) -> BallView {
    let coord = |c: i16| c.clamp(0, 16383) as u16;
    BallView {
        id: id as u16,
        x: coord(b.x),
        y: coord(b.y),
        carrier: b
            .carrier
            .filter(|_| b.state == BallState::Carried)
            .map(|c| c.0),
    }
}

/// An arena's module commands: module → name → help and level.
type ModuleCommands = BTreeMap<String, BTreeMap<String, (String, Option<Level>)>>;

/// The names of `cmds` that the arena's owner scripts hold and none of its
/// zone modules does.
fn owner_only(cmds: &ModuleCommands) -> std::collections::BTreeSet<String> {
    let modules: std::collections::BTreeSet<&String> = cmds
        .iter()
        .filter(|(m, _)| owner_script_of(m).is_none())
        .flat_map(|(_, l)| l.keys())
        .collect();
    cmds.iter()
        .filter(|(m, _)| owner_script_of(m).is_some())
        .flat_map(|(_, l)| l.keys())
        .filter(|n| !modules.contains(n))
        .cloned()
        .collect()
}

/// What every module of an arena sees of it, gathered once per dispatch.
struct ArenaView {
    /// The zone runs matchmaking (0.8.0).
    mm_on: bool,
    /// The game modes the zone has, with the module of this arena playing
    /// each, if one does.
    modes: Vec<(String, Option<String>)>,
    players: Vec<PlayerInfo>,
    name: String,
    flags: Vec<FlagView>,
    balls: Vec<BallView>,
    /// The arena's settings, `(section, key, value)`, sections lower-case.
    cfg: Vec<(String, String, String)>,
    /// Ledger access set by installed features, by module.
    grants: HashMap<String, Option<Access>>,
    /// Command names a player in the arena can use.
    commands: std::collections::BTreeSet<String>,
    /// Those of `commands` only the arena's owner scripts hold: a zone
    /// module may add them, and its command replaces the script's.
    owner_only_commands: std::collections::BTreeSet<String>,
    /// Whether another arena shares this one's points, as last worked out
    /// for its owner scripts ([`refresh_points_shared`]).
    points_shared: Option<bool>,
    flag_owner: Option<String>,
    regions: Rc<Regions>,
    /// The zone's ledger, if `items` is loaded.
    store: Option<Rc<RefCell<dyn Store>>>,
    /// The ledger runs in the arena.
    here: bool,
    /// The per-player data of the modules the view was made for.
    pstores: HashMap<String, Rc<RefCell<PlayerStore>>>,
    /// The zone's large sends.
    large: Rc<RefCell<LargeSends>>,
    /// The players' staff standing in the arena (0.12.0).
    staff: Staff,
    /// The grant store as `grants` sees it (0.11.0), one for every module
    /// of the call, so what one module gives the next sees.
    grant_view: Rc<RefCell<GrantView>>,
    /// The arena's NPCs and progress (0.10.0), when a module there is
    /// admitted to them.
    npc: Option<NpcArena>,
    /// The modules the arena runs, as its locked settings count them
    /// ([`owner_lock_modules`]); only when owner scripts run there.
    lock_modules: Vec<String>,
    /// The arena's settings as its owner scripts read them, locked ones
    /// left out: made at the first owner script's call, once for the view.
    owner_settings: std::cell::OnceCell<Rc<BTreeMap<(String, String), String>>>,
}

impl ArenaView {
    /// The arena's settings as owner scripts read them, by lower-case
    /// `(section, key)`: every setting but the locked ones (zone-link
    /// 0.27.0), which read as missing.
    fn owner_settings(&self) -> Rc<BTreeMap<(String, String), String>> {
        self.owner_settings
            .get_or_init(|| {
                Rc::new(
                    self.cfg
                        .iter()
                        .filter(|(sec, k, _)| {
                            !crate::modules::zonelink::writes::locked_setting(
                                sec,
                                k,
                                &self.lock_modules,
                            )
                        })
                        .map(|(sec, k, val)| ((sec.clone(), k.to_ascii_lowercase()), val.clone()))
                        .collect(),
                )
            })
            .clone()
    }
}

/// The modules `arena` runs, as its locked settings count them: its Lua
/// modules (`running`), the ones its `[Lua] Modules` and `NpcModules` name,
/// and every module of the zone's own, since any of those may read its
/// section of the arena's configuration.
fn owner_lock_modules(
    zone: &Zone,
    cfg: &[(String, String, String)],
    running: &[String],
) -> Vec<String> {
    let mut m = running.to_vec();
    for (sec, k, v) in cfg {
        if sec.eq_ignore_ascii_case("lua")
            && (k.eq_ignore_ascii_case("Modules") || k.eq_ignore_ascii_case("NpcModules"))
        {
            // `name` or `name:pack`, the module being `name` either way
            m.extend(parse_modules(v).into_keys());
        }
    }
    m.extend(zone.modules.loaded().map(str::to_owned));
    m
}

/// The modules the locked settings of the arena whose base name is `base`
/// count (zone-link 0.27.0), for its owner settings: the Lua modules
/// running in each arena of that base name, the ones its `[Lua] Modules`
/// and `NpcModules` name, and every module of the zone's own, as its owner
/// scripts count them. `cfg` is the arena's configuration, (section, key,
/// value). When what runs can't be read now, the rest, marked not
/// complete, so `all` opens nothing while they still lock their sections.
pub fn owner_settings_lock_modules(
    zone: &Zone,
    base: &str,
    cfg: &[(String, String, String)],
) -> crate::modules::zonelink::writes::LockModules {
    let mut running = Vec::new();
    let mut complete = true;
    if let Some(k) = key(zone) {
        let ids: Vec<ArenaId> = zone
            .arenas
            .iter()
            .filter(|a| a.basename.eq_ignore_ascii_case(base))
            .map(|a| a.id)
            .collect();
        complete = ZONES.with(|z| {
            let Ok(z) = z.try_borrow() else {
                return false;
            };
            for id in &ids {
                if let Some(m) = z.get(&k).and_then(|zl| zl.arenas.get(id)) {
                    running.extend(m.keys().filter(|n| owner_script_of(n).is_none()).cloned());
                }
            }
            true
        });
    }
    crate::modules::zonelink::writes::LockModules {
        modules: owner_lock_modules(zone, cfg, &running),
        complete,
    }
}

/// Whether an owner script may run in `arena`, one of the zone's or a
/// module loaded as one for a test. When that can't be read, `true`: the
/// locked settings are then worked out anyway, so they never fail open.
fn owner_scripts_here(zone: &Zone, arena: ArenaId) -> bool {
    let Some(k) = key(zone) else {
        return false;
    };
    ZONES.with(|z| {
        let Ok(z) = z.try_borrow() else {
            return true;
        };
        z.get(&k)
            .and_then(|zl| zl.arenas.get(&arena))
            .is_some_and(|m| {
                m.iter().any(|(n, r)| {
                    owner_script_of(n).is_some()
                        || r.engine
                            .shared()
                            .try_borrow()
                            .is_ok_and(|sh| sh.owner_script)
                        || r.engine.shared().try_borrow().is_err()
                })
            })
    })
}

/// Whether arena `name`'s points reach other arenas, so an owner script adds
/// none (zone-link): its `General:ScoreGroup` (`score_group`) is set to
/// anything but its own base name. persist keys shared points by that group
/// (its `fill_in_ag` rule), whether or not another arena of the group is
/// running. Without one, the group is the base name, which only the
/// arena's numbered copies (`foo`, `foo2`) have: the same arena and owner,
/// so not shared, unless another arena names that base name as its group
/// ([`points_shared_in`]).
pub fn points_shared(name: &str, score_group: Option<&str>) -> bool {
    score_group.is_some_and(|g| g != crate::arena::basename(name))
}

/// Each score group, with the base names of the arenas in it.
pub type ScoreGroups = HashMap<String, BTreeSet<String>>;

/// The largest configuration file [`score_groups`] reads; a larger one
/// makes the zone's groups unknown.
const SCORE_CONF_MAX: u64 = 1 << 20;

/// What [`Probe`] found at a path.
enum Probed {
    /// Nothing is there.
    Missing,
    /// A file, with what it holds.
    File(Rc<Vec<u8>>),
    /// Something that could not be read as a file: an error other than
    /// not-found, something other than a regular file, or a file too large.
    Bad,
}

/// The zone's configuration files as [`score_groups`] reads them: on the
/// zone's own search path and through its own parser, as an arena resolves
/// its settings, but telling a file that isn't there from one that can't
/// be read, which makes the pass [`failed`](Self::failed). Each path is
/// looked at once a pass, however many folders resolve to it.
struct Probe<'a> {
    root: &'a Path,
    /// Resolving as an arena with no folder of its own does: the search
    /// path's entries in the arena's folder are left out.
    folderless: bool,
    /// What each path held, by the path exactly as it was looked at:
    /// paths compare by their components, which takes `x.conf/` for
    /// `x.conf`, and the file system does not.
    seen: &'a RefCell<HashMap<std::ffi::OsString, Probed>>,
    /// The first path that could not be read.
    failed: &'a RefCell<Option<PathBuf>>,
    /// Every path this resolution looked at, in order, found or not.
    looked: RefCell<Vec<PathBuf>>,
}

impl Probe<'_> {
    /// Whether `path` is a file to read, looking at it the first time.
    fn check(&self, path: &Path) -> bool {
        self.looked.borrow_mut().push(path.to_owned());
        if let Some(p) = self.seen.borrow().get(path.as_os_str()) {
            return matches!(p, Probed::File(_));
        }
        let probed = match std::fs::metadata(path) {
            Ok(m) if m.is_file() && m.len() <= SCORE_CONF_MAX => read_conf(path),
            Ok(_) => Probed::Bad,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Probed::Missing
            }
            Err(_) => Probed::Bad,
        };
        if matches!(probed, Probed::Bad) {
            self.failed
                .borrow_mut()
                .get_or_insert_with(|| path.to_owned());
        }
        let file = matches!(probed, Probed::File(_));
        self.seen
            .borrow_mut()
            .insert(path.as_os_str().to_owned(), probed);
        file
    }
}

/// Reads the regular file at `path`, at most [`SCORE_CONF_MAX`] bytes: the
/// open file must still be a regular file, and one that has grown past the
/// limit since it was looked at is [`Probed::Bad`], not read whole.
fn read_conf(path: &Path) -> Probed {
    use std::io::Read;
    let Ok(f) = std::fs::File::open(path) else {
        return Probed::Bad;
    };
    if !f.metadata().is_ok_and(|m| m.is_file()) {
        return Probed::Bad;
    }
    let mut data = Vec::new();
    match f.take(SCORE_CONF_MAX + 1).read_to_end(&mut data) {
        Ok(n) if n as u64 <= SCORE_CONF_MAX => Probed::File(Rc::new(data)),
        _ => Probed::Bad,
    }
}

impl crate::config::ConfSource for Probe<'_> {
    fn find(&self, search_path: &str, repls: &[(char, &str)]) -> Option<PathBuf> {
        let path: String = if self.folderless {
            search_path
                .split(':')
                .filter(|t| !t.contains("%b"))
                .collect::<Vec<_>>()
                .join(":")
        } else {
            search_path.to_owned()
        };
        crate::config::search::find_on_path(&path, repls, |rel| self.check(&self.root.join(rel)))
            .map(|rel| self.root.join(rel))
    }

    fn read(&self, path: &Path) -> Option<Vec<u8>> {
        match self.seen.borrow().get(path.as_os_str()) {
            Some(Probed::File(data)) => Some(data.as_ref().clone()),
            _ => None,
        }
    }
}

/// What resolving one folder's `arena.conf` (or the settings of arenas with
/// no folder) gave at a clean read: its `ScoreGroup`, and every path the
/// resolution looked at with what was there, a file's bytes or nothing.
/// Resolution goes only by what it finds at the paths it looks at, so while
/// each of them holds the same again, it would give the same group, and
/// [`score_groups`] keeps it without parsing again.
struct Resolved {
    looked: Vec<(PathBuf, Option<Rc<Vec<u8>>>)>,
    group: Option<String>,
}

/// The base name [`score_groups`] gives the arenas with no folder of their
/// own, all of them: no arena's base name holds a space.
const FOLDERLESS: &str = "(no folder)";

/// The zone's score groups: each group persist keeps shared points under,
/// with the base names of the arenas whose points go there. An arena's
/// group is its `General:ScoreGroup`, or else its base name. Every running
/// arena counts as the zone has its settings; so does every arena folder an
/// arena reads ([`arena_folder`]), running or not, the `(default)` and
/// `(public)` ones too; and so do the arenas with no folder of their own,
/// as one, when the settings they resolve to (`conf/arena.conf`,
/// `arena.conf` or `arenas/(default)/arena.conf`) set a `ScoreGroup`.
///
/// Folders are resolved each time, includes and fallbacks as the zone's
/// search path has them, so a file that appears, changes or takes
/// another's place is seen at the next read. A folder is parsed again only
/// when a path its last resolution looked at holds something else now
/// ([`Resolved`]); each path is still looked at, and read, once a read.
///
/// An error, with the first path that could not be read (anything but a
/// file that isn't there), when the groups are unknown: every arena's
/// points then count as shared until a clean read.
fn score_groups(zone: &mut Zone) -> Result<ScoreGroups, PathBuf> {
    let mut groups = ScoreGroups::new();
    for a in zone.arenas.iter() {
        let group = a
            .cfg
            .get("General", "ScoreGroup")
            .map_or_else(|| a.basename.clone(), str::to_owned);
        groups.entry(group).or_default().insert(a.basename.clone());
    }
    // a zone with no folder of its own (built from a configuration source,
    // as in tests) has no arena folders to read: its running arenas are all
    let Some(root) = zone.dir.as_ref().map(|d| d.root().to_owned()) else {
        return Ok(groups);
    };
    // what the last clean read resolved, taken out so that a read that
    // fails, here or below, leaves nothing kept
    let known = with_lua(zone, |zl| std::mem::take(&mut zl.score_resolved)).unwrap_or_default();
    let arenas = root.join("arenas");
    let mut folders = Vec::new();
    match std::fs::read_dir(&arenas) {
        Ok(rd) => {
            for e in rd {
                let e = e.map_err(|_| arenas.clone())?;
                // arena names hold only ASCII, so a name that isn't text is
                // no arena's
                let Ok(folder) = e.file_name().into_string() else {
                    continue;
                };
                if !arena_folder(&folder.to_ascii_lowercase()) {
                    continue;
                }
                match std::fs::metadata(e.path()) {
                    Ok(m) if m.is_dir() => folders.push(folder),
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err(e.path()),
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(arenas),
    }
    let seen = RefCell::new(HashMap::new());
    let failed = RefCell::new(None);
    let probe = |folderless| Probe {
        root: &root,
        folderless,
        seen: &seen,
        failed: &failed,
        looked: RefCell::new(Vec::new()),
    };
    let mut resolved = HashMap::new();
    // `arena`'s ScoreGroup, resolved as `folderless` says: as before when
    // every path the last clean resolution looked at holds the same again
    let mut group_of = |arena: &str, folderless: bool| -> Option<String> {
        let p = probe(folderless);
        let key = (arena.to_owned(), folderless);
        if let Some(prev) = known.get(&key)
            && prev.looked.iter().all(|(path, was)| {
                p.check(path);
                match seen.borrow().get(path.as_os_str()) {
                    Some(Probed::File(now)) => was.as_deref() == Some(now.as_ref()),
                    Some(Probed::Missing) => was.is_none(),
                    _ => false,
                }
            })
        {
            let group = prev.group.clone();
            resolved.insert(key, prev.clone());
            return group;
        }
        let p = probe(folderless);
        let cfg = crate::config::ConfigFile::load(&p, Some(arena), "arena.conf");
        let group = cfg
            .as_ref()
            .and_then(|c| c.get("General", "ScoreGroup"))
            .map(str::to_owned);
        let looked = p
            .looked
            .into_inner()
            .into_iter()
            .map(|path| {
                let was = match seen.borrow().get(path.as_os_str()) {
                    Some(Probed::File(data)) => Some(data.clone()),
                    _ => None,
                };
                (path, was)
            })
            .collect();
        resolved.insert(
            key,
            Rc::new(Resolved {
                looked,
                group: group.clone(),
            }),
        );
        group
    };
    for folder in folders {
        // arena names, and so base names, are lower case
        let name = folder.to_ascii_lowercase();
        let group = group_of(&folder, false).unwrap_or_else(|| name.clone());
        groups.entry(group).or_default().insert(name);
    }
    if let Some(group) = group_of(FOLDERLESS, true) {
        groups
            .entry(group)
            .or_default()
            .insert(FOLDERLESS.to_owned());
    }
    match failed.into_inner() {
        // nothing from a read that failed is kept: an unreadable file was
        // taken for one that isn't there
        Some(path) => Err(path),
        None => {
            with_lua(zone, |zl| zl.score_resolved = resolved);
            Ok(groups)
        }
    }
}

/// Whether a folder named `name` (lower case) is one an arena reads: an
/// arena's base name, that is a name an arena may have
/// ([`clean_arena_name`](crate::modules::arenaman::clean_arena_name): up to
/// 15 letters and digits, a private arena's `#` first) that does not end in
/// a digit, as a numbered arena's `duel2` would; or `(default)` or
/// `(public)`.
fn arena_folder(name: &str) -> bool {
    name == "(default)"
        || name == crate::arena::PUBLIC_BASENAME
        || (crate::modules::arenaman::clean_arena_name(name) == name
            && crate::arena::basename(name) == name)
}

/// Whether the points of the arena named `name`, whose `General:ScoreGroup`
/// is `score_group`, reach other arenas, by the zone's `groups`
/// (each group with the base names of the arenas in it): its group is set
/// to anything but its base name ([`points_shared`]), or an arena of
/// another base name has the same group, one that names this arena's base
/// name as its `ScoreGroup`, say.
pub fn points_shared_in(name: &str, score_group: Option<&str>, groups: &ScoreGroups) -> bool {
    let base = crate::arena::basename(name);
    let group = score_group.unwrap_or(&base);
    points_shared(name, score_group)
        || groups
            .get(group)
            .is_some_and(|bases| bases.iter().any(|b| *b != base))
}

/// Works out again whether another arena shares its points, for each arena
/// with an owner script running and for `starting`, an arena whose script
/// is about to start: at each script's start and once a second, so a
/// configuration change (another arena taking this one's group, say) is
/// seen within a second. A zone with no owner script running reads
/// nothing, and the zone's groups are read at most once a tick however
/// many scripts start in it.
fn refresh_points_shared(zone: &mut Zone, starting: Option<ArenaId>) {
    let now = zone.now().0;
    let (arenas, cached) = with_lua(zone, |zl| {
        let arenas = zl
            .owner_runs
            .keys()
            .copied()
            .filter(|a| {
                Some(*a) == starting
                    || zl
                        .arenas
                        .get(a)
                        .is_some_and(|m| m.keys().any(|n| owner_script_of(n).is_some()))
            })
            .collect::<Vec<_>>();
        let cached = zl
            .score_groups
            .as_ref()
            .filter(|(at, _)| *at == now)
            .map(|(_, g)| g.clone());
        (arenas, cached)
    })
    .unwrap_or_default();
    if arenas.is_empty() {
        return;
    }
    // unknown groups are kept for no tick: the next read may be clean
    let groups = match cached {
        Some(g) => Some(g),
        None => match score_groups(zone) {
            Ok(g) => Some(Rc::new(g)),
            Err(path) => {
                score_groups_unknown(zone, &path);
                None
            }
        },
    };
    if let Some(g) = &groups {
        with_lua(zone, |zl| zl.score_groups = Some((now, g.clone())));
    }
    let shared: Vec<(ArenaId, bool)> = arenas
        .into_iter()
        .filter_map(|id| {
            let a = zone.arenas.get(id)?;
            // unknown groups share every arena's points
            Some((
                id,
                groups.as_ref().is_none_or(|g| {
                    points_shared_in(&a.name, a.cfg.get("General", "ScoreGroup"), g)
                }),
            ))
        })
        .collect();
    with_lua(zone, |zl| {
        for (id, s) in shared {
            if let Some(r) = zl.owner_runs.get_mut(&id) {
                r.points_shared = Some(s);
            }
        }
    });
}

/// Logs that the zone's score groups are unknown because `path` could not
/// be read, so owner scripts add no points anywhere: once a minute while it
/// lasts.
fn score_groups_unknown(zone: &mut Zone, path: &Path) {
    let now = now_ms(zone);
    let tell = with_lua(zone, |zl| {
        let last = zl.score_unknown_told;
        let tell = last == 0 || now.saturating_sub(last) >= 60_000;
        if tell {
            zl.score_unknown_told = now.max(1);
        }
        tell
    })
    .unwrap_or(true);
    if tell {
        tracing::warn!(
            target: "lua",
            file = %path.display(),
            "can't read the arenas' settings, so no owner script adds points until it can"
        );
    }
}

/// `player`'s staff level in `arena` as a module there counts it, as
/// capman has it ([`capman::level_now`](crate::modules::capman::level_now)),
/// `default` when they are not in it.
fn level_in(zone: &mut Zone, arena: ArenaId, player: PlayerId) -> Level {
    if zone.players.get(player).and_then(|p| p.arena) != Some(arena) {
        return Level::Default;
    }
    crate::modules::capman::level_now(zone, player)
}

/// A module's view of `players`' groups (lua-server-api 0.13.0): the ones
/// capman counts for their capabilities in the arena they are in, so a
/// session group (`?grplogin`, `?setgroup -t`) replaces the others, the
/// staff list's entry is the one for the arena's base name, and an
/// `active` record covers its arena's numbered copies, as in the game. The
/// record's place counts on its own, so its grant and level stay under a
/// session group.
/// Their levels and capabilities are worked out only when the module asks,
/// from the zone's group definitions as they stood for this call.
fn staff_view(zone: &mut Zone, players: &[PlayerInfo]) -> Staff {
    use crate::modules::capman::{self, Counted};
    let mut staff = Staff::default();
    for p in players {
        let groups = capman::counted_groups_of(zone, PlayerId(p.pid))
            .into_iter()
            .map(|(g, c)| {
                let from = match c {
                    Counted::ZoneWide | Counted::Session => GroupFrom::Zone,
                    Counted::Arena => GroupFrom::Arena,
                    Counted::Owner => GroupFrom::Record(RecordRole::Owner),
                    Counted::Comod => GroupFrom::Record(RecordRole::Comod),
                };
                (g, from)
            })
            .collect();
        let record = capman::record_of(zone, PlayerId(p.pid), None);
        staff
            .players
            .insert(p.pid, Standing::from_groups(groups, record));
    }
    let groupdef = zone.cfg.open(None, "groupdef.conf").ok();
    let defs = groupdef.clone();
    staff.group_has = Some(Rc::new(move |g: &str, cap: &str| {
        defs.as_ref().is_some_and(|f| f.get(g, cap).is_some())
    }));
    staff.level_of = Some(Rc::new(move |g: &str| {
        capman::level_by(g, &|cap| {
            groupdef.as_ref().is_some_and(|f| f.get(g, cap).is_some())
        })
    }));
    staff
}

/// The arena map's named regions, built once per map and kept in the
/// zone's table.
fn regions(zone: &Zone, arena: ArenaId) -> Rc<Regions> {
    let Some(m) = mapdata::arena_map(zone, arena) else {
        return Rc::default();
    };
    let list = m.regions.clone();
    // this arena's, or another arena's on the same map
    let cached = with_zone(zone, |zl| {
        zl.regions
            .get(&arena)
            .into_iter()
            .chain(zl.regions.values())
            .find(|(l, _)| Arc::ptr_eq(l, &list))
            .map(|(_, r)| r.clone())
    })
    .flatten();
    let out = cached.unwrap_or_else(|| {
        let mut out = Regions::new();
        // a region needs a name to be found by
        for r in list.iter().filter(|r| !r.name.is_empty()) {
            out.entry(r.name.clone())
                .or_insert_with(|| Region::new(r.tiles.clone()));
        }
        Rc::new(out)
    });
    with_zone(zone, |zl| zl.regions.insert(arena, (list, out.clone())));
    out
}

/// The settings in section `sec` (lower case) of a view's configuration.
fn section<'a>(
    cfg: &'a [(String, String, String)],
    sec: &'a str,
) -> impl Iterator<Item = (&'a str, &'a str)> {
    cfg.iter()
        .filter(move |(s, _, _)| s == sec)
        .map(|(_, k, v)| (k.as_str(), v.as_str()))
}

/// The ledger access the arena's configuration gives `module`: section
/// `[Ledger.<module>]`, keys `EarnPerPlayerHour`, `SpendPerPlayerHour`,
/// `Items` (keys separated by commas or spaces) and `ItemsPerPlayerHour`.
/// `None` without the section.
/// Ledger access set by an installed feature, by module name: its bundle's
/// `[uses] ledger`, or `None` for a bundle without one. Takes the place of
/// the arena's `[Ledger.<module>]` for that module.
#[derive(Default)]
struct Grants(HashMap<String, Option<Access>>);

/// Gives module `name` the ledger access `uses` declares, in every arena,
/// from its next call on: a feature bundle's `[uses] ledger`, or `None` for
/// a bundle without one, which leaves the module no access at all. It takes
/// the place of the arena's `[Ledger.<module>]`, so the zone's configuration
/// can't widen what the bundle declared; the zone's per-call caps
/// (`[Ledger] MoneyPerCall`, ...) still apply on top. Values past the
/// bundle format's limits are cut to them. The features store calls this
/// when it installs or updates a bundle, and for each installed one when
/// the zone starts; it isn't stored.
pub fn set_ledger_grant(zone: &mut Zone, name: &str, uses: Option<Access>) {
    let uses = uses.map(|mut a| {
        a.earn_per_player_hour = a.earn_per_player_hour.min(1_000_000);
        a.spend_per_player_hour = a.spend_per_player_hour.min(1_000_000);
        a.items_per_player_hour = a.items_per_player_hour.min(1000);
        a.items = a.items.into_iter().take(32).collect();
        a
    });
    tracing::info!(target: "lua", module = name, ?uses, "ledger access set by its feature");
    zone.res
        .get_or_default::<Grants>()
        .0
        .insert(name.to_owned(), uses);
}

/// Undoes [`set_ledger_grant`] for module `name` (its feature was removed):
/// from its next call on, its access comes from the arena's
/// `[Ledger.<module>]` again, if any.
pub fn clear_ledger_grant(zone: &mut Zone, name: &str) {
    if let Some(g) = zone.res.get_mut::<Grants>() {
        g.0.remove(name);
    }
}

fn access(cfg: &[(String, String, String)], module: &str) -> Option<Access> {
    let sec = format!("ledger.{}", module.to_ascii_lowercase());
    let mut a = None::<Access>;
    for (k, v) in section(cfg, &sec) {
        let a = a.get_or_insert_with(Access::default);
        let n = || v.trim().parse::<u32>().unwrap_or(0);
        match k.to_ascii_lowercase().as_str() {
            "earnperplayerhour" => a.earn_per_player_hour = n().min(1_000_000),
            "spendperplayerhour" => a.spend_per_player_hour = n().min(1_000_000),
            "itemsperplayerhour" => a.items_per_player_hour = n().min(1000),
            "items" => {
                a.items = v
                    .split([',', ' ', '\t'])
                    .filter(|k| !k.is_empty())
                    .take(32)
                    .map(str::to_owned)
                    .collect();
            }
            _ => {}
        }
    }
    a
}

/// The per-call cap: `[Ledger] MoneyPerCall`, `ExpPerCall`, `ItemsPerCall`.
fn cap(cfg: &[(String, String, String)]) -> Cap {
    let mut c = Cap::default();
    for (k, v) in section(cfg, "ledger") {
        let Ok(n) = v.trim().parse::<u32>() else {
            continue;
        };
        match k.to_ascii_lowercase().as_str() {
            "moneypercall" => c.money = n,
            "exppercall" => c.exp = n,
            "itemspercall" => c.items = n,
            _ => {}
        }
    }
    c
}

/// Where per-player data is kept: one row per module, player and key.
const PSTORE_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS lua_pstore (
    module TEXT NOT NULL, name TEXT NOT NULL, key BLOB NOT NULL, value BLOB NOT NULL,
    PRIMARY KEY (module, name, key))";

fn load_pstore(zone: &Zone, module: &str, name: &str) -> BTreeMap<Vec<u8>, Vec<u8>> {
    persist::with_db(zone, |db| {
        let mut q =
            db.prepare("SELECT key, value FROM lua_pstore WHERE module = ?1 AND name = ?2")?;
        let rows = q.query_map([module, name], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<BTreeMap<Vec<u8>, Vec<u8>>>>()
    })
    .and_then(Result::ok)
    .unwrap_or_default()
}

/// Writes the players of `module` whose data changed.
fn save_pstore(zone: &Zone, module: &str) {
    let Some(ps) = with_zone(zone, |zl| zl.pstores.get(module).cloned()).flatten() else {
        return;
    };
    let mut ps = ps.borrow_mut();
    if ps.dirty.is_empty() {
        return;
    }
    let dirty = std::mem::take(&mut ps.dirty);
    let saved = persist::with_db(zone, |db| {
        let tx = db.unchecked_transaction()?;
        for name in &dirty {
            tx.execute(
                "DELETE FROM lua_pstore WHERE module = ?1 AND name = ?2",
                [module, name],
            )?;
            for (k, v) in ps.data.get(name).into_iter().flatten() {
                tx.execute(
                    "INSERT INTO lua_pstore (module, name, key, value) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![module, name, k, v],
                )?;
            }
        }
        tx.commit()
    });
    if !matches!(saved, Some(Ok(()))) {
        tracing::warn!(target: "lua", module, "per-player data not saved: {saved:?}");
        ps.dirty = dirty;
    }
}

/// The per-player data of the modules `modules`, with the arena's players
/// loaded.
fn pstores(
    zone: &Zone,
    players: &[PlayerInfo],
    modules: &[String],
) -> HashMap<String, Rc<RefCell<PlayerStore>>> {
    let mut pstores = HashMap::new();
    for m in modules {
        let Some(ps) = with_zone(zone, |zl| zl.pstores.entry(m.clone()).or_default().clone())
        else {
            continue;
        };
        for p in players {
            let name = p.name.to_ascii_lowercase();
            if !ps.borrow().data.contains_key(&name) {
                let data = load_pstore(zone, m, &name);
                ps.borrow_mut().data.insert(name, data);
            }
        }
        pstores.insert(m.clone(), ps);
    }
    pstores
}

/// [`view_for`]; with `npc`, the NPC view of the arena too.
fn view(zone: &mut Zone, arena: ArenaId, except: Option<PlayerId>, npc: bool) -> ArenaView {
    let mut v = view_for(zone, arena, except, None);
    if npc {
        let packs = npc_packs(zone, arena);
        v.npc = (!packs.is_empty()).then(|| npc_arena(zone, arena, &v.players, &packs));
    }
    v
}

/// [`view`], ready for `extra` too (a module starting or stopping, not in
/// the arena's table).
fn view_for(
    zone: &mut Zone,
    arena: ArenaId,
    except: Option<PlayerId>,
    extra: Option<&str>,
) -> ArenaView {
    let players = players(zone, arena, except);
    let staff = staff_view(zone, &players);
    let zone = &*zone;
    let grant_view = Rc::new(RefCell::new(grant_view(zone, &players)));
    let a = zone.arenas.get(arena);
    let flags = (0..flagcore::flag_count(zone, arena))
        .filter_map(|fid| flagcore::get_flag(zone, arena, fid).map(|f| flag_view(fid, &f)))
        .collect();
    let balls = balls::balls(zone, arena)
        .iter()
        .enumerate()
        .filter(|(_, b)| b.state != BallState::None)
        .map(|(i, b)| ball_view(i, b))
        .collect();
    let cfg: Vec<(String, String, String)> = a
        .map(|a| {
            a.cfg
                .iter()
                .filter_map(|(k, v)| {
                    let (sec, key) = k.split_once(':')?;
                    Some((sec.to_ascii_lowercase(), key.to_owned(), v.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    let commands = zone
        .commands
        .iter()
        .filter(|(_, c)| c.arena.is_none() || c.arena == Some(arena))
        .map(|(n, _)| n.to_owned())
        .collect();
    let owner_only_commands = key(zone)
        .and_then(|k| {
            ZONES.with(|z| {
                let z = z.try_borrow().ok()?;
                Some(owner_only(z.get(&k)?.commands.get(&arena)?))
            })
        })
        .unwrap_or_default();
    let points_shared = key(zone).and_then(|k| {
        ZONES.with(|z| {
            let z = z.try_borrow().ok()?;
            z.get(&k)?.owner_runs.get(&arena)?.points_shared
        })
    });
    let mut modules = running_names(zone, arena);
    if let Some(e) = extra.filter(|e| !modules.iter().any(|m| m == e)) {
        modules.push(e.to_owned());
    }
    let lock_modules = if owner_scripts_here(zone, arena) {
        owner_lock_modules(zone, &cfg, &modules)
    } else {
        Vec::new()
    };
    let pstores = pstores(zone, &players, &modules);
    let store = items::accounts(zone).map(|a| a as Rc<RefCell<dyn Store>>);
    let grants = zone
        .res
        .get::<Grants>()
        .map(|g| {
            g.0.iter()
                .filter(|(m, _)| modules.contains(m))
                .map(|(m, a)| (m.clone(), a.clone()))
                .collect()
        })
        .unwrap_or_default();
    let mm_on = zone.modules.is_loaded("matchmaking");
    let owners = with_zone(zone, |zl| zl.modes.clone()).unwrap_or_default();
    let modes = mm::mode_names(zone)
        .into_iter()
        .map(|t| {
            let owner = owners
                .get(&t)
                .filter(|(a, _)| *a == arena)
                .map(|(_, m)| m.clone());
            (t, owner)
        })
        .collect();
    ArenaView {
        mm_on,
        modes,
        grants,
        here: store.is_some() && items::runs_in(zone, arena),
        store,
        pstores,
        players,
        name: a.map(|a| a.name.clone()).unwrap_or_default(),
        flags,
        balls,
        cfg,
        commands,
        owner_only_commands,
        points_shared,
        flag_owner: with_zone(zone, |zl| zl.flag_owner.get(&arena).map(|o| o.0.clone())).flatten(),
        regions: regions(zone, arena),
        large: with_zone(zone, |zl| zl.large.clone()).unwrap_or_default(),
        staff,
        grant_view,
        // read by the callers that call into a module admitted to NPCs
        npc: None,
        lock_modules,
        owner_settings: std::cell::OnceCell::new(),
    }
}

/// The grant kinds Lua modules may use: global.conf's `[Grants]
/// ScriptKinds`, words separated by spaces. Empty by default.
pub fn script_kinds(zone: &Zone) -> BTreeSet<String> {
    zone.cfg
        .global()
        .get("Grants", "ScriptKinds")
        .unwrap_or("")
        .split_ascii_whitespace()
        .map(str::to_ascii_lowercase)
        .collect()
}

/// The grant store as the arena's modules' `grants` calls see it: the kinds
/// `[Grants] ScriptKinds` lists, their items, and what `players` hold of
/// them. Nothing is read when no kind is listed.
fn grant_view(zone: &Zone, players: &[PlayerInfo]) -> GrantView {
    let script_kinds = script_kinds(zone);
    if script_kinds.is_empty() {
        return GrantView::default();
    }
    let items = script_kinds
        .iter()
        .map(|kind| {
            let items = grants::items(zone, kind)
                .into_iter()
                .map(|l| GrantItem {
                    id: l.id,
                    name: l.name,
                    by_key: l.by_key,
                })
                .collect();
            (kind.clone(), items)
        })
        .collect();
    let held = players
        .iter()
        .map(|p| {
            let held = script_kinds
                .iter()
                .flat_map(|kind| {
                    grants::held(zone, PlayerId(p.pid), kind)
                        .into_iter()
                        .map(|id| (kind.clone(), id))
                })
                .collect();
            (grants::name_key(&p.name), held)
        })
        .collect();
    GrantView {
        script_kinds,
        items,
        held,
        db: persist::db_handle(zone),
    }
}

/// What follows a module's `grants.give` or `grants.take`, which the call
/// wrote to the grant store already: the player's cached grants are brought
/// up to date and the kind's module hears of it, as for any grant.
fn grant_stored(zone: &mut Zone, arena: &str, module: &str, out: &Out) {
    let (give, pid, kind, item, id, reason) = match out {
        Out::GrantGive {
            pid,
            kind,
            item,
            id,
            reason,
        } => (true, *pid, kind, item, *id, reason),
        Out::GrantTake {
            pid,
            kind,
            item,
            id,
            reason,
        } => (false, *pid, kind, item, *id, reason),
        _ => return,
    };
    let reason = reason.as_deref().unwrap_or_default();
    let call = if give { "grants.give" } else { "grants.take" };
    // the call ran this tick, so the player is still here; one who is not
    // has no cache to update and is told nothing
    let Some(name) = zone.players.get(PlayerId(pid)).map(|p| p.name.clone()) else {
        tracing::info!(target: "lua", arena, module, kind, item, reason, "{call} (player gone)");
        return;
    };
    tracing::info!(target: "lua", arena, module, name = %name, kind, item, reason, "{call}");
    grants::stored(zone, kind, &name, id, give);
}

/// Brings a module's view of its arena up to date before a call.
fn refresh(name: &str, r: &Running, v: &ArenaView) {
    let own = r.engine.commands();
    fill(name, &own, &mut r.engine.shared().borrow_mut(), v);
}

/// Fills a module's view of its arena; `own` are the commands it added.
fn fill(name: &str, own: &BTreeMap<String, String>, sh: &mut Shared, v: &ArenaView) {
    sh.players = v.players.clone();
    sh.arena = v.name.clone();
    sh.flags = v.flags.clone();
    sh.balls = v.balls.clone();
    sh.config = v
        .cfg
        .iter()
        .filter(|(sec, _, _)| sec == name)
        .map(|(_, k, val)| (k.to_ascii_lowercase(), val.clone()))
        .collect();
    let script = owner_script_of(name).is_some();
    sh.taken_commands = v
        .commands
        .iter()
        .filter(|c| !own.contains_key(*c) && (script || !v.owner_only_commands.contains(*c)))
        .cloned()
        .collect();
    sh.flags_taken = v.flag_owner.as_deref().is_some_and(|o| o != name);
    sh.regions = if sh.owner_regions.is_empty() {
        v.regions.clone()
    } else {
        let mut all = (*v.regions).clone();
        for (n, r) in &sh.owner_regions {
            all.insert(n.clone(), r.clone());
        }
        Rc::new(all)
    };
    sh.module = name.to_owned();
    if sh.owner_script {
        let group = v
            .cfg
            .iter()
            .find(|(sec, k, _)| sec == "general" && k.eq_ignore_ascii_case("ScoreGroup"))
            .map(|(_, _, g)| g.as_str());
        // by its own group at once, and by the other arenas' as last worked
        // out for the zone
        sh.points_shared = points_shared(&v.name, group) || v.points_shared.unwrap_or(true);
        sh.arena_settings = v.owner_settings();
    }
    sh.access = match v.grants.get(name) {
        Some(granted) => granted.clone(),
        None => access(&v.cfg, name),
    };
    sh.ledger = v.store.clone();
    sh.here = v.here;
    sh.cap = cap(&v.cfg);
    sh.large = v.large.clone();
    sh.staff = v.staff.clone();
    sh.grants = v.grant_view.clone();
    if let Some(ps) = v.pstores.get(name) {
        sh.pstore = ps.clone();
    }
    if let Some(a) = &v.npc {
        fill_npc(sh, a);
    }
    sh.mm.granted = v.mm_on && !withholds_mm(&v.cfg, name);
    sh.mm.taken = v
        .modes
        .iter()
        .filter(|(_, owner)| owner.as_deref() != Some(name))
        .map(|(t, _)| t.clone())
        .collect();
}

/// The arena's NPC world, as [`npc_arena`] read it.
#[derive(Default)]
enum WorldRead {
    /// Not readable now: the NPC module is stepping the worlds (they are
    /// taken, and the table holds a stand-in with no arenas or packs), or
    /// isn't loaded. The handles keep what they had.
    #[default]
    Unread,
    /// The arena has no world: never built, or dropped. Its handles' NPCs
    /// are gone.
    Gone,
    /// Its NPCs by index, and the zone tick the world was built at.
    Read(i64, BTreeMap<usize, npc::WorldNpc>),
}

/// What a module admitted to NPCs reads of its arena's NPCs and players
/// (lua-server-api 0.10.0), gathered once per dispatch that calls into one.
#[derive(Default)]
struct NpcArena {
    /// The arena's world.
    world: WorldRead,
    /// The NPCs' bodies: player id → bare NPC id.
    bodies: BTreeMap<u16, String>,
    /// The arena's pack id (its first `[Npc] Packs` directory's), for an
    /// NPC no admitted module's packs name.
    pack: String,
    /// Places for an ordinary spawn now.
    room: usize,
    /// Each player's experience and level.
    rpg: BTreeMap<u16, (u64, i64)>,
    /// Each pack's flags, by player.
    flags: BTreeMap<String, BTreeMap<u16, BTreeSet<String>>>,
    /// The arena's loot roller, also while the worlds are taken; `None`
    /// with no world.
    roller: Option<Rc<dyn npc::LootRoller>>,
}

/// The packs that the admitted modules of `arena` may use.
fn npc_packs(zone: &Zone, arena: ArenaId) -> BTreeSet<String> {
    let Some(k) = key(zone) else {
        return BTreeSet::new();
    };
    ZONES.with(|z| {
        z.borrow()
            .get(&k)
            .and_then(|zl| zl.arenas.get(&arena))
            .map(|mods| {
                mods.values()
                    .filter_map(|r| r.engine.shared().borrow().npc.clone())
                    .flat_map(|v| v.borrow().usable.clone())
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// [`NpcArena`] for `arena`, with the flags of `packs`.
fn npc_arena(
    zone: &Zone,
    arena: ArenaId,
    players: &[PlayerInfo],
    packs: &BTreeSet<String>,
) -> NpcArena {
    let fakes = crate::modules::npc::players::count(zone);
    let now = zone.now().0 as i64;
    let mut gone = false;
    let mut roller = None;
    let world = crate::modules::npc::with(zone, |n| {
        // every arena the module synced has its packs read; the stand-in
        // left while the worlds are taken has none
        gone = n.packs.contains_key(&arena) && !n.arenas.contains_key(&arena);
        roller = n.roller(arena);
        let room = crate::modules::npc::places(zone, n, None).room(arena, Vec::new());
        let room = if room.min_prominence == 0 {
            room.open
        } else {
            0
        };
        let st = n.arenas.get(&arena)?;
        let room = room.min((st.limits.max_npc_fake.max(0) as usize).saturating_sub(fakes));
        let summary = st.world.run(|eng| eng.summary()).unwrap_or_default();
        let mut world = BTreeMap::new();
        let mut bodies = BTreeMap::new();
        for e in summary.as_array().into_iter().flatten() {
            let Some(index) = e["npc"].as_u64().and_then(|i| usize::try_from(i).ok()) else {
                continue;
            };
            let id = e["id"].as_str().unwrap_or_default().to_owned();
            let alive = e["alive"].as_bool().unwrap_or(false);
            let pid = st.fakes.get(&index).map(|f| f.body.0);
            if alive && let Some(pid) = pid {
                bodies.insert(pid, id.clone());
            }
            let coord = |v: &serde_json::Value| npc::clamp(v.as_i64().unwrap_or(0));
            world.insert(
                index,
                npc::WorldNpc {
                    id,
                    alive,
                    pid,
                    pos: (coord(&e["x"]), coord(&e["y"])),
                    hp: (
                        e["hp"].as_i64().unwrap_or(0),
                        e["hp_max"].as_i64().unwrap_or(0),
                    ),
                    state: e["state"].as_str().unwrap_or_default().to_owned(),
                    phase: e["phase"].as_i64().unwrap_or(0),
                },
            );
        }
        Some((
            (now - st.t, world),
            bodies,
            room,
            crate::modules::npc::dialogue::pack_id(&st.packs),
        ))
    })
    .flatten();
    let prog = crate::modules::npc::dialogue::progression(zone);
    let humans = || players.iter().filter(|p| !p.bot);
    let rpg = prog
        .as_ref()
        .map(|g| {
            humans()
                .map(|p| {
                    let id = PlayerId(p.pid);
                    (
                        p.pid,
                        (g.xp(zone, id).unwrap_or(0), g.level(zone, id).max(1)),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let flags = prog
        .as_ref()
        .map(|_| {
            packs
                .iter()
                .map(|pack| {
                    let by = humans()
                        .map(|p| (p.pid, rpg::read_flags(zone, PlayerId(p.pid), pack)))
                        .filter(|(_, f)| !f.is_empty())
                        .collect();
                    (pack.clone(), by)
                })
                .collect()
        })
        .unwrap_or_default();
    match world {
        Some(((born, world), bodies, room, pack)) => NpcArena {
            world: WorldRead::Read(born, world),
            bodies,
            pack,
            room,
            rpg,
            flags,
            roller,
        },
        None => NpcArena {
            world: if gone {
                WorldRead::Gone
            } else {
                WorldRead::Unread
            },
            rpg,
            flags,
            roller,
            ..NpcArena::default()
        },
    }
}

/// Brings an admitted module's NPC view up to date before a call, and
/// names the NPCs among its players.
fn fill_npc(sh: &mut Shared, a: &NpcArena) {
    let Some(view) = sh.npc.clone() else {
        return;
    };
    let mut v = view.borrow_mut();
    v.roller = a.roller.clone();
    match &a.world {
        WorldRead::Unread => {}
        WorldRead::Gone => {
            v.world.clear();
            v.sync(None);
            // a spawn builds the world; its room is read then
            v.room = None;
        }
        WorldRead::Read(born, world) => {
            v.world = world.clone();
            v.sync(Some(*born));
            v.room = Some(a.room);
        }
    }
    v.rpg = a
        .rpg
        .iter()
        .map(|(pid, (xp, level))| {
            let flags = a
                .flags
                .iter()
                .filter(|(pack, _)| v.usable.contains(*pack))
                .flat_map(|(pack, by)| {
                    by.get(pid)
                        .into_iter()
                        .flatten()
                        .map(move |f| format!("{pack}/{f}"))
                })
                .collect();
            (
                *pid,
                npc::RpgPlayer {
                    xp: *xp,
                    level: *level,
                    flags,
                },
            )
        })
        .collect();
    for p in &mut sh.players {
        let Some(bare) = a.bodies.get(&p.pid) else {
            continue;
        };
        let named = v
            .npc_of(p.pid)
            .map(str::to_owned)
            .or_else(|| {
                v.defs
                    .keys()
                    .find(|k| k.rsplit_once('/').is_some_and(|(_, b)| b == bare))
                    .cloned()
            })
            .unwrap_or_else(|| format!("{}/{bare}", a.pack));
        p.npc = Some(named);
    }
}

/// The id of the installed feature bundle that carries `module` in `arena`
/// (one installed in the arena before one installed zone-wide), if any.
fn bundle_of(zone: &Zone, arena: &str, module: &str) -> Option<String> {
    use crate::modules::features::{ops, store};
    let records = store::read_records(&ops::paths(zone)).ok()?;
    let carries = |r: &&store::Record| {
        r.module
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case(module))
    };
    let here = records
        .values()
        .filter(carries)
        .find(|r| r.arenas.iter().any(|a| a.eq_ignore_ascii_case(arena)));
    here.or_else(|| records.values().filter(carries).find(|r| r.scope == "zone"))
        .map(|r| r.id.clone())
}

/// What module `name` (in `dir`) may reach of the NPC engine in `arena`,
/// if the zone admits it there ([`npc`]): `None` gives it no `npc` or
/// `rpg`.
fn npc_admission(zone: &Zone, arena: ArenaId, name: &str, dir: &Path) -> Option<npc::NpcView> {
    let text = std::fs::read_to_string(dir.join("module.toml")).ok()?;
    let fields = settings::npc_fields(&text).ok()?;
    if !fields.npc && fields.npcs.is_empty() {
        return None;
    }
    if !zone.modules.is_loaded("npc") {
        return None;
    }
    let a = zone.arenas.get(arena)?;
    let bundle = bundle_of(zone, &a.name, name);
    let setting = zone.cfg.global().get("Lua", "NpcModules");
    if !npc::admitted(setting, name, bundle.is_some()) {
        tracing::info!(target: "lua", arena = %a.name, module = name, "not admitted to NPCs ([Lua] NpcModules)");
        return None;
    }
    let own = bundle.unwrap_or_else(|| name.to_owned());
    let usable: BTreeSet<String> = std::iter::once(own.clone()).chain(fields.npcs).collect();
    let mut view = npc::NpcView {
        own,
        access: fields.npc_access.into_iter().collect(),
        ..npc::NpcView::default()
    };
    let base = root(zone);
    for dir in crate::modules::npc::limits::packs(&a.cfg) {
        let safe = Path::new(&dir)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
        let Some(pack) = safe
            .then(|| npc::read_pack(&base.join(&dir), &dir))
            .flatten()
        else {
            continue;
        };
        if !usable.contains(&pack.id) {
            continue;
        }
        for (id, info) in pack.npcs {
            view.defs.insert(format!("{}/{id}", pack.id), info);
        }
        for (place, at) in pack.places {
            view.places.insert(format!("{}/{place}", pack.id), at);
        }
        for area in pack.areas {
            view.areas.insert(format!("{}/{area}", pack.id));
        }
    }
    view.usable = usable;
    view.spawners = with_zone(zone, |zl| {
        zl.spawner_books.entry(arena).or_default().clone()
    })
    .unwrap_or_default();
    view.serial = NPC_VIEWS.fetch_add(1, Ordering::Relaxed);
    Some(view)
}

/// The NPC views made, for each one's [`npc::NpcView::serial`].
static NPC_VIEWS: AtomicU64 = AtomicU64::new(1);

/// Stops the module spawners of `view`, a version of `module` in `arena`
/// that has stopped, been reloaded or failed to load: their numbers are
/// free at once, and those the host started stop at the next tick, after
/// what the version asked for before.
fn stop_spawners(zone: &mut Zone, arena: ArenaId, module: &str, view: &Rc<RefCell<npc::NpcView>>) {
    let started = view.borrow_mut().stop_spawners();
    with_zone(zone, |zl| {
        for number in started {
            zl.later.push(Later {
                arena,
                module: module.to_owned(),
                view: std::rc::Weak::new(),
                player: None,
                out: Out::NpcSpawnerStop { number },
            });
        }
    });
}

/// The NPC and progress changes asked for since the last tick, in order;
/// a spawn or handle action only while the module that asked runs the
/// same version. Called from the host's tick, never inside the NPC
/// module's step. What they set off (a level-up's handlers) waits for the
/// next tick in turn.
fn npc_later(zone: &mut Zone) {
    let later = with_zone(zone, |zl| std::mem::take(&mut zl.later)).unwrap_or_default();
    let mut later = later.into_iter().peekable();
    while let Some(l) = later.next() {
        let arena_name = zone
            .arenas
            .get(l.arena)
            .map(|a| a.name.clone())
            .unwrap_or_default();
        match l.out {
            Out::NpcSpawn {
                handle,
                id,
                x,
                y,
                params,
                group,
                ..
            } => {
                // a group's spawns come together, from one call: made all
                // or none
                let mut handles = vec![handle];
                while group.is_some()
                    && later.peek().is_some_and(|n| {
                        n.arena == l.arena
                            && std::rc::Weak::ptr_eq(&n.view, &l.view)
                            && matches!(&n.out, Out::NpcSpawn { group: g, .. } if *g == group)
                    })
                {
                    if let Some(Later {
                        out: Out::NpcSpawn { handle, .. },
                        ..
                    }) = later.next()
                    {
                        handles.push(handle);
                    }
                }
                match l.view.upgrade() {
                    Some(view) => npc_spawn(
                        zone,
                        l.arena,
                        &view,
                        &l.module,
                        (&handles, group),
                        &id,
                        (x, y),
                        &params,
                    ),
                    None => {
                        tracing::info!(target: "lua", arena = %arena_name, module = %l.module, handle, id = %id, "npc spawn not made: the module was reloaded or stopped");
                    }
                }
            }
            Out::NpcSpawner {
                number,
                id,
                region,
                max_alive,
                respawn_s,
                group_size,
                params,
            } => {
                // a version gone has freed its numbers already
                if let Some(view) = l.view.upgrade() {
                    let sp = oss_npc::engine::ModuleSpawner {
                        number: u64::from(number),
                        id: id
                            .rsplit_once('/')
                            .map_or(id.as_str(), |(_, b)| b)
                            .to_owned(),
                        region: world_region(&view.borrow(), &region),
                        max_alive,
                        respawn_s,
                        group_size,
                        params: params.into_iter().collect(),
                    };
                    npc_spawner(zone, l.arena, &view, &l.module, &sp);
                }
            }
            Out::NpcSpawnerStop { number } => {
                use crate::modules::npc as m;
                if let Some(mut npcs) = m::take(zone) {
                    if let Some(st) = npcs.arenas.get_mut(&l.arena) {
                        let _ = st.world.run(|eng| eng.spawner_stop(u64::from(number)));
                    }
                    // its waiting spawn goes with it: the engine lists it no
                    // more, and one refused once has no period to miss
                    let from = m::limits::Asker::Engine(oss_npc::engine::SpawnFrom::ModuleSpawner(
                        u64::from(number),
                    ));
                    npcs.queue
                        .retain(|q| !(q.arena == l.arena && q.from == from));
                    m::put(zone, npcs);
                }
                tracing::info!(target: "lua", arena = %arena_name, module = %l.module, number, "npc spawner stopped");
            }
            Out::NpcAction { handle, act, .. } => {
                // a hit credited to a player who left since, or whose id
                // another took, is not made
                if let NpcAct::Damage { pid: Some(pid), .. } = &act
                    && !here_as(zone, l.arena, *pid, l.player.as_deref())
                {
                    tracing::info!(target: "lua", arena = %arena_name, module = %l.module, handle, pid, "npc damage not made: the player left before it was made");
                    continue;
                }
                if let Some(view) = l.view.upgrade() {
                    npc_act(zone, l.arena, &view, handle, &act);
                }
            }
            Out::NpcLoot {
                pid,
                table,
                roll,
                row,
            } => {
                // one roll's rows come together; each roll is paid and
                // shown on its own
                let mut rows = vec![row];
                while later.peek().is_some_and(|n| {
                    n.arena == l.arena
                        && std::rc::Weak::ptr_eq(&n.view, &l.view)
                        && n.player == l.player
                        && matches!(&n.out, Out::NpcLoot { roll: r, .. } if *r == roll)
                }) {
                    if let Some(Later {
                        out: Out::NpcLoot { row, .. },
                        ..
                    }) = later.next()
                    {
                        rows.push(row);
                    }
                }
                loot_apply(
                    zone,
                    l.arena,
                    &arena_name,
                    &l.module,
                    l.player.as_deref(),
                    (pid, &table),
                    &rows,
                );
            }
            out @ (Out::RpgGrant { .. } | Out::RpgFlag { .. }) => {
                rpg_apply(
                    zone,
                    l.arena,
                    &arena_name,
                    &l.module,
                    l.player.as_deref(),
                    &out,
                );
            }
            _ => {}
        }
    }
}

/// Spawns NPC `id` (`<pack_id>/<id>`) at `(x, y)` in `arena` for the
/// handles `handles` of `view` (`module`'s), through the NPC module's spawn
/// path (the one `?npc spawn` takes): each handle learns its world index,
/// or is dead if the world refuses. Several handles are one group
/// (`npc.spawn_group`), the engine's spawn group of that number, which
/// never spawns in part: the room is checked for all of them first, and
/// one the world refuses all the same takes the others with it.
#[allow(clippy::too_many_arguments)]
fn npc_spawn(
    zone: &mut Zone,
    arena: ArenaId,
    view: &Rc<RefCell<npc::NpcView>>,
    module: &str,
    (handles, group): (&[u32], Option<u32>),
    id: &str,
    at: (u16, u16),
    params: &[(String, String)],
) {
    use crate::modules::npc as m;
    let bare = id.rsplit_once('/').map_or(id, |(_, b)| b).to_owned();
    let none = |view: &Rc<RefCell<npc::NpcView>>| {
        for &h in handles {
            npc_spawned(view, h, None);
        }
    };
    if m::ensure_world(zone, arena, false).is_err() {
        none(view);
        return;
    }
    let fakes = m::players::count(zone);
    let now = zone.now().0 as i64;
    let Some(mut npcs) = m::take(zone) else {
        none(view);
        return;
    };
    let room = m::places(zone, &npcs, None).room(arena, Vec::new());
    // the engine's group: this version's, so no other version's is taken for it
    let name = group.map(|g| format!("lua:{module}:{}:{g}", view.borrow().serial));
    let made = npcs.arenas.get_mut(&arena).and_then(|st| {
        let need = st.defs.get(&bare).map(m::players::NpcDef::fakes)?;
        let count = handles.len();
        if fakes + need * count > st.limits.max_npc_fake.max(0) as usize
            || (count > 1 && room.open < count)
        {
            return None;
        }
        st.world.run(|eng| eng.set_spawn_room(Some(room)));
        let at = (i64::from(at.0), i64::from(at.1));
        let mut made = Vec::new();
        for _ in handles {
            match st
                .world
                .run(|eng| eng.spawn_with(&bare, at, m::world::params(params), name.clone(), &[]))
            {
                Some(Ok(Some(n))) => made.push(n),
                _ => {
                    for &n in &made {
                        m::world::despawn(zone, arena, st, n);
                    }
                    st.world.run(|eng| eng.take_waiting()).unwrap_or_default();
                    return None;
                }
            }
        }
        st.pending += made.len();
        Some(
            made.into_iter()
                .map(|n| (n, now - st.t))
                .collect::<Vec<_>>(),
        )
    });
    m::put(zone, npcs);
    let arena_name = zone
        .arenas
        .get(arena)
        .map(|a| a.name.clone())
        .unwrap_or_default();
    match made {
        Some(made) => {
            for (&handle, &(n, born)) in handles.iter().zip(&made) {
                tracing::info!(target: "lua", arena = %arena_name, module, handle, id, npc = n, "npc spawned");
                npc_spawned(view, handle, Some((n, born)));
            }
        }
        None => {
            tracing::warn!(target: "lua", arena = %arena_name, module, handles = ?handles, id, "npc spawn refused by the world");
            none(view);
        }
    }
}

/// The world's name for a spawner's region, as module `view` named it: a
/// place of its packs by its bare name, as the world names its packs'
/// places, or a map region by its own.
fn world_region(view: &npc::NpcView, region: &str) -> String {
    match view.qualify(region) {
        Some(q) if view.areas.contains(&q) => {
            q.rsplit_once('/').map_or(q.as_str(), |(_, b)| b).to_owned()
        }
        _ => region.to_owned(),
    }
}

/// Starts module spawner `sp` of `view` (`module`'s) in `arena`'s NPC world,
/// building the world if it has none. One the world can't start frees its
/// number.
fn npc_spawner(
    zone: &mut Zone,
    arena: ArenaId,
    view: &Rc<RefCell<npc::NpcView>>,
    module: &str,
    sp: &oss_npc::engine::ModuleSpawner,
) {
    use crate::modules::npc as m;
    let number = u32::try_from(sp.number).unwrap_or(u32::MAX);
    // freed since it was asked for (its module disabled or stopped, a
    // version that ended): no stop would follow, so it doesn't start
    if !view.borrow().mine.contains_key(&number) {
        return;
    }
    let now = zone.now().0 as i64;
    let started = if m::ensure_world(zone, arena, false).is_ok()
        && let Some(mut npcs) = m::take(zone)
    {
        let born = npcs.arenas.get_mut(&arena).and_then(|st| {
            st.world
                .run(|eng| eng.spawner_add(sp))?
                .ok()
                .map(|()| now - st.t)
        });
        m::put(zone, npcs);
        born
    } else {
        None
    };
    let arena_name = zone
        .arenas
        .get(arena)
        .map(|a| a.name.clone())
        .unwrap_or_default();
    let mut v = view.borrow_mut();
    match started {
        Some(born) => {
            tracing::info!(target: "lua", arena = %arena_name, module, number, id = %sp.id, region = %sp.region, "npc spawner started");
            // one stopped since it was asked for is stopped next, in order
            if let Some(b) = v.mine.get_mut(&number) {
                *b = Some(born);
            }
        }
        None => {
            tracing::warn!(target: "lua", arena = %arena_name, module, number, id = %sp.id, "npc spawner not started: no NPC world, or a value out of range");
            if v.mine.remove(&number).is_some() {
                v.spawners.borrow_mut().free(number);
            }
        }
    }
}

/// Tells handle `handle` its world index and its world's build tick, or
/// that it died unspawned.
fn npc_spawned(view: &Rc<RefCell<npc::NpcView>>, handle: u32, spawned: Option<(usize, i64)>) {
    let mut v = view.borrow_mut();
    if let Some(h) = v.handle_mut(handle) {
        match spawned {
            Some((n, born)) => {
                h.npc = Some(n);
                h.born = born;
            }
            None => {
                h.npc = None;
                h.alive = false;
            }
        }
    }
}

/// A handle action on NPC `handle` of `view` in `arena`.
fn npc_act(
    zone: &mut Zone,
    arena: ArenaId,
    view: &Rc<RefCell<npc::NpcView>>,
    handle: u32,
    act: &NpcAct,
) {
    use crate::modules::npc as m;
    let Some(n) = view.borrow().handle(handle).and_then(|h| h.npc) else {
        return;
    };
    let Some(mut npcs) = m::take(zone) else {
        return;
    };
    if let Some(st) = npcs.arenas.get_mut(&arena) {
        use oss_npc::engine::HostCall;
        let call = match act {
            NpcAct::Signal(name) => {
                st.world.run(|eng| eng.signal(Some(n), name));
                None
            }
            NpcAct::Heal(amount) => {
                st.world.run(|eng| eng.heal(n, *amount));
                None
            }
            NpcAct::Despawn => {
                m::world::despawn(zone, arena, st, n);
                None
            }
            NpcAct::SetState(state) => Some(HostCall::SetState(state.clone())),
            NpcAct::Say(text) => Some(HostCall::Say(text.clone())),
            NpcAct::UseSkill { skill, pid } => Some(HostCall::UseSkill {
                skill: skill.clone(),
                pid: pid.map(i64::from),
            }),
            NpcAct::MoveTo { x, y } => Some(HostCall::MoveTo {
                x: i64::from(*x),
                y: i64::from(*y),
            }),
            NpcAct::SetEncounterOpen(open) => Some(HostCall::SetEncounterOpen(*open)),
            NpcAct::Damage { amount, pid } => Some(HostCall::Damage {
                amount: *amount,
                pid: pid.map(i64::from),
            }),
        };
        // queued with signals and heals for the world's next step, in order;
        // the module checked every range when it called
        if let Some(call) = call
            && let Some(Err(e)) = st.world.run(|eng| eng.call(n, call))
        {
            tracing::warn!(target: "lua", arena = arena.0, npc = n, error = %e, "npc action not made");
        }
    }
    m::put(zone, npcs);
}

/// Pays `rpg.grant` and stores `rpg.set_flag` through the zone's
/// [`Progression`](crate::modules::npc::dialogue::Progression).
fn rpg_apply(
    zone: &mut Zone,
    arena: ArenaId,
    arena_name: &str,
    module: &str,
    player: Option<&str>,
    out: &Out,
) {
    let Some(prog) = crate::modules::npc::dialogue::progression(zone) else {
        tracing::warn!(target: "lua", arena = arena_name, module, "rpg: no progression module loaded");
        return;
    };
    // the call answered for a player of the arena; one who left since (or
    // whose id another took) is not paid
    let (Out::RpgGrant { pid, .. } | Out::RpgFlag { pid, .. }) = out else {
        return;
    };
    if !here_as(zone, arena, *pid, player) {
        tracing::info!(target: "lua", arena = arena_name, module, pid, "rpg: the player left before the change was made");
        return;
    }
    match out {
        Out::RpgGrant {
            pid, xp, reason, ..
        } => {
            let kept = prog.give_xp_kept(zone, PlayerId(*pid), *xp, reason);
            tracing::info!(target: "lua", arena = arena_name, module, pid, xp, kept, reason = %reason, "rpg.grant");
        }
        Out::RpgFlag { pid, name, on } => {
            if let Some((pack, flag)) = name.split_once('/') {
                prog.set_flag(zone, PlayerId(*pid), pack, flag, *on);
            }
        }
        _ => {}
    }
}

/// Whether player `pid` is in `arena` under the name `player`, the one they
/// had when a call asked for a change of theirs: not someone who left since,
/// or another who took their id.
fn here_as(zone: &Zone, arena: ArenaId, pid: u16, player: Option<&str>) -> bool {
    zone.players
        .get(PlayerId(pid))
        .is_some_and(|p| p.arena == Some(arena) && Some(p.name.as_str()) == player)
}

/// Pays what `npc.roll_loot` won for player `pid` from `table` (0.18.0),
/// the rows of one roll, through the NPC module's loot payment: not to a
/// player who left the arena since the call, or another who took their id.
fn loot_apply(
    zone: &mut Zone,
    arena: ArenaId,
    arena_name: &str,
    module: &str,
    player: Option<&str>,
    (pid, table): (u16, &str),
    rows: &[npc::LootRoll],
) {
    if !here_as(zone, arena, pid, player) {
        tracing::info!(target: "lua", arena = arena_name, module, pid, table, "npc.roll_loot: the player left before the loot was paid");
        return;
    }
    let won = rows.iter().filter(|r| r.won).count();
    tracing::info!(target: "lua", arena = arena_name, module, pid, table, rows = rows.len(), won, "npc.roll_loot");
    crate::modules::npc::rpg::pay_roll(zone, arena, PlayerId(pid), table, rows);
}

/// Whether the arena's `[Lua] WithholdMatchmaking` names `module` (a list
/// of module names, or `*` for every module): it gets no `mm` (0.8.0).
fn withholds_mm(cfg: &[(String, String, String)], module: &str) -> bool {
    section(cfg, "lua")
        .filter(|(k, _)| k.eq_ignore_ascii_case("withholdmatchmaking"))
        .any(|(_, v)| {
            v.split([',', ' ', '\t'])
                .any(|m| m == "*" || m.eq_ignore_ascii_case(module))
        })
}

fn player_value(zone: &Zone, pid: PlayerId) -> Option<Value> {
    zone.players.get(pid).map(|p| info(p).value())
}

/// What a dispatch produced, to apply once the table is no longer borrowed.
struct Done {
    arena: ArenaId,
    module: String,
    pack: Option<String>,
    step: Step,
}

/// Runs `f` on each running module of `arena` (all of them, or the one tied
/// to `pack`), with the arena's players refreshed first, then applies what
/// they asked for. Returns the steps' values, in module order.
fn each(
    zone: &mut Zone,
    arena: ArenaId,
    pack: Option<&str>,
    except: Option<PlayerId>,
    f: impl FnMut(&mut Engine, u64) -> Step,
) -> Vec<Vec<Value>> {
    dispatch(zone, arena, pack, None, except, f)
}

/// Runs `f` on one module of `arena`; its values, if it runs there.
fn one(
    zone: &mut Zone,
    arena: ArenaId,
    module: &str,
    f: impl FnMut(&mut Engine, u64) -> Step,
) -> Option<Vec<Value>> {
    dispatch(zone, arena, None, Some(module), None, f)
        .into_iter()
        .next()
}

/// Which modules a [`dispatch`] may call into, for what it reads first.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Calls {
    /// Any: the NPC view ([`NpcArena`]) is read when an admitted module runs
    /// in the arena.
    Any,
    /// Only those with a timer due (the tick's): the NPC view is read only
    /// when an admitted module has one, not at every tick.
    Timers,
}

fn dispatch(
    zone: &mut Zone,
    arena: ArenaId,
    pack: Option<&str>,
    module: Option<&str>,
    except: Option<PlayerId>,
    f: impl FnMut(&mut Engine, u64) -> Step,
) -> Vec<Vec<Value>> {
    dispatch_with(zone, arena, pack, module, except, Calls::Any, f)
}

/// [`dispatch`] to every module of `arena`, for `calls`.
fn dispatch_as(
    zone: &mut Zone,
    arena: ArenaId,
    calls: Calls,
    f: impl FnMut(&mut Engine, u64) -> Step,
) -> Vec<Vec<Value>> {
    dispatch_with(zone, arena, None, None, None, calls, f)
}

fn dispatch_with(
    zone: &mut Zone,
    arena: ArenaId,
    pack: Option<&str>,
    module: Option<&str>,
    except: Option<PlayerId>,
    calls: Calls,
    mut f: impl FnMut(&mut Engine, u64) -> Step,
) -> Vec<Vec<Value>> {
    // a roll from the Lua call must find its world free (oss-server#649)
    debug_assert!(
        !crate::modules::npc::world::held(),
        "lua: an NPC world is borrowed across a Lua call"
    );
    let Some(k) = key(zone) else {
        return Vec::new();
    };
    let now = now_ms(zone);
    // whether anything is called at all (under `Timers`, an owner script
    // only when its timer is due), and whether the NPC view is needed: for
    // an admitted module that is called
    let (any, npc_due) = ZONES.with(|z| {
        let z = z.borrow();
        let Some(mods) = z.get(&k).and_then(|zl| zl.arenas.get(&arena)) else {
            return (false, false);
        };
        let called = |name: &String, r: &Running| {
            pack.is_none_or(|p| r.pack.as_deref() == Some(p))
                && module.is_none_or(|m| m == name)
                && (calls == Calls::Any
                    || owner_script_of(name).is_none()
                    || r.engine.timer_due(now))
        };
        let any = mods.iter().any(|(n, r)| called(n, r));
        let npc_due = mods.iter().any(|(name, r)| {
            called(name, r)
                && r.engine.shared().borrow().npc.is_some()
                && (calls == Calls::Any || r.engine.timer_due(now))
        });
        (any, npc_due)
    });
    if !any {
        return Vec::new();
    }
    let v = view(zone, arena, except, npc_due);
    let mut done = Vec::new();
    // owner scripts that failed by their arena's budget
    let mut failing: Vec<String> = Vec::new();
    ZONES.with(|z| {
        let mut z = z.borrow_mut();
        let Some(zl) = z.get_mut(&k) else {
            return;
        };
        let ZoneLua {
            arenas, owner_runs, ..
        } = zl;
        let Some(mods) = arenas.get_mut(&arena) else {
            return;
        };
        let mut call = |name: &String, r: &mut Running| {
            if pack.is_some() && r.pack.as_deref() != pack {
                return;
            }
            if module.is_some_and(|m| m != name) {
                return;
            }
            let script = owner_script_of(name);
            // an owner script has no timer: the tick's call would only
            // cost it a view
            if calls == Calls::Timers && script.is_some() && !r.engine.timer_due(now) {
                return;
            }
            refresh(name, r, &v);
            let before = r.engine.cost();
            let mut step = f(&mut r.engine, now);
            // an arena's owner scripts share one budget a second, and
            // count every overrun together
            if let Some(script) = script {
                let after = r.engine.cost();
                // a handler that overran is reported among the call's
                // effects, the call itself going on: each is one overrun
                let overruns =
                    usize::from(step.result.as_ref().is_err_and(|e| e.class.is_overrun()))
                        + step
                            .effects
                            .iter()
                            .filter(|o| matches!(o, Out::HandlerError(c) if c.is_overrun()))
                            .count();
                for s in owner_cost(
                    owner_runs,
                    arena,
                    script,
                    now,
                    (
                        after.0.saturating_sub(before.0),
                        after.1.saturating_sub(before.1),
                    ),
                    overruns,
                ) {
                    if !failing.contains(&s) {
                        failing.push(s);
                    }
                }
            }
            // a module disabled by any call ends its matches (0.8.0)
            if !r.engine.is_running() {
                step.effects.extend(r.engine.end_all_matches());
            }
            done.push(Done {
                arena,
                module: name.clone(),
                pack: r.pack.clone(),
                step,
            });
        };
        // the arena's modules first, then its owner scripts, `game` first
        for (name, r) in mods
            .iter_mut()
            .filter(|(n, _)| owner_script_of(n).is_none())
        {
            call(name, r);
        }
        let game = owner_key("game");
        if let Some(r) = mods.get_mut(&game) {
            call(&game, r);
        }
        for (name, r) in mods
            .iter_mut()
            .filter(|(n, _)| owner_script_of(n).is_some_and(|s| s != "game"))
        {
            call(name, r);
        }
    });
    let values = done
        .iter()
        .map(|d| d.step.result.clone().unwrap_or_default())
        .collect();
    for d in done {
        apply(zone, d);
    }
    for script in failing {
        if running_keys(zone, arena).contains(&owner_key(&script)) {
            fail_owner(
                zone,
                arena,
                &script,
                "stopped: the arena's scripts went over their budget too often",
            );
        }
    }
    values
}

fn with_running<R>(
    zone: &Zone,
    arena: ArenaId,
    module: &str,
    f: impl FnOnce(&mut Running) -> R,
) -> Option<R> {
    let k = key(zone)?;
    ZONES.with(|z| {
        let mut z = z.borrow_mut();
        z.get_mut(&k)?
            .arenas
            .get_mut(&arena)?
            .get_mut(module)
            .map(f)
    })
}

fn apply(zone: &mut Zone, mut d: Done) {
    let arena_name = zone
        .arenas
        .get(d.arena)
        .map(|a| a.name.clone())
        .unwrap_or_default();
    let mut lines = Vec::new();
    let mut logged = Vec::new();
    let mut warnings = Vec::new();
    let mut error = None;
    if let Err(f) = &d.step.result {
        let text = format!("{}: {}", f.class, f.message);
        tracing::warn!(target: "lua", arena = %arena_name, module = %d.module, "{text}");
        error = Some(text);
    }
    // a load error comes after what the chunk printed before it failed
    let load_error = error.clone();
    let effects = std::mem::take(&mut d.step.effects);
    // grant changes first: they are stored already, so the cached grants
    // catch up before anything below can set off another module's call,
    // whose view is read from them
    for out in &effects {
        if matches!(out, Out::GrantGive { .. } | Out::GrantTake { .. }) {
            grant_stored(zone, &arena_name, &d.module, out);
        }
    }
    // players the run's ledger changes reached, in order, and whether their
    // items changed: told once when the run is over (0.7.0), errors or not
    let mut told: Vec<(PlayerId, bool)> = Vec::new();
    // REWARDs, in the order of their changes, sent at the end of the run
    // just before the INVENTORYs (0.7.0)
    let mut rewards: Vec<(PlayerId, super::ledger::Change, items::Notice)> = Vec::new();
    let mut changed = |p: PlayerId, items: bool| match told.iter_mut().find(|(q, _)| *q == p) {
        Some((_, i)) => *i |= items,
        None => told.push((p, items)),
    };
    for out in effects {
        match out {
            Out::Print(line) => {
                tracing::info!(target: "lua", arena = %arena_name, module = %d.module, "{line}");
                logged.push(LogLine::new(LogLevel::Info, &line));
                lines.push(line);
            }
            Out::HandlerError(class) => {
                tracing::warn!(target: "lua", arena = %arena_name, module = %d.module, "handler failed: {class}");
                let text = format!("handler failed: {class}");
                logged.push(LogLine::new(LogLevel::Error, &text));
                error = Some(text);
            }
            Out::Send { to, payload } => {
                let Some(pack) = &d.pack else {
                    tracing::debug!(target: "lua", module = %d.module, "send from a module with no pack dropped");
                    continue;
                };
                let to: Vec<PlayerId> = match to {
                    Target::Player(p) => vec![PlayerId(p)],
                    Target::Arena => zone.players.in_arena(d.arena).map(|p| p.id).collect(),
                };
                for p in to {
                    let here = zone
                        .players
                        .get(p)
                        .is_some_and(|pl| pl.arena == Some(d.arena));
                    if here && extension::has_pack(zone, p, pack) {
                        extension::send_data(zone, p, pack, &payload);
                    }
                }
            }
            Out::SendLarge { to, payload } => {
                let Some(pack) = &d.pack else {
                    tracing::debug!(target: "lua", module = %d.module, "large send from a module with no pack dropped");
                    continue;
                };
                let to: Vec<PlayerId> = match to {
                    Target::Player(p) => vec![PlayerId(p)],
                    Target::Arena => zone.players.in_arena(d.arena).map(|p| p.id).collect(),
                };
                for p in to {
                    let here = zone
                        .players
                        .get(p)
                        .is_some_and(|pl| pl.arena == Some(d.arena));
                    // past the frame limit, send_data uses a sized transfer
                    if here && extension::has_pack(zone, p, pack) {
                        extension::send_data(zone, p, pack, &payload);
                    }
                }
            }
            Out::Message { to, text } => {
                let to = PlayerId(to);
                if zone
                    .players
                    .get(to)
                    .is_some_and(|p| p.arena == Some(d.arena))
                {
                    chat::message(zone, to, &text);
                }
            }
            Out::ArenaMessage { text, sound } => {
                if let Some(c) = zone.iface::<dyn Chat>() {
                    let to: Vec<PlayerId> = zone.players.in_arena(d.arena).map(|p| p.id).collect();
                    c.send_any_message(zone, &to, chat_type::ARENA, sound, -1, &text);
                }
            }
            Out::SettingWarning { key, problem } => {
                tracing::warn!(target: "lua", arena = %arena_name, module = %d.module, key = %key, "setting {problem}");
                warnings.push(format!("setting {key}: {problem}"));
            }
            Out::Wallet {
                pid,
                money,
                exp,
                notice,
                ..
            } => {
                let n = notice.map(|n| items::Notice::new(n.reason(), n.text));
                if let Some(p) = here(zone, d.arena, pid) {
                    if let Some(n) = n {
                        rewards.push((p, super::ledger::Change::Wallet { money, exp }, n));
                    }
                    changed(p, false);
                }
            }
            Out::Item { pid, .. } => {
                if let Some(p) = here(zone, d.arena, pid) {
                    changed(p, true);
                }
            }
            // done first, above
            Out::GrantGive { .. } | Out::GrantTake { .. } => {}
            // NPCs and progress (0.10.0): at the next tick
            out @ (Out::NpcSpawn { .. }
            | Out::NpcAction { .. }
            | Out::NpcSpawner { .. }
            | Out::NpcSpawnerStop { .. }
            | Out::NpcLoot { .. }
            | Out::RpgGrant { .. }
            | Out::RpgFlag { .. }) => {
                let view = with_running(zone, d.arena, &d.module, |r| {
                    r.engine.shared().borrow().npc.as_ref().map(Rc::downgrade)
                })
                .flatten()
                .unwrap_or_default();
                let player = match &out {
                    Out::RpgGrant { pid, .. }
                    | Out::RpgFlag { pid, .. }
                    | Out::NpcLoot { pid, .. }
                    | Out::NpcAction {
                        act: NpcAct::Damage { pid: Some(pid), .. },
                        ..
                    } => zone.players.get(PlayerId(*pid)).map(|p| p.name.clone()),
                    _ => None,
                };
                with_zone(zone, |zl| {
                    zl.later.push(Later {
                        arena: d.arena,
                        module: d.module.clone(),
                        view,
                        player,
                        out,
                    });
                });
            }
            out => game_action(zone, d.arena, &d.module, out),
        }
    }
    for (p, change, n) in rewards {
        items::ledger_reward(zone, p, &change, Some(&n));
    }
    for (p, items_changed) in told {
        items::ledger_settle(zone, p, items_changed);
    }
    save_pstore(zone, &d.module);
    // changes the ledger couldn't store: the module was answered `failed`
    let failures = with_running(zone, d.arena, &d.module, |r| {
        std::mem::take(&mut r.engine.shared().borrow_mut().failures)
    })
    .unwrap_or_default();
    for reason in failures {
        staff_alert(
            zone,
            &d.module,
            Alert::Failure,
            &format!(
                "Lua module {} in {arena_name}: a ledger change ({reason:?}) could not be stored",
                d.module
            ),
        );
    }
    // an owner script's lines go to its arena's script log too
    let owner_notes = owner_script_of(&d.module).map(|_| {
        let mut errors: Vec<String> = logged
            .iter()
            .filter(|l| l.level == LogLevel::Error)
            .map(|l| l.text.clone())
            .collect();
        errors.extend(load_error.iter().cloned());
        (lines.clone(), errors)
    });
    with_running(zone, d.arena, &d.module, |r| {
        for l in lines {
            if r.lines.len() == KEEP_LINES {
                r.lines.pop_front();
            }
            r.lines.push_back(l);
        }
        logged.extend(load_error.iter().map(|e| LogLine::new(LogLevel::Error, e)));
        logged.extend(warnings.iter().map(|w| LogLine::new(LogLevel::Warn, w)));
        if error.is_some() {
            r.last_error = error;
        }
        if !warnings.is_empty() {
            r.warnings = warnings;
        }
        if let Some(f) = r.engine.disabled()
            && f.class.is_overrun()
        {
            let text = format!("disabled: {}: {}", f.class, f.message);
            if r.last_error.as_deref() != Some(text.as_str()) {
                logged.push(LogLine::new(LogLevel::Error, &text));
            }
            r.last_error = Some(text);
        }
        for l in logged {
            if r.log.len() == LOG_LINES {
                r.log.pop_front();
            }
            r.log.push_back(l);
        }
    });
    // a module stopped for overruns keeps no HUD state, as it keeps no flag
    // game or commands
    let disabled =
        with_running(zone, d.arena, &d.module, |r| r.engine.disabled().is_some()).unwrap_or(false);
    if disabled {
        with_zone(zone, |zl| {
            zl.drop_hud(d.arena, &d.module);
        });
        // nor spawners (0.17.0), which nothing else could stop until it
        // reloads or stops
        let view = with_running(zone, d.arena, &d.module, |r| {
            r.engine.shared().borrow().npc.clone()
        })
        .flatten();
        if let Some(view) = view {
            stop_spawners(zone, d.arena, &d.module, &view);
        }
        // an economy module stopped: staff are told once
        let why = with_running(zone, d.arena, &d.module, |r| {
            let used = r.engine.shared().borrow().used_ledger;
            let why = (used && !r.alerted)
                .then(|| r.engine.disabled().map(|f| f.class.to_string()))
                .flatten();
            r.alerted |= why.is_some();
            why
        })
        .flatten();
        if let Some(why) = why {
            staff_alert(
                zone,
                &d.module,
                Alert::Stop,
                &format!(
                    "Lua module {} in {arena_name} stopped ({why}); it pays or charges players",
                    d.module
                ),
            );
        }
    }
    settle(zone, d.arena);
    sync_modes(zone, d.arena, &d.module);
    if let Some((lines, errors)) = owner_notes {
        owner_after(zone, d.arena, &d.module, &lines, &errors);
    }
}

/// The `MATCH_END` reason a name stands for.
fn end_reason(name: &str) -> EndReason {
    match name {
        "decided" => EndReason::Decided,
        "time_limit" => EndReason::TimeLimit,
        "forfeit" => EndReason::Forfeit,
        _ => EndReason::Cancelled,
    }
}

fn reason_name(r: EndReason) -> &'static str {
    match r {
        EndReason::Decided => "decided",
        EndReason::TimeLimit => "time_limit",
        EndReason::Forfeit => "forfeit",
        EndReason::Cancelled => "cancelled",
    }
}

/// Registers the match types `module` plays now as the zone's game modes,
/// and removes those it no longer plays (it stopped, reloaded or was
/// disabled). A type another mode took in the meantime is left to it.
fn sync_modes(zone: &mut Zone, arena: ArenaId, module: &str) {
    let types = with_running(zone, arena, module, |r| r.engine.mm_types()).unwrap_or_default();
    let mine: Vec<String> = with_zone(zone, |zl| {
        zl.modes
            .iter()
            .filter(|(_, (a, m))| *a == arena && m == module)
            .map(|(t, _)| t.clone())
            .collect()
    })
    .unwrap_or_default();
    // matchmaking reloaded or stopped: what it dropped is no longer the
    // module's, and its matches there are over for the module
    let (owned, stale): (Vec<String>, Vec<String>) = mine.into_iter().partition(|t| plays(zone, t));
    if !stale.is_empty() {
        let gone: Vec<MatchId> = with_zone(zone, |zl| {
            for t in &stale {
                zl.modes.remove(t);
                zl.mode_refs.remove(t);
            }
            let ids: Vec<MatchId> = zl
                .matches
                .iter()
                .filter(|(_, (a, m, t, _))| *a == arena && m == module && stale.contains(t))
                .map(|(id, _)| *id)
                .collect();
            for id in &ids {
                zl.matches.remove(id);
            }
            ids
        })
        .unwrap_or_default();
        for id in gone {
            one(zone, arena, module, |e, now| {
                e.mm_zone_end(id, None, "cancelled", now)
            });
        }
    }
    for t in owned.iter().filter(|t| !types.contains(t)) {
        with_zone(zone, |zl| {
            zl.modes.remove(t);
            zl.mode_refs.remove(t);
        });
        mm::unregister_mode(zone, t);
    }
    if !zone.modules.is_loaded("matchmaking") {
        return;
    }
    for t in types.iter().filter(|t| !owned.contains(t)) {
        let serial = with_zone(zone, |zl| {
            zl.last_serial += 1;
            zl.last_serial
        })
        .unwrap_or_default();
        let mode: Arc<dyn Mode> = Arc::new(LuaMode {
            arena,
            module: module.to_owned(),
            ty: t.clone(),
            serial,
        });
        if mm::register_mode(zone, t, mode.clone()) {
            with_zone(zone, |zl| {
                zl.modes.insert(t.clone(), (arena, module.to_owned()));
                zl.mode_refs.insert(t.clone(), (mode, serial));
            });
            mm::add_events_once(zone, "lua", Arc::new(LuaMatchEnds));
        } else {
            tracing::warn!(target: "lua", module, mode = %t, "match type taken by another game mode");
        }
    }
}

/// Whether matchmaking still has the game mode a Lua module registered for
/// type `t`: false once matchmaking reloaded or stopped, or `t` went.
fn plays(zone: &mut Zone, t: &str) -> bool {
    let Some((ours, _)) = with_zone(zone, |zl| zl.mode_refs.get(t).cloned()).flatten() else {
        return false;
    };
    if !zone.modules.is_loaded("matchmaking") {
        return false;
    }
    mm::mode_of(zone, t).is_some_and(|m| Arc::ptr_eq(&m, &ours))
}

/// Whether match `id` is one module `module` in `arena` plays now, under
/// the registration of its type in force: a match id it holds may since
/// name another mode's match (matchmaking reloaded and counts from 1 again).
fn owns_match(zone: &mut Zone, arena: ArenaId, module: &str, id: MatchId) -> bool {
    let Some(ty) = with_zone(zone, |zl| {
        zl.matches
            .get(&id)
            .filter(|(a, m, t, n)| {
                *a == arena && m == module && zl.mode_refs.get(t).is_some_and(|(_, s)| s == n)
            })
            .map(|(_, _, t, _)| t.clone())
    })
    .flatten() else {
        return false;
    };
    plays(zone, &ty)
}

/// A match type a Lua module plays (0.8.0).
struct LuaMode {
    arena: ArenaId,
    module: String,
    ty: String,
    /// Its registration's serial number.
    serial: u64,
}

impl LuaMode {
    fn event(&self, zone: &mut Zone, id: MatchId, ev: MmEvent) -> Option<Vec<Value>> {
        one(zone, self.arena, &self.module, |e, now| {
            e.mm_event(id, &ev, now)
        })
    }
}

impl Mode for LuaMode {
    fn start(&self, zone: &mut Zone, m: &MatchInfo) {
        with_zone(zone, |zl| {
            zl.matches.insert(
                m.id,
                (
                    self.arena,
                    self.module.clone(),
                    self.ty.clone(),
                    self.serial,
                ),
            )
        });
        let start = MatchStart {
            id: m.id,
            ty: self.ty.clone(),
            arena: zone
                .arenas
                .get(m.arena)
                .map(|a| a.name.clone())
                .unwrap_or_default(),
            time_limit: m.time_limit.map(|t| t / TICKS_PER_SECOND),
            teams: m
                .teams
                .iter()
                .map(|t| (t.freq, t.players.iter().map(|p| p.0).collect()))
                .collect(),
        };
        one(zone, self.arena, &self.module, |e, now| {
            e.mm_start(&start, now)
        });
    }
    fn returned(&self, zone: &mut Zone, id: MatchId, player: PlayerId) {
        self.event(zone, id, MmEvent::Return(player.0));
    }
    fn subbed(&self, zone: &mut Zone, id: MatchId, freq: u16, replaced: &str, player: PlayerId) {
        self.event(
            zone,
            id,
            MmEvent::Sub {
                freq,
                replaced: replaced.to_owned(),
                pid: player.0,
            },
        );
    }
    fn lagged_out(&self, zone: &mut Zone, id: MatchId, freq: u16, name: &str) {
        self.event(zone, id, MmEvent::Lagout(freq, name.to_owned()));
    }
    fn slot_opened(&self, zone: &mut Zone, id: MatchId, freq: u16, name: &str) {
        self.event(zone, id, MmEvent::SlotOpen(freq, name.to_owned()));
    }
    fn tick(&self, zone: &mut Zone, id: MatchId) {
        self.event(zone, id, MmEvent::Tick);
    }
    fn time_up(&self, zone: &mut Zone, id: MatchId) {
        self.event(zone, id, MmEvent::TimeUp);
    }
    fn decided(&self, zone: &mut Zone, id: MatchId) -> bool {
        self.event(zone, id, MmEvent::Decided)
            .is_some_and(|v| v.first() == Some(&Value::Bool(true)))
    }
    fn ended(&self, zone: &mut Zone, id: MatchId) {
        // [`LuaMatchEnds`] told the module already, with the result; this
        // is only for a match end it didn't see
        if with_zone(zone, |zl| zl.matches.remove(&id))
            .flatten()
            .is_some()
        {
            one(zone, self.arena, &self.module, |e, now| {
                e.mm_zone_end(id, None, "cancelled", now)
            });
        }
    }
}

/// Tells a Lua module a match of its ended, however it ended: `on_end` runs
/// if the module didn't end it itself.
struct LuaMatchEnds;

impl Events for LuaMatchEnds {
    fn match_ended(&self, zone: &mut Zone, end: &MatchEnd) {
        let Some((arena, module, _, _)) =
            with_zone(zone, |zl| zl.matches.remove(&end.id)).flatten()
        else {
            return;
        };
        let reason = reason_name(end.reason);
        one(zone, arena, &module, |e, now| {
            e.mm_zone_end(end.id, end.winner, reason, now)
        });
    }
}

/// The most staff alerts one module sends in [`ALERT_EVERY_MS`].
const ALERT_EVERY_MS: u64 = 60_000;

/// What a staff alert is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Alert {
    /// A ledger change couldn't be stored: at most one a minute per module.
    Failure,
    /// A module that changed balances stopped (ADR 0001, point 5): always
    /// sent.
    Stop,
}

/// Logs `text` and sends it to online staff who see moderator chat. Failure
/// alerts are sent at most once a minute per module; a stop alert always is.
/// Either says how many were held back since the last one.
fn staff_alert(zone: &mut Zone, module: &str, kind: Alert, text: &str) {
    tracing::warn!(target: "lua", module, "{text}");
    let now = now_ms(zone);
    let held = with_zone(zone, |zl| {
        let e = zl.alerts.entry(module.to_owned()).or_insert((0, 0));
        if kind == Alert::Failure && e.0 != 0 && now < e.0 + ALERT_EVERY_MS {
            e.1 += 1;
            None
        } else {
            let held = e.1;
            *e = (now.max(1), 0);
            Some(held)
        }
    })
    .flatten();
    let Some(held) = held else {
        return;
    };
    let text = if held > 0 {
        format!("{text} (and {held} more alerts from {module} in the last minute)")
    } else {
        text.to_owned()
    };
    let Some(caps) = zone.iface::<dyn Capabilities>() else {
        return;
    };
    let playing: Vec<PlayerId> = zone
        .players
        .iter()
        .filter(|p| p.status == PlayerStatus::Playing)
        .map(|p| p.id)
        .collect();
    let staff: Vec<PlayerId> = playing
        .into_iter()
        .filter(|&p| caps.has_capability(zone, p, CAP_MOD_CHAT))
        .collect();
    if let Some(c) = zone.iface::<dyn Chat>() {
        c.send_any_message(zone, &staff, chat_type::SERVER_ERROR, 0, -1, &text);
    }
}

/// A player of the arena, if `pid` is one.
fn here(zone: &Zone, arena: ArenaId, pid: u16) -> Option<PlayerId> {
    let p = PlayerId(pid);
    zone.players
        .get(p)
        .is_some_and(|pl| pl.arena == Some(arena))
        .then_some(p)
}

fn send_packet<P: Packet>(zone: &mut Zone, to: &[PlayerId], pkt: &P) {
    let mut buf = Vec::with_capacity(8);
    pkt.encode(&mut buf);
    zone.send_many(to.iter().copied(), &buf, SendFlags::RELIABLE);
}

fn prize(zone: &mut Zone, to: &[PlayerId], prize: i8, count: u8) {
    send_packet(
        zone,
        to,
        &PrizeReceive {
            count: i16::from(count),
            prize: i16::from(prize),
        },
    );
    for p in to {
        for _ in 0..count {
            anticheat::prize_taken(zone, *p, i32::from(prize));
        }
    }
}

/// Applies one of the game actions of 0.3.0. Players and flags are checked
/// again here: the module saw the arena as it was when its call began.
fn game_action(zone: &mut Zone, arena: ArenaId, module: &str, out: Out) {
    match out {
        // ledger and grant changes are stored during the call, and told in `apply`
        Out::Wallet { .. } | Out::Item { .. } | Out::GrantGive { .. } | Out::GrantTake { .. } => {}
        // done in `apply`
        Out::NpcSpawn { .. }
        | Out::NpcAction { .. }
        | Out::NpcSpawner { .. }
        | Out::NpcSpawnerStop { .. }
        | Out::NpcLoot { .. }
        | Out::RpgGrant { .. }
        | Out::RpgFlag { .. } => {}
        // the module's own matches only: an id it holds may since name
        // another mode's match (matchmaking reloaded), or none
        Out::MmScore { id, .. } | Out::MmLives { id, .. } | Out::MmEnd { id, .. }
            if !owns_match(zone, arena, module, id) => {}
        Out::MmScore { id, freq, score } => mm::lifecycle::set_score(zone, id, freq, score),
        Out::MmLives { id, pid, lives } => {
            mm::lifecycle::set_lives(zone, id, PlayerId(pid), (lives != 255).then_some(lives));
        }
        // a match the zone ended itself is gone already, and nothing more
        // happens
        Out::MmEnd {
            id,
            winner,
            reason,
            rated,
        } => {
            let reason = end_reason(reason);
            if rated {
                mm::lifecycle::finish(zone, id, winner, reason);
            } else {
                let text = match reason {
                    EndReason::TimeLimit => {
                        format!("Match {id} over: the time limit ran out. Not rated.")
                    }
                    _ => format!("Match {id} cancelled: its game mode stopped."),
                };
                mm::lifecycle::end_unrated(zone, id, reason, &text);
            }
        }
        Out::SetFreq { pid, freq } => {
            if let Some(p) = here(zone, arena, pid) {
                crate::modules::game::set_freq(zone, p, freq);
            }
        }
        Out::SetShip { pid, ship } => {
            if let Some(p) = here(zone, arena, pid) {
                let freq = zone.players.get(p).map_or(0, |pl| pl.freq);
                crate::modules::game::set_ship_and_freq(zone, p, Ship(ship), freq);
            }
        }
        Out::Warp { pid, x, y } => {
            if let Some(p) = here(zone, arena, pid) {
                // the game's warp is in tiles
                let to = WarpTo {
                    x: (x / 16) as i16,
                    y: (y / 16) as i16,
                };
                send_packet(zone, &[p], &to);
                anticheat::excuse(zone, p, anticheat::Excuse::Jump);
            }
        }
        Out::Reset(pid) => {
            if let Some(p) = here(zone, arena, pid) {
                send_packet(zone, &[p], &ShipReset {});
                anticheat::excuse(zone, p, anticheat::Excuse::Refill);
                anticheat::respawned(zone, p);
            }
        }
        Out::Prize {
            to: Some(pid),
            prize: n,
            count,
            ..
        } => {
            if let Some(p) = here(zone, arena, pid) {
                prize(zone, &[p], n, count);
            }
        }
        Out::Prize {
            to: None,
            prize: n,
            count,
            freq,
        } => {
            let to: Vec<PlayerId> = zone
                .players
                .in_arena(arena)
                .filter(|p| {
                    p.status == PlayerStatus::Playing
                        && !p.ship.is_spec()
                        && freq.is_none_or(|f| p.freq == f)
                })
                .map(|p| p.id)
                .collect();
            prize(zone, &to, n, count);
        }
        Out::Score { pid, points } => {
            if let (Some(p), Some(st)) = (here(zone, arena, pid), zone.iface::<dyn Stats>()) {
                st.increment(zone, p, stat::FLAG_POINTS, points);
                st.send_updates(zone, None);
            }
        }
        Out::FlagsTake(count) => {
            let game: Arc<dyn FlagGame> = Arc::new(LuaFlags {
                module: module.to_owned(),
                count,
            });
            with_zone(zone, |zl| {
                zl.flag_owner
                    .insert(arena, (module.to_owned(), game.clone()))
            });
            flagcore::replace_game(zone, arena, Some(game));
        }
        Out::FlagPlace { id, x, y, freq } => {
            if owns_flags(zone, arena, module) {
                let f = FlagInfo::on_map(
                    (x / 16) as i16,
                    (y / 16) as i16,
                    freq.map_or(-1, |f| f as i16),
                );
                flagcore::set_flag(zone, arena, usize::from(id), f);
            }
        }
        Out::FlagGive { id, pid } => {
            if owns_flags(zone, arena, module)
                && let Some(p) = here(zone, arena, pid)
            {
                flagcore::set_flag(zone, arena, usize::from(id), FlagInfo::carried(p));
            }
        }
        Out::FlagRemove(id) => {
            if owns_flags(zone, arena, module) {
                flagcore::set_flag(zone, arena, usize::from(id), FlagInfo::default());
            }
        }
        Out::BallPlace { id, x, y } => {
            let now = zone.now().wire();
            balls::place_ball(
                zone,
                arena,
                usize::from(id),
                Ball {
                    state: BallState::OnMap,
                    x: x as i16,
                    y: y as i16,
                    time: now,
                    // free: no team has touched it
                    freq: -1,
                    ..Ball::default()
                },
            );
        }
        Out::HudState(state) => {
            let now = now_ms(zone);
            let pack = hud_pack(zone, arena, module);
            with_zone(zone, |zl| {
                zl.hud
                    .entry((arena, pack))
                    .or_default()
                    .set(module, state, now);
            });
        }
        Out::HudMark {
            mark,
            payload,
            live,
        } => {
            let pack = hud_pack(zone, arena, module);
            with_zone(zone, |zl| {
                zl.marks
                    .entry((arena, pack))
                    .or_default()
                    .set(module, mark, payload, live);
            });
        }
        Out::Hud(payload) => {
            // banners and points go at once
            let pack = hud_pack(zone, arena, module);
            for p in hud_holders(zone, arena, &pack) {
                extension::send_data(zone, p, &pack, &payload);
            }
        }
        // registered by `settle`
        Out::CommandAdd(_) => {}
        // answered as for a server command they may not run: nothing
        Out::CommandDenied { .. } => {}
        Out::Print(_)
        | Out::HandlerError(_)
        | Out::Send { .. }
        | Out::SendLarge { .. }
        | Out::Message { .. }
        | Out::ArenaMessage { .. }
        | Out::SettingWarning { .. } => {}
    }
}

fn owns_flags(zone: &Zone, arena: ArenaId, module: &str) -> bool {
    let game = with_zone(zone, |zl| {
        zl.flag_owner
            .get(&arena)
            .filter(|(m, _)| m == module)
            .map(|(_, g)| g.clone())
    })
    .flatten();
    game.is_some_and(|g| flagcore::is_game(zone, arena, &g))
}

/// After modules ran: ends a flag game whose module stopped running it, and
/// brings the arena's module commands in line with the running versions.
fn settle(zone: &mut Zone, arena: ArenaId) {
    let Some(k) = key(zone) else { return };
    let (lost_flags, commands) = ZONES.with(|z| {
        let mut z = z.borrow_mut();
        let Some(zl) = z.get_mut(&k) else {
            return (false, None);
        };
        let mods = zl.arenas.get(&arena);
        let lost = zl.flag_owner.get(&arena).is_some_and(|(m, _)| {
            mods.and_then(|m2| m2.get(m))
                .is_none_or(|r| r.engine.flag_game().is_none())
        });
        if lost {
            zl.flag_owner.remove(&arena);
        }
        let now: ModuleCommands = mods
            .map(|m| {
                m.iter()
                    .map(|(n, r)| {
                        let list = r
                            .engine
                            .commands()
                            .into_iter()
                            .map(|(c, help)| {
                                let level = r.engine.command_level(&c);
                                (c, (help, level))
                            })
                            .collect::<BTreeMap<_, _>>();
                        (n.clone(), list)
                    })
                    .filter(|(_, c)| !c.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let old = zl.commands.get(&arena).cloned().unwrap_or_default();
        let changed = (now != old).then(|| {
            zl.commands.insert(arena, now.clone());
            now
        });
        (lost, changed)
    });
    if lost_flags {
        flagcore::replace_game(zone, arena, None);
    }
    if let (Some(cmds), Some(me)) = (commands, owner(zone)) {
        zone.commands.remove_owner_in_arena(me, arena);
        let scripts_only = owner_only(&cmds);
        for (module, list) in cmds {
            for (name, (help, level)) in list {
                // a zone module's command replaces an owner script's
                if owner_script_of(&module).is_some() && !scripts_only.contains(&name) {
                    continue;
                }
                let (m, n) = (module.clone(), name.clone());
                let help = (!help.is_empty()).then_some(help.as_str());
                // a levelled command is listed only to players at its level
                let gate = level.map(|need| -> crate::commands::CommandGate {
                    Arc::new(move |z: &mut Zone, p: PlayerId| level_in(z, arena, p) >= need)
                });
                zone.commands.add_gated(
                    me,
                    &name,
                    Some(arena),
                    help,
                    Arc::new(move |z: &mut Zone, inv: &Invocation<'_>| {
                        run_command(z, inv, &m, &n);
                    }),
                    gate,
                );
            }
        }
    }
}

fn run_command(zone: &mut Zone, inv: &Invocation<'_>, module: &str, name: &str) {
    let Some(arena) = inv.arena else { return };
    let Some(from) = player_value(zone, inv.sender) else {
        return;
    };
    one(zone, arena, module, |e, now| {
        e.command(name, from.clone(), inv.params, now)
    });
}

/// The flag game of a module that took the arena's flags (`flags.take`).
struct LuaFlags {
    module: String,
    count: u16,
}

impl FlagGame for LuaFlags {
    fn init(&self, zone: &mut Zone, arena: ArenaId) {
        flagcore::set_carry_mode(zone, arena, CARRY_ALL);
        flagcore::reserve_flags(zone, arena, usize::from(self.count));
    }

    fn flag_touch(&self, zone: &mut Zone, arena: ArenaId, player: PlayerId, fid: usize) {
        let (Some(p), Some(f)) = (
            player_value(zone, player),
            flagcore::get_flag(zone, arena, fid),
        ) else {
            return;
        };
        let flag = flag_view(fid, &f).value();
        let allowed = one(zone, arena, &self.module, |e, now| {
            e.flag_touch(p.clone(), flag.clone(), now)
        })
        .is_none_or(|v| v.first() != Some(&Value::Bool(false)));
        if allowed {
            flagcore::set_flag(zone, arena, fid, FlagInfo::carried(player));
        }
    }

    fn cleanup(
        &self,
        zone: &mut Zone,
        arena: ArenaId,
        fid: usize,
        reason: Cleanup,
        carrier: PlayerId,
        freq: i16,
    ) {
        // A kill passes the flags to the killer, as the game's clients show
        // it; `on_flag_lost` reported that one.
        if reason == Cleanup::KillNormal {
            return;
        }
        let Some(pos) = zone.players.get(carrier).map(|p| p.pos) else {
            return;
        };
        let f = FlagInfo::on_map(pos.x.clamp(0, 16383) / 16, pos.y.clamp(0, 16383) / 16, freq);
        flagcore::set_flag(zone, arena, fid, f);
        fire_drop(zone, arena, carrier, fid, reason);
    }
}

fn drop_reason(reason: Cleanup) -> &'static str {
    match reason {
        Cleanup::KillNormal | Cleanup::KillTk | Cleanup::KillCantCarry | Cleanup::KillFake => {
            "death"
        }
        Cleanup::ShipChange => "ship",
        Cleanup::FreqChange => "freq",
        Cleanup::LeftArena => "leave",
        Cleanup::Dropped | Cleanup::InSafe | Cleanup::Other => "drop",
    }
}

fn fire_drop(zone: &mut Zone, arena: ArenaId, carrier: PlayerId, fid: usize, reason: Cleanup) {
    let Some(p) = player_value(zone, carrier) else {
        return;
    };
    let flag = flagcore::get_flag(zone, arena, fid).map_or_else(
        || FlagView {
            id: fid as u16,
            ..FlagView::default()
        },
        |f| flag_view(fid, &f),
    );
    let args = [p, flag.value(), Value::str(drop_reason(reason))];
    each(zone, arena, None, None, |e, now| {
        e.fire("flag.drop", &args, now)
    });
}

/// The native capability the Lua host's ledger calls (`wallet`, `items`)
/// offer to feature bundles, and its version.
pub const LEDGER_CAPABILITY: &str = "ledger";
/// See [`LEDGER_CAPABILITY`].
pub const LEDGER_VERSION: u32 = 1;

/// Reloads module `name` in `arena` from `source` as an arena owner's
/// script (zone-link), so the host fills and calls it as one; `false` when
/// it is not running there. For tests of the owner-script API on a
/// module the test controls; the zone runs an arena's own owner scripts
/// from its records ([`sync_owner`]).
#[doc(hidden)]
pub fn reload_as_owner_script(zone: &mut Zone, arena: ArenaId, name: &str, source: &str) -> bool {
    // its first call knows whether another arena shares the points, as a
    // script the zone starts does
    with_lua(zone, |zl| {
        zl.owner_runs.entry(arena).or_default();
    });
    refresh_points_shared(zone, Some(arena));
    let now = now_ms(zone);
    with_zone(zone, |zl| {
        let Some(r) = zl.arenas.get_mut(&arena).and_then(|m| m.get_mut(name)) else {
            return false;
        };
        r.engine.shared().borrow_mut().owner_script = true;
        r.engine
            .reload(source.as_bytes(), BTreeMap::new(), now)
            .result
            .is_ok()
    })
    .unwrap_or(false)
}

/// How often each running arena's owner scripts are brought in line with
/// what lets them run, in ticks (100 ms): a record suspended or archived,
/// or owner scripts turned off, stops them within that.
pub const OWNER_CHECK: u64 = TICKS_PER_SECOND / 10;

/// The key an owner script runs under among its arena's modules: no module
/// name has an `@`.
fn owner_key(script: &str) -> String {
    format!("@{script}")
}

/// The script an owner script's key names; `None` for a module.
fn owner_script_of(key: &str) -> Option<&str> {
    key.strip_prefix('@')
}

/// Seconds since 1970-01-01 UTC, for the script log.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Whether this zone runs owner scripts: the `lua` module is loaded.
pub fn runs_owner_scripts(zone: &Zone) -> bool {
    key(zone).is_some()
}

/// What `?ownerscripts` holds stopped: the zone's owner scripts, and the
/// arenas named one by one (lower case), each with whether zone-wide staff
/// stopped it (then only zone-wide staff may restart it). It only stops
/// scripts, never runs one that anything else keeps off, and it is not
/// kept: a restart goes back to the configuration (`[Arenas] OwnerScripts`).
#[derive(Default)]
struct OwnerSwitch {
    zone_off: bool,
    arenas_off: BTreeMap<String, bool>,
}

/// Whether `?ownerscripts` holds the owner scripts of the arena `name`
/// stopped: for the whole zone, or for that arena.
pub fn owner_scripts_switched_off(zone: &Zone, name: &str) -> bool {
    zone.res
        .get::<OwnerSwitch>()
        .is_some_and(|s| s.zone_off || s.arenas_off.contains_key(&name.to_ascii_lowercase()))
}

/// Whether owner scripts are on for the zone, and `ScriptStoreMaxBytes`.
fn owner_policy(zone: &Zone) -> (bool, u64) {
    let (p, _) = crate::modules::arenaown::owner_policy(zone);
    (p.scripts_on(), p.script_store_max_bytes)
}

/// Whether the record of the arena `name` lets its scripts run: it is
/// `active`, or there is none other than a declined one, so the arena is a
/// zone arena. A zone without arena ownership runs none.
fn record_lets_run(zone: &Zone, name: &str) -> bool {
    use crate::modules::zonelink::arenas::State;
    let Some(own) = zone.res.get::<crate::modules::arenaown::ArenaOwn>() else {
        return false;
    };
    own.book()
        .owner_record(&name.to_ascii_lowercase())
        .is_none_or(|r| r.state == State::Active)
}

/// Reads the owner scripts of `dir` unless they are read already; `false`
/// when they can't be read now (logged), so none of them runs.
fn owner_folder_read(zone: &Zone, dir: &Path) -> bool {
    let known = with_lua(zone, |zl| zl.owner_folders.contains_key(dir)).unwrap_or(false);
    if known {
        return true;
    }
    match crate::modules::arenaown::owner::load_scripts(dir) {
        Ok(scripts) => {
            with_lua(zone, |zl| {
                zl.owner_unreadable.remove(dir);
                zl.owner_folders
                    .insert(dir.to_path_buf(), OwnerFolder::new(scripts));
            });
            true
        }
        Err(e) => {
            let now = now_ms(zone);
            let tell = with_lua(zone, |zl| {
                let last = zl.owner_unreadable.entry(dir.to_path_buf()).or_insert(0);
                let tell = *last == 0 || now.saturating_sub(*last) >= 60_000;
                if tell {
                    *last = now.max(1);
                }
                tell
            })
            .unwrap_or(true);
            if tell {
                tracing::error!(target: "lua", folder = %dir.display(), "can't read the arena's owner scripts: {e}");
            }
            false
        }
    }
}

/// Finds the folder `arena`'s owner scripts are kept in again: it may have
/// one now that it had not (a public arena's, made by a write).
fn owner_folder_found(zone: &mut Zone, arena: ArenaId) {
    let Some(name) = zone.arenas.get(arena).map(|a| a.name.clone()) else {
        return;
    };
    let folder = crate::modules::arenaown::owner::arena_dir(zone, &name);
    with_lua(zone, |zl| {
        zl.owner_runs.entry(arena).or_default().folder = folder;
    });
}

/// `arena` started: its owner scripts that failed are tried again, and the
/// ones that may run start. The public arenas share a folder, and its
/// failed scripts are tried again only when the first of them starts, so
/// one public arena starting never brings back a script that failed in
/// another still running. With owner scripts off, nothing is read.
fn owner_arena_started(zone: &mut Zone, arena: ArenaId) {
    owner_folder_found(zone, arena);
    let (on, _) = owner_policy(zone);
    let folder = with_lua(zone, |zl| {
        let dir = zl.owner_runs.get(&arena).and_then(|r| r.folder.clone())?;
        let shared = zl
            .owner_runs
            .iter()
            .any(|(a, r)| *a != arena && r.folder.as_ref() == Some(&dir));
        (!shared).then_some(dir)
    })
    .flatten();
    if on
        && let Some(dir) = folder
        && owner_folder_read(zone, &dir)
    {
        with_lua(zone, |zl| {
            if let Some(f) = zl.owner_folders.get_mut(&dir) {
                for x in f.scripts.scripts.iter_mut().filter(|x| x.failed) {
                    x.failed = false;
                    f.dirty = true;
                }
            }
        });
    }
    sync_owner(zone, arena);
}

/// Brings `arena`'s owner scripts in line with what lets them run.
pub fn sync_owner(zone: &mut Zone, arena: ArenaId) {
    let (on, max) = owner_policy(zone);
    sync_owner_with(zone, arena, on, max);
}

/// [`sync_owner`], with owner scripts `on` or not and the data's `max`.
fn sync_owner_with(zone: &mut Zone, arena: ArenaId, on: bool, max: u64) {
    let Some(name) = zone.arenas.get(arena).map(|a| a.name.clone()) else {
        return;
    };
    let folder = with_lua(zone, |zl| {
        zl.owner_runs.get(&arena).and_then(|r| r.folder.clone())
    })
    .flatten();
    let may = on && !owner_scripts_switched_off(zone, &name) && record_lets_run(zone, &name);
    // (script, sha256), `game` first, at most the most an arena keeps (a
    // file edited by hand may hold more)
    let mut want: Vec<(String, String)> = Vec::new();
    if let Some(dir) = folder.as_deref()
        && (may || with_lua(zone, |zl| zl.owner_folders.contains_key(dir)).unwrap_or(false))
        && owner_folder_read(zone, dir)
    {
        with_lua(zone, |zl| {
            if let Some(f) = zl.owner_folders.get(dir) {
                f.store.borrow_mut().max = max;
                if may {
                    want = f
                        .scripts
                        .ordered()
                        .into_iter()
                        .filter(|x| x.enabled && !x.failed)
                        .take(crate::modules::zonelink::scripts::MAX_SCRIPTS)
                        .filter_map(|x| Some((x.script.clone(), f.shas.get(&x.script)?.clone())))
                        .collect();
                }
            }
        });
    }
    let running: Vec<(String, Option<String>)> = {
        let Some(k) = key(zone) else { return };
        ZONES.with(|z| {
            z.borrow()
                .get(&k)
                .and_then(|zl| zl.arenas.get(&arena))
                .map(|m| {
                    m.iter()
                        .filter_map(|(n, r)| {
                            owner_script_of(n).map(|s| (s.to_owned(), r.owner.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
    };
    for (script, sha) in &running {
        if !want
            .iter()
            .any(|(s, h)| s == script && Some(h) == sha.as_ref())
        {
            // an orderly stop (disabled, removed or edited) runs its
            // unload; one the host makes (suspended, turned off) doesn't
            let orderly = may
                && folder
                    .as_deref()
                    .is_none_or(|d| owner_script_failed(zone, d, script) != Some(true));
            stop_with(zone, arena, &owner_key(script), orderly);
            with_lua(zone, |zl| {
                if let Some(r) = zl.owner_runs.get_mut(&arena) {
                    r.overruns.forget(script);
                }
            });
        }
    }
    for (script, sha) in want {
        let runs = running
            .iter()
            .any(|(s, h)| *s == script && h.as_ref() == Some(&sha));
        // one that failed while an earlier one loaded (their budget is
        // shared) stays stopped
        if !runs
            && let Some(dir) = folder.as_deref()
            && owner_script_failed(zone, dir, &script) == Some(false)
        {
            start_owner(zone, arena, dir, &script, &sha);
        }
    }
}

/// Whether owner script `script` of the folder `dir` has failed: `None`
/// when the folder holds no such script.
fn owner_script_failed(zone: &Zone, dir: &Path, script: &str) -> Option<bool> {
    with_lua(zone, |zl| {
        zl.owner_folders
            .get(dir)
            .and_then(|f| f.scripts.scripts.iter().find(|x| x.script == script))
            .map(|x| x.failed)
    })
    .flatten()
}

/// Loads the owner script `script` of `arena` from `source`, in a sandbox
/// of its own, with what its arena's scripts share.
fn start_owner(zone: &mut Zone, arena: ArenaId, dir: &Path, script: &str, sha: &str) {
    let Some(k) = key(zone) else { return };
    let name = owner_key(script);
    with_lua(zone, |zl| {
        zl.owner_runs.entry(arena).or_default();
    });
    // its first call knows whether another arena shares the points
    refresh_points_shared(zone, Some(arena));
    // a script loaded already (by a sync its own start set off) goes first
    if running_keys(zone, arena).contains(&name) {
        stop(zone, arena, &name);
    }
    let (limits, store, source) = match with_lua(zone, |zl| {
        let f = zl.owner_folders.get(dir)?;
        let store = f.store.clone();
        let source = f.scripts.get(script)?.source.clone();
        let run = zl.owner_runs.entry(arena).or_default();
        run.overruns.forget(script);
        Some((run.limits.clone(), store, source))
    })
    .flatten()
    {
        Some(x) => x,
        None => return,
    };
    let now = now_ms(zone);
    let mut v = view_for(zone, arena, None, None);
    if v.lock_modules.is_empty() {
        v.lock_modules = owner_lock_modules(zone, &v.cfg, &running_names(zone, arena));
    }
    let mut sh = Shared::default();
    sh.owner_script = true;
    sh.owner_limits = limits;
    sh.owner_store = Some(store);
    fill(&name, &BTreeMap::new(), &mut sh, &v);
    let (engine, step) = Engine::load_with(
        source.as_bytes(),
        BTreeMap::new(),
        Rc::new(RefCell::new(sh)),
        super::owner::limits(super::engine::zone_limits()),
        now,
        None,
    );
    let arena_name = zone
        .arenas
        .get(arena)
        .map(|a| a.name.clone())
        .unwrap_or_default();
    tracing::info!(target: "lua", arena = %arena_name, script, ok = step.result.is_ok(), "owner script started");
    // its load counts against its arena's second as a call does
    let (instructions, wall) = engine.cost();
    let overruns = usize::from(step.result.as_ref().is_err_and(|e| e.class.is_overrun()))
        + step
            .effects
            .iter()
            .filter(|o| matches!(o, Out::HandlerError(c) if c.is_overrun()))
            .count();
    let failing = with_lua(zone, |zl| {
        owner_cost(
            &mut zl.owner_runs,
            arena,
            script,
            now,
            (instructions, wall),
            overruns,
        )
    })
    .unwrap_or_default();
    ZONES.with(|z| {
        z.borrow_mut()
            .entry(k)
            .or_default()
            .arenas
            .entry(arena)
            .or_default()
            .insert(
                name.clone(),
                Running {
                    engine,
                    pack: None,
                    hud: None,
                    bundle_hud: None,
                    store_path: None,
                    lines: VecDeque::new(),
                    log: VecDeque::new(),
                    last_error: None,
                    warnings: Vec::new(),
                    alerted: false,
                    owner: Some(sha.to_owned()),
                },
            );
    });
    apply(
        zone,
        Done {
            arena,
            module: name,
            pack: None,
            step,
        },
    );
    for s in failing {
        if running_keys(zone, arena).contains(&owner_key(&s)) {
            fail_owner(
                zone,
                arena,
                &s,
                "stopped: the arena's scripts went over their budget too often",
            );
        }
    }
}

/// After a call of an owner script: its prints and errors go to the
/// arena's script log, and when it no longer runs (its load failed, or the
/// sandbox stopped it) it has failed.
fn owner_after(zone: &mut Zone, arena: ArenaId, key: &str, lines: &[String], errors: &[String]) {
    let Some(script) = owner_script_of(key) else {
        return;
    };
    note_owner(zone, arena, script, lines.iter().chain(errors));
    // the sandbox stopped it for its overruns, or its load failed (whose
    // error is in the log already)
    let state = with_running(zone, arena, key, |r| {
        (
            r.engine.is_running(),
            r.engine
                .disabled()
                .filter(|f| f.class.is_overrun())
                .map(|f| format!("{}: {}", f.class, f.message)),
        )
    });
    // a script stopped already (its unload's lines) has nothing more
    let Some((running, disabled)) = state else {
        return;
    };
    if running {
        return;
    }
    let why = match disabled {
        Some(f) => format!("stopped: {f}"),
        None => "stopped: it failed to load".to_owned(),
    };
    fail_owner(zone, arena, script, &why);
}

/// Adds `lines` to the script log of `arena`'s folder, as `script`'s.
fn note_owner<'a>(
    zone: &Zone,
    arena: ArenaId,
    script: &str,
    lines: impl Iterator<Item = &'a String>,
) {
    let at = unix_now();
    with_lua(zone, |zl| {
        let Some(dir) = zl.owner_runs.get(&arena).and_then(|r| r.folder.clone()) else {
            return;
        };
        let Some(f) = zl.owner_folders.get_mut(&dir) else {
            return;
        };
        for l in lines {
            f.scripts.note(at, script, l);
            f.dirty = true;
        }
    });
}

/// The owner script `script` of `arena` has failed: it stops, is marked
/// failed until its source changes, it is enabled again or the arena starts
/// again, and the script log says `why`.
fn fail_owner(zone: &mut Zone, arena: ArenaId, script: &str, why: &str) {
    let arena_name = zone
        .arenas
        .get(arena)
        .map(|a| a.name.clone())
        .unwrap_or_default();
    tracing::warn!(target: "lua", arena = %arena_name, script, "owner script failed: {why}");
    note_owner(zone, arena, script, std::iter::once(&why.to_owned()));
    let sharing = with_lua(zone, |zl| {
        let dir = zl.owner_runs.get(&arena).and_then(|r| r.folder.clone())?;
        let f = zl.owner_folders.get_mut(&dir)?;
        let x = f.scripts.scripts.iter_mut().find(|x| x.script == script)?;
        x.failed = true;
        f.dirty = true;
        Some(
            zl.owner_runs
                .iter()
                .filter(|(a, r)| **a != arena && r.folder.as_ref() == Some(&dir))
                .map(|(a, _)| *a)
                .collect::<Vec<_>>(),
        )
    })
    .flatten()
    .unwrap_or_default();
    stop_with(zone, arena, &owner_key(script), false);
    // a public arena's failed script stops in the others now too: they
    // share its folder, and so its log line
    for a in sharing {
        if running_keys(zone, a).contains(&owner_key(script)) {
            stop_with(zone, a, &owner_key(script), false);
        }
    }
}

/// Counts the `cost` (instructions, wall-clock time) of an owner script's
/// call or load against its arena's second, and its own `overrun` (a call
/// over its budget, memory or time) with the rest: the scripts that reach
/// [`oss_sandbox::OVERRUNS_TO_DISABLE`] overruns by it, to fail.
fn owner_cost(
    runs: &mut HashMap<ArenaId, OwnerRun>,
    arena: ArenaId,
    script: &str,
    now: u64,
    cost: (u64, std::time::Duration),
    overruns: usize,
) -> Vec<String> {
    let run = runs.entry(arena).or_default();
    let over = run
        .second
        .count(now, script, cost.0, cost.1)
        .unwrap_or_default();
    let mut failed = Vec::new();
    // each overrun of the call is one; a call that only took the second
    // over its budget, one, as is every other script that ran in it
    let mine = if overruns > 0 {
        overruns
    } else {
        usize::from(over.iter().any(|s| s == script))
    };
    let mut fail = |s: &str| {
        if run.overruns.record(s, now) && !failed.iter().any(|f| f == s) {
            failed.push(s.to_owned());
        }
    };
    for _ in 0..mine {
        fail(script);
    }
    for s in over.iter().filter(|s| *s != script) {
        fail(s);
    }
    failed
}

/// The zone fell behind: the owner scripts of the running arena whose
/// scripts took the most wall-clock time this second or the last stop,
/// each failed. Logged once for the arena.
fn shed_owner_scripts(zone: &mut Zone) {
    let Some(k) = key(zone) else { return };
    let now = now_ms(zone);
    let costliest = ZONES.with(|z| {
        let z = z.borrow();
        let zl = z.get(&k)?;
        zl.arenas
            .iter()
            .filter(|(_, m)| m.keys().any(|n| owner_script_of(n).is_some()))
            .filter_map(|(a, _)| {
                let second = &zl.owner_runs.get(a)?.second;
                second.sheddable(now).then(|| (*a, second.cost(now)))
            })
            .max_by_key(|(_, (i, w))| (*w, *i))
            .map(|(a, _)| a)
    });
    let Some(arena) = costliest else {
        tracing::debug!(target: "lua", "the zone can't keep up, and no arena's owner scripts cost enough to stop");
        return;
    };
    let arena_name = zone
        .arenas
        .get(arena)
        .map(|a| a.name.clone())
        .unwrap_or_default();
    tracing::warn!(target: "lua", arena = %arena_name, "the zone can't keep up: stopping the arena's owner scripts");
    for key in running_keys(zone, arena) {
        if let Some(script) = owner_script_of(&key) {
            fail_owner(zone, arena, script, "stopped: the zone could not keep up");
        }
    }
}

/// The owner scripts of `dir` whole, to write to its `scripts.json`, when
/// their log, a script's `failed` or their data changed since the file was
/// last written, or when its last write failed: each is then taken as
/// written. A failed write is logged, the first time and then once every
/// [`super::owner::RETRY_MAX_MS`] while they keep failing, and the
/// recovery once. With `wait`, a folder whose writes keep failing is
/// written again only once its retry is due ([`super::owner::retry_delay_ms`]).
fn owner_snapshot(
    zone: &Zone,
    dir: &Path,
    wait: bool,
) -> Option<crate::modules::zonelink::scripts::Scripts> {
    let now = now_ms(zone);
    // whether a write is under way is read first: one that fails after it
    // is then seen as failed below, never taken for a write that went well
    let pending = super::owner::pending(dir);
    let failed = super::owner::take_failed(dir);
    with_lua(zone, |zl| {
        let Some(f) = zl.owner_folders.get_mut(dir) else {
            if let Some(e) = &failed {
                tracing::error!(target: "lua", folder = %dir.display(), "can't write the arena's owner scripts: {e}");
            }
            return None;
        };
        if let Some(e) = &failed {
            f.dirty = true;
            f.in_flight = false;
            f.failures = f.failures.saturating_add(1);
            f.retry_at = now.saturating_add(super::owner::retry_delay_ms(f.failures));
            if f.failures == 1 || now.saturating_sub(f.told) >= super::owner::RETRY_MAX_MS {
                f.told = now;
                tracing::error!(target: "lua", folder = %dir.display(), failures = f.failures, "can't write the arena's owner scripts: {e}");
            }
        } else if f.in_flight && !pending {
            f.in_flight = false;
            if f.failures > 0 {
                tracing::info!(target: "lua", folder = %dir.display(), failures = f.failures, "the arena's owner scripts are written again");
                f.failures = 0;
                f.retry_at = 0;
            }
        }
        if wait && now < f.retry_at {
            return None;
        }
        let mut store = f.store.borrow_mut();
        if !f.dirty && !store.dirty {
            return None;
        }
        f.dirty = false;
        store.dirty = false;
        f.in_flight = true;
        let mut whole = f.scripts.clone();
        whole.data = store.data().clone();
        Some(whole)
    })
    .flatten()
}

/// The owner scripts of `dir` as the zone holds them, when it does: their
/// file with what the running scripts wrote since, kept or not yet.
pub fn owner_scripts_held(
    zone: &Zone,
    dir: &Path,
) -> Option<crate::modules::zonelink::scripts::Scripts> {
    with_lua(zone, |zl| {
        let f = zl.owner_folders.get(dir)?;
        let mut whole = f.scripts.clone();
        whole.data = f.store.borrow().data().clone();
        Some(whole)
    })
    .flatten()
}

/// Writes what the owner scripts of `dir` changed to its `scripts.json`
/// now, and waits for any write of it under way: a script op reads the file
/// only after this, so it never misses or overwrites what the scripts
/// wrote. On an error nothing is taken as written, so it is written again
/// later, and the op reads nothing.
pub fn flush_owner_scripts(zone: &Zone, dir: &Path) -> Result<(), String> {
    // a write of the folder waiting or under way is made or ended first,
    // here: one that failed (now or before) is seen by the snapshot below,
    // which then takes every change as not yet written
    let _ = super::owner::write_now(dir, None);
    let whole = owner_snapshot(zone, dir, false);
    let result = super::owner::write_now(dir, whole);
    if let Err(e) = &result {
        tracing::error!(target: "lua", folder = %dir.display(), "can't write the arena's owner scripts: {e}");
        with_lua(zone, |zl| {
            if let Some(f) = zl.owner_folders.get_mut(dir) {
                f.dirty = true;
            }
        });
    }
    result
}

/// Writes what the owner scripts of `dir` changed to its `scripts.json` off
/// the game thread; a write that fails is told at the next, which writes
/// them again whole.
fn flush_owner_later(zone: &Zone, dir: &Path) {
    if let Some(whole) = owner_snapshot(zone, dir, true) {
        super::owner::write_later(dir.to_path_buf(), whole);
    }
}

/// A script op wrote `written` as the owner scripts of `dir`: the zone
/// holds them now, the data the running scripts share among them, and each
/// running arena's scripts are brought in line.
pub fn owner_scripts_written(
    zone: &mut Zone,
    dir: &Path,
    written: &crate::modules::zonelink::scripts::Scripts,
) {
    if key(zone).is_none() {
        return;
    }
    with_lua(zone, |zl| {
        if let Some(f) = zl.owner_folders.get_mut(dir) {
            let mut scripts = written.clone();
            let data = std::mem::take(&mut scripts.data);
            f.set_scripts(scripts);
            f.store.borrow_mut().replace(data);
            // the file was written whole: nothing waits to be retried
            f.failures = 0;
            f.retry_at = 0;
        }
    });
    let arenas =
        with_lua(zone, |zl| zl.owner_runs.keys().copied().collect::<Vec<_>>()).unwrap_or_default();
    for a in arenas {
        owner_folder_found(zone, a);
        sync_owner(zone, a);
    }
}

/// The host's owner-script work at a tick: shedding when the zone has
/// fallen behind, each arena's scripts brought in line every
/// [`OWNER_CHECK`] ticks, and what they wrote kept once a second.
fn owner_tick(zone: &mut Zone) {
    let now = zone.now().0;
    // what is due, by when it last ran, so a zone that skips ticks still
    // checks and writes
    let (shed, check, flush) = with_lua(zone, |zl| {
        let check = now.saturating_sub(zl.owner_checked) >= OWNER_CHECK;
        if check {
            zl.owner_checked = now;
        }
        let flush = now.saturating_sub(zl.owner_flushed) >= TICKS_PER_SECOND;
        if flush {
            zl.owner_flushed = now;
        }
        (zl.pace.tick(now), check, flush)
    })
    .unwrap_or_default();
    if shed {
        shed_owner_scripts(zone);
    }
    if check {
        // only arenas with a folder of scripts, or a script running, have
        // anything to bring in line: a zone without owner scripts reads no
        // policy here
        let arenas = with_lua(zone, |zl| {
            zl.owner_runs
                .iter()
                .filter(|(a, r)| {
                    r.folder.is_some()
                        || zl
                            .arenas
                            .get(a)
                            .is_some_and(|m| m.keys().any(|n| owner_script_of(n).is_some()))
                })
                .map(|(a, _)| *a)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
        if !arenas.is_empty() {
            let (on, max) = owner_policy(zone);
            for a in arenas {
                sync_owner_with(zone, a, on, max);
            }
        }
    }
    if flush {
        refresh_points_shared(zone, None);
        let dirs = with_lua(zone, |zl| {
            zl.owner_folders.keys().cloned().collect::<Vec<_>>()
        })
        .unwrap_or_default();
        for d in dirs {
            flush_owner_later(zone, &d);
        }
    }
}

/// Modules held stopped by [`hold_module`], by name.
#[derive(Default)]
struct Held(std::collections::BTreeSet<String>);

/// Stops module `name` in every arena and keeps it from starting again,
/// whatever the arenas' configuration says, until [`release_module`]. The
/// features store holds a module whose rollback failed, as zone-link
/// requires; the hold is not stored, so the store holds it again at start
/// while the zone is blocked.
pub fn hold_module(zone: &mut Zone, name: &str) {
    zone.res.get_or_default::<Held>().0.insert(name.to_owned());
    tracing::warn!(target: "lua", module = name, "held stopped");
    for arena in zone.arenas.ids() {
        if running_names(zone, arena).iter().any(|n| n == name) {
            stop(zone, arena, name);
        }
    }
}

/// The modules [`hold_module`] holds now, by name.
pub fn held_modules(zone: &Zone) -> Vec<String> {
    zone.res
        .get::<Held>()
        .map(|h| h.0.iter().cloned().collect())
        .unwrap_or_default()
}

/// Ends [`hold_module`] for `name`: it starts again in each arena whose
/// configuration lists it.
pub fn release_module(zone: &mut Zone, name: &str) {
    let held = zone.res.get_mut::<Held>().is_some_and(|h| h.0.remove(name));
    if held {
        for arena in zone.arenas.ids() {
            sync(zone, arena, false);
        }
    }
}

/// Tells the operator when the module `name` starts in an arena with a
/// record whose owner set keys in the module's section (zone-link 0.27.0,
/// Locked settings). The section was not locked while the module did not
/// run there, so an owner may have written into it with `OwnerSettings =
/// all`; the feature ops that add a module clear it first, but a module
/// named in the arena by hand does not. The keys stay until the operator
/// takes them out.
fn owner_section_held(zone: &Zone, arena: ArenaId, name: &str) {
    let Some(a) = zone.arenas.get(arena) else {
        return;
    };
    if !crate::modules::arenaown::has_record(zone, &a.basename) {
        return;
    }
    // the owner's files are in the folder of the arena's base name
    let keys = crate::modules::arenaown::owner::section_keys(zone, &a.basename, name);
    if keys.is_empty() {
        return;
    }
    tracing::warn!(
        target: "lua",
        arena = %a.name,
        module = name,
        keys = %keys.join(","),
        "the module started in an owner's arena whose owner set keys in its section \
         while it did not run there, and it reads them: take them out of the arena's \
         owner.json and owner.conf, or add the module with a feature op, which clears them"
    );
}

/// Starts or reloads `name` in `arena` from disk.
fn start(zone: &mut Zone, arena: ArenaId, name: &str, pack: Option<String>) {
    if zone.res.get::<Held>().is_some_and(|h| h.0.contains(name)) {
        tracing::warn!(target: "lua", module = name, "not started: held stopped");
        return;
    }
    let Some(k) = key(zone) else { return };
    let Some(arena_name) = zone.arenas.get(arena).map(|a| a.name.clone()) else {
        return;
    };
    let dir = global_dir(zone, "Directory", "lua").join(name);
    let (source, files) = match read_module(&dir) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(target: "lua", arena = %arena_name, module = name, dir = %dir.display(), error = %e, "can't read the module");
            return;
        }
    };
    let manifest = read_manifest(zone, &dir, name);
    let hud = manifest
        .as_ref()
        .and_then(|m| m.as_ref().ok())
        .and_then(|m| m.hud.clone());
    let bundle_hud = crate::modules::features::ops::module_pack(zone, &arena_name, name);
    // the zone's pack for the module, else the manifest's
    let pack = pack.or_else(|| {
        manifest
            .as_ref()
            .and_then(|m| m.as_ref().ok())
            .and_then(|m| m.pack.clone())
    });
    let now = now_ms(zone);
    let existing = ZONES.with(|z| {
        z.borrow()
            .get(&k)
            .and_then(|zl| zl.arenas.get(&arena))
            .is_some_and(|m| m.contains_key(name))
    });
    if !existing {
        owner_section_held(zone, arena, name);
    }
    // NPC access (0.10.0) is read as the module loads; a reload reads it
    // again, its handles begun anew
    let admitted = npc_admission(zone, arena, name, &dir);
    let mut v = view_for(zone, arena, None, Some(name));
    // the arena's NPC world as the running modules use it (the old version
    // of this one among them, whose unload reads it), and as the new
    // version will if admitted, whether or not it is (#594)
    let mut packs = npc_packs(zone, arena);
    if let Some(a) = &admitted {
        packs.extend(a.usable.iter().cloned());
    }
    if !packs.is_empty() {
        v.npc = Some(npc_arena(zone, arena, &v.players, &packs));
    }
    let admitted = admitted.map(|a| Rc::new(RefCell::new(a)));
    if existing {
        let step = ZONES.with(|z| {
            let mut z = z.borrow_mut();
            let r = z.get_mut(&k)?.arenas.get_mut(&arena)?.get_mut(name)?;
            // the old version's `module.unload` answers from its own NPC
            // view: brought up to date first, as before any call (#594)
            refresh(name, r, &v);
            let leaving = {
                let sh = r.engine.shared();
                let mut sh = sh.borrow_mut();
                // the old version's spawners don't hold numbers or count
                // against the limit while the new one loads: they stop first
                // if it loads
                let leaving = sh
                    .npc
                    .as_ref()
                    .map(|o| o.borrow_mut().leave_spawners())
                    .unwrap_or_default();
                let was = std::mem::replace(&mut sh.npc, admitted);
                sh.npc_old = was;
                leaving
            };
            refresh(name, r, &v);
            let step = r.engine.reload_with(&source, files, now, manifest);
            let was = r.engine.shared().borrow_mut().npc_old.take();
            // A failed reload keeps the running version, and its pack and
            // NPC handles; the version that ends (the old one, or the one
            // that failed) has its spawners stopped
            let ended = if step.result.is_ok() {
                r.pack = pack.clone();
                r.hud = hud;
                r.bundle_hud = bundle_hud;
                r.warnings.clear();
                was
            } else {
                if let Some(old) = &was {
                    old.borrow_mut().keep_spawners();
                }
                std::mem::replace(&mut r.engine.shared().borrow_mut().npc, was)
            };
            Some((step, r.pack.clone(), ended, leaving))
        });
        if let Some((mut step, pack, ended, leaving)) = step {
            tracing::info!(target: "lua", arena = %arena_name, module = name, ok = step.result.is_ok(), "reloaded");
            // a failed version's spawns and actions name its own handles,
            // and the old version's view is back
            if step.result.is_err() {
                step.effects.retain(|e| !e.is_npc_change());
            }
            // like its commands and flags, the old version's HUD state goes;
            // the new one sets its own
            if step.result.is_ok() {
                with_zone(zone, |zl| {
                    zl.drop_hud(arena, name);
                });
            }
            let ok = step.result.is_ok();
            // the old version's spawners stop before the new one's start, so
            // the world never holds both: those its unload stopped, and the
            // rest
            if ok {
                let (first, rest): (Vec<Out>, Vec<Out>) =
                    std::mem::take(&mut step.effects).into_iter().partition(
                        |e| matches!(e, Out::NpcSpawnerStop { number } if leaving.contains(number)),
                    );
                for out in first {
                    with_zone(zone, |zl| {
                        zl.later.push(Later {
                            arena,
                            module: name.to_owned(),
                            view: std::rc::Weak::new(),
                            player: None,
                            out,
                        });
                    });
                }
                step.effects = rest;
                if let Some(view) = &ended {
                    stop_spawners(zone, arena, name, view);
                }
            }
            apply(
                zone,
                Done {
                    arena,
                    module: name.to_owned(),
                    pack,
                    step,
                },
            );
            // a version that failed to load started none, but its numbers go
            if let Some(view) = ended.filter(|_| !ok) {
                stop_spawners(zone, arena, name, &view);
            }
        }
        return;
    }
    let store_path = (safe_part(&arena_name)).then(|| {
        global_dir(zone, "StoreDirectory", "data/lua")
            .join(&arena_name)
            .join(format!("{name}.json"))
    });
    let mut sh = Shared::default();
    sh.store = load_store(store_path.as_deref());
    sh.npc = admitted;
    fill(name, &BTreeMap::new(), &mut sh, &v);
    let (engine, mut step) = Engine::load_with(
        &source,
        files,
        Rc::new(RefCell::new(sh)),
        super::engine::zone_limits(),
        now,
        manifest,
    );
    // a module that failed to load spawns nothing, and starts no spawner
    if step.result.is_err() {
        step.effects.retain(|e| !e.is_npc_change());
        let view = engine.shared().borrow().npc.clone();
        if let Some(view) = view {
            view.borrow_mut().stop_spawners();
        }
    }
    tracing::info!(target: "lua", arena = %arena_name, module = name, ok = step.result.is_ok(), "started");
    ZONES.with(|z| {
        z.borrow_mut()
            .entry(k)
            .or_default()
            .arenas
            .entry(arena)
            .or_default()
            .insert(
                name.to_owned(),
                Running {
                    engine,
                    pack: pack.clone(),
                    hud,
                    bundle_hud,
                    store_path,
                    lines: VecDeque::new(),
                    log: VecDeque::new(),
                    last_error: None,
                    warnings: Vec::new(),
                    alerted: false,
                    owner: None,
                },
            );
    });
    apply(
        zone,
        Done {
            arena,
            module: name.to_owned(),
            pack,
            step,
        },
    );
}

/// Stops `name` in `arena`: its `module.unload` handlers run, its data is
/// saved, and it is dropped.
fn stop(zone: &mut Zone, arena: ArenaId, name: &str) {
    stop_with(zone, arena, name, true);
}

/// Stops module `name` in `arena`, its `module.unload` run only with
/// `unload`: an owner script the host stops (failed, shed, its arena
/// suspended or owner scripts turned off) gets no further call.
fn stop_with(zone: &mut Zone, arena: ArenaId, name: &str, unload: bool) {
    let Some(k) = key(zone) else { return };
    let now = now_ms(zone);
    let mut v = view_for(zone, arena, None, Some(name));
    // its unload reads its NPC view brought up to date (#594)
    let packs = npc_packs(zone, arena);
    if !packs.is_empty() {
        v.npc = Some(npc_arena(zone, arena, &v.players, &packs));
    }
    let taken = ZONES.with(|z| {
        z.borrow_mut()
            .get_mut(&k)
            .and_then(|zl| zl.arenas.get_mut(&arena))
            .and_then(|m| m.remove(name))
    });
    if let Some(mut r) = taken {
        if unload {
            refresh(name, &r, &v);
            let step = r.engine.unload(now);
            apply(
                zone,
                Done {
                    arena,
                    module: name.to_owned(),
                    pack: r.pack.clone(),
                    step,
                },
            );
        }
        save_store(&r);
        let used = r.engine.shared().borrow().used_ledger;
        let view = r.engine.shared().borrow().npc.clone();
        if let Some(view) = view {
            stop_spawners(zone, arena, name, &view);
        }
        if used && !r.alerted {
            let arena_name = zone.arenas.get(arena).map(|a| a.name.clone());
            staff_alert(
                zone,
                name,
                Alert::Stop,
                &format!(
                    "Lua module {name} in {} stopped (unloaded); it pays or charges players",
                    arena_name.unwrap_or_default()
                ),
            );
        }
    }
    // after its last effects: nothing it did may bring its state back
    with_zone(zone, |zl| {
        zl.drop_hud(arena, name);
    });
    // its commands go and the flags come back: without its unload, no
    // apply does this for it
    if !unload {
        settle(zone, arena);
    }
}

/// The modules running in `arena`, owner scripts left out.
fn running_names(zone: &Zone, arena: ArenaId) -> Vec<String> {
    running_keys(zone, arena)
        .into_iter()
        .filter(|n| owner_script_of(n).is_none())
        .collect()
}

/// Everything running in `arena`, modules and owner scripts.
fn running_keys(zone: &Zone, arena: ArenaId) -> Vec<String> {
    let Some(k) = key(zone) else {
        return Vec::new();
    };
    ZONES.with(|z| {
        z.borrow()
            .get(&k)
            .and_then(|zl| zl.arenas.get(&arena))
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    })
}

/// Brings `arena`'s modules in line with its configuration; with `reload`,
/// running ones reload from disk too.
fn sync(zone: &mut Zone, arena: ArenaId, reload: bool) {
    let Some(a) = zone.arenas.get(arena) else {
        return;
    };
    let wanted = parse_modules(a.cfg.get("Lua", "Modules").unwrap_or(""));
    let running = running_names(zone, arena);
    for name in &running {
        if !wanted.contains_key(name) {
            stop(zone, arena, name);
        }
    }
    for (name, pack) in wanted {
        if reload || !running.contains(&name) {
            start(zone, arena, &name, pack);
        }
    }
}

fn stop_all(zone: &mut Zone, arena: ArenaId) {
    for name in running_keys(zone, arena) {
        stop(zone, arena, &name);
    }
    // the arena's scripts' last log lines and data are kept
    let folder = with_zone(zone, |zl| {
        zl.owner_runs.remove(&arena).and_then(|r| r.folder)
    })
    .flatten();
    if let Some(dir) = folder {
        let kept = flush_owner_scripts(zone, &dir).is_ok();
        // a folder not written yet stays, to be written at the next second
        with_zone(zone, |zl| {
            if kept
                && !zl
                    .owner_runs
                    .values()
                    .any(|r| r.folder.as_ref() == Some(&dir))
            {
                zl.owner_folders.remove(&dir);
            }
        });
    }
    hud::arena_gone(zone, arena);
    if let Some(k) = key(zone) {
        ZONES.with(|z| {
            if let Some(zl) = z.borrow_mut().get_mut(&k) {
                zl.arenas.remove(&arena);
                zl.hud.retain(|(a, _), _| *a != arena);
                zl.regions.remove(&arena);
                zl.marks.retain(|(a, _), _| *a != arena);
            }
        });
    }
}

fn on_arena(zone: &mut Zone, ev: &ArenaAction) {
    match ev.action {
        ArenaActionKind::Create => {
            sync(zone, ev.arena, false);
            owner_arena_started(zone, ev.arena);
        }
        ArenaActionKind::ConfChanged => {
            sync(zone, ev.arena, true);
            owner_folder_found(zone, ev.arena);
            sync_owner(zone, ev.arena);
        }
        ArenaActionKind::Destroy => stop_all(zone, ev.arena),
        _ => {}
    }
}

fn on_player(zone: &mut Zone, ev: &PlayerAction) {
    let Some(arena) = ev.arena else { return };
    if ev.action == Action::LeaveArena {
        hud::left(zone, arena, ev.player);
    }
    let Some(p) = player_value(zone, ev.player) else {
        return;
    };
    match ev.action {
        Action::EnterArena => {
            with_zone(zone, |zl| zl.dead.remove(&ev.player));
            each(zone, arena, None, None, |e, now| {
                e.fire("player.enter", std::slice::from_ref(&p), now)
            });
            if zone
                .players
                .get(ev.player)
                .is_some_and(|pl| !pl.ship.is_spec())
            {
                spawn(zone, arena, ev.player);
            }
        }
        Action::LeaveArena => {
            with_zone(zone, |zl| {
                zl.dead.remove(&ev.player);
                zl.forget_hud(arena, ev.player);
            });
            each(zone, arena, None, Some(ev.player), |e, now| {
                e.fire("player.leave", std::slice::from_ref(&p), now)
            });
            if players(zone, arena, Some(ev.player)).is_empty() {
                each(zone, arena, None, Some(ev.player), |e, now| {
                    e.fire("arena.empty", &[], now)
                });
            }
            // per-player data is read again when they are back
            if let Some(name) = zone
                .players
                .get(ev.player)
                .map(|p| p.name.to_ascii_lowercase())
            {
                with_zone(zone, |zl| {
                    for ps in zl.pstores.values() {
                        let mut ps = ps.borrow_mut();
                        if !ps.dirty.contains(&name) {
                            ps.data.remove(&name);
                        }
                    }
                });
            }
        }
        _ => {}
    }
}

/// Fires `player.spawn` for a player in play in a ship.
fn spawn(zone: &mut Zone, arena: ArenaId, player: PlayerId) {
    let Some(p) = player_value(zone, player) else {
        return;
    };
    each(zone, arena, None, None, |e, now| {
        e.fire("player.spawn", std::slice::from_ref(&p), now)
    });
}

fn on_ship_freq(zone: &mut Zone, ev: &ShipFreqChange) {
    let Some(p) = player_value(zone, ev.player) else {
        return;
    };
    if ev.ship != ev.old_ship {
        with_zone(zone, |zl| zl.dead.remove(&ev.player));
        let old = Value::Number(f64::from(ev.old_ship.0.min(8)));
        let args = [p.clone(), old];
        each(zone, ev.arena, None, None, |e, now| {
            e.fire("player.ship", &args, now)
        });
    }
    if ev.freq != ev.old_freq {
        let args = [p, Value::Number(f64::from(ev.old_freq))];
        each(zone, ev.arena, None, None, |e, now| {
            e.fire("player.freq", &args, now)
        });
    }
    if ev.old_ship.is_spec() && !ev.ship.is_spec() {
        spawn(zone, ev.arena, ev.player);
    }
}

fn on_region(zone: &mut Zone, ev: &RegionChange) {
    let in_play = zone
        .players
        .get(ev.player)
        .is_some_and(|p| p.arena == Some(ev.arena) && !p.ship.is_spec());
    if !in_play {
        return;
    }
    let Some(name) = mapdata::arena_map(zone, ev.arena)
        .and_then(|m| m.regions.get(ev.region))
        .map(|r| r.name.clone())
    else {
        return;
    };
    let Some(p) = player_value(zone, ev.player) else {
        return;
    };
    let event = if ev.entering {
        "region.enter"
    } else {
        "region.leave"
    };
    let args = [p, Value::str(&name)];
    each(zone, ev.arena, None, None, |e, now| {
        e.fire(event, &args, now)
    });
}

fn on_flag_gain(zone: &mut Zone, ev: &FlagGain) {
    let (Some(p), Some(f)) = (
        player_value(zone, ev.player),
        flagcore::get_flag(zone, ev.arena, ev.fid),
    ) else {
        return;
    };
    let args = [p, flag_view(ev.fid, &f).value()];
    each(zone, ev.arena, None, None, |e, now| {
        e.fire("flag.pickup", &args, now)
    });
}

fn on_flag_lost(zone: &mut Zone, ev: &FlagLost) {
    // A module's own flag game reports a drop once it has placed the flag.
    let lua_game = with_zone(zone, |zl| zl.flag_owner.contains_key(&ev.arena)).unwrap_or(false);
    if lua_game && ev.reason != Cleanup::KillNormal {
        return;
    }
    fire_drop(zone, ev.arena, ev.player, ev.fid, ev.reason);
}

fn ball_args(zone: &Zone, arena: ArenaId, player: PlayerId, ball: usize) -> Option<[Value; 2]> {
    let p = player_value(zone, player)?;
    let b = balls::balls(zone, arena).get(ball).copied()?;
    Some([p, ball_view(ball, &b).value()])
}

fn on_ball_pickup(zone: &mut Zone, ev: &BallPickup) {
    if let Some(args) = ball_args(zone, ev.arena, ev.player, ev.ball) {
        each(zone, ev.arena, None, None, |e, now| {
            e.fire("ball.pickup", &args, now)
        });
    }
}

fn on_ball_fire(zone: &mut Zone, ev: &BallFire) {
    if let Some(args) = ball_args(zone, ev.arena, ev.player, ev.ball) {
        each(zone, ev.arena, None, None, |e, now| {
            e.fire("ball.fire", &args, now)
        });
    }
}

/// The arena's own flag game was won: `flag.win`, once every `FlagReset`
/// handler (the rewards among them) has run and before any game can place
/// the next flags. A reset with no winner (`?flagreset`) is no win, and a
/// module's flag game decides its own.
fn on_flag_reset(zone: &mut Zone, ev: &FlagResetDone) {
    let Ok(freq) = u16::try_from(ev.freq) else {
        return;
    };
    if with_zone(zone, |zl| zl.flag_owner.contains_key(&ev.arena)).unwrap_or(false) {
        return;
    }
    let points = i64::from(ev.points);
    each(zone, ev.arena, None, None, |e, now| {
        e.flag_win(freq, points, now)
    });
}

/// A player's level rose: `rpg.on("level_up")` in their arena's modules
/// (0.10.0). Only modules admitted to NPCs have `rpg`, so only theirs hear it.
fn on_level_up(zone: &mut Zone, ev: &LevelUp) {
    let Some(arena) = ev.arena else {
        return;
    };
    let args = [
        Value::Number(f64::from(ev.player.0)),
        Value::Number(ev.level as f64),
    ];
    each(zone, arena, None, None, |e, now| {
        e.fire(npc::LEVEL_UP, &args, now)
    });
}

fn on_goal(zone: &mut Zone, ev: &Goal) {
    let Some([p, b]) = ball_args(zone, ev.arena, ev.player, ev.ball) else {
        return;
    };
    // the team the ball is credited to, else the scorer's
    let ball_freq = balls::balls(zone, ev.arena)
        .get(ev.ball)
        .map_or(-1, |b| b.freq);
    let freq = if ball_freq >= 0 {
        ball_freq as u16
    } else {
        zone.players.get(ev.player).map_or(0, |pl| pl.freq)
    };
    let args = [p, b, Value::Number(f64::from(freq))];
    each(zone, ev.arena, None, None, |e, now| {
        e.fire("ball.goal", &args, now)
    });
}

/// A killed player is out of play until the game brings their ship back,
/// `Kill:EnterDelay` later; then `player.spawn` runs.
fn mark_dead(zone: &mut Zone, ev: &Kill) {
    let Some(me) = owner(zone) else { return };
    with_zone(zone, |zl| zl.dead.insert(ev.killed));
    let delay = zone
        .arenas
        .get(ev.arena)
        .map_or(100, |a| a.cfg.get_int("Kill", "EnterDelay", 100))
        .max(1) as u64;
    let (arena, player) = (ev.arena, ev.killed);
    zone.set_timer(me, delay, 0, move |z| {
        let was_dead = with_zone(z, |zl| zl.dead.remove(&player)).unwrap_or(false);
        let in_play = z
            .players
            .get(player)
            .is_some_and(|p| p.arena == Some(arena) && !p.ship.is_spec());
        if was_dead && in_play {
            spawn(z, arena, player);
        }
        false
    });
}

fn on_kill(zone: &mut Zone, ev: &Kill) {
    mark_dead(zone, ev);
    let (Some(k), Some(d)) = (player_value(zone, ev.killer), player_value(zone, ev.killed)) else {
        return;
    };
    let args = [
        k,
        d,
        Value::Number(f64::from(ev.bounty)),
        Value::Number(f64::from(ev.flags)),
    ];
    each(zone, ev.arena, None, None, |e, now| {
        e.fire("player.kill", &args, now)
    });
}

fn on_chat(zone: &mut Zone, ev: &ChatMessage) {
    let Some(arena) = ev.arena else { return };
    let Some(from) = player_value(zone, ev.from) else {
        return;
    };
    let sender_freq = zone.players.get(ev.from).map(|p| p.freq);
    // The chat module fires every frequency message as `FREQ` with the
    // target frequency: the sender's own is team chat, any other a message
    // to that frequency.
    let (kind, freq) = match ev.kind {
        chat_type::PUBLIC | chat_type::PUBLIC_MACRO => ("public", None),
        chat_type::FREQ | chat_type::ENEMY_FREQ => match ev.freq.or(sender_freq) {
            Some(f) if Some(f) == sender_freq => ("team", Some(f)),
            Some(f) => ("freq", Some(f)),
            None => return,
        },
        _ => return,
    };
    let freq = freq.map_or(Value::Nil, |f| Value::Number(f64::from(f)));
    let args = [from, Value::str(kind), Value::str(&ev.text), freq];
    each(zone, arena, None, None, |e, now| {
        e.fire("chat.message", &args, now)
    });
}

fn on_data(zone: &mut Zone, ev: &ExtensionData) {
    // a game HUD pack's DIALOG_PICK is the HUD host's
    if hud::on_data(zone, ev.player, &ev.pack_id, &ev.payload) {
        return;
    }
    let Some(arena) = ev.arena else { return };
    let Some(p) = player_value(zone, ev.player) else {
        return;
    };
    let args = [p, Value::String(ev.payload.clone())];
    each(zone, arena, Some(&ev.pack_id), None, |e, now| {
        e.fire("ext.data", &args, now)
    });
}

fn tick(zone: &mut Zone) -> bool {
    let Some(k) = key(zone) else { return true };
    let arenas: Vec<ArenaId> = ZONES.with(|z| {
        z.borrow()
            .get(&k)
            .map(|zl| zl.arenas.keys().copied().collect())
            .unwrap_or_default()
    });
    npc_later(zone);
    for arena in arenas {
        dispatch_as(zone, arena, Calls::Timers, |e, now| e.advance_to(now));
    }
    owner_tick(zone);
    if zone.now().0.is_multiple_of(HUD_CHECK_TICKS) {
        send_hud_states(zone);
        hud::tick(zone);
    }
    if zone.now().0.is_multiple_of(TICKS_PER_SECOND) {
        ZONES.with(|z| {
            if let Some(zl) = z.borrow().get(&k) {
                zl.arenas
                    .values()
                    .flat_map(|m| m.values())
                    .for_each(save_store);
            }
        });
    }
    true
}

/// How often HUD states are checked: every 100 ms, the least gap between two.
const HUD_CHECK_TICKS: u64 = TICKS_PER_SECOND / 10;

/// The pack `module`'s game HUD messages go to in `arena`: the arena's
/// `[Lua] HudPack`, else the `hud` of the module's manifest, else the pack of
/// the feature bundle installed to run it here (oss-server#264), else
/// [`DEFAULT_HUD_PACK`]. A name that isn't a valid pack id is passed over.
/// Each module's go to its own pack, so two modules naming different packs
/// each reach the holders of theirs.
fn hud_pack(zone: &Zone, arena: ArenaId, module: &str) -> String {
    let valid = |p: &str| extension::valid_pack_id(p);
    if let Some(p) = zone
        .arenas
        .get(arena)
        .and_then(|a| a.cfg.get("Lua", "HudPack"))
        .map(str::trim)
        .filter(|p| valid(p))
    {
        return p.to_owned();
    }
    let (manifest, bundle) = with_zone(zone, |zl| {
        zl.arenas
            .get(&arena)
            .and_then(|m| m.get(module))
            .map(|r| (r.hud.clone(), r.bundle_hud.clone()))
    })
    .flatten()
    .unwrap_or_default();
    manifest
        .filter(|p| valid(p))
        .or_else(|| bundle.filter(|p| valid(p)))
        .unwrap_or_else(|| DEFAULT_HUD_PACK.to_owned())
}

/// The players in `arena` who hold `pack`.
fn hud_holders(zone: &Zone, arena: ArenaId, pack: &str) -> std::collections::HashSet<PlayerId> {
    zone.players
        .in_arena(arena)
        .filter(|p| p.status == PlayerStatus::Playing)
        .map(|p| p.id)
        .filter(|&p| extension::has_pack(zone, p, pack))
        .collect()
}

/// Sends the arenas' markers and track that are due, each to the holders
/// of its pack.
fn send_marks(zone: &mut Zone) {
    let Some(feeds) = with_zone(zone, |zl| {
        zl.marks.retain(|_, m| !m.is_empty());
        zl.marks.keys().cloned().collect::<Vec<_>>()
    }) else {
        return;
    };
    let now = now_ms(zone);
    for (arena, pack) in feeds {
        let holders = hud_holders(zone, arena, &pack);
        let due = with_zone(zone, |zl| {
            zl.marks
                .get_mut(&(arena, pack.clone()))
                .map(|m| m.due(now, &holders))
                .unwrap_or_default()
        })
        .unwrap_or_default();
        for (payload, to) in due {
            for p in to {
                extension::send_data(zone, p, &pack, &payload);
            }
        }
    }
}

/// Sends each arena's HUD states, markers and track to those who are due
/// them, each to the holders of its pack.
fn send_hud_states(zone: &mut Zone) {
    send_marks(zone);
    let Some(feeds) = with_zone(zone, |zl| {
        zl.hud.retain(|_, f| !f.is_empty());
        zl.hud.keys().cloned().collect::<Vec<_>>()
    }) else {
        return;
    };
    let now = now_ms(zone);
    for (arena, pack) in feeds {
        let holders = hud_holders(zone, arena, &pack);
        let due = with_zone(zone, |zl| {
            zl.hud
                .get_mut(&(arena, pack.clone()))
                .and_then(|f| f.due(now, &holders))
        })
        .flatten();
        if let Some((payload, to)) = due {
            for p in to {
                extension::send_data(zone, p, &pack, &payload);
            }
        }
    }
}

struct Advisor;

impl Advisor {
    fn ask(zone: &mut Zone, player: PlayerId, event: &str, arg: Value) -> bool {
        let Some(p) = zone.players.get(player) else {
            return true;
        };
        let Some(arena) = p.arena else { return true };
        let args = [info(p).value(), arg];
        each(zone, arena, None, None, |e, now| e.fire(event, &args, now))
            .iter()
            .all(|v| v.first() != Some(&Value::Bool(false)))
    }
}

impl ChangeAdvisor for Advisor {
    fn allow_ship(&self, zone: &mut Zone, player: PlayerId, ship: Ship) -> bool {
        Self::ask(
            zone,
            player,
            "ship_change.request",
            Value::Number(f64::from(ship.0.min(8))),
        )
    }

    fn allow_freq(&self, zone: &mut Zone, player: PlayerId, freq: u16) -> bool {
        Self::ask(
            zone,
            player,
            "freq_change.request",
            Value::Number(f64::from(freq)),
        )
    }
}

fn cmd_reload(zone: &mut Zone, inv: &Invocation<'_>) {
    let Some(arena) = inv.arena else { return };
    let which = inv.params.trim().to_ascii_lowercase();
    let wanted = zone
        .arenas
        .get(arena)
        .map(|a| parse_modules(a.cfg.get("Lua", "Modules").unwrap_or("")))
        .unwrap_or_default();
    let mut n = 0;
    for (name, pack) in wanted {
        if which.is_empty() || which == name {
            start(zone, arena, &name, pack);
            n += 1;
        }
    }
    chat::message(zone, inv.sender, &format!("Reloaded {n} Lua module(s)."));
}

fn cmd_status(zone: &mut Zone, inv: &Invocation<'_>) {
    let Some(arena) = inv.arena else { return };
    let Some(k) = key(zone) else { return };
    let mut lines: Vec<String> = ZONES.with(|z| {
        let z = z.borrow();
        let Some(mods) = z.get(&k).and_then(|zl| zl.arenas.get(&arena)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (name, r) in mods {
            if owner_script_of(name).is_some() {
                // listed with the arena's owner scripts, below
                continue;
            }
            let state = match r.engine.disabled() {
                _ if r.engine.is_running() => "running".to_owned(),
                Some(f) => format!("stopped ({})", f.class),
                None => "not running (failed to load)".to_owned(),
            };
            let pack = r.pack.as_deref().unwrap_or("no pack");
            out.push(format!("{name} [{pack}]: {state}"));
            if let Some(e) = &r.last_error {
                out.push(format!("  last error: {e}"));
            }
            for w in &r.warnings {
                out.push(format!("  warning: {w}"));
            }
            for l in &r.lines {
                out.push(format!("  > {l}"));
            }
        }
        out
    });
    for (script, state, error) in owner_script_states(zone, arena) {
        lines.push(format!("owner script {script}: {state}"));
        if let Some(e) = error {
            lines.push(format!("  last error: {e}"));
        }
    }
    if lines.is_empty() {
        chat::message(
            zone,
            inv.sender,
            "No Lua modules or owner scripts in this arena.",
        );
    }
    for l in lines {
        chat::message(zone, inv.sender, &l);
    }
}

/// `arena`'s owner scripts, `game` first: each one's name, its state as
/// zone-link gives it (`running`, `off`, `disabled`, `failed`, `stopped`)
/// and its last error while it is loaded. Empty when the arena keeps none,
/// or its scripts can't be read now.
fn owner_script_states(zone: &Zone, arena: ArenaId) -> Vec<(String, &'static str, Option<String>)> {
    let Some(name) = zone.arenas.get(arena).map(|a| a.name.clone()) else {
        return Vec::new();
    };
    let Some(dir) = with_lua(zone, |zl| {
        zl.owner_runs.get(&arena).and_then(|r| r.folder.clone())
    })
    .flatten() else {
        return Vec::new();
    };
    if !owner_folder_read(zone, &dir) {
        return Vec::new();
    }
    let (on, _) = owner_policy(zone);
    let on = on && !owner_scripts_switched_off(zone, &name);
    with_lua(zone, |zl| {
        let Some(f) = zl.owner_folders.get(&dir) else {
            return Vec::new();
        };
        let mods = zl.arenas.get(&arena);
        f.scripts
            .ordered()
            .into_iter()
            .map(|x| {
                let run = mods.and_then(|m| m.get(&format!("@{}", x.script)));
                let state = if run.is_some_and(|r| r.engine.is_running()) {
                    "running"
                } else {
                    crate::modules::zonelink::scripts::state(x, on, false)
                };
                // a failed script is no longer loaded: its reason is in the
                // script log, the error before the zone's "failed to load"
                let error = run.and_then(|r| r.last_error.clone()).or_else(|| {
                    if state != "failed" {
                        return None;
                    }
                    let mut own = f.scripts.log.iter().rev().filter(|l| l.script == x.script);
                    let last = own.next()?;
                    if last.line == "stopped: it failed to load"
                        && let Some(before) = own.next()
                    {
                        return Some(before.line.clone());
                    }
                    Some(last.line.clone())
                });
                (x.script.clone(), state, error)
            })
            .collect()
    })
    .unwrap_or_default()
}

const OWNERSCRIPTS_USAGE: &str =
    "Use ?ownerscripts, ?ownerscripts off|on, or ?ownerscripts off|on <arena>.";

/// The capability `?ownerscripts` needs, as it was sent: `privcmd_…` when
/// sent privately, else `cmd_…`. A private send to a player in another
/// arena, which the command check takes as `rprivcmd_…` there, needs
/// `privcmd_…` here too.
fn ownerscripts_cap(inv: &Invocation<'_>) -> String {
    use crate::commands::Target;
    let prefix = match inv.target {
        Target::Player(_) | Target::Freq(..) => "privcmd",
        _ => "cmd",
    };
    format!("{prefix}_{}", inv.name)
}

/// Whether the sender's zone-wide or session group has `cap`: the zone-wide
/// forms of `?ownerscripts`, other arenas and the listing need it, since a
/// group given for one arena only covers that arena. Without a capability
/// manager everything is allowed, as for every command.
fn zone_staff(zone: &mut Zone, sender: PlayerId, cap: &str) -> bool {
    use crate::modules::capman::{self, Counted};
    if zone.iface::<dyn Capabilities>().is_none() {
        return true;
    }
    capman::counted_groups_of(zone, sender)
        .into_iter()
        .filter(|(_, c)| matches!(c, Counted::ZoneWide | Counted::Session))
        .any(|(g, _)| capman::group_has_cap(zone, &g, cap))
}

/// Whether the sender has `cap` in the arena they are in and it is `arena`:
/// an arena's own staff may stop and restart its owner scripts.
fn arena_staff_here(zone: &mut Zone, inv: &Invocation<'_>, arena: &str, cap: &str) -> bool {
    let here = inv
        .arena
        .and_then(|a| zone.arenas.get(a))
        .is_some_and(|a| a.name.eq_ignore_ascii_case(arena));
    here && zone
        .iface::<dyn Capabilities>()
        .is_none_or(|cm| cm.has_capability(zone, inv.sender, cap))
}

const OWNERSCRIPTS_ZONE_ONLY: &str = "That needs ?ownerscripts in your zone-wide group; an arena's staff may stop or restart only the owner scripts of the arena they are in, with ?ownerscripts off|on <arena>; ?luastatus lists that arena's.";

/// `?ownerscripts [off|on [arena]]`: stops every owner script in the zone,
/// or one arena's, until `on` or a restart; alone, lists them.
fn cmd_ownerscripts(zone: &mut Zone, inv: &Invocation<'_>) {
    let mut words = inv.params.split_whitespace();
    let what = words.next().map(str::to_ascii_lowercase);
    let arena = words.next().map(str::to_ascii_lowercase);
    if words.next().is_some() {
        chat::message(zone, inv.sender, OWNERSCRIPTS_USAGE);
        return;
    }
    let cap = ownerscripts_cap(inv);
    let zone_wide = zone_staff(zone, inv.sender, &cap);
    let on = match what.as_deref() {
        None => {
            if !zone_wide {
                chat::message(zone, inv.sender, OWNERSCRIPTS_ZONE_ONLY);
                return;
            }
            for l in owner_listing(zone) {
                chat::message(zone, inv.sender, &l);
            }
            return;
        }
        Some("off") => false,
        Some("on") => true,
        Some(_) => {
            chat::message(zone, inv.sender, OWNERSCRIPTS_USAGE);
            return;
        }
    };
    if let Some(a) = &arena
        && crate::modules::arenaman::clean_arena_name(a) != *a
    {
        chat::message(zone, inv.sender, &format!("{a} is not an arena name."));
        return;
    }
    let may = zone_wide
        || arena
            .as_deref()
            .is_some_and(|a| arena_staff_here(zone, inv, a, &cap));
    if !may {
        chat::message(zone, inv.sender, OWNERSCRIPTS_ZONE_ONLY);
        return;
    }
    let by = zone
        .players
        .get(inv.sender)
        .map(|p| p.name.clone())
        .unwrap_or_default();
    let sw = zone.res.get_or_default::<OwnerSwitch>();
    if let Some(a) = &arena
        && on
        && !zone_wide
        && sw.arenas_off.get(a) == Some(&true)
    {
        let r = format!(
            "Zone-wide staff stopped the owner scripts of {a}: only they may restart them."
        );
        chat::message(zone, inv.sender, &r);
        return;
    }
    let mut taken_over = false;
    let changed = match &arena {
        None => std::mem::replace(&mut sw.zone_off, !on) == on,
        Some(a) if on => sw.arenas_off.remove(a).is_some(),
        // a stop already there becomes zone-wide staff's if they repeat it
        Some(a) => match sw.arenas_off.get_mut(a) {
            Some(by_zone) => {
                taken_over = zone_wide && !*by_zone;
                *by_zone |= zone_wide;
                false
            }
            None => {
                sw.arenas_off.insert(a.clone(), zone_wide);
                true
            }
        },
    };
    let zone_still_off = sw.zone_off;
    let still: Vec<String> = sw.arenas_off.keys().cloned().collect();
    let reply = match (&arena, on, changed) {
        (None, false, true) => "Owner scripts are stopped in every arena until ?ownerscripts on or the zone restarts. To keep them off, set [Arenas] OwnerScripts = off.".to_owned(),
        (None, false, false) => "Owner scripts are already stopped in every arena.".to_owned(),
        (None, true, true) if still.is_empty() => "Owner scripts may run again, where nothing else keeps them off.".to_owned(),
        (None, true, true) => format!("Owner scripts may run again, where nothing else keeps them off. Still stopped one by one: {}.", still.join(", ")),
        (None, true, false) => "?ownerscripts had not stopped owner scripts for the zone.".to_owned(),
        (Some(a), false, true) => format!("Owner scripts are stopped in {a} until ?ownerscripts on {a} or the zone restarts."),
        (Some(a), false, false) if taken_over => format!("Owner scripts were already stopped in {a}; now only zone-wide staff may restart them."),
        (Some(a), false, false) => format!("Owner scripts are already stopped in {a}."),
        (Some(a), true, true) if zone_still_off => format!("?ownerscripts no longer stops {a} on its own, but the zone-wide stop still holds."),
        (Some(a), true, true) => format!("Owner scripts may run again in {a}, where nothing else keeps them off."),
        (Some(a), true, false) if zone_still_off => format!("?ownerscripts had not stopped {a} on its own; the zone-wide stop still holds."),
        (Some(a), true, false) => format!("?ownerscripts had not stopped the owner scripts of {a}."),
    };
    if taken_over && let Some(a) = arena.as_deref() {
        tracing::warn!(target: "lua", by = %by, arena = %a, "owner scripts' stop in the arena taken over by zone-wide staff with ?ownerscripts");
    }
    if changed {
        let what = if on { "allowed again" } else { "stopped" };
        match arena.as_deref() {
            Some(a) => {
                tracing::warn!(target: "lua", by = %by, arena = %a, "owner scripts {what} in the arena by ?ownerscripts")
            }
            None => {
                tracing::warn!(target: "lua", by = %by, "owner scripts {what} in the zone by ?ownerscripts")
            }
        }
    }
    for a in zone.arenas.ids() {
        sync_owner(zone, a);
    }
    chat::message(zone, inv.sender, &reply);
}

/// What `?ownerscripts` alone lists: the configuration's switch, what the
/// command holds stopped, then each running arena's owner scripts by name.
fn owner_listing(zone: &Zone) -> Vec<String> {
    let (on, _) = owner_policy(zone);
    let mut out = vec![if on {
        "Owner scripts are on in the configuration.".to_owned()
    } else {
        "Owner scripts are off in the configuration ([Arenas] OwnerScripts).".to_owned()
    }];
    let (zone_off, arenas_off) = zone
        .res
        .get::<OwnerSwitch>()
        .map(|s| (s.zone_off, s.arenas_off.keys().cloned().collect::<Vec<_>>()))
        .unwrap_or_default();
    out.push(match (zone_off, arenas_off.is_empty()) {
        (true, _) => "?ownerscripts has stopped them in every arena.".to_owned(),
        (false, true) => "?ownerscripts has stopped none.".to_owned(),
        (false, false) => format!(
            "?ownerscripts has stopped them in: {}.",
            arenas_off.join(", ")
        ),
    });
    let mut arenas: Vec<(String, ArenaId)> =
        zone.arenas.iter().map(|a| (a.name.clone(), a.id)).collect();
    arenas.sort();
    let mut any = false;
    for (name, id) in arenas {
        for (script, state, error) in owner_script_states(zone, id) {
            any = true;
            out.push(format!("{name} {script}: {state}"));
            if let Some(e) = error {
                out.push(format!("  last error: {e}"));
            }
        }
    }
    if !any {
        out.push("No running arena has owner scripts.".to_owned());
    }
    out
}

/// The `lua` module.
pub struct LuaModule;

impl Module for LuaModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.res
            .insert(LuaKey(NEXT_KEY.fetch_add(1, Ordering::Relaxed), me));
        if let Some(Err(e)) = persist::with_db(zone, |db| db.execute_batch(PSTORE_SCHEMA)) {
            tracing::warn!(target: "lua", "per-player data table not created: {e}");
        }
        zone.on::<ArenaAction>(me, Scope::Global, on_arena);
        zone.on::<PlayerAction>(me, Scope::Global, on_player);
        zone.on::<Kill>(me, Scope::Global, on_kill);
        zone.on::<ChatMessage>(me, Scope::Global, on_chat);
        zone.on::<ExtensionData>(me, Scope::Global, on_data);
        zone.on::<ShipFreqChange>(me, Scope::Global, on_ship_freq);
        zone.on::<RegionChange>(me, Scope::Global, on_region);
        zone.on::<FlagResetDone>(me, Scope::Global, on_flag_reset);
        zone.on::<LevelUp>(me, Scope::Global, on_level_up);
        zone.on::<FlagGain>(me, Scope::Global, on_flag_gain);
        zone.on::<FlagLost>(me, Scope::Global, on_flag_lost);
        zone.on::<BallPickup>(me, Scope::Global, on_ball_pickup);
        zone.on::<BallFire>(me, Scope::Global, on_ball_fire);
        zone.on::<Goal>(me, Scope::Global, on_goal);
        zone.reg
            .provide::<dyn ChangeAdvisor>(me, Scope::Global, Arc::new(Advisor));
        zone.set_timer(me, 1, 1, tick);
        zone.add_command(
            me,
            "luareload",
            None,
            Some("Reloads this arena's Lua modules from disk, or one: ?luareload [name]"),
            cmd_reload,
        );
        zone.add_command(
            me,
            "luastatus",
            None,
            Some("Lists this arena's Lua modules and owner scripts, their state and last error"),
            cmd_status,
        );
        zone.add_command(
            me,
            "ownerscripts",
            None,
            Some(
                "Args: [off|on [arena]]\nStops every owner script in the zone, or one arena's, until on or a restart; alone, lists them. To keep them off, set [Arenas] OwnerScripts = off",
            ),
            cmd_ownerscripts,
        );
        // the wallet and items calls: what a bundle's `ledger>=1` needs
        zone.res
            .get_or_default::<NativeCapabilities>()
            .0
            .insert(LEDGER_CAPABILITY.into(), LEDGER_VERSION);
        for arena in zone.arenas.ids() {
            sync(zone, arena, false);
            owner_arena_started(zone, arena);
        }
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        for arena in zone.arenas.ids() {
            stop_all(zone, arena);
        }
        if let Some(k) = key(zone) {
            ZONES.with(|z| z.borrow_mut().remove(&k));
        }
        zone.res.remove::<LuaKey>();
        if let Some(c) = zone.res.get_mut::<NativeCapabilities>() {
            c.0.remove(LEDGER_CAPABILITY);
        }
    }
}
