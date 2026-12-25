//! `npc` and `rpg` (lua-server-api 0.10.0 "NPCs, RPG and quests", in
//! part): a module the zone admits to NPCs spawns NPCs from the packs its
//! arena runs, reads and drives them through handles, and reads and gives
//! players' RPG experience and flags.
//!
//! **Admission.** A module has the tables only if its manifest has
//! `npc = true` or a non-empty `npcs`, the zone runs the NPC engine, and
//! global.conf's `[Lua] NpcModules` admits it: a list of words, each a
//! module id or `bundles` for every module installed from a feature bundle.
//! The default is `bundles`; an empty value admits none. Anyone else sees
//! `npc` and `rpg` as `nil`, and owner scripts never have them
//! ([`super::api::OWNER_SCRIPT_ABSENT`]).
//!
//! **Packs.** The module's own pack is the id of the bundle it was installed
//! from, else its `id`; it may also use the packs `npcs` names. An NPC is
//! named by its bare id for the own pack, or `<pack_id>/<id>` for any pack
//! it may use. The NPCs and places are those of the arena's `[Npc] Packs`
//! directories that name that pack (its last part, or `<id>` for a feature
//! bundle's `features/<id>/<version>`, as the NPC module names a pack), read
//! when the module starts or reloads. A spawn's room is the arena's for an ordinary spawn,
//! as the host last read it; one the world still refuses when the host
//! makes it leaves its handle dead.
//!
//! **Calls.** A call is checked for its access (`npc_access`), then its
//! arguments (a wrong type is a `runtime` error), then its cost against
//! the shared action quota (`nil, "quota"` over it), then the rest, and a
//! refusal answers `nil` and a code. A call answers from a [`NpcView`] the
//! host filled before it; what it changes is recorded as an [`Out`] and
//! done by the host at its next tick (10 ms), through the NPC module's own
//! spawn path (the one `?npc spawn` takes) and the `rpg` module's records.
//! Not when the call returns: a call may run inside the NPC module's step
//! (a handler of a kill, a level-up or an NPC's fake player arriving),
//! which holds the worlds. So a handle spawned in a call has no player id,
//! health or state until the host has spawned it: `h:pid()`, `h:hp()`,
//! `h:state()` and `h:phase()` answer `nil` until then, and `h:pos()` the
//! point asked for. A handle whose world is dropped or built anew is dead,
//! and a module reloaded or stopped before its spawn is made loses it: a
//! reload's new handles start empty, and the NPCs the old version spawned
//! stay in the world, owned by no module.
//!
//! **Not yet.** `npc.spawn_group`, `npc.spawner`, `npc.roll_loot` and the
//! handle actions `set_state`, `use_skill`, `move_to`, `say`, `damage` and
//! `set_encounter_open` wait for the engine's host calls (oss-server#579):
//! the engine's `hit` is a player's hit, which needs a living player and
//! takes their weapon's armour, so it is not `h:damage`;
//! `npc.on` and `npc.on_group_cleared` for the NPC module's hook tap
//! (oss-server#561); `quest` for oss-server#550. Until then they are absent
//! (`nil`), so a module can test for them. Until the spawn queue's grants
//! reach a module (oss-server#561), `queue = true` changes nothing: a spawn
//! at the limit answers `nil, "full"` either way, and `h:pending()` is
//! always `false`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use oss_sandbox::Host;
use oss_sandbox::mlua::{self, IntoLuaMulti, Lua, MultiValue, Table};

use super::api::{Out, ServerApi, Shared, Version, integer, record, runtime, string, text};
use super::game::ACTIONS_PER_SECOND;

/// What `npc_access` may hold, and the default.
pub const SPAWN: &str = "spawn";
/// Paying players: `rpg.grant` and `rpg.set_flag`.
pub const REWARDS: &str = "rewards";

/// Costs against the action quota (lua-server-api "Costs").
const COST_SPAWN: u32 = 5;
const COST_ACTION: u32 = 1;
const COST_GRANT: u32 = 1;
const COST_FLAG: u32 = 1;

/// Longest `rpg.grant` reason, and `rpg.grant`'s range of experience.
pub const MAX_REASON: usize = 64;
const MAX_GRANT: i64 = 1_000_000;
/// Longest flag name, without its pack.
const MAX_FLAG: usize = 64;
/// Most handles a module keeps: older dead ones are forgotten past it.
pub const MAX_HANDLES: usize = 4096;

/// One NPC a module may spawn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NpcInfo {
    /// Its display name.
    pub name: String,
    /// Its spawn parameters, without `$`.
    pub params: Vec<String>,
}

/// One NPC a module spawned, as the module sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Handle {
    /// `<pack_id>/<id>`.
    pub id: String,
    /// The NPC world's index for it, once spawned.
    pub npc: Option<usize>,
    /// The zone tick its world was built at (see [`NpcView::sync`]), once
    /// spawned: a rebuilt world begins its indices again.
    pub born: i64,
    /// Its body's player id, once its fake player is in.
    pub pid: Option<u16>,
    /// Alive (or about to be, while the host spawns it).
    pub alive: bool,
    /// Waiting for room.
    pub pending: bool,
    /// Where it is, in pixels.
    pub pos: (u16, u16),
    /// Health and the most, once the world has it.
    pub hp: Option<(i64, i64)>,
    /// Its behaviour state's id, once the world has it.
    pub state: Option<String>,
    /// Its phase, from 1, or 0 with none, once the world has it.
    pub phase: Option<i64>,
}

/// A player's RPG progress, as a module reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RpgPlayer {
    /// Experience.
    pub xp: u64,
    /// Level.
    pub level: i64,
    /// Flags, as `<pack_id>/<name>`.
    pub flags: BTreeSet<String>,
}

/// One NPC of the arena's world, as the host last read it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorldNpc {
    /// Its bare id, so a handle whose world was rebuilt (and its indices
    /// begun again) is not taken for another NPC.
    pub id: String,
    /// Alive.
    pub alive: bool,
    /// Its body's player id, once its fake player is in.
    pub pid: Option<u16>,
    /// Where it is, in pixels.
    pub pos: (u16, u16),
    /// Health and the most.
    pub hp: (i64, i64),
    /// Behaviour state.
    pub state: String,
    /// Phase.
    pub phase: i64,
}

/// What an admitted module's `npc` and `rpg` calls answer from.
#[derive(Clone, Debug, Default)]
pub struct NpcView {
    /// The own pack's id.
    pub own: String,
    /// The packs it may use: its own and those `npcs` names.
    pub usable: BTreeSet<String>,
    /// `npc_access`.
    pub access: BTreeSet<String>,
    /// The NPCs it may spawn, by `<pack_id>/<id>`.
    pub defs: BTreeMap<String, NpcInfo>,
    /// The places of the packs it may use, by `<pack_id>/<name>`, in pixels.
    pub places: BTreeMap<String, (u16, u16)>,
    /// How many more NPCs may spawn in the arena now; `None`: no bound.
    pub room: Option<usize>,
    /// The handles it spawned, by number (from 1). Past [`MAX_HANDLES`]
    /// a dead one is forgotten for each new one; its number then reads as
    /// no handle, and numbers are never given again.
    pub handles: BTreeMap<u32, Handle>,
    /// The last number given.
    pub last: u32,
    /// The arena's NPCs, by world index, as the host last read them.
    pub world: BTreeMap<usize, WorldNpc>,
    /// The arena's players' progress, by player id.
    pub rpg: BTreeMap<u16, RpgPlayer>,
    /// For a host that spawns as the call runs (the conformance tests'):
    /// the next player id to give an NPC, and the NPC's health and state
    /// to give it.
    pub at_once: Option<AtOnce>,
}

/// A host that spawns at once: what a spawned NPC gets.
#[derive(Clone, Debug, Default)]
pub struct AtOnce {
    /// The next player id.
    pub next_pid: u16,
    /// NPCs that may be alive.
    pub limit: usize,
    /// Each NPC's health and first state, by `<pack_id>/<id>`.
    pub stats: BTreeMap<String, (i64, String)>,
}

impl NpcView {
    /// Whether `npc_access` has `name`.
    pub fn may(&self, name: &str) -> bool {
        self.access.contains(name)
    }

    /// `<pack_id>/<name>` for `name`: bare names are the own pack's. `None`
    /// if the pack is not one the module may use.
    pub fn qualify(&self, name: &str) -> Option<String> {
        match name.split_once('/') {
            Some((pack, _)) => self.usable.contains(pack).then(|| name.to_owned()),
            None => Some(format!("{}/{name}", self.own)),
        }
    }

    /// Handle `n` (from 1).
    pub fn handle(&self, n: u32) -> Option<&Handle> {
        self.handles.get(&n)
    }

    /// Handle `n` (from 1), to change.
    pub fn handle_mut(&mut self, n: u32) -> Option<&mut Handle> {
        self.handles.get_mut(&n)
    }

    /// Adds `h`; its number. At [`MAX_HANDLES`] the oldest dead handle is
    /// forgotten first. Living ones are bounded by the arena's NPCs, so
    /// there is always one: handles never grow past the bound.
    fn push(&mut self, h: Handle) -> u32 {
        if self.handles.len() >= MAX_HANDLES
            && let Some(n) = self
                .handles
                .iter()
                .find(|(_, h)| !h.alive && !h.pending)
                .map(|(&n, _)| n)
        {
            self.handles.remove(&n);
        }
        self.last += 1;
        self.handles.insert(self.last, h);
        self.last
    }

    /// Brings the handles up to date with the world the host read
    /// ([`NpcView::world`]), which was built at zone tick `born`; `None`:
    /// the arena has no world now. An NPC gone from it, or dead in it, is
    /// dead, as is every NPC of a world dropped or built anew since its
    /// spawn (a world's build tick, its zone tick less its own, is the same
    /// all its life, give or take the tick being read).
    pub fn sync(&mut self, born: Option<i64>) {
        for h in self.handles.values_mut() {
            let Some(n) = h.npc else { continue };
            if born.is_none_or(|b| (b - h.born).abs() > 1) {
                h.alive = false;
                h.npc = None;
                continue;
            }
            let bare = h.id.rsplit_once('/').map_or(h.id.as_str(), |(_, b)| b);
            match self.world.get(&n).filter(|w| w.id == bare) {
                Some(w) => {
                    h.alive = w.alive;
                    h.pid = w.pid.or(h.pid);
                    h.pos = w.pos;
                    h.hp = Some(w.hp);
                    h.state = Some(w.state.clone());
                    h.phase = Some(w.phase);
                }
                None => h.alive = false,
            }
        }
    }

    /// The `npc` id of player `pid`, if a living NPC of the arena flies as
    /// them: `<pack_id>/<id>` as this module would name it.
    pub fn npc_of(&self, pid: u16) -> Option<&str> {
        self.handles
            .values()
            .find(|h| h.alive && h.pid == Some(pid))
            .map(|h| h.id.as_str())
    }
}

/// The host second's action count: charges `cost`, or `false` (and charges
/// nothing) when that would pass the quota.
fn charge(sh: &Rc<RefCell<Shared>>, host: &Host, cost: u32) -> bool {
    let second = host.now_ms() / 1000;
    let mut s = sh.borrow_mut();
    let count = if s.actions.0 == second {
        s.actions.1
    } else {
        0
    };
    if count + cost > ACTIONS_PER_SECOND {
        return false;
    }
    s.actions = (second, count + cost);
    true
}

fn refused(lua: &Lua, code: &str) -> mlua::Result<MultiValue> {
    (mlua::Value::Nil, code).into_lua_multi(lua)
}

/// A point in pixels, 0–16383 each.
fn coord(v: &mlua::Value, what: &str) -> mlua::Result<u16> {
    let n = integer(v, what)?;
    u16::try_from(n)
        .ok()
        .filter(|&n| n <= 16383)
        .ok_or_else(|| runtime(format!("{what} must be 0 to 16383")))
}

/// A spawn parameter's value as the NPC module reads one typed after
/// `?npc spawn`: text, a number or `true`/`false`.
fn param_text(v: &mlua::Value, key: &str) -> mlua::Result<String> {
    match v {
        mlua::Value::String(s) => Ok(String::from_utf8_lossy(&s.as_bytes()).into_owned()),
        mlua::Value::Integer(i) => Ok(i.to_string()),
        mlua::Value::Number(n) if n.is_finite() => Ok(n.to_string()),
        mlua::Value::Boolean(b) => Ok(b.to_string()),
        _ => Err(runtime(format!(
            "spawn parameter {key} must be text, a number or a boolean"
        ))),
    }
}

/// Where `at` is: `{ x, y }`, or a place of a pack the module may use or a
/// map region, by name. `Err` for a wrong type; `Ok(None)` for no such place.
fn place(sh: &Shared, view: &NpcView, at: &mlua::Value) -> mlua::Result<Option<(u16, u16)>> {
    match at {
        mlua::Value::Table(t) => {
            let x = coord(&t.raw_get::<mlua::Value>(1)?, "at's x")?;
            let y = coord(&t.raw_get::<mlua::Value>(2)?, "at's y")?;
            Ok(Some((x, y)))
        }
        mlua::Value::String(s) => {
            let name = String::from_utf8_lossy(&s.as_bytes()).into_owned();
            if let Some(q) = view.qualify(&name)
                && let Some(p) = view.places.get(&q)
            {
                return Ok(Some(*p));
            }
            // a map region's centre, as the engine places a spawn in one
            Ok(sh.regions.get(&name).map(|r| {
                let (l, t, right, bottom) = r.pixel_box();
                let mid = |a: u32, b: u32| clamp(i64::from(a + (b - a) / 2));
                (mid(l, right), mid(t, bottom))
            }))
        }
        _ => Err(runtime("at must be a place name or { x, y }")),
    }
}

/// `v` as a map coordinate.
pub fn clamp(v: i64) -> u16 {
    v.clamp(0, 16383) as u16
}

type Sh = Rc<RefCell<Shared>>;
type Ver = Rc<RefCell<Version>>;

/// The module's view, which an admitted module has.
fn view_of(sh: &Sh) -> Rc<RefCell<NpcView>> {
    sh.borrow()
        .npc
        .clone()
        .unwrap_or_else(|| Rc::new(RefCell::new(NpcView::default())))
}

/// `npc.spawn(id, opts)`.
fn spawn(lua: &Lua, sh: &Sh, host: &Host, ver: &Ver, args: MultiValue) -> mlua::Result<MultiValue> {
    let view = view_of(sh);
    if !view.borrow().may(SPAWN) {
        return refused(lua, "not_allowed");
    }
    let mut args = args.into_iter();
    let id = String::from_utf8_lossy(&string(
        &args.next().unwrap_or(mlua::Value::Nil),
        "the NPC id",
    )?)
    .into_owned();
    let mlua::Value::Table(opts) = args.next().unwrap_or(mlua::Value::Nil) else {
        return Err(runtime("opts must be a table"));
    };
    let at: mlua::Value = opts.raw_get("at")?;
    if at.is_nil() {
        return Err(runtime("opts.at is required"));
    }
    let point = place(&sh.borrow(), &view.borrow(), &at)?;
    let mut params: Vec<(String, String)> = Vec::new();
    match opts.raw_get::<mlua::Value>("params")? {
        mlua::Value::Nil => {}
        mlua::Value::Table(t) => {
            for pair in t.pairs::<mlua::Value, mlua::Value>() {
                let (k, v) = pair?;
                let key =
                    String::from_utf8_lossy(&string(&k, "a spawn parameter's name")?).into_owned();
                let value = param_text(&v, &key)?;
                params.push((key, value));
            }
            params.sort();
        }
        _ => return Err(runtime("opts.params must be a table")),
    }
    // checked, but no spawn waits for room yet (oss-server#561)
    if !matches!(
        opts.raw_get::<mlua::Value>("queue")?,
        mlua::Value::Nil | mlua::Value::Boolean(_)
    ) {
        return Err(runtime("opts.queue must be a boolean"));
    }
    if !charge(sh, host, COST_SPAWN) {
        return refused(lua, "quota");
    }
    let mut v = view.borrow_mut();
    let Some(full) = v.qualify(&id) else {
        return refused(lua, "not_allowed");
    };
    let Some(def) = v.defs.get(&full).cloned() else {
        return refused(lua, "unknown");
    };
    let Some((x, y)) = point else {
        return refused(lua, "unknown");
    };
    if def
        .params
        .iter()
        .any(|p| !params.iter().any(|(k, _)| k == p))
    {
        return refused(lua, "missing_param");
    }
    let room = match &v.at_once {
        Some(a) => v.handles.values().filter(|h| h.alive).count() < a.limit,
        None => v.room.is_none_or(|r| r > 0),
    };
    if !room {
        return refused(lua, "full");
    }
    let mut h = Handle {
        id: full.clone(),
        alive: true,
        pos: (x, y),
        ..Handle::default()
    };
    if let Some(r) = v.room.as_mut() {
        *r -= 1;
    }
    if let Some(a) = v.at_once.as_mut() {
        h.pid = Some(a.next_pid);
        a.next_pid = a.next_pid.wrapping_add(1);
        if let Some((hp, state)) = a.stats.get(&full) {
            h.hp = Some((*hp, *hp));
            h.state = Some(state.clone());
            h.phase = Some(0);
        }
    }
    let pid = h.pid;
    let n = v.push(h);
    drop(v);
    // a host that spawns at once has the NPC's body in the arena already
    if let Some(pid) = pid {
        sh.borrow_mut().players.push(super::api::PlayerInfo {
            pid,
            name: def.name.clone(),
            ship: 0,
            freq: 9999,
            x,
            y,
            bot: true,
            npc: Some(full.clone()),
            ..super::api::PlayerInfo::default()
        });
    }
    let out = Out::NpcSpawn {
        handle: n,
        id: full,
        pid,
        x,
        y,
        params,
    };
    record(ver, host, out);
    handle_table(lua, sh, host, ver, n)?.into_lua_multi(lua)
}

/// `npc.find(filter)`.
fn find(lua: &Lua, sh: &Sh, host: &Host, ver: &Ver, filter: mlua::Value) -> mlua::Result<Table> {
    let (id, alive) = match &filter {
        mlua::Value::Nil => (None, None),
        mlua::Value::Table(t) => {
            let id = match t.raw_get::<mlua::Value>("id")? {
                mlua::Value::Nil => None,
                v => Some(String::from_utf8_lossy(&string(&v, "filter.id")?).into_owned()),
            };
            let alive = match t.raw_get::<mlua::Value>("alive")? {
                mlua::Value::Nil => None,
                mlua::Value::Boolean(b) => Some(b),
                _ => return Err(runtime("filter.alive must be a boolean")),
            };
            // a group: no NPC of this module is in one yet
            if !t.raw_get::<mlua::Value>("group")?.is_nil() {
                return lua.create_table();
            }
            (id, alive)
        }
        _ => return Err(runtime("the filter must be a table")),
    };
    let view = view_of(sh);
    let numbers: Vec<u32> = {
        let v = view.borrow();
        let want = id.as_deref().and_then(|i| v.qualify(i));
        if id.is_some() && want.is_none() {
            Vec::new()
        } else {
            v.handles
                .iter()
                .filter(|(_, h)| want.as_ref().is_none_or(|w| &h.id == w))
                .filter(|(_, h)| alive.is_none_or(|a| h.alive == a))
                .map(|(&n, _)| n)
                .collect()
        }
    };
    let out = lua.create_table()?;
    for n in numbers {
        out.raw_push(handle_table(lua, sh, host, ver, n)?)?;
    }
    Ok(out)
}

/// A handle action's work, once allowed and charged.
enum Act {
    Signal(String),
    Heal(i64),
    Despawn,
}

/// A handle: a table of methods on handle `n`.
fn handle_table(lua: &Lua, sh: &Sh, host: &Host, ver: &Ver, n: u32) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    // the reads: id, alive and pending also after death, the rest while it lives
    let s = sh.clone();
    t.raw_set(
        "id",
        lua.create_function(move |_, _: MultiValue| {
            Ok(view_of(&s).borrow().handle(n).map(|h| h.id.clone()))
        })?,
    )?;
    let s = sh.clone();
    t.raw_set(
        "alive",
        lua.create_function(move |_, _: MultiValue| {
            Ok(view_of(&s).borrow().handle(n).is_some_and(|h| h.alive))
        })?,
    )?;
    let s = sh.clone();
    t.raw_set(
        "pending",
        lua.create_function(move |_, _: MultiValue| {
            Ok(view_of(&s).borrow().handle(n).is_some_and(|h| h.pending))
        })?,
    )?;
    for (name, f) in [
        (
            "pid",
            (|h: &Handle| h.pid.map(i64::from)) as fn(&Handle) -> Option<i64>,
        ),
        ("hp", |h| h.hp.map(|(hp, _)| hp)),
        ("hp_max", |h| h.hp.map(|(_, max)| max)),
        ("phase", |h| h.phase),
    ] {
        let s = sh.clone();
        t.raw_set(
            name,
            lua.create_function(move |_, _: MultiValue| {
                let v = view_of(&s);
                let v = v.borrow();
                Ok(v.handle(n).filter(|h| h.alive).and_then(f))
            })?,
        )?;
    }
    let s = sh.clone();
    t.raw_set(
        "state",
        lua.create_function(move |_, _: MultiValue| {
            let v = view_of(&s);
            let v = v.borrow();
            Ok(v.handle(n)
                .filter(|h| h.alive)
                .and_then(|h| h.state.clone()))
        })?,
    )?;
    let s = sh.clone();
    t.raw_set(
        "pos",
        lua.create_function(move |lua, _: MultiValue| {
            let v = view_of(&s);
            let v = v.borrow();
            match v.handle(n).filter(|h| h.alive) {
                Some(h) => (h.pos.0, h.pos.1).into_lua_multi(lua),
                None => mlua::Value::Nil.into_lua_multi(lua),
            }
        })?,
    )?;
    // no NPC of this module is in a group until npc.spawn_group
    t.raw_set(
        "group",
        lua.create_function(|_, _: MultiValue| Ok(mlua::Value::Nil))?,
    )?;
    // the actions the engine has host calls for
    for name in ["signal", "heal", "despawn"] {
        let (s, h, v) = (sh.clone(), host.clone(), ver.clone());
        t.raw_set(
            name,
            lua.create_function(move |lua, args: MultiValue| act(lua, &s, &h, &v, n, name, args))?,
        )?;
    }
    Ok(t)
}

/// A handle action `name` on handle `n`: access, then arguments, then cost,
/// then whether it lives.
fn act(
    lua: &Lua,
    sh: &Sh,
    host: &Host,
    ver: &Ver,
    n: u32,
    name: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let view = view_of(sh);
    if !view.borrow().may(SPAWN) {
        return refused(lua, "not_allowed");
    }
    // the first argument is the handle itself (h:act(...))
    let mut args = args.into_iter().skip(1);
    let mut next = || args.next().unwrap_or(mlua::Value::Nil);
    let what = match name {
        "signal" => {
            let s = text(&next(), "the signal", 64)?;
            if s.is_empty() {
                return Err(runtime("the signal must not be empty"));
            }
            Act::Signal(s)
        }
        "heal" => {
            let amount = integer(&next(), "the amount")?;
            if !(1..=1_000_000).contains(&amount) {
                return Err(runtime("the amount must be 1 to 1000000"));
            }
            Act::Heal(amount)
        }
        _ => Act::Despawn,
    };
    if !charge(sh, host, COST_ACTION) {
        return refused(lua, "quota");
    }
    let mut v = view.borrow_mut();
    let Some(h) = v.handle_mut(n).filter(|h| h.alive) else {
        return refused(lua, "dead");
    };
    let id = h.id.clone();
    if matches!(what, Act::Despawn) {
        h.alive = false;
    }
    drop(v);
    let out = match what {
        Act::Signal(name) => Out::NpcAction {
            handle: n,
            id,
            act: super::api::NpcAct::Signal(name),
        },
        Act::Heal(amount) => Out::NpcAction {
            handle: n,
            id,
            act: super::api::NpcAct::Heal(amount),
        },
        Act::Despawn => Out::NpcAction {
            handle: n,
            id,
            act: super::api::NpcAct::Despawn,
        },
    };
    record(ver, host, out);
    true.into_lua_multi(lua)
}

/// A player id argument.
fn pid_arg(v: &mlua::Value) -> mlua::Result<u16> {
    u16::try_from(integer(v, "the player id")?).map_err(|_| runtime("no such player id"))
}

/// Whether `pid` is a bot or an NPC: in the arena's players with
/// `bot = true`.
fn is_bot(sh: &Shared, pid: u16) -> bool {
    sh.players.iter().any(|p| p.pid == pid && p.bot)
}

/// Whether `pid` is a player of the module's arena.
fn in_arena(sh: &Shared, pid: u16) -> bool {
    sh.players.iter().any(|p| p.pid == pid)
}

/// `rpg.grant(pid, xp, reason)`.
fn grant(lua: &Lua, sh: &Sh, host: &Host, ver: &Ver, args: MultiValue) -> mlua::Result<MultiValue> {
    let view = view_of(sh);
    if !view.borrow().may(REWARDS) {
        return refused(lua, "not_allowed");
    }
    let mut args = args.into_iter();
    let mut next = || args.next().unwrap_or(mlua::Value::Nil);
    let pid = pid_arg(&next())?;
    let xp = integer(&next(), "the experience")?;
    if !(1..=MAX_GRANT).contains(&xp) {
        return Err(runtime(format!("the experience must be 1 to {MAX_GRANT}")));
    }
    let reason = text(&next(), "the reason", MAX_REASON)?;
    if reason.is_empty() {
        return Err(runtime("the reason must not be empty"));
    }
    if !charge(sh, host, COST_GRANT) {
        return refused(lua, "quota");
    }
    if is_bot(&sh.borrow(), pid) {
        return refused(lua, "bot");
    }
    if !in_arena(&sh.borrow(), pid) {
        return refused(lua, "unknown");
    }
    let total = {
        let mut v = view.borrow_mut();
        let p = v.rpg.entry(pid).or_default();
        p.xp = p.xp.saturating_add(xp as u64);
        p.xp
    };
    record(
        ver,
        host,
        Out::RpgGrant {
            pid,
            xp,
            reason,
            total,
        },
    );
    (total as i64).into_lua_multi(lua)
}

/// A flag name: `<pack_id>/<name>` of a pack the module may use, or a bare
/// name of the own pack. `None` for a pack it may not use.
fn flag_name(view: &NpcView, v: &mlua::Value) -> mlua::Result<Option<String>> {
    let name = text(v, "the flag", MAX_FLAG + 64)?;
    let bare = name.rsplit_once('/').map_or(name.as_str(), |(_, n)| n);
    if bare.is_empty() || bare.len() > MAX_FLAG {
        return Err(runtime(format!("a flag name is 1 to {MAX_FLAG} bytes")));
    }
    Ok(view.qualify(&name))
}

/// `rpg.set_flag(pid, name, on)`.
fn set_flag(
    lua: &Lua,
    sh: &Sh,
    host: &Host,
    ver: &Ver,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let view = view_of(sh);
    if !view.borrow().may(REWARDS) {
        return refused(lua, "not_allowed");
    }
    let mut args = args.into_iter();
    let mut next = || args.next().unwrap_or(mlua::Value::Nil);
    let pid = pid_arg(&next())?;
    let name = flag_name(&view.borrow(), &next())?;
    let on = match next() {
        mlua::Value::Boolean(b) => b,
        _ => return Err(runtime("on must be a boolean")),
    };
    if !charge(sh, host, COST_FLAG) {
        return refused(lua, "quota");
    }
    let own = view.borrow().own.clone();
    // only the own pack's flags are set
    let Some(name) = name.filter(|n| n.split_once('/').is_some_and(|(p, _)| p == own)) else {
        return refused(lua, "not_allowed");
    };
    if is_bot(&sh.borrow(), pid) {
        return refused(lua, "bot");
    }
    if !in_arena(&sh.borrow(), pid) {
        return refused(lua, "unknown");
    }
    {
        let mut v = view.borrow_mut();
        let flags = &mut v.rpg.entry(pid).or_default().flags;
        if on {
            flags.insert(name.clone());
        } else {
            flags.remove(&name);
        }
    }
    record(ver, host, Out::RpgFlag { pid, name, on });
    true.into_lua_multi(lua)
}

/// The handler table's name for `rpg.on("level_up")`, fired by the host.
pub const LEVEL_UP: &str = "rpg.level_up";

/// Installs `npc` and `rpg` for an admitted module ([`Shared::npc`]).
pub(crate) fn install(api: &ServerApi, lua: &Lua, env: &Table, host: &Host) -> mlua::Result<()> {
    if api.shared.borrow().npc.is_none() {
        return Ok(());
    }
    let npc = lua.create_table()?;
    let (s, h, v) = (api.shared.clone(), host.clone(), api.version.clone());
    npc.raw_set(
        "spawn",
        lua.create_function(move |lua, args: MultiValue| spawn(lua, &s, &h, &v, args))?,
    )?;
    let (s, h, v) = (api.shared.clone(), host.clone(), api.version.clone());
    npc.raw_set(
        "find",
        lua.create_function(move |lua, filter: mlua::Value| find(lua, &s, &h, &v, filter))?,
    )?;
    env.raw_set("npc", npc)?;

    let rpg = lua.create_table()?;
    for (name, read) in [("xp", true), ("level", false)] {
        let s = api.shared.clone();
        rpg.raw_set(
            name,
            lua.create_function(move |_, pid: mlua::Value| {
                let pid = pid_arg(&pid)?;
                let v = view_of(&s);
                let v = v.borrow();
                let p = v.rpg.get(&pid);
                Ok(if read {
                    p.map_or(0, |p| p.xp as i64)
                } else {
                    p.map_or(1, |p| p.level)
                })
            })?,
        )?;
    }
    let s = api.shared.clone();
    rpg.raw_set(
        "flag",
        lua.create_function(move |_, (pid, name): (mlua::Value, mlua::Value)| {
            let pid = pid_arg(&pid)?;
            let v = view_of(&s);
            let v = v.borrow();
            let Some(name) = flag_name(&v, &name)? else {
                return Ok(false);
            };
            Ok(v.rpg.get(&pid).is_some_and(|p| p.flags.contains(&name)))
        })?,
    )?;
    let (s, h, v) = (api.shared.clone(), host.clone(), api.version.clone());
    rpg.raw_set(
        "grant",
        lua.create_function(move |lua, args: MultiValue| grant(lua, &s, &h, &v, args))?,
    )?;
    let (s, h, v) = (api.shared.clone(), host.clone(), api.version.clone());
    rpg.raw_set(
        "set_flag",
        lua.create_function(move |lua, args: MultiValue| set_flag(lua, &s, &h, &v, args))?,
    )?;
    let version = api.version.clone();
    rpg.raw_set(
        "on",
        lua.create_function(move |lua, (event, f): (mlua::Value, mlua::Value)| {
            let name = String::from_utf8_lossy(&string(&event, "the event")?).into_owned();
            if name != "level_up" {
                return Err(runtime(format!("unknown rpg event '{name}'")));
            }
            let mlua::Value::Function(f) = f else {
                return Err(runtime("the handler must be a function"));
            };
            super::api::add_handler(lua, &version, LEVEL_UP, f)
        })?,
    )?;
    env.raw_set("rpg", rpg)
}

/// The most bytes of a pack's `server/` files read for a module.
const MAX_PACK_BYTES: u64 = 4 * 1024 * 1024;

/// Whether `[Npc] Packs` directory `name` names a pack id of its own, by
/// [`crate::modules::npc::dialogue::pack_id`]'s rule: a feature bundle's
/// `features/<id>/<version>` names `<id>`, any other its last part.
fn names_pack_id(name: &str) -> bool {
    let parts: Vec<&str> = name.trim_end_matches('/').split('/').collect();
    let id = match parts.as_slice() {
        ["features", id, _version] => Some(*id),
        _ => parts.last().copied(),
    };
    id.is_some_and(crate::modules::extension::valid_pack_id)
}

/// One `[Npc] Packs` directory as a module sees it.
#[derive(Clone, Debug, Default)]
pub struct PackNpcs {
    /// The pack's id, as the NPC module names it from its directory
    /// ([`crate::modules::npc::dialogue::pack_id`]).
    pub id: String,
    /// Its valid NPCs, by bare id.
    pub npcs: BTreeMap<String, NpcInfo>,
    /// Its places, in pixels.
    pub places: BTreeMap<String, (u16, u16)>,
}

/// Reads pack directory `dir` (named `name` in `[Npc] Packs`): its valid
/// NPCs, as the pack checker finds them, and its places. `None` if it
/// can't be read or is too big; the NPC module logs why when it builds the
/// arena's world. `None` too, with a warning, for a directory whose name is
/// no pack id: the NPC module names it by its fallback id, which a module
/// whose own pack or `npcs` is that id would then take as its own (#594).
pub fn read_pack(dir: &std::path::Path, name: &str) -> Option<PackNpcs> {
    if !names_pack_id(name) {
        // once per folder: every module's load and reload reads the packs
        static WARNED: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());
        let first = WARNED
            .lock()
            .map_or(true, |mut w| w.insert(name.to_owned()));
        if first {
            tracing::warn!(target: "lua", folder = name, "an [Npc] Packs folder whose name is no pack id: no module reads its NPCs");
        }
        return None;
    }
    fn walk(
        base: &std::path::Path,
        rel: &str,
        files: &mut BTreeMap<String, String>,
        bytes: &mut u64,
    ) -> Option<()> {
        let mut entries: Vec<_> = std::fs::read_dir(base.join(rel)).ok()?.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let file = e.file_name().to_string_lossy().into_owned();
            if file.starts_with('.') {
                continue;
            }
            let path = format!("{rel}/{file}");
            let t = e.file_type().ok()?;
            if t.is_dir() {
                walk(base, &path, files, bytes)?;
            } else if t.is_file() {
                *bytes += e.metadata().ok()?.len();
                if *bytes > MAX_PACK_BYTES {
                    return None;
                }
                let text = String::from_utf8(std::fs::read(base.join(&path)).ok()?).ok()?;
                files.insert(path, text);
            }
        }
        Some(())
    }
    let mut files = BTreeMap::new();
    walk(dir, "server", &mut files, &mut 0)?;
    let report = oss_npc::check::check_report(
        &oss_npc::check::parse_pack(files.clone()),
        &oss_npc::check::CheckContext::default(),
    );
    let npcs = report
        .npcs
        .into_iter()
        .map(|n| {
            let name = files
                .get(&n.file)
                .and_then(|t| t.parse::<toml::Table>().ok())
                .and_then(|t| {
                    t.get("name")
                        .and_then(toml::Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| n.id.clone());
            (
                n.id,
                NpcInfo {
                    name,
                    params: n.params,
                },
            )
        })
        .collect();
    let places = files
        .get("server/places.toml")
        .map(|t| places_of(t))
        .unwrap_or_default();
    Some(PackNpcs {
        // as the NPC module names the pack (and keys its progress): a
        // feature bundle's `features/<id>/<version>` is `<id>`
        id: crate::modules::npc::dialogue::pack_id(&[name.to_owned()]),
        npcs,
        places,
    })
}

/// A place's point from `server/places.toml`'s text, as the quest host
/// places a spawn: a point or a circle's centre, a rectangle's middle, a
/// polygon's mean.
pub fn places_of(text: &str) -> BTreeMap<String, (u16, u16)> {
    let Ok(t) = text.parse::<toml::Table>() else {
        return BTreeMap::new();
    };
    let int = |c: &toml::Table, k: &str| c.get(k).and_then(toml::Value::as_integer).unwrap_or(0);
    let pair = |v: &toml::Value| -> Option<(i64, i64)> {
        let a = v.as_array()?;
        Some((a.first()?.as_integer()?, a.get(1)?.as_integer()?))
    };
    let mut out = BTreeMap::new();
    let section = |k: &str| {
        t.get(k)
            .and_then(toml::Value::as_table)
            .cloned()
            .unwrap_or_default()
    };
    for (name, v) in section("circle") {
        if let Some(c) = v.as_table() {
            out.insert(name, (int(c, "x"), int(c, "y")));
        }
    }
    for (name, v) in section("rect") {
        if let Some(c) = v.as_table() {
            let [x, y, w, h] = ["x", "y", "w", "h"].map(|k| int(c, k));
            out.insert(
                name,
                (
                    x.saturating_add(w.div_euclid(2)),
                    y.saturating_add(h.div_euclid(2)),
                ),
            );
        }
    }
    for (name, v) in section("polygon") {
        let pts: Vec<(i64, i64)> = v
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(pair)
            .collect();
        let len = pts.len().max(1) as i128;
        let mean = |f: fn(&(i64, i64)) -> i64| {
            let sum: i128 = pts.iter().map(|p| i128::from(f(p))).sum();
            i64::try_from(sum / len).unwrap_or(0)
        };
        out.insert(name, (mean(|p| p.0), mean(|p| p.1)));
    }
    for (name, v) in section("point") {
        if let Some(p) = pair(&v) {
            out.insert(name, p);
        }
    }
    out.into_iter()
        .map(|(k, (x, y))| (k, (clamp(x), clamp(y))))
        .collect()
}

/// The words of `[Lua] NpcModules`: whether module `id`, installed from a
/// feature bundle when `bundled`, is admitted. Absent: `bundles`.
pub fn admitted(setting: Option<&str>, id: &str, bundled: bool) -> bool {
    setting
        .unwrap_or("bundles")
        .split_whitespace()
        .any(|w| (w == "bundles" && bundled) || w.eq_ignore_ascii_case(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handle(alive: bool) -> Handle {
        Handle {
            alive,
            ..Handle::default()
        }
    }

    /// At the bound a dead handle is forgotten wherever it is, not only
    /// the oldest, and the others keep their numbers.
    #[test]
    fn a_dead_handle_is_forgotten_at_the_bound_wherever_it_is() {
        let mut v = NpcView::default();
        for i in 0..MAX_HANDLES {
            assert_eq!(v.push(handle(i != 100)), i as u32 + 1);
        }
        let n = v.push(handle(true));
        assert_eq!(n, MAX_HANDLES as u32 + 1);
        assert_eq!(v.handles.len(), MAX_HANDLES, "bounded");
        assert!(v.handle(101).is_none(), "the dead one forgotten");
        assert!(v.handle(1).is_some_and(|h| h.alive), "the oldest kept");
        assert!(v.handle(102).is_some(), "the numbers kept");
    }

    /// A handle reads its NPC only from the world it was spawned in.
    #[test]
    fn a_handle_of_another_world_or_none_is_dead() {
        let mut v = NpcView::default();
        let n = v.push(Handle {
            id: "p/drone".into(),
            npc: Some(0),
            born: 50,
            alive: true,
            ..Handle::default()
        });
        v.world.insert(
            0,
            WorldNpc {
                id: "drone".into(),
                alive: true,
                pid: None,
                pos: (0, 0),
                hp: (1, 1),
                state: String::new(),
                phase: 0,
            },
        );
        v.sync(Some(51));
        assert!(
            v.handle(n).is_some_and(|h| h.alive),
            "the same world, a tick on"
        );
        v.sync(Some(900));
        assert!(v.handle(n).is_some_and(|h| !h.alive), "built anew");
        let m = v.push(Handle {
            id: "p/drone".into(),
            npc: Some(0),
            born: 900,
            alive: true,
            ..Handle::default()
        });
        v.sync(None);
        assert!(v.handle(m).is_some_and(|h| !h.alive), "no world");
    }
}
