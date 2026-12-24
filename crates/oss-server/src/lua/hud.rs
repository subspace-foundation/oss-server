//! The [game HUD](https://github.com/subspace-foundation/subspace-extensions/blob/main/spec/game-hud.md)
//! messages (`game-hud` 0.3.0): their bytes, as a module's `hud.*` calls
//! produce them, and the host that sends the 0.3.0 ones (units, hits,
//! telegraphs, experience, loot, dialogue, quests and titles) for native
//! modules, and routes the players' `DIALOG_PICK`s back to them.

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
/// `HUD_UNIT` (0.3.0).
pub const HUD_UNIT: u8 = 0x06;
/// `HUD_HIT` (0.3.0).
pub const HUD_HIT: u8 = 0x07;
/// `HUD_TELEGRAPH` (0.3.0).
pub const HUD_TELEGRAPH: u8 = 0x08;
/// `HUD_PROGRESS` (0.3.0).
pub const HUD_PROGRESS: u8 = 0x09;
/// `HUD_LOOT` (0.3.0).
pub const HUD_LOOT: u8 = 0x0A;
/// `HUD_DIALOG` (0.3.0).
pub const HUD_DIALOG: u8 = 0x0B;
/// `HUD_QUEST` (0.3.0).
pub const HUD_QUEST: u8 = 0x0C;
/// `HUD_TITLE` (0.3.0).
pub const HUD_TITLE: u8 = 0x0D;
/// `HUD_TIMER` (0.4.0).
pub const HUD_TIMER: u8 = 0x0E;
/// `DIALOG_PICK` (0.3.0), the one client-to-server message.
pub const DIALOG_PICK: u8 = 0x81;
/// "None" in a pid, unit or node field.
pub const NONE: u16 = 0xFFFF;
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
    /// A boss's name as it engages or changes phase (0.3.0).
    Boss = 3,
    /// A quest starting or ending (0.3.0).
    Quest = 4,
}

impl Style {
    /// The style named `s` in Lua: the 0.2.0 ones only, since a module's
    /// banners go to packs of any version. `boss` and `quest` go through
    /// [`banner_to`], which checks each pack's version.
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
    /// `HUD_UNIT`: unit `id` set, or removed (`None`).
    Unit {
        /// 0–65534.
        id: u16,
        /// The unit.
        unit: Option<Unit>,
    },
    /// `HUD_HIT`.
    Hit(Hit),
    /// `HUD_TELEGRAPH`: telegraph `id` set, or cancelled (`None`).
    Telegraph {
        /// 0–15.
        id: u8,
        /// The telegraph.
        telegraph: Option<Telegraph>,
    },
    /// `HUD_PROGRESS`.
    Progress(Progress),
    /// `HUD_LOOT`.
    Loot(Loot),
    /// `HUD_DIALOG`: a step of the conversation with `unit`, or its end
    /// (`None`).
    Dialog {
        /// The unit talking.
        unit: u16,
        /// The step.
        dialog: Option<Dialog>,
    },
    /// `DIALOG_PICK`.
    Pick(Pick),
    /// `HUD_QUEST`: the tracker set, or cleared (`None`).
    Quest(Option<Quest>),
    /// `HUD_TITLE`.
    Title {
        /// The player.
        pid: u16,
        /// The title, `None` for none.
        title: Option<Vec<u8>>,
    },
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
                3 => Style::Boss,
                4 => Style::Quest,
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
        HUD_UNIT => decode_unit(&mut r),
        HUD_HIT => decode_hit(&mut r),
        HUD_TELEGRAPH => decode_telegraph(&mut r),
        HUD_PROGRESS => decode_progress(&mut r),
        HUD_LOOT => decode_loot(&mut r),
        HUD_DIALOG => decode_dialog(&mut r),
        DIALOG_PICK => decode_pick(&mut r),
        HUD_QUEST => decode_quest(&mut r),
        HUD_TITLE => decode_title(&mut r),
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
        if let Some(b) = self.encode_030() {
            // what doesn't decode back to itself is refused
            let b = b?;
            return if decode(&b).as_ref() == Ok(self) {
                Ok(b)
            } else {
                Err(HudError::Malformed)
            };
        }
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
            _ => unreachable!("0.3.0 messages are encoded above"),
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
            _ => unreachable!("0.3.0 messages are encoded above"),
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

// ---- 0.3.0: units and dialogue ---------------------------------------------

macro_rules! named {
    ($(#[$m:meta])* $name:ident { $($(#[$vm:meta])* $v:ident = $n:literal, $s:literal;)* }) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name {
            $($(#[$vm])* $v = $n,)*
        }

        impl $name {
            /// Every value, in wire order.
            pub const ALL: &'static [Self] = &[$(Self::$v),*];

            /// The spec's name for it.
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$v => $s,)*
                }
            }

            /// The value the spec names `s`.
            pub fn parse(s: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|v| v.name() == s)
            }

            fn from_byte(b: u8) -> Result<Self, HudError> {
                Self::ALL
                    .iter()
                    .copied()
                    .find(|v| *v as u8 == b)
                    .ok_or(HudError::Malformed)
            }
        }
    };
}

named! {
    /// A unit's attitude: its colour.
    Attitude {
        /// Hostile.
        Hostile = 0, "hostile";
        /// Neutral.
        Neutral = 1, "neutral";
        /// Friendly.
        Friendly = 2, "friendly";
    }
}

named! {
    /// The marker over a unit.
    UnitMarker {
        /// None.
        None = 0, "none";
        /// It has something for the player ("!").
        Offer = 1, "offer";
        /// The player can finish something with it ("?").
        TurnIn = 2, "turn_in";
        /// A shop.
        Shop = 3, "shop";
    }
}

named! {
    /// What a hit did.
    HitKind {
        /// Damage.
        Hit = 0, "hit";
        /// Damage to a weak point.
        WeakPoint = 1, "weak_point";
        /// No damage: shielded or immune.
        Blocked = 2, "blocked";
        /// The killing hit.
        Kill = 3, "kill";
    }
}

named! {
    /// A telegraph's shape.
    Shape {
        /// A beam from the origin.
        Line = 1, "line";
        /// A cone.
        Cone = 2, "cone";
        /// A circle.
        Circle = 3, "circle";
        /// A ring.
        Ring = 4, "ring";
        /// A strip the attack sweeps along.
        Lane = 5, "lane";
    }
}

named! {
    /// Why experience was gained.
    Reason {
        /// A refresh, no gain.
        None = 0, "none";
        /// A kill.
        Kill = 1, "kill";
        /// A quest.
        Quest = 2, "quest";
        /// Dialogue.
        Dialogue = 3, "dialogue";
        /// Anything else.
        Other = 4, "other";
    }
}

named! {
    /// What a loot row is.
    LootKind {
        /// Points.
        Points = 0, "points";
        /// Credits.
        Credits = 1, "credits";
        /// An item.
        Item = 2, "item";
        /// Experience.
        Xp = 3, "xp";
    }
}

/// `HUD_UNIT` flag bits.
pub mod unit_flags {
    /// It is fighting this player or their group (per player).
    pub const ENGAGED: u8 = 1;
    /// Shielded.
    pub const SHIELDED: u8 = 1 << 1;
    /// Enraged.
    pub const ENRAGED: u8 = 1 << 2;
    /// Defeated: removed 3 seconds later.
    pub const DEFEATED: u8 = 1 << 3;
    /// It is targeting this player (per player).
    pub const YOU_ARE_TARGET: u8 = 1 << 4;
    /// Elite.
    pub const ELITE: u8 = 1 << 5;
    /// The names of the bits, lowest first.
    pub const NAMES: [&str; 6] = [
        "engaged",
        "shielded",
        "enraged",
        "defeated",
        "you_are_target",
        "elite",
    ];
}

/// The most units a client keeps, and a server sends one player.
pub const MAX_UNITS: usize = 32;
/// The most telegraphs, ids 0–15.
pub const MAX_TELEGRAPHS: u8 = 16;
/// The most notches on a health bar.
pub const MAX_NOTCHES: usize = 7;
/// The most phases shown.
pub const MAX_PHASES: u8 = 8;
/// The highest rotation.
pub const MAX_ROTATION: u8 = 39;
/// The longest unit name, loot name, title, item id or reason.
pub const MAX_NAME: usize = 32;
/// The longest dialogue text.
pub const MAX_DIALOG_TEXT: usize = 400;
/// The most dialogue options.
pub const MAX_OPTIONS: usize = 6;
/// The longest option, quest stage or goal.
pub const MAX_LINE: usize = 64;
/// The most loot rows.
pub const MAX_LOOT_ROWS: usize = 8;
/// The most quest goals.
pub const MAX_GOALS: usize = 5;
/// The most quest timers.
pub const MAX_TIMERS: usize = 2;
/// The longest progress track id.
pub const MAX_TRACK_ID: usize = 16;

/// A unit as the HUD shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit {
    /// The ship that is this unit, or `None` for one at `x`, `y`.
    pub pid: Option<u16>,
    /// World pixels; 0 with a `pid`.
    pub x: u16,
    /// World pixels; 0 with a `pid`.
    pub y: u16,
    /// How much the HUD shows, 0–4.
    pub prominence: u8,
    /// Its colour.
    pub attitude: Attitude,
    /// 0–99, 0 for none shown.
    pub level: u8,
    /// The marker over it.
    pub marker: UnitMarker,
    /// [`unit_flags`] bits.
    pub flags: u8,
    /// Health, 0–`hp_max`.
    pub hp: u32,
    /// Full health, at least 1.
    pub hp_max: u32,
    /// 1–`phases`, or 0 with no phases.
    pub phase: u8,
    /// 0–8.
    pub phases: u8,
    /// Seconds until it enrages.
    pub enrage_s: Option<u16>,
    /// Marks on the health bar, 0–65535, increasing, at most 7.
    pub notches: Vec<u16>,
    /// 1–32 bytes.
    pub name: Vec<u8>,
    /// 0–32 bytes.
    pub title: Vec<u8>,
}

/// A hit a player landed on a unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hit {
    /// The unit hit.
    pub unit: u16,
    /// 0 the body, 1–15 a part.
    pub part: u8,
    /// What it did.
    pub kind: HitKind,
    /// The damage; 0 exactly when blocked.
    pub amount: u32,
    /// World pixels.
    pub x: u16,
    /// World pixels.
    pub y: u16,
}

/// A warning of an attack about to land.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Telegraph {
    /// Its shape.
    pub shape: Shape,
    /// Where to be, rather than where not to be.
    pub safe: bool,
    /// The unit attacking.
    pub unit: Option<u16>,
    /// The origin, world pixels.
    pub x: u16,
    /// The origin, world pixels.
    pub y: u16,
    /// 0–39.
    pub rotation: u8,
    /// 1–4096 pixels.
    pub size: u16,
    /// Width, angle or inner radius, by shape.
    pub size2: u16,
    /// Until it lands, 0–10000.
    pub ms: u16,
    /// Shown after it lands, 0–10000.
    pub hold_ms: u16,
}

/// A player's experience and level on one track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Progress {
    /// The track's id, 1–16 bytes.
    pub track: Vec<u8>,
    /// 1–99.
    pub level: u8,
    /// Into this level.
    pub xp: u32,
    /// This level needs; 0 at the top.
    pub xp_next: u32,
    /// Just gained; 0 for a refresh.
    pub gain: u32,
    /// Why.
    pub reason: Reason,
    /// This gain reached `level`.
    pub level_up: bool,
}

/// One drop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LootRow {
    /// What it is.
    pub kind: LootKind,
    /// How many, at least 1.
    pub amount: u32,
    /// The item's id, for an item only.
    pub item: Option<Vec<u8>>,
    /// `(roll, need)`, each 0–100, when it was rolled for.
    pub roll: Option<(u8, u8)>,
    /// The player got it.
    pub won: bool,
}

/// What a player got from a unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Loot {
    /// The unit it came from.
    pub unit: Option<u16>,
    /// The player's share, in hundredths of a percent.
    pub share: u16,
    /// What it came from, 1–32 bytes.
    pub name: Vec<u8>,
    /// At most 8.
    pub rows: Vec<LootRow>,
}

/// An answer the player may give.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialogOption {
    /// 1–64 bytes.
    pub text: Vec<u8>,
    /// It can be picked.
    pub enabled: bool,
    /// Why it can't, for a disabled one.
    pub reason: Option<Vec<u8>>,
}

/// One step of a conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dialog {
    /// This step's id, 0–65534.
    pub node: u16,
    /// What the unit says, 1–400 bytes.
    pub text: Vec<u8>,
    /// At most 6.
    pub options: Vec<DialogOption>,
}

/// What a `DIALOG_PICK` asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Option 0–5 of the node.
    Option(u8),
    /// Start talking to the unit.
    Open,
    /// Close the window.
    Close,
}

/// A `DIALOG_PICK`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pick {
    /// The unit.
    pub unit: u16,
    /// The node answered; `None` exactly with [`Choice::Open`].
    pub node: Option<u16>,
    /// What was picked.
    pub choice: Choice,
}

/// A quest goal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Goal {
    /// The goal; `None` exactly while hidden and not done.
    pub text: Option<Vec<u8>>,
    /// Done.
    pub done: bool,
    /// Hidden until earned.
    pub hidden: bool,
    /// Optional.
    pub optional: bool,
    /// `(count, of)` for a counted goal: `of` at least 1, `count` at most `of`.
    pub count: Option<(u16, u16)>,
}

/// A quest clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestTimer {
    /// Milliseconds on it.
    pub ms: u32,
    /// It moves.
    pub running: bool,
    /// It counts up.
    pub up: bool,
    /// 0–32 bytes.
    pub label: Vec<u8>,
}

/// The tracker for a player's quest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quest {
    /// 1–32 bytes.
    pub name: Vec<u8>,
    /// What to do now, 0–64 bytes.
    pub stage: Vec<u8>,
    /// At most 5.
    pub goals: Vec<Goal>,
    /// At most 2.
    pub timers: Vec<QuestTimer>,
}

impl Reader<'_> {
    /// A length-prefixed text of `min..=max` bytes, the length `len_bytes`
    /// wide; a length out of range is malformed as soon as it is read.
    fn text(&mut self, len_bytes: usize, min: usize, max: usize) -> Result<Vec<u8>, HudError> {
        let len = if len_bytes == 2 {
            usize::from(self.u16()?)
        } else {
            usize::from(self.u8()?)
        };
        if len < min || len > max {
            return Err(HudError::Malformed);
        }
        text(self.take(len)?)
    }
}

fn check(ok: bool) -> Result<(), HudError> {
    if ok { Ok(()) } else { Err(HudError::Malformed) }
}

fn pos(v: u16) -> Result<u16, HudError> {
    check(v <= MAX_POS)?;
    Ok(v)
}

fn some(v: u16) -> Option<u16> {
    (v != NONE).then_some(v)
}

fn decode_unit(r: &mut Reader) -> Result<Message, HudError> {
    let id = r.u16()?;
    check(id != NONE)?;
    match r.u8()? {
        0 => return Ok(Message::Unit { id, unit: None }),
        1 => {}
        _ => return Err(HudError::Malformed),
    }
    let pid = some(r.u16()?);
    let x = pos(r.u16()?)?;
    let y = pos(r.u16()?)?;
    let prominence = r.u8()?;
    check(prominence <= 4)?;
    let attitude = Attitude::from_byte(r.u8()?)?;
    let level = r.u8()?;
    check(level <= 99)?;
    let marker = UnitMarker::from_byte(r.u8()?)?;
    let flags = r.u8()?;
    check(flags & 0xC0 == 0)?;
    let hp = r.u32()?;
    let hp_max = r.u32()?;
    check(hp_max >= 1)?;
    let phase = r.u8()?;
    let phases = r.u8()?;
    check(phases <= MAX_PHASES)?;
    let enrage_s = some(r.u16()?);
    let n = usize::from(r.u8()?);
    check(n <= MAX_NOTCHES)?;
    let mut notches = Vec::with_capacity(n);
    for _ in 0..n {
        notches.push(r.u16()?);
    }
    check(stops_ok(&notches))?;
    let name = r.text(1, 1, MAX_NAME)?;
    let title = r.text(1, 0, MAX_NAME)?;
    check(pid.is_none() || (x == 0 && y == 0))?;
    check(hp <= hp_max)?;
    check(if phases == 0 {
        phase == 0
    } else {
        (1..=phases).contains(&phase)
    })?;
    Ok(Message::Unit {
        id,
        unit: Some(Unit {
            pid,
            x,
            y,
            prominence,
            attitude,
            level,
            marker,
            flags,
            hp,
            hp_max,
            phase,
            phases,
            enrage_s,
            notches,
            name,
            title,
        }),
    })
}

fn decode_hit(r: &mut Reader) -> Result<Message, HudError> {
    let unit = r.u16()?;
    check(unit != NONE)?;
    let part = r.u8()?;
    check(part <= 15)?;
    let kind = HitKind::from_byte(r.u8()?)?;
    let amount = r.u32()?;
    check((amount == 0) == (kind == HitKind::Blocked))?;
    let x = pos(r.u16()?)?;
    let y = pos(r.u16()?)?;
    Ok(Message::Hit(Hit {
        unit,
        part,
        kind,
        amount,
        x,
        y,
    }))
}

fn decode_telegraph(r: &mut Reader) -> Result<Message, HudError> {
    let id = r.u8()?;
    check(id < MAX_TELEGRAPHS)?;
    let shape = r.u8()?;
    if shape == 0 {
        // a cancel is still 19 bytes; the rest is unchecked
        r.take(16)?;
        return Ok(Message::Telegraph {
            id,
            telegraph: None,
        });
    }
    let shape = Shape::from_byte(shape)?;
    let flags = r.u8()?;
    check(flags & !1 == 0)?;
    let unit = some(r.u16()?);
    let x = pos(r.u16()?)?;
    let y = pos(r.u16()?)?;
    let rotation = r.u8()?;
    check(rotation <= MAX_ROTATION)?;
    let size = r.u16()?;
    check((1..=4096).contains(&size))?;
    let size2 = r.u16()?;
    check(match shape {
        Shape::Line | Shape::Lane => (1..=1024).contains(&size2),
        Shape::Cone => (1..=360).contains(&size2),
        Shape::Ring => size2 >= 1 && size2 < size,
        Shape::Circle => size2 == 0,
    })?;
    let ms = r.u16()?;
    check(ms <= 10000)?;
    let hold_ms = r.u16()?;
    check(hold_ms <= 10000)?;
    Ok(Message::Telegraph {
        id,
        telegraph: Some(Telegraph {
            shape,
            safe: flags & 1 != 0,
            unit,
            x,
            y,
            rotation,
            size,
            size2,
            ms,
            hold_ms,
        }),
    })
}

fn decode_progress(r: &mut Reader) -> Result<Message, HudError> {
    let track = r.text(1, 1, MAX_TRACK_ID)?;
    let level = r.u8()?;
    check((1..=99).contains(&level))?;
    let xp = r.u32()?;
    let xp_next = r.u32()?;
    let gain = r.u32()?;
    let reason = Reason::from_byte(r.u8()?)?;
    let flags = r.u8()?;
    check(flags & !1 == 0)?;
    let level_up = flags & 1 != 0;
    check(if xp_next == 0 { xp == 0 } else { xp < xp_next })?;
    check(if gain == 0 {
        reason == Reason::None && !level_up
    } else {
        reason != Reason::None
    })?;
    Ok(Message::Progress(Progress {
        track,
        level,
        xp,
        xp_next,
        gain,
        reason,
        level_up,
    }))
}

fn decode_loot(r: &mut Reader) -> Result<Message, HudError> {
    let unit = some(r.u16()?);
    let share = r.u16()?;
    check(share <= 10000)?;
    let name = r.text(1, 1, MAX_NAME)?;
    let count = usize::from(r.u8()?);
    check(count <= MAX_LOOT_ROWS)?;
    let mut rows = Vec::with_capacity(count);
    for _ in 0..count {
        let kind = LootKind::from_byte(r.u8()?)?;
        let amount = r.u32()?;
        check(amount >= 1)?;
        let item = if kind == LootKind::Item {
            Some(r.text(1, 1, MAX_NAME)?)
        } else {
            r.text(1, 0, 0)?;
            None
        };
        let (roll, need) = (r.u8()?, r.u8()?);
        let flags = r.u8()?;
        check(flags & !1 == 0)?;
        let won = flags & 1 != 0;
        let roll = match (roll, need) {
            (0xFF, 0xFF) => None,
            (a, b) if a <= 100 && b <= 100 => {
                check(won == (a <= b))?;
                Some((a, b))
            }
            _ => return Err(HudError::Malformed),
        };
        rows.push(LootRow {
            kind,
            amount,
            item,
            roll,
            won,
        });
    }
    Ok(Message::Loot(Loot {
        unit,
        share,
        name,
        rows,
    }))
}

fn decode_dialog(r: &mut Reader) -> Result<Message, HudError> {
    let unit = r.u16()?;
    check(unit != NONE)?;
    let node = r.u16()?;
    if node == NONE {
        return Ok(Message::Dialog { unit, dialog: None });
    }
    let text = r.text(2, 1, MAX_DIALOG_TEXT)?;
    let count = usize::from(r.u8()?);
    check(count <= MAX_OPTIONS)?;
    let mut options = Vec::with_capacity(count);
    for _ in 0..count {
        let text = r.text(1, 1, MAX_LINE)?;
        let flags = r.u8()?;
        check(flags & !1 == 0)?;
        let enabled = flags & 1 != 0;
        let reason = r.text(1, 0, if enabled { 0 } else { MAX_NAME })?;
        options.push(DialogOption {
            text,
            enabled,
            reason: (!reason.is_empty()).then_some(reason),
        });
    }
    Ok(Message::Dialog {
        unit,
        dialog: Some(Dialog {
            node,
            text,
            options,
        }),
    })
}

fn decode_pick(r: &mut Reader) -> Result<Message, HudError> {
    let unit = r.u16()?;
    check(unit != NONE)?;
    let node = some(r.u16()?);
    let choice = match r.u8()? {
        o @ 0..=5 => Choice::Option(o),
        0xFE => Choice::Open,
        0xFF => Choice::Close,
        _ => return Err(HudError::Malformed),
    };
    check((choice == Choice::Open) == node.is_none())?;
    Ok(Message::Pick(Pick { unit, node, choice }))
}

fn decode_quest(r: &mut Reader) -> Result<Message, HudError> {
    match r.u8()? {
        0 => return Ok(Message::Quest(None)),
        1 => {}
        _ => return Err(HudError::Malformed),
    }
    let name = r.text(1, 1, MAX_NAME)?;
    let stage = r.text(1, 0, MAX_LINE)?;
    let n = usize::from(r.u8()?);
    check(n <= MAX_GOALS)?;
    let mut goals = Vec::with_capacity(n);
    for _ in 0..n {
        let flags = r.u8()?;
        check(flags & !0b1111 == 0)?;
        let (count, of) = (r.u16()?, r.u16()?);
        let text = r.text(1, 0, MAX_LINE)?;
        let (done, hidden) = (flags & 1 != 0, flags & 2 != 0);
        let count = if flags & 8 != 0 {
            check(of >= 1 && count <= of)?;
            Some((count, of))
        } else {
            check(count == 0 && of == 0)?;
            None
        };
        let text = if hidden && !done {
            check(text.is_empty())?;
            None
        } else {
            check(!text.is_empty())?;
            Some(text)
        };
        goals.push(Goal {
            text,
            done,
            hidden,
            optional: flags & 4 != 0,
            count,
        });
    }
    let n = usize::from(r.u8()?);
    check(n <= MAX_TIMERS)?;
    let mut timers = Vec::with_capacity(n);
    for _ in 0..n {
        let ms = r.u32()?;
        let flags = r.u8()?;
        check(flags & !0b11 == 0)?;
        let label = r.text(1, 0, MAX_NAME)?;
        timers.push(QuestTimer {
            ms,
            running: flags & 1 != 0,
            up: flags & 2 != 0,
            label,
        });
    }
    Ok(Message::Quest(Some(Quest {
        name,
        stage,
        goals,
        timers,
    })))
}

fn decode_title(r: &mut Reader) -> Result<Message, HudError> {
    let pid = r.u16()?;
    check(pid != NONE)?;
    let title = r.text(1, 0, MAX_NAME)?;
    Ok(Message::Title {
        pid,
        title: (!title.is_empty()).then_some(title),
    })
}

/// Lays out a 0.3.0 message's bytes, unchecked but for lengths and counts
/// that wouldn't fit their fields.
struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn count(&mut self, n: usize) -> Result<&mut Self, HudError> {
        Ok(self.u8(u8::try_from(n).map_err(|_| HudError::Malformed)?))
    }
    fn text(&mut self, t: &[u8]) -> Result<&mut Self, HudError> {
        self.count(t.len())?;
        self.0.extend_from_slice(t);
        Ok(self)
    }
}

impl Message {
    /// The bytes of a 0.3.0 message, `None` for an earlier one.
    fn encode_030(&self) -> Option<Result<Vec<u8>, HudError>> {
        let w = &mut Writer(Vec::new());
        let r: Result<(), HudError> = match self {
            Self::Unit { id, unit } => (|| -> Result<(), HudError> {
                w.u8(HUD_UNIT).u16(*id);
                let Some(u) = unit else {
                    w.u8(0);
                    return Ok(());
                };
                w.u8(1)
                    .u16(u.pid.unwrap_or(NONE))
                    .u16(u.x)
                    .u16(u.y)
                    .u8(u.prominence)
                    .u8(u.attitude as u8)
                    .u8(u.level)
                    .u8(u.marker as u8)
                    .u8(u.flags)
                    .u32(u.hp)
                    .u32(u.hp_max)
                    .u8(u.phase)
                    .u8(u.phases)
                    .u16(u.enrage_s.unwrap_or(NONE))
                    .count(u.notches.len())?;
                for n in &u.notches {
                    w.u16(*n);
                }
                w.text(&u.name)?.text(&u.title)?;
                Ok(())
            })(),
            Self::Hit(h) => {
                w.u8(HUD_HIT)
                    .u16(h.unit)
                    .u8(h.part)
                    .u8(h.kind as u8)
                    .u32(h.amount)
                    .u16(h.x)
                    .u16(h.y);
                Ok(())
            }
            Self::Telegraph { id, telegraph } => {
                w.u8(HUD_TELEGRAPH).u8(*id);
                match telegraph {
                    None => {
                        w.u8(0).u8(0).u16(NONE);
                        w.0.extend_from_slice(&[0; 13]);
                    }
                    Some(t) => {
                        w.u8(t.shape as u8)
                            .u8(u8::from(t.safe))
                            .u16(t.unit.unwrap_or(NONE))
                            .u16(t.x)
                            .u16(t.y)
                            .u8(t.rotation)
                            .u16(t.size)
                            .u16(t.size2)
                            .u16(t.ms)
                            .u16(t.hold_ms);
                    }
                }
                Ok(())
            }
            Self::Progress(p) => (|| -> Result<(), HudError> {
                w.u8(HUD_PROGRESS)
                    .text(&p.track)?
                    .u8(p.level)
                    .u32(p.xp)
                    .u32(p.xp_next)
                    .u32(p.gain)
                    .u8(p.reason as u8)
                    .u8(u8::from(p.level_up));
                Ok(())
            })(),
            Self::Loot(l) => (|| -> Result<(), HudError> {
                w.u8(HUD_LOOT)
                    .u16(l.unit.unwrap_or(NONE))
                    .u16(l.share)
                    .text(&l.name)?
                    .count(l.rows.len())?;
                for row in &l.rows {
                    w.u8(row.kind as u8).u32(row.amount);
                    w.text(row.item.as_deref().unwrap_or_default())?;
                    let (roll, need) = row.roll.unwrap_or((0xFF, 0xFF));
                    w.u8(roll).u8(need).u8(u8::from(row.won));
                }
                Ok(())
            })(),
            Self::Dialog { unit, dialog } => (|| -> Result<(), HudError> {
                w.u8(HUD_DIALOG).u16(*unit);
                let Some(d) = dialog else {
                    w.u16(NONE);
                    return Ok(());
                };
                let len = u16::try_from(d.text.len()).map_err(|_| HudError::Malformed)?;
                w.u16(d.node).u16(len);
                w.0.extend_from_slice(&d.text);
                w.count(d.options.len())?;
                for o in &d.options {
                    w.text(&o.text)?
                        .u8(u8::from(o.enabled))
                        .text(o.reason.as_deref().unwrap_or_default())?;
                }
                Ok(())
            })(),
            Self::Pick(p) => {
                let option = match p.choice {
                    Choice::Option(o) => o,
                    Choice::Open => 0xFE,
                    Choice::Close => 0xFF,
                };
                w.u8(DIALOG_PICK)
                    .u16(p.unit)
                    .u16(p.node.unwrap_or(NONE))
                    .u8(option);
                Ok(())
            }
            Self::Quest(q) => (|| -> Result<(), HudError> {
                w.u8(HUD_QUEST);
                let Some(q) = q else {
                    w.u8(0);
                    return Ok(());
                };
                w.u8(1)
                    .text(&q.name)?
                    .text(&q.stage)?
                    .count(q.goals.len())?;
                for g in &q.goals {
                    let flags = u8::from(g.done)
                        | u8::from(g.hidden) << 1
                        | u8::from(g.optional) << 2
                        | u8::from(g.count.is_some()) << 3;
                    let (count, of) = g.count.unwrap_or((0, 0));
                    w.u8(flags)
                        .u16(count)
                        .u16(of)
                        .text(g.text.as_deref().unwrap_or_default())?;
                }
                w.count(q.timers.len())?;
                for t in &q.timers {
                    w.u32(t.ms)
                        .u8(u8::from(t.running) | u8::from(t.up) << 1)
                        .text(&t.label)?;
                }
                Ok(())
            })(),
            Self::Title { pid, title } => (|| -> Result<(), HudError> {
                w.u8(HUD_TITLE)
                    .u16(*pid)
                    .text(title.as_deref().unwrap_or_default())?;
                Ok(())
            })(),
            _ => return None,
        };
        Some(r.map(|()| std::mem::take(&mut w.0)))
    }
}

// ---- 0.3.0: the host ---------------------------------------------------------

use std::collections::{BTreeMap, HashMap};

use crate::arena::ArenaId;
use crate::modules::extension;
use crate::player::PlayerId;
use crate::zone::Zone;

/// How far from a player's ship a unit or telegraph reaches them, below
/// prominence 3.
pub const RANGE_PX: i64 = 2000;
/// The prominence from which a unit reaches the whole arena.
pub const ARENA_WIDE: u8 = 3;
/// How long a defeated unit stays.
pub const DEFEATED_MS: u64 = 3000;
/// The most hits a player is sent in a second.
pub const MAX_HITS_PER_SEC: u32 = 20;
/// The most `DIALOG_PICK`s a player's taken in a second.
pub const MAX_PICKS_PER_SEC: u32 = 5;

/// Whether a pack declaring `game_hud` version `v` reads 0.3.0's messages:
/// 0.3.0 or a later minor version of the same major.
pub fn reads_030(v: [u16; 3]) -> bool {
    v[0] == 0 && v[1] >= 3
}

/// Whether a pack declaring `game_hud` version `v` reads 0.4.0's
/// `HUD_TIMER`: 0.4.0 or a later minor version of the same major.
pub fn reads_040(v: [u16; 3]) -> bool {
    v[0] == 0 && v[1] >= 4
}

/// What a `HUD_TIMER` `set` shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimerView<'a> {
    /// 1–32 of `a`–`z`, `0`–`9`, `_` and `-`.
    pub id: &'a str,
    /// The time left, 0 to `total_ms`.
    pub ms: u32,
    /// 1–86400000.
    pub total_ms: u32,
    /// Counting down.
    pub running: bool,
    /// 0–8, `tl` to `br`.
    pub anchor: u8,
    pub dx: i16,
    pub dy: i16,
    /// 0 `clock`, 1 `bar`.
    pub look: u8,
    pub colour: [u8; 3],
    /// The team, or [`NO_FREQ`] for everyone.
    pub freq: u16,
    /// 1–32 bytes.
    pub label: &'a str,
}

/// The `HUD_TIMER` payload: `set` with the timer, or a `clear` (`None`).
pub fn timer(id: &str, view: Option<&TimerView<'_>>) -> Vec<u8> {
    let id = &id.as_bytes()[..id.len().min(32)];
    let mut b = vec![HUD_TIMER, u8::from(view.is_some()), id.len() as u8];
    b.extend_from_slice(id);
    let Some(v) = view else {
        return b;
    };
    b.extend_from_slice(&v.ms.min(v.total_ms).to_le_bytes());
    b.extend_from_slice(&v.total_ms.to_le_bytes());
    b.push(u8::from(v.running));
    b.push(v.anchor.min(8));
    b.extend_from_slice(&v.dx.to_le_bytes());
    b.extend_from_slice(&v.dy.to_le_bytes());
    b.push(v.look.min(1));
    b.extend_from_slice(&v.colour);
    b.extend_from_slice(&v.freq.to_le_bytes());
    let label = &v.label.as_bytes()[..v.label.len().min(32)];
    b.push(label.len() as u8);
    b.extend_from_slice(label);
    b
}

/// The pack `player`'s `HUD_TIMER`s go to: the arena's `[Lua] HudPack`
/// when they hold it and it declares `game_hud` 0.4.0 or later, else the
/// first pack they hold that does. `None` when they hold none: they are
/// sent no `HUD_TIMER`.
pub fn timer_pack(zone: &Zone, player: PlayerId) -> Option<String> {
    let packs: Vec<String> = extension::held_game_hud(zone, player)
        .into_iter()
        .filter(|(_, v)| reads_040(*v))
        .map(|(p, _)| p)
        .collect();
    let own = arena_of(zone, player).map(|a| arena_pack(zone, a));
    own.filter(|o| packs.contains(o))
        .or_else(|| packs.into_iter().next())
}

/// Whether `player` sees banners on a HUD pack: one that reads 0.3.0's
/// messages, or the arena's own HUD pack.
pub fn shows_banners(zone: &Zone, player: PlayerId) -> bool {
    npc_pack(zone, player).is_some()
        || arena_of(zone, player)
            .is_some_and(|a| extension::has_pack(zone, player, &arena_pack(zone, a)))
}

/// Sends `player` a banner as [`banner_to`] would, on their 0.3.0 pack or
/// else the arena's HUD pack. False when they hold neither.
pub fn banner_one(
    zone: &mut Zone,
    player: PlayerId,
    style: Style,
    freq: Option<u16>,
    ms: u16,
    text: &[u8],
) -> bool {
    let msg = |style| Message::Banner {
        style,
        freq,
        ms,
        text: text.to_vec(),
    };
    if let Some(pack) = npc_pack(zone, player) {
        return msg(style)
            .encode()
            .is_ok_and(|b| extension::send_data(zone, player, &pack, &b));
    }
    let Some(own) = arena_of(zone, player).map(|a| arena_pack(zone, a)) else {
        return false;
    };
    if !extension::has_pack(zone, player, &own) {
        return false;
    }
    let style = match style {
        Style::Boss | Style::Quest => Style::Info,
        s => s,
    };
    msg(style)
        .encode()
        .is_ok_and(|b| extension::send_data(zone, player, &own, &b))
}

/// A fixed one-second window: at most `max` in each whole second.
#[derive(Debug, Default)]
struct Window {
    second: u64,
    count: u32,
}

impl Window {
    fn take(&mut self, now_ms: u64, max: u32) -> bool {
        let s = now_ms / 1000;
        if s != self.second {
            *self = Self {
                second: s,
                count: 0,
            };
        }
        if self.count >= max {
            return false;
        }
        self.count += 1;
        true
    }
}

#[derive(Debug)]
struct UnitSlot {
    unit: Unit,
    engaged: HashSet<PlayerId>,
    targets: HashSet<PlayerId>,
    defeated_at: Option<u64>,
}

#[derive(Debug)]
struct View {
    shown: Vec<u8>,
    last: u64,
}

#[derive(Debug)]
struct QuestSlot {
    payload: Vec<u8>,
    live: bool,
    pending: bool,
    last: Option<u64>,
    delivered: bool,
}

/// The node the host holds for a player and unit: the last `HUD_DIALOG`
/// sent, and which options it offered enabled.
#[derive(Debug, Clone, Copy)]
struct Held {
    node: u16,
    enabled: u8,
}

/// A player who holds a 0.3.0 HUD pack, as [`NpcHud::due`] sees them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Holder {
    /// Their ship, `None` when it has no place (a unit below prominence 3
    /// never reaches them).
    pub at: Option<(i32, i32)>,
}

/// One arena's 0.3.0 HUD state: units and the players' views of them, the
/// quest trackers, experience and titles to send joiners, the dialogue
/// nodes held, and the hit and pick rates. Pure: it says what to send whom,
/// and the zone glue sends it.
#[derive(Debug, Default)]
pub struct NpcHud {
    units: BTreeMap<u16, UnitSlot>,
    views: HashMap<(PlayerId, u16), View>,
    quests: HashMap<PlayerId, QuestSlot>,
    progress: HashMap<PlayerId, BTreeMap<Vec<u8>, Progress>>,
    /// The tracks each holder has been sent since they last loaded the pack.
    progress_sent: HashMap<PlayerId, HashSet<Vec<u8>>>,
    titles: BTreeMap<u16, Vec<u8>>,
    titles_sent: HashSet<PlayerId>,
    held: HashMap<(PlayerId, u16), Held>,
    hits: HashMap<PlayerId, Window>,
    picks: HashMap<PlayerId, Window>,
}

fn unit_payload(id: u16, unit: Option<&Unit>) -> Result<Vec<u8>, HudError> {
    Message::Unit {
        id,
        unit: unit.cloned(),
    }
    .encode()
}

impl NpcHud {
    /// Sets unit `id` at `now_ms`. `engaged` and `targets` are the players
    /// it is fighting and targeting: each is sent its own `engaged` and
    /// `you_are_target` bits, whatever `unit.flags` says of them.
    pub fn unit_set(
        &mut self,
        id: u16,
        mut unit: Unit,
        engaged: &[PlayerId],
        targets: &[PlayerId],
        now_ms: u64,
    ) -> Result<(), HudError> {
        unit.flags &= !(unit_flags::ENGAGED | unit_flags::YOU_ARE_TARGET);
        unit_payload(id, Some(&unit))?;
        let defeated = unit.flags & unit_flags::DEFEATED != 0;
        let was = self.units.get(&id).and_then(|s| s.defeated_at);
        self.units.insert(
            id,
            UnitSlot {
                unit,
                engaged: engaged.iter().copied().collect(),
                targets: targets.iter().copied().collect(),
                defeated_at: defeated.then(|| was.unwrap_or(now_ms)),
            },
        );
        Ok(())
    }

    /// Removes unit `id`: those shown it are sent a remove at the next check.
    pub fn unit_remove(&mut self, id: u16) {
        self.units.remove(&id);
    }

    /// Whether unit `id` is set.
    pub fn has_unit(&self, id: u16) -> bool {
        self.units.contains_key(&id)
    }

    fn view_of(slot: &UnitSlot, id: u16, p: PlayerId) -> Vec<u8> {
        let mut u = slot.unit.clone();
        if slot.engaged.contains(&p) {
            u.flags |= unit_flags::ENGAGED;
        }
        if slot.targets.contains(&p) {
            u.flags |= unit_flags::YOU_ARE_TARGET;
        }
        // checked when set; the per-player bits keep it valid
        unit_payload(id, Some(&u)).unwrap_or_default()
    }

    /// The payloads due at `now_ms`, each with the player it goes to, out
    /// of the arena's `holders`. `ship` gives a unit's ship's position.
    pub fn due(
        &mut self,
        now_ms: u64,
        holders: &HashMap<PlayerId, Holder>,
        ship: impl Fn(u16) -> Option<(i32, i32)>,
    ) -> Vec<(PlayerId, Vec<u8>)> {
        let mut out = Vec::new();
        self.units
            .retain(|_, s| s.defeated_at.is_none_or(|at| now_ms < at + DEFEATED_MS));
        self.views.retain(|(p, _), _| holders.contains_key(p));
        let mut players: Vec<PlayerId> = holders.keys().copied().collect();
        players.sort_unstable();
        for &p in &players {
            let at = holders[&p].at;
            // the units in reach, those shown first, then the most prominent
            let mut reach: Vec<(bool, u8, i64, u16)> = self
                .units
                .iter()
                .filter_map(|(&id, s)| {
                    let place = match s.unit.pid {
                        Some(pid) => ship(pid),
                        None => Some((i32::from(s.unit.x), i32::from(s.unit.y))),
                    };
                    let d = match (at, place) {
                        (Some(a), Some(b)) => {
                            let (dx, dy) = (i64::from(a.0 - b.0), i64::from(a.1 - b.1));
                            dx * dx + dy * dy
                        }
                        _ => i64::MAX,
                    };
                    (s.unit.prominence >= ARENA_WIDE || d <= RANGE_PX * RANGE_PX).then(|| {
                        (
                            !self.views.contains_key(&(p, id)),
                            u8::MAX - s.unit.prominence,
                            d,
                            id,
                        )
                    })
                })
                .collect();
            reach.sort_unstable();
            reach.truncate(MAX_UNITS);
            let shown: HashSet<u16> = reach.iter().map(|r| r.3).collect();
            // removes first, so a full client has room
            let gone: Vec<u16> = self
                .views
                .keys()
                .filter(|(q, id)| *q == p && !shown.contains(id))
                .map(|k| k.1)
                .collect();
            for id in gone {
                self.views.remove(&(p, id));
                out.push((p, unit_payload(id, None).unwrap_or_default()));
            }
            for &(_, _, _, id) in &reach {
                let payload = Self::view_of(&self.units[&id], id, p);
                match self.views.get_mut(&(p, id)) {
                    Some(v) if v.shown == payload => {}
                    Some(v) if now_ms.saturating_sub(v.last) < MIN_GAP_MS => {}
                    _ => {
                        self.views.insert(
                            (p, id),
                            View {
                                shown: payload.clone(),
                                last: now_ms,
                            },
                        );
                        out.push((p, payload));
                    }
                }
            }
        }
        for (p, q) in &mut self.quests {
            if !holders.contains_key(p) {
                continue;
            }
            let gap = q.last.map_or(u64::MAX, |l| now_ms.saturating_sub(l));
            if q.pending && gap >= MIN_GAP_MS {
                q.pending = false;
                q.last = Some(now_ms);
                q.delivered = true;
                out.push((*p, q.payload.clone()));
            } else if q.live && !q.delivered && !q.pending {
                q.delivered = true;
                out.push((*p, q.payload.clone()));
            }
        }
        self.quests.retain(|_, q| q.live || q.pending);
        self.progress_sent.retain(|p, _| holders.contains_key(p));
        self.titles_sent.retain(|p| holders.contains_key(p));
        for &p in &players {
            for prog in self.progress.get(&p).into_iter().flat_map(|m| m.values()) {
                let sent = self.progress_sent.entry(p).or_default();
                if !sent.contains(&prog.track) {
                    sent.insert(prog.track.clone());
                    if let Ok(b) = Message::Progress(prog.clone()).encode() {
                        out.push((p, b));
                    }
                }
            }
            if self.titles_sent.insert(p) {
                for (&pid, t) in &self.titles {
                    if let Ok(b) = title_payload(pid, Some(t)) {
                        out.push((p, b));
                    }
                }
            }
        }
        out
    }

    /// Whether `shooter` may be sent another hit at `now_ms`.
    pub fn hit_allowed(&mut self, shooter: PlayerId, now_ms: u64) -> bool {
        self.hits
            .entry(shooter)
            .or_default()
            .take(now_ms, MAX_HITS_PER_SEC)
    }

    /// Records `p`'s gain on a track and returns its payload. The track is
    /// kept, as a refresh, for when `p` enters again or reloads the pack;
    /// `delivered` says whether `p` holds the pack now.
    pub fn progress(
        &mut self,
        p: PlayerId,
        prog: &Progress,
        delivered: bool,
    ) -> Result<Vec<u8>, HudError> {
        let b = Message::Progress(prog.clone()).encode()?;
        let refresh = Progress {
            gain: 0,
            reason: Reason::None,
            level_up: false,
            ..prog.clone()
        };
        self.progress
            .entry(p)
            .or_default()
            .insert(prog.track.clone(), refresh);
        // a track sent now is not sent again at the next check; one the
        // player couldn't take is, once they hold the pack
        if delivered {
            self.progress_sent_to(p, &prog.track);
        } else if let Some(sent) = self.progress_sent.get_mut(&p) {
            sent.remove(&prog.track);
        }
        Ok(b)
    }

    /// Records that `p` was sent `track`, so the next check doesn't send it
    /// again.
    pub fn progress_sent_to(&mut self, p: PlayerId, track: &[u8]) {
        self.progress_sent
            .entry(p)
            .or_default()
            .insert(track.to_vec());
    }

    /// Sets or clears `p`'s quest tracker, sent at the next check: at most
    /// 10 times a second, the latest replacing one not yet sent.
    pub fn quest(&mut self, p: PlayerId, quest: Option<&Quest>) -> Result<(), HudError> {
        let payload = Message::Quest(quest.cloned()).encode()?;
        let live = quest.is_some();
        match self.quests.get_mut(&p) {
            Some(q) if q.payload == payload => {}
            Some(q) => {
                q.payload = payload;
                q.live = live;
                q.pending = true;
            }
            None if !live => {}
            None => {
                self.quests.insert(
                    p,
                    QuestSlot {
                        payload,
                        live,
                        pending: true,
                        last: None,
                        delivered: false,
                    },
                );
            }
        }
        Ok(())
    }

    /// Sets player `pid`'s title (`None` for none) and returns the payload
    /// for the arena's holders.
    pub fn title(&mut self, pid: u16, title: Option<&[u8]>) -> Result<Vec<u8>, HudError> {
        let b = title_payload(pid, title)?;
        match title {
            Some(t) => self.titles.insert(pid, t.to_vec()),
            None => self.titles.remove(&pid),
        };
        Ok(b)
    }

    /// A `HUD_DIALOG` for `p` and `unit` (`None` to close): the node is
    /// held, or the one held cleared. Returns the payload.
    pub fn dialog(
        &mut self,
        p: PlayerId,
        unit: u16,
        dialog: Option<&Dialog>,
    ) -> Result<Vec<u8>, HudError> {
        let b = Message::Dialog {
            unit,
            dialog: dialog.cloned(),
        }
        .encode()?;
        match dialog {
            Some(d) => {
                let enabled = d
                    .options
                    .iter()
                    .enumerate()
                    .filter(|(_, o)| o.enabled)
                    .fold(0u8, |m, (i, _)| m | 1 << i);
                self.held.insert(
                    (p, unit),
                    Held {
                        node: d.node,
                        enabled,
                    },
                );
            }
            None => {
                self.held.remove(&(p, unit));
            }
        }
        Ok(b)
    }

    /// The node held for `p` and `unit`, if any.
    pub fn held_node(&self, p: PlayerId, unit: u16) -> Option<u16> {
        self.held.get(&(p, unit)).map(|h| h.node)
    }

    /// A `DIALOG_PICK` from `p` at `now_ms`: the pick to act on, or `None`
    /// to drop it silently. The rate is checked first, at most 5 in each
    /// whole second; then an option must answer the node held for that
    /// unit and be one it offered enabled, and a close must be for the node
    /// held. Acting on a pick or a close clears the node. An open always
    /// passes, for the module to refuse or answer.
    pub fn pick(&mut self, p: PlayerId, pick: Pick, now_ms: u64) -> Option<Pick> {
        if !self
            .picks
            .entry(p)
            .or_default()
            .take(now_ms, MAX_PICKS_PER_SEC)
        {
            return None;
        }
        match pick.choice {
            Choice::Open => Some(pick),
            Choice::Option(o) => {
                let h = self.held.get(&(p, pick.unit))?;
                if Some(h.node) != pick.node || h.enabled & (1 << o) == 0 {
                    return None;
                }
                self.held.remove(&(p, pick.unit));
                Some(pick)
            }
            Choice::Close => {
                let h = self.held.get(&(p, pick.unit))?;
                if Some(h.node) != pick.node {
                    return None;
                }
                self.held.remove(&(p, pick.unit));
                Some(pick)
            }
        }
    }

    /// `p` left the arena. Everything about them goes, since their id may
    /// be given to the next player who connects: their views of the units,
    /// held nodes, quest tracker, experience, their own title and their
    /// place in every unit's engaged and target sets. The module sets them
    /// again if they come back.
    pub fn forget(&mut self, p: PlayerId) {
        self.views.retain(|(q, _), _| *q != p);
        self.held.retain(|(q, _), _| *q != p);
        self.quests.remove(&p);
        self.progress.remove(&p);
        self.progress_sent.remove(&p);
        self.titles_sent.remove(&p);
        self.titles.remove(&p.0);
        self.hits.remove(&p);
        self.picks.remove(&p);
        for u in self.units.values_mut() {
            u.engaged.remove(&p);
            u.targets.remove(&p);
        }
    }
}

fn title_payload(pid: u16, title: Option<&[u8]>) -> Result<Vec<u8>, HudError> {
    Message::Title {
        pid,
        title: title.map(<[u8]>::to_vec),
    }
    .encode()
}

// ---- 0.3.0: the zone glue ----------------------------------------------------

/// A `DIALOG_PICK` the host acted on, for the module that registered with
/// [`on_dialog_pick`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DialogPicked {
    /// The player.
    pub player: PlayerId,
    /// Their arena.
    pub arena: ArenaId,
    /// What they picked.
    pub pick: Pick,
}

/// Called with each `DIALOG_PICK` the host acts on.
pub type PickHandler = fn(&mut Zone, &DialogPicked);

#[derive(Default)]
struct Hosts {
    arenas: HashMap<ArenaId, NpcHud>,
    handlers: Vec<PickHandler>,
}

/// Registers `handler` for the `DIALOG_PICK`s the host acts on: an open,
/// an enabled option of the node last sent, or a close of it.
pub fn on_dialog_pick(zone: &mut Zone, handler: PickHandler) {
    let h = &mut zone.res.get_or_default::<Hosts>().handlers;
    if !h.contains(&handler) {
        h.push(handler);
    }
}

fn now(zone: &Zone) -> u64 {
    zone.now().0 * (1000 / crate::time::TICKS_PER_SECOND)
}

fn host(zone: &mut Zone, arena: ArenaId) -> &mut NpcHud {
    zone.res
        .get_or_default::<Hosts>()
        .arenas
        .entry(arena)
        .or_default()
}

fn arena_of(zone: &Zone, p: PlayerId) -> Option<ArenaId> {
    zone.players
        .get(p)
        .and_then(|pl| pl.arena.filter(|&a| pl.is_playing_in(a)))
}

/// The arena's own HUD pack: `[Lua] HudPack`, else the default.
fn arena_pack(zone: &Zone, arena: ArenaId) -> String {
    zone.arenas
        .get(arena)
        .and_then(|a| a.cfg.get("Lua", "HudPack"))
        .map(str::trim)
        .filter(|p| extension::valid_pack_id(p))
        .map_or_else(|| super::host::DEFAULT_HUD_PACK.to_owned(), str::to_owned)
}

/// The pack `player`'s 0.3.0 messages go to: the arena's `[Lua] HudPack`
/// when they hold it and it declares `game_hud` 0.3.0 or later, else the
/// first pack they hold that does. `None` when they hold none: they are
/// sent no 0.3.0 message.
pub fn npc_pack(zone: &Zone, player: PlayerId) -> Option<String> {
    let packs: Vec<String> = extension::held_game_hud(zone, player)
        .into_iter()
        .filter(|(_, v)| reads_030(*v))
        .map(|(p, _)| p)
        .collect();
    let own = arena_of(zone, player).map(|a| arena_pack(zone, a));
    own.filter(|o| packs.contains(o))
        .or_else(|| packs.into_iter().next())
}

fn holders(zone: &Zone, arena: ArenaId) -> HashMap<PlayerId, (String, Holder)> {
    zone.players
        .in_arena(arena)
        .filter_map(|p| {
            let pack = npc_pack(zone, p.id)?;
            let at = Some((i32::from(p.pos.x), i32::from(p.pos.y)));
            Some((p.id, (pack, Holder { at })))
        })
        .collect()
}

fn send_to(zone: &mut Zone, p: PlayerId, payload: &[u8]) -> bool {
    match npc_pack(zone, p) {
        Some(pack) => extension::send_data(zone, p, &pack, payload),
        None => false,
    }
}

/// Sets unit `id` in `arena`: sent within range, each player with their
/// own `engaged` and `you_are_target` bits, at the next check.
pub fn unit_set(
    zone: &mut Zone,
    arena: ArenaId,
    id: u16,
    unit: Unit,
    engaged: &[PlayerId],
    targets: &[PlayerId],
) -> Result<(), HudError> {
    let t = now(zone);
    host(zone, arena).unit_set(id, unit, engaged, targets, t)
}

/// Removes unit `id` from `arena`.
pub fn unit_remove(zone: &mut Zone, arena: ArenaId, id: u16) {
    host(zone, arena).unit_remove(id);
}

/// Sends `shooter` a hit they landed, at most 20 a second. True if sent.
pub fn hit(zone: &mut Zone, shooter: PlayerId, h: &Hit) -> Result<bool, HudError> {
    let b = Message::Hit(*h).encode()?;
    let Some(arena) = arena_of(zone, shooter) else {
        return Ok(false);
    };
    if npc_pack(zone, shooter).is_none() {
        return Ok(false);
    }
    let t = now(zone);
    if !host(zone, arena).hit_allowed(shooter, t) {
        return Ok(false);
    }
    Ok(send_to(zone, shooter, &b))
}

/// Sends telegraph `id` (`None` to cancel) to the arena's holders within
/// 2000 pixels of its origin; a cancel goes to every holder.
pub fn telegraph(
    zone: &mut Zone,
    arena: ArenaId,
    id: u8,
    t: Option<&Telegraph>,
) -> Result<(), HudError> {
    match t {
        Some(t) => telegraph_near(zone, arena, id, t).map(|_| ()),
        None => {
            let all: Vec<PlayerId> = holders(zone, arena).into_keys().collect();
            telegraph_cancel(zone, arena, id, &all)
        }
    }
}

/// Sends telegraph `id` to the arena's holders within 2000 pixels of its
/// origin, as [`telegraph`] does, and returns the players it went to.
pub fn telegraph_near(
    zone: &mut Zone,
    arena: ArenaId,
    id: u8,
    t: &Telegraph,
) -> Result<Vec<PlayerId>, HudError> {
    let b = Message::Telegraph {
        id,
        telegraph: Some(*t),
    }
    .encode()?;
    let mut sent = Vec::new();
    for (p, (pack, h)) in holders(zone, arena) {
        let near = h.at.is_some_and(|(x, y)| {
            let (dx, dy) = (i64::from(x) - i64::from(t.x), i64::from(y) - i64::from(t.y));
            dx * dx + dy * dy <= RANGE_PX * RANGE_PX
        });
        if near && extension::send_data(zone, p, &pack, &b) {
            sent.push(p);
        }
    }
    Ok(sent)
}

/// Cancels telegraph `id` for those of `players` still holding the pack in
/// `arena`: the ones it was sent to, when the id may since show another
/// telegraph to players further off.
pub fn telegraph_cancel(
    zone: &mut Zone,
    arena: ArenaId,
    id: u8,
    players: &[PlayerId],
) -> Result<(), HudError> {
    let b = Message::Telegraph {
        id,
        telegraph: None,
    }
    .encode()?;
    let mut holders = holders(zone, arena);
    for p in players {
        if let Some((pack, _)) = holders.remove(p) {
            extension::send_data(zone, *p, &pack, &b);
        }
    }
    Ok(())
}

/// Sends `player` their experience on a track; the track is sent again,
/// with no gain, when they enter the arena or load the pack. True if sent.
pub fn progress(zone: &mut Zone, player: PlayerId, prog: &Progress) -> Result<bool, HudError> {
    let Some(arena) = arena_of(zone, player) else {
        Message::Progress(prog.clone()).encode()?;
        return Ok(false);
    };
    let holds = npc_pack(zone, player).is_some();
    // counted as sent only once it is: one that fails goes at the next check
    let b = host(zone, arena).progress(player, prog, false)?;
    let sent = holds && send_to(zone, player, &b);
    if sent {
        host(zone, arena).progress_sent_to(player, &prog.track);
    }
    Ok(sent)
}

/// Sends `player` what they got from a unit. True if sent.
pub fn loot(zone: &mut Zone, player: PlayerId, l: &Loot) -> Result<bool, HudError> {
    let b = Message::Loot(l.clone()).encode()?;
    Ok(arena_of(zone, player).is_some() && send_to(zone, player, &b))
}

/// Sends `player` a step of the conversation with `unit`, and holds its
/// node for their pick. False, holding nothing, when they have no 0.3.0
/// pack: the module talks to them another way.
pub fn dialog(zone: &mut Zone, player: PlayerId, unit: u16, d: &Dialog) -> Result<bool, HudError> {
    Message::Dialog {
        unit,
        dialog: Some(d.clone()),
    }
    .encode()?;
    let Some(arena) = arena_of(zone, player) else {
        return Ok(false);
    };
    if npc_pack(zone, player).is_none() {
        return Ok(false);
    }
    let b = host(zone, arena).dialog(player, unit, Some(d))?;
    Ok(send_to(zone, player, &b))
}

/// Ends `player`'s conversation with `unit`, clearing the node held.
pub fn dialog_close(zone: &mut Zone, player: PlayerId, unit: u16) -> bool {
    let Some(arena) = arena_of(zone, player) else {
        return false;
    };
    let Ok(b) = host(zone, arena).dialog(player, unit, None) else {
        return false;
    };
    send_to(zone, player, &b)
}

/// Sets or clears `player`'s quest tracker: sent at the next check, at
/// most 10 times a second, and again when they enter or load the pack.
pub fn quest(zone: &mut Zone, player: PlayerId, q: Option<&Quest>) -> Result<(), HudError> {
    let Some(arena) = arena_of(zone, player) else {
        return Message::Quest(q.cloned()).encode().map(drop);
    };
    host(zone, arena).quest(player, q)
}

/// Sets the title `pid` wears in `arena` (`None` for none): sent to the
/// arena's holders now, and to those who enter later.
pub fn title(
    zone: &mut Zone,
    arena: ArenaId,
    pid: PlayerId,
    t: Option<&[u8]>,
) -> Result<(), HudError> {
    let b = host(zone, arena).title(pid.0, t)?;
    for (p, (pack, _)) in holders(zone, arena) {
        extension::send_data(zone, p, &pack, &b);
    }
    Ok(())
}

/// Sends a banner to the arena: on their 0.3.0 pack to those who have one,
/// and on the arena's HUD pack to the rest, where a `boss` or `quest`
/// banner shows as `info`.
pub fn banner_to(
    zone: &mut Zone,
    arena: ArenaId,
    style: Style,
    freq: Option<u16>,
    ms: u16,
    text: &[u8],
) -> Result<(), HudError> {
    let msg = |style| Message::Banner {
        style,
        freq,
        ms,
        text: text.to_vec(),
    };
    let new = msg(style).encode()?;
    let old = match style {
        Style::Boss | Style::Quest => msg(Style::Info).encode()?,
        _ => new.clone(),
    };
    let own = arena_pack(zone, arena);
    let players: Vec<PlayerId> = zone.players.in_arena(arena).map(|p| p.id).collect();
    for p in players {
        if let Some(pack) = npc_pack(zone, p) {
            extension::send_data(zone, p, &pack, &new);
        } else if extension::has_pack(zone, p, &own) {
            extension::send_data(zone, p, &own, &old);
        }
    }
    Ok(())
}

/// Sends each arena's units, quest trackers, and joiners' experience and
/// titles that are due. Run every 100 ms.
pub(crate) fn tick(zone: &mut Zone) {
    let arenas: Vec<ArenaId> = match zone.res.get::<Hosts>() {
        Some(h) => h.arenas.keys().copied().collect(),
        None => return,
    };
    let t = now(zone);
    for arena in arenas {
        let hs = holders(zone, arena);
        let plain: HashMap<PlayerId, Holder> = hs.iter().map(|(p, (_, h))| (*p, *h)).collect();
        let ships: HashMap<u16, (i32, i32)> = zone
            .players
            .in_arena(arena)
            .map(|p| (p.id.0, (i32::from(p.pos.x), i32::from(p.pos.y))))
            .collect();
        let due = host(zone, arena).due(t, &plain, |pid| ships.get(&pid).copied());
        for (p, payload) in due {
            if let Some((pack, _)) = hs.get(&p) {
                extension::send_data(zone, p, pack, &payload);
            }
        }
    }
}

/// A `DATA` payload from a client: a `DIALOG_PICK` on the pack its 0.3.0
/// messages go to ([`npc_pack`]) is taken here (true), and the picks the
/// host acts on go to the registered handlers. Anything else is left
/// (false).
pub(crate) fn on_data(zone: &mut Zone, player: PlayerId, pack: &str, payload: &[u8]) -> bool {
    if payload.first() != Some(&DIALOG_PICK) {
        return false;
    }
    if npc_pack(zone, player).as_deref() != Some(pack) {
        return false;
    }
    let (Some(arena), Ok(Message::Pick(pick))) = (arena_of(zone, player), decode(payload)) else {
        return true;
    };
    let t = now(zone);
    let Some(pick) = host(zone, arena).pick(player, pick, t) else {
        return true;
    };
    let ev = DialogPicked {
        player,
        arena,
        pick,
    };
    let handlers = zone
        .res
        .get::<Hosts>()
        .map(|h| h.handlers.clone())
        .unwrap_or_default();
    for h in handlers {
        h(zone, &ev);
    }
    true
}

/// `player` left `arena`.
pub(crate) fn left(zone: &mut Zone, arena: ArenaId, player: PlayerId) {
    if let Some(h) = zone
        .res
        .get_mut::<Hosts>()
        .and_then(|h| h.arenas.get_mut(&arena))
    {
        h.forget(player);
    }
}

/// `arena` is gone.
pub(crate) fn arena_gone(zone: &mut Zone, arena: ArenaId) {
    if let Some(h) = zone.res.get_mut::<Hosts>() {
        h.arenas.remove(&arena);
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

    fn gain_on(id: &[u8], gain: u32) -> Progress {
        Progress {
            track: id.to_vec(),
            level: 2,
            xp: 10,
            xp_next: 120,
            gain,
            reason: if gain == 0 {
                Reason::None
            } else {
                Reason::Kill
            },
            level_up: false,
        }
    }

    fn progress_due(
        h: &mut NpcHud,
        holders: &HashMap<PlayerId, Holder>,
    ) -> Vec<(PlayerId, Vec<u8>)> {
        h.due(0, holders, |_| None)
            .into_iter()
            .filter_map(|(p, b)| match decode(&b) {
                Ok(Message::Progress(pr)) => Some((p, pr.track)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_track_sent_to_a_holder_is_not_sent_again_and_the_others_are() {
        let mut h = NpcHud::default();
        let p = PlayerId(4);
        let holders: HashMap<PlayerId, Holder> = [(p, Holder { at: None })].into();
        // a track the player couldn't take yet, then one sent at once
        h.progress(p, &gain_on(b"older", 5), false).expect("valid");
        h.progress(p, &gain_on(b"lantern", 0), true).expect("valid");
        assert_eq!(progress_due(&mut h, &holders), vec![(p, b"older".to_vec())]);
        assert_eq!(progress_due(&mut h, &holders), vec![]);
        // a gain sent at once is not repeated either
        h.progress(p, &gain_on(b"lantern", 7), true).expect("valid");
        assert_eq!(progress_due(&mut h, &holders), vec![]);
        // a player who stops holding the pack is sent every track again
        assert_eq!(progress_due(&mut h, &HashMap::new()), vec![]);
        let mut again = progress_due(&mut h, &holders);
        again.sort();
        assert_eq!(
            again,
            vec![(p, b"lantern".to_vec()), (p, b"older".to_vec())]
        );
    }
}
