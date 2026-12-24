//! Owner timers (zone-link 0.32.0): an arena's named countdowns, what
//! `set_arena_timers` accepts, and how they run.
//!
//! This is the zone's side without the game. [`parse`] and [`check`] are
//! the shape (`bad_request`) and value (`bad_timer`) rules of a timer list;
//! [`Run`] is one arena's timers as they run, a pure state machine that
//! turns triggers and the passing of time into [`Effect`]s, so the order
//! the spec gives (restart, then stop, then start; running out one at a
//! time in list order) is tested without a zone. `modules::arenaown`
//! carries the effects out: `HUD_TIMER`, arena messages, banners and flag
//! resets.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The timer ops, in the order of the spec's headings.
pub const OPS: &[&str] = &["get_arena_timers", "set_arena_timers"];

/// The most timers a `set_arena_timers` may give, and the highest
/// `TimersMax`.
pub const MAX_TIMERS: usize = 16;
/// `TimersMax`'s default.
pub const TIMERS_MAX_DEFAULT: u64 = 8;
/// The longest timer, in seconds.
pub const MAX_SECONDS: u64 = 86_400;
/// The most triggers in one of a timer's `start`, `stop` and `restart`.
pub const MAX_TRIGGERS: usize = 8;
/// The most `on_end` actions.
pub const MAX_ACTIONS: usize = 4;
/// The longest id, and the longest label in bytes.
pub const MAX_ID: usize = 32;
/// The longest label, in bytes of UTF-8.
pub const MAX_LABEL: usize = 32;
/// The longest `message` text, in characters.
pub const MAX_MESSAGE: usize = 200;
/// The longest `banner` text, in bytes of UTF-8.
pub const MAX_BANNER: usize = 64;
/// How far `dx` and `dy` reach from the anchor.
pub const MAX_OFFSET: i64 = 1000;
/// The highest `team`.
pub const MAX_TEAM: u64 = 9999;
/// How long a `banner` action's banner shows, as `hud.banner` does by
/// default.
pub const BANNER_MS: u16 = 3000;

/// The anchors, in `HUD_TIMER`'s numbering.
pub const ANCHORS: [&str; 9] = ["tl", "tc", "tr", "ml", "mc", "mr", "bl", "bc", "br"];
/// The looks, in `HUD_TIMER`'s numbering.
pub const LOOKS: [&str; 2] = ["clock", "bar"];
/// The banner styles an action may use.
pub const BANNER_STYLES: [&str; 3] = ["info", "win", "alert"];
/// The triggers that are not a timer's end.
pub const TRIGGERS: [&str; 5] = ["set", "occupied", "empty", "flag_win", "ball_goal"];

/// Where the HUD's timer panel starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    /// One of [`ANCHORS`].
    pub anchor: String,
    /// −1000 to 1000.
    pub dx: i16,
    /// −1000 to 1000.
    pub dy: i16,
}

impl Default for Place {
    fn default() -> Self {
        Self {
            anchor: "tc".into(),
            dx: 0,
            dy: 0,
        }
    }
}

/// What a timer does when it runs out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// An arena message.
    Message {
        /// 1–200 characters.
        text: String,
    },
    /// A `HUD_BANNER`, or its text as an arena message to players without
    /// the pack.
    Banner {
        /// One of [`BANNER_STYLES`].
        style: String,
        /// 1–64 bytes.
        text: String,
    },
    /// Starts the idle timer of that id.
    Start {
        /// A timer of the same list.
        timer: String,
    },
    /// Ends the arena's own flag game with no winner.
    ResetFlags,
}

/// One timer, with every member (defaults filled in): what
/// `get_arena_timers` answers and the zone keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Timer {
    pub id: String,
    pub label: String,
    pub seconds: u32,
    pub place: Place,
    /// One of [`LOOKS`].
    pub look: String,
    /// `#` and six lower-case hex digits.
    pub colour: String,
    /// Only that team sees it; `None` for everyone.
    pub team: Option<u16>,
    pub start: Vec<String>,
    pub stop: Vec<String>,
    pub restart: Vec<String>,
    pub on_end: Vec<Action>,
}

impl Timer {
    /// Its anchor's number in `HUD_TIMER`.
    pub fn anchor(&self) -> u8 {
        ANCHORS
            .iter()
            .position(|a| *a == self.place.anchor)
            .unwrap_or(1) as u8
    }

    /// Its look's number in `HUD_TIMER`.
    pub fn look_code(&self) -> u8 {
        u8::from(self.look == "bar")
    }

    /// Its colour as red, green and blue.
    pub fn rgb(&self) -> [u8; 3] {
        let hex = |i: usize| {
            self.colour
                .get(i..i + 2)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
                .unwrap_or(0xff)
        };
        [hex(1), hex(3), hex(5)]
    }

    /// Its length in milliseconds.
    pub fn total_ms(&self) -> u64 {
        u64::from(self.seconds) * 1000
    }
}

// ---- the shape: bad_request ------------------------------------------------

fn all_strings(v: &Value) -> bool {
    v.as_array().is_some_and(|a| a.iter().all(Value::is_string))
}

fn place_shape(v: &Value) -> bool {
    let Some(o) = v.as_object() else {
        return false;
    };
    o.iter().all(|(k, v)| match k.as_str() {
        "anchor" => v.is_string(),
        "dx" | "dy" => v.is_number(),
        _ => false,
    })
}

fn action_shape(v: &Value) -> bool {
    let Some(o) = v.as_object() else {
        return false;
    };
    let Some(kind) = o.get("do").and_then(Value::as_str) else {
        return false;
    };
    let has = |names: &[&str]| {
        o.len() == names.len() + 1
            && names
                .iter()
                .all(|n| o.get(*n).is_some_and(Value::is_string))
    };
    match kind {
        "message" => has(&["text"]),
        "banner" => has(&["style", "text"]),
        "start" => has(&["timer"]),
        "reset_flags" => o.len() == 1,
        // an unknown kind is bad_timer whatever else it holds
        _ => true,
    }
}

fn timer_shape(v: &Value) -> bool {
    let Some(o) = v.as_object() else {
        return false;
    };
    if !["id", "label", "seconds"]
        .iter()
        .all(|k| o.contains_key(*k))
    {
        return false;
    }
    o.iter().all(|(k, v)| match k.as_str() {
        "id" | "label" | "look" | "colour" => v.is_string(),
        "seconds" => v.is_number(),
        "place" => place_shape(v),
        "team" => v.is_null() || v.is_number(),
        "start" | "stop" | "restart" => all_strings(v),
        "on_end" => v.as_array().is_some_and(|a| a.iter().all(action_shape)),
        _ => false,
    })
}

/// `set_arena_timers`' `timers` when it has the shape of a timer list (at
/// most 16 objects, each with only a timer's members, of their JSON
/// types); `None` is `bad_request`.
pub fn parse(v: &Value) -> Option<Vec<Map<String, Value>>> {
    let list = v.as_array()?;
    if list.len() > MAX_TIMERS || !list.iter().all(timer_shape) {
        return None;
    }
    Some(list.iter().filter_map(|t| t.as_object().cloned()).collect())
}

// ---- the values: bad_timer -------------------------------------------------

/// A timer that breaks the rules: its place in the list from 0, and the
/// first member in the table's order that breaks them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadTimer {
    pub index: usize,
    pub field: &'static str,
}

/// Whether `s` is an id: 1–32 of `a`–`z`, `0`–`9`, `_` and `-`.
pub fn is_id(s: &str) -> bool {
    (1..=MAX_ID).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// A label or banner text: 1–`max` bytes of UTF-8, no control character,
/// and (since 0.36.0) a character that is not white space.
fn short_text(s: &str, max: usize) -> bool {
    (1..=max).contains(&s.len()) && !s.chars().any(char::is_control) && !blank(s)
}

/// Made only of white space (Unicode's `White_Space`).
fn blank(s: &str) -> bool {
    s.chars().all(char::is_whitespace)
}

/// A whole number from `lo` to `hi`; a fraction or anything else is not.
fn whole(v: &Value, lo: i64, hi: i64) -> Option<i64> {
    let n = match v {
        Value::Number(n) => n.as_i64().or_else(|| {
            n.as_f64()
                .filter(|f| f.fract() == 0.0 && f.abs() < 1e15)
                .map(|f| f as i64)
        })?,
        _ => return None,
    };
    (lo..=hi).contains(&n).then_some(n)
}

fn is_colour(s: &str) -> bool {
    s.len() == 7
        && s.starts_with('#')
        && s[1..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn place_of(v: Option<&Value>) -> Option<Place> {
    let mut p = Place::default();
    let Some(o) = v.and_then(Value::as_object) else {
        return Some(p);
    };
    if let Some(a) = o.get("anchor") {
        let a = a.as_str()?;
        if !ANCHORS.contains(&a) {
            return None;
        }
        p.anchor = a.to_owned();
    }
    for (k, slot) in [("dx", &mut p.dx), ("dy", &mut p.dy)] {
        if let Some(d) = o.get(k) {
            *slot = whole(d, -MAX_OFFSET, MAX_OFFSET)? as i16;
        }
    }
    Some(p)
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn action_of(v: &Value, ids: &[&str]) -> Option<Action> {
    let o = v.as_object()?;
    let text = |k: &str| {
        o.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    match o.get("do").and_then(Value::as_str)? {
        "message" => {
            let t = text("text");
            let n = t.chars().count();
            ((1..=MAX_MESSAGE).contains(&n) && !t.chars().any(char::is_control) && !blank(&t))
                .then_some(Action::Message { text: t })
        }
        "banner" => {
            let (style, t) = (text("style"), text("text"));
            (BANNER_STYLES.contains(&style.as_str()) && short_text(&t, MAX_BANNER))
                .then_some(Action::Banner { style, text: t })
        }
        "start" => {
            let t = text("timer");
            ids.contains(&t.as_str())
                .then_some(Action::Start { timer: t })
        }
        "reset_flags" => Some(Action::ResetFlags),
        _ => None,
    }
}

/// Checks one timer of `ids`' list; the first member in the table's order
/// that breaks the rules is the error. `earlier` are the ids before it.
fn check_one(
    t: &Map<String, Value>,
    ids: &[&str],
    earlier: &[&str],
) -> Result<Timer, &'static str> {
    let s = |k: &str| t.get(k).and_then(Value::as_str).unwrap_or_default();
    let id = s("id");
    if !is_id(id) || earlier.contains(&id) {
        return Err("id");
    }
    let label = s("label");
    if !short_text(label, MAX_LABEL) {
        return Err("label");
    }
    let seconds = t
        .get("seconds")
        .and_then(|v| whole(v, 1, MAX_SECONDS as i64))
        .ok_or("seconds")? as u32;
    let place = place_of(t.get("place")).ok_or("place")?;
    let look = t.get("look").and_then(Value::as_str).unwrap_or("clock");
    if !LOOKS.contains(&look) {
        return Err("look");
    }
    let colour = t.get("colour").and_then(Value::as_str).unwrap_or("#ffffff");
    if !is_colour(colour) {
        return Err("colour");
    }
    let team = match t.get("team") {
        None | Some(Value::Null) => None,
        Some(v) => Some(whole(v, 0, MAX_TEAM as i64).ok_or("team")? as u16),
    };
    // each trigger list: a known trigger, at most 8, and none in two lists
    // or twice in one (the list where it comes again is the error)
    let mut seen: Vec<String> = Vec::new();
    let mut lists: Vec<Vec<String>> = Vec::new();
    for field in ["start", "stop", "restart"] {
        let list = match t.get(field) {
            None if field == "start" => vec!["set".to_owned()],
            v => strings(v),
        };
        if list.len() > MAX_TRIGGERS {
            return Err(field);
        }
        for tr in &list {
            let known = TRIGGERS.contains(&tr.as_str())
                || tr.strip_prefix("end:").is_some_and(|i| ids.contains(&i));
            if !known || seen.contains(tr) {
                return Err(field);
            }
            seen.push(tr.clone());
        }
        lists.push(list);
    }
    let raw = t
        .get("on_end")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if raw.len() > MAX_ACTIONS {
        return Err("on_end");
    }
    let on_end = raw
        .iter()
        .map(|a| action_of(a, ids))
        .collect::<Option<Vec<_>>>()
        .ok_or("on_end")?;
    let restart = lists.pop().unwrap_or_default();
    let stop = lists.pop().unwrap_or_default();
    let start = lists.pop().unwrap_or_default();
    Ok(Timer {
        id: id.to_owned(),
        label: label.to_owned(),
        seconds,
        place,
        look: look.to_owned(),
        colour: colour.to_owned(),
        team,
        start,
        stop,
        restart,
        on_end,
    })
}

/// The timers of a list [`parse`] accepted, each with every member, or the
/// first that breaks the rules of Timers.
pub fn check(list: &[Map<String, Value>]) -> Result<Vec<Timer>, BadTimer> {
    let ids: Vec<&str> = list
        .iter()
        .map(|t| t.get("id").and_then(Value::as_str).unwrap_or_default())
        .collect();
    list.iter()
        .enumerate()
        .map(|(index, t)| {
            check_one(t, &ids, &ids[..index]).map_err(|field| BadTimer { index, field })
        })
        .collect()
}

/// Whether timers the zone kept still keep every rule (a file edited by
/// hand, say): the zone runs only those that do.
pub fn valid(timers: &[Timer]) -> bool {
    let Ok(v) = serde_json::to_value(timers) else {
        return false;
    };
    timers.len() <= MAX_TIMERS
        && parse(&v)
            .and_then(|l| check(&l).ok())
            .is_some_and(|c| c == timers)
}

// ---- running ---------------------------------------------------------------

/// Something that happens in the arena that timers start, stop and restart
/// on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trigger {
    /// The timers were set, or the arena was loaded.
    Set,
    /// A player entered the empty arena.
    Occupied,
    /// The last player left it.
    Empty,
    /// A team won the arena's own flag game.
    FlagWin,
    /// A goal was scored.
    BallGoal,
    /// The timer of that id ran out.
    End(String),
}

impl Trigger {
    fn word(&self) -> String {
        match self {
            Self::Set => "set".into(),
            Self::Occupied => "occupied".into(),
            Self::Empty => "empty".into(),
            Self::FlagWin => "flag_win".into(),
            Self::BallGoal => "ball_goal".into(),
            Self::End(id) => format!("end:{id}"),
        }
    }
}

/// What running timers ask the zone to do, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// The timer at this place in the list started: send its `set`.
    Show(usize),
    /// It became idle: send its `clear`.
    Clear(usize),
    /// It ran out: tell its players without the pack.
    RanOut(usize),
    /// An arena message, to a team or everyone.
    Message { team: Option<u16>, text: String },
    /// A banner, to a team or everyone.
    Banner {
        team: Option<u16>,
        style: String,
        text: String,
    },
    /// End the arena's own flag game with no winner.
    ResetFlags,
}

/// One arena's timers as they run: each idle, or running until a moment
/// in milliseconds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Run {
    timers: Vec<Timer>,
    ends: Vec<Option<u64>>,
}

impl Run {
    /// The arena's timers, all idle.
    pub fn new(timers: Vec<Timer>) -> Self {
        let ends = vec![None; timers.len()];
        Self { timers, ends }
    }

    /// The timers, in order.
    pub fn timers(&self) -> &[Timer] {
        &self.timers
    }

    /// When the timer at `i` runs out, if it is running.
    pub fn end(&self, i: usize) -> Option<u64> {
        self.ends.get(i).copied().flatten()
    }

    /// The running timers' places, in order.
    pub fn running(&self) -> impl Iterator<Item = usize> + '_ {
        self.ends
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.map(|_| i))
    }

    fn begin(&mut self, i: usize, at: u64, out: &mut Vec<Effect>) {
        self.ends[i] = Some(at + self.timers[i].total_ms());
        out.push(Effect::Show(i));
    }

    /// Every running timer becomes idle: a `clear` for each.
    pub fn stop_all(&mut self) -> Vec<Effect> {
        let mut out = Vec::new();
        for i in 0..self.ends.len() {
            if self.ends[i].take().is_some() {
                out.push(Effect::Clear(i));
            }
        }
        out
    }

    /// `t` happens at `at`: in list order, a timer whose `restart` has it
    /// starts again; otherwise one whose `stop` has it becomes idle, and
    /// one whose `start` has it starts if it is idle.
    pub fn trigger(&mut self, t: &Trigger, at: u64) -> Vec<Effect> {
        let mut out = Vec::new();
        self.happen(t, at, &mut out);
        out
    }

    fn happen(&mut self, t: &Trigger, at: u64, out: &mut Vec<Effect>) {
        let w = t.word();
        for i in 0..self.timers.len() {
            let has = |l: &[String]| l.contains(&w);
            if has(&self.timers[i].restart) {
                self.begin(i, at, out);
            } else if has(&self.timers[i].stop) {
                if self.ends[i].take().is_some() {
                    out.push(Effect::Clear(i));
                }
            } else if has(&self.timers[i].start) && self.ends[i].is_none() {
                self.begin(i, at, out);
            }
        }
    }

    /// The time is `now`: each timer that has reached 0 runs out, the
    /// earliest first and those that reach 0 at the same moment in list
    /// order, each with its `end:` trigger carried out before the next
    /// runs out. One that a trigger meanwhile restarted or stopped does not
    /// run out.
    pub fn tick(&mut self, now: u64) -> Vec<Effect> {
        let mut out = Vec::new();
        while let Some((i, at)) = self
            .ends
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.filter(|&e| e <= now).map(|e| (i, e)))
            .min_by_key(|&(i, e)| (e, i))
        {
            self.run_out(i, at, &mut out);
        }
        out
    }

    fn run_out(&mut self, i: usize, at: u64, out: &mut Vec<Effect>) {
        let team = self.timers[i].team;
        for a in self.timers[i].on_end.clone() {
            match a {
                Action::Message { text } => out.push(Effect::Message { team, text }),
                Action::Banner { style, text } => out.push(Effect::Banner { team, style, text }),
                Action::Start { timer } => {
                    // a start action is not a trigger: it starts an idle
                    // timer, as a start trigger would
                    if let Some(j) = self.timers.iter().position(|t| t.id == timer)
                        && self.ends[j].is_none()
                    {
                        self.begin(j, at, out);
                    }
                }
                Action::ResetFlags => out.push(Effect::ResetFlags),
            }
        }
        self.ends[i] = None;
        out.push(Effect::Clear(i));
        out.push(Effect::RanOut(i));
        let id = self.timers[i].id.clone();
        self.happen(&Trigger::End(id), at, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn timers(v: Value) -> Vec<Timer> {
        check(&parse(&v).expect("shape")).expect("values")
    }

    fn bad(v: Value) -> BadTimer {
        check(&parse(&v).expect("shape")).expect_err("bad_timer")
    }

    #[test]
    fn defaults_fill_every_member() {
        let t = timers(json!([{"id": "round", "label": "Round", "seconds": 600}]));
        assert_eq!(
            serde_json::to_value(&t).expect("json"),
            json!([{
                "id": "round", "label": "Round", "seconds": 600,
                "place": {"anchor": "tc", "dx": 0, "dy": 0}, "look": "clock",
                "colour": "#ffffff", "team": null, "start": ["set"], "stop": [],
                "restart": [], "on_end": []
            }])
        );
        assert!(valid(&t));
    }

    #[test]
    fn shapes_that_are_bad_requests() {
        for v in [
            json!("x"),
            json!(["round"]),
            json!([{"id": "a", "label": "A"}]),
            json!([{"id": "a", "label": "A", "seconds": "6"}]),
            json!([{"id": "a", "label": "A", "seconds": 6, "sound": 1}]),
            json!([{"id": "a", "label": "A", "seconds": 6, "place": {"dx": "5"}}]),
            json!([{"id": "a", "label": "A", "seconds": 6, "place": {"scale": 2}}]),
            json!([{"id": "a", "label": "A", "seconds": 6, "start": [5]}]),
            json!([{"id": "a", "label": "A", "seconds": 6, "on_end": [{"do": "message"}]}]),
            json!([{"id": "a", "label": "A", "seconds": 6, "on_end": [{"do": 5}]}]),
            json!([{"id": "a", "label": "A", "seconds": 6, "on_end": [{"text": "x"}]}]),
            json!([{"id": "a", "label": "A", "seconds": 6,
                "on_end": [{"do": "start", "timer": "a", "delay": 5}]}]),
            json!([{"id": "a", "label": "A", "seconds": 6, "team": "1"}]),
        ] {
            assert!(parse(&v).is_none(), "{v}");
        }
        let seventeen: Vec<Value> = (0..17)
            .map(|i| json!({"id": format!("t{i}"), "label": "R", "seconds": 6}))
            .collect();
        assert!(parse(&Value::Array(seventeen)).is_none());
        // an unknown kind of action is a value, not a shape
        let v =
            json!([{"id": "a", "label": "A", "seconds": 6, "on_end": [{"do": "explode", "x": 1}]}]);
        assert_eq!(
            bad(v),
            BadTimer {
                index: 0,
                field: "on_end"
            }
        );
    }

    #[test]
    fn the_first_member_that_breaks_the_rules_is_named() {
        let one = |extra: Value| {
            let mut t = json!({"id": "round", "label": "Round", "seconds": 600});
            for (k, v) in extra.as_object().expect("object") {
                t[k] = v.clone();
            }
            bad(json!([t])).field
        };
        assert_eq!(one(json!({"id": "Round"})), "id");
        assert_eq!(one(json!({"id": "a".repeat(33)})), "id");
        assert_eq!(one(json!({"label": "é".repeat(17)})), "label");
        assert_eq!(one(json!({"label": "R\n2"})), "label");
        assert_eq!(one(json!({"label": "\u{3000} "})), "label");
        assert_eq!(one(json!({"seconds": 0})), "seconds");
        assert_eq!(one(json!({"seconds": 1.5})), "seconds");
        assert_eq!(one(json!({"seconds": 86401})), "seconds");
        assert_eq!(one(json!({"place": {"anchor": "top"}})), "place");
        assert_eq!(one(json!({"place": {"dx": 1001}})), "place");
        assert_eq!(one(json!({"look": "ring"})), "look");
        assert_eq!(one(json!({"colour": "#FFC83C"})), "colour");
        assert_eq!(one(json!({"team": 10000})), "team");
        assert_eq!(one(json!({"start": ["round_end"]})), "start");
        assert_eq!(one(json!({"restart": ["end:wave"]})), "restart");
        assert_eq!(
            one(json!({"start": ["occupied"], "stop": ["occupied"]})),
            "stop"
        );
        assert_eq!(one(json!({"start": ["set", "set"]})), "start");
        let five = Value::Array(vec![json!({"do": "reset_flags"}); 5]);
        assert_eq!(one(json!({"on_end": five})), "on_end");
        assert_eq!(
            one(json!({"on_end": [{"do": "banner", "style": "boss", "text": "B"}]})),
            "on_end"
        );
        assert_eq!(
            one(json!({"on_end": [{"do": "message", "text": "x".repeat(201)}]})),
            "on_end"
        );
        assert_eq!(
            one(json!({"on_end": [{"do": "message", "text": "  "}]})),
            "on_end"
        );
        assert_eq!(
            one(json!({"on_end": [{"do": "start", "timer": "wave"}]})),
            "on_end"
        );
        // the order is the table's: id before seconds before look
        assert_eq!(one(json!({"seconds": 0, "look": "ring"})), "seconds");
        // a timer's own end is allowed, so a timer may repeat
        assert!(
            check(
                &parse(&json!([{"id": "r", "label": "R", "seconds": 5, "restart": ["end:r"]}]))
                    .expect("shape")
            )
            .is_ok()
        );
        // a repeated id is the later timer's
        assert_eq!(
            bad(
                json!([{"id": "r", "label": "R", "seconds": 5}, {"id": "r", "label": "R", "seconds": 5}])
            ),
            BadTimer {
                index: 1,
                field: "id"
            }
        );
        // white space around other text is kept
        let t = timers(json!([{"id": "r", "label": " Next ", "seconds": 5}]));
        assert_eq!(t[0].label, " Next ");
    }

    fn run(v: Value) -> Run {
        Run::new(timers(v))
    }

    #[test]
    fn triggers_restart_then_stop_then_start() {
        let mut r = run(json!([
            {"id": "a", "label": "A", "seconds": 10, "start": ["occupied"], "stop": ["empty"]},
            {"id": "b", "label": "B", "seconds": 5, "start": ["set"], "restart": ["ball_goal"]},
        ]));
        assert_eq!(r.trigger(&Trigger::Set, 0), vec![Effect::Show(1)]);
        // a running timer goes on when its start trigger happens again
        assert_eq!(r.trigger(&Trigger::Set, 1000), vec![]);
        assert_eq!(r.end(1), Some(5000));
        assert_eq!(r.trigger(&Trigger::Occupied, 1000), vec![Effect::Show(0)]);
        assert_eq!(r.trigger(&Trigger::BallGoal, 2000), vec![Effect::Show(1)]);
        assert_eq!(r.end(1), Some(7000), "restarted from its full length");
        assert_eq!(r.trigger(&Trigger::Empty, 3000), vec![Effect::Clear(0)]);
        assert_eq!(r.trigger(&Trigger::Empty, 3000), vec![], "already idle");
    }

    #[test]
    fn running_out_acts_then_idles_then_ends() {
        let mut r = run(json!([
            {"id": "wave", "label": "Next wave", "seconds": 2, "team": 1,
             "on_end": [{"do": "message", "text": "Go"}, {"do": "start", "timer": "rest"},
                        {"do": "reset_flags"}, {"do": "banner", "style": "win", "text": "W"}]},
            {"id": "rest", "label": "Rest", "seconds": 3, "start": []},
            {"id": "after", "label": "After", "seconds": 1, "start": ["end:wave"]},
        ]));
        assert_eq!(r.trigger(&Trigger::Set, 0), vec![Effect::Show(0)]);
        assert_eq!(r.tick(1999), vec![]);
        assert_eq!(
            r.tick(2050),
            vec![
                Effect::Message {
                    team: Some(1),
                    text: "Go".into()
                },
                Effect::Show(1),
                Effect::ResetFlags,
                Effect::Banner {
                    team: Some(1),
                    style: "win".into(),
                    text: "W".into()
                },
                Effect::Clear(0),
                Effect::RanOut(0),
                Effect::Show(2),
            ]
        );
        // started from the moment it ran out, not from the tick
        assert_eq!(r.end(1), Some(5000));
        assert_eq!(r.end(2), Some(3000));
    }

    #[test]
    fn a_timer_that_restarts_on_its_own_end_repeats() {
        let mut r = run(json!([{"id": "r", "label": "R", "seconds": 1, "restart": ["end:r"]}]));
        r.trigger(&Trigger::Set, 0);
        let e = r.tick(3500);
        let ran: Vec<_> = e
            .iter()
            .filter(|x| matches!(x, Effect::RanOut(0)))
            .collect();
        assert_eq!(ran.len(), 3, "{e:?}");
        assert_eq!(r.end(0), Some(4000));
    }

    #[test]
    fn simultaneous_ends_go_in_list_order_and_a_restarted_one_waits() {
        let mut r = run(json!([
            {"id": "a", "label": "A", "seconds": 5},
            {"id": "b", "label": "B", "seconds": 5, "restart": ["end:a"]},
            {"id": "c", "label": "C", "seconds": 5, "stop": ["end:a"]},
        ]));
        r.trigger(&Trigger::Set, 0);
        let e = r.tick(5000);
        assert_eq!(
            e,
            vec![
                Effect::Clear(0),
                Effect::RanOut(0),
                Effect::Show(1),
                Effect::Clear(2),
            ]
        );
        assert_eq!(r.end(1), Some(10_000));
        assert_eq!(r.end(2), None);
    }

    #[test]
    fn stop_all_clears_only_running_timers() {
        let mut r = run(json!([
            {"id": "a", "label": "A", "seconds": 5},
            {"id": "b", "label": "B", "seconds": 5, "start": []},
        ]));
        r.trigger(&Trigger::Set, 0);
        assert_eq!(r.stop_all(), vec![Effect::Clear(0)]);
        assert_eq!(r.running().count(), 0);
    }

    #[test]
    fn colours_anchors_and_looks_in_hud_timer_numbers() {
        let t = timers(
            json!([{"id": "w", "label": "W", "seconds": 5, "colour": "#ffc83c",
            "place": {"anchor": "br"}, "look": "bar"}]),
        );
        assert_eq!(t[0].rgb(), [0xff, 0xc8, 0x3c]);
        assert_eq!(t[0].anchor(), 8);
        assert_eq!(t[0].look_code(), 1);
    }
}
