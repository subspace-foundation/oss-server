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
//! Lua states are tied to the thread that made them, so the modules live in
//! a table of the game thread, keyed by zone and arena; every handler and
//! timer of a zone runs on its game thread.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_sandbox::{Limits, Value};

use crate::arena::ArenaId;
use crate::commands::Invocation;
use crate::module::{Module, ModuleError};
use crate::player::{PlayerId, PlayerStatus, Ship};
use crate::registry::{Owner, Scope};
use crate::time::TICKS_PER_SECOND;
use crate::zone::Zone;

use crate::modules::arenaman::{ArenaAction, ArenaActionKind};
use crate::modules::chat::{self, Chat, ChatMessage};
use crate::modules::core::{Action, PlayerAction};
use crate::modules::extension::{self, ExtensionData};
use crate::modules::game::{ChangeAdvisor, Kill};
use oss_proto::common::chat_type;

use super::api::{Out, PlayerInfo, Shared, Target};
use super::engine::{Engine, Step};

/// `print` lines kept per module for `?luastatus`.
const KEEP_LINES: usize = 5;
/// Longest module name.
const MAX_NAME: usize = 32;

/// One module in an arena.
struct Running {
    engine: Engine,
    pack: Option<String>,
    store_path: Option<PathBuf>,
    lines: VecDeque<String>,
    last_error: Option<String>,
}

#[derive(Default)]
struct ZoneLua {
    arenas: HashMap<ArenaId, BTreeMap<String, Running>>,
}

thread_local! {
    static ZONES: RefCell<HashMap<u64, ZoneLua>> = RefCell::new(HashMap::new());
}

static NEXT_KEY: AtomicU64 = AtomicU64::new(1);

/// This zone's key into the game thread's table.
struct LuaKey(u64);

fn key(zone: &Zone) -> Option<u64> {
    zone.res.get::<LuaKey>().map(|k| k.0)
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
    let mut v: Vec<PlayerInfo> = zone
        .players
        .in_arena(arena)
        .filter(|p| Some(p.id) != except && p.status == PlayerStatus::Playing)
        .map(info)
        .collect();
    v.sort_by_key(|p| p.pid);
    v
}

fn info(p: &crate::player::Player) -> PlayerInfo {
    PlayerInfo {
        pid: p.id.0,
        name: p.name.clone(),
        ship: p.ship.0.min(8),
        freq: p.freq,
    }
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
    mut f: impl FnMut(&mut Engine, u64) -> Step,
) -> Vec<Vec<Value>> {
    let Some(k) = key(zone) else {
        return Vec::new();
    };
    let list = players(zone, arena, except);
    let now = now_ms(zone);
    let mut done = Vec::new();
    ZONES.with(|z| {
        let mut z = z.borrow_mut();
        let Some(mods) = z.get_mut(&k).and_then(|zl| zl.arenas.get_mut(&arena)) else {
            return;
        };
        for (name, r) in mods.iter_mut() {
            if pack.is_some() && r.pack.as_deref() != pack {
                continue;
            }
            r.engine.shared().borrow_mut().players = list.clone();
            let step = f(&mut r.engine, now);
            done.push(Done {
                arena,
                module: name.clone(),
                pack: r.pack.clone(),
                step,
            });
        }
    });
    let values = done
        .iter()
        .map(|d| d.step.result.clone().unwrap_or_default())
        .collect();
    for d in done {
        apply(zone, d);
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

fn apply(zone: &mut Zone, d: Done) {
    let arena_name = zone
        .arenas
        .get(d.arena)
        .map(|a| a.name.clone())
        .unwrap_or_default();
    let mut lines = Vec::new();
    let mut error = None;
    if let Err(f) = &d.step.result {
        let text = format!("{}: {}", f.class, f.message);
        tracing::warn!(target: "lua", arena = %arena_name, module = %d.module, "{text}");
        error = Some(text);
    }
    for out in d.step.effects {
        match out {
            Out::Print(line) => {
                tracing::info!(target: "lua", arena = %arena_name, module = %d.module, "{line}");
                lines.push(line);
            }
            Out::HandlerError(class) => {
                tracing::warn!(target: "lua", arena = %arena_name, module = %d.module, "handler failed: {class}");
                error = Some(format!("handler failed: {class}"));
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
            Out::ArenaMessage(text) => {
                if let Some(c) = zone.iface::<dyn Chat>() {
                    c.send_arena_message(zone, d.arena, &text);
                }
            }
        }
    }
    with_running(zone, d.arena, &d.module, |r| {
        for l in lines {
            if r.lines.len() == KEEP_LINES {
                r.lines.pop_front();
            }
            r.lines.push_back(l);
        }
        if error.is_some() {
            r.last_error = error;
        }
        if let Some(f) = r.engine.disabled()
            && f.class.is_overrun()
        {
            r.last_error = Some(format!("disabled: {}: {}", f.class, f.message));
        }
    });
}

/// Starts or reloads `name` in `arena` from disk.
fn start(zone: &mut Zone, arena: ArenaId, name: &str, pack: Option<String>) {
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
    let now = now_ms(zone);
    let existing = ZONES.with(|z| {
        z.borrow()
            .get(&k)
            .and_then(|zl| zl.arenas.get(&arena))
            .is_some_and(|m| m.contains_key(name))
    });
    if existing {
        let list = players(zone, arena, None);
        let step = ZONES.with(|z| {
            let mut z = z.borrow_mut();
            let r = z.get_mut(&k)?.arenas.get_mut(&arena)?.get_mut(name)?;
            r.engine.shared().borrow_mut().players = list;
            let step = r.engine.reload(&source, files, now);
            // A failed reload keeps the running version, and its pack.
            if step.result.is_ok() {
                r.pack = pack.clone();
            }
            Some((step, r.pack.clone()))
        });
        if let Some((step, pack)) = step {
            tracing::info!(target: "lua", arena = %arena_name, module = name, ok = step.result.is_ok(), "reloaded");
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
        return;
    }
    let store_path = (safe_part(&arena_name)).then(|| {
        global_dir(zone, "StoreDirectory", "data/lua")
            .join(&arena_name)
            .join(format!("{name}.json"))
    });
    let mut sh = Shared::default();
    sh.store = load_store(store_path.as_deref());
    sh.players = players(zone, arena, None);
    let (engine, step) = Engine::load(
        &source,
        files,
        Rc::new(RefCell::new(sh)),
        Limits::default(),
        now,
    );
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
                    store_path,
                    lines: VecDeque::new(),
                    last_error: None,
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
    let Some(k) = key(zone) else { return };
    let now = now_ms(zone);
    let taken = ZONES.with(|z| {
        z.borrow_mut()
            .get_mut(&k)
            .and_then(|zl| zl.arenas.get_mut(&arena))
            .and_then(|m| m.remove(name))
    });
    if let Some(mut r) = taken {
        let step = r.engine.unload(now);
        save_store(&r);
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
}

fn running_names(zone: &Zone, arena: ArenaId) -> Vec<String> {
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
    for name in running_names(zone, arena) {
        stop(zone, arena, &name);
    }
    if let Some(k) = key(zone) {
        ZONES.with(|z| {
            if let Some(zl) = z.borrow_mut().get_mut(&k) {
                zl.arenas.remove(&arena);
            }
        });
    }
}

fn on_arena(zone: &mut Zone, ev: &ArenaAction) {
    match ev.action {
        ArenaActionKind::Create => sync(zone, ev.arena, false),
        ArenaActionKind::ConfChanged => sync(zone, ev.arena, true),
        ArenaActionKind::Destroy => stop_all(zone, ev.arena),
        _ => {}
    }
}

fn on_player(zone: &mut Zone, ev: &PlayerAction) {
    let Some(arena) = ev.arena else { return };
    let Some(p) = player_value(zone, ev.player) else {
        return;
    };
    match ev.action {
        Action::EnterArena => {
            each(zone, arena, None, None, |e, now| {
                e.fire("player.enter", std::slice::from_ref(&p), now)
            });
        }
        Action::LeaveArena => {
            each(zone, arena, None, Some(ev.player), |e, now| {
                e.fire("player.leave", std::slice::from_ref(&p), now)
            });
        }
        _ => {}
    }
}

fn on_kill(zone: &mut Zone, ev: &Kill) {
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
    for arena in arenas {
        each(zone, arena, None, None, |e, now| e.advance_to(now));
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
    let lines: Vec<String> = ZONES.with(|z| {
        let z = z.borrow();
        let Some(mods) = z.get(&k).and_then(|zl| zl.arenas.get(&arena)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (name, r) in mods {
            let state = match r.engine.disabled() {
                None => "running".to_owned(),
                Some(f) => format!("stopped ({})", f.class),
            };
            let pack = r.pack.as_deref().unwrap_or("no pack");
            out.push(format!("{name} [{pack}]: {state}"));
            if let Some(e) = &r.last_error {
                out.push(format!("  last error: {e}"));
            }
            for l in &r.lines {
                out.push(format!("  > {l}"));
            }
        }
        out
    });
    if lines.is_empty() {
        chat::message(zone, inv.sender, "No Lua modules in this arena.");
    }
    for l in lines {
        chat::message(zone, inv.sender, &l);
    }
}

/// The `lua` module.
pub struct LuaModule;

impl Module for LuaModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.res
            .insert(LuaKey(NEXT_KEY.fetch_add(1, Ordering::Relaxed)));
        zone.on::<ArenaAction>(me, Scope::Global, on_arena);
        zone.on::<PlayerAction>(me, Scope::Global, on_player);
        zone.on::<Kill>(me, Scope::Global, on_kill);
        zone.on::<ChatMessage>(me, Scope::Global, on_chat);
        zone.on::<ExtensionData>(me, Scope::Global, on_data);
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
            Some("Lists this arena's Lua modules, their state and last error"),
            cmd_status,
        );
        for arena in zone.arenas.ids() {
            sync(zone, arena, false);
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
    }
}
