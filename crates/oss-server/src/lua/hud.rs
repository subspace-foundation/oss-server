//! Encoding of the [game HUD](https://github.com/subspace-foundation/subspace-extensions/blob/main/spec/game-hud.md)
//! messages a module's `hud.*` calls produce. The values are already
//! checked; these only lay out the bytes.

/// `HUD_STATE`.
pub const HUD_STATE: u8 = 0x01;
/// `HUD_BANNER`.
pub const HUD_BANNER: u8 = 0x02;
/// `HUD_POINT`.
pub const HUD_POINT: u8 = 0x03;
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
        _ => Err(HudError::UnknownMsg),
    }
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
        })
    }
}

/// The least time between two `HUD_STATE` sends to the arena.
pub const MIN_GAP_MS: u64 = 100;
/// The most time between two, while there is a state.
pub const REFRESH_MS: u64 = 5000;

/// When an arena's `HUD_STATE` goes to whom: on change at most every
/// [`MIN_GAP_MS`], at least every [`REFRESH_MS`], and to a pack holder who
/// hasn't had the current state (one who just entered or loaded the pack)
/// at the next check.
#[derive(Debug)]
pub struct Feed<P> {
    state: Option<Vec<u8>>,
    owner: String,
    changed: bool,
    last: Option<u64>,
    sent: std::collections::HashSet<P>,
}

impl<P> Default for Feed<P> {
    fn default() -> Self {
        Self {
            state: None,
            owner: String::new(),
            changed: false,
            last: None,
            sent: std::collections::HashSet::new(),
        }
    }
}

impl<P: Copy + Eq + std::hash::Hash> Feed<P> {
    /// The `HUD_STATE` payload `owner` set. The same bytes again are no
    /// change.
    pub fn set(&mut self, owner: &str, payload: Vec<u8>) {
        if self.state.as_deref() != Some(&payload[..]) {
            self.state = Some(payload);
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

    /// Whether there is a state to send.
    pub fn is_empty(&self) -> bool {
        self.state.is_none()
    }

    /// The state and who gets it at `now_ms`, out of the arena's pack
    /// `holders`; `None` when nobody does.
    pub fn due(&mut self, now_ms: u64, holders: &[P]) -> Option<(Vec<u8>, Vec<P>)> {
        let state = self.state.as_ref()?;
        let gap = self.last.map_or(u64::MAX, |l| now_ms.saturating_sub(l));
        let to: Vec<P> = if (self.changed && gap >= MIN_GAP_MS) || gap >= REFRESH_MS {
            self.changed = false;
            self.last = Some(now_ms);
            self.sent = holders.iter().copied().collect();
            holders.to_vec()
        } else {
            self.sent.retain(|p| holders.contains(p));
            let new: Vec<P> = holders
                .iter()
                .copied()
                .filter(|p| !self.sent.contains(p))
                .collect();
            self.sent.extend(new.iter().copied());
            new
        };
        (!to.is_empty()).then(|| (state.clone(), to))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(round: u16) -> Vec<u8> {
        State {
            round,
            ..State::default()
        }
        .encode()
    }

    #[test]
    fn changes_go_at_most_ten_a_second() {
        let mut f = Feed::<u16>::default();
        assert_eq!(f.due(0, &[1]), None);
        f.set("m", st(1));
        assert_eq!(f.due(0, &[1]), Some((st(1), vec![1])));
        f.set("m", st(2));
        assert_eq!(f.due(50, &[1]), None);
        assert_eq!(f.due(100, &[1]), Some((st(2), vec![1])));
        // the same state again is no change
        f.set("m", st(2));
        assert_eq!(f.due(300, &[1]), None);
    }

    #[test]
    fn the_state_is_refreshed_every_five_seconds() {
        let mut f = Feed::<u16>::default();
        f.set("m", st(1));
        assert!(f.due(0, &[1, 2]).is_some());
        assert_eq!(f.due(4999, &[1, 2]), None);
        assert_eq!(f.due(5000, &[1, 2]), Some((st(1), vec![1, 2])));
    }

    #[test]
    fn a_new_holder_gets_the_state_at_once() {
        let mut f = Feed::<u16>::default();
        f.set("m", st(1));
        assert!(f.due(0, &[1]).is_some());
        assert_eq!(f.due(10, &[1, 2]), Some((st(1), vec![2])));
        assert_eq!(f.due(20, &[1, 2]), None);
        // one who left and came back gets it again
        assert_eq!(f.due(30, &[1]), None);
        assert_eq!(f.due(40, &[1, 2]), Some((st(1), vec![2])));
    }

    #[test]
    fn only_the_owner_drops_the_state() {
        let mut f = Feed::<u16>::default();
        f.set("a", st(1));
        assert!(!f.drop_owner("b"));
        assert!(f.drop_owner("a"));
        assert!(f.is_empty());
        assert_eq!(f.due(0, &[1]), None);
    }
}
