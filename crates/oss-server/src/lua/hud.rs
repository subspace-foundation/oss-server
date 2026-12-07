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
