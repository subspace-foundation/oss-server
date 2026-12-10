//! The globals `lua-server-api` 0.5.0 adds: `wallet` and `items`, which go
//! through the zone's native ledger, and `pstore`, per-player data; and
//! 0.7.0's `items.info` and `ledger.transact`.
//!
//! A module never writes a balance. A call is checked, in the order of the
//! spec's codes, against the zone's ledger itself (a [`Store`]: the `items`
//! module's accounts in a zone, a [`Book`] in the conformance tests), and
//! one that passes is stored there, in one transaction, before the call
//! returns: all of it or, answered `failed`, none of it. Later calls, of
//! this module or any other, nested or not, see it. The call also records
//! an [`Out`], from which the host tells the player (`REWARD`, `INVENTORY`)
//! once the call is over.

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
/// The most steps one transaction may have.
pub const MAX_STEPS: usize = 16;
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

/// One player's wallet as a module sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Purse {
    /// The name the ledger keeps it under (the windows' key).
    pub name: String,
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
    /// When, on the store's clock (ms).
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

impl Move {
    fn add(&mut self, m: &Move) {
        self.earned_money += m.earned_money;
        self.earned_exp += m.earned_exp;
        self.spent_money += m.spent_money;
        self.spent_exp += m.spent_exp;
        self.given += m.given;
    }
}

/// The sum of `moves` that count at `t`: every change after `t - HOUR_MS`.
/// A change stamped later than `t` (the clock stepped back) still counts.
pub fn window(moves: &[Move], t: i64) -> Move {
    let mut sum = Move::default();
    for m in moves.iter().filter(|m| m.at > t - HOUR_MS) {
        sum.add(m);
    }
    sum
}

/// What a change the ledger allowed does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// Money and experience moved (negative for a debit).
    Wallet {
        /// Money.
        money: i64,
        /// Experience.
        exp: i64,
    },
    /// Items of `key` moved in hull `ship` (negative for a take), leaving
    /// `count`.
    Item {
        /// Item key.
        key: String,
        /// Hull, 0-7.
        ship: u8,
        /// Items moved.
        delta: i32,
        /// The hull's count afterwards.
        count: u16,
    },
}

/// A change to store: whose, by which module, why, when, and what.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    /// Player.
    pub pid: u16,
    /// The module's name.
    pub module: String,
    /// The module's reason.
    pub reason: String,
    /// When, on the store's clock.
    pub at: i64,
    /// The change.
    pub change: Change,
}

/// The ledger a module's calls go to.
pub trait Store: std::fmt::Debug {
    /// `pid`'s wallet, if they have one.
    fn purse(&self, pid: u16) -> Option<Purse>;
    /// The most one hull holds of `key`, if the catalogue has it.
    fn most(&self, key: &str) -> Option<u16>;
    /// The store's clock (ms), never going back; `host` is host time.
    fn now(&mut self, host: u64) -> i64;
    /// What `module` moved for the player stored as `name` in the hour
    /// before `t`.
    fn window(&mut self, module: &str, name: &str, t: i64) -> Move;
    /// Stores `c`, all of it or none: the wallet, the hull and the ledger
    /// row with the module and reason, in one transaction, then counts it
    /// in the windows. `Err` if it couldn't be stored; nothing changed then.
    fn commit(&mut self, c: &Commit) -> Result<(), String>;
    /// The item's number in the zone's catalogue, if it has `key`.
    fn id(&self, key: &str) -> Option<u16>;
    /// Stores `cs` in order, each against the state the earlier ones leave,
    /// all in one transaction or none, one row each, the rows sharing a
    /// `txn` id no other transaction has; returns the id.
    fn commit_all(&mut self, cs: &[Commit]) -> Result<i64, String>;
}

/// An in-memory ledger: the conformance tests' (`host.ledger`).
#[derive(Clone, Debug, Default)]
pub struct Book {
    /// Changes can't be stored.
    pub fail: bool,
    /// Item key → the most one hull holds.
    pub catalog: BTreeMap<String, u16>,
    /// Wallets, by pid.
    pub purses: BTreeMap<u16, Purse>,
    /// Changes, by module and [`Purse::name`].
    pub moves: HashMap<(String, String), Vec<Move>>,
    /// Item key → its number; empty: the catalogue's keys numbered in
    /// order from 1.
    pub ids: BTreeMap<String, u16>,
    /// Transactions stored so far: the last `txn` id.
    pub txns: i64,
}

impl Store for Book {
    fn purse(&self, pid: u16) -> Option<Purse> {
        self.purses.get(&pid).cloned()
    }

    fn most(&self, key: &str) -> Option<u16> {
        self.catalog.get(key).copied()
    }

    fn now(&mut self, host: u64) -> i64 {
        i64::try_from(host).unwrap_or(i64::MAX)
    }

    fn window(&mut self, module: &str, name: &str, t: i64) -> Move {
        let k = (module.to_owned(), name.to_owned());
        window(self.moves.get(&k).map_or(&[], Vec::as_slice), t)
    }

    fn commit(&mut self, c: &Commit) -> Result<(), String> {
        self.store(std::slice::from_ref(c))
    }

    fn id(&self, key: &str) -> Option<u16> {
        if !self.ids.is_empty() {
            return self.ids.get(key).copied();
        }
        let i = self.catalog.keys().position(|k| k == key)?;
        u16::try_from(i + 1).ok()
    }

    fn commit_all(&mut self, cs: &[Commit]) -> Result<i64, String> {
        self.store(cs)?;
        self.txns += 1;
        Ok(self.txns)
    }
}

impl Book {
    /// Applies `cs` in order, all or none.
    fn store(&mut self, cs: &[Commit]) -> Result<(), String> {
        if self.fail {
            return Err("the test ledger fails".into());
        }
        let mut purses = self.purses.clone();
        let mut moves = Vec::with_capacity(cs.len());
        for c in cs {
            let p = purses.get_mut(&c.pid).ok_or("no wallet")?;
            moves.push(((c.module.clone(), p.name.clone()), apply(p, c)?));
        }
        self.purses = purses;
        for (k, mv) in moves {
            self.moves.entry(k).or_default().push(mv);
        }
        Ok(())
    }
}

/// Applies `c` to `p`; what the hourly limits count of it.
pub fn apply(p: &mut Purse, c: &Commit) -> Result<Move, String> {
    let mut mv = Move {
        at: c.at,
        ..Move::default()
    };
    match &c.change {
        Change::Wallet { money, exp } => {
            p.money =
                u32::try_from(i64::from(p.money) + money).map_err(|_| "money out of range")?;
            p.exp = u32::try_from(i64::from(p.exp) + exp).map_err(|_| "exp out of range")?;
            mv.earned_money = money.max(&0).unsigned_abs();
            mv.spent_money = money.min(&0).unsigned_abs();
            mv.earned_exp = exp.max(&0).unsigned_abs();
            mv.spent_exp = exp.min(&0).unsigned_abs();
        }
        Change::Item {
            key,
            ship,
            delta,
            count,
        } => {
            let hull = p.hulls.get_mut(usize::from(*ship)).ok_or("no such hull")?;
            if *count == 0 {
                hull.remove(key);
            } else {
                hull.insert(key.clone(), *count);
            }
            mv.given = u64::from(delta.max(&0).unsigned_abs());
        }
    }
    Ok(mv)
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
/// key → value, both raw bytes.
#[derive(Debug, Default)]
pub struct PlayerStore {
    /// The data of the players loaded so far.
    pub data: BTreeMap<String, BTreeMap<Vec<u8>, Vec<u8>>>,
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

/// What one call or step comes to once checked.
enum Checked {
    /// A call that changes nothing by its kind: `get`, `count`.
    Read(Answer),
    /// A change that would move nothing (a credit to a full balance).
    Nothing,
    /// A change to store.
    Change(Commit),
}

/// What a call or a transaction has checked so far: the purses as its
/// earlier steps leave them, what each player's steps moved per direction
/// (for the cap), and what they moved per stored name (for the hourly
/// limits).
#[derive(Default)]
struct Draft {
    purses: HashMap<u16, Purse>,
    capped: HashMap<(u16, u8), (u64, u64, u64)>,
    moved: HashMap<String, Move>,
}

/// Checks one call or step against the store and `d`, in the order of the
/// spec's codes up to `rate`, and on a change applies it to `d`. `t` is the
/// store's clock.
fn check(
    sh: &Shared,
    store: &mut dyn Store,
    d: &mut Draft,
    t: i64,
    pid: i64,
    (op, reason): (&Op, &str),
) -> Result<Checked, &'static str> {
    // not_allowed
    let Some(access) = sh.access.as_ref() else {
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
    // 0.6.0: never a bot, whatever the access
    if u16::try_from(pid)
        .ok()
        .is_some_and(|p| sh.players.iter().any(|pl| pl.pid == p && pl.bot))
    {
        return Err("not_allowed");
    }
    if !sh.here {
        return Err("not_here");
    }
    // only the arena's players, then only those with a wallet
    let player = u16::try_from(pid)
        .ok()
        .and_then(|p| sh.players.iter().find(|pl| pl.pid == p));
    let Some((pid, cur_ship)) = player.map(|pl| (pl.pid, pl.ship)) else {
        return Err("no_wallet");
    };
    let purse = match d.purses.entry(pid) {
        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
        std::collections::hash_map::Entry::Vacant(e) => {
            e.insert(store.purse(pid).ok_or("no_wallet")?)
        }
    };
    let purse = &*purse;
    let most = match op.key() {
        Some(k) => store.most(k).ok_or("unknown_item")?,
        None => 0,
    };
    let ship = match op.ship() {
        Some(s) => s,
        None if op.key().is_some() && cur_ship >= 8 => return Err("wrong_ship"),
        None => cur_ship.min(7),
    };
    let held = op
        .key()
        .and_then(|k| purse.hulls.get(usize::from(ship))?.get(k).copied())
        .unwrap_or(0);
    match op {
        Op::Get => return Ok(Checked::Read(Answer::Pair(purse.money, purse.exp))),
        Op::Count(..) => return Ok(Checked::Read(Answer::Count(held))),
        _ => {}
    }
    // cap: per player and direction, over every step so far (0.7.0)
    let (dir, add) = match op {
        Op::Credit(m, e) => (0, (u64::from(*m), u64::from(*e), 0)),
        Op::Debit(m, e) => (1, (u64::from(*m), u64::from(*e), 0)),
        Op::Give(_, n, _) => (2, (0, 0, u64::from(*n))),
        Op::Take(_, n, _) => (3, (0, 0, u64::from(*n))),
        Op::Get | Op::Count(..) => return Err("no_wallet"),
    };
    let sum = d.capped.get(&(pid, dir)).copied().unwrap_or_default();
    let sum = (sum.0 + add.0, sum.1 + add.1, sum.2 + add.2);
    let cap = sh.cap;
    if sum.0 > u64::from(cap.money) || sum.1 > u64::from(cap.exp) || sum.2 > u64::from(cap.items) {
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
    let change = match op {
        Op::Credit(m, e) => {
            let am = purse.money.saturating_add(*m) - purse.money;
            let ae = purse.exp.saturating_add(*e) - purse.exp;
            if (am, ae) == (0, 0) {
                // nothing to add: no change, no row, no count
                d.capped.insert((pid, dir), sum);
                return Ok(Checked::Nothing);
            }
            Change::Wallet {
                money: i64::from(am),
                exp: i64::from(ae),
            }
        }
        Op::Debit(m, e) => Change::Wallet {
            money: -i64::from(*m),
            exp: -i64::from(*e),
        },
        Op::Give(k, n, _) | Op::Take(k, n, _) => {
            let give = matches!(op, Op::Give(..));
            Change::Item {
                key: k.clone(),
                ship,
                delta: if give { i32::from(*n) } else { -i32::from(*n) },
                count: if give { held + n } else { held - n },
            }
        }
        Op::Get | Op::Count(..) => return Err("no_wallet"),
    };
    // rate: the store's window, the earlier steps, and this one
    let name = purse.name.clone();
    let c = Commit {
        pid,
        module: sh.module.clone(),
        reason: reason.to_owned(),
        at: t,
        change,
    };
    let mut after = purse.clone();
    let mv = apply(&mut after, &c).map_err(|_| "failed")?;
    let mut total = store.window(&sh.module, &name, t);
    let mut moved = d.moved.get(&name).copied().unwrap_or_default();
    moved.add(&mv);
    total.add(&moved);
    let earn = u64::from(access.earn_per_player_hour);
    let spend = u64::from(access.spend_per_player_hour);
    if total.earned_money > earn
        || total.earned_exp > earn
        || total.spent_money > spend
        || total.spent_exp > spend
        || total.given > u64::from(access.items_per_player_hour)
    {
        return Err("rate");
    }
    d.capped.insert((pid, dir), sum);
    d.moved.insert(name, moved);
    d.purses.insert(pid, after);
    Ok(Checked::Change(c))
}

/// Drops changes older than [`SECOND_MS`] and answers whether `n` more fit
/// in [`CHANGES_PER_SECOND`].
fn room(sh: &mut Shared, now: u64, n: usize) -> bool {
    while sh.changes.front().is_some_and(|&at| at + SECOND_MS <= now) {
        sh.changes.pop_front();
    }
    sh.changes.len() + n <= CHANGES_PER_SECOND
}

/// Records a stored change for the host to tell the player.
fn told(
    (v, host): (&Rc<RefCell<Version>>, &Host),
    c: Commit,
    notice: Option<Notice>,
    txn: Option<i64>,
) -> Answer {
    let Commit {
        pid,
        reason,
        change,
        ..
    } = c;
    match change {
        Change::Wallet { money, exp } => {
            record(
                v,
                host,
                Out::Wallet {
                    pid,
                    money,
                    exp,
                    reason,
                    notice,
                    txn,
                },
            );
            Answer::Pair(
                u32::try_from(money.unsigned_abs()).unwrap_or(0),
                u32::try_from(exp.unsigned_abs()).unwrap_or(0),
            )
        }
        Change::Item {
            key,
            ship,
            delta,
            count,
        } => {
            record(
                v,
                host,
                Out::Item {
                    pid,
                    key,
                    ship,
                    delta,
                    count,
                    reason,
                    txn,
                },
            );
            Answer::Count(count)
        }
    }
}

/// Checks a call against the store and, if it passes and changes something,
/// stores it there and records it. `now` is host time.
fn call(
    sh: &mut Shared,
    vh: (&Rc<RefCell<Version>>, &Host),
    now: u64,
    pid: i64,
    (op, reason, notice): (&Op, &str, Option<Notice>),
) -> Result<Answer, &'static str> {
    if sh.access.is_none() {
        return Err("not_allowed");
    }
    let Some(store) = sh.ledger.clone() else {
        return Err("not_allowed");
    };
    let mut store = store.borrow_mut();
    let t = store.now(now);
    let c = match check(sh, &mut *store, &mut Draft::default(), t, pid, (op, reason))? {
        Checked::Read(a) => return Ok(a),
        Checked::Nothing => return Ok(Answer::Pair(0, 0)),
        Checked::Change(c) => c,
    };
    // busy
    if !room(sh, now, 1) {
        return Err("busy");
    }
    // failed
    if let Err(e) = store.commit(&c) {
        tracing::warn!(target: "lua", module = %sh.module, pid = c.pid, "ledger change not stored: {e}");
        sh.failures.push(c.reason);
        return Err("failed");
    }
    sh.changes.push_back(now);
    sh.used_ledger = true;
    Ok(told(vh, c, notice, None))
}

/// How a transaction was refused: the code, and the 1-based step for a
/// step's refusal.
type Refusal = (&'static str, Option<usize>);

/// `ledger.transact` (0.7.0): checks every step in order against the state
/// the earlier ones leave, then the 20-per-second limit with each changing
/// step as one call, then stores them all in one transaction, or nothing.
fn transact(
    sh: &mut Shared,
    vh: (&Rc<RefCell<Version>>, &Host),
    now: u64,
    steps: &[(i64, Op)],
    (reason, notice): (&str, Option<Notice>),
) -> Result<(), Refusal> {
    let store = match (&sh.access, sh.ledger.clone()) {
        (Some(_), Some(s)) => s,
        _ => return Err(("not_allowed", Some(1))),
    };
    let mut store = store.borrow_mut();
    let t = store.now(now);
    let mut d = Draft::default();
    let mut commits = Vec::with_capacity(steps.len());
    for (i, (pid, op)) in steps.iter().enumerate() {
        match check(sh, &mut *store, &mut d, t, *pid, (op, reason)) {
            Ok(Checked::Change(c)) => commits.push(c),
            Ok(_) => {}
            Err(code) => return Err((code, Some(i + 1))),
        }
    }
    // busy: every changing step is a call; a transaction changing nothing
    // is one
    let n = commits.len().max(1);
    if !room(sh, now, n) {
        return Err(("busy", None));
    }
    if commits.is_empty() {
        sh.changes.push_back(now);
        return Ok(());
    }
    // failed
    let txn = match store.commit_all(&commits) {
        Ok(txn) => txn,
        Err(e) => {
            tracing::warn!(target: "lua", module = %sh.module, "ledger transaction not stored: {e}");
            sh.failures.push(reason.to_owned());
            return Err(("failed", None));
        }
    };
    drop(store);
    sh.changes.extend(std::iter::repeat_n(now, n));
    sh.used_ledger = true;
    for c in commits {
        let note = matches!(c.change, Change::Wallet { .. })
            .then(|| notice.clone())
            .flatten();
        told(vh, c, note, Some(txn));
    }
    Ok(())
}

/// One `ledger.transact` step, checked as its single call's arguments are.
fn step(v: &LuaValue) -> mlua::Result<(i64, Op)> {
    let LuaValue::Table(t) = v else {
        return Err(runtime("each step must be a table"));
    };
    let op = t.raw_get::<LuaValue>("op")?;
    let op = string(&op, "the step's op")?;
    let p = pid(&t.raw_get::<LuaValue>("pid")?)?;
    let op = match op.as_slice() {
        b"credit" | b"debit" => {
            let (m, e) = amounts(&t.raw_get::<LuaValue>("amounts")?)?;
            if op.as_slice() == b"credit" {
                Op::Credit(m, e)
            } else {
                Op::Debit(m, e)
            }
        }
        b"give" | b"take" => {
            let k = item_key(&t.raw_get::<LuaValue>("key")?)?;
            let n = count(&t.raw_get::<LuaValue>("count")?)?;
            let s = ship(&t.raw_get::<LuaValue>("ship")?)?;
            if op.as_slice() == b"give" {
                Op::Give(k, n, s)
            } else {
                Op::Take(k, n, s)
            }
        }
        _ => return Err(runtime("a step's op is credit, debit, give or take")),
    };
    Ok((p, op))
}

/// `ledger.transact`'s steps: a list of 1 to [`MAX_STEPS`] tables.
fn steps(v: &LuaValue) -> mlua::Result<Vec<(i64, Op)>> {
    let LuaValue::Table(t) = v else {
        return Err(runtime("the steps must be a list"));
    };
    let n = t.raw_len();
    if n == 0 || n > MAX_STEPS || t.clone().pairs::<LuaValue, LuaValue>().count() != n {
        return Err(runtime(format!(
            "the steps must be a list of 1 to {MAX_STEPS} tables"
        )));
    }
    (1..=n).map(|i| step(&t.raw_get::<LuaValue>(i)?)).collect()
}

/// `items.info` (0.7.0): the item's number and most per hull.
fn info(sh: &Shared, key: &str) -> Result<(u16, u16), &'static str> {
    let ok = sh.access.as_ref().is_some_and(|a| a.items.contains(key));
    let (true, Some(store)) = (ok, sh.ledger.clone()) else {
        return Err("not_allowed");
    };
    let store = store.borrow();
    match (store.id(key), store.most(key)) {
        (Some(id), Some(most)) => Ok((id, most)),
        _ => Err("unknown_item"),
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
            if let Err(code) = r {
                tracing::info!(target: "lua", module = %s.borrow().module, pid = p, code, "ledger call refused");
            }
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
    let s = api.shared.clone();
    items.raw_set(
        "info",
        lua.create_function(move |lua, key: LuaValue| {
            use mlua::IntoLuaMulti;
            let key = item_key(&key)?;
            match info(&s.borrow(), &key) {
                Ok((id, most)) => {
                    let t = lua.create_table()?;
                    t.raw_set("id", id)?;
                    t.raw_set("most", most)?;
                    t.into_lua_multi(lua)
                }
                Err(code) => (LuaValue::Nil, code).into_lua_multi(lua),
            }
        })?,
    )?;
    env.raw_set("wallet", wallet)?;
    env.raw_set("items", items)?;

    let ledger = lua.create_table()?;
    let (s, v, h) = (api.shared.clone(), api.version.clone(), host.clone());
    ledger.raw_set(
        "transact",
        lua.create_function(
            move |lua, (list, why, note): (LuaValue, LuaValue, LuaValue)| {
                use mlua::IntoLuaMulti;
                let list = steps(&list)?;
                let (why, note) = (reason(&why)?, notice(&note)?);
                let now = h.now_ms();
                let r = transact(&mut s.borrow_mut(), (&v, &h), now, &list, (&why, note));
                match r {
                    Ok(()) => true.into_lua_multi(lua),
                    Err((code, at)) => {
                        tracing::info!(target: "lua", module = %s.borrow().module, code, step = at, "ledger transaction refused");
                        match at {
                            Some(i) => (LuaValue::Nil, code, i).into_lua_multi(lua),
                            None => (LuaValue::Nil, code).into_lua_multi(lua),
                        }
                    }
                }
            },
        )?,
    )?;
    env.raw_set("ledger", ledger)?;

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
                Some(v) => Ok(LuaValue::String(lua.create_string(v.as_slice())?)),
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
                LuaValue::String(v) => Some(v.as_bytes().to_vec()),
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

fn pstore_key(key: &LuaValue) -> mlua::Result<Vec<u8>> {
    let b = string(key, "a saved-data key")?;
    if b.is_empty() || b.len() > MAX_PSTORE_KEY {
        return Err(runtime(format!(
            "a saved-data key is 1 to {MAX_PSTORE_KEY} bytes"
        )));
    }
    Ok(b)
}

/// The changes in `moves` that still count at `t` (store clock).
pub fn recent(moves: &[Move], t: i64) -> Vec<Move> {
    moves
        .iter()
        .filter(|m| m.at > t - HOUR_MS)
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn earned(at: i64, money: u64) -> Move {
        Move {
            at,
            earned_money: money,
            ..Move::default()
        }
    }

    #[test]
    fn a_window_counts_the_last_hour_and_rows_stamped_later() {
        let moves = [earned(0, 1), earned(1000, 10), earned(9_000_000, 100)];
        // (t - 1h, t]: 0 is out at 3_600_000, 1000 in
        assert_eq!(window(&moves, 3_600_000).earned_money, 110);
        // the clock stepped back to 2000: the row stamped later still counts
        assert_eq!(window(&moves, 2000).earned_money, 111);
    }
}
