//! The globals `lua-server-api` 0.5.0 adds: `wallet` and `items`, which go
//! through the zone's native ledger, and `pstore`, per-player data.
//!
//! A module never writes a balance. Before each call the host gives every
//! module of the arena the same [`Book`]: the wallets of the arena's players,
//! the catalogue's item keys, the per-call cap and the hourly windows, taken
//! from the ledger. A call is checked against the book in the order of the
//! spec's codes; one that passes changes the book, so later calls (of this
//! module or another in the same dispatch) see it, and records an [`Out`]
//! that the host hands to the ledger after the call, which stores it in one
//! transaction and tells the player.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use oss_sandbox::mlua::{self, Lua, Table, Value as LuaValue};
use oss_sandbox::{Host, limit};

use super::api::{Out, ServerApi, Shared, Version, integer, record, runtime, string};

/// Hourly limits hold over any this many milliseconds.
pub const HOUR_MS: i64 = 3_600_000;
/// Changing ledger calls one module may make in any [`SECOND_MS`].
pub const CHANGES_PER_SECOND: usize = 20;
/// The window of [`CHANGES_PER_SECOND`].
pub const SECOND_MS: u64 = 1000;
/// The longest `reason`.
pub const MAX_REASON: usize = 64;
/// The longest notice text.
pub const MAX_NOTICE_TEXT: usize = 64;
/// The most one count of items may be.
pub const MAX_COUNT: i64 = 65535;
/// Per-player data, keys and values together, per player and module.
pub const MAX_PSTORE: usize = 4096;
/// The longest per-player data key.
pub const MAX_PSTORE_KEY: usize = 64;
/// The notice kinds, in `shop` reason order.
pub const NOTICE_KINDS: [&str; 5] = ["other", "kill", "play_time", "objective", "staff"];

/// What a module may do with the ledger: a feature bundle's
/// `[uses] ledger`, or the zone's configuration for the module.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Access {
    /// Money, and separately experience, one player may be credited in any
    /// hour. 0: no credits.
    pub earn_per_player_hour: u32,
    /// Money, and separately experience, one player may be debited in any
    /// hour. 0: no debits.
    pub spend_per_player_hour: u32,
    /// The item keys the module may count, give and take.
    pub items: BTreeSet<String>,
    /// Items one player may be given in any hour. 0: no gives.
    pub items_per_player_hour: u32,
}

/// The most one call may move, set by the zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cap {
    /// Money.
    pub money: u32,
    /// Experience.
    pub exp: u32,
    /// Items.
    pub items: u32,
}

impl Default for Cap {
    fn default() -> Self {
        Self {
            money: 1_000_000,
            exp: 1_000_000,
            items: 1000,
        }
    }
}

/// One player's wallet as the ledger holds it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Purse {
    /// The name the ledger keeps it under (the windows' key).
    pub name: String,
    /// The player's ship, 0-7, or 8 spectating.
    pub ship: u8,
    /// Money.
    pub money: u32,
    /// Experience.
    pub exp: u32,
    /// Each hull's items by key.
    pub hulls: [BTreeMap<String, u16>; 8],
}

/// One change, as the hourly limits count it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Move {
    /// When, on the book's clock (ms).
    pub at: i64,
    /// Money credited.
    pub earned_money: u64,
    /// Experience credited.
    pub earned_exp: u64,
    /// Money debited.
    pub spent_money: u64,
    /// Experience debited.
    pub spent_exp: u64,
    /// Items given.
    pub given: u64,
}

/// The ledger as the modules of an arena see it during one dispatch.
#[derive(Clone, Debug, Default)]
pub struct Book {
    /// The ledger runs in the arena.
    pub here: bool,
    /// Changes can't be stored.
    pub fail: bool,
    /// The per-call cap.
    pub cap: Cap,
    /// Item key → the most one hull holds.
    pub catalog: BTreeMap<String, u16>,
    /// The arena's players with a wallet, by pid.
    pub purses: BTreeMap<u16, Purse>,
    /// The last hour's changes, by module and [`Purse::name`].
    pub moves: HashMap<(String, String), Vec<Move>>,
    /// The book's clock minus host time, in ms.
    pub offset: i64,
}

/// A REWARD notice a module gave with a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    /// One of [`NOTICE_KINDS`].
    pub kind: &'static str,
    /// 0-64 bytes.
    pub text: String,
}

impl Notice {
    /// The `shop` reason value of the kind.
    pub fn reason(&self) -> u8 {
        NOTICE_KINDS
            .iter()
            .position(|k| *k == self.kind)
            .and_then(|i| u8::try_from(i).ok())
            .unwrap_or(0)
    }
}

/// Per-player data of one module, zone-wide: player name (lower case) →
/// key → value.
#[derive(Debug, Default)]
pub struct PlayerStore {
    /// The data of the players loaded so far.
    pub data: BTreeMap<String, BTreeMap<String, String>>,
    /// Players whose data changed since the host last saved it.
    pub dirty: BTreeSet<String>,
}

impl PlayerStore {
    fn size(&self, name: &str) -> usize {
        self.data
            .get(name)
            .map_or(0, |m| m.iter().map(|(k, v)| k.len() + v.len()).sum())
    }
}

/// A ledger call, its arguments checked.
#[derive(Clone, Debug)]
enum Op {
    Get,
    Credit(u32, u32),
    Debit(u32, u32),
    Count(String, Option<u8>),
    Give(String, u16, Option<u8>),
    Take(String, u16, Option<u8>),
}

impl Op {
    fn key(&self) -> Option<&str> {
        match self {
            Op::Count(k, _) | Op::Give(k, _, _) | Op::Take(k, _, _) => Some(k),
            _ => None,
        }
    }

    fn ship(&self) -> Option<u8> {
        match self {
            Op::Count(_, s) | Op::Give(_, _, s) | Op::Take(_, _, s) => *s,
            _ => None,
        }
    }
}

/// What a call that passed answers, and the change it makes.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Answer {
    /// Money and experience (a balance, or the amounts moved).
    Pair(u32, u32),
    /// A hull's count.
    Count(u16),
}

fn window(moves: &[Move], t: i64) -> Move {
    let mut sum = Move::default();
    for m in moves.iter().filter(|m| t - HOUR_MS < m.at && m.at <= t) {
        sum.earned_money += m.earned_money;
        sum.earned_exp += m.earned_exp;
        sum.spent_money += m.spent_money;
        sum.spent_exp += m.spent_exp;
        sum.given += m.given;
    }
    sum
}

/// Checks a call against the book and, if it passes and changes something,
/// applies it there and records it. `now` is host time.
fn call(
    sh: &mut Shared,
    (v, host): (&Rc<RefCell<Version>>, &Host),
    now: u64,
    pid: i64,
    (op, reason, notice): (&Op, &str, Option<Notice>),
) -> Result<Answer, &'static str> {
    // not_allowed
    let Some(access) = sh.access.clone() else {
        return Err("not_allowed");
    };
    let zero = match op {
        Op::Credit(..) => access.earn_per_player_hour == 0,
        Op::Debit(..) => access.spend_per_player_hour == 0,
        Op::Give(..) => access.items_per_player_hour == 0,
        _ => false,
    };
    if zero || op.key().is_some_and(|k| !access.items.contains(k)) {
        return Err("not_allowed");
    }
    let Some(book) = sh.ledger.clone() else {
        return Err("not_allowed");
    };
    let mut book = book.borrow_mut();
    if !book.here {
        return Err("not_here");
    }
    let Some(purse) = u16::try_from(pid).ok().and_then(|p| book.purses.get(&p)) else {
        return Err("no_wallet");
    };
    let most = match op.key() {
        Some(k) => match book.catalog.get(k) {
            Some(m) => *m,
            None => return Err("unknown_item"),
        },
        None => 0,
    };
    let ship = match op.ship() {
        Some(s) => s,
        None if op.key().is_some() && purse.ship >= 8 => return Err("wrong_ship"),
        None => purse.ship,
    };
    let held = op
        .key()
        .and_then(|k| purse.hulls.get(usize::from(ship))?.get(k).copied())
        .unwrap_or(0);
    match op {
        Op::Get => return Ok(Answer::Pair(purse.money, purse.exp)),
        Op::Count(..) => return Ok(Answer::Count(held)),
        _ => {}
    }
    // cap
    let cap = book.cap;
    let over = match op {
        Op::Credit(m, e) | Op::Debit(m, e) => *m > cap.money || *e > cap.exp,
        Op::Give(_, n, _) | Op::Take(_, n, _) => u32::from(*n) > cap.items,
        _ => false,
    };
    if over {
        return Err("cap");
    }
    // short, full
    match op {
        Op::Debit(m, e) if *m > purse.money || *e > purse.exp => return Err("short"),
        Op::Take(_, n, _) if *n > held => return Err("short"),
        Op::Give(_, n, _) if u32::from(held) + u32::from(*n) > u32::from(most) => {
            return Err("full");
        }
        _ => {}
    }
    // what it would apply
    let mut mv = Move::default();
    let (dm, de, count) = match op {
        Op::Credit(m, e) => {
            let am = purse.money.saturating_add(*m) - purse.money;
            let ae = purse.exp.saturating_add(*e) - purse.exp;
            if (am, ae) == (0, 0) {
                // nothing to add: no change, no row, no count
                return Ok(Answer::Pair(0, 0));
            }
            mv.earned_money = u64::from(am);
            mv.earned_exp = u64::from(ae);
            (i64::from(am), i64::from(ae), 0)
        }
        Op::Debit(m, e) => {
            mv.spent_money = u64::from(*m);
            mv.spent_exp = u64::from(*e);
            (-i64::from(*m), -i64::from(*e), 0)
        }
        Op::Give(_, n, _) => {
            mv.given = u64::from(*n);
            (0, 0, held + n)
        }
        Op::Take(_, n, _) => (0, 0, held - n),
        _ => (0, 0, 0),
    };
    // rate
    let t = i64::try_from(now)
        .unwrap_or(i64::MAX)
        .saturating_add(book.offset);
    let wkey = (sh.module.clone(), purse.name.clone());
    let sum = window(book.moves.get(&wkey).map_or(&[], Vec::as_slice), t);
    let earn = u64::from(access.earn_per_player_hour);
    let spend = u64::from(access.spend_per_player_hour);
    let past = sum.earned_money + mv.earned_money > earn
        || sum.earned_exp + mv.earned_exp > earn
        || sum.spent_money + mv.spent_money > spend
        || sum.spent_exp + mv.spent_exp > spend
        || sum.given + mv.given > u64::from(access.items_per_player_hour);
    if past {
        return Err("rate");
    }
    // busy
    while sh.changes.front().is_some_and(|&at| at + SECOND_MS <= now) {
        sh.changes.pop_front();
    }
    if sh.changes.len() >= CHANGES_PER_SECOND {
        return Err("busy");
    }
    // failed
    if book.fail {
        return Err("failed");
    }
    sh.changes.push_back(now);
    sh.used_ledger = true;
    mv.at = t;
    book.moves.entry(wkey).or_default().push(mv);
    let pid = u16::try_from(pid).unwrap_or(0);
    let Some(purse) = book.purses.get_mut(&pid) else {
        return Err("no_wallet");
    };
    let reason = reason.to_owned();
    match op {
        Op::Credit(..) | Op::Debit(..) => {
            purse.money = u32::try_from(i64::from(purse.money) + dm).unwrap_or(0);
            purse.exp = u32::try_from(i64::from(purse.exp) + de).unwrap_or(0);
            record(
                v,
                host,
                Out::Wallet {
                    pid,
                    money: dm,
                    exp: de,
                    reason,
                    notice,
                    at: t,
                },
            );
            Ok(Answer::Pair(
                u32::try_from(dm.unsigned_abs()).unwrap_or(0),
                u32::try_from(de.unsigned_abs()).unwrap_or(0),
            ))
        }
        _ => {
            let key = op.key().unwrap_or_default().to_owned();
            let hull = &mut purse.hulls[usize::from(ship)];
            if count == 0 {
                hull.remove(&key);
            } else {
                hull.insert(key.clone(), count);
            }
            record(
                v,
                host,
                Out::Item {
                    pid,
                    key,
                    ship,
                    delta: i32::from(count) - i32::from(held),
                    count,
                    reason,
                    at: t,
                },
            );
            Ok(Answer::Count(count))
        }
    }
}

fn answer(lua: &Lua, r: Result<Answer, &'static str>) -> mlua::Result<mlua::MultiValue> {
    use mlua::IntoLuaMulti;
    match r {
        Ok(Answer::Pair(a, b)) => (a, b).into_lua_multi(lua),
        Ok(Answer::Count(n)) => n.into_lua_multi(lua),
        Err(code) => (LuaValue::Nil, code).into_lua_multi(lua),
    }
}

fn amount(t: &Table, field: &str) -> mlua::Result<u32> {
    match t.raw_get::<LuaValue>(field)? {
        LuaValue::Nil => Ok(0),
        v => {
            let n = integer(&v, field)?;
            u32::try_from(n).map_err(|_| runtime(format!("{field} must be 0 to 4294967295")))
        }
    }
}

fn amounts(v: &LuaValue) -> mlua::Result<(u32, u32)> {
    let LuaValue::Table(t) = v else {
        return Err(runtime("the amounts must be a table"));
    };
    let pair = (amount(t, "money")?, amount(t, "exp")?);
    if pair == (0, 0) {
        return Err(runtime("money or exp must be more than 0"));
    }
    Ok(pair)
}

fn reason(v: &LuaValue) -> mlua::Result<String> {
    let b = string(v, "the reason")?;
    if b.is_empty() || b.len() > MAX_REASON {
        return Err(runtime(format!("the reason is 1 to {MAX_REASON} bytes")));
    }
    Ok(String::from_utf8_lossy(&b).into_owned())
}

fn notice(v: &LuaValue) -> mlua::Result<Option<Notice>> {
    let t = match v {
        LuaValue::Nil => return Ok(None),
        LuaValue::Table(t) => t,
        _ => return Err(runtime("the notice must be a table")),
    };
    let kind = match t.raw_get::<LuaValue>("kind")? {
        LuaValue::Nil => NOTICE_KINDS[0],
        k => {
            let k = string(&k, "the notice kind")?;
            NOTICE_KINDS
                .iter()
                .find(|n| n.as_bytes() == k.as_slice())
                .copied()
                .ok_or_else(|| runtime("unknown notice kind"))?
        }
    };
    let text = match t.raw_get::<LuaValue>("text")? {
        LuaValue::Nil => String::new(),
        s => {
            let b = string(&s, "the notice text")?;
            if b.len() > MAX_NOTICE_TEXT {
                return Err(runtime(format!(
                    "the notice text is over {MAX_NOTICE_TEXT} bytes"
                )));
            }
            String::from_utf8_lossy(&b).into_owned()
        }
    };
    Ok(Some(Notice { kind, text }))
}

fn item_key(v: &LuaValue) -> mlua::Result<String> {
    Ok(String::from_utf8_lossy(&string(v, "the item key")?).into_owned())
}

fn count(v: &LuaValue) -> mlua::Result<u16> {
    let n = integer(v, "the count")?;
    if !(1..=MAX_COUNT).contains(&n) {
        return Err(runtime(format!("the count must be 1 to {MAX_COUNT}")));
    }
    u16::try_from(n).map_err(|_| runtime("the count"))
}

fn ship(v: &LuaValue) -> mlua::Result<Option<u8>> {
    match v {
        LuaValue::Nil => Ok(None),
        v => {
            let n = integer(v, "the ship")?;
            match u8::try_from(n) {
                Ok(s) if s < 8 => Ok(Some(s)),
                _ => Err(runtime("the ship must be 0 to 7")),
            }
        }
    }
}

fn pid(v: &LuaValue) -> mlua::Result<i64> {
    integer(v, "the player id")
}

type Args = (LuaValue, LuaValue, LuaValue, LuaValue, LuaValue);
/// A call's arguments after the pid, checked: the call, its reason and its
/// notice.
type Parsed = mlua::Result<(Op, String, Option<Notice>)>;

/// Adds `wallet`, `items` and `pstore` to a module's globals.
pub(crate) fn install(api: &ServerApi, lua: &Lua, env: &Table, host: &Host) -> mlua::Result<()> {
    let wallet = lua.create_table()?;
    let items = lua.create_table()?;
    let make = |parse: fn(&Args) -> Parsed| {
        let (s, v, h) = (api.shared.clone(), api.version.clone(), host.clone());
        lua.create_function(move |lua, args: Args| {
            let p = pid(&args.0)?;
            let (op, why, note) = parse(&args)?;
            let now = h.now_ms();
            let r = call(&mut s.borrow_mut(), (&v, &h), now, p, (&op, &why, note));
            answer(lua, r)
        })
    };
    wallet.raw_set("get", make(|_| Ok((Op::Get, String::new(), None)))?)?;
    wallet.raw_set(
        "credit",
        make(|a| {
            let (m, e) = amounts(&a.1)?;
            Ok((Op::Credit(m, e), reason(&a.2)?, notice(&a.3)?))
        })?,
    )?;
    wallet.raw_set(
        "debit",
        make(|a| {
            let (m, e) = amounts(&a.1)?;
            Ok((Op::Debit(m, e), reason(&a.2)?, notice(&a.3)?))
        })?,
    )?;
    items.raw_set(
        "count",
        make(|a| Ok((Op::Count(item_key(&a.1)?, ship(&a.2)?), String::new(), None)))?,
    )?;
    items.raw_set(
        "give",
        make(|a| {
            let op = Op::Give(item_key(&a.1)?, count(&a.2)?, ship(&a.4)?);
            Ok((op, reason(&a.3)?, None))
        })?,
    )?;
    items.raw_set(
        "take",
        make(|a| {
            let op = Op::Take(item_key(&a.1)?, count(&a.2)?, ship(&a.4)?);
            Ok((op, reason(&a.3)?, None))
        })?,
    )?;
    env.raw_set("wallet", wallet)?;
    env.raw_set("items", items)?;

    let pstore = lua.create_table()?;
    let s = api.shared.clone();
    pstore.raw_set(
        "get",
        lua.create_function(move |lua, (p, key): (LuaValue, LuaValue)| {
            let sh = s.borrow();
            let name = player_name(&sh, &p)?;
            let key = pstore_key(&key)?;
            if sh.store_none {
                return Ok(LuaValue::Nil);
            }
            let ps = sh.pstore.borrow();
            match ps.data.get(&name).and_then(|m| m.get(&key)) {
                Some(v) => Ok(LuaValue::String(lua.create_string(v)?)),
                None => Ok(LuaValue::Nil),
            }
        })?,
    )?;
    let s = api.shared.clone();
    pstore.raw_set(
        "set",
        lua.create_function(move |_, (p, key, value): (LuaValue, LuaValue, LuaValue)| {
            let sh = s.borrow();
            let name = player_name(&sh, &p)?;
            let key = pstore_key(&key)?;
            let value = match &value {
                LuaValue::Nil => None,
                LuaValue::String(v) => Some(String::from_utf8_lossy(&v.as_bytes()).into_owned()),
                _ => return Err(runtime("a saved value must be a string or nil")),
            };
            if sh.store_none {
                return Err(runtime("this module keeps no saved data"));
            }
            let mut ps = sh.pstore.borrow_mut();
            let old = ps
                .data
                .get(&name)
                .and_then(|m| m.get(&key))
                .map_or(0, |v| key.len() + v.len());
            let new = value.as_ref().map_or(0, |v| key.len() + v.len());
            if ps.size(&name) - old + new > MAX_PSTORE {
                return Err(limit(format!(
                    "the player's saved data would be over {MAX_PSTORE} bytes"
                )));
            }
            let m = ps.data.entry(name.clone()).or_default();
            match value {
                Some(v) => m.insert(key, v),
                None => m.remove(&key),
            };
            ps.dirty.insert(name);
            Ok(())
        })?,
    )?;
    env.raw_set("pstore", pstore)?;
    Ok(())
}

/// The lower-case name of the arena's player `p`, or a `runtime` error.
fn player_name(sh: &Shared, p: &LuaValue) -> mlua::Result<String> {
    let pid = pid(p)?;
    sh.players
        .iter()
        .find(|pl| i64::from(pl.pid) == pid)
        .map(|pl| pl.name.to_ascii_lowercase())
        .ok_or_else(|| runtime("no such player in the arena"))
}

fn pstore_key(key: &LuaValue) -> mlua::Result<String> {
    let b = string(key, "a saved-data key")?;
    if b.is_empty() || b.len() > MAX_PSTORE_KEY {
        return Err(runtime(format!(
            "a saved-data key is 1 to {MAX_PSTORE_KEY} bytes"
        )));
    }
    Ok(String::from_utf8_lossy(&b).into_owned())
}

/// The changes in `moves` that still count at `t` (book clock).
pub fn recent(moves: &[Move], t: i64) -> Vec<Move> {
    moves
        .iter()
        .filter(|m| t - HOUR_MS < m.at)
        .copied()
        .collect()
}
