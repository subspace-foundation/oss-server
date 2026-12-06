//! `hill`: a ring the teams fight over (spec page `hill`, 0.1.0 draft).
//!
//! An arena with `Hill:Radius` set has a ring at `Hill:X`, `Hill:Y`. The
//! server counts who is inside from the positions it already has: a player
//! counts while in a ship, alive, playing in the arena and within the
//! radius. A team alone in the ring takes it over `Hill:CaptureSecs`; the
//! team holding it scores a point each second it isn't contested; the first
//! to `Hill:Target` wins the round, and after `Hill:PauseSecs` a new round
//! starts with the ring free and the scores cleared.
//!
//! The game is played by everyone in the arena, whatever their client: the
//! arena is told in ordinary arena messages when the ring is taken and when
//! a round is won. Players holding the pack (`Hill:Pack`, by default
//! `foundation.hill`) are also sent `STATE`, on change at most ten times a
//! second and at least once a second, and an `EVENT` for each take, win and
//! new round, so the pack can draw the ring, the capture meter and the
//! scores. Nothing a client sends changes the game: `DATA` from a client on
//! the pack is ignored.
//!
//! ```ini
//! [Hill]
//! ; centre in tiles, radius in tiles; Radius = 0 (the default) turns the hill off
//! X = 512
//! Y = 512
//! Radius = 10
//! CaptureSecs = 5
//! Target = 120
//! PauseSecs = 6
//! Pack = foundation.hill
//! ```

use std::collections::BTreeMap;

use crate::arena::ArenaId;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::time::{TICKS_PER_SECOND, Ticks};
use crate::zone::Zone;

use super::chat::Chat;
use super::extension;
use super::game::Kill;

/// The reference pack, served when the arena doesn't set `Hill:Pack`.
pub const DEFAULT_PACK_ID: &str = "foundation.hill";
/// How often the hill is run, in ticks (ten times a second).
pub const STEP_TICKS: u64 = 10;
/// Seconds to take the ring when the arena doesn't set `Hill:CaptureSecs`.
pub const DEFAULT_CAPTURE_SECS: i32 = 5;
/// Points to win a round when the arena doesn't set `Hill:Target`.
pub const DEFAULT_TARGET: i32 = 120;
/// Seconds between rounds when the arena doesn't set `Hill:PauseSecs`.
pub const DEFAULT_PAUSE_SECS: i32 = 6;

/// The hill messages: the bytes of the spec page `hill`.
pub mod codec {
    /// "No team" in a freq field.
    pub const NONE: u16 = 0xFFFF;
    /// `STATE`'s type byte.
    pub const STATE: u8 = 0x11;
    /// `EVENT`'s type byte.
    pub const EVENT: u8 = 0x12;
    /// The most score rows a `STATE` carries.
    pub const MAX_ROWS: usize = 8;

    /// Why a payload is refused, named as the spec names it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum HillError {
        /// The payload ended before the message's last field.
        Truncated,
        /// The first byte is not a hill message type.
        UnknownMsg,
        /// A field outside its range.
        Malformed,
    }

    impl HillError {
        /// The spec's error code.
        pub fn code(self) -> &'static str {
            match self {
                HillError::Truncated => "truncated",
                HillError::UnknownMsg => "unknown_msg",
                HillError::Malformed => "malformed",
            }
        }
    }

    /// What an `EVENT` reports.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum EventKind {
        /// A team took the ring.
        Taken,
        /// A team won the round.
        Won,
        /// A new round started.
        Round,
    }

    /// The whole state of the hill.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct State {
        /// Centre, world pixels.
        pub x: u16,
        /// Centre, world pixels.
        pub y: u16,
        /// Radius, pixels.
        pub radius: u16,
        /// The freq holding the ring.
        pub owner: Option<u16>,
        /// The freq taking the ring.
        pub capturing: Option<u16>,
        /// 0–255, 255 taken.
        pub progress: u8,
        /// More than one team is in the ring.
        pub contested: bool,
        /// Between rounds.
        pub paused: bool,
        /// Score that wins a round.
        pub target: u16,
        /// `(freq, score)`, highest score first.
        pub scores: Vec<(u16, u16)>,
    }

    /// A hill message.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum HillMessage {
        /// `STATE` (0x11).
        State(State),
        /// `EVENT` (0x12); `freq` is `None` for `Round`.
        Event {
            /// What happened.
            kind: EventKind,
            /// The team it happened to.
            freq: Option<u16>,
        },
    }

    fn freq(v: u16, allow_none: bool) -> Result<Option<u16>, HillError> {
        match v {
            NONE if allow_none => Ok(None),
            0..=9999 => Ok(Some(v)),
            _ => Err(HillError::Malformed),
        }
    }

    fn u16_at(b: &[u8], at: usize) -> u16 {
        u16::from_le_bytes([b[at], b[at + 1]])
    }

    fn check_state(s: &State) -> Result<(), HillError> {
        let freq_ok = |f: Option<u16>| f.is_none_or(|f| f <= 9999);
        let mut seen = Vec::with_capacity(s.scores.len());
        for (i, &(f, score)) in s.scores.iter().enumerate() {
            if f > 9999 || seen.contains(&f) || (i > 0 && s.scores[i - 1].1 < score) {
                return Err(HillError::Malformed);
            }
            seen.push(f);
        }
        if s.x > 16383
            || s.y > 16383
            || !(1..=4096).contains(&s.radius)
            || !freq_ok(s.owner)
            || !freq_ok(s.capturing)
            || (s.capturing.is_none() && s.progress != 0)
            || s.target == 0
            || s.scores.len() > MAX_ROWS
        {
            return Err(HillError::Malformed);
        }
        Ok(())
    }

    impl HillMessage {
        /// Decodes a `DATA` payload.
        pub fn decode(b: &[u8]) -> Result<HillMessage, HillError> {
            match b.first() {
                None => Err(HillError::Truncated),
                Some(&STATE) => {
                    if b.len() < 16 {
                        return Err(HillError::Truncated);
                    }
                    let flags = b[12];
                    let count = usize::from(b[15]);
                    if flags & !3 != 0 || count > MAX_ROWS {
                        return Err(HillError::Malformed);
                    }
                    let owner = freq(u16_at(b, 7), true)?;
                    let capturing = freq(u16_at(b, 9), true)?;
                    let x = u16_at(b, 1);
                    let y = u16_at(b, 3);
                    let radius = u16_at(b, 5);
                    let target = u16_at(b, 13);
                    let progress = b[11];
                    // range checks before the rows, so a short payload with a
                    // bad header is malformed, as the reference decoder says
                    check_state(&State {
                        x,
                        y,
                        radius,
                        owner,
                        capturing,
                        progress,
                        contested: false,
                        paused: false,
                        target,
                        scores: Vec::new(),
                    })?;
                    if b.len() < 16 + 4 * count {
                        return Err(HillError::Truncated);
                    }
                    let scores: Vec<(u16, u16)> = (0..count)
                        .map(|i| (u16_at(b, 16 + 4 * i), u16_at(b, 18 + 4 * i)))
                        .collect();
                    let s = State {
                        x,
                        y,
                        radius,
                        owner,
                        capturing,
                        progress,
                        contested: flags & 1 != 0,
                        paused: flags & 2 != 0,
                        target,
                        scores,
                    };
                    check_state(&s)?;
                    Ok(HillMessage::State(s))
                }
                Some(&EVENT) => {
                    if b.len() < 4 {
                        return Err(HillError::Truncated);
                    }
                    let raw = u16_at(b, 2);
                    let (kind, freq) = match b[1] {
                        1 => (EventKind::Taken, freq(raw, false)?),
                        2 => (EventKind::Won, freq(raw, false)?),
                        3 if raw == NONE => (EventKind::Round, None),
                        _ => return Err(HillError::Malformed),
                    };
                    Ok(HillMessage::Event { kind, freq })
                }
                Some(_) => Err(HillError::UnknownMsg),
            }
        }

        /// Encodes the message, refusing anything decoding would call
        /// `malformed`.
        pub fn encode(&self) -> Result<Vec<u8>, HillError> {
            let f = |v: Option<u16>| v.unwrap_or(NONE);
            match self {
                HillMessage::State(s) => {
                    check_state(s)?;
                    let mut b = Vec::with_capacity(16 + 4 * s.scores.len());
                    b.push(STATE);
                    for v in [s.x, s.y, s.radius, f(s.owner), f(s.capturing)] {
                        b.extend_from_slice(&v.to_le_bytes());
                    }
                    b.push(s.progress);
                    b.push(u8::from(s.contested) | (u8::from(s.paused) << 1));
                    b.extend_from_slice(&s.target.to_le_bytes());
                    b.push(s.scores.len() as u8);
                    for &(fq, score) in &s.scores {
                        b.extend_from_slice(&fq.to_le_bytes());
                        b.extend_from_slice(&score.to_le_bytes());
                    }
                    Ok(b)
                }
                HillMessage::Event { kind, freq } => {
                    let (k, ok) = match kind {
                        EventKind::Taken => (1, freq.is_some_and(|f| f <= 9999)),
                        EventKind::Won => (2, freq.is_some_and(|f| f <= 9999)),
                        EventKind::Round => (3, freq.is_none()),
                    };
                    if !ok {
                        return Err(HillError::Malformed);
                    }
                    let mut b = vec![EVENT, k];
                    b.extend_from_slice(&f(*freq).to_le_bytes());
                    Ok(b)
                }
            }
        }
    }
}

use codec::{EventKind, HillMessage, State};

/// An arena's hill settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Centre, world pixels.
    pub x: u16,
    /// Centre, world pixels.
    pub y: u16,
    /// Radius, pixels.
    pub radius: u16,
    /// Ticks for a team alone in the ring to take it.
    pub capture_ticks: u64,
    /// Score that wins a round.
    pub target: u16,
    /// Ticks between a win and the next round.
    pub pause_ticks: u64,
    /// The pack sent `STATE` and `EVENT`.
    pub pack: String,
}

/// Reads `[Hill]`; `None` when the arena has no hill.
pub fn settings(zone: &Zone, arena: ArenaId) -> Option<Settings> {
    let a = zone.arenas.get(arena)?;
    let tiles = |key, default| a.cfg.get_int("Hill", key, default).clamp(0, 1023) as u16;
    let radius = tiles("Radius", 0).min(256);
    if radius == 0 {
        return None;
    }
    let pack = a
        .cfg
        .get("Hill", "Pack")
        .map(str::trim)
        .filter(|p| extension::valid_pack_id(p))
        .unwrap_or(DEFAULT_PACK_ID)
        .to_owned();
    let secs = |key, default: i32| a.cfg.get_int("Hill", key, default).clamp(0, 3600) as u64;
    Some(Settings {
        x: tiles("X", 512) * 16 + 8,
        y: tiles("Y", 512) * 16 + 8,
        radius: radius * 16,
        capture_ticks: secs("CaptureSecs", DEFAULT_CAPTURE_SECS).max(1) * TICKS_PER_SECOND,
        target: a
            .cfg
            .get_int("Hill", "Target", DEFAULT_TARGET)
            .clamp(1, 65535) as u16,
        pause_ticks: secs("PauseSecs", DEFAULT_PAUSE_SECS) * TICKS_PER_SECOND,
        pack,
    })
}

/// The game itself, apart from the zone: what [`Game::step`] is given is who
/// is in the ring, so the rules can be tested on their own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Game {
    /// The freq holding the ring.
    pub owner: Option<u16>,
    /// The freq taking the ring.
    pub capturing: Option<u16>,
    /// Ticks of capture so far, 0 to the capture time.
    pub progress: u64,
    /// More than one freq counted at the last step.
    pub contested: bool,
    /// Ticks left in the pause between rounds; 0 while playing.
    pub pause_left: u64,
    /// Points by freq.
    pub scores: BTreeMap<u16, u16>,
    /// Ticks the owner has held uncontested toward its next point.
    held: u64,
}

impl Game {
    /// Runs `dt` ticks with the freqs in `inside` counting (one entry per
    /// freq is enough; repeats are ignored). Returns what happened.
    pub fn step(&mut self, s: &Settings, inside: &[u16], dt: u64) -> Vec<(EventKind, Option<u16>)> {
        let mut events = Vec::new();
        if self.pause_left > 0 {
            self.pause_left = self.pause_left.saturating_sub(dt);
            if self.pause_left == 0 {
                *self = Game::default();
                events.push((EventKind::Round, None));
            }
            return events;
        }
        let mut teams: Vec<u16> = inside.to_vec();
        teams.sort_unstable();
        teams.dedup();
        self.contested = teams.len() > 1;
        if self.contested {
            return events;
        }
        match teams.first().copied() {
            None => self.fall(dt / 2),
            Some(t) if Some(t) == self.owner => self.fall(dt),
            Some(t) => match self.capturing {
                Some(c) if c != t => self.fall(dt),
                _ => {
                    self.capturing = Some(t);
                    self.progress += dt;
                    if self.progress >= s.capture_ticks {
                        self.owner = Some(t);
                        self.capturing = None;
                        self.progress = 0;
                        self.held = 0;
                        events.push((EventKind::Taken, Some(t)));
                        // the first point comes a full second after the take
                        return events;
                    }
                }
            },
        }
        if let Some(owner) = self.owner {
            self.held += dt;
            while self.held >= TICKS_PER_SECOND {
                self.held -= TICKS_PER_SECOND;
                let score = self.scores.entry(owner).or_insert(0);
                *score = score.saturating_add(1);
                if *score >= s.target {
                    events.push((EventKind::Won, Some(owner)));
                    self.pause_left = s.pause_ticks.max(1);
                    self.capturing = None;
                    self.progress = 0;
                    break;
                }
            }
        }
        events
    }

    fn fall(&mut self, by: u64) {
        self.progress = self.progress.saturating_sub(by);
        if self.progress == 0 {
            self.capturing = None;
        }
    }

    /// The `STATE` for this game.
    pub fn state(&self, s: &Settings) -> State {
        let mut scores: Vec<(u16, u16)> = self.scores.iter().map(|(&f, &v)| (f, v)).collect();
        scores.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        scores.truncate(codec::MAX_ROWS);
        let progress = match self.capturing {
            Some(_) => (self.progress * 255 / s.capture_ticks.max(1)).min(254) as u8,
            None => 0,
        };
        State {
            x: s.x,
            y: s.y,
            radius: s.radius,
            owner: self.owner,
            capturing: self.capturing,
            progress,
            contested: self.contested,
            paused: self.pause_left > 0,
            target: s.target,
            scores,
        }
    }
}

/// An arena's hill: the game, and what was last sent.
#[derive(Debug, Default)]
struct ArenaHill {
    game: Game,
    last: Vec<u8>,
    last_sent: Option<Ticks>,
}

/// Until when a player who died doesn't count.
#[derive(Debug, Clone, Copy)]
struct DeadUntil(Ticks);

/// The freqs of the players inside the ring.
fn inside(zone: &Zone, arena: ArenaId, s: &Settings) -> Vec<u16> {
    let now = zone.now();
    let r2 = i64::from(s.radius) * i64::from(s.radius);
    zone.players
        .in_arena(arena)
        .filter(|p| p.is_playing_in(arena) && !p.ship.is_spec() && p.freq <= 9999)
        .filter(|p| p.ext.get::<DeadUntil>().is_none_or(|d| now.0 >= d.0.0))
        .filter(|p| {
            let dx = i64::from(p.pos.x) - i64::from(s.x);
            let dy = i64::from(p.pos.y) - i64::from(s.y);
            dx * dx + dy * dy <= r2
        })
        .map(|p| p.freq)
        .collect()
}

fn say(zone: &mut Zone, arena: ArenaId, text: &str) {
    if let Some(c) = zone.iface::<dyn Chat>() {
        c.send_arena_message(zone, arena, text);
    }
}

fn send_all(zone: &mut Zone, arena: ArenaId, pack: &str, payload: &[u8]) {
    let to: Vec<PlayerId> = zone.players.in_arena(arena).map(|p| p.id).collect();
    for p in to {
        if extension::has_pack(zone, p, pack) {
            extension::send_data(zone, p, pack, payload);
        }
    }
}

fn run_arena(zone: &mut Zone, arena: ArenaId) {
    let Some(s) = settings(zone, arena) else {
        if let Some(a) = zone.arenas.get_mut(arena) {
            a.ext.remove::<ArenaHill>();
        }
        return;
    };
    let counted = inside(zone, arena, &s);
    let now = zone.now();
    let Some(a) = zone.arenas.get_mut(arena) else {
        return;
    };
    let hill = a.ext.get_or_default::<ArenaHill>();
    let events = hill.game.step(&s, &counted, STEP_TICKS);
    let state = HillMessage::State(hill.game.state(&s)).encode();
    let Ok(state) = state else {
        tracing::warn!(target: "hill", arena = arena.0, "state would not encode");
        return;
    };
    let due = hill
        .last_sent
        .is_none_or(|t| now.since(t) >= TICKS_PER_SECOND);
    let send_state = due || state != hill.last;
    if send_state {
        hill.last = state.clone();
        hill.last_sent = Some(now);
    }
    for (kind, freq) in events {
        let text = match (kind, freq) {
            (EventKind::Taken, Some(f)) => format!("Hill: freq {f} took the ring."),
            (EventKind::Won, Some(f)) => format!("Hill: freq {f} wins the round!"),
            _ => "Hill: a new round begins.".to_owned(),
        };
        say(zone, arena, &text);
        if let Ok(ev) = (HillMessage::Event { kind, freq }).encode() {
            send_all(zone, arena, &s.pack, &ev);
        }
    }
    if send_state {
        send_all(zone, arena, &s.pack, &state);
    }
}

fn step(zone: &mut Zone) -> bool {
    for arena in zone.arenas.ids() {
        run_arena(zone, arena);
    }
    true
}

fn on_kill(zone: &mut Zone, ev: &Kill) {
    let delay = zone.arenas.get(ev.arena).map_or(100, |a| {
        a.cfg.get_int("Kill", "EnterDelay", 100).max(0) as u64
    });
    let until = Ticks(zone.now().0 + delay);
    if let Some(p) = zone.players.get_mut(ev.killed) {
        p.ext.insert(DeadUntil(until));
    }
}

/// The `hill` module. Needs `extension` loaded to reach the pack; without it
/// the game still runs and is announced in arena messages.
pub struct HillModule;

impl Module for HillModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.on::<Kill>(me, Scope::Global, on_kill);
        zone.set_timer(me, STEP_TICKS, STEP_TICKS, step);
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        for id in zone.arenas.ids() {
            if let Some(a) = zone.arenas.get_mut(id) {
                a.ext.remove::<ArenaHill>();
            }
        }
        for id in zone.players.ids() {
            if let Some(p) = zone.players.get_mut(id) {
                p.ext.remove::<DeadUntil>();
            }
        }
    }
}
