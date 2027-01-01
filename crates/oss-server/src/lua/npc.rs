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
//! which holds the worlds. `npc.roll_loot` alone reaches the engine when
//! called (below). So a handle spawned in a call has no player id,
//! health or state until the host has spawned it: `h:pid()`, `h:hp()`,
//! `h:state()` and `h:phase()` answer `nil` until then, and `h:pos()` the
//! point asked for. A handle whose world is dropped or built anew is dead,
//! and a module reloaded or stopped before its spawn is made loses it: a
//! reload's new handles start empty, and the NPCs the old version spawned
//! stay in the world, owned by no module.
//!
//! **Groups, spawners and actions** (0.17.0). `npc.spawn_group` spawns its
//! NPCs as one spawn group of the engine, all or none: the host checks the
//! room for all of them before it spawns any. `npc.spawner` is the engine's
//! module spawner: the arena's modules share its numbers and its limit of
//! 32 ([`SpawnerBook`]), a version that stops or is reloaded stops its
//! spawners, and a world dropped or built anew has none, so its spawners
//! are gone. The actions `set_state`, `say`, `use_skill`, `move_to` and
//! `set_encounter_open` are the engine's host calls, answered when called
//! from what the module's view knows: the NPC's states, skills, background
//! skills and whether it has an `[encounter]`, read with its pack, and the
//! arena's living players. The engine queues them with `signal` and `heal`
//! for its next step, so they keep the order called, and an action called
//! in the run that spawned its NPC is made right after the spawn, before
//! the NPC's first update.
//!
//! **Damage** (0.18.0). `h:damage(amount, pid)` is the engine's `damage`
//! host call, queued as the other actions are: `amount` is passed on as
//! given, for the engine to cap at 1,000,000. With a `pid` it is that
//! player's hit, crediting their share, XP and loot, so it needs `rewards`
//! too; the `pid` is checked as a bot, then as a living player in the arena,
//! as the view knows them when called. With none it needs only `spawn`, and
//! gives no threat or share.
//!
//! **Loot rolls** (0.18.0). `npc.roll_loot(table, { pid = n })` is the
//! engine's `roll_loot` host call, answered at once: the view holds a
//! [`LootRoller`] for the arena's world, which the host keeps while the
//! worlds are taken, so a roll from a handler run inside the step rolls
//! too. The world is borrowed only for each engine call and never across a
//! zone event or a Lua call, so a roll finds it free; one that finds it busy
//! is a runtime error, never a panic. Rolls draw from the engine's stream
//! `loot:host` in the order they are made, so those made inside a step come
//! in its handlers' order. The table is a bare id of the own pack's or
//! `<pack_id>/<id>` of a pack the module may use; a table the world lacks,
//! or no world, is `nil, "unknown"`. What is won is paid at the host's next
//! tick through the NPC module's loot payment, the one a kill's loot takes,
//! and shown as one loot HUD (or a chat line): not to a player who left the
//! arena since, or another who took their id.
//!
//! **Not yet.** `npc.on` and `npc.on_group_cleared` for
//! the NPC module's hook tap (oss-server#561); `quest` for oss-server#550.
//! Until then they are absent (`nil`), so a module can test for them. Until
//! the spawn queue's grants reach a module (oss-server#561), `queue = true`
//! changes nothing: a spawn at the limit answers `nil, "full"` either way,
//! and `h:pending()` is always `false`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use oss_sandbox::Host;
use oss_sandbox::mlua::{self, IntoLuaMulti, Lua, MultiValue, Table};

use super::api::{Out, ServerApi, Shared, Version, integer, record, runtime, string, text};
use super::game::ACTIONS_PER_SECOND;

/// What `npc_access` may hold, and the default.
pub const SPAWN: &str = "spawn";
/// Paying players: `npc.roll_loot`, `rpg.grant`, `rpg.set_flag` and
/// `h:damage` with a `pid`.
pub const REWARDS: &str = "rewards";

/// Costs against the action quota (lua-server-api "Costs").
const COST_SPAWN: u32 = 5;
const COST_SPAWNER: u32 = 10;
const COST_ACTION: u32 = 1;
const COST_GRANT: u32 = 1;
const COST_FLAG: u32 = 1;
const COST_ROLL: u32 = 2;

/// Longest `rpg.grant` reason, and `rpg.grant`'s range of experience.
pub const MAX_REASON: usize = 64;
const MAX_GRANT: i64 = 1_000_000;
/// Longest flag name, without its pack.
const MAX_FLAG: usize = 64;
/// The longest loot table name taken, `<pack_id>/<id>` with its pack.
const MAX_TABLE: usize = 160;
/// Most handles a module keeps: older dead ones are forgotten past it.
pub const MAX_HANDLES: usize = 4096;
/// Most NPCs in one `npc.spawn_group`.
const MAX_GROUP: i64 = 16;
/// Most module spawners an arena runs at once, of all its modules.
pub const MAX_SPAWNERS: usize = 32;
/// The highest module spawner number.
const MAX_SPAWNER_NUMBER: u32 = 2_147_483_647;
/// Longest `h:say` text.
const MAX_SAY: usize = 200;

/// One NPC a module may spawn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NpcInfo {
    /// Its display name.
    pub name: String,
    /// Its spawn parameters, without `$`.
    pub params: Vec<String>,
    /// Its behaviour states' ids.
    pub states: BTreeSet<String>,
    /// Its skills' ids.
    pub skills: BTreeSet<String>,
    /// The skills a phase runs in the background: not for `h:use_skill`.
    pub background: BTreeSet<String>,
    /// Whether it has an `[encounter]`.
    pub encounter: bool,
}

/// An arena's module spawners (0.17.0), of all the modules running there:
/// the numbers running or asked for, and the last number given.
#[derive(Debug)]
pub struct SpawnerBook {
    /// The numbers running, or asked for and not yet refused.
    pub running: BTreeSet<u32>,
    /// The numbers of a version being replaced, while its successor loads:
    /// not given again, and not counted against the limit, since they stop
    /// before the new version's spawners start if it loads.
    pub leaving: BTreeSet<u32>,
    /// The last number given.
    pub last: u32,
    /// How many may run at once.
    pub limit: usize,
}

impl Default for SpawnerBook {
    fn default() -> Self {
        SpawnerBook {
            running: BTreeSet::new(),
            leaving: BTreeSet::new(),
            last: 0,
            limit: MAX_SPAWNERS,
        }
    }
}

impl SpawnerBook {
    /// A number for a new spawner: the one after the last given, past the
    /// running and leaving ones, from 1 again after [`MAX_SPAWNER_NUMBER`].
    /// `None` at the limit.
    fn take(&mut self) -> Option<u32> {
        if self.running.len() >= self.limit {
            return None;
        }
        loop {
            self.last = if self.last >= MAX_SPAWNER_NUMBER {
                1
            } else {
                self.last + 1
            };
            if !self.leaving.contains(&self.last) && self.running.insert(self.last) {
                return Some(self.last);
            }
        }
    }

    /// Frees number `n`, running or leaving.
    pub(crate) fn free(&mut self, n: u32) {
        self.running.remove(&n);
        self.leaving.remove(&n);
    }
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
    /// Its group's number, if `npc.spawn_group` spawned it.
    pub group: Option<u32>,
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

/// One drop `npc.roll_loot` rolled (0.18.0), as the engine's `loot` event
/// has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LootRoll {
    /// `points`, `credits` or `item`.
    pub kind: String,
    /// How many.
    pub amount: i64,
    /// The item's id, for an item.
    pub item: Option<String>,
    /// The draw, 1 to 100.
    pub roll: i64,
    /// The most it could be to win.
    pub need: i64,
    /// Whether it was won.
    pub won: bool,
}

/// Why a loot roll was not made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RollRefused {
    /// No such table, or no world to roll it in.
    Unknown,
    /// The world is in another engine call: a roll made from inside one.
    Busy,
}

/// What rolls loot tables for `npc.roll_loot`: the arena's NPC engine
/// (`npc::world::EngineRoller`), or a test host's.
pub trait LootRoller: std::fmt::Debug {
    /// Rolls `table` (`<pack_id>/<id>`) for player `pid` now, with the
    /// whole share.
    fn roll(&self, table: &str, pid: u16) -> Result<Vec<LootRoll>, RollRefused>;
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
    /// Those of them that are areas (circles, rectangles and polygons),
    /// which a spawner may take as its region.
    pub areas: BTreeSet<String>,
    /// How many more NPCs may spawn in the arena now; `None`: no bound.
    pub room: Option<usize>,
    /// The handles it spawned, by number (from 1). Past [`MAX_HANDLES`]
    /// a dead one is forgotten for each new one; its number then reads as
    /// no handle, and numbers are never given again.
    pub handles: BTreeMap<u32, Handle>,
    /// The last number given.
    pub last: u32,
    /// The last group number given.
    pub groups: u32,
    /// The arena's module spawners, shared with its other modules' views.
    pub spawners: Rc<RefCell<SpawnerBook>>,
    /// This module's spawners running or asked for, by number: the build
    /// tick of the world it was started in, once the host has started it.
    pub mine: BTreeMap<u32, Option<i64>>,
    /// The arena's NPCs, by world index, as the host last read them.
    pub world: BTreeMap<usize, WorldNpc>,
    /// The arena's players' progress, by player id.
    pub rpg: BTreeMap<u16, RpgPlayer>,
    /// For a host that spawns as the call runs (the conformance tests'):
    /// the next player id to give an NPC, and the NPC's health and state
    /// to give it.
    pub at_once: Option<AtOnce>,
    /// This version's own number among every view the host made, so its
    /// spawn groups are not taken for another version's in the same world.
    pub serial: u64,
    /// The arena's loot roller: `None` while it has no world.
    pub roller: Option<Rc<dyn LootRoller>>,
    /// The rolls made, for each roll's number.
    pub rolls: u64,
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
    /// Spawns are made when the run that asked for them ends, as a zone
    /// may make them (0.16.0): in that run a handle has no player id,
    /// health, state or phase, and its NPC's player is not yet in the arena.
    pub late: bool,
    /// The handles spawned late, whose NPCs [`NpcView::settle`] makes.
    pub unmade: Vec<u32>,
}

/// A late spawn [`NpcView::settle`] made: its handle, player id, name, id
/// and place.
pub type Settled = (u32, u16, String, String, (u16, u16));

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
        // a world dropped or built anew has no module spawners
        let gone: Vec<u32> = self
            .mine
            .iter()
            .filter(|(_, b)| b.is_some_and(|b| born.is_none_or(|w| (w - b).abs() > 1)))
            .map(|(&n, _)| n)
            .collect();
        for n in gone {
            self.mine.remove(&n);
            self.spawners.borrow_mut().free(n);
        }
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

    /// For a host that spawns late ([`AtOnce::late`]): makes the NPCs of the
    /// last run's spawns, as the next step finds them. Returns each one's
    /// handle, player id, name, id and place, for the host to add its body.
    pub fn settle(&mut self) -> Vec<Settled> {
        let Some(a) = self.at_once.as_mut() else {
            return Vec::new();
        };
        let unmade = std::mem::take(&mut a.unmade);
        let mut made = Vec::new();
        for n in unmade {
            let Some(h) = self.handles.get_mut(&n).filter(|h| h.alive) else {
                continue;
            };
            let Some(a) = self.at_once.as_mut() else {
                break;
            };
            let pid = 99u16.wrapping_add(n as u16);
            h.pid = Some(pid);
            if let Some((hp, state)) = a.stats.get(&h.id) {
                h.hp = Some((*hp, *hp));
                h.state = Some(state.clone());
                h.phase = Some(0);
            }
            let name = self
                .defs
                .get(&h.id)
                .map_or_else(|| h.id.clone(), |d| d.name.clone());
            made.push((n, pid, name, h.id.clone(), h.pos));
        }
        made
    }

    /// Stops this version's spawners, as when it stops or is reloaded:
    /// their numbers are free again. Returns those the host started, to
    /// stop in the world.
    pub fn stop_spawners(&mut self) -> Vec<u32> {
        let mine = std::mem::take(&mut self.mine);
        let mut book = self.spawners.borrow_mut();
        mine.into_iter()
            .filter_map(|(n, born)| {
                book.free(n);
                born.map(|_| n)
            })
            .collect()
    }

    /// Forgets spawner `number`, asked for in a call whose effects were
    /// dropped (a budget or memory error): it never starts, so its number
    /// is free.
    pub fn unask_spawner(&mut self, number: u32) {
        if self.mine.remove(&number).is_some() {
            self.spawners.borrow_mut().free(number);
        }
    }

    /// Marks this version's spawners as leaving while its successor loads
    /// (see [`SpawnerBook::leaving`]); returns their numbers.
    pub fn leave_spawners(&mut self) -> BTreeSet<u32> {
        let mut book = self.spawners.borrow_mut();
        let numbers: BTreeSet<u32> = self.mine.keys().copied().collect();
        for &n in &numbers {
            if book.running.remove(&n) {
                book.leaving.insert(n);
            }
        }
        numbers
    }

    /// Takes back this version's leaving spawners, its successor having
    /// failed to load.
    pub fn keep_spawners(&mut self) {
        let mut book = self.spawners.borrow_mut();
        for &n in self.mine.keys() {
            if book.leaving.remove(&n) {
                book.running.insert(n);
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

/// A spawn's parameters from `opts.params`: name and value, sorted.
fn spawn_params(opts: &Table) -> mlua::Result<Vec<(String, String)>> {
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
    Ok(params)
}

/// The NPC id argument and the `opts` table.
fn id_and_opts(args: MultiValue) -> mlua::Result<(String, Table)> {
    let mut args = args.into_iter();
    let id = String::from_utf8_lossy(&string(
        &args.next().unwrap_or(mlua::Value::Nil),
        "the NPC id",
    )?)
    .into_owned();
    let mlua::Value::Table(opts) = args.next().unwrap_or(mlua::Value::Nil) else {
        return Err(runtime("opts must be a table"));
    };
    Ok((id, opts))
}

/// An integer member of `opts` in `range`, or `default` when absent.
fn opt_int(
    opts: &Table,
    key: &str,
    range: std::ops::RangeInclusive<i64>,
    default: Option<i64>,
) -> mlua::Result<i64> {
    let v: mlua::Value = opts.raw_get(key)?;
    if v.is_nil()
        && let Some(d) = default
    {
        return Ok(d);
    }
    let what = format!("opts.{key}");
    let n = integer(&v, &what)?;
    if !range.contains(&n) {
        return Err(runtime(format!(
            "{what} must be {} to {}",
            range.start(),
            range.end()
        )));
    }
    Ok(n)
}

/// The checks after the cost that every spawn shares: the NPC's pack, the
/// NPC, the place and its parameters. The NPC's `<pack_id>/<id>` and
/// definition, or the refusal's code.
fn spawn_target(
    v: &NpcView,
    id: &str,
    point: Option<(u16, u16)>,
    params: &[(String, String)],
) -> Result<(String, NpcInfo, (u16, u16)), &'static str> {
    let full = v.qualify(id).ok_or("not_allowed")?;
    let def = v.defs.get(&full).cloned().ok_or("unknown")?;
    let at = point.ok_or("unknown")?;
    if def
        .params
        .iter()
        .any(|p| !params.iter().any(|(k, _)| k == p))
    {
        return Err("missing_param");
    }
    Ok((full, def, at))
}

/// Room for `count` more NPCs of the module's arena now.
fn has_room(v: &NpcView, count: usize) -> bool {
    match &v.at_once {
        Some(a) => v.handles.values().filter(|h| h.alive).count() + count <= a.limit,
        None => v.room.is_none_or(|r| r >= count),
    }
}

/// Makes the handle of one NPC spawned (or, with a host that spawns at
/// once, its body in the arena) and records its spawn; its number.
#[allow(clippy::too_many_arguments)]
fn spawn_one(
    sh: &Sh,
    host: &Host,
    ver: &Ver,
    full: &str,
    def: &NpcInfo,
    (x, y): (u16, u16),
    params: &[(String, String)],
    group: Option<u32>,
) -> u32 {
    let view = view_of(sh);
    let mut v = view.borrow_mut();
    let mut h = Handle {
        id: full.to_owned(),
        alive: true,
        pos: (x, y),
        group,
        ..Handle::default()
    };
    if let Some(r) = v.room.as_mut() {
        *r = r.saturating_sub(1);
    }
    let late = v.at_once.as_ref().is_some_and(|a| a.late);
    if let Some(a) = v.at_once.as_mut().filter(|a| !a.late) {
        h.pid = Some(a.next_pid);
        a.next_pid = a.next_pid.wrapping_add(1);
        if let Some((hp, state)) = a.stats.get(full) {
            h.hp = Some((*hp, *hp));
            h.state = Some(state.clone());
            h.phase = Some(0);
        }
    }
    let pid = h.pid;
    let n = v.push(h);
    if late && let Some(a) = v.at_once.as_mut() {
        a.unmade.push(n);
    }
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
            npc: Some(full.to_owned()),
            ..super::api::PlayerInfo::default()
        });
    }
    record(
        ver,
        host,
        Out::NpcSpawn {
            handle: n,
            id: full.to_owned(),
            pid,
            x,
            y,
            params: params.to_vec(),
            group,
        },
    );
    n
}

/// `npc.spawn(id, opts)`.
fn spawn(lua: &Lua, sh: &Sh, host: &Host, ver: &Ver, args: MultiValue) -> mlua::Result<MultiValue> {
    let view = view_of(sh);
    if !view.borrow().may(SPAWN) {
        return refused(lua, "not_allowed");
    }
    let (id, opts) = id_and_opts(args)?;
    let at: mlua::Value = opts.raw_get("at")?;
    if at.is_nil() {
        return Err(runtime("opts.at is required"));
    }
    let point = place(&sh.borrow(), &view.borrow(), &at)?;
    let params = spawn_params(&opts)?;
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
    let (full, def, at) = match spawn_target(&view.borrow(), &id, point, &params) {
        Ok(t) => t,
        Err(code) => return refused(lua, code),
    };
    if !has_room(&view.borrow(), 1) {
        return refused(lua, "full");
    }
    let n = spawn_one(sh, host, ver, &full, &def, at, &params, None);
    handle_table(lua, sh, host, ver, n)?.into_lua_multi(lua)
}

/// `npc.spawn_group(id, opts)`: `opts.count` NPCs as one group, or none.
fn spawn_group(
    lua: &Lua,
    sh: &Sh,
    host: &Host,
    ver: &Ver,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let view = view_of(sh);
    if !view.borrow().may(SPAWN) {
        return refused(lua, "not_allowed");
    }
    let (id, opts) = id_and_opts(args)?;
    let count = opt_int(&opts, "count", 1..=MAX_GROUP, None)?;
    let at: mlua::Value = opts.raw_get("at")?;
    if at.is_nil() {
        return Err(runtime("opts.at is required"));
    }
    let point = place(&sh.borrow(), &view.borrow(), &at)?;
    let params = spawn_params(&opts)?;
    if !charge(sh, host, COST_SPAWN + count as u32) {
        return refused(lua, "quota");
    }
    let (full, def, at) = match spawn_target(&view.borrow(), &id, point, &params) {
        Ok(t) => t,
        Err(code) => return refused(lua, code),
    };
    if !has_room(&view.borrow(), count as usize) {
        return refused(lua, "full");
    }
    let group = {
        let mut v = view.borrow_mut();
        v.groups += 1;
        v.groups
    };
    let list = lua.create_table()?;
    for _ in 0..count {
        let n = spawn_one(sh, host, ver, &full, &def, at, &params, Some(group));
        list.raw_push(handle_table(lua, sh, host, ver, n)?)?;
    }
    (list, i64::from(group)).into_lua_multi(lua)
}

/// `npc.spawner(id, opts)`: a module spawner, and its handle.
fn spawner(
    lua: &Lua,
    sh: &Sh,
    host: &Host,
    ver: &Ver,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let view = view_of(sh);
    if !view.borrow().may(SPAWN) {
        return refused(lua, "not_allowed");
    }
    let (id, opts) = id_and_opts(args)?;
    let region = String::from_utf8_lossy(&string(
        &opts.raw_get::<mlua::Value>("region")?,
        "opts.region",
    )?)
    .into_owned();
    let max_alive = opt_int(&opts, "max_alive", 1..=64, None)?;
    let respawn_s = opt_int(&opts, "respawn_s", 0..=86_400, None)?;
    let group_size = opt_int(&opts, "group_size", 1..=MAX_GROUP, Some(1))?;
    let params = spawn_params(&opts)?;
    if !charge(sh, host, COST_SPAWNER) {
        return refused(lua, "quota");
    }
    let mut v = view.borrow_mut();
    let Some(full) = v.qualify(&id) else {
        return refused(lua, "not_allowed");
    };
    let Some(def) = v.defs.get(&full).cloned() else {
        return refused(lua, "unknown");
    };
    // an area: a place of the module's packs that is one, or a map region
    // (the world builds those; a rectangle the arena's owner gave the module
    // is the module's alone, so no area of the world)
    let area = match v.qualify(&region) {
        Some(q) if v.areas.contains(&q) => Some(q),
        _ => {
            let sh = sh.borrow();
            (sh.regions.contains_key(&region) && !sh.owner_regions.contains_key(&region))
                .then(|| region.clone())
        }
    };
    if area.is_none() {
        return refused(lua, "unknown");
    }
    if def
        .params
        .iter()
        .any(|p| !params.iter().any(|(k, _)| k == p))
    {
        return refused(lua, "missing_param");
    }
    let Some(number) = v.spawners.borrow_mut().take() else {
        return refused(lua, "limit");
    };
    v.mine.insert(number, None);
    drop(v);
    record(
        ver,
        host,
        Out::NpcSpawner {
            number,
            id: full,
            region,
            max_alive,
            respawn_s,
            group_size,
            params,
        },
    );
    let t = lua.create_table()?;
    let (s, h, vr) = (sh.clone(), host.clone(), ver.clone());
    t.raw_set(
        "stop",
        lua.create_function(move |lua, _: MultiValue| {
            let view = view_of(&s);
            if !view.borrow().may(SPAWN) {
                return refused(lua, "not_allowed");
            }
            let mut v = view.borrow_mut();
            // stopping a spawner that runs no more does nothing
            if v.mine.remove(&number).is_some() {
                v.spawners.borrow_mut().free(number);
                drop(v);
                record(&vr, &h, Out::NpcSpawnerStop { number });
            }
            true.into_lua_multi(lua)
        })?,
    )?;
    t.into_lua_multi(lua)
}

/// `npc.find(filter)`.
fn find(lua: &Lua, sh: &Sh, host: &Host, ver: &Ver, filter: mlua::Value) -> mlua::Result<Table> {
    let (id, alive, group) = match &filter {
        mlua::Value::Nil => (None, None, None),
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
            let group = match t.raw_get::<mlua::Value>("group")? {
                mlua::Value::Nil => None,
                v => Some(integer(&v, "filter.group")?),
            };
            (id, alive, group)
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
                .filter(|(_, h)| group.is_none_or(|g| h.group.map(i64::from) == Some(g)))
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
    // its group, also after death
    let s = sh.clone();
    t.raw_set(
        "group",
        lua.create_function(move |_, _: MultiValue| {
            Ok(view_of(&s)
                .borrow()
                .handle(n)
                .and_then(|h| h.group)
                .map(i64::from))
        })?,
    )?;
    // the actions, each one the engine has a host call for
    for name in [
        "signal",
        "heal",
        "despawn",
        "set_state",
        "say",
        "use_skill",
        "move_to",
        "set_encounter_open",
        "damage",
    ] {
        let (s, h, v) = (sh.clone(), host.clone(), ver.clone());
        t.raw_set(
            name,
            lua.create_function(move |lua, args: MultiValue| act(lua, &s, &h, &v, n, name, args))?,
        )?;
    }
    Ok(t)
}

/// Whether `pid` is a living player of the module's arena: in a ship, not
/// dead, and no bot.
fn living(sh: &Shared, pid: u16) -> bool {
    sh.players
        .iter()
        .any(|p| p.pid == pid && !p.bot && p.ship < 8 && p.alive)
}

/// A handle action `name` on handle `n`: access, then arguments, then cost,
/// then whether it waits for room, whether it lives, and whether its NPC
/// has what the action names, as the view knows it when called.
fn act(
    lua: &Lua,
    sh: &Sh,
    host: &Host,
    ver: &Ver,
    n: u32,
    name: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    use super::api::NpcAct;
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
            NpcAct::Signal(s)
        }
        "heal" => {
            let amount = integer(&next(), "the amount")?;
            if !(1..=1_000_000).contains(&amount) {
                return Err(runtime("the amount must be 1 to 1000000"));
            }
            NpcAct::Heal(amount)
        }
        "set_state" => {
            NpcAct::SetState(String::from_utf8_lossy(&string(&next(), "the state")?).into_owned())
        }
        "say" => {
            let s = text(&next(), "the text", MAX_SAY)?;
            if s.is_empty() {
                return Err(runtime("the text must not be empty"));
            }
            NpcAct::Say(s)
        }
        "use_skill" => {
            let skill = String::from_utf8_lossy(&string(&next(), "the skill")?).into_owned();
            let pid = match next() {
                mlua::Value::Nil => None,
                v => Some(integer(&v, "the player id")?),
            };
            NpcAct::UseSkill {
                skill,
                // no player has an id past 65535: unknown, below
                pid: pid.map(|p| u16::try_from(p).unwrap_or(u16::MAX)),
            }
        }
        "move_to" => {
            let x = coord(&next(), "x")?;
            let y = coord(&next(), "y")?;
            NpcAct::MoveTo { x, y }
        }
        "set_encounter_open" => match next() {
            mlua::Value::Boolean(b) => NpcAct::SetEncounterOpen(b),
            _ => return Err(runtime("open must be a boolean")),
        },
        "damage" => {
            // passed on as given: the engine caps it at 1,000,000
            let amount = integer(&next(), "the amount")?;
            if amount < 1 {
                return Err(runtime("the amount must be 1 or more"));
            }
            let pid = match next() {
                mlua::Value::Nil => None,
                v => Some(integer(&v, "the player id")?),
            };
            // with a player it pays them (their share, XP and loot)
            if pid.is_some() && !view.borrow().may(REWARDS) {
                return refused(lua, "not_allowed");
            }
            NpcAct::Damage {
                amount,
                // no player has an id past 65535: unknown, below
                pid: pid.map(|p| u16::try_from(p).unwrap_or(u16::MAX)),
            }
        }
        _ => NpcAct::Despawn,
    };
    if !charge(sh, host, COST_ACTION) {
        return refused(lua, "quota");
    }
    let mut v = view.borrow_mut();
    let Some(h) = v.handle(n) else {
        return refused(lua, "dead");
    };
    if h.pending {
        return refused(lua, "pending");
    }
    if !h.alive {
        return refused(lua, "dead");
    }
    let id = h.id.clone();
    // a bot is never paid: checked before an unknown player, so a dead or
    // spectating bot is `bot` (0.18.1)
    if let NpcAct::Damage { pid: Some(p), .. } = &what
        && is_bot(&sh.borrow(), *p)
    {
        return refused(lua, "bot");
    }
    let def = v.defs.get(&id).cloned().unwrap_or_default();
    let known = match &what {
        NpcAct::SetState(state) => def.states.contains(state),
        NpcAct::UseSkill { skill, pid } => {
            def.skills.contains(skill)
                && !def.background.contains(skill)
                && pid.is_none_or(|p| living(&sh.borrow(), p))
        }
        NpcAct::SetEncounterOpen(_) => def.encounter,
        NpcAct::Damage { pid, .. } => pid.is_none_or(|p| living(&sh.borrow(), p)),
        _ => true,
    };
    if !known {
        return refused(lua, "unknown");
    }
    if matches!(what, NpcAct::Despawn)
        && let Some(h) = v.handle_mut(n)
    {
        h.alive = false;
    }
    drop(v);
    record(
        ver,
        host,
        Out::NpcAction {
            handle: n,
            id,
            act: what,
        },
    );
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

/// `npc.roll_loot(table, opts)`.
fn roll_loot(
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
    let name = text(&next(), "the loot table", MAX_TABLE)?;
    let mlua::Value::Table(opts) = next() else {
        return Err(runtime("opts must be a table"));
    };
    let pid = pid_arg(&opts.raw_get::<mlua::Value>("pid")?)?;
    if !charge(sh, host, COST_ROLL) {
        return refused(lua, "quota");
    }
    if is_bot(&sh.borrow(), pid) {
        return refused(lua, "bot");
    }
    if !in_arena(&sh.borrow(), pid) {
        return refused(lua, "unknown");
    }
    let (table, roller) = {
        let v = view.borrow();
        (v.qualify(&name), v.roller.clone())
    };
    let (Some(table), Some(roller)) = (table, roller) else {
        return refused(lua, "unknown");
    };
    let rows = match roller.roll(&table, pid) {
        Ok(rows) => rows,
        Err(RollRefused::Unknown) => return refused(lua, "unknown"),
        Err(RollRefused::Busy) => {
            return Err(runtime(
                "npc.roll_loot: the NPC world is busy (a roll from inside an engine call)",
            ));
        }
    };
    let roll = {
        let mut v = view.borrow_mut();
        v.rolls += 1;
        v.rolls
    };
    let out = lua.create_table()?;
    for (i, row) in rows.into_iter().enumerate() {
        let t = lua.create_table()?;
        t.raw_set("kind", row.kind.as_str())?;
        t.raw_set("amount", row.amount)?;
        t.raw_set("item", row.item.as_deref())?;
        t.raw_set("won", row.won)?;
        t.raw_set("roll", row.roll)?;
        t.raw_set("need", row.need)?;
        out.raw_set(i + 1, t)?;
        record(
            ver,
            host,
            Out::NpcLoot {
                pid,
                table: table.clone(),
                roll,
                row,
            },
        );
    }
    out.into_lua_multi(lua)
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
        "spawn_group",
        lua.create_function(move |lua, args: MultiValue| spawn_group(lua, &s, &h, &v, args))?,
    )?;
    let (s, h, v) = (api.shared.clone(), host.clone(), api.version.clone());
    npc.raw_set(
        "spawner",
        lua.create_function(move |lua, args: MultiValue| spawner(lua, &s, &h, &v, args))?,
    )?;
    let (s, h, v) = (api.shared.clone(), host.clone(), api.version.clone());
    npc.raw_set(
        "find",
        lua.create_function(move |lua, filter: mlua::Value| find(lua, &s, &h, &v, filter))?,
    )?;
    let (s, h, v) = (api.shared.clone(), host.clone(), api.version.clone());
    npc.raw_set(
        "roll_loot",
        lua.create_function(move |lua, args: MultiValue| roll_loot(lua, &s, &h, &v, args))?,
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
    /// Those of its places that are areas.
    pub areas: BTreeSet<String>,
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
            let file = files
                .get(&n.file)
                .and_then(|t| t.parse::<toml::Table>().ok())
                .unwrap_or_default();
            let mut info = npc_info(&file);
            info.name = file
                .get("name")
                .and_then(toml::Value::as_str)
                .map_or_else(|| n.id.clone(), str::to_owned);
            info.params = n.params;
            (n.id, info)
        })
        .collect();
    let text = files.get("server/places.toml");
    let places = text.map(|t| places_of(t)).unwrap_or_default();
    let areas = text.map(|t| areas_of(t)).unwrap_or_default();
    Some(PackNpcs {
        // as the NPC module names the pack (and keys its progress): a
        // feature bundle's `features/<id>/<version>` is `<id>`
        id: crate::modules::npc::dialogue::pack_id(&[name.to_owned()]),
        npcs,
        places,
        areas,
    })
}

/// What an NPC file gives the call-time answers of its handle's actions
/// (0.17.0), as the engine reads them: its `[behaviour]` states' ids, its
/// skills' ids, the skills its phases list in `background`, and whether it
/// has an `[encounter]`.
pub fn npc_info(file: &toml::Table) -> NpcInfo {
    let ids = |list: Option<&toml::Value>| -> BTreeSet<String> {
        list.and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|x| x.get("id").and_then(toml::Value::as_str))
            .map(str::to_owned)
            .collect()
    };
    let background = file
        .get("phase")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|ph| ph.get("background").and_then(toml::Value::as_array))
        .flatten()
        .filter_map(toml::Value::as_str)
        .map(str::to_owned)
        .collect();
    NpcInfo {
        states: ids(file.get("behaviour").and_then(|b| b.get("states"))),
        skills: ids(file.get("skill")),
        background,
        encounter: file.get("encounter").is_some_and(toml::Value::is_table),
        ..NpcInfo::default()
    }
}

/// The places of `server/places.toml`'s text that are areas: its circles,
/// rectangles and polygons, which the engine takes as a spawner's region.
pub fn areas_of(text: &str) -> BTreeSet<String> {
    let Ok(t) = text.parse::<toml::Table>() else {
        return BTreeSet::new();
    };
    ["circle", "rect", "polygon"]
        .into_iter()
        .filter_map(|k| t.get(k).and_then(toml::Value::as_table))
        .flat_map(|sec| sec.keys().cloned())
        .collect()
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

    /// Spawner numbers follow the last one given, past those running, and
    /// begin again at 1 after the highest; none past the limit.
    #[test]
    fn a_spawner_number_follows_the_last_and_skips_the_running() {
        let mut b = SpawnerBook {
            limit: 3,
            ..SpawnerBook::default()
        };
        assert_eq!(b.take(), Some(1));
        assert_eq!(b.take(), Some(2));
        b.running.remove(&1);
        assert_eq!(b.take(), Some(3), "not 1 again at once");
        assert_eq!(b.take(), Some(4));
        assert_eq!(b.take(), None, "at the limit");
        b.running.clear();
        b.running.insert(1);
        b.last = MAX_SPAWNER_NUMBER;
        assert_eq!(b.take(), Some(2), "from 1 again, past the running 1");
    }

    /// While a version's successor loads, its numbers are not given again
    /// and don't count against the limit; a successor that fails gives them
    /// back.
    #[test]
    fn a_reloading_version_s_spawners_leave_room_for_the_new_one() {
        let book = Rc::new(RefCell::new(SpawnerBook {
            limit: 2,
            ..SpawnerBook::default()
        }));
        let mut old = NpcView {
            spawners: book.clone(),
            ..NpcView::default()
        };
        book.borrow_mut().running.extend([1, 2]);
        book.borrow_mut().last = 2;
        old.mine.extend([(1, Some(5)), (2, Some(5))]);
        assert_eq!(book.borrow_mut().take(), None, "at the limit");
        assert_eq!(old.leave_spawners().into_iter().collect::<Vec<_>>(), [1, 2]);
        book.borrow_mut().last = MAX_SPAWNER_NUMBER;
        assert_eq!(
            book.borrow_mut().take(),
            Some(3),
            "not 1 or 2, still leaving"
        );
        assert_eq!(book.borrow_mut().take(), Some(4));
        assert_eq!(book.borrow_mut().take(), None, "the new version's limit");
        // the new version failed: its numbers go, the old one's come back
        book.borrow_mut().running.clear();
        old.keep_spawners();
        assert_eq!(
            book.borrow().running.iter().copied().collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(book.borrow().leaving.is_empty());
        // or it loaded: the old one's stop frees them
        old.leave_spawners();
        assert_eq!(old.stop_spawners(), [1, 2]);
        assert!(book.borrow().leaving.is_empty() && book.borrow().running.is_empty());
    }

    /// A world dropped or built anew has none of the module's spawners,
    /// which free their numbers; one not yet started stays.
    #[test]
    fn a_spawner_goes_with_its_world() {
        let mut v = NpcView::default();
        v.spawners.borrow_mut().running.extend([1, 2, 3]);
        v.mine.extend([(1, Some(50)), (2, None), (3, Some(50))]);
        v.sync(Some(51));
        assert_eq!(v.mine.len(), 3, "the same world");
        v.sync(Some(900));
        assert_eq!(v.mine.keys().copied().collect::<Vec<_>>(), [2]);
        assert_eq!(
            v.spawners
                .borrow()
                .running
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [2]
        );
        v.mine.insert(4, Some(900));
        v.spawners.borrow_mut().running.insert(4);
        v.sync(None);
        assert!(!v.mine.contains_key(&4), "no world");
    }

    /// A version that ends frees every number it holds, and the host stops
    /// those it started.
    #[test]
    fn a_version_that_ends_stops_its_spawners() {
        let mut v = NpcView::default();
        v.spawners.borrow_mut().running.extend([1, 2, 9]);
        v.mine.extend([(1, Some(5)), (2, None)]);
        assert_eq!(v.stop_spawners(), [1]);
        assert!(v.mine.is_empty());
        assert_eq!(
            v.spawners
                .borrow()
                .running
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [9],
            "another module's stays"
        );
    }

    /// The call-time answers read the NPC file as the engine does.
    #[test]
    fn an_npc_file_gives_its_states_skills_background_and_encounter() {
        let file: toml::Table = r#"
[behaviour]
states = [ { id = "idle" }, { id = "chase" } ]
[[skill]]
id = "zap"
[[skill]]
id = "pulse"
[[phase]]
background = ["pulse"]
[encounter]
late_join = "open"
"#
        .parse()
        .expect("toml");
        let info = npc_info(&file);
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
        assert_eq!(info.states, set(&["idle", "chase"]));
        assert_eq!(info.skills, set(&["zap", "pulse"]));
        assert_eq!(info.background, set(&["pulse"]));
        assert!(info.encounter);
        assert!(!npc_info(&toml::Table::new()).encounter);
    }

    /// Circles, rectangles and polygons are areas; points are not.
    #[test]
    fn a_places_areas_are_its_circles_rectangles_and_polygons() {
        let text = "[point]\nhome = [1, 2]\n[circle]\npool = { x = 1, y = 2, r = 3 }\n\
                    [rect]\nfield = { x = 0, y = 0, w = 4, h = 4 }\n\
                    [polygon]\nreef = [[0, 0], [4, 0], [0, 4]]\n";
        let areas: Vec<String> = areas_of(text).into_iter().collect();
        assert_eq!(areas, ["field", "pool", "reef"]);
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
