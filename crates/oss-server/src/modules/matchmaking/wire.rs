//! What a matchmaking pack on the client is told, and what it may ask: the
//! `matchmaking` page's `DATA` messages (0.2.0 draft).
//!
//! The module serves one pack, `Matchmaking:Pack` (default
//! [`DEFAULT_PACK`]). Players holding it are sent:
//!
//! - `QUEUES` when they ask (`STATUS_REQ`) and when a queue, their place in
//!   one or their hold changes;
//! - `MATCH_STATE` for their match when they ask and when it changes;
//! - `MATCH_END` when it ends;
//! - `SUB_OFFER` when a slot opens in a match they could take it in: they
//!   search in its queue, or are in its arena and in no match;
//! - `GROUP_STATE` when they ask and when their group or invite changes;
//! - `RESULT` for each request.
//!
//! Changes are gathered and sent at most every [`FLUSH_TICKS`], so a burst
//! of them (a match filling, a ready check) sends each holder one message.
//!
//! Requests (`JOIN`, `LEAVE`, `SUB_ACCEPT`, `READY`, `GROUP`) go through the
//! same handling as the commands (`?next`, `?cancel`, `?sub`, `?ready`,
//! `?group`), so they are refused for the same reasons, and `RESULT` carries
//! the line the command would have printed. A player may make
//! [`BURST`] requests within [`WINDOW_TICKS`]; past that they are answered
//! `busy`, and past twice that dropped. Messages meant for clients are
//! dropped when a client sends them.
//!
//! Pack holders are spared the module's chat lines that the messages above
//! repeat (match found, ready check, lag-outs, sub offers, group news).
//! Lines the page has no field for still reach them: which arena to go to,
//! why a match was cancelled, how to get back into one. Players without the
//! pack get every line.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use oss_proto::ext::matchmaking::{
    self as page, MatchmakingMessage as Msg, MmResult, Queue, Queues, Slot, SubOffer,
};

use super::super::extension::{self, ExtensionData};
use super::group::{self, GroupOp};
use super::lifecycle::{self, Phase};
use super::queue::{self, QueueState};
use super::{Events, MatchEnd, MatchId, Outcome, Status};
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::time::Ticks;
use crate::zone::Zone;

/// The pack served when `Matchmaking:Pack` is not set: the spec's reference
/// pack.
pub const DEFAULT_PACK: &str = "example.matchmaking";
/// How often gathered changes are sent, in ticks.
pub const FLUSH_TICKS: u64 = 25;
/// Requests one player may make within [`WINDOW_TICKS`].
pub const BURST: u32 = 8;
/// The window [`BURST`] is counted over, in ticks.
pub const WINDOW_TICKS: u64 = 100;

#[derive(Default)]
struct Wire {
    pack: String,
    queues_dirty: bool,
    matches_dirty: BTreeSet<MatchId>,
    groups_dirty: BTreeSet<PlayerId>,
    /// Each player's request window: when it started, requests in it.
    rate: HashMap<PlayerId, (Ticks, u32)>,
}

fn w(zone: &mut Zone) -> &mut Wire {
    zone.res.get_or_default::<Wire>()
}

fn pack(zone: &mut Zone) -> String {
    w(zone).pack.clone()
}

fn holds(zone: &mut Zone, p: PlayerId) -> bool {
    let pack = pack(zone);
    extension::has_pack(zone, p, &pack)
}

fn send(zone: &mut Zone, p: PlayerId, m: &Msg) {
    let pack = pack(zone);
    match m.encode() {
        Ok(b) => {
            extension::send_data(zone, p, &pack, &b);
        }
        Err(e) => {
            tracing::warn!(target: "matchmaking", pid = p.0, "can't encode a pack message: {e}");
        }
    }
}

/// Every player holding the pack.
fn holders(zone: &mut Zone) -> Vec<PlayerId> {
    let ids = zone.players.ids();
    ids.into_iter().filter(|&p| holds(zone, p)).collect()
}

// ---- what is sent -----------------------------------------------------------

fn clamp16(v: u32) -> u16 {
    v.min(u32::from(u16::MAX)) as u16
}

/// A tick count for a field whose all-ones value means "none".
fn ticks32(v: u64) -> u32 {
    v.min(u64::from(u32::MAX - 1)) as u32
}

fn queues_msg(zone: &mut Zone, p: PlayerId) -> Msg {
    let (list, hold) = queue::view(zone, p);
    Msg::Queues(Queues {
        queues: list
            .into_iter()
            .take(page::MAX_QUEUES)
            .map(|q| Queue {
                name: q.name,
                description: q.description,
                solo: q.solo,
                groups: q.groups,
                queued: q.queued,
                // 0xFFFF is the page's "no estimate"
                est_wait: q.est_wait.map(|s| s.min(0xFFFE) as u16),
                state: match q.state {
                    QueueState::None => page::QueueState::None,
                    QueueState::Searching => page::QueueState::Searching,
                    QueueState::Playing => page::QueueState::Playing,
                },
                wait: q.wait,
            })
            .collect(),
        hold: Some(clamp16(hold)),
    })
}

/// Cuts `s` to at most `max` bytes, on a character boundary.
fn cut(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn match_msg(zone: &mut Zone, id: MatchId) -> Option<Msg> {
    let v = lifecycle::view(zone, id)?;
    let build = |name_max: usize| {
        Msg::MatchState(page::MatchState {
            match_id: v.id,
            match_type: cut(&v.match_type, page::MAX_MATCH_TYPE),
            phase: match v.phase {
                Phase::Arriving => page::Phase::Arriving,
                Phase::ReadyCheck => page::Phase::ReadyCheck,
                Phase::Countdown => page::Phase::Countdown,
                Phase::Playing => page::Phase::Playing,
            },
            ticks_left: v.ticks_left.map(ticks32),
            teams: v
                .teams
                .iter()
                .map(|t| page::Team {
                    freq: t.freq,
                    score: t.score,
                    rating: t.rating.filter(|&r| r != 0xFFFF),
                    win_pct: None,
                    slots: t
                        .slots
                        .iter()
                        .map(|s| Slot {
                            name: cut(&s.name, name_max),
                            ship: s.ship.min(page::SPECTATOR),
                            lives: s.lives.filter(|&l| l != 255),
                            ready: s.ready,
                            lagged_out: s.lagged_out,
                            sub_wanted: s.sub_wanted,
                            lagouts: s.lagouts,
                            rating: s.rating.filter(|&r| r != 0xFFFF),
                        })
                        .collect(),
                })
                .collect(),
        })
    };
    // The page lets a 16-slot match pass its 472 bytes with long names; the
    // server shortens the names rather than send it.
    [page::MAX_NAME, 12, 8, 4]
        .into_iter()
        .map(build)
        .find(|m| m.encode().is_ok())
}

fn group_msg(zone: &mut Zone, p: PlayerId) -> Msg {
    let g = group::view(zone, p);
    Msg::GroupState(page::GroupState {
        members: g
            .members
            .into_iter()
            .take(page::MAX_MEMBERS)
            .map(|n| cut(&n, page::MAX_NAME))
            .collect(),
        invite_from: g.invite_from.map(|n| cut(&n, page::MAX_NAME)),
        invite_ticks: g.invite_ticks.map(ticks32),
    })
}

fn end_msg(end: &MatchEnd) -> Msg {
    Msg::MatchEnd(page::MatchEnd {
        match_id: end.id,
        winner: end.winner.filter(|&f| f != 0xFFFF),
        reason: end.reason.code(),
        game_id: None,
        changes: end
            .changes
            .iter()
            .take(page::MAX_CHANGES)
            .map(|(name, freq, change)| page::RatingChange {
                name: cut(name, page::MAX_NAME),
                freq: *freq,
                change: *change,
            })
            .collect(),
    })
}

/// Sends what changed since the last flush.
fn flush(zone: &mut Zone) {
    let (queues, matches, groups) = {
        let w = w(zone);
        (
            std::mem::take(&mut w.queues_dirty),
            std::mem::take(&mut w.matches_dirty),
            std::mem::take(&mut w.groups_dirty),
        )
    };
    if queues {
        for p in holders(zone) {
            let m = queues_msg(zone, p);
            send(zone, p, &m);
        }
    }
    for id in matches {
        let Some(m) = match_msg(zone, id) else {
            continue;
        };
        let players = lifecycle::view(zone, id)
            .map(|v| v.players)
            .unwrap_or_default();
        for p in players {
            if holds(zone, p) {
                send(zone, p, &m);
            }
        }
    }
    for p in groups {
        if holds(zone, p) {
            let m = group_msg(zone, p);
            send(zone, p, &m);
        }
    }
}

// ---- events from the module -------------------------------------------------

struct Listener;

impl Events for Listener {
    fn queues_changed(&self, zone: &mut Zone) {
        w(zone).queues_dirty = true;
    }

    fn match_changed(&self, zone: &mut Zone, id: MatchId) {
        let w = w(zone);
        w.matches_dirty.insert(id);
        // a match found or ended changes its players' queue states too
        w.queues_dirty = true;
    }

    fn match_ended(&self, zone: &mut Zone, end: &MatchEnd) {
        w(zone).matches_dirty.remove(&end.id);
        let m = end_msg(end);
        for &p in &end.players {
            if holds(zone, p) {
                send(zone, p, &m);
            }
        }
        w(zone).queues_dirty = true;
    }

    fn sub_wanted(&self, zone: &mut Zone, id: MatchId, freq: u16) {
        let Some(v) = lifecycle::view(zone, id) else {
            return;
        };
        let ship = v
            .teams
            .iter()
            .find(|t| t.freq == freq)
            .and_then(|t| t.slots.iter().find(|s| s.sub_wanted))
            .map(|s| s.ship)
            .filter(|&s| s < page::SPECTATOR);
        let offer = Msg::SubOffer(SubOffer {
            match_id: id,
            match_type: cut(&v.match_type, page::MAX_MATCH_TYPE),
            freq,
            ship,
            expires: None,
        });
        let Some(qi) = lifecycle::queue_of(zone, id) else {
            return;
        };
        let Some(arena) = queue::st(zone).queues.get(qi).map(|q| q.arena.clone()) else {
            return;
        };
        let searching: Vec<PlayerId> = queue::st(zone).waiting[qi]
            .iter()
            .flat_map(|e| e.players.iter().copied())
            .collect();
        for p in holders(zone) {
            if v.players.contains(&p) || lifecycle::match_of(zone, p).is_some() {
                continue;
            }
            let here = zone
                .players
                .get(p)
                .and_then(|x| x.arena)
                .and_then(|a| zone.arenas.get(a))
                .is_some_and(|a| a.name.eq_ignore_ascii_case(&arena));
            if here || searching.contains(&p) {
                send(zone, p, &offer);
            }
        }
    }

    fn group_changed(&self, zone: &mut Zone, players: &[PlayerId]) {
        let w = w(zone);
        w.groups_dirty.extend(players.iter().copied());
        w.queues_dirty = true;
    }

    fn quiet(&self, zone: &mut Zone, player: PlayerId) -> bool {
        holds(zone, player)
    }
}

// ---- requests from the pack -------------------------------------------------

/// Counts a request: `None` when it is to be dropped unanswered, else
/// whether it may run (`false`: answer `busy`).
fn admit(zone: &mut Zone, p: PlayerId) -> Option<bool> {
    let now = zone.now();
    let e = w(zone).rate.entry(p).or_insert((now, 0));
    if now.0.saturating_sub(e.0.0) >= WINDOW_TICKS {
        *e = (now, 0);
    }
    e.1 = e.1.saturating_add(1);
    if e.1 > 2 * BURST {
        None
    } else {
        Some(e.1 <= BURST)
    }
}

fn result(zone: &mut Zone, p: PlayerId, req: u16, action: page::Action, status: u8, text: &str) {
    let m = Msg::Result(MmResult {
        req,
        action,
        status,
        message: cut(text, 255),
    });
    send(zone, p, &m);
}

fn on_data(zone: &mut Zone, ev: &ExtensionData) {
    if ev.pack_id != pack(zone) {
        return;
    }
    let p = ev.player;
    let msg = match Msg::decode(&ev.payload) {
        Ok(m) if m.is_c2s() => m,
        Ok(_) => {
            tracing::debug!(target: "matchmaking", pid = p.0, "client sent a server's message; dropped");
            return;
        }
        Err(e) => {
            tracing::debug!(target: "matchmaking", pid = p.0, code = e.code(), "pack payload dropped: {e}");
            return;
        }
    };
    let Some(ok) = admit(zone, p) else {
        return;
    };
    let (req, action) = match &msg {
        Msg::StatusReq => {
            if ok {
                status(zone, p);
            }
            return;
        }
        Msg::Join { req, .. } => (*req, page::Action::Join),
        Msg::Leave { req, .. } => (*req, page::Action::Leave),
        Msg::SubAccept { req, .. } => (*req, page::Action::Sub),
        Msg::Ready { req, .. } => (*req, page::Action::Ready),
        Msg::Group { req, .. } => (*req, page::Action::Group),
        _ => return,
    };
    if !ok {
        let text = "Too many requests: wait a moment.";
        result(zone, p, req, action, page::status::BUSY, text);
        return;
    }
    let o: Outcome = match msg {
        Msg::Join { queue, .. } => queue::join(zone, p, &queue),
        Msg::Leave { queue, .. } => {
            queue::leave(zone, p, (!queue.is_empty()).then_some(queue.as_str()))
        }
        Msg::SubAccept { match_id, .. } => lifecycle::sub(zone, p, Some(match_id)),
        Msg::Ready { ready, .. } => lifecycle::set_ready(zone, p, ready),
        Msg::Group { op, name, .. } => {
            let op = match op {
                page::GroupOp::Invite => GroupOp::Invite,
                page::GroupOp::Accept => GroupOp::Accept,
                page::GroupOp::Decline => GroupOp::Decline,
                page::GroupOp::Leave => GroupOp::Leave,
                page::GroupOp::Disband => GroupOp::Disband,
            };
            group::op(zone, p, op, &name)
        }
        _ => return,
    };
    let code = if o.status == Status::Ok {
        page::status::OK
    } else {
        o.status.code()
    };
    result(zone, p, req, action, code, &o.message);
}

/// `STATUS_REQ`: the player's queues, group and match, now.
fn status(zone: &mut Zone, p: PlayerId) {
    let m = queues_msg(zone, p);
    send(zone, p, &m);
    let m = group_msg(zone, p);
    send(zone, p, &m);
    if let Some(m) = lifecycle::match_of(zone, p).and_then(|id| match_msg(zone, id)) {
        send(zone, p, &m);
    }
}

/// Installs the pack side.
pub(crate) fn install(zone: &mut Zone, me: Owner) {
    let pack = zone
        .cfg
        .global()
        .get("Matchmaking", "Pack")
        .unwrap_or(DEFAULT_PACK)
        .to_owned();
    zone.res.insert(Wire {
        pack,
        ..Wire::default()
    });
    super::add_events(zone, Arc::new(Listener));
    zone.on::<ExtensionData>(me, Scope::Global, on_data);
    zone.set_timer(me, FLUSH_TICKS, FLUSH_TICKS, |z| {
        flush(z);
        true
    });
}
