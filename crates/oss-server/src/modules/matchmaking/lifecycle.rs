//! A match from "found" to its end: arriving, the ready check, the
//! countdown, play, lag-outs, substitutes and the result.

use super::queue::{self, after, st, tell};
use super::{
    EndReason, HoldKind, MatchEnd, MatchId, MatchInfo, MatchResult, Outcome, Played, Status, Team,
    Waiting,
};
use crate::arena::ArenaId;
use crate::modules::core::{Action, PlayerAction};
use crate::modules::game::{ShipFreqChange, set_ship_and_freq};
use crate::player::{PlayerId, Ship};
use crate::registry::{Owner, Scope};
use crate::time::{TICKS_PER_SECOND, Ticks};
use crate::zone::Zone;

/// A match's phase, as the spec numbers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Players are on their way to the arena.
    Arriving,
    /// Waiting for everyone to say they are ready.
    ReadyCheck,
    /// Everyone is in; play starts when the countdown ends.
    Countdown,
    /// The match is on.
    Playing,
}

#[derive(Debug, Clone)]
pub(crate) struct Slot {
    /// The player in the slot; empty while it waits for a substitute.
    name: String,
    /// Their id while connected and in the match's arena.
    pid: Option<PlayerId>,
    arrived: bool,
    ready: bool,
    ship: Ship,
    lives: Option<u8>,
    /// Until when a lagged-out player may `?return`.
    lagged_until: Option<Ticks>,
    sub_wanted: bool,
    lagouts: u8,
    rating: Option<u16>,
    /// When the slot's player last started playing (or came back).
    since: Option<Ticks>,
    /// Ticks the slot's player has played so far.
    played: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct TeamState {
    freq: u16,
    score: u16,
    slots: Vec<Slot>,
}

#[derive(Debug, Clone)]
pub(crate) struct Match {
    id: MatchId,
    queue: usize,
    arena: String,
    phase: Phase,
    /// When the phase ends (for play, the time limit; `None` for none).
    ends: Option<Ticks>,
    started: Option<Ticks>,
    teams: Vec<TeamState>,
    /// The queue entries it came from, to put back if it falls through.
    entries: Vec<Waiting>,
    /// Players who left the match for good, by team: their part in it.
    former: Vec<(u16, Played)>,
}

impl Match {
    pub(crate) fn queue_index(&self) -> usize {
        self.queue
    }

    /// Whether a lagged-out slot is waiting for `name` to return.
    pub(crate) fn awaits(&self, name: &str) -> bool {
        self.slots()
            .any(|s| s.lagged_until.is_some() && s.name.eq_ignore_ascii_case(name))
    }

    fn slots(&self) -> impl Iterator<Item = &Slot> {
        self.teams.iter().flat_map(|t| t.slots.iter())
    }

    fn players(&self) -> Vec<PlayerId> {
        self.slots().filter_map(|s| s.pid).collect()
    }

    fn find(&self, p: PlayerId) -> Option<(usize, usize)> {
        self.teams.iter().enumerate().find_map(|(t, team)| {
            team.slots
                .iter()
                .position(|s| s.pid == Some(p))
                .map(|i| (t, i))
        })
    }
}

fn arena_id(zone: &Zone, name: &str) -> Option<ArenaId> {
    zone.arenas
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(name))
        .map(|a| a.id)
}

fn in_arena(zone: &Zone, p: PlayerId, arena: &str) -> bool {
    zone.players
        .get(p)
        .and_then(|x| x.arena)
        .and_then(|a| zone.arenas.get(a))
        .is_some_and(|a| a.name.eq_ignore_ascii_case(arena))
}

fn name_of(zone: &Zone, p: PlayerId) -> String {
    zone.players
        .get(p)
        .map(|x| x.name.clone())
        .unwrap_or_default()
}

fn spec(zone: &mut Zone, p: PlayerId) {
    let freq = zone
        .players
        .get(p)
        .and_then(|x| x.arena)
        .and_then(|a| zone.arenas.get(a))
        .map(super::super::arenaman::spec_freq);
    if let Some(f) = freq {
        set_ship_and_freq(zone, p, Ship::SPEC, f);
    }
}

/// The match `player` is in, if any.
pub fn match_of(zone: &mut Zone, player: PlayerId) -> Option<MatchId> {
    st(zone)
        .matches
        .values()
        .find(|m| m.find(player).is_some())
        .map(|m| m.id)
}

pub(crate) fn queue_of(zone: &mut Zone, id: MatchId) -> Option<usize> {
    st(zone).matches.get(&id).map(|m| m.queue)
}

/// Frequencies `teams` long that no other match in `arena` uses.
fn free_freqs(zone: &mut Zone, arena: &str, base: u16, teams: usize) -> Vec<u16> {
    let used: Vec<u16> = st(zone)
        .matches
        .values()
        .filter(|m| m.arena.eq_ignore_ascii_case(arena))
        .flat_map(|m| m.teams.iter().map(|t| t.freq))
        .collect();
    let mut start = base;
    loop {
        let block: Vec<u16> = (0..teams as u16).map(|i| start + i).collect();
        if block.iter().all(|f| !used.contains(f)) || start > 9000 {
            return block;
        }
        start += teams as u16;
    }
}

/// Makes a match from the teams a matcher picked.
pub(crate) fn create(zone: &mut Zone, qi: usize, teams: Vec<Vec<Waiting>>) {
    let q = st(zone).queues[qi].clone();
    let arrive = st(zone).settings.arrive;
    let now = zone.now();
    let ratings = super::ratings(zone);
    let freqs = free_freqs(zone, &q.arena, q.freq_base, q.teams);
    let mut team_states = Vec::new();
    for (t, entries) in teams.iter().enumerate() {
        let mut slots = Vec::new();
        for p in entries.iter().flat_map(|e| e.players.iter().copied()) {
            let name = name_of(zone, p);
            let rating = ratings.rating(zone, &name, &q.rating_group);
            slots.push(Slot {
                name,
                pid: Some(p),
                arrived: false,
                ready: false,
                ship: Ship(0),
                lives: None,
                lagged_until: None,
                sub_wanted: false,
                lagouts: 0,
                rating,
                since: None,
                played: 0,
            });
        }
        team_states.push(TeamState {
            freq: freqs[t],
            score: 0,
            slots,
        });
    }
    let id = {
        let s = st(zone);
        s.next_match = s.next_match.wrapping_add(1).max(1);
        let id = s.next_match;
        s.matches.insert(
            id,
            Match {
                id,
                queue: qi,
                arena: q.arena.clone(),
                phase: Phase::Arriving,
                ends: Some(after(now, arrive)),
                started: None,
                teams: team_states,
                entries: teams.into_iter().flatten().collect(),
                former: Vec::new(),
            },
        );
        id
    };
    let players = st(zone).matches[&id].players();
    for p in players {
        let text = if in_arena(zone, p, &q.arena) {
            format!("Match found: {} (match {id}). Get ready.", q.name)
        } else {
            format!(
                "Match found: {} (match {id}), in arena {}. Type ?go {} within {} s.",
                q.name,
                q.arena,
                q.arena,
                arrive / TICKS_PER_SECOND
            )
        };
        tell(zone, p, &text);
    }
    arrivals(zone, id);
    super::emit(zone, |e, z| e.match_changed(z, id));
}

/// Puts players who have reached the arena on their team.
fn arrivals(zone: &mut Zone, id: MatchId) {
    let Some(m) = st(zone).matches.get(&id).cloned() else {
        return;
    };
    if m.phase != Phase::Arriving {
        return;
    }
    let mut any = false;
    for (t, team) in m.teams.iter().enumerate() {
        for (i, s) in team.slots.iter().enumerate() {
            let Some(p) = s.pid else { continue };
            if s.arrived || !in_arena(zone, p, &m.arena) {
                continue;
            }
            let ship = zone
                .players
                .get(p)
                .map(|x| x.ship)
                .filter(|s| !s.is_spec())
                .unwrap_or(Ship(0));
            if let Some(mm) = st(zone).matches.get_mut(&id) {
                let slot = &mut mm.teams[t].slots[i];
                slot.arrived = true;
                slot.ship = ship;
            }
            set_ship_and_freq(zone, p, ship, team.freq);
            any = true;
        }
    }
    let all = st(zone)
        .matches
        .get(&id)
        .is_some_and(|m| m.slots().all(|s| s.arrived));
    if all {
        let ready = st(zone).settings.ready;
        let now = zone.now();
        if let Some(mm) = st(zone).matches.get_mut(&id) {
            mm.phase = Phase::ReadyCheck;
            mm.ends = Some(after(now, ready));
        }
        let players = st(zone).matches[&id].players();
        for p in players {
            tell(
                zone,
                p,
                &format!(
                    "Ready check: type ?ready within {} s.",
                    ready / TICKS_PER_SECOND
                ),
            );
        }
        any = true;
    }
    if any {
        super::emit(zone, |e, z| e.match_changed(z, id));
    }
}

/// Says whether the player is ready in their match's ready check.
pub fn set_ready(zone: &mut Zone, player: PlayerId, ready: bool) -> Outcome {
    let Some(id) = match_of(zone, player) else {
        return Outcome::new(Status::NoMatch, "You aren't in a match.");
    };
    let all = {
        let Some(m) = st(zone).matches.get_mut(&id) else {
            return Outcome::new(Status::NoMatch, "You aren't in a match.");
        };
        if m.phase != Phase::ReadyCheck {
            return Outcome::new(Status::NoMatch, "Your match isn't in its ready check.");
        }
        if let Some((t, i)) = m.find(player) {
            m.teams[t].slots[i].ready = ready;
        }
        m.slots().all(|s| s.ready)
    };
    super::emit(zone, |e, z| e.match_changed(z, id));
    if all {
        let countdown = st(zone).settings.countdown;
        let now = zone.now();
        if let Some(m) = st(zone).matches.get_mut(&id) {
            m.phase = Phase::Countdown;
            m.ends = Some(after(now, countdown));
        }
        let players = st(zone).matches[&id].players();
        for p in players {
            tell(
                zone,
                p,
                &format!(
                    "Everyone is ready. The match starts in {} s.",
                    countdown / TICKS_PER_SECOND
                ),
            );
        }
        super::emit(zone, |e, z| e.match_changed(z, id));
    }
    Outcome::new(
        Status::Ok,
        if ready {
            "You're ready."
        } else {
            "You're not ready."
        },
    )
}

fn begin(zone: &mut Zone, id: MatchId) {
    let now = zone.now();
    let Some(m) = st(zone).matches.get(&id).cloned() else {
        return;
    };
    let q = st(zone).queues[m.queue].clone();
    let Some(arena) = arena_id(zone, &m.arena) else {
        end_unrated(
            zone,
            id,
            EndReason::Cancelled,
            "Match cancelled: its arena is gone.",
        );
        return;
    };
    if let Some(mm) = st(zone).matches.get_mut(&id) {
        mm.phase = Phase::Playing;
        mm.started = Some(now);
        mm.ends = q.time_limit.map(|l| after(now, l));
        for t in &mut mm.teams {
            for s in &mut t.slots {
                s.since = Some(now);
            }
        }
    }
    let info = MatchInfo {
        id,
        queue: q.name.clone(),
        arena,
        time_limit: q.time_limit,
        teams: m
            .teams
            .iter()
            .map(|t| Team {
                freq: t.freq,
                players: t.slots.iter().filter_map(|s| s.pid).collect(),
            })
            .collect(),
    };
    for p in m.players() {
        tell(zone, p, "Go!");
    }
    super::emit(zone, |e, z| e.match_changed(z, id));
    if let Some(mode) = super::mode_of(zone, &q.mode) {
        mode.start(zone, &info);
    }
}

/// A match fell through before play: `bad` are held and dropped; everyone
/// else goes back to their old place in the queue.
fn fall_through(zone: &mut Zone, id: MatchId, bad: &[String], why: &str) {
    let Some(m) = st(zone).matches.remove(&id) else {
        return;
    };
    let holds = super::hold_hooks(zone);
    for name in bad {
        holds.record(zone, name, HoldKind::NotReady);
    }
    let names: Vec<(PlayerId, String)> = m
        .slots()
        .filter_map(|s| s.pid.map(|p| (p, s.name.clone())))
        .collect();
    for entry in &m.entries {
        let broken = entry.players.iter().any(|p| {
            names
                .iter()
                .find(|(q, _)| q == p)
                .is_none_or(|(_, n)| bad.contains(n))
        });
        if !broken {
            queue::requeue(zone, m.queue, entry.clone());
        }
    }
    let who = bad.join(", ");
    for (p, name) in &names {
        if m.slots().any(|s| s.pid == Some(*p) && s.arrived) {
            spec(zone, *p);
        }
        let text = if bad.contains(name) {
            format!("Match {id} cancelled: you {why}.")
        } else {
            format!("Match {id} cancelled: {who} {why}. You're back in the queue.")
        };
        tell(zone, *p, &text);
    }
    let end = MatchEnd {
        id,
        players: names.iter().map(|(p, _)| *p).collect(),
        winner: None,
        reason: EndReason::Cancelled,
        changes: Vec::new(),
    };
    super::emit(zone, |e, z| e.match_ended(z, &end));
    super::emit(zone, |e, z| e.queues_changed(z));
}

fn lag_out(zone: &mut Zone, id: MatchId, t: usize, i: usize, gone: bool) {
    let now = zone.now();
    let ret = st(zone).settings.ret;
    let (name, players) = {
        let Some(m) = st(zone).matches.get_mut(&id) else {
            return;
        };
        let s = &mut m.teams[t].slots[i];
        if s.sub_wanted {
            return;
        }
        if s.lagged_until.is_some() {
            // already lagged out (in spectator, say), and now gone as well
            if gone {
                s.pid = None;
            }
            return;
        }
        if let Some(since) = s.since.take() {
            s.played += now.0.saturating_sub(since.0);
        }
        s.lagged_until = Some(after(now, ret));
        s.lagouts = s.lagouts.saturating_add(1);
        if gone {
            s.pid = None;
        }
        (s.name.clone(), m.players())
    };
    for p in players {
        tell(
            zone,
            p,
            &format!(
                "{name} lagged out. They have {} s to ?return.",
                ret / TICKS_PER_SECOND
            ),
        );
    }
    super::emit(zone, |e, z| e.match_changed(z, id));
}

/// Opens slot `(t, i)` for a substitute. A player who left for good
/// (`hold`) is held.
fn open_slot(zone: &mut Zone, id: MatchId, t: usize, i: usize, hold: bool) {
    let now = zone.now();
    let Some(m) = st(zone).matches.get(&id).cloned() else {
        return;
    };
    let q = st(zone).queues[m.queue].clone();
    let s = &m.teams[t].slots[i];
    let mut played = s.played;
    if let Some(since) = s.since {
        played += now.0.saturating_sub(since.0);
    }
    let name = s.name.clone();
    let freq = m.teams[t].freq;
    if hold {
        let decided = match super::mode_of(zone, &q.mode) {
            Some(mode) => mode.decided(zone, id),
            None => false,
        };
        super::hold_hooks(zone).record(zone, &name, HoldKind::Left { decided });
    }
    if let Some(mm) = st(zone).matches.get_mut(&id) {
        mm.former.push((
            freq,
            Played {
                name: name.clone(),
                ticks: played,
            },
        ));
        let s = &mut mm.teams[t].slots[i];
        s.name.clear();
        s.pid = None;
        s.lagged_until = None;
        s.sub_wanted = true;
        s.ready = false;
        s.since = None;
        s.played = 0;
        s.rating = None;
    }
    let to: Vec<PlayerId> = arena_id(zone, &m.arena)
        .map(|a| zone.players.in_arena(a).map(|p| p.id).collect())
        .unwrap_or_default();
    for p in to {
        tell(
            zone,
            p,
            &format!(
                "{name}'s slot on freq {freq} in {} match {id} is open: type ?sub to take it.",
                q.name
            ),
        );
    }
    super::emit(zone, |e, z| e.match_changed(z, id));
    super::emit(zone, |e, z| e.sub_wanted(z, id, freq));
}

/// A lagged-out player comes back to their slot.
pub fn ret(zone: &mut Zone, player: PlayerId) -> Outcome {
    let name = name_of(zone, player);
    let found = st(zone).matches.values().find_map(|m| {
        m.teams.iter().enumerate().find_map(|(t, team)| {
            team.slots
                .iter()
                .position(|s| s.lagged_until.is_some() && s.name.eq_ignore_ascii_case(&name))
                .map(|i| (m.id, t, i, m.arena.clone(), team.freq, team.slots[i].ship))
        })
    });
    let Some((id, t, i, arena, freq, ship)) = found else {
        return Outcome::new(Status::NoMatch, "You have no match to return to.");
    };
    if !in_arena(zone, player, &arena) {
        return Outcome::new(
            Status::Refused,
            format!("Go to arena {arena} first (?go {arena})."),
        );
    }
    let now = zone.now();
    let mode = {
        let s = st(zone);
        let Some(m) = s.matches.get_mut(&id) else {
            return Outcome::new(Status::NoMatch, "You have no match to return to.");
        };
        let slot = &mut m.teams[t].slots[i];
        slot.pid = Some(player);
        slot.lagged_until = None;
        slot.since = Some(now);
        let q = m.queue;
        s.queues[q].mode.clone()
    };
    queue::drop_entries(zone, &[player]);
    set_ship_and_freq(zone, player, ship, freq);
    super::emit(zone, |e, z| e.match_changed(z, id));
    if let Some(mode) = super::mode_of(zone, &mode) {
        mode.returned(zone, id, player);
    }
    Outcome::new(Status::Ok, "Welcome back.")
}

/// Gives up the player's own slot to a substitute, with no hold.
pub fn request_sub(zone: &mut Zone, player: PlayerId) -> Outcome {
    let Some(id) = match_of(zone, player) else {
        return Outcome::new(Status::NoMatch, "You aren't in a match.");
    };
    let Some((t, i, phase)) = st(zone)
        .matches
        .get(&id)
        .and_then(|m| m.find(player).map(|(t, i)| (t, i, m.phase)))
    else {
        return Outcome::new(Status::NoMatch, "You aren't in a match.");
    };
    if phase != Phase::Playing {
        return Outcome::new(Status::Refused, "Your match hasn't started.");
    }
    open_slot(zone, id, t, i, false);
    spec(zone, player);
    Outcome::new(Status::Ok, "Your slot is open for a substitute.")
}

/// Takes an open slot in a match being played in the player's arena.
pub fn sub(zone: &mut Zone, player: PlayerId, only: Option<MatchId>) -> Outcome {
    if match_of(zone, player).is_some() {
        return Outcome::new(Status::Already, "You're already in a match.");
    }
    let open = st(zone).matches.values().find_map(|m| {
        if m.phase != Phase::Playing || only.is_some_and(|o| o != m.id) {
            return None;
        }
        m.teams.iter().enumerate().find_map(|(t, team)| {
            team.slots
                .iter()
                .position(|s| s.sub_wanted)
                .map(|i| (m.id, t, i, m.arena.clone(), team.freq, m.queue))
        })
    });
    let Some((id, t, i, arena, freq, qi)) = open else {
        return Outcome::new(Status::NoSlot, "No open slot to take.");
    };
    if !in_arena(zone, player, &arena) {
        return Outcome::new(
            Status::NoSlot,
            format!("The open slot is in arena {arena} (?go {arena})."),
        );
    }
    let (rating_group, mode) = {
        let q = &st(zone).queues[qi];
        (q.rating_group.clone(), q.mode.clone())
    };
    let name = name_of(zone, player);
    let rating = super::ratings(zone).rating(zone, &name, &rating_group);
    let ship = zone
        .players
        .get(player)
        .map(|x| x.ship)
        .filter(|s| !s.is_spec())
        .unwrap_or(Ship(0));
    let now = zone.now();
    let replaced = {
        let Some(m) = st(zone).matches.get_mut(&id) else {
            return Outcome::new(Status::NoSlot, "No open slot to take.");
        };
        let replaced = m
            .former
            .iter()
            .rev()
            .find(|(f, _)| *f == freq)
            .map(|(_, p)| p.name.clone())
            .unwrap_or_default();
        let s = &mut m.teams[t].slots[i];
        s.name = name.clone();
        s.pid = Some(player);
        s.sub_wanted = false;
        s.arrived = true;
        s.ready = true;
        s.ship = ship;
        s.since = Some(now);
        s.rating = rating;
        replaced
    };
    queue::drop_entries(zone, &[player]);
    set_ship_and_freq(zone, player, ship, freq);
    let players = st(zone).matches[&id].players();
    for p in players.into_iter().filter(|&p| p != player) {
        tell(zone, p, &format!("{name} subbed in on freq {freq}."));
    }
    super::emit(zone, |e, z| e.match_changed(z, id));
    super::emit(zone, |e, z| e.queues_changed(z));
    if let Some(mode) = super::mode_of(zone, &mode) {
        mode.subbed(zone, id, freq, &replaced, player);
    }
    Outcome::new(
        Status::Ok,
        format!("You took the open slot on freq {freq}."),
    )
}

/// Sets a team's score, as the match's mode counts it.
pub fn set_score(zone: &mut Zone, id: MatchId, freq: u16, score: u16) {
    let changed = st(zone).matches.get_mut(&id).is_some_and(|m| {
        m.teams
            .iter_mut()
            .find(|t| t.freq == freq)
            .is_some_and(|t| {
                let c = t.score != score;
                t.score = score;
                c
            })
    });
    if changed {
        super::emit(zone, |e, z| e.match_changed(z, id));
    }
}

/// Sets a player's lives left; `None` for no limit.
pub fn set_lives(zone: &mut Zone, id: MatchId, player: PlayerId, lives: Option<u8>) {
    let changed = st(zone).matches.get_mut(&id).is_some_and(|m| {
        m.find(player).is_some_and(|(t, i)| {
            let s = &mut m.teams[t].slots[i];
            let c = s.lives != lives;
            s.lives = lives;
            c
        })
    });
    if changed {
        super::emit(zone, |e, z| e.match_changed(z, id));
    }
}

/// Ends a match being played with its mode's result; ratings are updated.
/// `winner` is the winning frequency, `None` for a draw. Returns false if
/// there is no such match in play.
pub fn finish(zone: &mut Zone, id: MatchId, winner: Option<u16>, reason: EndReason) -> bool {
    let playing = st(zone)
        .matches
        .get(&id)
        .is_some_and(|m| m.phase == Phase::Playing);
    if !playing {
        return false;
    }
    let text = match winner {
        Some(f) => format!("Match {id} over: freq {f} won."),
        None => format!("Match {id} over: a draw."),
    };
    close(zone, id, winner, reason, true, &text);
    true
}

/// Ends a match without a rated result (the time limit with no result from
/// its mode, staff, or a mode that went away).
pub(crate) fn end_unrated(zone: &mut Zone, id: MatchId, reason: EndReason, text: &str) {
    close(zone, id, None, reason, false, text);
}

fn close(
    zone: &mut Zone,
    id: MatchId,
    winner: Option<u16>,
    reason: EndReason,
    rated: bool,
    text: &str,
) {
    let now = zone.now();
    let Some(m) = st(zone).matches.remove(&id) else {
        return;
    };
    let q = st(zone).queues[m.queue].clone();
    let mut teams: Vec<(u16, Vec<Played>)> = m
        .teams
        .iter()
        .map(|t| {
            let mut v: Vec<Played> = t
                .slots
                .iter()
                .filter(|s| !s.name.is_empty())
                .map(|s| Played {
                    name: s.name.clone(),
                    ticks: s.played + s.since.map_or(0, |since| now.0.saturating_sub(since.0)),
                })
                .collect();
            v.extend(
                m.former
                    .iter()
                    .filter(|(f, _)| *f == t.freq)
                    .map(|(_, p)| p.clone()),
            );
            (t.freq, v)
        })
        .collect();
    teams.retain(|(_, v)| !v.is_empty() || rated);
    let result = MatchResult {
        id,
        queue: q.name.clone(),
        rating_group: q.rating_group.clone(),
        teams,
        winner,
        reason,
        rated: rated && m.phase == Phase::Playing,
        ticks: m.started.map_or(0, |s| now.0.saturating_sub(s.0)),
    };
    let changes = super::ratings(zone).record(zone, &result);
    let players = m.players();
    for &p in &players {
        tell(zone, p, text);
    }
    let end = MatchEnd {
        id,
        players,
        winner,
        reason,
        changes,
    };
    super::emit(zone, |e, z| e.match_ended(z, &end));
    if m.phase == Phase::Playing
        && let Some(mode) = super::mode_of(zone, &q.mode)
    {
        mode.ended(zone, id);
    }
    super::emit(zone, |e, z| e.queues_changed(z));
}

/// Ends every match a mode that went away was playing.
pub(crate) fn cancel_mode(zone: &mut Zone, mode: &str) {
    let ids: Vec<MatchId> = {
        let s = st(zone);
        s.matches
            .values()
            .filter(|m| s.queues[m.queue].mode == mode)
            .map(|m| m.id)
            .collect()
    };
    for id in ids {
        end_unrated(
            zone,
            id,
            EndReason::Cancelled,
            &format!("Match {id} cancelled: its game mode stopped."),
        );
    }
}

/// Staff: cancels a match.
pub fn cancel(zone: &mut Zone, id: MatchId) -> bool {
    if !st(zone).matches.contains_key(&id) {
        return false;
    }
    end_unrated(
        zone,
        id,
        EndReason::Cancelled,
        &format!("Match {id} was cancelled by staff."),
    );
    true
}

/// Once a second: makes matches, moves phases on, ends lag-outs and time
/// limits, and ticks the modes.
fn second(zone: &mut Zone) -> bool {
    queue::run_matching(zone);
    super::group::expire(zone);
    let now = zone.now();
    let ids: Vec<MatchId> = st(zone).matches.keys().copied().collect();
    for id in ids {
        arrivals(zone, id);
        let Some(m) = st(zone).matches.get(&id).cloned() else {
            continue;
        };
        let due = m.ends.is_some_and(|e| now >= e);
        match m.phase {
            Phase::Arriving if due => {
                let bad: Vec<String> = m
                    .slots()
                    .filter(|s| !s.arrived)
                    .map(|s| s.name.clone())
                    .collect();
                fall_through(zone, id, &bad, "didn't arrive in time");
            }
            Phase::ReadyCheck if due => {
                let bad: Vec<String> = m
                    .slots()
                    .filter(|s| !s.ready)
                    .map(|s| s.name.clone())
                    .collect();
                fall_through(zone, id, &bad, "didn't ready in time");
            }
            Phase::Countdown if due => begin(zone, id),
            Phase::Playing => {
                for (t, team) in m.teams.iter().enumerate() {
                    for (i, s) in team.slots.iter().enumerate() {
                        if s.lagged_until.is_some_and(|u| now >= u) {
                            open_slot(zone, id, t, i, true);
                        }
                    }
                }
                if due {
                    end_unrated(
                        zone,
                        id,
                        EndReason::TimeLimit,
                        &format!("Match {id} over: the time limit ran out. Not rated."),
                    );
                    continue;
                }
                let mode = st(zone).queues[m.queue].mode.clone();
                if let Some(mode) = super::mode_of(zone, &mode) {
                    mode.tick(zone, id);
                }
            }
            _ => {}
        }
    }
    true
}

/// How a player left their place in a match.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gone {
    /// To spectator, or another frequency, staying in the arena.
    Ship,
    /// Out of the arena.
    Arena,
    /// Out of the zone.
    Zone,
}

/// A player left their place in a match.
fn on_gone(zone: &mut Zone, player: PlayerId, how: Gone) {
    let Some(id) = match_of(zone, player) else {
        return;
    };
    let Some((t, i, phase, name)) = st(zone).matches.get(&id).and_then(|m| {
        m.find(player)
            .map(|(t, i)| (t, i, m.phase, m.teams[t].slots[i].name.clone()))
    }) else {
        return;
    };
    match (phase, how) {
        (Phase::Playing, _) => lag_out(zone, id, t, i, how != Gone::Ship),
        (Phase::Arriving, Gone::Zone) => fall_through(zone, id, &[name], "left the zone"),
        // on the way to the match's arena: they are placed when they get there
        (Phase::Arriving, Gone::Arena) => {
            if let Some(m) = st(zone).matches.get_mut(&id) {
                m.teams[t].slots[i].arrived = false;
            }
        }
        (Phase::Arriving, Gone::Ship) => {}
        _ => fall_through(zone, id, &[name], "left before the start"),
    }
}

fn on_ship(zone: &mut Zone, ev: &ShipFreqChange) {
    let Some(id) = match_of(zone, ev.player) else {
        return;
    };
    let Some((freq, arrived, phase)) = st(zone).matches.get(&id).and_then(|m| {
        m.find(ev.player)
            .map(|(t, i)| (m.teams[t].freq, m.teams[t].slots[i].arrived, m.phase))
    }) else {
        return;
    };
    if !arrived {
        return;
    }
    if ev.ship.is_spec() || ev.freq != freq {
        on_gone(zone, ev.player, Gone::Ship);
    } else if phase == Phase::Playing
        && let Some(m) = st(zone).matches.get_mut(&id)
        && let Some((t, i)) = m.find(ev.player)
    {
        m.teams[t].slots[i].ship = ev.ship;
    }
}

pub(crate) fn install(zone: &mut Zone, me: Owner) {
    zone.on::<PlayerAction>(me, Scope::Global, |z, ev| match ev.action {
        Action::EnterArena => {
            let ids: Vec<MatchId> = st(z).matches.keys().copied().collect();
            for id in ids {
                arrivals(z, id);
            }
        }
        Action::LeaveArena => on_gone(z, ev.player, Gone::Arena),
        Action::Disconnect => {
            on_gone(z, ev.player, Gone::Zone);
            if queue::drop_entries(z, &[ev.player]) {
                super::emit(z, |e, zz| e.queues_changed(zz));
            }
            super::group::forget(z, ev.player);
        }
        _ => {}
    });
    zone.on::<ShipFreqChange>(me, Scope::Global, on_ship);
    zone.set_timer(me, TICKS_PER_SECOND, TICKS_PER_SECOND, second);
}

/// One slot of a match, as `MATCH_STATE` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotView {
    /// The player; empty while the slot waits for a substitute.
    pub name: String,
    /// Their ship, 0–7.
    pub ship: u8,
    /// Lives left; `None` for no limit.
    pub lives: Option<u8>,
    /// Said they are ready.
    pub ready: bool,
    /// Left the match and may return.
    pub lagged_out: bool,
    /// Open for a substitute.
    pub sub_wanted: bool,
    /// Times they lagged out of this match.
    pub lagouts: u8,
    /// Their rating.
    pub rating: Option<u16>,
}

/// One team of a match, as `MATCH_STATE` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamView {
    /// Its frequency.
    pub freq: u16,
    /// Its score.
    pub score: u16,
    /// The average rating of its players who have one.
    pub rating: Option<u16>,
    /// Its slots.
    pub slots: Vec<SlotView>,
}

/// A match, as `MATCH_STATE` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchView {
    /// The match.
    pub id: MatchId,
    /// Its queue's name, the spec's `match_type`.
    pub match_type: String,
    /// Its phase.
    pub phase: Phase,
    /// Ticks until the phase ends; `None` for no limit.
    pub ticks_left: Option<u64>,
    /// The teams.
    pub teams: Vec<TeamView>,
    /// Everyone in it now.
    pub players: Vec<PlayerId>,
}

/// A match's state.
pub fn view(zone: &mut Zone, id: MatchId) -> Option<MatchView> {
    let now = zone.now();
    let s = st(zone);
    let m = s.matches.get(&id)?;
    Some(MatchView {
        id,
        match_type: s.queues[m.queue].name.clone(),
        phase: m.phase,
        ticks_left: m.ends.map(|e| e.0.saturating_sub(now.0)),
        teams: m
            .teams
            .iter()
            .map(|t| {
                let rated: Vec<u32> = t
                    .slots
                    .iter()
                    .filter_map(|s| s.rating.map(u32::from))
                    .collect();
                TeamView {
                    freq: t.freq,
                    score: t.score,
                    rating: (!rated.is_empty())
                        .then(|| (rated.iter().sum::<u32>() / rated.len() as u32) as u16),
                    slots: t
                        .slots
                        .iter()
                        .map(|s| SlotView {
                            name: s.name.clone(),
                            ship: s.ship.0.min(7),
                            lives: s.lives,
                            ready: s.ready,
                            lagged_out: s.lagged_until.is_some(),
                            sub_wanted: s.sub_wanted,
                            lagouts: s.lagouts,
                            rating: s.rating,
                        })
                        .collect(),
                }
            })
            .collect(),
        players: m.players(),
    })
}

/// Every match now, oldest first.
pub fn matches(zone: &mut Zone) -> Vec<MatchId> {
    st(zone).matches.keys().copied().collect()
}
