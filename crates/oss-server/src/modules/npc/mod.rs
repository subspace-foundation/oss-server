//! `npc`: NPCs from NPC packs, flown by fake players, run by the `oss_npc`
//! engine (the NPC system design §2, §6 and §8).
//!
//! An arena gets NPCs from the packs its config names, and places them with
//! numbered spawn lines:
//!
//! ```ini
//! [Npc]
//! ; pack directories, relative to the zone's directory; each holds server/**
//! Packs = packs/example.npcs
//! ; <npc id> <x> <y> [key=value ...], in pixels
//! Spawn1 = drone 8192 8192
//! ; ship names or numbers players may not change into here
//! ReservedShips = Shark
//! ```
//!
//! The packs are checked against the arena's map regions and reserved ships;
//! an invalid pack logs each problem and loads no NPCs. Only an arena with
//! `Packs` has a world, and only while it has NPCs: the world is dropped 60 s
//! after its last NPC goes, and nothing runs for an arena without one.
//!
//! Each tick (10 ms, one engine tick) the arena's players are passed to the
//! world, the world steps, and NPCs' fake players are made, moved and ended
//! from its events ([`players`]). The NPCs' weapons, kills and messages go
//! out from the same events ([`outputs`]). Players' shots near NPCs are
//! flown against them and hit them ([`combat`]); the module listens for
//! players' positions only while the zone has a world. A player killed is
//! dead to the NPCs for `Kill:EnterDelay` ticks, or until a ship change.
//! Zone limits are `[Npc]` keys too ([`limits`]). Staff with `managenpcs`
//! use `?npc` and `?npcstatus` ([`commands`]).
//!
//! Players talk to NPCs in the HUD's dialogue window, over private messages
//! or with `?talk` ([`dialogue`]).
//!
//! Encounters' locks and `bricks` steps are bricks ([`encounter`]).
//!
//! `MaxPerArena` and `MaxPerZone` bound every spawn, the engine's own
//! (spawners, encounters' respawns, summons) and the host's (spawn lines,
//! staff), across the zone's arenas. A spawner's or a respawn's spawn at a
//! limit waits in the zone's spawn queue, first come first served, as do
//! spawn lines and a staff spawn asked to wait; each takes the next place
//! that frees, and `BossReserve` keeps the last places under whichever limit
//! binds for prominent NPCs, against the engine's spawns and spawn lines
//! ([`limits::Places`]); staff spawns obey only the limits. A summon at a limit
//! doesn't happen.
//!
//! The [`rpg`] submodule is the RPG layer, a module of its own (`rpg`) that
//! keeps players' progress through [`store`].
//!
//! An arena whose pack has quests runs them in its quest engine, next to
//! its world, for as long as its packs are the same: the world may be
//! dropped and built again meanwhile ([`quest`]). Players use `?quest`.
//!
//! The module needs `fake`; it uses `mapdata`'s regions when loaded, and
//! `shipvisual` for NPC radii when loaded. Players' shots hit NPCs only
//! with `mapdata` and `clientset` loaded.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_npc::engine::SpawnFrom;

use crate::arena::ArenaId;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::time::Ticks;
use crate::zone::Zone;

use super::arenaman::{ArenaAction, ArenaActionKind};
use super::balls::{BallFire, BallLost, BallPickup, Goal};
use super::core::{Action, PlayerAction};
use super::fake::Fake;
use super::flagcore::{FlagGain, FlagLost, FlagOnMap};
use super::game::{Attach, GreenPickup, Kill, ReservedShips, ShipFreqChange};

pub mod combat;
pub mod commands;
pub mod dialogue;
pub mod encounter;
pub mod hud;
pub mod limits;
pub mod music;
pub mod outputs;
pub mod players;
pub mod quest;
pub mod rpg;
pub mod store;
pub mod world;

use world::{ArenaNpcs, BuildError};

/// The capability `?npc` and `?npcstatus` need.
pub const CAP_MANAGE: &str = "managenpcs";

/// Every arena's world, and each arena's `Packs` as last read.
///
/// An `oss_npc` world is not `Send`, so, as the Lua host does with its Lua
/// states, the module keeps its worlds in a table of the thread the zone runs
/// on, under a key the zone holds. The zone is built on one thread and run on
/// another (the `game` thread), so the table's entry is made on first use, on
/// the thread using it.
#[derive(Default)]
pub struct Npcs {
    /// The worlds, by arena.
    pub arenas: BTreeMap<ArenaId, ArenaNpcs>,
    /// The `[Npc] Packs` value each arena had when last read.
    pub packs: BTreeMap<ArenaId, Vec<String>>,
    /// The [`limits::Limits::engine_key`] each arena had when last read,
    /// kept when its world failed to build, so that fixing what failed it
    /// (a pack setting's value, say) builds it.
    keys: BTreeMap<ArenaId, (i64, i64, i64, i64, u64)>,
    /// True for the stand-in left while the worlds are taken ([`take`]).
    taken: bool,
    /// Arenas whose world was dropped while the worlds were taken; [`put`]
    /// drops them.
    drops: Vec<ArenaId>,
    /// Players who left while the worlds were taken, with their names.
    leaves: Vec<(PlayerId, String)>,
    /// Players who left the zone while the worlds were taken.
    disconnects: Vec<PlayerId>,
    /// The zone's spawn queue: spawns waiting for room, first come first
    /// served across its arenas ([`limits::Places`]).
    pub queue: Vec<limits::Queued>,
    /// Each arena's quest engine, while its packs are the same.
    pub quests: BTreeMap<ArenaId, quest::ArenaQuests>,
    /// The stand-in's: a loot roller for each world taken, so that a Lua
    /// `npc.roll_loot` from a handler run inside the step still rolls.
    rollers: BTreeMap<ArenaId, Rc<dyn crate::lua::npc::LootRoller>>,
}

impl Npcs {
    /// A loot roller for `arena`'s world, also while the worlds are taken;
    /// `None` without one.
    pub fn roller(&self, arena: ArenaId) -> Option<Rc<dyn crate::lua::npc::LootRoller>> {
        match self.arenas.get(&arena) {
            Some(st) => Some(st.roller()),
            None => self.rollers.get(&arena).cloned(),
        }
    }
}

thread_local! {
    static WORLDS: RefCell<HashMap<u64, Npcs>> = RefCell::new(HashMap::new());
}

static NEXT_KEY: AtomicU64 = AtomicU64::new(1);

/// This zone's key into the running thread's table of worlds.
struct NpcKey(u64);

fn key(zone: &Zone) -> Option<u64> {
    zone.res.get::<NpcKey>().map(|k| k.0)
}

/// Runs `f` on the zone's worlds (on the stand-in while they are taken).
/// `None` while the module is not loaded.
pub fn with<R>(zone: &Zone, f: impl FnOnce(&mut Npcs) -> R) -> Option<R> {
    let k = key(zone)?;
    Some(WORLDS.with(|w| f(w.borrow_mut().entry(k).or_default())))
}

/// Takes the zone's worlds out of the table, for work that changes the zone
/// too; give them back with [`put`]. Meanwhile the table holds a stand-in
/// that collects worlds dropped and players who left.
///
/// Nothing builds a world or reads the zone's places while the worlds are
/// taken, so the stand-in's empty counts are never used. A world is built
/// only by [`ensure_world`], from `sync` (when the module loads, and on an
/// arena's `Create` and `ConfChanged`) and from `?npc spawn`, which builds
/// before it takes the worlds. The arena manager fires those actions from
/// its own timer and from config changes made by commands, timers and the
/// HTTP API, never from inside another event's handler. A step makes and
/// ends fake players (an ended fake drops any game flags it carries), sends
/// packets and messages, drops bricks, pays wallets, draws HUDs, and through
/// a dialogue gives and takes items and sets a player's dialogue flags,
/// standing and quests; the only command it runs is a dialogue's `?shop`.
/// None of that changes arenas or config, or runs `?npc`.
/// [`ensure_world`] and this function check it in debug builds.
pub fn take(zone: &Zone) -> Option<Npcs> {
    debug_assert!(
        !with(zone, |n| n.taken).unwrap_or(false),
        "npc: the worlds were taken while already taken"
    );
    let k = key(zone)?;
    Some(WORLDS.with(|w| {
        let mut w = w.borrow_mut();
        let npcs = w.entry(k).or_default();
        let stand_in = Npcs {
            taken: true,
            rollers: npcs
                .arenas
                .iter()
                .map(|(&arena, st)| (arena, st.roller()))
                .collect(),
            ..Npcs::default()
        };
        std::mem::replace(npcs, stand_in)
    }))
}

/// Gives back worlds from [`take`], with what the stand-in collected
/// meanwhile: players who left are forgotten, and worlds dropped are
/// dropped now, ending their fake players. The stand-in's worlds, packs,
/// keys and queue entries are kept too, though nothing adds any while the
/// worlds are taken.
pub fn put(zone: &mut Zone, mut npcs: Npcs) {
    let Some(k) = key(zone) else {
        return;
    };
    let stand_in = WORLDS
        .with(|w| w.borrow_mut().remove(&k))
        .unwrap_or_default();
    for (player, name) in stand_in.leaves {
        remove_player(&mut npcs, player, &name);
    }
    for player in stand_in.disconnects {
        forget_player(&mut npcs, player);
    }
    npcs.arenas.extend(stand_in.arenas);
    npcs.packs.extend(stand_in.packs);
    npcs.keys.extend(stand_in.keys);
    npcs.queue.extend(stand_in.queue);
    npcs.quests.extend(stand_in.quests);
    let mut gone = Vec::new();
    for arena in stand_in.drops {
        if let Some(st) = npcs.arenas.remove(&arena) {
            gone.push(st);
        }
        npcs.queue.retain(|e| e.arena != arena);
    }
    npcs.taken = false;
    WORLDS.with(|w| w.borrow_mut().insert(k, npcs));
    for mut st in gone {
        world::end_all(zone, &mut st);
    }
    sync_tap(zone);
}

/// The module's owner, and whether its weapon tap is registered.
struct Tap {
    owner: Owner,
    on: bool,
}

/// Registers the weapon tap ([`combat::on_position`]) while the zone has a
/// world, and removes it when the last goes. Waits while the worlds are
/// taken: [`put`] calls it again.
fn sync_tap(zone: &mut Zone) {
    let Some(want) = with(zone, |n| (!n.taken).then_some(!n.arenas.is_empty())).flatten() else {
        return;
    };
    let Some(tap) = zone.res.get_mut::<Tap>() else {
        return;
    };
    if tap.on == want {
        return;
    }
    tap.on = want;
    let owner = tap.owner;
    let kind = oss_proto::c2s::kind::POSITION;
    if want {
        zone.on_packet(owner, kind, combat::on_position);
    } else {
        zone.off_packet(owner, kind);
    }
}

/// True while the weapon tap is registered (the zone's own handler list
/// says): while the zone has a world.
pub fn tap_registered(zone: &Zone) -> bool {
    zone.res.get::<Tap>().is_some_and(|t| {
        zone.reg
            .packet_handlers(oss_proto::c2s::kind::POSITION)
            .iter()
            .any(|e| e.owner() == t.owner)
    })
}

/// True if `arena` has an NPC world now.
pub fn has_world(zone: &Zone, arena: ArenaId) -> bool {
    with(zone, |n| n.arenas.contains_key(&arena)).unwrap_or(false)
}

/// Living NPCs in the zone, and in `arena`.
pub fn alive(zone: &Zone, arena: Option<ArenaId>) -> usize {
    with(zone, |n| {
        n.arenas
            .iter()
            .filter(|(a, _)| arena.is_none_or(|x| x == **a))
            .map(|(_, w)| w.alive())
            .sum()
    })
    .unwrap_or(0)
}

/// The zone's places for spawns now, with `extra` as one more arena (a
/// world being built), and the queue's entries given theirs first.
pub fn places(
    zone: &Zone,
    npcs: &Npcs,
    extra: Option<(ArenaId, &limits::Limits)>,
) -> limits::Places {
    let mut places = bare_places(zone, npcs, extra);
    places.grant(&npcs.queue);
    places
}

/// The same, before the queue's entries are given theirs.
fn bare_places(
    zone: &Zone,
    npcs: &Npcs,
    extra: Option<(ArenaId, &limits::Limits)>,
) -> limits::Places {
    let max_zone = limits::max_per_zone(zone.cfg.global());
    let arenas = npcs
        .arenas
        .iter()
        .map(|(a, st)| {
            let l = &st.limits;
            (*a, l.max_per_arena, st.counted() as i64, l.boss_reserve)
        })
        .chain(extra.map(|(a, l)| (a, l.max_per_arena, 0, l.boss_reserve)));
    limits::Places::new(max_zone, arenas)
}

/// Puts a spawn the host asked `arena`'s world for, which it refused for
/// room, at the end of the queue: NPC `id` at `at` with `params`, a staff
/// spawn's when `staff`, its prominence from what the world listed
/// (`waiting`).
pub(super) fn queue_host(
    npcs: &mut Npcs,
    arena: ArenaId,
    (id, at, params): (String, (i64, i64), Vec<(String, String)>),
    staff: bool,
    waiting: &[oss_npc::engine::Waiting],
) {
    let prominence = waiting
        .iter()
        .find(|w| w.id == id)
        .map_or(0, |w| w.prominence);
    npcs.queue.push(limits::Queued {
        arena,
        id,
        prominence,
        from: limits::Asker::Host { at, params, staff },
        seen: 0,
        every: None,
    });
}

/// Builds `arena`'s world, logging why not. Spawns its `SpawnN` NPCs when
/// `with_spawns`; a line the zone has no room for waits in the queue.
///
/// Never called while the worlds are taken ([`take`] says why): the room
/// for its spawn lines counts the zone's worlds and queue, which the
/// stand-in doesn't hold.
pub fn ensure_world(zone: &mut Zone, arena: ArenaId, with_spawns: bool) -> Result<(), BuildError> {
    debug_assert!(
        !with(zone, |n| n.taken).unwrap_or(false),
        "npc: a world was built while the worlds were taken"
    );
    if has_world(zone, arena) {
        return Ok(());
    }
    let mut st = match world::build(zone, arena) {
        Ok(st) => st,
        Err(e) => {
            if let BuildError::Pack(problems) = &e {
                let name = zone
                    .arenas
                    .get(arena)
                    .map(|a| a.name.clone())
                    .unwrap_or_default();
                for p in problems {
                    tracing::warn!(target: "npc", "{{{name}}} NPC pack: {p}");
                }
            }
            return Err(e);
        }
    };
    let mut refused = Vec::new();
    if with_spawns {
        let lines = zone
            .arenas
            .get(arena)
            .map(|a| limits::spawn_lines(&a.cfg))
            .unwrap_or_default();
        let room = with(zone, |n| {
            places(zone, n, Some((arena, &st.limits))).room(arena, Vec::new())
        });
        st.world.run(|eng| eng.set_spawn_room(room));
        for l in lines {
            if st
                .world
                .run(|eng| eng.spawn(&l.id, l.at, world::params(&l.params)))
                .flatten()
                .is_some()
            {
                st.pending += 1;
                continue;
            }
            let waits = st.world.run(|eng| eng.take_waiting()).unwrap_or_default();
            if waits.is_empty() {
                tracing::warn!(target: "npc", id = %l.id, "spawn line: unknown or disabled");
            } else {
                tracing::info!(target: "npc", id = %l.id, "spawn line: no room; it waits in the spawn queue");
                refused.push((l.id.clone(), l.at, l.params.clone(), waits));
            }
        }
    }
    with(zone, |n| {
        n.arenas.insert(arena, st);
        for (id, at, params, waits) in refused {
            queue_host(n, arena, (id, at, params), false, &waits);
        }
    });
    sync_tap(zone);
    Ok(())
}

/// Drops `arena`'s world, ending its fake players, and its quest engine.
/// While the worlds are taken, the world's drop waits for [`put`].
pub fn drop_world(zone: &mut Zone, arena: ArenaId) {
    quest::drop_arena(zone, arena);
    let st = with(zone, |n| match n.arenas.remove(&arena) {
        Some(st) => Some(st),
        None => {
            if n.taken {
                n.drops.push(arena);
            }
            None
        }
    })
    .flatten();
    with(zone, |n| n.queue.retain(|e| e.arena != arena));
    if let Some(mut st) = st {
        world::end_all(zone, &mut st);
    }
    sync_tap(zone);
}

/// Reads `arena`'s reserved ships, packs and limits. The world is built, or
/// rebuilt, when the arena is created, when its packs change, when a limit
/// it is built with changes (MaxPerArena, MaxPerZone, EmitsPerNpc,
/// EmitsPerArena; [`limits::Limits::engine_key`]), and when the arena's
/// values for the pack's settings change ([`limits::pack_section`]); the
/// others apply at once. A `BossReserve` that leaves no place outside it
/// is warned of: then only prominent NPCs come from spawners and spawn
/// lines.
fn sync(zone: &mut Zone, arena: ArenaId, created: bool) {
    let Some(cfg) = zone.arenas.get(arena).map(|a| a.cfg.clone()) else {
        return;
    };
    let reserved = limits::reserved_ships(&cfg);
    let res = zone.res.get_or_default::<ReservedShips>();
    if reserved.iter().any(|&r| r) {
        res.0.insert(arena, reserved);
    } else {
        res.0.remove(&arena);
    }
    let packs = limits::packs(&cfg);
    let lim = limits::Limits::read(zone.cfg.global(), &cfg);
    if !packs.is_empty()
        && let Some(w) = reserve_warning(&lim)
    {
        tracing::warn!(target: "npc", arena = arena.0, "{w}");
    }
    let rebuild = with(zone, |n| {
        let mut rebuild = n.packs.get(&arena) != Some(&packs);
        n.packs.insert(arena, packs.clone());
        rebuild |= n.keys.insert(arena, lim.engine_key()) != Some(lim.engine_key());
        if let Some(st) = n.arenas.get_mut(&arena) {
            st.limits = lim;
            // the weapon tap's copy is rebuilt at the next shot, with the
            // arena's new settings
            st.tap = None;
        }
        rebuild
    })
    .unwrap_or(false);
    if !created && !rebuild {
        // a rebuild sets it anew
        quest::conf_changed(zone, arena);
        return;
    }
    if !created && !packs.is_empty() {
        tracing::info!(target: "npc", arena = arena.0, "NPC world rebuilt: its packs, engine limits or pack settings changed");
    }
    drop_world(zone, arena);
    if !packs.is_empty() && ensure_world(zone, arena, true).is_ok() {
        quest::build(zone, arena);
    }
}

/// When a killed player is back, for the NPCs.
struct DeadUntil(Ticks);

/// Whether `player` was killed and is not back yet: `Kill:EnterDelay` ticks
/// after the kill, or a ship change before that.
pub fn is_dead(zone: &Zone, player: PlayerId) -> bool {
    zone.players
        .get(player)
        .and_then(|p| p.ext.get::<DeadUntil>())
        .is_some_and(|d| zone.now() < d.0)
}

/// Marks the killed player dead to NPCs: in any arena, so that a world
/// built meanwhile sees it too.
fn on_kill(zone: &mut Zone, ev: &Kill) {
    let pid = i64::from(ev.killed.0);
    quest::fire(zone, ev.arena, oss_npc::quest::Trigger::Death { pid });
    let delay = zone.arenas.get(ev.arena).map_or(100, |a| {
        u64::try_from(a.cfg.get_int("Kill", "EnterDelay", 100).max(0)).unwrap_or(0)
    });
    let until = Ticks(zone.now().0 + delay);
    if let Some(p) = zone.players.get_mut(ev.killed) {
        p.ext.insert(DeadUntil(until));
    }
}

/// Player `player`, named `name`, left the arena.
fn remove_player(npcs: &mut Npcs, player: PlayerId, name: &str) {
    let pid = i64::from(player.0);
    for st in npcs.arenas.values_mut() {
        let fed = st.players.remove(&pid);
        if fed {
            st.world.run(|eng| eng.remove_player(pid));
        }
        // nothing of theirs is kept, so a pid used again inherits no
        // waiting estimate, report time, position history or count (#594)
        st.estimates.forget(pid);
        st.estimated.remove(&pid);
        st.spectating.remove(&pid);
        // the engine keeps their damage to an NPC, so they forfeit their
        // share of its kill: a kill is credited to no one for damage that
        // is out of the tally, and neither they, back without hitting it,
        // nor another given their id, is paid a share (#688)
        let dealt = st.damage.values().any(|by| by.contains_key(&pid));
        if fed || dealt {
            world::went_away(st, pid, name);
        }
    }
}

/// Forgets a player who left the zone where more than an arena's stay is
/// kept: their id may be given to someone else (#674).
fn forget_player(npcs: &mut Npcs, player: PlayerId) {
    for st in npcs.arenas.values_mut() {
        st.music.forget(player);
    }
}

fn on_player(zone: &mut Zone, ev: &PlayerAction) {
    match (ev.action, ev.arena) {
        (Action::EnterArena, Some(a)) => quest::enter(zone, a, ev.player),
        (Action::LeaveArena, Some(a)) => quest::leave(zone, a, ev.player),
        _ => {}
    }
    if ev.action == Action::LeaveArena {
        let name = zone
            .players
            .get(ev.player)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        with(zone, |npcs| {
            remove_player(npcs, ev.player, &name);
            if npcs.taken {
                npcs.leaves.push((ev.player, name));
            }
        });
    }
    if ev.action == Action::Disconnect {
        music::disconnected(zone, ev.player);
        with(zone, |npcs| {
            forget_player(npcs, ev.player);
            if npcs.taken {
                npcs.disconnects.push(ev.player);
            }
        });
    }
}

fn on_ship_change(zone: &mut Zone, ev: &ShipFreqChange) {
    // npc 0.17.0: every team change, a ship change into or out of spectating
    // and a set frequency alike, is what quest parties match on
    if ev.freq != ev.old_freq {
        let pid = i64::from(ev.player.0);
        let freq = i64::from(ev.freq);
        quest::fire(
            zone,
            ev.arena,
            oss_npc::quest::Trigger::FreqChange { pid, freq },
        );
    }
    if ev.ship == ev.old_ship {
        return;
    }
    if let Some(p) = zone.players.get_mut(ev.player) {
        p.ext.remove::<DeadUntil>();
    }
    // ships 1-8 are one more than the game's 0-7; going into spectator
    // mode is 9, the spectator ship (npc 0.27.0), which ends the player's
    // carries though they keep their frequency
    let pid = i64::from(ev.player.0);
    let ship = if ev.ship.is_spec() {
        9
    } else {
        i64::from(ev.ship.0.min(7)) + 1
    };
    quest::fire(
        zone,
        ev.arena,
        oss_npc::quest::Trigger::ShipChange { pid, ship },
    );
}

fn on_arena(zone: &mut Zone, ev: &ArenaAction) {
    match ev.action {
        ArenaActionKind::Create => sync(zone, ev.arena, true),
        ArenaActionKind::ConfChanged => sync(zone, ev.arena, false),
        ArenaActionKind::Destroy => {
            drop_world(zone, ev.arena);
            with(zone, |n| {
                n.packs.remove(&ev.arena);
                n.keys.remove(&ev.arena);
            });
            if let Some(r) = zone.res.get_mut::<ReservedShips>() {
                r.0.remove(&ev.arena);
            }
        }
        _ => {}
    }
}

/// What [`sync`] warns of when `lim`'s boss reserve takes every place
/// under the limit that binds, the arena's or the zone's, so that no
/// ordinary NPC can come from a spawner or a spawn line.
fn reserve_warning(lim: &limits::Limits) -> Option<String> {
    (lim.boss_reserve >= lim.max_per_arena.min(lim.max_per_zone)).then(|| {
        format!(
            "BossReserve {} leaves no place outside it under MaxPerArena {} or MaxPerZone {}: only prominent NPCs come from spawners and spawn lines",
            lim.boss_reserve, lim.max_per_arena, lim.max_per_zone
        )
    })
}

/// Steps every arena's world, and drops those empty long enough, and then
/// every arena's quests.
fn tick(zone: &mut Zone) {
    step_worlds(zone);
    music::flush(zone);
    quest::tick(zone);
}

/// Steps every arena's world, and drops those empty long enough.
fn step_worlds(zone: &mut Zone) {
    if !with(zone, |n| !n.arenas.is_empty()).unwrap_or(false) {
        return;
    }
    let Some(mut npcs) = take(zone) else {
        return;
    };
    let total: usize = npcs.arenas.values().map(ArenaNpcs::fake_count).sum();
    // the queue's places this tick: the engine's own spawns as grants, and
    // the host's spawns made now
    let mut places = bare_places(zone, &npcs, None);
    let granted = places.grant(&npcs.queue);
    let mut grants: BTreeMap<ArenaId, Vec<SpawnFrom>> = BTreeMap::new();
    let mut hosts: BTreeMap<ArenaId, Vec<limits::Queued>> = BTreeMap::new();
    let mut kept = Vec::new();
    for (e, ok) in std::mem::take(&mut npcs.queue).into_iter().zip(granted) {
        match (&e.from, ok) {
            (limits::Asker::Engine(f), true) => {
                grants.entry(e.arena).or_default().push(*f);
                kept.push(e);
            }
            (limits::Asker::Host { .. }, true) => hosts.entry(e.arena).or_default().push(e),
            (_, false) => kept.push(e),
        }
    }
    npcs.queue = kept;
    let mut done = Vec::new();
    for (&arena, st) in npcs.arenas.iter_mut() {
        let elsewhere = total - st.fake_count();
        let mine = grants.remove(&arena).unwrap_or_default();
        let made = hosts.remove(&arena).unwrap_or_default();
        let granted = (mine.len() + made.len()) as i64;
        let mut all = mine;
        all.extend(made.iter().map(|_| SpawnFrom::Host));
        st.world
            .run(|eng| eng.set_spawn_room(Some(places.room(arena, all))));
        let before = st.counted() as i64;
        for e in made {
            if let limits::Asker::Host { at, params, .. } = e.from
                && st
                    .world
                    .run(|eng| eng.spawn(&e.id, at, world::params(&params)))
                    .flatten()
                    .is_none()
            {
                tracing::warn!(target: "npc", id = %e.id, "queued spawn: unknown or disabled");
            }
        }
        world::step(zone, arena, st, elsewhere);
        places.stepped(arena, before, st.alive() as i64, granted);
        let waiting = st.world.run(|eng| eng.take_waiting()).unwrap_or_default();
        let now = zone.now().0;
        requeue(
            &mut npcs.queue,
            arena,
            &waiting,
            (&st.tried, st.spawners_retry),
            now,
        );
        let waits = npcs.queue.iter().any(|e| e.arena == arena);
        if st.t % 100 == 0 && !waits && world::idle_long_enough(zone, st) {
            done.push(arena);
        }
    }
    for arena in done {
        if let Some(mut st) = npcs.arenas.remove(&arena) {
            world::end_all(zone, &mut st);
            tracing::info!(target: "npc", arena = arena.0, "NPC world dropped: no NPCs for 60 s");
        }
    }
    put(zone, npcs);
}

/// Updates the queue for `arena` after its step, at zone tick `now`, with
/// the ids its spawners spawned in it and whether they try again:
/// - a spawner's entry (a pack's spawner, or a module's, npc 0.31.0, which
///   the engine runs as one) stays until it spawns and is not refused again (it
///   tries again only at its respawn period), or until it has missed two of
///   its retries, as the ticks between its listings measure them; a
///   spawner that doesn't try again (`RespawnScale` 0) doesn't wait. The
///   engine's spawn events don't name their spawner, so a spawn of the same
///   NPC id without a summoner, in the same step, counts as its own: its
///   entry goes, and it is listed again, at the end, at its next refusal;
/// - an encounter respawn's while it is refused (it tries each tick);
/// - the world's new refusals join the end. Summons, which the engine
///   doesn't try again, don't wait.
fn requeue(
    queue: &mut Vec<limits::Queued>,
    arena: ArenaId,
    waiting: &[oss_npc::engine::Waiting],
    (tried, retry): (&std::collections::BTreeSet<String>, bool),
    now: u64,
) {
    let listed = |f: SpawnFrom| waiting.iter().any(|w| w.from == f);
    for e in queue.iter_mut() {
        if e.arena == arena
            && let limits::Asker::Engine(f @ (SpawnFrom::Spawner(_) | SpawnFrom::ModuleSpawner(_))) =
                e.from
            && listed(f)
        {
            e.every = Some(now.saturating_sub(e.seen));
            e.seen = now;
        }
    }
    queue.retain(|e| match e.from {
        limits::Asker::Engine(f) if e.arena == arena => match f {
            SpawnFrom::Spawner(_) | SpawnFrom::ModuleSpawner(_) => {
                let missed = e.every.is_some_and(|p| now > e.seen + 2 * p + 100);
                listed(f) || (!tried.contains(&e.id) && !missed)
            }
            _ => listed(f),
        },
        _ => true,
    });
    for w in waiting {
        match w.from {
            SpawnFrom::Spawner(_) | SpawnFrom::ModuleSpawner(_) if retry => {}
            SpawnFrom::Respawn(_) => {}
            _ => continue,
        }
        let from = limits::Asker::Engine(w.from);
        if !queue.iter().any(|e| e.arena == arena && e.from == from) {
            queue.push(limits::Queued {
                arena,
                id: w.id.clone(),
                prominence: w.prominence,
                from,
                seen: now,
                every: None,
            });
        }
    }
}

/// The `npc` module.
pub struct NpcModule;

/// The native capability the module gives the zone (zone-link `capabilities`):
/// what a feature bundle's `[requires] server = ["npc>=1"]` names, the NPC
/// engine that runs an NPC pack's files.
pub const NPC_CAPABILITY: &str = "npc";

/// [`NPC_CAPABILITY`]'s version.
pub const NPC_CAPABILITY_VERSION: u32 = 1;

impl Module for NpcModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        if zone.iface::<dyn Fake>().is_none() {
            return Err(ModuleError::Missing {
                module: "npc".into(),
                needs: "fake".into(),
            });
        }
        // what a bundle's `[requires] server = ["npc>=1"]` needs
        zone.res
            .get_or_default::<crate::modules::features::NativeCapabilities>()
            .0
            .insert(NPC_CAPABILITY.into(), NPC_CAPABILITY_VERSION);
        // the table's entry is made where the zone runs, on first use
        zone.res
            .insert(NpcKey(NEXT_KEY.fetch_add(1, Ordering::Relaxed)));
        zone.res.insert(Tap {
            owner: me,
            on: false,
        });
        for id in zone.arenas.ids() {
            sync(zone, id, true);
        }
        zone.on::<ArenaAction>(me, Scope::Global, on_arena);
        zone.on::<PlayerAction>(me, Scope::Global, on_player);
        zone.on::<Kill>(me, Scope::Global, on_kill);
        zone.on::<ShipFreqChange>(me, Scope::Global, on_ship_change);
        zone.on::<BallPickup>(me, Scope::Global, quest::on_ball_pickup);
        zone.on::<BallLost>(me, Scope::Global, quest::on_ball_lost);
        zone.on::<BallFire>(me, Scope::Global, quest::on_ball_fire);
        zone.on::<Goal>(me, Scope::Global, quest::on_goal);
        zone.on::<FlagGain>(me, Scope::Global, quest::on_flag_gain);
        zone.on::<FlagLost>(me, Scope::Global, quest::on_flag_lost);
        zone.on::<FlagOnMap>(me, Scope::Global, quest::on_flag_on_map);
        zone.on::<GreenPickup>(me, Scope::Global, quest::on_green);
        zone.on::<Attach>(me, Scope::Global, quest::on_attach);
        zone.set_timer(me, 1, 1, |z| {
            tick(z);
            true
        });
        commands::register(zone, me);
        dialogue::register(zone, me);
        quest::register(zone, me);
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        quest::unregister(zone);
        if let Some(npcs) = take(zone) {
            for (_, mut st) in npcs.arenas {
                world::end_all(zone, &mut st);
            }
        }
        if let Some(k) = key(zone) {
            WORLDS.with(|w| w.borrow_mut().remove(&k));
        }
        dialogue::unregister(zone);
        if let Some(c) = zone
            .res
            .get_mut::<crate::modules::features::NativeCapabilities>()
        {
            c.0.remove(NPC_CAPABILITY);
        }
        zone.res.remove::<NpcKey>();
        zone.res.remove::<ReservedShips>();
        // the zone removes its handlers, the tap with them
        zone.res.remove::<Tap>();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use oss_npc::engine::{SpawnFrom, Waiting};

    use super::*;

    fn refused(from: SpawnFrom) -> Waiting {
        Waiting {
            id: "drone".into(),
            prominence: 0,
            from,
        }
    }

    #[test]
    fn a_spawner_s_entry_goes_when_it_spawns_or_misses_two_retries() {
        let a = ArenaId(0);
        let none = BTreeSet::new();
        let mut q = Vec::new();
        let sp = SpawnFrom::Spawner(0);
        requeue(&mut q, a, &[refused(sp)], (&none, true), 100);
        assert_eq!(q.len(), 1);
        // not due: it stays
        requeue(&mut q, a, &[], (&none, true), 150);
        assert_eq!(q.len(), 1);
        // refused again 200 ticks on: its period is 200
        requeue(&mut q, a, &[refused(sp)], (&none, true), 300);
        assert_eq!((q[0].seen, q[0].every), (300, Some(200)));
        requeue(&mut q, a, &[], (&none, true), 800);
        assert_eq!(q.len(), 1, "within two periods");
        requeue(&mut q, a, &[], (&none, true), 801);
        assert!(q.is_empty(), "two retries missed");
        // spawned, and not refused again
        requeue(&mut q, a, &[refused(sp)], (&none, true), 900);
        let tried: BTreeSet<String> = ["drone".to_string()].into();
        requeue(&mut q, a, &[], (&tried, true), 1000);
        assert!(q.is_empty());
    }

    /// A module spawner's refusal (npc 0.31.0) waits and is retried as a
    /// pack spawner's is, and goes once the engine stops listing it: a
    /// stopped module spawner's waiting spawns are dropped there.
    #[test]
    fn a_module_spawner_s_entry_waits_as_a_pack_spawner_s_does() {
        let a = ArenaId(0);
        let none = BTreeSet::new();
        let mut q = Vec::new();
        let sp = SpawnFrom::ModuleSpawner(7);
        requeue(&mut q, a, &[refused(sp)], (&none, true), 100);
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].from, limits::Asker::Engine(sp));
        // refused again: its period is measured
        requeue(&mut q, a, &[refused(sp)], (&none, true), 300);
        assert_eq!((q[0].seen, q[0].every), (300, Some(200)));
        requeue(&mut q, a, &[], (&none, true), 800);
        assert_eq!(q.len(), 1, "within two periods");
        // stopped: the engine lists it no more, and it misses its retries
        requeue(&mut q, a, &[], (&none, true), 801);
        assert!(q.is_empty(), "two retries missed");
        // one that doesn't try again doesn't wait
        requeue(&mut q, a, &[refused(sp)], (&none, false), 900);
        assert!(q.is_empty());
    }

    #[test]
    fn a_spawner_that_does_not_try_again_does_not_wait() {
        let mut q = Vec::new();
        let none = BTreeSet::new();
        let w = [
            refused(SpawnFrom::Spawner(0)),
            refused(SpawnFrom::Respawn(3)),
        ];
        requeue(&mut q, ArenaId(0), &w, (&none, false), 100);
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].from, limits::Asker::Engine(SpawnFrom::Respawn(3)));
        // a respawn's entry goes once it isn't refused
        requeue(&mut q, ArenaId(0), &[], (&none, false), 101);
        assert!(q.is_empty());
    }

    fn limits_of(global: &str, arena: &str) -> limits::Limits {
        use crate::config::ConfigFile;
        limits::Limits::read(
            &ConfigFile::from_text(global),
            &ConfigFile::from_text(arena),
        )
    }

    #[test]
    fn the_reserve_warning_comes_at_the_arena_limit_and_not_below_it() {
        let at = limits_of("", "[Npc]\nMaxPerArena = 3\nBossReserve = 3\n");
        let w = reserve_warning(&at).expect("a warning at the limit");
        assert!(w.starts_with("BossReserve 3 leaves no place"), "{w}");
        let below = limits_of("", "[Npc]\nMaxPerArena = 3\nBossReserve = 2\n");
        assert_eq!(reserve_warning(&below), None);
    }

    #[test]
    fn the_reserve_warning_comes_at_the_zone_limit_and_not_below_it() {
        let zone = "[Npc]\nMaxPerZone = 4\n";
        let at = limits_of(zone, "[Npc]\nMaxPerArena = 10\nBossReserve = 4\n");
        let w = reserve_warning(&at).expect("a warning at the limit");
        assert!(w.contains("MaxPerZone 4"), "{w}");
        let below = limits_of(zone, "[Npc]\nMaxPerArena = 10\nBossReserve = 3\n");
        assert_eq!(reserve_warning(&below), None);
    }
}
