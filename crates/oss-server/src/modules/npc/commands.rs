//! Staff commands, for players with the `managenpcs` capability:
//!
//! - `?npc list`: the arena's NPCs and the packs they came from;
//! - `?npc status <n>`: one NPC, with its encounter and bricks;
//! - `?npc spawn <id> [<x> <y>] [key=value ...] [queue]`: at the sender's
//!   position by default, in pixels; "full" at `MaxPerArena` or
//!   `MaxPerZone` (a staff spawn may take the boss reserve's places), or
//!   with `queue`, waits for room only while fewer than 64 staff spawns
//!   are queued in the zone. Otherwise answers "full; queue is full (64 waiting).";
//! - `?npc reset <n>`: resets its encounter, as on a wipe;
//! - `?npc kill <n>`: kills it, with no rewards;
//! - `?npc despawn <n>`: removes it without a death;
//! - `?npc resetprogress <pack> [zone|arena] [confirm]`: clears every
//!   player's progress in a pack (the `rpg` module's records): its
//!   zone-wide records with its standing, or the sender's arena group's.
//!   Experience is the zone's, not a pack's, so it stays.
//!   With no scope named, it is the one the pack keeps in the sender's
//!   arena, which must run it; a pack no arena runs and with no records is
//!   refused. Without `confirm` it says what it would clear and changes
//!   nothing; `confirm` needs the scope named, and then it clears, and the
//!   reset is logged with who asked;
//! - `?npcstatus`: the zone's NPCs against the limits, and its spawn queue.
//!
//! An NPC is named by its index, as `?npc list` shows it.

use std::sync::LazyLock;

use oss_npc::engine::{KillMode, SpawnFrom};

use crate::arena::ArenaId;
use crate::commands::Invocation;
use crate::player::PlayerId;
use crate::registry::Owner;
use crate::zone::Zone;

use super::limits::{Asker, MAX_STAFF_QUEUED};
use super::outputs::EmitCounts;
use super::rpg::{self, Refusal, ResetScope};
use super::store;
use super::world::{self, BuildError};
use super::{CAP_MANAGE, players};

fn queue_help() -> String {
    format!(
        "queue waits for room only while fewer than {MAX_STAFF_QUEUED} staff spawns are queued in the zone. Otherwise it answers 'full; queue is full ({MAX_STAFF_QUEUED} waiting).'."
    )
}

static NPC_HELP: LazyLock<String> = LazyLock::new(|| {
    format!(
        "Module: npc\nTargets: none\nArgs: list | status <n> | spawn <id> [<x> <y>] [key=value ...] [queue] | reset <n> | kill <n> | despawn <n> | resetprogress <pack> [zone|arena] [confirm]\nManages the arena's NPCs. Needs the managenpcs capability.\n{}\nresetprogress clears every player's progress in a pack (its flags and standing; experience is the zone's and stays): without confirm it only says what it would clear; confirm needs zone or arena named.\n",
        queue_help()
    )
});
const NPCSTATUS_HELP: &str = "Module: npc\nTargets: none\nArgs: none\nShows the zone's NPCs against its limits, and its spawn queue.\n";

/// Registers the commands.
pub fn register(zone: &mut Zone, me: Owner) {
    zone.add_command(me, "npc", None, Some(&NPC_HELP), c_npc);
    zone.add_command(me, "npcstatus", None, Some(NPCSTATUS_HELP), c_npcstatus);
}

fn allowed(zone: &mut Zone, p: PlayerId) -> bool {
    let ok = zone
        .iface::<dyn super::super::capman::Capabilities>()
        .is_some_and(|c| c.has_capability(zone, p, CAP_MANAGE));
    if !ok {
        say(zone, p, "You need the managenpcs capability.");
    }
    ok
}

fn say(zone: &mut Zone, p: PlayerId, text: &str) {
    super::super::chat::message(zone, p, text);
}

fn c_npc(zone: &mut Zone, inv: &Invocation<'_>) {
    let p = inv.sender;
    if !allowed(zone, p) {
        return;
    }
    let Some(arena) = inv.arena else {
        return;
    };
    let mut words = inv.params.split_whitespace();
    let sub = words.next().unwrap_or("list").to_ascii_lowercase();
    let rest: Vec<&str> = words.collect();
    let index = || rest.first().and_then(|w| w.parse::<usize>().ok());
    match sub.as_str() {
        "list" => list(zone, p, arena),
        "spawn" => spawn(zone, p, arena, &rest),
        "resetprogress" => reset_progress(zone, p, arena, &rest),
        "status" | "reset" | "kill" | "despawn" => match index() {
            Some(n) => on_npc(zone, p, arena, &sub, n),
            None => say(zone, p, &format!("Usage: ?npc {sub} <n>")),
        },
        _ => say(
            zone,
            p,
            "Usage: ?npc list | status | spawn | reset | kill | despawn | resetprogress",
        ),
    }
}

fn summary(zone: &Zone, arena: ArenaId) -> Option<Vec<serde_json::Value>> {
    super::with(zone, |n| {
        n.arenas.get(&arena).and_then(|st| {
            st.world
                .run(|eng| eng.summary())
                .unwrap_or_default()
                .as_array()
                .cloned()
        })
    })
    .flatten()
}

fn line(n: &serde_json::Value) -> String {
    format!(
        "#{} {} {}/{} hp, {} at ({}, {}){}",
        n["npc"],
        n["id"].as_str().unwrap_or(""),
        n["hp"],
        n["hp_max"],
        n["state"].as_str().unwrap_or("-"),
        n["x"],
        n["y"],
        if n["alive"] == true { "" } else { ", dead" }
    )
}

fn list(zone: &mut Zone, p: PlayerId, arena: ArenaId) {
    let Some(npcs) = summary(zone, arena) else {
        say(zone, p, "No NPCs in this arena.");
        return;
    };
    let packs = super::with(zone, |n| n.arenas.get(&arena).map(|a| a.packs.join(", ")))
        .flatten()
        .unwrap_or_default();
    say(zone, p, &format!("NPCs: {} (packs: {packs})", npcs.len()));
    for n in &npcs {
        say(zone, p, &line(n));
    }
}

const RESET_USAGE: &str = "Usage: ?npc resetprogress <pack> [zone|arena] [confirm]";

fn reset_progress(zone: &mut Zone, p: PlayerId, arena: ArenaId, rest: &[&str]) {
    let Some((&pack, mut more)) = rest.split_first() else {
        say(zone, p, RESET_USAGE);
        return;
    };
    let which = match more.first().map(|w| w.to_ascii_lowercase()).as_deref() {
        Some("zone") => {
            more = &more[1..];
            Some(ResetScope::Zone)
        }
        Some("arena") => {
            more = &more[1..];
            Some(ResetScope::Arena)
        }
        _ => None,
    };
    let confirm = match more {
        [] => false,
        [w] if w.eq_ignore_ascii_case("confirm") && which.is_some() => true,
        _ => {
            say(zone, p, RESET_USAGE);
            return;
        }
    };
    let key = match rpg::reset_key(zone, arena, pack, which) {
        Ok(key) => key,
        Err(why) => {
            let text = match why {
                Refusal::NotLoaded => {
                    "Progress isn't kept here: the rpg module isn't loaded.".to_owned()
                }
                Refusal::NoSuchPack => format!("No such pack: {pack}."),
                Refusal::NameScope => {
                    format!("This arena doesn't run {pack}: name zone or arena.")
                }
                Refusal::NoGroup => "This arena has no group to reset.".to_owned(),
                Refusal::Unreadable => "Progress can't be read now.".to_owned(),
            };
            say(zone, p, &text);
            return;
        }
    };
    let scope = if key.scope == store::ZONE {
        "zone-wide".to_owned()
    } else {
        format!("for {}", key.scope)
    };
    if !confirm {
        let Some(n) = rpg::progress_count(zone, &key) else {
            say(zone, p, "Progress can't be read now.");
            return;
        };
        let word = if key.scope == store::ZONE {
            "zone"
        } else {
            "arena"
        };
        say(
            zone,
            p,
            &format!(
                "This clears {} progress in {pack} {scope}. To go ahead: ?npc resetprogress {pack} {word} confirm",
                whose(n)
            ),
        );
        return;
    }
    let Some(n) = rpg::reset_progress(zone, &key) else {
        say(
            zone,
            p,
            "Progress wasn't reset: the database refused. Nothing changed.",
        );
        return;
    };
    let by = zone
        .players
        .get(p)
        .map(|x| x.name.clone())
        .unwrap_or_default();
    tracing::info!(target: "npc", by, pack = key.pack, scope = key.scope, records = n, "progress reset");
    say(
        zone,
        p,
        &format!(
            "Cleared {} progress in {pack} {scope}.",
            whose(i64::try_from(n).unwrap_or(i64::MAX))
        ),
    );
}

/// "1 player's", "2 players'".
fn whose(n: i64) -> String {
    if n == 1 {
        "1 player's".to_owned()
    } else {
        format!("{n} players'")
    }
}

fn on_npc(zone: &mut Zone, p: PlayerId, arena: ArenaId, sub: &str, n: usize) {
    let found = summary(zone, arena)
        .and_then(|s| s.into_iter().find(|x| x["npc"].as_u64() == Some(n as u64)));
    let Some(entry) = found else {
        say(zone, p, &format!("No NPC #{n} here."));
        return;
    };
    if sub == "status" {
        say(zone, p, &line(&entry));
        let (encounter, bricks) = super::with(zone, |w| {
            w.arenas
                .get(&arena)
                .map(|a| (a.hud.encounter(n), a.bricks.count(n)))
        })
        .flatten()
        .unwrap_or((None, 0));
        say(
            zone,
            p,
            &format!(
                "target {}, phase {}{}{}",
                entry["target"],
                entry["phase"],
                encounter
                    .map(|e| format!(", encounter {e}"))
                    .unwrap_or_default(),
                if bricks > 0 {
                    format!(", bricks {bricks}")
                } else {
                    String::new()
                }
            ),
        );
        return;
    }
    let Some(mut npcs) = super::take(zone) else {
        return;
    };
    if let Some(st) = npcs.arenas.get_mut(&arena) {
        match sub {
            "reset" => {
                st.world.run(|eng| eng.reset(n));
            }
            "kill" => {
                st.world.run(|eng| eng.kill(n, None, KillMode::NoRewards));
            }
            _ => world::despawn(zone, arena, st, n),
        }
    }
    super::put(zone, npcs);
    let done = match sub {
        "reset" => "reset",
        "kill" => "killed",
        _ => "removed",
    };
    say(zone, p, &format!("NPC #{n} {done}."));
}

fn spawn(zone: &mut Zone, p: PlayerId, arena: ArenaId, rest: &[&str]) {
    let queue = rest.len() > 1 && rest.last().is_some_and(|w| w.eq_ignore_ascii_case("queue"));
    let rest = if queue { &rest[..rest.len() - 1] } else { rest };
    let Some(id) = rest.first() else {
        say(
            zone,
            p,
            &format!(
                "Usage: ?npc spawn <id> [<x> <y>] [key=value ...] [queue]. {}",
                queue_help()
            ),
        );
        return;
    };
    let nums: Vec<i64> = rest[1..]
        .iter()
        .take(2)
        .map_while(|w| w.parse().ok())
        .collect();
    let (at, skip) = match nums[..] {
        [x, y] => ((x, y), 3),
        _ => {
            let pos = zone
                .players
                .get(p)
                .map_or((0, 0), |pl| (i64::from(pl.pos.x), i64::from(pl.pos.y)));
            (pos, 1)
        }
    };
    let pairs: Option<Vec<(String, String)>> = rest[skip..]
        .iter()
        .map(|w| w.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned())))
        .collect();
    let Some(pairs) = pairs else {
        say(zone, p, "Spawn parameters are key=value.");
        return;
    };
    match super::ensure_world(zone, arena, false) {
        Ok(()) => {}
        Err(BuildError::NoPacks) => {
            say(zone, p, "This arena has no NPC packs ([Npc] Packs).");
            return;
        }
        Err(BuildError::Pack(_)) => {
            say(zone, p, "The arena's NPC packs have problems; see the log.");
            return;
        }
    }
    let fakes = players::count(zone);
    let Some(mut npcs) = super::take(zone) else {
        return;
    };
    // the room left once the queue has its places, so a spawn doesn't jump
    // it; the boss reserve's places too, as a staff spawn may take them
    let room = super::places(zone, &npcs, None).staff_room(arena);
    let mut waited = None;
    let answer = match npcs.arenas.get_mut(&arena) {
        None => "No NPC world here.".to_string(),
        Some(st) => match st.defs.get(*id).map(players::NpcDef::fakes) {
            None => format!("No NPC {id} in this arena's packs."),
            Some(need) => {
                if fakes + need > st.limits.max_npc_fake as usize {
                    "full".to_string()
                } else {
                    st.world.run(|eng| eng.set_spawn_room(Some(room)));
                    match st
                        .world
                        .run(|eng| eng.spawn(id, at, world::params(&pairs)))
                        .flatten()
                    {
                        Some(n) => {
                            st.pending += 1;
                            format!("Spawned {id} as #{n}.")
                        }
                        None => {
                            let waits = st.world.run(|eng| eng.take_waiting()).unwrap_or_default();
                            if queue && !waits.is_empty() {
                                waited = Some(waits);
                            }
                            "full".to_string()
                        }
                    }
                }
            }
        },
    };
    let answer = match waited {
        Some(waits) => queue_staff(&mut npcs, arena, id, at, pairs, &waits),
        None => answer,
    };
    super::put(zone, npcs);
    say(zone, p, &answer);
}

fn queue_staff(
    npcs: &mut super::Npcs,
    arena: ArenaId,
    id: &str,
    at: (i64, i64),
    pairs: Vec<(String, String)>,
    waits: &[oss_npc::engine::Waiting],
) -> String {
    let staff = npcs
        .queue
        .iter()
        .filter(|e| matches!(e.from, Asker::Host { staff: true, .. }))
        .count();
    if staff >= MAX_STAFF_QUEUED {
        return format!("full; queue is full ({MAX_STAFF_QUEUED} waiting).");
    }
    super::queue_host(npcs, arena, (id.to_owned(), at, pairs), true, waits);
    format!("full; queued, {} waiting.", npcs.queue.len())
}

#[test]
fn staff_queue_refuses_the_65th_spawn() {
    let mut npcs = super::Npcs::default();
    let mut enqueue = || queue_staff(&mut npcs, ArenaId(0), "boss", (0, 0), vec![], &[]);
    for _ in 0..MAX_STAFF_QUEUED {
        assert!(enqueue().starts_with("full; queued,"));
    }
    assert_eq!(enqueue(), "full; queue is full (64 waiting).");
    assert_eq!(npcs.queue.len(), MAX_STAFF_QUEUED);
}

fn c_npcstatus(zone: &mut Zone, inv: &Invocation<'_>) {
    let p = inv.sender;
    if !allowed(zone, p) {
        return;
    }
    let limits = inv
        .arena
        .and_then(|a| zone.arenas.get(a))
        .map(|a| super::limits::Limits::read(zone.cfg.global(), &a.cfg))
        .unwrap_or_else(|| {
            let empty = crate::config::ConfigFile::from_text("");
            super::limits::Limits::read(zone.cfg.global(), &empty)
        });
    let alive = super::alive(zone, None);
    let fakes = players::count(zone);
    let counts: Vec<(ArenaId, usize, i64, EmitCounts)> = super::with(zone, |n| {
        n.arenas
            .iter()
            .map(|(a, st)| (*a, st.alive(), st.limits.max_per_arena, st.emits))
            .collect()
    })
    .unwrap_or_default();
    let mut total = EmitCounts::default();
    let worlds: Vec<String> = counts
        .into_iter()
        .map(|(a, alive, max, e)| {
            total.emits += e.emits;
            total.projectiles += e.projectiles;
            total.dropped += e.dropped;
            let name = zone
                .arenas
                .get(a)
                .map(|x| x.name.clone())
                .unwrap_or_default();
            format!(
                "{name} {alive}/{max} ({} projectiles, {} dropped)",
                e.projectiles, e.dropped
            )
        })
        .collect();
    let lines = [
        format!(
            "NPCs {alive}/{}, fake players {fakes}/{}",
            limits.max_per_zone, limits.max_npc_fake
        ),
        format!(
            "Boss reserve {}, emits {}/NPC {}/arena a second, positions {} a second, tracking {} px",
            limits.boss_reserve,
            limits.emits_per_npc,
            limits.emits_per_arena,
            limits.position_hz,
            limits.track_px
        ),
        format!(
            "Arenas with NPCs: {}",
            if worlds.is_empty() {
                "none".to_string()
            } else {
                worlds.join(", ")
            }
        ),
        format!(
            "Emits {}: {} projectiles sent, {} dropped over the budgets",
            total.emits, total.projectiles, total.dropped
        ),
        queue_line(zone),
    ];
    for l in lines {
        say(zone, p, &l);
    }
}

/// The most queue entries `?npcstatus` names.
const QUEUE_SHOWN: usize = 8;

/// `?npcstatus`'s line for the spawn queue: its first entries, in order.
fn queue_line(zone: &Zone) -> String {
    let queue = super::with(zone, |n| n.queue.clone()).unwrap_or_default();
    if queue.is_empty() {
        return "Spawn queue: empty".to_string();
    }
    let shown: Vec<String> = queue
        .iter()
        .take(QUEUE_SHOWN)
        .map(|e| {
            let name = zone
                .arenas
                .get(e.arena)
                .map(|a| a.name.clone())
                .unwrap_or_default();
            let what = match e.from {
                Asker::Engine(SpawnFrom::Spawner(_)) => "spawner",
                Asker::Engine(SpawnFrom::ModuleSpawner(_)) => "module spawner",
                Asker::Engine(SpawnFrom::Respawn(_)) => "respawn",
                Asker::Engine(_) => "engine",
                Asker::Host { staff: true, .. } => "staff",
                Asker::Host { staff: false, .. } => "spawn line",
            };
            format!("{name} {} ({what})", e.id)
        })
        .collect();
    let more = queue.len().saturating_sub(QUEUE_SHOWN);
    format!(
        "Spawn queue: {} waiting: {}{}",
        queue.len(),
        shown.join(", "),
        if more > 0 {
            format!(", and {more} more")
        } else {
            String::new()
        }
    )
}
