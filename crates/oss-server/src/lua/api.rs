//! The `server` profile of the Lua sandbox: the globals a server module gets
//! on top of the sandbox (spec page `lua-server-api`).
//!
//! The functions only record what a module asked for. A [`ServerApi`] holds
//! the module's view of its arena ([`Shared`]), which the host refreshes
//! before each call, and the effects of the current call, which the
//! [`engine`](super::engine) turns into [`Out`]s after it, in order with the
//! module's `print` lines.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use oss_sandbox::mlua::{self, Function, Lua, Table};
use oss_sandbox::{Api, Effect, ErrorClass, Host, limit};

/// Where a module's handlers live in its Lua state.
pub(crate) const HANDLERS: &str = "oss.server.handlers";

/// The events a module may register, with whether each is a request.
pub const EVENTS: &[(&str, bool)] = &[
    ("player.enter", false),
    ("player.leave", false),
    ("ext.data", false),
    ("player.kill", false),
    ("chat.message", false),
    ("ship_change.request", true),
    ("freq_change.request", true),
    ("module.unload", false),
];

/// Whether `event` is a request (`None` for an unknown event).
pub fn is_request(event: &str) -> Option<bool> {
    EVENTS.iter().find(|(e, _)| *e == event).map(|&(_, r)| r)
}

/// The largest `DATA` payload `server.send` takes.
pub const MAX_SEND: usize = 472;
/// Sends per second of host time.
pub const SENDS_PER_SECOND: u32 = 100;
/// The longest chat line.
pub const MAX_MESSAGE: usize = 200;
/// Saved data per module: keys and values together.
pub const MAX_STORE: usize = 64 * 1024;
/// The longest store key.
pub const MAX_KEY: usize = 64;

/// A player as a module sees one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayerInfo {
    /// Player id.
    pub pid: u16,
    /// Name.
    pub name: String,
    /// Ship, 0–8 (8 spectator).
    pub ship: u8,
    /// Frequency.
    pub freq: u16,
}

impl PlayerInfo {
    /// The player as an event argument.
    pub fn value(&self) -> oss_sandbox::Value {
        use oss_sandbox::Value;
        Value::Object(BTreeMap::from([
            ("pid".into(), Value::Number(f64::from(self.pid))),
            ("name".into(), Value::str(&self.name)),
            ("ship".into(), Value::Number(f64::from(self.ship))),
            ("freq".into(), Value::Number(f64::from(self.freq))),
        ]))
    }
}

/// Who `server.send` sends to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// One player.
    Player(u16),
    /// Everyone in the arena who holds the pack.
    Arena,
}

/// What a module asked the host to do, or what happened in a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Out {
    /// A `print` line.
    Print(String),
    /// `server.send`.
    Send {
        /// Recipient.
        to: Target,
        /// Payload.
        payload: Vec<u8>,
    },
    /// `server.message`.
    Message {
        /// Recipient.
        to: u16,
        /// Text.
        text: String,
    },
    /// `server.arena_message`.
    ArenaMessage(String),
    /// A handler failed; the next one runs.
    HandlerError(ErrorClass),
}

/// The module's data that outlives a version of its script: saved data, the
/// send quota, and the arena as the host last described it.
#[derive(Debug, Default)]
pub struct Shared {
    /// The players in the arena, in order.
    pub players: Vec<PlayerInfo>,
    /// Saved data.
    pub store: BTreeMap<String, String>,
    /// Set when `store` changed since the host last saved it.
    pub store_dirty: bool,
    /// Host second and sends in it.
    sends: (u64, u32),
}

impl Shared {
    fn store_size(&self) -> usize {
        self.store.iter().map(|(k, v)| k.len() + v.len()).sum()
    }
}

/// One version of a module's script: the profile, with that version's
/// handler counts and the effects of the call running now.
pub struct ServerApi {
    shared: Rc<RefCell<Shared>>,
    version: Rc<RefCell<Version>>,
}

#[derive(Default)]
struct Version {
    handlers: BTreeMap<String, usize>,
    effects: Vec<Out>,
}

impl ServerApi {
    /// A profile over `shared`, with no handlers yet.
    pub fn new(shared: Rc<RefCell<Shared>>) -> Self {
        Self {
            shared,
            version: Rc::default(),
        }
    }

    /// How many handlers this version registered for `event`.
    pub fn handler_count(&self, event: &str) -> usize {
        self.version
            .borrow()
            .handlers
            .get(event)
            .copied()
            .unwrap_or(0)
    }

    /// The data shared by every version.
    pub fn shared(&self) -> &Rc<RefCell<Shared>> {
        &self.shared
    }

    /// Turns a call's effects into [`Out`]s, in order.
    ///
    /// After a runaway (`budget` or `memory`) only the prints are kept: what
    /// the module asked of the zone before it was stopped is not done.
    pub fn take(&self, effects: &[Effect], hard: bool) -> Vec<Out> {
        let mine = std::mem::take(&mut self.version.borrow_mut().effects);
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::Print(line) => Some(Out::Print(line.clone())),
                Effect::Host(_) if hard => None,
                Effect::Host(i) => mine.get(*i as usize).cloned(),
                _ => None,
            })
            .collect()
    }
}

fn record(version: &Rc<RefCell<Version>>, host: &Host, out: Out) {
    let mut v = version.borrow_mut();
    v.effects.push(out);
    host.effect(Effect::Host((v.effects.len() - 1) as u64));
}

fn runtime(msg: impl Into<String>) -> mlua::Error {
    mlua::Error::runtime(msg.into())
}

/// A whole number from a Lua value, or a runtime error naming `what`.
pub(crate) fn integer(v: &mlua::Value, what: &str) -> mlua::Result<i64> {
    let n = match v {
        mlua::Value::Integer(i) => return Ok(*i),
        mlua::Value::Number(n) => *n,
        _ => return Err(runtime(format!("{what} must be a number"))),
    };
    if n.fract() != 0.0 || !n.is_finite() || n.abs() > 9.0e15 {
        return Err(runtime(format!("{what} must be a whole number")));
    }
    Ok(n as i64)
}

fn string(v: &mlua::Value, what: &str) -> mlua::Result<Vec<u8>> {
    match v {
        mlua::Value::String(s) => Ok(s.as_bytes().to_vec()),
        _ => Err(runtime(format!("{what} must be a string"))),
    }
}

fn text(v: &mlua::Value, what: &str, max: usize) -> mlua::Result<String> {
    let b = string(v, what)?;
    if b.len() > max {
        return Err(limit(format!("{what} is over {max} bytes")));
    }
    Ok(String::from_utf8_lossy(&b).into_owned())
}

fn player_table(lua: &Lua, p: &PlayerInfo) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.raw_set("pid", p.pid)?;
    t.raw_set("name", p.name.as_str())?;
    t.raw_set("ship", p.ship)?;
    t.raw_set("freq", p.freq)?;
    Ok(t)
}

impl Api for ServerApi {
    fn install(&self, lua: &Lua, env: &Table, host: &Host) -> mlua::Result<()> {
        let handlers = lua.create_table()?;
        lua.set_named_registry_value(HANDLERS, handlers.clone())?;

        let version = self.version.clone();
        env.raw_set(
            "on",
            lua.create_function(move |lua, (event, f): (mlua::Value, mlua::Value)| {
                let name = String::from_utf8_lossy(&string(&event, "the event")?).into_owned();
                if is_request(&name).is_none() {
                    return Err(runtime(format!("unknown event '{name}'")));
                }
                let mlua::Value::Function(f) = f else {
                    return Err(runtime("the handler must be a function"));
                };
                let list: Table = match handlers.raw_get::<Option<Table>>(name.as_str())? {
                    Some(t) => t,
                    None => {
                        let t = lua.create_table()?;
                        handlers.raw_set(name.as_str(), t.clone())?;
                        t
                    }
                };
                list.raw_push(f)?;
                *version.borrow_mut().handlers.entry(name).or_insert(0) += 1;
                Ok(())
            })?,
        )?;

        let server = lua.create_table()?;
        let (v, h, s) = (self.version.clone(), host.clone(), self.shared.clone());
        server.raw_set(
            "send",
            lua.create_function(move |_, (to, payload): (mlua::Value, mlua::Value)| {
                let to = match &to {
                    mlua::Value::String(s) if s.as_bytes() == b"arena".as_slice() => Target::Arena,
                    mlua::Value::String(_) => {
                        return Err(runtime("send to a player id or 'arena'"));
                    }
                    other => {
                        let pid = integer(other, "the player id")?;
                        Target::Player(
                            u16::try_from(pid).map_err(|_| runtime("no such player id"))?,
                        )
                    }
                };
                let payload = string(&payload, "the payload")?;
                if payload.len() > MAX_SEND {
                    return Err(limit(format!("the payload is over {MAX_SEND} bytes")));
                }
                let second = h.now_ms() / 1000;
                {
                    let mut sh = s.borrow_mut();
                    let count = if sh.sends.0 == second { sh.sends.1 } else { 0 };
                    if count >= SENDS_PER_SECOND {
                        return Ok(false);
                    }
                    sh.sends = (second, count + 1);
                }
                record(&v, &h, Out::Send { to, payload });
                Ok(true)
            })?,
        )?;
        let (v, h) = (self.version.clone(), host.clone());
        server.raw_set(
            "message",
            lua.create_function(move |_, (pid, msg): (mlua::Value, mlua::Value)| {
                let pid = integer(&pid, "the player id")?;
                let to = u16::try_from(pid).map_err(|_| runtime("no such player id"))?;
                let text = text(&msg, "the message", MAX_MESSAGE)?;
                record(&v, &h, Out::Message { to, text });
                Ok(())
            })?,
        )?;
        let (v, h) = (self.version.clone(), host.clone());
        server.raw_set(
            "arena_message",
            lua.create_function(move |_, msg: mlua::Value| {
                let text = text(&msg, "the message", MAX_MESSAGE)?;
                record(&v, &h, Out::ArenaMessage(text));
                Ok(())
            })?,
        )?;
        let s = self.shared.clone();
        server.raw_set(
            "players",
            lua.create_function(move |lua, ()| {
                let list = lua.create_table()?;
                for p in &s.borrow().players {
                    list.raw_push(player_table(lua, p)?)?;
                }
                Ok(list)
            })?,
        )?;
        env.raw_set("server", server)?;

        let store = lua.create_table()?;
        let s = self.shared.clone();
        store.raw_set(
            "get",
            lua.create_function(move |lua, key: mlua::Value| {
                let key = store_key(&key)?;
                match s.borrow().store.get(&key) {
                    Some(v) => Ok(mlua::Value::String(lua.create_string(v)?)),
                    None => Ok(mlua::Value::Nil),
                }
            })?,
        )?;
        let s = self.shared.clone();
        store.raw_set(
            "set",
            lua.create_function(move |_, (key, value): (mlua::Value, mlua::Value)| {
                let key = store_key(&key)?;
                let value = match &value {
                    mlua::Value::Nil => None,
                    mlua::Value::String(v) => {
                        Some(String::from_utf8_lossy(&v.as_bytes()).into_owned())
                    }
                    _ => return Err(runtime("a saved value must be a string or nil")),
                };
                let mut sh = s.borrow_mut();
                let old = sh.store.get(&key).map_or(0, |v| key.len() + v.len());
                let new = value.as_ref().map_or(0, |v| key.len() + v.len());
                if sh.store_size() - old + new > MAX_STORE {
                    return Err(limit(format!("saved data would be over {MAX_STORE} bytes")));
                }
                match value {
                    Some(v) => sh.store.insert(key, v),
                    None => sh.store.remove(&key),
                };
                sh.store_dirty = true;
                Ok(())
            })?,
        )?;
        env.raw_set("store", store)?;
        Ok(())
    }
}

fn store_key(key: &mlua::Value) -> mlua::Result<String> {
    let b = string(key, "a saved-data key")?;
    if b.is_empty() || b.len() > MAX_KEY {
        return Err(runtime(format!("a saved-data key is 1 to {MAX_KEY} bytes")));
    }
    Ok(String::from_utf8_lossy(&b).into_owned())
}

/// Gets handler `i` (from 0) of `event` out of a module's state.
pub(crate) fn handler(lua: &Lua, event: &str, i: usize) -> mlua::Result<Function> {
    let t: Table = lua.named_registry_value(HANDLERS)?;
    let list: Table = t.raw_get(event)?;
    list.raw_get(i + 1)
}
