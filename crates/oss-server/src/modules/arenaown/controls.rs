//! The zone's side of the arena controls (zone-link 0.16.0): who may enter
//! an invite-only arena, sending out those who may no longer stay, leaving
//! hidden and invite-only arenas off the in-game arena list, the greeting,
//! timed messages, and restarts now and at a set time. The ops themselves
//! are [`crate::modules::zonelink::controls`].

use std::collections::BTreeMap;

use crate::arena::{ArenaId, ArenaStatus};
use crate::modules::arenaman::{self, GoRequest};
use crate::modules::capman::Capabilities;
use crate::modules::zonelink::arenas::CAP_ARENAS;
use crate::modules::zonelink::controls::{self, Controls, Privacy};
use crate::modules::zonelink::ops::CAP_ZONE;
use crate::player::PlayerId;
use crate::zone::Zone;

use super::{ArenaOwn, DEFAULT_ARENA, now_in, tell};

/// How long before a restart set for later players are warned, in seconds.
pub const WARN_BEFORE: u64 = 60;
/// How often the controls are looked at, in ticks (one second).
pub const CHECK: u64 = 100;

/// What the zone keeps of the controls between looks, not saved.
#[derive(Default)]
pub(super) struct Running {
    /// When `restart_arena` ops were begun, by arena (`RestartsPerHour`).
    pub(super) restarts: BTreeMap<String, Vec<u64>>,
    /// By arena: when its timed messages were set, and how many times each
    /// has come due.
    due: BTreeMap<String, (u64, Vec<u64>)>,
    /// The restart each arena's players were warned of.
    warned: BTreeMap<String, u64>,
    /// Control changes to carry out once the op that made them is done
    /// and the records are back.
    pub(super) changes: Vec<(String, Controls, Controls)>,
}

/// The arena a player was last in, for keeping them there when an
/// invite-only arena refuses them.
#[derive(Debug, Clone, Copy)]
pub(super) struct LastArena(pub(super) ArenaId);

fn staff(zone: &mut Zone, name: &str) -> bool {
    zone.iface::<dyn Capabilities>().is_some_and(|c| {
        c.has_capability_by_name(zone, name, CAP_ARENAS)
            || c.has_capability_by_name(zone, name, CAP_ZONE)
    })
}

/// Whether the player may be in the arena of base name `base` as its
/// privacy says: always unless it is invite only; then its owner, its
/// co-mods, its invited players, the zone's staff (`zonelink_arenas` or
/// `zonelink_zone`) and bots.
pub(super) fn may_be_in(zone: &mut Zone, player: PlayerId, base: &str) -> bool {
    let Some(s) = zone.res.get::<ArenaOwn>() else {
        return true;
    };
    let Some(name) = zone
        .players
        .get(player)
        .map(|p| p.name.to_ascii_lowercase())
    else {
        return true;
    };
    let base = base.to_ascii_lowercase();
    controls::may_enter(&s.book, &base, &name)
        || crate::modules::bots::is_bot(zone, player)
        || staff(zone, &name)
}

/// Whether the player sees the arena of base name `base` in the zone's
/// arena list: always unless it is hidden or invite only; then its owner,
/// its co-mods, (invite only) its invited players and the zone's staff.
pub fn listed(zone: &mut Zone, player: PlayerId, base: &str) -> bool {
    let Some(s) = zone.res.get::<ArenaOwn>() else {
        return true;
    };
    let Some(name) = zone
        .players
        .get(player)
        .map(|p| p.name.to_ascii_lowercase())
    else {
        return true;
    };
    controls::listed_for(&s.book, &base.to_ascii_lowercase(), &name) || staff(zone, &name)
}

/// Whether the arena of base name `base` is listed to everyone (the web
/// status page): not hidden nor invite only.
pub fn listed_publicly(zone: &Zone, base: &str) -> bool {
    zone.res.get::<ArenaOwn>().is_none_or(|s| {
        s.book
            .controls
            .get(&base.to_ascii_lowercase())
            .is_none_or(|c| c.privacy == Privacy::Open)
    })
}

/// Whether `player` (a name, lower case) sees the arena in `list_arenas`
/// as its privacy says.
pub fn listed_by_name(zone: &Zone, player: &str, arena: &str) -> bool {
    zone.res
        .get::<ArenaOwn>()
        .is_none_or(|s| controls::listed_for(&s.book, &controls::key(arena), player))
}

/// Keeps a player out of an invite-only arena they may not enter: back to
/// the arena they were in when it is still open to them, or else as for a
/// closed arena. Gives whether it refused them.
pub(super) fn refuse(zone: &mut Zone, player: PlayerId, arena: ArenaId, base: &str) -> bool {
    if may_be_in(zone, player, base) {
        return false;
    }
    let back = zone
        .players
        .get(player)
        .and_then(|p| p.ext.get::<LastArena>())
        .map(|l| l.0)
        .filter(|&a| a != arena)
        .and_then(|a| zone.arenas.get(a))
        .filter(|a| a.status == ArenaStatus::Running)
        .map(|a| (a.id, a.basename.clone()));
    tell(zone, player, &format!("Arena {base} is invite only."));
    match back {
        Some((id, b)) if !super::is_closed(zone, &b) && may_be_in(zone, player, &b) => {
            if let Some(p) = zone.players.get_mut(player) {
                p.arena = Some(id);
            }
        }
        _ => super::keep_out(zone, player, arena),
    }
    tracing::info!(target: "arenaown", arena = %base, pid = player.0, "kept out of an invite-only arena");
    true
}

/// The ids of the running arenas of base name `base`.
fn live_ids(zone: &Zone, base: &str) -> Vec<ArenaId> {
    zone.arenas
        .iter()
        .filter(|a| a.basename.eq_ignore_ascii_case(base) && a.status == ArenaStatus::Running)
        .map(|a| a.id)
        .collect()
}

/// Whether the arena of base name `base` is running.
pub(super) fn is_live(zone: &Zone, base: &str) -> bool {
    !live_ids(zone, base).is_empty()
}

/// Sends each player in the arena who may no longer be in it to the
/// default arena; bots stay. One partway in is sent out once they are in,
/// by [`send_uninvited_out`].
fn send_out_uninvited(zone: &mut Zone, base: &str) {
    let here: Vec<PlayerId> = live_ids(zone, base)
        .into_iter()
        .flat_map(|id| zone.players.in_arena(id).map(|p| p.id).collect::<Vec<_>>())
        .collect();
    for p in here {
        if may_be_in(zone, p, base) {
            continue;
        }
        send_uninvited_out(zone, p, base);
    }
}

/// Sends `p` to the default arena, telling them the arena of base name
/// `base` is now invite only. A player who was partway in when it became
/// invite only, or when they were taken off its list, is sent out this way
/// once they are in (oss-server#724).
pub(super) fn send_uninvited_out(zone: &mut Zone, p: PlayerId, base: &str) {
    let Some(req) = zone.players.get(p).map(|x| GoRequest {
        name: DEFAULT_ARENA.to_owned(),
        ship: x.ship,
        resolution: x.resolution,
        want_all_lvz: x.want_all_lvz,
        accept_audio: x.accept_audio,
        obscenity_filter: x.obscenity_filter,
    }) else {
        return;
    };
    tell(zone, p, &format!("Arena {base} is now invite only."));
    arenaman::go(zone, p, req);
}

/// Carries out the control changes ops made: see [`changed`].
pub(super) fn carry_out(zone: &mut Zone) {
    let changes = zone
        .res
        .get_mut::<ArenaOwn>()
        .map(|s| std::mem::take(&mut s.running.changes))
        .unwrap_or_default();
    for (arena, old, new) in changes {
        changed(zone, &arena, &old, &new);
    }
}

/// What a control op's change means in the zone.
fn changed(zone: &mut Zone, arena: &str, old: &Controls, new: &Controls) {
    let shut = new.privacy == Privacy::Invite
        && (old.privacy != Privacy::Invite || old.invited.iter().any(|n| !new.is_invited(n)));
    if shut {
        send_out_uninvited(zone, arena);
    }
    if let Some(s) = zone.res.get_mut::<ArenaOwn>() {
        if old.messages_since != new.messages_since || old.timed != new.timed {
            s.running.due.remove(arena);
        }
        if old.restart_at != new.restart_at {
            s.running.warned.remove(arena);
        }
    }
}

/// Restarts the live arena of base name `base`: its game starts again from
/// its configuration and everyone in it, bots too, enters it again.
pub(super) fn restart(zone: &mut Zone, base: &str) -> bool {
    let ids = live_ids(zone, base);
    if ids.is_empty() {
        return false;
    }
    for id in &ids {
        super::arena_message(zone, *id, &format!("Arena {base} is restarting."));
    }
    let mut all = true;
    for id in ids {
        all &= arenaman::recycle_arena(zone, id);
    }
    if all {
        tracing::info!(target: "arenaown", arena = %base, "arena restarted");
    } else {
        tracing::warn!(target: "arenaown", arena = %base, "arena could not restart");
    }
    all
}

/// Sends the greeting to a player who entered the arena of base name
/// `base`.
pub(super) fn greet(zone: &mut Zone, player: PlayerId, base: &str) {
    let greeting = zone
        .res
        .get::<ArenaOwn>()
        .and_then(|s| s.book.controls.get(&base.to_ascii_lowercase()))
        .and_then(|c| c.greeting.clone());
    if let Some(g) = greeting {
        tell(zone, player, &g);
    }
}

/// Once a second: restarts set for now take place (or are dropped when the
/// arena isn't live), their players are warned a minute before, and timed
/// messages that came due are sent to arenas with players in them.
pub(super) fn check(zone: &mut Zone) {
    let now = now_in(zone);
    let Some(s) = zone.res.get::<ArenaOwn>() else {
        return;
    };
    let all: Vec<(String, Controls)> = s
        .book
        .controls
        .iter()
        .filter(|(_, c)| c.restart_at.is_some() || !c.timed.is_empty())
        .map(|(n, c)| (n.clone(), c.clone()))
        .collect();
    for (name, c) in all {
        if let Some(at) = c.restart_at {
            if now >= at {
                take_place(zone, &name, now);
                continue;
            }
            let warned = zone
                .res
                .get::<ArenaOwn>()
                .and_then(|s| s.running.warned.get(&name).copied());
            if at <= now + WARN_BEFORE && warned != Some(at) {
                for id in live_ids(zone, &name) {
                    super::arena_message(zone, id, &format!("Arena {name} restarts in a minute."));
                }
                if let Some(s) = zone.res.get_mut::<ArenaOwn>() {
                    s.running.warned.insert(name.clone(), at);
                }
            }
        }
        send_due(zone, &name, &c, now);
    }
}

fn take_place(zone: &mut Zone, name: &str, now: u64) {
    let live = is_live(zone, name);
    let restarted = live && restart(zone, name);
    let mut book = super::take_book(zone);
    let event = if restarted {
        controls::restarted_by_zone(&mut book, name, now)
    } else {
        if let Some(c) = book.controls.get_mut(name) {
            c.restart_at = None;
        }
        None
    };
    super::put_book(zone, book);
    if let Some(s) = zone.res.get_mut::<ArenaOwn>() {
        s.save_book();
        s.running.warned.remove(name);
    }
    if let Some(e) = event {
        super::publish(zone, &[e]);
    } else {
        tracing::info!(target: "arenaown", arena = %name, live, "a restart set for later was dropped");
    }
}

fn send_due(zone: &mut Zone, name: &str, c: &Controls, now: u64) {
    if c.timed.is_empty() {
        return;
    }
    let counts: Vec<u64> = c
        .timed
        .iter()
        .map(|m| now.saturating_sub(c.messages_since) / m.every.max(1))
        .collect();
    let Some(s) = zone.res.get_mut::<ArenaOwn>() else {
        return;
    };
    // first seen (or set again): what has come due already is not sent
    let entry = s
        .running
        .due
        .entry(name.to_owned())
        .or_insert_with(|| (c.messages_since, counts.clone()));
    if entry.0 != c.messages_since || entry.1.len() != counts.len() {
        *entry = (c.messages_since, counts.clone());
    }
    let mut send = Vec::new();
    for (i, n) in counts.iter().enumerate() {
        if *n > entry.1[i] {
            entry.1[i] = *n;
            send.push(c.timed[i].text.clone());
        }
    }
    if send.is_empty() {
        return;
    }
    for id in live_ids(zone, name) {
        if zone.players.in_arena(id).next().is_none() {
            continue;
        }
        for t in &send {
            super::arena_message(zone, id, t);
        }
    }
}
