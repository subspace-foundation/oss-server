//! Encoding of the [game HUD](https://github.com/subspace-foundation/subspace-extensions/blob/main/spec/game-hud.md)
//! messages a module's `hud.*` calls produce. The values are already
//! checked; these only lay out the bytes.

/// `HUD_STATE`.
pub const HUD_STATE: u8 = 0x01;
/// `HUD_BANNER`.
pub const HUD_BANNER: u8 = 0x02;
/// `HUD_POINT`.
pub const HUD_POINT: u8 = 0x03;
/// `HUD_MARKER` (0.2.0).
pub const HUD_MARKER: u8 = 0x04;
/// `HUD_TRACK` (0.2.0).
pub const HUD_TRACK: u8 = 0x05;
/// The most markers, ids 0–15.
pub const MAX_MARKERS: u8 = 16;
/// The most stops on a track.
pub const MAX_STOPS: usize = 16;
/// "No team" in a freq field.
pub const NO_FREQ: u16 = 0xFFFF;

/// The longest objective and banner text.
pub const MAX_TEXT: usize = 64;
/// The most score rows.
pub const MAX_ROWS: usize = 8;

/// The game's phase.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    /// No game.
    #[default]
    None = 0,
    /// Warm-up.
    Warmup = 1,
    /// Playing.
    Playing = 2,
    /// Over.
    Over = 3,
}

impl Phase {
    /// The phase named `s` in Lua.
    pub fn parse(s: &[u8]) -> Option<Self> {
        Some(match s {
            b"none" => Self::None,
            b"warmup" => Self::Warmup,
            b"playing" => Self::Playing,
            b"over" => Self::Over,
            _ => return None,
        })
    }
}

/// A clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clock {
    /// Milliseconds on it.
    pub ms: u32,
    /// It moves.
    pub running: bool,
    /// It counts up.
    pub up: bool,
}

/// The whole HUD state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// Phase.
    pub phase: Phase,
    /// Round number.
    pub round: u16,
    /// The clock, if one is shown.
    pub clock: Option<Clock>,
    /// One line on what to do (at most 64 bytes).
    pub objective: Vec<u8>,
    /// `(freq, score)` rows, at most 8, freqs distinct.
    pub scores: Vec<(u16, i32)>,
}

impl State {
    /// The `HUD_STATE` payload, rows in the page's order (highest score
    /// first, then lowest freq).
    pub fn encode(&self) -> Vec<u8> {
        let mut rows = self.scores.clone();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let mut b = vec![HUD_STATE, self.phase as u8];
        b.extend_from_slice(&self.round.to_le_bytes());
        let (ms, flags) = match self.clock {
            None => (0, 0),
            Some(c) => (c.ms, 1 | u8::from(c.running) << 1 | u8::from(c.up) << 2),
        };
        b.extend_from_slice(&ms.to_le_bytes());
        b.push(flags);
        b.push(self.objective.len() as u8);
        b.extend_from_slice(&self.objective);
        b.push(rows.len() as u8);
        for (freq, score) in rows {
            b.extend_from_slice(&freq.to_le_bytes());
            b.extend_from_slice(&score.to_le_bytes());
        }
        b
    }
}

/// A banner's style.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Style {
    /// Information.
    #[default]
    Info = 0,
    /// A win.
    Win = 1,
    /// A warning.
    Alert = 2,
}

impl Style {
    /// The style named `s` in Lua.
    pub fn parse(s: &[u8]) -> Option<Self> {
        Some(match s {
            b"info" => Self::Info,
            b"win" => Self::Win,
            b"alert" => Self::Alert,
            _ => return None,
        })
    }
}

/// The `HUD_BANNER` payload. `text` is 1–64 bytes, `ms` 100–60000.
pub fn banner(style: Style, freq: Option<u16>, ms: u16, text: &[u8]) -> Vec<u8> {
    let mut b = vec![HUD_BANNER, style as u8];
    b.extend_from_slice(&freq.unwrap_or(NO_FREQ).to_le_bytes());
    b.extend_from_slice(&ms.to_le_bytes());
    b.push(text.len() as u8);
    b.extend_from_slice(text);
    b
}

/// The `HUD_POINT` payload.
pub fn point(freq: u16, delta: i16, pid: Option<u16>) -> Vec<u8> {
    let mut b = vec![HUD_POINT];
    b.extend_from_slice(&freq.to_le_bytes());
    b.extend_from_slice(&delta.to_le_bytes());
    b.extend_from_slice(&pid.unwrap_or(NO_FREQ).to_le_bytes());
    b
}

/// A marker's kind (0 is a removal).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkerKind {
    /// An object, such as a cart.
    Object = 1,
    /// A zone, such as a hill.
    Zone = 2,
    /// A place to go.
    Waypoint = 3,
}

impl MarkerKind {
    /// From its name.
    pub fn parse(s: &[u8]) -> Option<Self> {
        Some(match s {
            b"object" => Self::Object,
            b"zone" => Self::Zone,
            b"waypoint" => Self::Waypoint,
            _ => return None,
        })
    }
}

/// A marker's or the track's state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Motion {
    /// Still.
    #[default]
    Idle = 0,
    /// Moving.
    Moving = 1,
    /// Contested.
    Contested = 2,
    /// Going back.
    Returning = 3,
}

impl Motion {
    /// From its name.
    pub fn parse(s: &[u8]) -> Option<Self> {
        Some(match s {
            b"idle" => Self::Idle,
            b"moving" => Self::Moving,
            b"contested" => Self::Contested,
            b"returning" => Self::Returning,
            _ => return None,
        })
    }
}

/// A marker on the map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Marker {
    /// Its kind.
    pub kind: MarkerKind,
    /// Its team.
    pub freq: Option<u16>,
    /// World pixels.
    pub x: u16,
    /// World pixels.
    pub y: u16,
    /// Its state.
    pub state: Motion,
    /// Pixels, 0 for none.
    pub radius: u16,
}

/// The `HUD_MARKER` payload: marker `id` set, or removed (`None`).
pub fn marker(id: u8, m: Option<&Marker>) -> Vec<u8> {
    let mut b = vec![HUD_MARKER, id];
    match m {
        None => {
            b.push(0);
            b.extend_from_slice(&NO_FREQ.to_le_bytes());
            b.extend_from_slice(&[0; 7]);
        }
        Some(m) => {
            b.push(m.kind as u8);
            b.extend_from_slice(&m.freq.unwrap_or(NO_FREQ).to_le_bytes());
            b.extend_from_slice(&m.x.to_le_bytes());
            b.extend_from_slice(&m.y.to_le_bytes());
            b.push(m.state as u8);
            b.extend_from_slice(&m.radius.to_le_bytes());
        }
    }
    b
}

/// Progress along the arena's track.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Track {
    /// 0–65535.
    pub progress: u16,
    /// The team advancing.
    pub freq: Option<u16>,
    /// Its state.
    pub state: Motion,
    /// Players moving it.
    pub pushers: u8,
    /// Stops reached.
    pub reached: u8,
    /// Stop positions, increasing.
    pub stops: Vec<u16>,
}

/// The `HUD_TRACK` payload: the track set, or removed (`None`).
pub fn track(t: Option<&Track>) -> Vec<u8> {
    let mut b = vec![HUD_TRACK];
    match t {
        None => {
            b.extend_from_slice(&0u16.to_le_bytes());
            b.extend_from_slice(&NO_FREQ.to_le_bytes());
            b.extend_from_slice(&[255, 0, 0, 0]);
        }
        Some(t) => {
            b.extend_from_slice(&t.progress.to_le_bytes());
            b.extend_from_slice(&t.freq.unwrap_or(NO_FREQ).to_le_bytes());
            b.extend_from_slice(&[t.state as u8, t.pushers, t.reached, t.stops.len() as u8]);
            for s in &t.stops {
                b.extend_from_slice(&s.to_le_bytes());
            }
        }
    }
    b
}

/// `value × 65535` rounded to the nearest integer, halves up (`value` 0–1).
pub fn fraction(value: f64) -> u16 {
    (value * 65535.0 + 0.5).floor() as u16
}

/// `secs × 1000` rounded to the nearest integer, halves up.
pub fn millis(secs: f64) -> u64 {
    (secs * 1000.0 + 0.5).floor() as u64
}

/// Why a payload isn't a game HUD message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudError {
    /// The payload ended before the message's last field.
    Truncated,
    /// The first byte is not a message type of the page.
    UnknownMsg,
    /// A field outside its range or a broken rule.
    Malformed,
}

impl HudError {
    /// The spec's name for it.
    pub fn code(self) -> &'static str {
        match self {
            Self::Truncated => "truncated",
            Self::UnknownMsg => "unknown_msg",
            Self::Malformed => "malformed",
        }
    }
}

/// A game HUD message, as decoded: score rows in the order they came.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    /// `HUD_STATE`.
    State(State),
    /// `HUD_BANNER`.
    Banner {
        /// Style.
        style: Style,
        /// The team it is about.
        freq: Option<u16>,
        /// How long to show it.
        ms: u16,
        /// The line.
        text: Vec<u8>,
    },
    /// `HUD_POINT`.
    Point {
        /// The team.
        freq: u16,
        /// Points gained or lost.
        delta: i16,
        /// The scorer.
        pid: Option<u16>,
    },
    /// `HUD_MARKER`: marker `id` set, or removed (`None`).
    Marker {
        /// 0–15.
        id: u8,
        /// The marker.
        marker: Option<Marker>,
    },
    /// `HUD_TRACK`: the track set, or removed (`None`).
    Track(Option<Track>),
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], HudError> {
        if self.0.len() < n {
            return Err(HudError::Truncated);
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, HudError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, HudError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, HudError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
}

fn team(freq: u16) -> Result<Option<u16>, HudError> {
    match freq {
        NO_FREQ => Ok(None),
        0..=9999 => Ok(Some(freq)),
        _ => Err(HudError::Malformed),
    }
}

fn text(b: &[u8]) -> Result<Vec<u8>, HudError> {
    std::str::from_utf8(b).map_err(|_| HudError::Malformed)?;
    Ok(b.to_vec())
}

/// Rows in the page's order: highest score first, equal scores by freq,
/// freqs 0–9999 and distinct.
fn rows_ok(rows: &[(u16, i32)]) -> bool {
    rows.iter().all(|r| r.0 <= 9999)
        && rows
            .windows(2)
            .all(|w| w[0].1 > w[1].1 || (w[0].1 == w[1].1 && w[0].0 < w[1].0))
        && {
            let mut f: Vec<u16> = rows.iter().map(|r| r.0).collect();
            f.sort_unstable();
            f.windows(2).all(|w| w[0] != w[1])
        }
}

/// Reads a `DATA` payload of the game HUD pack.
pub fn decode(payload: &[u8]) -> Result<Message, HudError> {
    let mut r = Reader(payload);
    match r.u8()? {
        HUD_STATE => {
            let phase = match r.u8()? {
                0 => Phase::None,
                1 => Phase::Warmup,
                2 => Phase::Playing,
                3 => Phase::Over,
                _ => return Err(HudError::Malformed),
            };
            let round = r.u16()?;
            let ms = r.u32()?;
            let flags = r.u8()?;
            let clock = if flags & !0b111 != 0 {
                return Err(HudError::Malformed);
            } else if flags & 1 == 0 {
                if flags != 0 || ms != 0 {
                    return Err(HudError::Malformed);
                }
                None
            } else {
                Some(Clock {
                    ms,
                    running: flags & 2 != 0,
                    up: flags & 4 != 0,
                })
            };
            let len = usize::from(r.u8()?);
            if len > MAX_TEXT {
                return Err(HudError::Malformed);
            }
            let objective = r.take(len)?;
            let count = usize::from(r.u8()?);
            if count > MAX_ROWS {
                return Err(HudError::Malformed);
            }
            let mut scores = Vec::with_capacity(count);
            for _ in 0..count {
                let freq = r.u16()?;
                let score = r.u32()? as i32;
                scores.push((freq, score));
            }
            // a truncated row is truncated, whatever the fields before it
            let objective = text(objective)?;
            if !rows_ok(&scores) {
                return Err(HudError::Malformed);
            }
            Ok(Message::State(State {
                phase,
                round,
                clock,
                objective,
                scores,
            }))
        }
        HUD_BANNER => {
            let style = match r.u8()? {
                0 => Style::Info,
                1 => Style::Win,
                2 => Style::Alert,
                _ => return Err(HudError::Malformed),
            };
            let freq = r.u16()?;
            let ms = r.u16()?;
            let len = usize::from(r.u8()?);
            let freq = team(freq)?;
            if !(100..=60000).contains(&ms) || len == 0 || len > MAX_TEXT {
                return Err(HudError::Malformed);
            }
            let text = text(r.take(len)?)?;
            Ok(Message::Banner {
                style,
                freq,
                ms,
                text,
            })
        }
        HUD_POINT => {
            let freq = r.u16()?;
            let delta = r.u16()? as i16;
            let pid = r.u16()?;
            if freq > 9999 || delta == 0 {
                return Err(HudError::Malformed);
            }
            Ok(Message::Point {
                freq,
                delta,
                pid: (pid != NO_FREQ).then_some(pid),
            })
        }
        HUD_MARKER => {
            let id = r.u8()?;
            let kind = r.u8()?;
            let freq = r.u16()?;
            let (x, y) = (r.u16()?, r.u16()?);
            let state = r.u8()?;
            let radius = r.u16()?;
            if id >= MAX_MARKERS {
                return Err(HudError::Malformed);
            }
            let kind = match kind {
                0 => return Ok(Message::Marker { id, marker: None }),
                1 => MarkerKind::Object,
                2 => MarkerKind::Zone,
                3 => MarkerKind::Waypoint,
                _ => return Err(HudError::Malformed),
            };
            let freq = team(freq)?;
            let state = motion(state)?;
            if x > MAX_POS || y > MAX_POS || radius > MAX_POS {
                return Err(HudError::Malformed);
            }
            Ok(Message::Marker {
                id,
                marker: Some(Marker {
                    kind,
                    freq,
                    x,
                    y,
                    state,
                    radius,
                }),
            })
        }
        HUD_TRACK => {
            let progress = r.u16()?;
            let freq = r.u16()?;
            let state = r.u8()?;
            let pushers = r.u8()?;
            let reached = r.u8()?;
            let count = r.u8()?;
            if state == 255 {
                return Ok(Message::Track(None));
            }
            let freq = team(freq)?;
            let state = motion(state)?;
            if usize::from(count) > MAX_STOPS || reached > count {
                return Err(HudError::Malformed);
            }
            let mut stops = Vec::with_capacity(usize::from(count));
            for _ in 0..count {
                stops.push(r.u16()?);
            }
            if !stops_ok(&stops) {
                return Err(HudError::Malformed);
            }
            Ok(Message::Track(Some(Track {
                progress,
                freq,
                state,
                pushers,
                reached,
                stops,
            })))
        }
        _ => Err(HudError::UnknownMsg),
    }
}

/// The largest position or radius, in pixels.
const MAX_POS: u16 = 16383;

fn motion(b: u8) -> Result<Motion, HudError> {
    Ok(match b {
        0 => Motion::Idle,
        1 => Motion::Moving,
        2 => Motion::Contested,
        3 => Motion::Returning,
        _ => return Err(HudError::Malformed),
    })
}

fn stops_ok(stops: &[u16]) -> bool {
    stops.windows(2).all(|w| w[0] < w[1])
}

impl Message {
    /// The payload, refusing what [`decode`] would call malformed. Score rows
    /// must already be in the page's order.
    pub fn encode(&self) -> Result<Vec<u8>, HudError> {
        let ok = match self {
            Self::State(s) => {
                s.objective.len() <= MAX_TEXT
                    && std::str::from_utf8(&s.objective).is_ok()
                    && s.scores.len() <= MAX_ROWS
                    && rows_ok(&s.scores)
            }
            Self::Banner { freq, ms, text, .. } => {
                freq.is_none_or(|f| f <= 9999)
                    && (100..=60000).contains(ms)
                    && !text.is_empty()
                    && text.len() <= MAX_TEXT
                    && std::str::from_utf8(text).is_ok()
            }
            Self::Point { freq, delta, pid } => {
                *freq <= 9999 && *delta != 0 && *pid != Some(NO_FREQ)
            }
            Self::Marker { id, marker } => {
                *id < MAX_MARKERS
                    && marker.is_none_or(|m| {
                        m.freq.is_none_or(|f| f <= 9999)
                            && m.x <= MAX_POS
                            && m.y <= MAX_POS
                            && m.radius <= MAX_POS
                    })
            }
            Self::Track(t) => t.as_ref().is_none_or(|t| {
                t.freq.is_none_or(|f| f <= 9999)
                    && t.stops.len() <= MAX_STOPS
                    && usize::from(t.reached) <= t.stops.len()
                    && stops_ok(&t.stops)
            }),
        };
        if !ok {
            return Err(HudError::Malformed);
        }
        Ok(match self {
            // already in order, so sorting keeps it
            Self::State(s) => s.encode(),
            Self::Banner {
                style,
                freq,
                ms,
                text,
            } => banner(*style, *freq, *ms, text),
            Self::Point { freq, delta, pid } => point(*freq, *delta, *pid),
            Self::Marker { id, marker } => self::marker(*id, marker.as_ref()),
            Self::Track(t) => track(t.as_ref()),
        })
    }
}

/// The least time between two `HUD_STATE` sends to the arena.
pub const MIN_GAP_MS: u64 = 100;
/// The most time between two, while there is a state.
pub const REFRESH_MS: u64 = 5000;

impl State {
    /// The state `elapsed_ms` after it was set: a running clock has moved,
    /// down (stopping at 0) or up.
    pub fn after(&self, elapsed_ms: u64) -> Self {
        let mut s = self.clone();
        if let Some(c) = &mut s.clock
            && c.running
        {
            let e = u32::try_from(elapsed_ms).unwrap_or(u32::MAX);
            c.ms = if c.up {
                c.ms.saturating_add(e)
            } else {
                c.ms.saturating_sub(e)
            };
        }
        s
    }
}

/// When an arena's `HUD_STATE` goes to whom: on change at most every
/// [`MIN_GAP_MS`], at least every [`REFRESH_MS`], and to a pack holder who
/// hasn't had the current state (one who just entered or loaded the pack)
/// at the next check. Each send carries the clock as it is then.
#[derive(Debug)]
pub struct Feed<P> {
    /// The state and when it was set.
    state: Option<(State, u64)>,
    owner: String,
    changed: bool,
    last: Option<u64>,
    sent: HashSet<P>,
}

use std::collections::HashSet;

impl<P> Default for Feed<P> {
    fn default() -> Self {
        Self {
            state: None,
            owner: String::new(),
            changed: false,
            last: None,
            sent: HashSet::new(),
        }
    }
}

impl<P: Copy + Eq + std::hash::Hash> Feed<P> {
    /// The state `owner` set at `now_ms`. A state equal to the current one
    /// as it stands now (its clock moved on) is no change.
    pub fn set(&mut self, owner: &str, state: State, now_ms: u64) {
        let same = self
            .state
            .as_ref()
            .is_some_and(|(s, at)| s.after(now_ms.saturating_sub(*at)) == state);
        if !same {
            self.state = Some((state, now_ms));
            self.changed = true;
        }
        owner.clone_into(&mut self.owner);
    }

    /// Forgets the state if `owner` set it; true if it did.
    pub fn drop_owner(&mut self, owner: &str) -> bool {
        if self.state.is_some() && self.owner == owner {
            *self = Self::default();
            true
        } else {
            false
        }
    }

    /// `p` left the arena: it gets the state again when it is back.
    pub fn forget(&mut self, p: P) {
        self.sent.remove(&p);
    }

    /// Whether there is a state to send.
    pub fn is_empty(&self) -> bool {
        self.state.is_none()
    }

    /// The payload and who gets it at `now_ms`, out of the arena's pack
    /// `holders`; `None` when nobody does.
    pub fn due(&mut self, now_ms: u64, holders: &HashSet<P>) -> Option<(Vec<u8>, Vec<P>)> {
        let (state, at) = self.state.as_ref()?;
        let gap = self.last.map_or(u64::MAX, |l| now_ms.saturating_sub(l));
        let to: Vec<P> = if (self.changed && gap >= MIN_GAP_MS) || gap >= REFRESH_MS {
            self.changed = false;
            self.last = Some(now_ms);
            self.sent.clone_from(holders);
            holders.iter().copied().collect()
        } else {
            self.sent.retain(|p| holders.contains(p));
            let new: Vec<P> = holders.difference(&self.sent).copied().collect();
            self.sent.extend(new.iter().copied());
            new
        };
        (!to.is_empty()).then(|| (state.after(now_ms.saturating_sub(*at)).encode(), to))
    }
}

/// What a [`Marks`] slot holds: one of the 16 markers, or the track.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Mark {
    /// Marker `id`.
    Marker(u8),
    /// The track.
    Track,
}

#[derive(Debug)]
struct Slot<P> {
    owner: String,
    payload: Vec<u8>,
    /// What was last sent, empty before the first send.
    shown: Vec<u8>,
    /// False for a removal, which goes once and is then forgotten.
    live: bool,
    pending: bool,
    last: Option<u64>,
    sent: HashSet<P>,
}

/// When an arena's markers and track go to whom (`game-hud` 0.2.0): each
/// on change at most every [`MIN_GAP_MS`] (the latest value replacing one
/// not yet sent), and the current ones to a pack holder who hasn't had
/// them (one who just entered or loaded the pack) at the next check.
#[derive(Debug)]
pub struct Marks<P> {
    slots: std::collections::BTreeMap<Mark, Slot<P>>,
}

impl<P> Default for Marks<P> {
    fn default() -> Self {
        Self {
            slots: std::collections::BTreeMap::new(),
        }
    }
}

impl<P: Copy + Eq + std::hash::Hash> Marks<P> {
    /// `owner` set `mark` to `payload` (`live` false for a removal). The
    /// payload last sent, set again before the next send, is no change.
    pub fn set(&mut self, owner: &str, mark: Mark, payload: Vec<u8>, live: bool) {
        match self.slots.get_mut(&mark) {
            Some(s) if s.payload == payload => owner.clone_into(&mut s.owner),
            Some(s) => {
                owner.clone_into(&mut s.owner);
                s.pending = payload != s.shown;
                s.payload = payload;
                s.live = live;
            }
            // a removal of something never shown has no one to tell
            None if !live => {}
            None => {
                self.slots.insert(
                    mark,
                    Slot {
                        owner: owner.to_owned(),
                        payload,
                        shown: Vec::new(),
                        live,
                        pending: true,
                        last: None,
                        sent: HashSet::new(),
                    },
                );
            }
        }
    }

    /// Removes the markers and track `owner` set, for everyone who has
    /// them, at the next check.
    pub fn drop_owner(&mut self, owner: &str) {
        for (mark, s) in &mut self.slots {
            if s.owner == owner && s.live {
                s.payload = match mark {
                    Mark::Marker(id) => marker(*id, None),
                    Mark::Track => track(None),
                };
                s.live = false;
                s.pending = !s.shown.is_empty();
                s.last = None;
            }
        }
    }

    /// `p` left the arena: it gets the current ones again when it is back.
    pub fn forget(&mut self, p: P) {
        for s in self.slots.values_mut() {
            s.sent.remove(&p);
        }
    }

    /// Whether there is nothing to send or keep.
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// The payloads and who gets each at `now_ms`, out of the arena's pack
    /// `holders`, in marker order then the track.
    pub fn due(&mut self, now_ms: u64, holders: &HashSet<P>) -> Vec<(Vec<u8>, Vec<P>)> {
        let mut out = Vec::new();
        for s in self.slots.values_mut() {
            let gap = s.last.map_or(u64::MAX, |l| now_ms.saturating_sub(l));
            let to: Vec<P> = if s.pending && gap >= MIN_GAP_MS {
                s.pending = false;
                s.last = Some(now_ms);
                s.shown.clone_from(&s.payload);
                // a removal goes to those who had the marker
                let to: Vec<P> = if s.live {
                    holders.iter().copied().collect()
                } else {
                    s.sent
                        .iter()
                        .filter(|p| holders.contains(p))
                        .copied()
                        .collect()
                };
                s.sent.clone_from(holders);
                to
            } else if s.live && !s.pending {
                s.sent.retain(|p| holders.contains(p));
                let new: Vec<P> = holders.difference(&s.sent).copied().collect();
                s.sent.extend(new.iter().copied());
                new
            } else {
                Vec::new()
            };
            if !to.is_empty() {
                out.push((s.payload.clone(), to));
            }
        }
        self.slots.retain(|_, s| s.live || s.pending);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(round: u16) -> State {
        State {
            round,
            ..State::default()
        }
    }

    fn set(p: &[u16]) -> HashSet<u16> {
        p.iter().copied().collect()
    }

    fn sorted(d: Option<(Vec<u8>, Vec<u16>)>) -> Option<(Vec<u8>, Vec<u16>)> {
        d.map(|(b, mut p)| {
            p.sort_unstable();
            (b, p)
        })
    }

    fn mk(x: u16) -> Vec<u8> {
        marker(
            0,
            Some(&Marker {
                kind: MarkerKind::Object,
                freq: None,
                x,
                y: 0,
                state: Motion::Idle,
                radius: 0,
            }),
        )
    }

    #[test]
    fn a_marker_goes_at_most_ten_a_second_with_its_latest_value() {
        let mut m = Marks::<u16>::default();
        m.set("m", Mark::Marker(0), mk(1), true);
        assert_eq!(m.due(0, &set(&[1])), vec![(mk(1), vec![1])]);
        m.set("m", Mark::Marker(0), mk(2), true);
        m.set("m", Mark::Marker(0), mk(3), true);
        assert!(m.due(50, &set(&[1])).is_empty());
        assert_eq!(m.due(100, &set(&[1])), vec![(mk(3), vec![1])]);
        // each marker and the track keep their own pace
        m.set("m", Mark::Marker(0), mk(4), true);
        m.set("m", Mark::Track, track(None), true);
        assert_eq!(m.due(150, &set(&[1])), vec![(track(None), vec![1])]);
        assert_eq!(m.due(200, &set(&[1])), vec![(mk(4), vec![1])]);
        // the same value again is no change, even by way of another
        m.set("m", Mark::Marker(0), mk(4), true);
        assert!(m.due(400, &set(&[1])).is_empty());
        m.set("m", Mark::Marker(0), mk(5), true);
        m.set("m", Mark::Marker(0), mk(4), true);
        assert!(m.due(500, &set(&[1])).is_empty());
    }

    #[test]
    fn a_new_holder_gets_the_current_marks() {
        let mut m = Marks::<u16>::default();
        m.set("m", Mark::Marker(0), mk(1), true);
        m.due(0, &set(&[1]));
        assert_eq!(m.due(10, &set(&[1, 2])), vec![(mk(1), vec![2])]);
        assert!(m.due(20, &set(&[1, 2])).is_empty());
        m.forget(2);
        assert_eq!(m.due(30, &set(&[1, 2])), vec![(mk(1), vec![2])]);
    }

    #[test]
    fn a_removal_goes_once_to_those_who_had_it() {
        let mut m = Marks::<u16>::default();
        m.set("m", Mark::Marker(0), mk(1), true);
        m.due(0, &set(&[1]));
        m.set("m", Mark::Marker(0), marker(0, None), false);
        assert_eq!(m.due(100, &set(&[1, 2])), vec![(marker(0, None), vec![1])]);
        assert!(m.is_empty());
        assert!(m.due(200, &set(&[1, 2, 3])).is_empty());
        // removing what was never shown sends nothing
        m.set("m", Mark::Marker(5), marker(5, None), false);
        assert!(m.is_empty());
    }

    #[test]
    fn a_stopped_owners_marks_are_removed_at_once() {
        let mut m = Marks::<u16>::default();
        m.set("a", Mark::Marker(0), mk(1), true);
        m.set("b", Mark::Marker(1), marker(1, None), true);
        m.due(0, &set(&[1]));
        m.drop_owner("a");
        assert_eq!(m.due(10, &set(&[1])), vec![(marker(0, None), vec![1])]);
        assert!(!m.is_empty());
    }

    #[test]
    fn changes_go_at_most_ten_a_second() {
        let mut f = Feed::<u16>::default();
        assert_eq!(f.due(0, &set(&[1])), None);
        f.set("m", st(1), 0);
        assert_eq!(f.due(0, &set(&[1])), Some((st(1).encode(), vec![1])));
        f.set("m", st(2), 10);
        assert_eq!(f.due(50, &set(&[1])), None);
        assert_eq!(f.due(100, &set(&[1])), Some((st(2).encode(), vec![1])));
        // the same state again is no change
        f.set("m", st(2), 200);
        assert_eq!(f.due(300, &set(&[1])), None);
    }

    #[test]
    fn the_state_is_refreshed_every_five_seconds() {
        let mut f = Feed::<u16>::default();
        f.set("m", st(1), 0);
        assert!(f.due(0, &set(&[1, 2])).is_some());
        assert_eq!(f.due(4999, &set(&[1, 2])), None);
        assert_eq!(
            sorted(f.due(5000, &set(&[1, 2]))),
            Some((st(1).encode(), vec![1, 2]))
        );
    }

    #[test]
    fn a_new_holder_gets_the_state_at_once() {
        let mut f = Feed::<u16>::default();
        f.set("m", st(1), 0);
        assert!(f.due(0, &set(&[1])).is_some());
        assert_eq!(f.due(10, &set(&[1, 2])), Some((st(1).encode(), vec![2])));
        assert_eq!(f.due(20, &set(&[1, 2])), None);
        // one who left and came back gets it again
        assert_eq!(f.due(30, &set(&[1])), None);
        assert_eq!(f.due(40, &set(&[1, 2])), Some((st(1).encode(), vec![2])));
        // even between two checks, once forgotten on leaving
        f.forget(2);
        assert_eq!(f.due(50, &set(&[1, 2])), Some((st(1).encode(), vec![2])));
    }

    #[test]
    fn only_the_owner_drops_the_state() {
        let mut f = Feed::<u16>::default();
        f.set("a", st(1), 0);
        assert!(!f.drop_owner("b"));
        assert!(f.drop_owner("a"));
        assert!(f.is_empty());
        assert_eq!(f.due(0, &set(&[1])), None);
    }

    fn clock(ms: u32, up: bool) -> State {
        State {
            clock: Some(Clock {
                ms,
                running: true,
                up,
            }),
            ..State::default()
        }
    }

    #[test]
    fn each_send_carries_the_clock_as_it_is_then() {
        let mut f = Feed::<u16>::default();
        f.set("m", clock(60_000, false), 1000);
        assert_eq!(
            f.due(1000, &set(&[1])),
            Some((clock(60_000, false).encode(), vec![1]))
        );
        // a late joiner and the refresh see the time left, not the time set
        assert_eq!(
            f.due(3500, &set(&[1, 2])),
            Some((clock(57_500, false).encode(), vec![2]))
        );
        assert_eq!(
            sorted(f.due(6000, &set(&[1, 2]))),
            Some((clock(55_000, false).encode(), vec![1, 2]))
        );
        // setting the clock as it now stands is no change; another time is
        f.set("m", clock(54_000, false), 7000);
        assert_eq!(f.due(7100, &set(&[1, 2])), None);
        f.set("m", clock(60_000, false), 7100);
        assert!(f.due(7200, &set(&[1, 2])).is_some());
        // a countdown stops at 0; a clock counting up goes on
        assert_eq!(clock(1000, false).after(5000), clock(0, false));
        assert_eq!(clock(1000, true).after(5000), clock(6000, true));
        let stopped = State {
            clock: Some(Clock {
                ms: 1000,
                running: false,
                up: false,
            }),
            ..State::default()
        };
        assert_eq!(stopped.after(5000), stopped);
    }
}
