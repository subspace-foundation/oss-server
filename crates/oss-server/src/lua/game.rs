//! The globals `lua-server-api` 0.3.0 adds for game modes: player state,
//! team and prize actions, scores, flags, balls, commands, settings and the
//! game HUD. Like the rest of the profile they only record what a module
//! asked for ([`Out`]); the host applies it after the call.
//!
//! Every action checks its arguments first (a wrong one is a `runtime`
//! error), then whether its player is in the arena (`false` if not), then
//! the shared [action quota](ACTIONS_PER_SECOND) (`false` over it).

use std::cell::RefCell;
use std::rc::Rc;

use oss_sandbox::mlua::{self, Function, Lua, Table, Value as LuaValue};
use oss_sandbox::{Host, limit};

use super::api::{
    BallView, FlagView, Level, Out, PlayerInfo, ServerApi, Shared, Version, integer, record,
    runtime, string,
};
use super::hud;

/// Where a module's command functions live in its Lua state.
pub(crate) const COMMANDS: &str = "oss.server.commands";
/// Actions per second of host time, all kinds together.
pub const ACTIONS_PER_SECOND: u32 = 100;
/// Commands one module may add.
pub const MAX_COMMANDS: usize = 16;
/// The longest command help.
pub const MAX_HELP: usize = 100;
/// The most flags a flag game has.
pub const MAX_FLAGS: i64 = 64;
/// The largest world coordinate.
pub const MAX_COORD: i64 = 16383;
/// The largest frequency.
pub const MAX_FREQ: i64 = 9999;

type Ver = Rc<RefCell<Version>>;
type Sh = Rc<RefCell<Shared>>;

/// An integer argument in `lo..=hi`, or a `runtime` error.
fn int_in(v: &LuaValue, what: &str, lo: i64, hi: i64) -> mlua::Result<i64> {
    let n = integer(v, what)?;
    if n < lo || n > hi {
        return Err(runtime(format!("{what} must be {lo} to {hi}")));
    }
    Ok(n)
}

/// An optional integer argument in `lo..=hi`.
fn opt_int(v: &LuaValue, what: &str, lo: i64, hi: i64) -> mlua::Result<Option<i64>> {
    match v {
        LuaValue::Nil => Ok(None),
        v => int_in(v, what, lo, hi).map(Some),
    }
}

/// A number argument (fractions allowed) in `lo..=hi`.
fn num_in(v: &LuaValue, what: &str, lo: f64, hi: f64) -> mlua::Result<f64> {
    let n = match v {
        LuaValue::Integer(i) => *i as f64,
        LuaValue::Number(n) => *n,
        _ => return Err(runtime(format!("{what} must be a number"))),
    };
    if !(lo..=hi).contains(&n) {
        return Err(runtime(format!("{what} must be {lo} to {hi}")));
    }
    Ok(n)
}

fn boolean(v: &LuaValue, what: &str, default: bool) -> mlua::Result<bool> {
    match v {
        LuaValue::Nil => Ok(default),
        LuaValue::Boolean(b) => Ok(*b),
        _ => Err(runtime(format!("{what} must be true or false"))),
    }
}

/// A pid argument: a whole number. Any value that is no player in the arena
/// makes the action return `false`, so it is kept as given.
fn pid_arg(v: &LuaValue) -> mlua::Result<i64> {
    integer(v, "the player id")
}

/// The player `pid` names, if they are in the arena.
fn present(sh: &Sh, pid: i64) -> Option<u16> {
    let pid = u16::try_from(pid).ok()?;
    sh.borrow()
        .players
        .iter()
        .any(|p| p.pid == pid)
        .then_some(pid)
}

/// Counts one action against the quota: `false` when over it.
pub(crate) fn quota(sh: &Sh, host: &Host) -> bool {
    // an arena's owner scripts share one quota
    if sh.borrow().owner_script {
        let limits = sh.borrow().owner_limits.clone();
        return limits.borrow_mut().action(host.now_ms());
    }
    let second = host.now_ms() / 1000;
    let mut s = sh.borrow_mut();
    let count = if s.actions.0 == second {
        s.actions.1
    } else {
        0
    };
    if count >= ACTIONS_PER_SECOND {
        return false;
    }
    s.actions = (second, count + 1);
    true
}

/// Runs an action for player `pid`: `false` if they are not in the arena or
/// the quota is spent, otherwise records `out(pid)`.
fn act_on(v: &Ver, sh: &Sh, h: &Host, pid: i64, out: impl FnOnce(u16) -> Out) -> bool {
    let Some(pid) = present(sh, pid) else {
        return false;
    };
    if !quota(sh, h) {
        return false;
    }
    record(v, h, out(pid));
    true
}

/// Runs an action without a player.
fn act(v: &Ver, sh: &Sh, h: &Host, out: Out) -> bool {
    if !quota(sh, h) {
        return false;
    }
    record(v, h, out);
    true
}

fn player_full(lua: &Lua, p: &PlayerInfo) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.raw_set("pid", p.pid)?;
    t.raw_set("name", p.name.as_str())?;
    t.raw_set("ship", p.ship)?;
    t.raw_set("freq", p.freq)?;
    t.raw_set("x", p.x)?;
    t.raw_set("y", p.y)?;
    t.raw_set("alive", p.alive)?;
    t.raw_set("flags", p.flags)?;
    t.raw_set("bot", p.bot)?;
    t.raw_set("npc", p.npc.as_deref())?;
    Ok(t)
}

fn flag_table(lua: &Lua, f: &FlagView) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.raw_set("id", f.id)?;
    if let Some((x, y)) = f.pos {
        t.raw_set("x", x)?;
        t.raw_set("y", y)?;
    }
    t.raw_set("freq", f.freq)?;
    t.raw_set("carrier", f.carrier)?;
    Ok(t)
}

fn ball_table(lua: &Lua, b: &BallView) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.raw_set("id", b.id)?;
    t.raw_set("x", b.x)?;
    t.raw_set("y", b.y)?;
    t.raw_set("carrier", b.carrier)?;
    Ok(t)
}

/// Adds the 0.3.0 globals.
pub(crate) fn install(api: &ServerApi, lua: &Lua, env: &Table, host: &Host) -> mlua::Result<()> {
    let commands = lua.create_table()?;
    lua.set_named_registry_value(COMMANDS, commands.clone())?;
    let (ver, sh) = (&api.version, &api.shared);

    // server.* additions
    let server: Table = env.raw_get("server")?;
    let s = sh.clone();
    server.raw_set(
        "player",
        lua.create_function(move |lua, pid: LuaValue| {
            let pid = pid_arg(&pid)?;
            let s = s.borrow();
            match s.players.iter().find(|p| i64::from(p.pid) == pid) {
                Some(p) => Ok(LuaValue::Table(player_full(lua, p)?)),
                None => Ok(LuaValue::Nil),
            }
        })?,
    )?;
    let h = host.clone();
    server.raw_set("now", lua.create_function(move |_, ()| Ok(h.now_ms()))?)?;
    let s = sh.clone();
    server.raw_set(
        "arena",
        lua.create_function(move |_, ()| Ok(s.borrow().arena.clone()))?,
    )?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    server.raw_set(
        "prize_arena",
        lua.create_function(
            move |_, (prize, count, freq): (LuaValue, LuaValue, LuaValue)| {
                let (prize, count) = prize_args(&prize, &count)?;
                let freq = opt_int(&freq, "the frequency", 0, MAX_FREQ)?.map(|f| f as u16);
                Ok(act(
                    &v,
                    &s,
                    &h,
                    Out::Prize {
                        to: None,
                        prize,
                        count,
                        freq,
                    },
                ))
            },
        )?,
    )?;

    // player.*
    let player = lua.create_table()?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    player.raw_set(
        "set_freq",
        lua.create_function(move |_, (pid, freq): (LuaValue, LuaValue)| {
            let pid = pid_arg(&pid)?;
            let freq = int_in(&freq, "the frequency", 0, MAX_FREQ)? as u16;
            Ok(act_on(&v, &s, &h, pid, |pid| Out::SetFreq { pid, freq }))
        })?,
    )?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    player.raw_set(
        "set_ship",
        lua.create_function(move |_, (pid, ship): (LuaValue, LuaValue)| {
            let pid = pid_arg(&pid)?;
            let ship = int_in(&ship, "the ship", 0, 8)? as u8;
            Ok(act_on(&v, &s, &h, pid, |pid| Out::SetShip { pid, ship }))
        })?,
    )?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    player.raw_set(
        "warp",
        lua.create_function(move |_, (pid, x, y): (LuaValue, LuaValue, LuaValue)| {
            let pid = pid_arg(&pid)?;
            let x = int_in(&x, "x", 0, MAX_COORD)? as u16;
            let y = int_in(&y, "y", 0, MAX_COORD)? as u16;
            Ok(act_on(&v, &s, &h, pid, |pid| Out::Warp { pid, x, y }))
        })?,
    )?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    player.raw_set(
        "reset",
        lua.create_function(move |_, pid: LuaValue| {
            let pid = pid_arg(&pid)?;
            Ok(act_on(&v, &s, &h, pid, Out::Reset))
        })?,
    )?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    player.raw_set(
        "prize",
        lua.create_function(
            move |_, (pid, prize, count): (LuaValue, LuaValue, LuaValue)| {
                let pid = pid_arg(&pid)?;
                let (prize, count) = prize_args(&prize, &count)?;
                Ok(act_on(&v, &s, &h, pid, |pid| Out::Prize {
                    to: Some(pid),
                    prize,
                    count,
                    freq: None,
                }))
            },
        )?,
    )?;
    // since 0.12.0 the staff level calls, which an owner script has not
    if !sh.borrow().owner_script {
        let s = sh.clone();
        player.raw_set(
            "level",
            lua.create_function(move |_, pid: LuaValue| {
                let pid = pid_arg(&pid)?;
                Ok(present(&s, pid).map(|pid| s.borrow().staff.level(pid).name()))
            })?,
        )?;
        let s = sh.clone();
        player.raw_set(
            "has",
            lua.create_function(move |_, (pid, cap): (LuaValue, LuaValue)| {
                let pid = pid_arg(&pid)?;
                let cap = string(&cap, "the capability")?;
                if !valid_cap(&cap) {
                    return Err(runtime(
                        "a capability is 1 to 64 lower-case letters, digits or _",
                    ));
                }
                let cap = String::from_utf8_lossy(&cap);
                Ok(present(&s, pid).map(|pid| s.borrow().staff.has(pid, &cap)))
            })?,
        )?;
    }
    env.raw_set("player", player)?;

    // score.*
    let score = lua.create_table()?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    score.raw_set(
        "add",
        lua.create_function(move |_, (pid, points): (LuaValue, LuaValue)| {
            let pid = pid_arg(&pid)?;
            let points = int_in(&points, "the points", -100_000, 100_000)? as i32;
            // zone-link: an owner script adds no points where they reach
            // beyond its arena (after the player check, before the quota)
            let shared = s.borrow().owner_script && s.borrow().points_shared;
            if shared && present(&s, pid).is_some() {
                return Ok(false);
            }
            Ok(act_on(&v, &s, &h, pid, |pid| Out::Score { pid, points }))
        })?,
    )?;
    let s = sh.clone();
    score.raw_set(
        "get",
        lua.create_function(move |_, pid: LuaValue| {
            let pid = pid_arg(&pid)?;
            Ok(s.borrow()
                .players
                .iter()
                .find(|p| i64::from(p.pid) == pid)
                .map(|p| p.points))
        })?,
    )?;
    env.raw_set("score", score)?;

    install_flags(ver, sh, lua, env, host)?;
    install_balls(ver, sh, lua, env, host)?;
    install_commands(ver, sh, lua, env, host, commands)?;
    install_config(sh, lua, env)?;
    install_hud(ver, sh, lua, env, host)?;
    super::map::install(sh, lua, env)?;
    Ok(())
}

fn prize_args(prize: &LuaValue, count: &LuaValue) -> mlua::Result<(i8, u8)> {
    let prize = int_in(prize, "the prize", -28, 28)?;
    if prize == 0 {
        return Err(runtime("the prize must be 1 to 28, or -28 to -1"));
    }
    let count = int_in(count, "the count", 1, 100)?;
    Ok((prize as i8, count as u8))
}

/// The flag game's flag `id`, checked: the module must run the flag game and
/// `id` must be below its count.
fn flag_id(v: &Ver, id: &LuaValue) -> mlua::Result<u16> {
    let id = integer(id, "the flag id")?;
    let Some(count) = v.borrow().flag_game else {
        return Err(runtime("this module does not run the arena's flags"));
    };
    if id < 0 || id >= i64::from(count) {
        return Err(runtime(format!("no flag {id}")));
    }
    Ok(id as u16)
}

fn install_flags(ver: &Ver, sh: &Sh, lua: &Lua, env: &Table, host: &Host) -> mlua::Result<()> {
    let flags = lua.create_table()?;
    let s = sh.clone();
    flags.raw_set(
        "list",
        lua.create_function(move |lua, ()| {
            let list = lua.create_table()?;
            for f in &s.borrow().flags {
                list.raw_push(flag_table(lua, f)?)?;
            }
            Ok(list)
        })?,
    )?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    flags.raw_set(
        "take",
        lua.create_function(move |_, count: LuaValue| {
            let count = int_in(&count, "the flag count", 1, MAX_FLAGS)? as u16;
            if v.borrow().flag_game.is_some() {
                return Err(runtime("this module already runs the arena's flags"));
            }
            if s.borrow().flags_taken {
                return Ok(false);
            }
            v.borrow_mut().flag_game = Some(count);
            s.borrow_mut().flags = (0..count)
                .map(|id| FlagView {
                    id,
                    ..FlagView::default()
                })
                .collect();
            record(&v, &h, Out::FlagsTake(count));
            Ok(true)
        })?,
    )?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    flags.raw_set(
        "place",
        lua.create_function(
            move |_, (id, x, y, freq): (LuaValue, LuaValue, LuaValue, LuaValue)| {
                let id = flag_id(&v, &id)?;
                let x = int_in(&x, "x", 0, MAX_COORD)? as u16;
                let y = int_in(&y, "y", 0, MAX_COORD)? as u16;
                let freq = opt_int(&freq, "the frequency", 0, MAX_FREQ)?.map(|f| f as u16);
                Ok(act(&v, &s, &h, Out::FlagPlace { id, x, y, freq }))
            },
        )?,
    )?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    flags.raw_set(
        "give",
        lua.create_function(move |_, (id, pid): (LuaValue, LuaValue)| {
            let id = flag_id(&v, &id)?;
            let pid = pid_arg(&pid)?;
            Ok(act_on(&v, &s, &h, pid, |pid| Out::FlagGive { id, pid }))
        })?,
    )?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    flags.raw_set(
        "remove",
        lua.create_function(move |_, id: LuaValue| {
            let id = flag_id(&v, &id)?;
            Ok(act(&v, &s, &h, Out::FlagRemove(id)))
        })?,
    )?;
    env.raw_set("flags", flags)
}

fn install_balls(ver: &Ver, sh: &Sh, lua: &Lua, env: &Table, host: &Host) -> mlua::Result<()> {
    let balls = lua.create_table()?;
    let s = sh.clone();
    balls.raw_set(
        "list",
        lua.create_function(move |lua, ()| {
            let list = lua.create_table()?;
            for b in &s.borrow().balls {
                list.raw_push(ball_table(lua, b)?)?;
            }
            Ok(list)
        })?,
    )?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    balls.raw_set(
        "place",
        lua.create_function(move |_, (id, x, y): (LuaValue, LuaValue, LuaValue)| {
            let id = integer(&id, "the ball id")?;
            let x = int_in(&x, "x", 0, MAX_COORD)? as u16;
            let y = int_in(&y, "y", 0, MAX_COORD)? as u16;
            if !s.borrow().balls.iter().any(|b| i64::from(b.id) == id) {
                return Err(runtime(format!("no ball {id}")));
            }
            Ok(act(
                &v,
                &s,
                &h,
                Out::BallPlace {
                    id: id as u16,
                    x,
                    y,
                },
            ))
        })?,
    )?;
    env.raw_set("balls", balls)
}

fn valid_command(name: &[u8]) -> bool {
    (1..=16).contains(&name.len())
        && name
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

fn install_commands(
    ver: &Ver,
    sh: &Sh,
    lua: &Lua,
    env: &Table,
    host: &Host,
    fns: Table,
) -> mlua::Result<()> {
    let command = lua.create_table()?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    command.raw_set(
        "add",
        lua.create_function(
            move |_, (name, help, f, level): (LuaValue, LuaValue, LuaValue, LuaValue)| {
                let raw = string(&name, "the command name")?;
                if !valid_command(&raw) {
                    return Err(runtime(
                        "a command name is 1 to 16 lower-case letters, digits or _",
                    ));
                }
                let name = String::from_utf8_lossy(&raw).into_owned();
                let help = string(&help, "the help")?;
                if help.len() > MAX_HELP {
                    return Err(runtime(format!("the help is over {MAX_HELP} bytes")));
                }
                let LuaValue::Function(f) = f else {
                    return Err(runtime("the command must be a function"));
                };
                // since 0.12.0 the lowest staff level that may use it
                let level = match &level {
                    LuaValue::Nil => Level::Default,
                    LuaValue::String(l) => Level::parse(&l.to_string_lossy()).ok_or_else(|| {
                        runtime("a command's level is \"default\", \"mod\", \"smod\" or \"sysop\"")
                    })?,
                    _ => {
                        return Err(runtime(
                            "a command's level is \"default\", \"mod\", \"smod\" or \"sysop\"",
                        ));
                    }
                };
                if s.borrow().taken_commands.contains(&name) {
                    return Err(runtime(format!("?{name} is already a command")));
                }
                {
                    let mut ver = v.borrow_mut();
                    if !ver.commands.contains_key(&name) && ver.commands.len() >= MAX_COMMANDS {
                        return Err(limit(format!(
                            "a module adds at most {MAX_COMMANDS} commands"
                        )));
                    }
                    ver.commands
                        .insert(name.clone(), String::from_utf8_lossy(&help).into_owned());
                    // adding it again replaces its level, none included
                    if level > Level::Default {
                        ver.command_levels.insert(name.clone(), level);
                    } else {
                        ver.command_levels.remove(&name);
                    }
                }
                fns.raw_set(name.as_str(), f)?;
                record(&v, &h, Out::CommandAdd(name));
                Ok(())
            },
        )?,
    )?;
    env.raw_set("command", command)
}

/// A capability name (0.12.0): 1–64 bytes of lower-case letters, digits
/// and `_`.
fn valid_cap(c: &[u8]) -> bool {
    (1..=64).contains(&c.len())
        && c.iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

/// Gets the function of command `name` out of a module's state.
pub(crate) fn command_fn(lua: &Lua, name: &str) -> mlua::Result<Function> {
    let t: Table = lua.named_registry_value(COMMANDS)?;
    t.raw_get(name)
}

fn config_key(v: &LuaValue) -> mlua::Result<String> {
    let b = string(v, "a setting name")?;
    if b.is_empty() || b.len() > 64 || !b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_') {
        return Err(runtime("a setting name is 1 to 64 letters, digits or _"));
    }
    Ok(String::from_utf8_lossy(&b).into_owned())
}

/// A setting read as `config.int` reads it: optional spaces, an optional
/// `-`, and decimal digits.
pub fn parse_int(s: &str) -> Option<i64> {
    let t = s.trim_matches(' ');
    let digits = t.strip_prefix('-').unwrap_or(t);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    t.parse().ok()
}

/// A section or key of an owner script's `config` call: 1–64 characters
/// of zone-link's owner settings alphabet (`A`–`Z`, `a`–`z`, `0`–`9`, `_`,
/// `-`), lower-cased, as settings are compared without regard to case.
fn owner_setting_name(v: &LuaValue, what: &str) -> mlua::Result<String> {
    let rule = || runtime(format!("{what} is 1 to 64 of A-Z, a-z, 0-9, _ and -"));
    let LuaValue::String(s) = v else {
        return Err(rule());
    };
    let b = s.as_bytes();
    let fine = (1..=64).contains(&b.len())
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-');
    if !fine {
        return Err(rule());
    }
    Ok(String::from_utf8_lossy(&b).to_ascii_lowercase())
}

/// An owner script's `config` (zone-link): `get(section, key)` and
/// `int(section, key, default)` over the arena's settings; the one-key
/// form of a module is a `runtime` error.
fn install_owner_config(sh: &Sh, lua: &Lua, env: &Table) -> mlua::Result<()> {
    let config = lua.create_table()?;
    let s = sh.clone();
    config.raw_set(
        "get",
        lua.create_function(move |_, (section, key): (LuaValue, LuaValue)| {
            let section = owner_setting_name(&section, "the section")?;
            let key = owner_setting_name(&key, "the key")?;
            Ok(s.borrow().arena_settings.get(&(section, key)).cloned())
        })?,
    )?;
    let s = sh.clone();
    config.raw_set(
        "int",
        lua.create_function(
            move |_, (section, key, default): (LuaValue, LuaValue, LuaValue)| {
                let section = owner_setting_name(&section, "the section")?;
                let key = owner_setting_name(&key, "the key")?;
                let default = match default {
                    LuaValue::Integer(i) => LuaValue::Integer(i),
                    LuaValue::Number(n) => LuaValue::Number(n),
                    _ => return Err(runtime("the default must be a number")),
                };
                let sh = s.borrow();
                Ok(
                    match sh
                        .arena_settings
                        .get(&(section, key))
                        .and_then(|v| parse_int(v))
                    {
                        Some(n) => LuaValue::Integer(n),
                        None => default,
                    },
                )
            },
        )?,
    )?;
    env.raw_set("config", config)
}

fn install_config(sh: &Sh, lua: &Lua, env: &Table) -> mlua::Result<()> {
    if sh.borrow().owner_script {
        return install_owner_config(sh, lua, env);
    }
    let config = lua.create_table()?;
    let s = sh.clone();
    config.raw_set(
        "get",
        lua.create_function(move |_, key: LuaValue| {
            let key = config_key(&key)?;
            Ok(s.borrow().config.get(&key).cloned())
        })?,
    )?;
    let s = sh.clone();
    config.raw_set(
        "int",
        lua.create_function(move |_, (key, default): (LuaValue, LuaValue)| {
            let key = config_key(&key)?;
            let default = match default {
                LuaValue::Integer(i) => LuaValue::Integer(i),
                LuaValue::Number(n) => LuaValue::Number(n),
                _ => return Err(runtime("the default must be a number")),
            };
            Ok(
                match s.borrow().config.get(&key).and_then(|v| parse_int(v)) {
                    Some(n) => LuaValue::Integer(n),
                    None => default,
                },
            )
        })?,
    )?;
    env.raw_set("config", config)
}

fn hud_text(v: &LuaValue, what: &str, allow_empty: bool) -> mlua::Result<Vec<u8>> {
    let b = string(v, what)?;
    if b.len() > hud::MAX_TEXT {
        return Err(limit(format!("{what} is over {} bytes", hud::MAX_TEXT)));
    }
    if b.is_empty() && !allow_empty {
        return Err(runtime(format!("{what} is empty")));
    }
    // the game HUD page calls text that isn't UTF-8 malformed
    if std::str::from_utf8(&b).is_err() {
        return Err(runtime(format!("{what} is not UTF-8")));
    }
    Ok(b)
}

fn hud_state(t: &LuaValue) -> mlua::Result<hud::State> {
    let t = match t {
        LuaValue::Table(t) => t,
        LuaValue::Nil => return Ok(hud::State::default()),
        _ => return Err(runtime("hud.state takes a table")),
    };
    let phase = match t.raw_get::<LuaValue>("phase")? {
        LuaValue::Nil => hud::Phase::None,
        v => hud::Phase::parse(&string(&v, "the phase")?)
            .ok_or_else(|| runtime("the phase is none, warmup, playing or over"))?,
    };
    let round = opt_int(&t.raw_get("round")?, "the round", 0, 65535)?.unwrap_or(0) as u16;
    let running = boolean(&t.raw_get("running")?, "running", true)?;
    let up = boolean(&t.raw_get("up")?, "up", false)?;
    let clock = match t.raw_get::<LuaValue>("timer")? {
        LuaValue::Nil => None,
        v => Some(hud::Clock {
            ms: hud::millis(num_in(&v, "the timer", 0.0, 4_294_967.0)?) as u32,
            running,
            up,
        }),
    };
    let objective = match t.raw_get::<LuaValue>("objective")? {
        LuaValue::Nil => Vec::new(),
        v => hud_text(&v, "the objective", true)?,
    };
    let mut scores = Vec::new();
    match t.raw_get::<LuaValue>("scores")? {
        LuaValue::Nil => {}
        LuaValue::Table(rows) => {
            for pair in rows.pairs::<LuaValue, LuaValue>() {
                let (freq, score) = pair?;
                if scores.len() == hud::MAX_ROWS {
                    return Err(limit(format!("more than {} scores", hud::MAX_ROWS)));
                }
                let freq = int_in(&freq, "a score's frequency", 0, MAX_FREQ)? as u16;
                let score =
                    int_in(&score, "a score", i64::from(i32::MIN), i64::from(i32::MAX))? as i32;
                scores.push((freq, score));
            }
        }
        _ => return Err(runtime("scores must be a table")),
    }
    Ok(hud::State {
        phase,
        round,
        clock,
        objective,
        scores,
    })
}

fn install_hud(ver: &Ver, sh: &Sh, lua: &Lua, env: &Table, host: &Host) -> mlua::Result<()> {
    let t = lua.create_table()?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    t.raw_set(
        "state",
        lua.create_function(move |_, state: LuaValue| {
            let state = hud_state(&state)?;
            Ok(act(&v, &s, &h, Out::HudState(state)))
        })?,
    )?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    t.raw_set(
        "banner",
        lua.create_function(move |_, (text, opts): (LuaValue, LuaValue)| {
            let text = hud_text(&text, "the banner", false)?;
            let (mut style, mut freq, mut ms) = (hud::Style::Info, None, 3000);
            match opts {
                LuaValue::Nil => {}
                LuaValue::Table(o) => {
                    if let v @ LuaValue::String(_) = o.raw_get::<LuaValue>("style")? {
                        style = hud::Style::parse(&string(&v, "the style")?)
                            .ok_or_else(|| runtime("the style is info, win or alert"))?;
                    } else if !o.raw_get::<LuaValue>("style")?.is_nil() {
                        return Err(runtime("the style must be a string"));
                    }
                    freq = opt_int(&o.raw_get("freq")?, "the frequency", 0, MAX_FREQ)?
                        .map(|f| f as u16);
                    if let v @ (LuaValue::Integer(_) | LuaValue::Number(_)) =
                        o.raw_get::<LuaValue>("secs")?
                    {
                        ms = hud::millis(num_in(&v, "secs", 0.1, 60.0)?) as u16;
                    } else if !o.raw_get::<LuaValue>("secs")?.is_nil() {
                        return Err(runtime("secs must be a number"));
                    }
                }
                _ => return Err(runtime("the banner's options must be a table")),
            }
            Ok(act(
                &v,
                &s,
                &h,
                Out::Hud(hud::banner(style, freq, ms, &text)),
            ))
        })?,
    )?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    t.raw_set(
        "point",
        lua.create_function(
            move |_, (freq, delta, pid): (LuaValue, LuaValue, LuaValue)| {
                let freq = int_in(&freq, "the frequency", 0, MAX_FREQ)? as u16;
                let delta = int_in(&delta, "the points", -32768, 32767)?;
                if delta == 0 {
                    return Err(runtime("the points must not be 0"));
                }
                let pid = opt_int(&pid, "the player id", 0, 65534)?.map(|p| p as u16);
                Ok(act(
                    &v,
                    &s,
                    &h,
                    Out::Hud(hud::point(freq, delta as i16, pid)),
                ))
            },
        )?,
    )?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    t.raw_set(
        "marker",
        lua.create_function(move |_, (id, m): (LuaValue, LuaValue)| {
            let id = int_in(&id, "the marker id", 0, i64::from(hud::MAX_MARKERS) - 1)? as u8;
            let m = match m {
                LuaValue::Nil => None,
                LuaValue::Table(t) => Some(hud_marker(&t)?),
                _ => return Err(runtime("hud.marker takes a table or nil")),
            };
            Ok(act(
                &v,
                &s,
                &h,
                Out::HudMark {
                    mark: hud::Mark::Marker(id),
                    payload: hud::marker(id, m.as_ref()),
                    live: m.is_some(),
                },
            ))
        })?,
    )?;
    let (v, s, h) = (ver.clone(), sh.clone(), host.clone());
    t.raw_set(
        "track",
        lua.create_function(move |_, t: LuaValue| {
            let tr = match t {
                LuaValue::Nil => None,
                LuaValue::Table(t) => Some(hud_track(&t)?),
                _ => return Err(runtime("hud.track takes a table or nil")),
            };
            Ok(act(
                &v,
                &s,
                &h,
                Out::HudMark {
                    mark: hud::Mark::Track,
                    payload: hud::track(tr.as_ref()),
                    live: tr.is_some(),
                },
            ))
        })?,
    )?;
    env.raw_set("hud", t)
}

fn motion(t: &Table) -> mlua::Result<hud::Motion> {
    match t.raw_get::<LuaValue>("state")? {
        LuaValue::Nil => Ok(hud::Motion::Idle),
        v => hud::Motion::parse(&string(&v, "the state")?)
            .ok_or_else(|| runtime("the state is idle, moving, contested or returning")),
    }
}

fn hud_marker(t: &Table) -> mlua::Result<hud::Marker> {
    let kind = match t.raw_get::<LuaValue>("kind")? {
        LuaValue::Nil => hud::MarkerKind::Object,
        v => hud::MarkerKind::parse(&string(&v, "the kind")?)
            .ok_or_else(|| runtime("the kind is object, zone or waypoint"))?,
    };
    let x = int_in(&t.raw_get("x")?, "x", 0, MAX_COORD)? as u16;
    let y = int_in(&t.raw_get("y")?, "y", 0, MAX_COORD)? as u16;
    Ok(hud::Marker {
        kind,
        freq: opt_int(&t.raw_get("freq")?, "the frequency", 0, MAX_FREQ)?.map(|f| f as u16),
        x,
        y,
        state: motion(t)?,
        radius: opt_int(&t.raw_get("radius")?, "the radius", 0, MAX_COORD)?.unwrap_or(0) as u16,
    })
}

fn hud_track(t: &Table) -> mlua::Result<hud::Track> {
    let progress = match t.raw_get::<LuaValue>("progress")? {
        LuaValue::Nil => 0,
        v => hud::fraction(num_in(&v, "the progress", 0.0, 1.0)?),
    };
    let mut stops = Vec::new();
    match t.raw_get::<LuaValue>("stops")? {
        LuaValue::Nil => {}
        LuaValue::Table(list) => {
            let n = list.raw_len();
            if n > hud::MAX_STOPS {
                return Err(limit(format!("more than {} stops", hud::MAX_STOPS)));
            }
            let mut last = None;
            for i in 1..=n {
                let s = num_in(&list.raw_get(i)?, "a stop", 0.0, 1.0)?;
                if last.is_some_and(|l| s <= l) {
                    return Err(runtime("the stops must be in increasing order"));
                }
                last = Some(s);
                stops.push(hud::fraction(s));
            }
            if stops.windows(2).any(|w| w[0] >= w[1]) {
                return Err(runtime("two stops are too close to tell apart"));
            }
        }
        _ => return Err(runtime("stops must be a list")),
    }
    let reached =
        opt_int(&t.raw_get("reached")?, "reached", 0, stops.len() as i64)?.unwrap_or(0) as u8;
    Ok(hud::Track {
        progress,
        freq: opt_int(&t.raw_get("freq")?, "the frequency", 0, MAX_FREQ)?.map(|f| f as u16),
        state: motion(t)?,
        pushers: opt_int(&t.raw_get("pushers")?, "pushers", 0, 255)?.unwrap_or(0) as u8,
        reached,
        stops,
    })
}
