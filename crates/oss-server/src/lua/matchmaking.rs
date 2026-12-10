//! `mm` (lua-server-api 0.8.0): a module as a matchmaking game mode.
//!
//! A module whose manifest lists `"matchmaking"` in `uses`, in a zone that
//! runs matchmaking and doesn't withhold it, gets `mm`. `mm.play` makes it the
//! mode for a match type; the zone then calls its callbacks for each match of
//! that type ([`Engine::mm_start`], [`Engine::mm_event`]) and the module
//! scores and ends them with `mm.score`, `mm.lives` and `mm.finish`.
//!
//! A match is the module's *running* match from `on_start` until it ends.
//! Whatever goes wrong on the module's side (a callback that fails, a reload,
//! the module disabled or stopped) ends its matches as unrated draws, so a
//! broken mode never keeps players in a match: each end is an
//! [`Out::MmEnd`], which the zone applies like any match end.

use std::collections::BTreeSet;

use oss_sandbox::mlua::{self, Function, Lua, MultiValue, Table, Value as LuaValue};
use oss_sandbox::{ErrorClass, Host, Value, limit};

use super::api::{Out, ServerApi, integer, record, runtime};
use super::engine::{Engine, Step, step};

/// Where a version keeps each type's handlers: type → handlers table.
const MODES: &str = "oss.server.mm";
/// The most types one module plays.
pub const MAX_TYPES: usize = 4;
/// The callbacks `mm.play` takes.
pub const CALLBACKS: [&str; 9] = [
    "on_start",
    "on_return",
    "on_lagout",
    "on_slot_open",
    "on_sub",
    "on_tick",
    "on_time_up",
    "decided",
    "on_end",
];
/// The highest match id.
pub const MAX_ID: i64 = 4_294_967_294;
/// The highest frequency a match call takes.
pub const MAX_FREQ: i64 = 9999;
/// The highest player id a match call takes.
pub const MAX_PID: i64 = 65_534;

/// A match as the zone starts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchStart {
    /// The match id, 1–4294967294.
    pub id: u32,
    /// Its match type.
    pub ty: String,
    /// The arena it is played in.
    pub arena: String,
    /// Seconds until the time limit, if the queue has one.
    pub time_limit: Option<u64>,
    /// The teams in order: frequency and player ids.
    pub teams: Vec<(u16, Vec<u16>)>,
}

/// Something that happened to a running match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MmEvent {
    /// `pid` came back to their slot.
    Return(u16),
    /// `name` lagged out of their slot on `freq`.
    Lagout(u16, String),
    /// `name`'s slot on `freq` is offered to substitutes.
    SlotOpen(u16, String),
    /// `pid` took the slot on `freq` that `replaced` (a name) held.
    Sub {
        /// The team.
        freq: u16,
        /// The name of the player who held it.
        replaced: String,
        /// The substitute.
        pid: u16,
    },
    /// A second of play.
    Tick,
    /// The time limit ran out.
    TimeUp,
    /// Whether the outcome is settled.
    Decided,
}

/// A running match, as the module's calls check it.
#[derive(Debug, Clone)]
struct Running {
    id: u32,
    ty: String,
    teams: Vec<(u16, Vec<u16>)>,
    /// The name of each slot's player, as far as the module saw them: a
    /// player who left the arena is still known by name for `on_sub`.
    names: Vec<(u16, String)>,
}

/// The module's matchmaking, shared by its versions.
#[derive(Debug, Default)]
pub struct MmState {
    /// Its manifest lists `"matchmaking"` in `uses`.
    pub asked: bool,
    /// The zone runs matchmaking and doesn't withhold it from the module.
    pub granted: bool,
    /// The match types the zone has that the module doesn't play.
    pub taken: BTreeSet<String>,
    /// Its running matches, in the order they started.
    matches: Vec<Running>,
    /// Matches that ended during the current call, for `on_end` once it
    /// returns.
    ended: Vec<(u32, String, Option<u16>, &'static str)>,
}

impl MmState {
    /// The module's running matches, in the order they started.
    pub fn running(&self) -> Vec<u32> {
        self.matches.iter().map(|m| m.id).collect()
    }

    /// Ends match `id` if it runs: the end to record, and `on_end` is due.
    fn end(
        &mut self,
        id: u32,
        winner: Option<u16>,
        reason: &'static str,
        rated: bool,
    ) -> Option<Out> {
        let i = self.matches.iter().position(|m| m.id == id)?;
        let m = self.matches.remove(i);
        self.ended.push((id, m.ty, winner, reason));
        Some(Out::MmEnd {
            id,
            winner,
            reason,
            rated,
        })
    }

    fn get(&self, id: u32) -> Option<&Running> {
        self.matches.iter().find(|m| m.id == id)
    }
}

fn ranged(v: &LuaValue, what: &str, lo: i64, hi: i64) -> mlua::Result<i64> {
    let n = integer(v, what)?;
    if !(lo..=hi).contains(&n) {
        return Err(runtime(format!("{what} must be {lo} to {hi}")));
    }
    Ok(n)
}

fn valid_type(t: &[u8]) -> bool {
    (1..=16).contains(&t.len())
        && t.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

/// Adds `mm`, for a module that asked for it and was given it.
pub(crate) fn install(api: &ServerApi, lua: &Lua, env: &Table, host: &Host) -> mlua::Result<()> {
    let modes = lua.create_table()?;
    lua.set_named_registry_value(MODES, modes.clone())?;
    {
        let s = api.shared.borrow();
        if !(s.mm.asked && s.mm.granted) {
            return Ok(());
        }
    }
    let mm = lua.create_table()?;
    let (v, s) = (api.version.clone(), api.shared.clone());
    mm.raw_set(
        "play",
        lua.create_function(move |lua, (ty, handlers): (LuaValue, LuaValue)| {
            let LuaValue::String(ty) = ty else {
                return Err(runtime("the match type must be a string"));
            };
            let ty = ty.as_bytes().to_vec();
            if !valid_type(&ty) {
                return Err(runtime(
                    "a match type is 1 to 16 lower-case letters, digits, _ or -",
                ));
            }
            let ty = String::from_utf8_lossy(&ty).into_owned();
            let LuaValue::Table(handlers) = handlers else {
                return Err(runtime("the handlers must be a table"));
            };
            let copy = lua.create_table()?;
            let mut names = BTreeSet::new();
            for pair in handlers.pairs::<LuaValue, LuaValue>() {
                let (k, f) = pair?;
                let name = match &k {
                    LuaValue::String(k) => CALLBACKS
                        .iter()
                        .find(|c| k.as_bytes() == c.as_bytes())
                        .copied(),
                    _ => None,
                };
                let Some(name) = name else {
                    return Err(runtime("a handler key must be one of the callbacks"));
                };
                let LuaValue::Function(f) = f else {
                    return Err(runtime(format!("{name} must be a function")));
                };
                copy.raw_set(name, f)?;
                names.insert(name);
            }
            if !names.contains("on_start") {
                return Err(runtime("the handlers must have on_start"));
            }
            if s.borrow().mm.taken.contains(&ty) {
                return Err(runtime(format!("the zone already has the match type {ty}")));
            }
            {
                let mut ver = v.borrow_mut();
                if !ver.mm_types.contains_key(&ty) && ver.mm_types.len() >= MAX_TYPES {
                    return Err(limit(format!(
                        "a module plays at most {MAX_TYPES} match types"
                    )));
                }
                ver.mm_types.insert(ty.clone(), names);
            }
            let modes: Table = lua.named_registry_value(MODES)?;
            modes.raw_set(ty, copy)?;
            Ok(true)
        })?,
    )?;

    let (v, s, h) = (api.version.clone(), api.shared.clone(), host.clone());
    mm.raw_set(
        "score",
        lua.create_function(move |_, (id, freq, n): (LuaValue, LuaValue, LuaValue)| {
            let id = ranged(&id, "the match id", 1, MAX_ID)? as u32;
            let freq = ranged(&freq, "the freq", 0, MAX_FREQ)? as u16;
            let score = ranged(&n, "the score", 0, 65_535)? as u16;
            if !super::game::quota(&s, &h) {
                return Ok(false);
            }
            let ok = s
                .borrow()
                .mm
                .get(id)
                .is_some_and(|m| m.teams.iter().any(|(f, _)| *f == freq));
            if ok {
                record(&v, &h, Out::MmScore { id, freq, score });
            }
            Ok(ok)
        })?,
    )?;

    let (v, s, h) = (api.version.clone(), api.shared.clone(), host.clone());
    mm.raw_set(
        "lives",
        lua.create_function(move |_, (id, pid, n): (LuaValue, LuaValue, LuaValue)| {
            let id = ranged(&id, "the match id", 1, MAX_ID)? as u32;
            let pid = ranged(&pid, "the pid", 0, MAX_PID)? as u16;
            let lives = ranged(&n, "the lives", 0, 255)? as u8;
            if !super::game::quota(&s, &h) {
                return Ok(false);
            }
            let ok = s
                .borrow()
                .mm
                .get(id)
                .is_some_and(|m| m.teams.iter().any(|(_, p)| p.contains(&pid)));
            if ok {
                record(&v, &h, Out::MmLives { id, pid, lives });
            }
            Ok(ok)
        })?,
    )?;

    let (v, s, h) = (api.version.clone(), api.shared.clone(), host.clone());
    mm.raw_set(
        "finish",
        lua.create_function(
            move |_, (id, winner, reason): (LuaValue, LuaValue, LuaValue)| {
                let id = ranged(&id, "the match id", 1, MAX_ID)? as u32;
                let winner = match winner {
                    LuaValue::Nil => None,
                    w => Some(ranged(&w, "the winner", 0, MAX_FREQ)? as u16),
                };
                let reason = match &reason {
                    LuaValue::String(r) => match &*r.as_bytes() {
                        b"decided" => "decided",
                        b"time_limit" => "time_limit",
                        b"forfeit" => "forfeit",
                        _ => {
                            return Err(runtime(
                                "the reason must be decided, time_limit or forfeit",
                            ));
                        }
                    },
                    _ => return Err(runtime("the reason must be a string")),
                };
                if !super::game::quota(&s, &h) {
                    return Ok(false);
                }
                let mut sh = s.borrow_mut();
                let ok = sh
                    .mm
                    .get(id)
                    .is_some_and(|m| winner.is_none_or(|w| m.teams.iter().any(|(f, _)| *f == w)));
                if !ok {
                    return Ok(false);
                }
                let out = sh.mm.end(id, winner, reason, true).expect("checked above");
                drop(sh);
                record(&v, &h, out);
                Ok(true)
            },
        )?,
    )?;
    env.raw_set("mm", mm)
}

/// The match table `on_start` gets: a fresh one, every number an integer.
fn match_table(lua: &Lua, m: &MatchStart) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.raw_set("id", i64::from(m.id))?;
    t.raw_set("type", m.ty.as_str())?;
    t.raw_set("arena", m.arena.as_str())?;
    t.raw_set("time_limit", m.time_limit.map(|s| s as i64))?;
    let teams = lua.create_table()?;
    for (i, (freq, players)) in m.teams.iter().enumerate() {
        let team = lua.create_table()?;
        team.raw_set("freq", i64::from(*freq))?;
        let ps = lua.create_table()?;
        for (j, p) in players.iter().enumerate() {
            ps.raw_set(j + 1, i64::from(*p))?;
        }
        team.raw_set("players", ps)?;
        teams.raw_set(i + 1, team)?;
    }
    t.raw_set("teams", teams)?;
    Ok(t)
}

fn handler(lua: &Lua, ty: &str, name: &str) -> mlua::Result<Function> {
    let modes: Table = lua.named_registry_value(MODES)?;
    let h: Table = modes.raw_get(ty)?;
    h.raw_get(name)
}

/// A callback's arguments, made in the module's state.
enum Args<'a> {
    Start(&'a MatchStart),
    Event(u32, &'a MmEvent),
    End(u32, Option<u16>, &'static str),
}

impl Args<'_> {
    fn build(&self, lua: &Lua) -> mlua::Result<MultiValue> {
        let int = |n: i64| LuaValue::Integer(n);
        let s = |t: &str| lua.create_string(t).map(LuaValue::String);
        Ok(MultiValue::from_vec(match self {
            Args::Start(m) => vec![LuaValue::Table(match_table(lua, m)?)],
            Args::End(id, winner, reason) => vec![
                int(i64::from(*id)),
                winner.map_or(LuaValue::Nil, |w| int(i64::from(w))),
                s(reason)?,
            ],
            Args::Event(id, ev) => {
                let id = int(i64::from(*id));
                match ev {
                    MmEvent::Return(pid) => vec![id, int(i64::from(*pid))],
                    MmEvent::Lagout(f, n) | MmEvent::SlotOpen(f, n) => {
                        vec![id, int(i64::from(*f)), s(n)?]
                    }
                    MmEvent::Sub {
                        freq,
                        replaced,
                        pid,
                    } => vec![
                        id,
                        int(i64::from(*freq)),
                        s(replaced)?,
                        int(i64::from(*pid)),
                    ],
                    MmEvent::Tick | MmEvent::TimeUp | MmEvent::Decided => vec![id],
                }
            }
        }))
    }
}

fn callback_name(ev: &MmEvent) -> &'static str {
    match ev {
        MmEvent::Return(_) => "on_return",
        MmEvent::Lagout(..) => "on_lagout",
        MmEvent::SlotOpen(..) => "on_slot_open",
        MmEvent::Sub { .. } => "on_sub",
        MmEvent::Tick => "on_tick",
        MmEvent::TimeUp => "on_time_up",
        MmEvent::Decided => "decided",
    }
}

impl Engine {
    /// The match types the running version plays (none when it isn't
    /// running).
    pub fn mm_types(&self) -> Vec<String> {
        if !self.is_running() {
            return Vec::new();
        }
        self.script
            .api()
            .version
            .borrow()
            .mm_types
            .keys()
            .cloned()
            .collect()
    }

    /// The module's running matches, in the order they started.
    pub fn mm_running(&self) -> Vec<u32> {
        self.shared.borrow().mm.running()
    }

    /// Play starts for match `m`: it becomes a running match of the module
    /// and `on_start` runs. Nothing happens if the running version doesn't
    /// play its type, or a match with its id runs already.
    pub fn mm_start(&mut self, m: &MatchStart, now_ms: u64) -> Step {
        let plays = self.is_running()
            && self
                .script
                .api()
                .version
                .borrow()
                .mm_types
                .contains_key(&m.ty);
        if !plays || self.shared.borrow().mm.get(m.id).is_some() {
            return Step::values(Vec::new(), Vec::new());
        }
        let mut sh = self.shared.borrow_mut();
        let names = sh
            .players
            .iter()
            .filter(|p| m.teams.iter().any(|(_, ps)| ps.contains(&p.pid)))
            .map(|p| (p.pid, p.name.clone()))
            .collect();
        sh.mm.matches.push(Running {
            id: m.id,
            ty: m.ty.clone(),
            teams: m.teams.clone(),
            names,
        });
        drop(sh);
        self.mm_callback(m.id, &m.ty, "on_start", Args::Start(m), now_ms)
    }

    /// `ev` happened to running match `id`. For [`MmEvent::Decided`] the
    /// values are `[true]` or `[false]`; for the others, none. Nothing
    /// happens for a match that isn't running (and `decided` is no).
    pub fn mm_event(&mut self, id: u32, ev: &MmEvent, now_ms: u64) -> Step {
        let ty = self.shared.borrow().mm.get(id).map(|m| m.ty.clone());
        let (Some(ty), true) = (ty, self.is_running()) else {
            let values = if *ev == MmEvent::Decided {
                vec![Value::Bool(false)]
            } else {
                Vec::new()
            };
            return Step::values(values, Vec::new());
        };
        if let MmEvent::Sub {
            freq,
            replaced,
            pid,
        } = ev
        {
            // the slot moves to the substitute; lives and finish see them
            let mut guard = self.shared.borrow_mut();
            let sh = &mut *guard;
            let new_name = sh
                .players
                .iter()
                .find(|p| p.pid == *pid)
                .map(|p| p.name.clone());
            let in_arena = sh
                .players
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(replaced))
                .map(|p| p.pid);
            if let Some(m) = sh.mm.matches.iter_mut().find(|m| m.id == id) {
                let old = m
                    .names
                    .iter()
                    .find(|(_, n)| n.eq_ignore_ascii_case(replaced))
                    .map(|(p, _)| *p)
                    .or(in_arena);
                if let Some((_, players)) = m.teams.iter_mut().find(|(f, _)| f == freq) {
                    players.retain(|p| Some(*p) != old);
                    if !players.contains(pid) {
                        players.push(*pid);
                    }
                }
                m.names.retain(|(p, _)| Some(*p) != old && p != pid);
                if let Some(n) = new_name {
                    m.names.push((*pid, n));
                }
            }
        }
        self.mm_callback(id, &ty, callback_name(ev), Args::Event(id, ev), now_ms)
    }

    /// The zone ended running match `id` itself (a forfeit, staff): it is
    /// over for the module, and `on_end` runs.
    pub fn mm_zone_end(
        &mut self,
        id: u32,
        winner: Option<u16>,
        reason: &'static str,
        now_ms: u64,
    ) -> Step {
        let out = self.shared.borrow_mut().mm.end(id, winner, reason, false);
        let Some(out) = out else {
            return Step::values(Vec::new(), Vec::new());
        };
        let mut s = Step::values(Vec::new(), vec![out]);
        self.mm_after(&mut s, now_ms);
        s
    }

    /// Runs callback `name` of type `ty` for match `id`, then ends the match
    /// if the callback failed (or, at the time limit, didn't finish it), and
    /// runs the `on_end`s due.
    fn mm_callback(
        &mut self,
        id: u32,
        ty: &str,
        name: &'static str,
        args: Args<'_>,
        now_ms: u64,
    ) -> Step {
        let has = self
            .script
            .api()
            .version
            .borrow()
            .mm_types
            .get(ty)
            .is_some_and(|h| h.contains(name));
        let decided = name == "decided";
        let mut s = if has {
            let outcome = self.script.call_function(now_ms, |lua| {
                Ok((handler(lua, ty, name)?, args.build(lua)?))
            });
            let mut s = step(&self.script, outcome);
            let mut yes = false;
            match &s.result {
                Ok(values) => yes = matches!(values.first(), Some(Value::Bool(true))),
                Err(f) => {
                    if f.class != ErrorClass::Disabled {
                        s.effects.push(Out::HandlerError(f.class));
                    }
                    if !decided {
                        let out = self
                            .shared
                            .borrow_mut()
                            .mm
                            .end(id, None, "cancelled", false);
                        s.effects.extend(out);
                    }
                }
            }
            s.result = Ok(if decided {
                vec![Value::Bool(yes)]
            } else {
                Vec::new()
            });
            s
        } else {
            let values = if decided {
                vec![Value::Bool(false)]
            } else {
                Vec::new()
            };
            Step::values(values, Vec::new())
        };
        if name == "on_time_up" {
            let out = self
                .shared
                .borrow_mut()
                .mm
                .end(id, None, "time_limit", false);
            s.effects.extend(out);
        }
        self.mm_after(&mut s, now_ms);
        s
    }

    /// After a call: if the module was disabled, the rest of its matches
    /// end; otherwise the `on_end`s of the matches that ended run, each as
    /// its own call.
    pub(super) fn mm_after(&mut self, s: &mut Step, now_ms: u64) {
        loop {
            if !self.is_running() {
                s.effects.extend(self.end_all_matches());
                return;
            }
            let next = {
                let mut sh = self.shared.borrow_mut();
                (!sh.mm.ended.is_empty()).then(|| sh.mm.ended.remove(0))
            };
            let Some((id, ty, winner, reason)) = next else {
                return;
            };
            let has = self
                .script
                .api()
                .version
                .borrow()
                .mm_types
                .get(&ty)
                .is_some_and(|h| h.contains("on_end"));
            if !has {
                continue;
            }
            let args = Args::End(id, winner, reason);
            let outcome = self.script.call_function(now_ms, |lua| {
                Ok((handler(lua, &ty, "on_end")?, args.build(lua)?))
            });
            let e = step(&self.script, outcome);
            s.effects.extend(e.effects);
            if let Err(f) = e.result
                && f.class != ErrorClass::Disabled
            {
                s.effects.push(Out::HandlerError(f.class));
            }
        }
    }

    /// Ends every running match as an unrated draw, in start order, with no
    /// callback (a reload, the module disabled or stopped).
    pub(super) fn end_all_matches(&mut self) -> Vec<Out> {
        let mut sh = self.shared.borrow_mut();
        let ids = sh.mm.running();
        let outs = ids
            .into_iter()
            .filter_map(|id| sh.mm.end(id, None, "cancelled", false))
            .collect();
        sh.mm.ended.clear();
        outs
    }
}
