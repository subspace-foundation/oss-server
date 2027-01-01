//! What an arena's NPCs send to its players, from the engine's events:
//!
//! - **Emits** become weapon packets from the NPC's fakes ([`players::fire`]):
//!   from the emitter the emit names, or from the body. Each projectile goes
//!   at the emit's point (`x`, `y`), or at each point of its `at` list
//!   (`rain`, `mines` and `script:` patterns), with its rotation. The engine
//!   has already cut the emit to the per-NPC and per-arena budgets; the
//!   projectiles it dropped are counted ([`EmitCounts`]), and `?npcstatus`
//!   shows them. A projectile the body fires from an `at` list leaves from
//!   where the body is, since the body is seen and is not moved to fire.
//! - **Kills:** an NPC's death sends a kill packet for its body, credited to
//!   the player who did it the most damage (the sum of its `hit` events,
//!   the lower pid on a tie) while still in the arena, else to the engine's
//!   `killer`. A death with no killer (a staff kill) sends none.
//! - **Messages:** `say` to `arena`, and an encounter's `announce` text, go
//!   to everyone in the arena with [`MESSAGE_SOUND`]. `say` to `local` goes
//!   to the players within [`LOCAL_PX`] of the NPC, and a bark to the
//!   players the engine names, without a sound. `say` to `banner` is a
//!   HUD banner ([`super::hud`]).

use std::collections::BTreeMap;

use oss_npc::Value;
use oss_npc::engine::Event;
use oss_proto::common::chat_type;
use oss_proto::position::C2SPosition;

use crate::arena::ArenaId;
use crate::player::{ClientKind, PlayerId};
use crate::zone::Zone;

use super::players::{self, NpcFakes};

/// The sound of an NPC's arena-wide message (ASSS's `SOUND_BEEP1`).
pub const MESSAGE_SOUND: u8 = 1;

/// How far a `say` to `local` carries, in pixels: as far as a bark.
pub const LOCAL_PX: i64 = 1024;

/// An arena's emits since its world was built.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmitCounts {
    /// Emits sent.
    pub emits: u64,
    /// Projectiles sent.
    pub projectiles: u64,
    /// Projectiles the budgets dropped.
    pub dropped: u64,
}

/// A list of whole numbers.
fn ints(v: &Value) -> Vec<i64> {
    v.as_list()
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_int)
        .collect()
}

/// A list of `[x, y]` points.
fn points(v: &Value) -> Vec<(i64, i64)> {
    v.as_list()
        .unwrap_or(&[])
        .iter()
        .filter_map(|p| {
            let xy = p.as_list()?;
            Some((xy.first()?.as_int()?, xy.get(1)?.as_int()?))
        })
        .collect()
}

/// Sends an `emit` event's projectiles from NPC `f`, and counts them.
/// Returns each shot sent: the fake that fired it and its position packet.
pub fn emit(
    zone: &mut Zone,
    f: &mut NpcFakes,
    ev: &Event,
    counts: &mut EmitCounts,
) -> Vec<(PlayerId, C2SPosition)> {
    counts.emits += 1;
    counts.dropped += ev
        .get("dropped")
        .as_int()
        .and_then(|d| u64::try_from(d).ok())
        .unwrap_or(0);
    let weapon = ev.get("weapon").as_str().unwrap_or("bullet");
    let Some(w) = players::wire_weapon(weapon, ev.get("level").as_int().unwrap_or(1)) else {
        return Vec::new();
    };
    let from = ev.get("from").as_str();
    let rots = ints(ev.get("rot"));
    let facing = i64::from(f.rotation);
    let shots: Vec<((i64, i64), i64)> = match (ev.get("x").as_int(), ev.get("y").as_int()) {
        (Some(x), Some(y)) if ev.get("at").is_null() => {
            if weapon == "repel" {
                // a repel has no direction, and the budgets don't count it
                vec![((x, y), facing)]
            } else {
                // an emit the budgets cut to nothing has no rotations left
                rots.iter().map(|&r| ((x, y), r)).collect()
            }
        }
        _ => {
            let at = points(ev.get("at"));
            let body = f.position();
            at.iter()
                .enumerate()
                .map(|(i, &pt)| {
                    let rot = rots.get(i).or(rots.first()).copied().unwrap_or(facing);
                    // the body fires from where it is
                    let pt = if from.is_none() {
                        body.unwrap_or(pt)
                    } else {
                        pt
                    };
                    (pt, rot)
                })
                .collect()
        }
    };
    let mut sent = Vec::with_capacity(shots.len());
    for (at, rot) in shots {
        sent.push(players::fire(zone, f, from, at, rot, w));
        counts.projectiles += 1;
    }
    sent
}

/// Adds a `hit` event's damage to the NPC's tally, by player.
pub fn hit(damage: &mut BTreeMap<usize, BTreeMap<i64, i64>>, ev: &Event) {
    let (Some(n), Some(pid), Some(amount)) = (
        ev.get("npc").as_int().and_then(|n| usize::try_from(n).ok()),
        ev.get("pid").as_int(),
        ev.get("amount").as_int(),
    ) else {
        return;
    };
    if amount > 0 {
        *damage.entry(n).or_default().entry(pid).or_default() += amount;
    }
}

/// A real player in `arena` with pid `pid`.
fn in_arena(zone: &Zone, arena: ArenaId, pid: i64) -> Option<PlayerId> {
    let id = PlayerId(u16::try_from(pid).ok()?);
    zone.players
        .get(id)
        .filter(|p| p.kind != ClientKind::Fake && p.arena == Some(arena))
        .map(|p| p.id)
}

/// A real player in `arena` with pid `pid` on a ship: not spectating, so in
/// the NPC world (npc 0.35.0) and one a kill may be credited to (#688).
fn on_ship(zone: &Zone, arena: ArenaId, pid: i64) -> Option<PlayerId> {
    in_arena(zone, arena, pid).filter(|&p| zone.players.get(p).is_some_and(|p| !p.ship.is_spec()))
}

/// Who a death is credited to: the player in the arena on a ship who did
/// the NPC the most damage (the lower pid on a tie), else the engine's
/// `killer` if on a ship. A spectator is passed over (#688). `None` for a
/// death without a killer, or with no one to credit.
pub fn credit(
    zone: &Zone,
    arena: ArenaId,
    tally: Option<&BTreeMap<i64, i64>>,
    killer: Option<i64>,
) -> Option<PlayerId> {
    let killer = killer?;
    let top = tally.and_then(|t| {
        t.iter()
            .filter(|(pid, _)| on_ship(zone, arena, **pid).is_some())
            // the most damage; among equals, the lower pid (iteration order)
            .fold(None::<(i64, i64)>, |best, (&pid, &dmg)| match best {
                Some((_, b)) if b >= dmg => best,
                _ => Some((pid, dmg)),
            })
            .map(|(pid, _)| pid)
    });
    top.and_then(|pid| on_ship(zone, arena, pid))
        .or_else(|| on_ship(zone, arena, killer))
}

/// Sends the kill packet of NPC `f`'s death, credited as [`credit`] says,
/// for no points: an NPC's rewards are the engine's `xp` and `loot`.
pub fn kill(zone: &mut Zone, f: &NpcFakes, to: Option<PlayerId>) {
    if let Some(killer) = to {
        super::super::game::fake_kill(zone, killer, f.body, 0, 0);
    }
}

/// The real players in `arena`.
fn arena_players(zone: &Zone, arena: ArenaId) -> Vec<PlayerId> {
    zone.players
        .in_arena(arena)
        .filter(|p| p.kind != ClientKind::Fake)
        .map(|p| p.id)
        .collect()
}

fn send(zone: &mut Zone, to: &[PlayerId], sound: u8, text: &str) {
    if to.is_empty() || text.is_empty() {
        return;
    }
    if let Some(c) = zone.iface::<dyn super::super::chat::Chat>() {
        c.send_any_message(zone, to, chat_type::ARENA, sound, -1, text);
    }
}

/// Sends a `say`, `bark` or `encounter` event's text, from NPC `name` at
/// `at` (where its body was last sent).
pub fn message(zone: &mut Zone, arena: ArenaId, ev: &Event, name: &str, at: Option<(i64, i64)>) {
    match ev.ev {
        "say" => {
            let text = format!("{name}: {}", ev.get("text").as_str().unwrap_or(""));
            match ev.get("to").as_str().unwrap_or("local") {
                "arena" => {
                    let to = arena_players(zone, arena);
                    send(zone, &to, MESSAGE_SOUND, &text);
                }
                "local" => {
                    let Some((x, y)) = at else {
                        return;
                    };
                    let to: Vec<PlayerId> = zone
                        .players
                        .in_arena(arena)
                        .filter(|p| p.kind != ClientKind::Fake)
                        .filter(|p| {
                            let (dx, dy) = (i64::from(p.pos.x) - x, i64::from(p.pos.y) - y);
                            dx * dx + dy * dy <= LOCAL_PX * LOCAL_PX
                        })
                        .map(|p| p.id)
                        .collect();
                    send(zone, &to, 0, &text);
                }
                // `banner`: the HUD's
                _ => {}
            }
        }
        "bark" => {
            let text = format!("{name}: {}", ev.get("text").as_str().unwrap_or(""));
            let to: Vec<PlayerId> = ints(ev.get("to"))
                .into_iter()
                .filter_map(|pid| in_arena(zone, arena, pid))
                .collect();
            send(zone, &to, 0, &text);
        }
        "encounter" => {
            let text = ev.get("announce").as_str().unwrap_or("").to_owned();
            let to = arena_players(zone, arena);
            send(zone, &to, MESSAGE_SOUND, &text);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hits_add_up_by_player() {
        let mut d = BTreeMap::new();
        let ev = |pid: i64, amount: i64| Event {
            tick: 0,
            ev: "hit",
            fields: vec![
                ("npc", Value::Int(3)),
                ("pid", Value::Int(pid)),
                ("amount", Value::Int(amount)),
            ],
        };
        hit(&mut d, &ev(1, 10));
        hit(&mut d, &ev(2, 15));
        hit(&mut d, &ev(1, 10));
        hit(&mut d, &ev(2, 0));
        assert_eq!(d[&3], BTreeMap::from([(1, 20), (2, 15)]));
    }

    #[test]
    fn weapons_on_the_wire() {
        use oss_proto::position::weapon_type;
        let w = players::wire_weapon("bullet", 3).unwrap();
        assert_eq!(
            (w.kind, w.level, w.alternate),
            (weapon_type::BULLET, 2, false)
        );
        let w = players::wire_weapon("mine", 1).unwrap();
        assert_eq!((w.kind, w.level, w.alternate), (weapon_type::BOMB, 0, true));
        let w = players::wire_weapon("thor", 4).unwrap();
        assert_eq!((w.kind, w.level), (weapon_type::THOR, 0));
        assert_eq!(players::wire_weapon("laser", 1), None);
    }
}
