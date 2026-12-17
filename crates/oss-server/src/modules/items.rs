//! `items`: money, per-hull item inventories and a shop (spec page `shop`,
//! 0.2.0 draft).
//!
//! `Items:PackStatItems` defaults to off. Set it to yes to allow pack items with stat-changing props.
//!
//! Every player has money (a u32) and, for each of the eight ships, a hull
//! holding items from the zone's catalogue. An item may change its hull's
//! ship settings ("energy +150"); the change reaches its owner alone, through
//! the ordinary per-player settings packet. Because each hull's changes are
//! applied to that ship's own settings, they hold through death and ship
//! changes without being sent again.
//!
//! Players with the shop pack (`Items:Pack`, default [`DEFAULT_PACK`]) talk
//! to the module with the page's `DATA` messages; everyone else, Continuum
//! included, uses the chat commands `?buy`, `?sell`, `?use`, `?money`,
//! `?shop`, `?iteminfo` and `?shipitems`. Both go through the page's request
//! rules ([`shop::handle`]), so both are refused for the same reasons.
//!
//! **Abilities.** An item with `Ability = <name>` is usable (`USE`, `?use`);
//! `Consumed = 1` uses one up per use and `Cooldown` sets the ticks between
//! uses. They work only in arenas with `Items:Abilities = 1`. What each does,
//! and the messages it refuses with, are in [`super::abilities`]. A use is
//! checked by the ability, then stored, then applied: a refused one costs
//! nothing. Cooldowns are the server's, kept per player and item for the
//! session and, in memory, across a reconnect (not a restart): a ship
//! change, a death or logging in again doesn't reset them, and an item's
//! cooldown follows it to whichever hull uses it next. The pack is sent
//! `COOLDOWN` for every item of the hull still cooling down on entering an
//! arena and on each ship change.
//!
//! **Storage.** Money, experience, hulls and a ledger of every money or
//! experience change live in the `persist` module's SQLite database, in
//! their own tables; columns added since the first version are added in
//! place to an existing database. Experience is earned (see the `rewards`
//! module); only a Lua module's debit takes it away. Each change is
//! written there before it is applied, in one transaction, so a restart or a
//! crash loses nothing and never applies half a purchase. `persist` must be
//! loaded first.
//!
//! **Accounts.** Every logged-in player's money, experience and hulls are
//! kept in one [`Accounts`] object on the game thread, which holds the
//! database handle too. Lua modules (`lua-server-api` 0.5.0) change them
//! through it while their call runs ([`Store`]): items by their `Key` in the
//! catalogue, each change stored first, as a ledger row with the module's
//! name (`module`), the time in unix milliseconds (`at_ms`) and the items
//! moved (`item_delta`), from which the module's hourly limits are counted.
//!
//! **Abuse.** Requests from one player are limited to `Items:Burst` within
//! `Items:Window` ticks; a request over the limit is answered `busy`, and one
//! over twice the limit is dropped unanswered. A pack request that repeats
//! the `req`, action, item and count of one answered in the last
//! [`REPLAY_TICKS`] is answered with the first answer again and not applied
//! a second time. Shop messages meant for clients are dropped when a client
//! sends them. Nothing here disconnects anyone.
//!
//! **Experience and rewards.** Every `INVENTORY` carries the player's
//! experience (shop 0.2.0; a 0.1 pack ignores it). A wallet change made with
//! a [`Notice`] (the `rewards` module's payments and staff commands) first
//! sends the pack holder a `REWARD` with the change as made, after
//! saturating, then the `INVENTORY` with the new totals. A change of nothing
//! sends neither. Buying, selling and using never send `REWARD`.
//!
//! **Arenas.** Load the module zone-wide and attach it to the arenas where
//! the shop runs (`Modules:AttachModules`). Money and hulls are zone-wide;
//! the shop, its commands and the items' effects are only in attached
//! arenas. Don't attach `buy` (points for prizes) to the same arena: both
//! answer `?buy`.
//!
//! **The catalogue** is read from the global configuration when the module
//! loads:
//!
//! ```ini
//! [Items]
//! Pack = example.shop      ; the shop pack this module serves
//! StartMoney = 1000        ; a new player's money
//! Burst = 8                ; requests per window
//! Window = 100             ; ticks
//! Category1 = Hull         ; category ids 1-255 and names
//!
//! [Item1]                  ; item ids 1-65535
//! Name = Capacitor Cell
//! Description = Stores more energy.
//! Category = 1
//! Buy = 400                ; 0: not for sale
//! Sell = 200               ; 0: cannot be sold
//! Ships = all              ; or ship names / numbers 1-8, space separated
//! Max = 4                  ; most a hull holds
//! Props = energy:150       ; key:delta, space separated; see EFFECTS
//! ```
//!
//! Per arena, `Items:SafeZoneOnly = 1` allows buying and selling only in a
//! safe zone (default 0: anywhere). The safe-zone bit is the one the client
//! reports in its position packets, so it is trusted as sent; a modified
//! client can claim it.
//!
//! Per arena, `Items:Shop = 0` (default 1) keeps the ledger running there
//! (wallets, `INVENTORY`, `REWARD`, item effects, `?money`) but turns the
//! native shop off, so a Lua module can run one on the same pack: no
//! `CATALOG` or cooldowns on entry, no answer to `CATALOG_REQ`, `BUY`,
//! `SELL` or `USE`, and no `?buy`, `?sell`, `?use`, `?shop`, `?iteminfo` or
//! `?shipitems` in that arena. The commands are decided when the module
//! attaches to the arena; the rest follows the arena's settings as they are.
//!
//! The module doesn't check that an item's `Sell` is at most its `Buy`. Keep
//! it so, or players can make money by buying and selling the same item.
//!
//! Written from the `shop` spec page; no other shop implementation's code or
//! data was used.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

use oss_proto::ext::shop::{
    self, Catalog, Category, Item, Prop, Ready, Request, ShopMessage, ShopPlayer, Stack, status,
};
use rusqlite::{Connection, OptionalExtension, params};

use super::arenaman::{ArenaAction, ArenaActionKind};
use crate::arena::ArenaId;
use crate::clientset::{OverrideKey, names::SHIP_NAMES};
use crate::commands::Invocation;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::time::Ticks;
use crate::zone::Zone;

use super::abilities;
use super::arenaman::SendSettings;
use super::chat::message;
use super::clientset::ClientSettings;
use super::core::{Action, PlayerAction};
use super::extension::{self, ExtensionData};
use super::game::{Kill, ShipFreqChange};
use super::persist;
use crate::lua::ledger::{Change as LuaChange, Commit, Move, Purse, Store};

/// The pack served when `Items:Pack` is not set: the spec's reference pack.
pub const DEFAULT_PACK: &str = "example.shop";
/// A new player's money when `Items:StartMoney` is not set.
pub const DEFAULT_START_MONEY: u32 = 1000;
/// Requests per window when `Items:Burst` is not set.
pub const DEFAULT_BURST: u32 = 8;
/// The window in ticks when `Items:Window` is not set.
pub const DEFAULT_WINDOW: u64 = 100;
/// How long a pack request is remembered for replay checks (10 s).
pub const REPLAY_TICKS: u64 = 1000;
/// How many recent pack requests are remembered per player.
pub const REPLAY_MEMORY: usize = 32;
/// The spec's minimum gap between answered `CATALOG_REQ`s (10 s).
pub const CATALOG_REQ_TICKS: u64 = 1000;
/// ASSS's safe-zone status bit.
const SAFE_ZONE: u8 = 0x20;

/// What an item prop changes: the prop key and the ship settings (in the
/// ship's own section) it adds its delta to.
pub const EFFECTS: &[(&str, &[&str])] = &[
    ("energy", &["InitialEnergy", "MaximumEnergy"]),
    ("recharge", &["InitialRecharge", "MaximumRecharge"]),
    ("thrust", &["InitialThrust", "MaximumThrust"]),
    ("speed", &["InitialSpeed", "MaximumSpeed"]),
    ("rotation", &["InitialRotation", "MaximumRotation"]),
    ("guns", &["InitialGuns", "MaxGuns"]),
    ("bombs", &["InitialBombs", "MaxBombs"]),
    ("repel", &["InitialRepel", "RepelMax"]),
    ("burst", &["InitialBurst", "BurstMax"]),
    ("decoy", &["InitialDecoy", "DecoyMax"]),
    ("rocket", &["InitialRocket", "RocketMax"]),
    ("brick", &["InitialBrick", "BrickMax"]),
];

/// The settings a prop key changes, or `None` for a key with no effect.
pub fn effect_settings(key: &str) -> Option<&'static [&'static str]> {
    EFFECTS.iter().find(|(k, _)| *k == key).map(|(_, s)| *s)
}

// ---- zone state -------------------------------------------------------------

/// The module's zone-wide state.
struct Shop {
    me: Owner,
    pack: String,
    catalog: Arc<Catalog>,
    /// The encoded `CATALOG`.
    catalog_msg: Arc<[u8]>,
    reward_category: Option<u8>,
    hidden: HashSet<u16>,
    start_money: u32,
    burst: u32,
    window: u64,
}

/// One player's shop state: cooldowns, overrides and request history. Their
/// money, experience and hulls are in the [`Accounts`].
#[derive(Default)]
struct Wallet {
    /// The name the rows are stored under (lower case).
    key: String,
    cooldowns: Vec<Ready>,
    /// Override keys this module set, and their values.
    applied: Vec<(OverrideKey, i32)>,
    /// Requests counted in the current window.
    window_start: Option<Ticks>,
    in_window: u32,
    /// Recent pack requests and their answers.
    recent: VecDeque<(Ticks, Request, ShopMessage)>,
    last_catalog_req: Option<Ticks>,
}

/// One row of the money ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerEntry {
    /// Unix seconds.
    pub at: i64,
    /// The change (negative for spending).
    pub delta: i64,
    /// Money afterwards.
    pub balance: u32,
    /// The change in experience.
    pub exp_delta: i64,
    /// Experience afterwards.
    pub exp: u32,
    /// `start`, `buy`, `sell`, or what [`change_wallet`] was given.
    pub reason: String,
    /// The item bought or sold, 0 for none.
    pub item_id: u16,
    /// How many.
    pub count: u16,
}

/// Unix milliseconds: the clock the Lua ledger's hourly windows run on.
pub fn unix_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS items_wallet (
    name TEXT PRIMARY KEY NOT NULL, money INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS items_hull (
    name TEXT NOT NULL, ship INTEGER NOT NULL, item_id INTEGER NOT NULL, count INTEGER NOT NULL,
    PRIMARY KEY (name, ship, item_id));
CREATE TABLE IF NOT EXISTS items_ledger (
    id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, name TEXT NOT NULL,
    delta INTEGER NOT NULL, balance INTEGER NOT NULL, reason TEXT NOT NULL,
    item_id INTEGER NOT NULL, count INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS items_ledger_name ON items_ledger (name, id);
";

/// Columns added after the first schema, as `(table, column, definition)`:
/// added in place to an existing database, keeping its rows.
const ADDED_COLUMNS: &[(&str, &str, &str)] = &[
    ("items_wallet", "exp", "INTEGER NOT NULL DEFAULT 0"),
    ("items_ledger", "exp_delta", "INTEGER NOT NULL DEFAULT 0"),
    ("items_ledger", "exp", "INTEGER NOT NULL DEFAULT 0"),
    ("items_ledger", "module", "TEXT NOT NULL DEFAULT ''"),
    ("items_ledger", "at_ms", "INTEGER NOT NULL DEFAULT 0"),
    ("items_ledger", "item_delta", "INTEGER NOT NULL DEFAULT 0"),
    // a Lua transaction's id (lua-server-api 0.7.0), shared by its rows;
    // null for every other change
    ("items_ledger", "txn", "INTEGER"),
];

/// Creates the tables, or brings tables from an older version up to date.
fn migrate(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(SCHEMA)?;
    for (table, column, def) in ADDED_COLUMNS {
        let mut q = db.prepare(&format!("PRAGMA table_info({table})"))?;
        let has = q
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|c| c == column);
        if !has {
            db.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {def}"))?;
        }
    }
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS items_ledger_module ON items_ledger (module, name, at_ms);
         CREATE INDEX IF NOT EXISTS items_ledger_txn ON items_ledger (txn)",
    )?;
    Ok(())
}

/// What one change writes: money afterwards, the hull rows that change, and
/// the ledger row if money moved (or, for a Lua module, items did).
#[derive(Default)]
struct Change<'a> {
    key: &'a str,
    money: u32,
    delta: i64,
    exp: u32,
    exp_delta: i64,
    ship: u8,
    hull: Option<(u16, u16)>,
    reason: &'a str,
    item: (u16, u16),
    /// The Lua module that asked, empty for the zone's own changes.
    module: &'a str,
    /// Items given (positive) or taken by a Lua module.
    item_delta: i64,
    /// When, unix ms (0: now).
    at_ms: i64,
    /// The Lua transaction it is part of.
    txn: Option<i64>,
}

fn write(db: &Connection, c: &Change<'_>) -> rusqlite::Result<()> {
    let tx = db.unchecked_transaction()?;
    write_in(&tx, c)?;
    tx.commit()
}

/// Writes one change inside the caller's transaction.
fn write_in(tx: &Connection, c: &Change<'_>) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO items_wallet (name, money, exp) VALUES (?1, ?2, ?3)
         ON CONFLICT (name) DO UPDATE SET money = excluded.money, exp = excluded.exp",
        params![c.key, i64::from(c.money), i64::from(c.exp)],
    )?;
    if let Some((item_id, count)) = c.hull {
        if count == 0 {
            tx.execute(
                "DELETE FROM items_hull WHERE name = ?1 AND ship = ?2 AND item_id = ?3",
                params![c.key, c.ship, item_id],
            )?;
        } else {
            tx.execute(
                "INSERT INTO items_hull (name, ship, item_id, count) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (name, ship, item_id) DO UPDATE SET count = excluded.count",
                params![c.key, c.ship, item_id, count],
            )?;
        }
    }
    if c.delta != 0 || c.exp_delta != 0 || c.item_delta != 0 || c.reason == "start" {
        tx.execute(
            "INSERT INTO items_ledger
             (at, name, delta, balance, reason, item_id, count, exp_delta, exp,
              module, at_ms, item_delta, txn)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                unix_now(),
                c.key,
                c.delta,
                i64::from(c.money),
                c.reason,
                c.item.0,
                c.item.1,
                c.exp_delta,
                i64::from(c.exp),
                c.module,
                if c.at_ms == 0 { unix_now_ms() } else { c.at_ms },
                c.item_delta,
                c.txn
            ],
        )?;
    }
    Ok(())
}

/// What [`read`] finds: money, experience and hulls.
type Stored = (u32, u32, [Vec<Stack>; 8]);

/// Clamps a stored integer into `u32` (rows are written in range; anything
/// else is not trusted past the bounds).
fn clamp_u32(v: i64) -> u32 {
    u32::try_from(v.clamp(0, i64::from(u32::MAX))).unwrap_or(u32::MAX)
}

/// Reads a player's stored money, experience and hulls; `None` if there is
/// no row.
fn read(db: &Connection, key: &str) -> rusqlite::Result<Option<Stored>> {
    let row: Option<(i64, i64)> = db
        .query_row(
            "SELECT money, exp FROM items_wallet WHERE name = ?1",
            params![key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((money, exp)) = row else {
        return Ok(None);
    };
    let mut hulls: [Vec<Stack>; 8] = Default::default();
    let mut q = db.prepare(
        "SELECT ship, item_id, count FROM items_hull WHERE name = ?1 ORDER BY ship, item_id",
    )?;
    let rows = q.query_map(params![key], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (ship, item_id, count) = row?;
        // Rows this module did not write are skipped, not trusted.
        let (Ok(ship), Ok(item_id), Ok(count)) = (
            usize::try_from(ship),
            u16::try_from(item_id),
            u16::try_from(count),
        ) else {
            continue;
        };
        if ship < 8 && item_id != 0 && count != 0 {
            hulls[ship].push(Stack { item_id, count });
        }
    }
    Ok(Some((clamp_u32(money), clamp_u32(exp), hulls)))
}

/// The ledger of the player stored under `name`, newest first, at most
/// `limit` rows.
pub fn ledger(zone: &Zone, name: &str, limit: usize) -> Vec<LedgerEntry> {
    let key = name.to_ascii_lowercase();
    persist::with_db(zone, |db| {
        let mut q = db.prepare(
            "SELECT at, delta, balance, reason, item_id, count, exp_delta, exp
             FROM items_ledger WHERE name = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = q.query_map(
            params![key, i64::try_from(limit).unwrap_or(i64::MAX)],
            |r| {
                Ok(LedgerEntry {
                    at: r.get(0)?,
                    delta: r.get(1)?,
                    balance: u32::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                    reason: r.get(3)?,
                    item_id: u16::try_from(r.get::<_, i64>(4)?).unwrap_or(0),
                    count: u16::try_from(r.get::<_, i64>(5)?).unwrap_or(0),
                    exp_delta: r.get(6)?,
                    exp: clamp_u32(r.get(7)?),
                })
            },
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
    })
    .and_then(Result::ok)
    .unwrap_or_default()
}

// ---- catalogue ----------------------------------------------------------------

fn parse_ships(s: &str) -> Option<u8> {
    let mut mask = 0u8;
    for w in s.split_whitespace() {
        if w.eq_ignore_ascii_case("all") {
            mask = 0xFF;
        } else if let Some(i) = SHIP_NAMES.iter().position(|n| n.eq_ignore_ascii_case(w)) {
            mask |= 1 << i;
        } else {
            match w.parse::<u8>() {
                Ok(n @ 1..=8) => mask |= 1 << (n - 1),
                _ => return None,
            }
        }
    }
    (mask != 0).then_some(mask)
}

fn parse_props(s: &str) -> Option<Vec<Prop>> {
    s.split_whitespace()
        .map(|w| {
            let (k, d) = w.split_once(':')?;
            Some(Prop {
                key: k.to_ascii_lowercase(),
                delta: d.parse().ok()?,
            })
        })
        .collect()
}

/// The catalogue in a zone's global configuration (see the module
/// documentation for its shape). Items that don't parse are left out and
/// reported in the returned warnings; the catalogue id is a hash of the
/// rest, so it changes whenever they do.
pub fn catalog_from_config(cfg: &crate::config::ConfigFile) -> (Catalog, Vec<String>) {
    catalog_excluding(cfg, &HashSet::new())
}

fn catalog_excluding(
    cfg: &crate::config::ConfigFile,
    reserved: &HashSet<u16>,
) -> (Catalog, Vec<String>) {
    let mut warnings = Vec::new();
    let mut categories: Vec<Category> = Vec::new();
    let mut item_ids: Vec<u16> = Vec::new();
    for (full, value) in cfg.iter() {
        let Some((section, key)) = full.split_once(':') else {
            continue;
        };
        if section.eq_ignore_ascii_case("Items")
            && let Some(n) = key
                .get(..8)
                .filter(|p| p.eq_ignore_ascii_case("Category"))
                .and_then(|_| key[8..].parse::<u8>().ok())
                .filter(|n| *n != 0)
        {
            let name = value.trim();
            if (1..=32).contains(&name.len()) && !categories.iter().any(|c| c.category_id == n) {
                categories.push(Category {
                    category_id: n,
                    name: name.to_owned(),
                });
            } else {
                warnings.push(format!("Items:{key}: a name of 1-32 bytes, once"));
            }
        } else if let Some(n) = section
            .get(..4)
            .filter(|p| p.eq_ignore_ascii_case("Item"))
            .and_then(|_| section[4..].parse::<u16>().ok())
            .filter(|n| *n != 0)
            && !item_ids.contains(&n)
        {
            item_ids.push(n);
        }
    }
    categories.sort_by_key(|c| c.category_id);
    item_ids.sort_unstable();
    let mut items = Vec::new();
    for id in item_ids {
        if reserved.contains(&id) {
            warnings.push(format!("[Item{id}] ignored: id reserved for a pack item"));
            continue;
        }
        let sec = format!("Item{id}");
        let get = |k: &str| cfg.get(&sec, k).map(str::trim);
        let item = (|| {
            let name = get("Name").filter(|n| (1..=32).contains(&n.len()))?;
            let category_id = get("Category")?.parse::<u8>().ok()?;
            categories.iter().find(|c| c.category_id == category_id)?;
            let props = parse_props(get("Props").unwrap_or(""))?;
            if props.len() > usize::from(shop::MAX_PROPS)
                || props.iter().any(|p| effect_settings(&p.key).is_none())
            {
                return None;
            }
            let ability = get("Ability").filter(|a| !a.is_empty());
            let usable = match ability {
                Some(a) if abilities::find(a).is_some() => true,
                Some(a) => {
                    warnings.push(format!(
                        "[{sec}] Ability = {a}: no such ability; the item can't be used"
                    ));
                    false
                }
                None => false,
            };
            Some(Item {
                item_id: id,
                category_id,
                name: name.to_owned(),
                description: get("Description").unwrap_or("").to_owned(),
                buy_price: u32::try_from(cfg.get_int(&sec, "Buy", 0)).ok()?,
                sell_price: u32::try_from(cfg.get_int(&sec, "Sell", 0)).ok()?,
                ships: parse_ships(get("Ships").unwrap_or("all"))?,
                max_count: u16::try_from(cfg.get_int(&sec, "Max", 1))
                    .ok()
                    .filter(|m| *m != 0)?,
                usable,
                consumed: usable && cfg.get_int(&sec, "Consumed", 0) != 0,
                cooldown: if usable {
                    u32::try_from(cfg.get_int(&sec, "Cooldown", 0)).ok()?
                } else {
                    0
                },
                props,
                key: None,
            })
        })();
        match item {
            Some(i) if i.description.len() <= 255 => items.push(i),
            _ => warnings.push(format!(
                "[{sec}] left out: needs Name (1-32 bytes), a defined Category, Buy/Sell >= 0, \
                 Ships, Max 1-65535 and Props of known keys"
            )),
        }
    }
    if items.len() > usize::from(shop::MAX_ITEMS) {
        warnings.push(format!("only the first {} items are used", shop::MAX_ITEMS));
        items.truncate(usize::from(shop::MAX_ITEMS));
    }
    let mut cat = Catalog {
        catalog_id: 0,
        categories,
        items,
    };
    // Each item's `Key`, sent in CATALOG (shop 0.3.0) so a pack can find its
    // picture; bad or repeated keys are left out with a warning.
    let (keys, key_warnings) = item_keys_from_config(cfg, &cat);
    warnings.extend(key_warnings);
    for (key, id) in keys {
        if let Some(i) = cat.items.iter_mut().find(|i| i.item_id == id) {
            i.key = Some(key);
        }
    }
    // FNV-1a over the encoding with id 0, keys included.
    if let Ok(bytes) = ShopMessage::Catalog(cat.clone()).encode() {
        cat.catalog_id = bytes.iter().fold(0x811c_9dc5u32, |h, b| {
            (h ^ u32::from(*b)).wrapping_mul(0x0100_0193)
        });
    }
    (cat, warnings)
}

/// The item text keys of `[ItemN] Key` for the items in `catalog`: 1-32 of
/// `a`-`z`, `0`-`9`, `_` and `-`, each once. An item without one can't be
/// reached from a Lua module. Bad keys are left out and reported; a key two
/// or more items share is left off all of them and reported once, naming
/// every item that asked for it.
pub fn item_keys_from_config(
    cfg: &crate::config::ConfigFile,
    catalog: &Catalog,
) -> (BTreeMap<String, u16>, Vec<String>) {
    let mut keys = BTreeMap::new();
    let mut warnings = Vec::new();
    // Valid keys with the items that asked for each, in the order first seen.
    let mut asked: Vec<(String, Vec<u16>)> = Vec::new();
    for item in &catalog.items {
        let sec = format!("Item{}", item.item_id);
        let Some(key) = cfg
            .get(&sec, "Key")
            .map(str::trim)
            .filter(|k| !k.is_empty())
        else {
            continue;
        };
        let ok = key.len() <= 32
            && key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
        if !ok {
            warnings.push(format!("[{sec}] Key = {key}: 1-32 of a-z, 0-9, _ and -"));
        } else {
            match asked.iter_mut().find(|(k, _)| k == key) {
                Some((_, ids)) => ids.push(item.item_id),
                None => asked.push((key.to_owned(), vec![item.item_id])),
            }
        }
    }
    for (key, ids) in asked {
        if ids.len() == 1 {
            keys.insert(key, ids[0]);
        } else {
            let who = ids
                .iter()
                .map(|id| format!("[Item{id}]"))
                .collect::<Vec<_>>()
                .join(", ");
            warnings.push(format!("Key = {key}: used by {who}; left off all of them"));
        }
    }
    (keys, warnings)
}

/// Items players hold that are not in `catalog`, as `(item_id, stacks)`:
/// left behind when an item is taken out of the catalogue.
pub fn withdrawn_items(zone: &Zone, catalog: &Catalog) -> Vec<(u16, u64)> {
    let held = persist::with_db(zone, |db| {
        let mut q = db.prepare("SELECT item_id, COUNT(*) FROM items_hull GROUP BY item_id")?;
        let rows = q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
    })
    .and_then(Result::ok)
    .unwrap_or_default();
    held.into_iter()
        .filter_map(|(id, n)| Some((u16::try_from(id).ok()?, u64::try_from(n).ok()?)))
        .filter(|(id, _)| catalog.item(*id).is_none())
        .collect()
}

// ---- helpers ------------------------------------------------------------------

pub fn catalog(zone: &Zone) -> Option<&Catalog> {
    Some(&shop(zone)?.catalog)
}

pub(super) fn pack_item(
    zone: &Zone,
    key: &str,
    row: &super::packrewards::Row,
    pending: &[Item],
) -> Result<Option<Item>, String> {
    let props = parse_props(&row.props).ok_or("invalid props")?;
    if !props.is_empty() && zone.cfg.global().get_int("Items", "PackStatItems", 0) == 0 {
        return Err("Items:PackStatItems is off".into());
    }
    // Keep plain keys for dotted packs with simple local ids. Hash ambiguous
    // spellings before looking at peers so install order cannot change a key.
    let mut wire = key.replace(['.', ':'], "_");
    if wire.len() > 32 || key.contains('_') || row.id.contains('.') || wire.contains("__") {
        let hash = key.bytes().fold(0x811c_9dc5u32, |h, b| {
            (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
        });
        wire.truncate(22);
        wire.push_str(&format!("__{hash:08x}"));
    }
    let cat = catalog(zone).ok_or("load items first")?;
    if cat.items.len() + pending.len() >= usize::from(shop::MAX_ITEMS)
        || cat
            .items
            .iter()
            .chain(pending)
            .any(|i| i.key.as_ref() == Some(&wire))
    {
        tracing::warn!("Skipping {key} ({wire}): duplicate item key or catalogue full");
        return Ok(None);
    }
    if row.description.len() > 255
        || props.len() > usize::from(shop::MAX_PROPS)
        || props.iter().any(|p| effect_settings(&p.key).is_none())
        || row.max == Some(0)
    {
        return Err(format!("invalid pack item {key}"));
    }
    Ok(Some(Item {
        item_id: 0,
        category_id: 0,
        name: row.name.clone(),
        description: row.description.clone(),
        key: Some(wire),
        ships: parse_ships(row.ships.as_deref().unwrap_or("all")).ok_or("invalid ships")?,
        max_count: row.max.unwrap_or(1),
        props,
        buy_price: 0,
        sell_price: 0,
        usable: false,
        consumed: false,
        cooldown: 0,
    }))
}

pub(super) fn update_pack(zone: &mut Zone, add: Vec<Item>, remove: &[u16]) -> Result<(), String> {
    if add.is_empty() && remove.is_empty() {
        return Ok(());
    }
    let shop = zone.res.get_mut::<Shop>().ok_or("load items first")?;
    let mut cat = (*shop.catalog).clone();
    let category = shop
        .reward_category
        .or_else(|| {
            (1..=255)
                .rev()
                .find(|id| !cat.categories.iter().any(|c| c.category_id == *id))
        })
        .ok_or("no free item category")?;
    cat.items.retain(|i| !remove.contains(&i.item_id));
    for mut item in add {
        item.category_id = category;
        cat.items.push(item);
    }
    let active = cat.items.iter().any(|i| i.category_id == category);
    if active && shop.reward_category.is_none() {
        cat.categories.push(Category {
            category_id: category,
            name: "Rewards".into(),
        });
    }
    if !active {
        cat.categories.retain(|c| c.category_id != category)
    }
    cat.catalog_id = 0;
    let encode = |cat: &Catalog| {
        ShopMessage::Catalog(cat.clone())
            .encode()
            .map_err(|e| e.to_string())
    };
    cat.catalog_id = encode(&cat)?.iter().fold(0x811c_9dc5u32, |h, b| {
        (h ^ u32::from(*b)).wrapping_mul(0x0100_0193)
    });
    shop.catalog_msg = encode(&cat)?.into();
    shop.reward_category = active.then_some(category);
    shop.hidden.extend(remove);
    shop.hidden.retain(|id| cat.item(*id).is_none());
    let keys = cat
        .items
        .iter()
        .filter_map(|i| Some((i.key.clone()?, i.item_id)))
        .collect();
    let most = cat.items.iter().map(|i| (i.item_id, i.max_count)).collect();
    shop.catalog = Arc::new(cat);
    let key = zone.res.get_mut::<AccountsKey>().unwrap();
    key.keys = keys;
    key.most = most;
    ACCOUNTS.with(|a| {
        if let Some(a) = a.borrow().get(&key.k) {
            let mut a = a.borrow_mut();
            a.keys.clone_from(&key.keys);
            a.most.clone_from(&key.most);
        }
    });
    for p in zone.players.ids() {
        if zone
            .players
            .get(p)
            .and_then(|p| p.arena)
            .is_some_and(|a| runs_in(zone, a))
        {
            if apply_effects(zone, p) {
                send_settings(zone, p)
            }
            send_all(zone, p);
        }
    }
    Ok(())
}

fn shop(zone: &Zone) -> Option<&Shop> {
    zone.res.get::<Shop>()
}

/// True if the shop runs in `arena` (the module is attached there).
pub fn runs_in(zone: &Zone, arena: ArenaId) -> bool {
    shop(zone).is_some_and(|s| {
        zone.arenas
            .get(arena)
            .is_some_and(|a| a.attached.contains(&s.me))
    })
}

/// True unless the arena sets `Items:Shop = 0`: the native shop answers
/// there.
pub fn shop_on(zone: &Zone, arena: ArenaId) -> bool {
    zone.arenas
        .get(arena)
        .is_none_or(|a| a.cfg.get_int("Items", "Shop", 1) != 0)
}

fn wallet(zone: &Zone, player: PlayerId) -> Option<&Wallet> {
    zone.players.get(player)?.ext.get::<Wallet>()
}

fn wallet_mut(zone: &mut Zone, player: PlayerId) -> Option<&mut Wallet> {
    zone.players.get_mut(player)?.ext.get_mut::<Wallet>()
}

/// A player's money, experience and hulls (a copy).
fn account(zone: &Zone, player: PlayerId) -> Option<Account> {
    accounts(zone)?.borrow().accounts.get(&player).cloned()
}

/// Changes a player's account in memory (after it was stored).
fn with_account(zone: &Zone, player: PlayerId, f: impl FnOnce(&mut Account)) {
    if let Some(a) = accounts(zone)
        && let Some(acc) = a.borrow_mut().accounts.get_mut(&player)
    {
        f(acc);
    }
}

/// A player's money, if they are logged in.
pub fn money(zone: &Zone, player: PlayerId) -> Option<u32> {
    account(zone, player).map(|w| w.money)
}

// Filter views only. Transactions must carry even hidden stacks forward.
fn visible(zone: &Zone, stacks: &mut Vec<Stack>) {
    if let Some(s) = shop(zone)
        && !s.hidden.is_empty()
    {
        stacks.retain(|i| !s.hidden.contains(&i.item_id));
    }
}

/// Visible items on hull `ship` (0-7), ascending `item_id`.
pub fn hull(zone: &Zone, player: PlayerId, ship: u8) -> Vec<Stack> {
    let mut stacks = account(zone, player)
        .and_then(|w| w.hulls.get(usize::from(ship)).cloned())
        .unwrap_or_default();
    visible(zone, &mut stacks);
    stacks
}

fn shop_player(zone: &Zone, player: PlayerId) -> Option<ShopPlayer> {
    let p = zone.players.get(player)?;
    let w = p.ext.get::<Wallet>()?;
    let a = account(zone, player)?;
    let ship = p.ship.0.min(shop::SPECTATOR);
    Some(ShopPlayer {
        money: a.money,
        exp: Some(a.exp),
        ship,
        items: a.hulls.get(usize::from(ship)).cloned().unwrap_or_default(),
        cooldowns: w.cooldowns.clone(),
    })
}

fn holds_pack(zone: &Zone, player: PlayerId) -> Option<String> {
    let pack = shop(zone)?.pack.clone();
    extension::has_pack(zone, player, &pack).then_some(pack)
}

fn send_msg(zone: &mut Zone, player: PlayerId, pack: &str, m: &ShopMessage) {
    let filtered;
    let m = if let ShopMessage::Inventory(inv) = m
        && shop(zone).is_some_and(|s| !s.hidden.is_empty())
    {
        let mut inv = inv.clone();
        visible(zone, &mut inv.items);
        filtered = ShopMessage::Inventory(inv);
        &filtered
    } else {
        m
    };
    match m.encode() {
        Ok(b) => {
            extension::send_data(zone, player, pack, &b);
        }
        Err(e) => {
            tracing::warn!(target: "items", pid = player.0, "can't encode a shop message: {e}");
        }
    }
}

fn inventory_msg(zone: &Zone, player: PlayerId) -> Option<ShopMessage> {
    let p = shop_player(zone, player)?;
    Some(ShopMessage::Inventory(shop::Inventory {
        money: p.money,
        ship: p.ship,
        items: if p.ship == shop::SPECTATOR {
            Vec::new()
        } else {
            p.items
        },
        exp: p.exp,
    }))
}

/// Sends `INVENTORY` to a player holding the pack in an arena where the
/// shop runs (after money or items changed for another reason).
pub fn send_inventory(zone: &mut Zone, player: PlayerId) {
    let Some(arena) = zone.players.get(player).and_then(|p| p.arena) else {
        return;
    };
    if !runs_in(zone, arena) {
        return;
    }
    if let (Some(pack), Some(inv)) = (holds_pack(zone, player), inventory_msg(zone, player)) {
        send_msg(zone, player, &pack, &inv);
    }
}

// ---- the ledger: accounts ---------------------------------------------------

/// One player's money, experience and hulls, as stored.
#[derive(Clone, Debug, Default)]
struct Account {
    /// The name the rows are stored under (lower case).
    key: String,
    money: u32,
    /// Experience: earned, and taken only by a Lua module's debit.
    exp: u32,
    /// Items per ship, ascending `item_id`.
    hulls: [Vec<Stack>; 8],
}

/// The ledger's accounts: every logged-in player's money, experience and
/// hulls, with the database they are stored in. The shop, `rewards` and the
/// Lua modules' calls (lua-server-api 0.5.0, through [`Store`]) all change
/// them here, each change stored before it is applied. Kept on the game
/// thread ([`accounts`]), so a Lua call reaches it while it runs.
pub struct Accounts {
    db: persist::DbHandle,
    accounts: HashMap<PlayerId, Account>,
    /// Item text keys (`[ItemN] Key`): key → id.
    keys: BTreeMap<String, u16>,
    /// Item id → the most one hull holds.
    most: HashMap<u16, u16>,
    /// Lua modules' changes in the last hour, by module and stored name,
    /// read from the ledger rows the first time they are needed.
    windows: HashMap<(String, String), Vec<Move>>,
    /// The latest clock reading, so the clock never goes back.
    clock: i64,
}

impl std::fmt::Debug for Accounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Accounts")
            .field("players", &self.accounts.len())
            .finish_non_exhaustive()
    }
}

thread_local! {
    static ACCOUNTS: RefCell<HashMap<u64, Rc<RefCell<Accounts>>>> = RefCell::new(HashMap::new());
}

static NEXT_ACCOUNTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// This zone's key into the game thread's [`Accounts`], with what they are
/// made from on the thread that first uses them (the zone may be loaded on
/// another).
struct AccountsKey {
    k: u64,
    db: persist::DbHandle,
    keys: BTreeMap<String, u16>,
    most: HashMap<u16, u16>,
}

/// The zone's ledger accounts, if `items` is loaded.
pub fn accounts(zone: &Zone) -> Option<Rc<RefCell<Accounts>>> {
    let key = zone.res.get::<AccountsKey>()?;
    let a = ACCOUNTS.with(|a| {
        a.borrow_mut()
            .entry(key.k)
            .or_insert_with(|| {
                Rc::new(RefCell::new(Accounts {
                    db: key.db.clone(),
                    accounts: HashMap::new(),
                    keys: key.keys.clone(),
                    most: key.most.clone(),
                    windows: HashMap::new(),
                    clock: 0,
                }))
            })
            .clone()
    });
    Some(a)
}

impl Accounts {
    /// Drops a player who left: their account and their hourly windows,
    /// which are read from the rows again if they come back.
    fn forget(&mut self, player: PlayerId) {
        if let Some(a) = self.accounts.remove(&player) {
            self.windows.retain(|(_, name), _| *name != a.key);
        }
    }
}

impl Store for Accounts {
    fn purse(&self, pid: u16) -> Option<Purse> {
        let a = self.accounts.get(&PlayerId(pid))?;
        let names: HashMap<u16, &String> = self.keys.iter().map(|(k, id)| (*id, k)).collect();
        let mut purse = Purse {
            name: a.key.clone(),
            money: a.money,
            exp: a.exp,
            ..Purse::default()
        };
        for (hull, stacks) in purse.hulls.iter_mut().zip(&a.hulls) {
            for st in stacks {
                if let Some(k) = names.get(&st.item_id) {
                    hull.insert((*k).clone(), st.count);
                }
            }
        }
        Some(purse)
    }

    fn most(&self, key: &str) -> Option<u16> {
        self.most.get(self.keys.get(key)?).copied()
    }

    fn now(&mut self, _host: u64) -> i64 {
        self.clock = unix_now_ms().max(self.clock);
        self.clock
    }

    fn window(&mut self, module: &str, name: &str, t: i64) -> Move {
        let k = (module.to_owned(), name.to_owned());
        if !self.windows.contains_key(&k) {
            let rows = read_moves(&self.db, module, name, t - crate::lua::ledger::HOUR_MS);
            self.windows.insert(k.clone(), rows);
        }
        let moves = self.windows.entry(k).or_default();
        moves.retain(|m| m.at > t - crate::lua::ledger::HOUR_MS);
        crate::lua::ledger::window(moves, t)
    }

    fn id(&self, key: &str) -> Option<u16> {
        self.keys.get(key).copied()
    }

    fn commit(&mut self, c: &Commit) -> Result<(), String> {
        self.store(std::slice::from_ref(c), false).map(|_| ())
    }

    fn commit_all(&mut self, cs: &[Commit]) -> Result<i64, String> {
        self.store(cs, true)?
            .ok_or_else(|| "no transaction id".into())
    }
}

/// One Lua change, worked out against an account: its row, and the account
/// afterwards.
struct Planned {
    money: u32,
    exp: u32,
    delta: i64,
    exp_delta: i64,
    ship: u8,
    hull: Option<(u16, u16)>,
    item: (u16, u16),
    item_delta: i64,
    after: Account,
}

impl Accounts {
    /// Works out `c` against `acc`, changing nothing.
    fn plan(&self, acc: &Account, c: &Commit) -> Result<Planned, String> {
        let mut p = Planned {
            money: acc.money,
            exp: acc.exp,
            delta: 0,
            exp_delta: 0,
            ship: 0,
            hull: None,
            item: (0, 0),
            item_delta: 0,
            after: acc.clone(),
        };
        match &c.change {
            LuaChange::Wallet { money, exp } => {
                p.money = u32::try_from(i64::from(acc.money) + money)
                    .map_err(|_| "money out of range")?;
                p.exp = u32::try_from(i64::from(acc.exp) + exp).map_err(|_| "exp out of range")?;
                (p.delta, p.exp_delta) = (*money, *exp);
            }
            LuaChange::Item {
                key: k,
                ship,
                delta,
                count,
            } => {
                let id = *self.keys.get(k).ok_or("unknown item")?;
                let most = *self.most.get(&id).ok_or("unknown item")?;
                let hull = acc.hulls.get(usize::from(*ship)).ok_or("no such hull")?;
                let held = hull
                    .iter()
                    .find(|st| st.item_id == id)
                    .map_or(0, |st| st.count);
                if i32::from(held) + delta != i32::from(*count) || *count > most {
                    return Err("count out of range".into());
                }
                let mut stacks: Vec<Stack> =
                    hull.iter().filter(|st| st.item_id != id).copied().collect();
                if *count > 0 {
                    stacks.push(Stack {
                        item_id: id,
                        count: *count,
                    });
                    stacks.sort_by_key(|st| st.item_id);
                }
                p.ship = *ship;
                p.hull = Some((id, *count));
                p.item = (id, delta.unsigned_abs().try_into().unwrap_or(u16::MAX));
                p.item_delta = i64::from(*delta);
                p.after.hulls[usize::from(*ship)] = stacks;
            }
        }
        p.after.money = p.money;
        p.after.exp = p.exp;
        Ok(p)
    }

    /// Stores `cs` in order, all of them in one database transaction or
    /// none, then applies them to the accounts and counts them in the
    /// windows. Each change is worked out against the account the earlier
    /// ones leave. With `as_txn`, the rows share a new `txn` id, taken
    /// inside the same database transaction; it is returned.
    fn store(&mut self, cs: &[Commit], as_txn: bool) -> Result<Option<i64>, String> {
        let mut after: HashMap<PlayerId, Account> = HashMap::new();
        let mut plans = Vec::with_capacity(cs.len());
        for c in cs {
            let player = PlayerId(c.pid);
            let acc = match after.get(&player) {
                Some(a) => a,
                None => self.accounts.get(&player).ok_or("no wallet")?,
            };
            let p = self.plan(acc, c)?;
            after.insert(player, p.after.clone());
            plans.push(p);
        }
        let txn = {
            let db = self
                .db
                .lock()
                .map_err(|_| "the database lock is poisoned")?;
            let write_all = || -> rusqlite::Result<Option<i64>> {
                let tx = db.unchecked_transaction()?;
                let txn = if as_txn {
                    Some(tx.query_row(
                        "SELECT COALESCE(MAX(txn), 0) + 1 FROM items_ledger",
                        [],
                        |r| r.get::<_, i64>(0),
                    )?)
                } else {
                    None
                };
                for (c, p) in cs.iter().zip(&plans) {
                    write_in(
                        &tx,
                        &Change {
                            key: &p.after.key,
                            money: p.money,
                            delta: p.delta,
                            exp: p.exp,
                            exp_delta: p.exp_delta,
                            ship: p.ship,
                            hull: p.hull,
                            reason: &c.reason,
                            item: p.item,
                            module: &c.module,
                            item_delta: p.item_delta,
                            at_ms: c.at,
                            txn,
                        },
                    )?;
                }
                tx.commit()?;
                Ok(txn)
            };
            write_all().map_err(|e| e.to_string())?
        };
        for (c, p) in cs.iter().zip(plans) {
            let mv = Move {
                at: c.at,
                earned_money: p.delta.max(0).unsigned_abs(),
                spent_money: p.delta.min(0).unsigned_abs(),
                earned_exp: p.exp_delta.max(0).unsigned_abs(),
                spent_exp: p.exp_delta.min(0).unsigned_abs(),
                given: p.item_delta.max(0).unsigned_abs(),
            };
            // counted only once its rows were read, so none is counted twice
            if let Some(w) = self
                .windows
                .get_mut(&(c.module.clone(), p.after.key.clone()))
            {
                w.push(mv);
            }
        }
        for (player, acc) in after {
            self.accounts.insert(player, acc);
        }
        Ok(txn)
    }
}

/// What `module` moved for the player stored under `name` after `since_ms`
/// (unix ms), oldest first: the rows the hourly limits count.
fn read_moves(db: &persist::DbHandle, module: &str, name: &str, since_ms: i64) -> Vec<Move> {
    let Ok(db) = db.lock() else {
        return Vec::new();
    };
    let read = || -> rusqlite::Result<Vec<Move>> {
        let mut q = db.prepare(
            "SELECT at_ms, delta, exp_delta, item_delta FROM items_ledger
             WHERE module = ?1 AND name = ?2 AND at_ms > ?3 ORDER BY id",
        )?;
        let rows = q.query_map(params![module, name, since_ms], |r| {
            let (dm, de, di): (i64, i64, i64) = (r.get(1)?, r.get(2)?, r.get(3)?);
            Ok(Move {
                at: r.get(0)?,
                earned_money: dm.max(0).unsigned_abs(),
                spent_money: dm.min(0).unsigned_abs(),
                earned_exp: de.max(0).unsigned_abs(),
                spent_exp: de.min(0).unsigned_abs(),
                given: di.max(0).unsigned_abs(),
            })
        })?;
        rows.collect()
    };
    read().unwrap_or_else(|e| {
        tracing::warn!(target: "items", module, "ledger rows not read: {e}");
        Vec::new()
    })
}

/// Tells a player about a change a Lua module stored: `REWARD` first for a
/// wallet change with a notice, then `INVENTORY`, and the settings packet
/// if an item change changed their ship's settings.
pub fn ledger_notify(
    zone: &mut Zone,
    player: PlayerId,
    change: &LuaChange,
    notice: Option<&Notice>,
) {
    ledger_reward(zone, player, change, notice);
    ledger_settle(zone, player, matches!(change, LuaChange::Item { .. }));
}

/// The `REWARD` for a wallet change a Lua module stored with a notice; an
/// item change, or one without a notice, sends nothing.
pub fn ledger_reward(
    zone: &mut Zone,
    player: PlayerId,
    change: &LuaChange,
    notice: Option<&Notice>,
) {
    if let (LuaChange::Wallet { money, exp }, Some(n)) = (change, notice) {
        send_reward(zone, player, *money, *exp, n);
    }
}

/// Tells a player the totals after a Lua module's run changed them (0.7.0:
/// once per run, however many changes): `INVENTORY`, then the settings
/// packet if `items_changed` changed their ship's settings.
pub fn ledger_settle(zone: &mut Zone, player: PlayerId, items_changed: bool) {
    send_inventory(zone, player);
    if items_changed && apply_effects(zone, player) {
        send_settings(zone, player);
    }
}

fn send_cooldowns(zone: &mut Zone, player: PlayerId, pack: &str) {
    let now = zone.now().0;
    let Some(w) = wallet(zone, player) else {
        return;
    };
    let msgs: Vec<ShopMessage> = w
        .cooldowns
        .iter()
        .filter(|c| c.ready_at > now)
        .map(|c| ShopMessage::Cooldown {
            item_id: c.item_id,
            remaining: u32::try_from(c.ready_at - now).unwrap_or(u32::MAX),
        })
        .collect();
    for m in msgs {
        send_msg(zone, player, pack, &m);
    }
}

/// `CATALOG`, `INVENTORY` and running cooldowns, for a pack holder entering
/// a shop arena.
fn send_all(zone: &mut Zone, player: PlayerId) {
    let Some(pack) = holds_pack(zone, player) else {
        return;
    };
    let on = zone
        .players
        .get(player)
        .and_then(|p| p.arena)
        .is_some_and(|a| shop_on(zone, a));
    if !on {
        // the ledger only: a Lua module sends the catalogue
        if let Some(inv) = inventory_msg(zone, player) {
            send_msg(zone, player, &pack, &inv);
        }
        return;
    }
    if let Some(cat) = shop(zone).map(|s| s.catalog_msg.clone()) {
        extension::send_data(zone, player, &pack, &cat);
    }
    if let Some(inv) = inventory_msg(zone, player) {
        send_msg(zone, player, &pack, &inv);
    }
    send_cooldowns(zone, player, &pack);
}

/// Adds `delta` to a player's money (negative takes it away), saturating at
/// 0 and `u32::MAX`, records it in the ledger with `reason`, and sends the
/// pack holder `INVENTORY`. Returns the new money, or `None` if the player
/// has no wallet or the change could not be stored (nothing changes then).
pub fn add_money(zone: &mut Zone, player: PlayerId, delta: i64, reason: &str) -> Option<u32> {
    change_wallet(zone, player, delta, 0, reason).map(|(money, _)| money)
}

/// A player's experience, if they are logged in.
pub fn exp(zone: &Zone, player: PlayerId) -> Option<u32> {
    account(zone, player).map(|w| w.exp)
}

/// Adds `money` to a player's money and `exp` to their experience (negative
/// takes away): [`change_wallets`] for one player. Returns the new money and
/// experience, or `None` if the player has no wallet or the change could not
/// be stored (nothing changes then).
pub fn change_wallet(
    zone: &mut Zone,
    player: PlayerId,
    money: i64,
    exp: i64,
    reason: &str,
) -> Option<(u32, u32)> {
    change_wallets(zone, &[(player, money, exp)], reason)
        .into_iter()
        .next()
        .flatten()
        .map(|a| (a.money, a.exp))
}

/// Why a wallet change was made, for the `REWARD` notice its pack holders
/// get: a `shop::reason` value and a short text (cut to
/// [`shop::MAX_REWARD_TEXT`] bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// A `shop::reason` value.
    pub reason: u8,
    /// Detail the pack may show, such as the name of the ship killed.
    pub text: String,
}

impl Notice {
    /// A notice with `reason` and `text`.
    pub fn new(reason: u8, text: impl Into<String>) -> Self {
        Self {
            reason,
            text: text.into(),
        }
    }
}

/// What one wallet change did: the new money and experience, and the
/// changes as made, after saturating at 0 and `u32::MAX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Applied {
    /// Money after the change.
    pub money: u32,
    /// Experience after the change.
    pub exp: u32,
    /// How much the money changed.
    pub money_delta: i64,
    /// How much the experience changed.
    pub exp_delta: i64,
}

/// Applies `(player, money, exp)` changes, each saturating at 0 and
/// `u32::MAX`, as one database transaction: one ledger row per player whose
/// wallet moved, holding the changes as made after saturating, all with
/// `reason`. A player listed twice gets both changes, in order. Sends
/// `INVENTORY` to each pack holder whose money or experience moved. Returns
/// what each entry did, or `None` for a player with no wallet. If the
/// transaction can't be stored, nothing changes and every entry is `None`.
pub fn change_wallets(
    zone: &mut Zone,
    changes: &[(PlayerId, i64, i64)],
    reason: &str,
) -> Vec<Option<Applied>> {
    apply_wallets(zone, changes, reason, None)
}

/// [`change_wallets`], and each pack holder whose wallet moved is sent a
/// `REWARD` from `notice` with their change as made (summed if they are
/// listed twice) before the `INVENTORY`.
pub fn reward_wallets(
    zone: &mut Zone,
    changes: &[(PlayerId, i64, i64)],
    reason: &str,
    notice: &Notice,
) -> Vec<Option<Applied>> {
    apply_wallets(zone, changes, reason, Some(notice))
}

fn apply_wallets(
    zone: &mut Zone,
    changes: &[(PlayerId, i64, i64)],
    reason: &str,
    notice: Option<&Notice>,
) -> Vec<Option<Applied>> {
    // (player, key, money before, exp before, money after, exp after)
    let mut rows: Vec<(PlayerId, String, u32, u32, u32, u32)> = Vec::new();
    let mut out = Vec::with_capacity(changes.len());
    for &(player, money, exp) in changes {
        let current = rows
            .iter()
            .rev()
            .find(|r| r.0 == player)
            .map(|r| (r.4, r.5))
            .or_else(|| account(zone, player).map(|w| (w.money, w.exp)));
        let (Some((m0, e0)), Some(key)) = (current, account(zone, player).map(|w| w.key)) else {
            out.push(None);
            continue;
        };
        let m1 = clamp_u32(i64::from(m0).saturating_add(money));
        let e1 = clamp_u32(i64::from(e0).saturating_add(exp));
        out.push(Some(Applied {
            money: m1,
            exp: e1,
            money_delta: i64::from(m1) - i64::from(m0),
            exp_delta: i64::from(e1) - i64::from(e0),
        }));
        if (m1, e1) != (m0, e0) {
            rows.push((player, key, m0, e0, m1, e1));
        }
    }
    if rows.is_empty() {
        return out;
    }
    let stored = persist::with_db(zone, |db| {
        let tx = db.unchecked_transaction()?;
        for (_, key, m0, e0, m1, e1) in &rows {
            write_in(
                &tx,
                &Change {
                    key,
                    money: *m1,
                    delta: i64::from(*m1) - i64::from(*m0),
                    exp: *e1,
                    exp_delta: i64::from(*e1) - i64::from(*e0),
                    ship: 0,
                    hull: None,
                    reason,
                    item: (0, 0),
                    ..Change::default()
                },
            )?;
        }
        tx.commit()
    });
    match stored {
        Some(Ok(())) => {}
        other => {
            tracing::warn!(target: "items", payees = rows.len(), %reason, "wallet changes not stored: {other:?}");
            return vec![None; changes.len()];
        }
    }
    // (player, money moved, exp moved), in the order first listed.
    let mut moved: Vec<(PlayerId, i64, i64)> = Vec::new();
    for (player, _, m0, e0, m1, e1) in rows {
        with_account(zone, player, |w| {
            w.money = m1;
            w.exp = e1;
        });
        let (dm, de) = (i64::from(m1) - i64::from(m0), i64::from(e1) - i64::from(e0));
        match moved.iter_mut().find(|m| m.0 == player) {
            Some(m) => {
                m.1 += dm;
                m.2 += de;
            }
            None => moved.push((player, dm, de)),
        }
    }
    for (p, dm, de) in moved {
        if let Some(n) = notice {
            send_reward(zone, p, dm, de, n);
        }
        send_inventory(zone, p);
    }
    out
}

/// The first `max` bytes of `s`, cut back to a character boundary.
fn clip(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Sends `REWARD` to a pack holder in an arena where the shop runs. A delta
/// beyond the field's `i32` range is sent as the nearest `i32`; a change of
/// nothing is not sent. Control characters are taken out of the text (chat
/// bytes 0x80-0x9F read as Latin-1 are C1 controls) before it is cut to
/// [`shop::MAX_REWARD_TEXT`] bytes.
fn send_reward(zone: &mut Zone, player: PlayerId, money: i64, exp: i64, notice: &Notice) {
    let sat = |v: i64| i32::try_from(v).unwrap_or(if v < 0 { i32::MIN } else { i32::MAX });
    let (money_delta, exp_delta) = (sat(money), sat(exp));
    if money_delta == 0 && exp_delta == 0 {
        return;
    }
    let Some(arena) = zone.players.get(player).and_then(|p| p.arena) else {
        return;
    };
    if !runs_in(zone, arena) {
        return;
    }
    let Some(pack) = holds_pack(zone, player) else {
        return;
    };
    let m = ShopMessage::Reward(shop::Reward {
        money_delta,
        exp_delta,
        reason: notice.reason,
        text: {
            let clean: String = notice.text.chars().filter(|c| !c.is_control()).collect();
            clip(&clean, shop::MAX_REWARD_TEXT).to_string()
        },
    });
    send_msg(zone, player, &pack, &m);
}

// ---- effects ----------------------------------------------------------------

/// The overrides a player's hulls call for: every ship's settings changed
/// by the items in that ship's hull, as `(key, value)`, given the arena's
/// values (`base`).
fn wanted_overrides(
    catalog: &Catalog,
    hulls: &[Vec<Stack>; 8],
    base: &dyn Fn(OverrideKey) -> u32,
) -> Vec<(OverrideKey, i32)> {
    let mut out = Vec::new();
    for (ship, items) in hulls.iter().enumerate() {
        let mut sums: HashMap<&str, i64> = HashMap::new();
        for s in items {
            let Some(item) = catalog.item(s.item_id) else {
                continue;
            };
            for p in &item.props {
                *sums.entry(p.key.as_str()).or_default() += i64::from(p.delta) * i64::from(s.count);
            }
        }
        let mut keys: Vec<_> = sums.into_iter().filter(|(_, d)| *d != 0).collect();
        keys.sort_unstable();
        for (prop, delta) in keys {
            for name in effect_settings(prop).unwrap_or(&[]) {
                let Some(key) = OverrideKey::lookup(SHIP_NAMES[ship], name) else {
                    continue;
                };
                let max = if key.len() >= 31 {
                    i64::from(i32::MAX)
                } else {
                    (1i64 << key.len()) - 1
                };
                let v = (i64::from(base(key)) + delta).clamp(0, max);
                out.push((key, i32::try_from(v).unwrap_or(i32::MAX)));
            }
        }
    }
    out
}

/// Sets a player's item overrides for the arena they are in (none outside a
/// shop arena). Returns true if they changed; the caller sends the settings.
fn apply_effects(zone: &mut Zone, player: PlayerId) -> bool {
    let Some(cs) = zone.iface::<dyn ClientSettings>() else {
        return false;
    };
    let Some(old) = wallet(zone, player).map(|w| w.applied.clone()) else {
        return false;
    };
    let in_shop = zone
        .players
        .get(player)
        .and_then(|p| p.arena)
        .is_some_and(|a| runs_in(zone, a));
    for (key, _) in &old {
        cs.player_unoverride(zone, player, *key);
    }
    let new = match (in_shop, cs.effective(zone, player), shop(zone)) {
        (true, Some(block), Some(s)) => {
            let hulls = account(zone, player).map(|w| w.hulls).unwrap_or_default();
            wanted_overrides(&s.catalog, &hulls, &|k| block.get(k))
        }
        _ => Vec::new(),
    };
    for (key, value) in &new {
        cs.player_override(zone, player, *key, *value);
    }
    let changed = new != old;
    if let Some(w) = wallet_mut(zone, player) {
        w.applied = new;
    }
    changed
}

fn send_settings(zone: &mut Zone, player: PlayerId) {
    if let Some(ss) = zone.iface::<dyn SendSettings>() {
        ss.send_settings(zone, player);
    }
}

// ---- requests ---------------------------------------------------------------

/// What the rate limit says about one more request.
#[derive(Debug, PartialEq, Eq)]
enum Rate {
    Ok,
    Busy,
    Drop,
}

fn take_slot(zone: &mut Zone, player: PlayerId) -> Rate {
    let now = zone.now();
    let Some((burst, window)) = shop(zone).map(|s| (s.burst, s.window)) else {
        return Rate::Drop;
    };
    let Some(w) = wallet_mut(zone, player) else {
        return Rate::Drop;
    };
    if w.window_start.is_none_or(|t| now.since(t) >= window) {
        w.window_start = Some(now);
        w.in_window = 0;
    }
    w.in_window = w.in_window.saturating_add(1);
    if w.in_window <= burst {
        Rate::Ok
    } else if w.in_window <= burst.saturating_mul(2) {
        Rate::Busy
    } else {
        Rate::Drop
    }
}

fn allowed_here(zone: &Zone, player: PlayerId, arena: ArenaId) -> bool {
    let safe_only = zone
        .arenas
        .get(arena)
        .is_some_and(|a| a.cfg.get_int("Items", "SafeZoneOnly", 0) != 0);
    !safe_only
        || zone
            .players
            .get(player)
            .is_some_and(|p| p.pos.status & SAFE_ZONE != 0)
}

/// The sentence a player reads for an answer.
fn explain(
    zone: &Zone,
    player: PlayerId,
    request: &Request,
    st: u8,
    before: &ShopPlayer,
) -> String {
    let (_, action, item_id) = request.parts();
    let item = shop(zone).and_then(|s| s.catalog.item(item_id).cloned());
    let name = item.as_ref().map_or("that item", |i| i.name.as_str());
    let after = money(zone, player).unwrap_or(before.money);
    match (st, request) {
        (status::OK, Request::Buy { count, .. }) => format!(
            "Bought {count} x {name} for {}. You have {after}.",
            before.money - after
        ),
        (status::OK, Request::Sell { count, .. }) => format!(
            "Sold {count} x {name} for {}. You have {after}.",
            after - before.money
        ),
        (status::OK, Request::Use { .. }) => format!("Used {name}."),
        (status::UNKNOWN_ITEM, _) => "There is no such item.".into(),
        (status::NOT_FOR_SALE, Request::Sell { .. }) => format!("{name} cannot be sold."),
        (status::NOT_FOR_SALE, _) => format!("{name} is not for sale."),
        (status::WRONG_SHIP, _) if before.ship >= shop::SPECTATOR => {
            "Get in a ship first: items belong to a ship's hull.".into()
        }
        (status::WRONG_SHIP, _) => format!("Your ship cannot carry {name}."),
        (status::NOT_HERE, _) => "You can only buy and sell in a safe zone.".into(),
        (status::MAX_COUNT, _) => format!(
            "Your hull holds at most {} x {name}.",
            item.as_ref().map_or(0, |i| i.max_count)
        ),
        (status::NO_MONEY, Request::Buy { count, .. }) => format!(
            "That costs {}; you have {}.",
            u64::from(item.as_ref().map_or(0, |i| i.buy_price)) * u64::from(*count),
            before.money
        ),
        (status::NOT_OWNED, Request::Sell { .. }) => {
            format!("Your hull holds {} x {name}.", before.count(item_id))
        }
        (status::NOT_OWNED, _) => format!("Your hull holds no {name}."),
        (status::NOT_USABLE, _)
            if item.as_ref().is_some_and(|i| i.usable)
                && zone
                    .players
                    .get(player)
                    .and_then(|p| p.arena)
                    .is_some_and(|a| !abilities::enabled_in(zone, a)) =>
        {
            abilities::ABILITIES_OFF.into()
        }
        (status::NOT_USABLE, _) => format!("{name} cannot be used."),
        (status::COOLDOWN, _) => format!("{name} is not ready yet."),
        (status::BUSY, _) => "Too many requests; try again in a moment.".into(),
        _ => format!("Your {} was refused.", action.name()),
    }
}

/// Runs one request through the rules, stores and applies it, and returns
/// what to send (`RESULT` with its message first). `None`: drop it
/// unanswered.
fn run_request(
    zone: &mut Zone,
    player: PlayerId,
    arena: ArenaId,
    request: Request,
    from_pack: bool,
) -> Option<Vec<ShopMessage>> {
    let now = zone.now();
    match take_slot(zone, player) {
        Rate::Ok => {}
        Rate::Busy => {
            let before = shop_player(zone, player)?;
            let mut r = request.result(status::BUSY);
            if let ShopMessage::Result(res) = &mut r {
                res.message = explain(zone, player, &request, status::BUSY, &before);
            }
            return Some(vec![r]);
        }
        Rate::Drop => return None,
    }
    if from_pack {
        let w = wallet_mut(zone, player)?;
        while w
            .recent
            .front()
            .is_some_and(|(t, ..)| now.since(*t) >= REPLAY_TICKS)
        {
            w.recent.pop_front();
        }
        if let Some((_, _, answer)) = w.recent.iter().find(|(_, r, _)| *r == request) {
            tracing::debug!(target: "items", pid = player.0, ?request, "repeated request answered again, not applied");
            return Some(vec![answer.clone()]);
        }
    }
    let before = shop_player(zone, player)?;
    let mut catalog = shop(zone)?.catalog.clone();
    if let Request::Use { item_id, .. } = request
        && !abilities::enabled_in(zone, arena)
        && catalog.item(item_id).is_some_and(|i| i.usable)
    {
        // Abilities off here: the item answers as one that can't be used.
        let mut c = (*catalog).clone();
        if let Some(i) = c.items.iter_mut().find(|i| i.item_id == item_id) {
            i.usable = false;
        }
        catalog = Arc::new(c);
    }
    let here = allowed_here(zone, player, arena);
    let mut out = shop::handle(&catalog, &before, here, now.0, &request);
    let mut st = out.status;
    // The ability's own check, before anything is stored.
    let section = format!("Item{}", request.parts().2);
    let ability = match request {
        Request::Use { item_id, .. } if st == status::OK => zone
            .cfg
            .global()
            .get(&section, "Ability")
            .and_then(abilities::find)
            .map(|a| (a, item_id)),
        _ => None,
    };
    let mut refusal: Option<&'static str> = None;
    if let Request::Use { .. } = request
        && st == status::OK
    {
        let checked = match ability {
            Some((a, item_id)) => abilities::check_use(
                zone,
                a,
                &abilities::Use {
                    player,
                    arena,
                    item_id,
                    section: &section,
                },
            ),
            None => abilities::Checked::Refused(abilities::NO_ABILITY),
        };
        match checked {
            abilities::Checked::Ok => {}
            abilities::Checked::Refused(msg) => {
                refusal = Some(msg);
                st = status::REFUSED;
                out.send = vec![request.result(st)];
            }
            abilities::Checked::Busy => {
                st = status::BUSY;
                out.send = vec![request.result(st)];
            }
        }
    }
    if st == status::OK {
        let (_, _, item_id) = request.parts();
        let key = wallet(zone, player)?.key.clone();
        let reason = match request {
            Request::Buy { .. } => "buy",
            Request::Sell { .. } => "sell",
            Request::Use { .. } => "use",
        };
        let count = match request {
            Request::Buy { count, .. } | Request::Sell { count, .. } => count,
            Request::Use { .. } => 1,
        };
        let exp = account(zone, player)?.exp;
        let change = Change {
            key: &key,
            money: out.player.money,
            delta: i64::from(out.player.money) - i64::from(before.money),
            exp,
            exp_delta: 0,
            ship: before.ship,
            hull: Some((item_id, out.player.count(item_id))),
            reason,
            item: (item_id, count),
            ..Change::default()
        };
        // A use that consumes nothing changes no stored row: only the
        // cooldown, which lives in memory.
        let stored = if change.delta == 0 && out.player.items == before.items {
            Some(Ok(()))
        } else {
            persist::with_db(zone, |db| write(db, &change))
        };
        match stored {
            Some(Ok(())) => {
                with_account(zone, player, |a| {
                    a.money = out.player.money;
                    if let Some(h) = a.hulls.get_mut(usize::from(before.ship)) {
                        *h = out.player.items.clone();
                    }
                });
                let w = wallet_mut(zone, player)?;
                w.cooldowns = out.player.cooldowns.clone();
                if let Some((a, item_id)) = ability {
                    a.apply(
                        zone,
                        &abilities::Use {
                            player,
                            arena,
                            item_id,
                            section: &section,
                        },
                    );
                }
            }
            other => {
                tracing::warn!(target: "items", pid = player.0, "request not stored: {other:?}");
                st = status::REFUSED;
                out.send = vec![request.result(st)];
            }
        }
    }
    let text = if let Some(msg) = refusal {
        msg.to_owned()
    } else if st == status::REFUSED {
        "The shop could not save that; nothing changed.".to_owned()
    } else {
        explain(zone, player, &request, st, &before)
    };
    if let Some(ShopMessage::Result(res)) = out.send.first_mut() {
        res.message = text;
    }
    // A failed save is transient: a retry of the same request must be judged
    // again, not answered from the replay cache.
    if from_pack
        && st != status::REFUSED
        && let Some(first) = out.send.first().cloned()
    {
        let w = wallet_mut(zone, player)?;
        w.recent.push_back((now, request, first));
        while w.recent.len() > REPLAY_MEMORY {
            w.recent.pop_front();
        }
    }
    Some(out.send)
}

/// After a request: sends `send` (pack holders) and the settings packet if
/// the effects changed.
fn finish(zone: &mut Zone, player: PlayerId, send: &[ShopMessage], pack: Option<&str>) {
    if let Some(pack) = pack {
        for m in send {
            send_msg(zone, player, pack, m);
        }
    }
    let ok = matches!(send.first(), Some(ShopMessage::Result(r)) if r.status == status::OK);
    if ok && apply_effects(zone, player) {
        send_settings(zone, player);
    }
}

fn on_data(zone: &mut Zone, ev: &ExtensionData) {
    let Some(pack) = shop(zone).map(|s| s.pack.clone()) else {
        return;
    };
    if ev.pack_id != pack {
        return;
    }
    let player = ev.player;
    let msg = match ShopMessage::decode(&ev.payload) {
        Ok(m) if m.is_c2s() => m,
        Ok(_) => {
            tracing::debug!(target: "items", pid = player.0, "client sent a server's shop message; dropped");
            return;
        }
        Err(e) => {
            tracing::debug!(target: "items", pid = player.0, code = e.code(), "shop payload dropped: {e}");
            return;
        }
    };
    let Some(arena) = ev
        .arena
        .filter(|&a| zone.players.get(player).is_some_and(|p| p.is_playing_in(a)))
        .filter(|&a| runs_in(zone, a))
        .filter(|&a| shop_on(zone, a))
    else {
        return;
    };
    if !extension::has_pack(zone, player, &pack) || wallet(zone, player).is_none() {
        return;
    }
    if msg == ShopMessage::CatalogReq {
        let now = zone.now();
        let w = wallet_mut(zone, player);
        let Some(w) = w else { return };
        if w.last_catalog_req
            .is_some_and(|t| now.since(t) < CATALOG_REQ_TICKS)
        {
            return;
        }
        w.last_catalog_req = Some(now);
        send_all(zone, player);
        return;
    }
    let Some(request) = Request::from_message(&msg) else {
        return;
    };
    if let Some(send) = run_request(zone, player, arena, request, true) {
        finish(zone, player, &send, Some(&pack));
    }
}

// ---- players ------------------------------------------------------------------

fn on_connect(zone: &mut Zone, player: PlayerId) {
    let Some(key) = zone
        .players
        .get(player)
        .map(|p| p.name.to_ascii_lowercase())
    else {
        return;
    };
    let start = shop(zone).map_or(DEFAULT_START_MONEY, |s| s.start_money);
    let stored = persist::with_db(zone, |db| read(db, &key));
    let (money, exp, hulls) = match stored {
        Some(Ok(Some(found))) => found,
        Some(Ok(None)) => {
            let change = Change {
                key: &key,
                money: start,
                delta: i64::from(start),
                exp: 0,
                exp_delta: 0,
                ship: 0,
                hull: None,
                reason: "start",
                item: (0, 0),
                ..Change::default()
            };
            // Money only exists with its ledger row: if the new wallet can't
            // be stored, the player gets no wallet this session (the shop
            // refuses them) and the next login tries again.
            match persist::with_db(zone, |db| write(db, &change)) {
                Some(Ok(())) => (start, 0, Default::default()),
                other => {
                    tracing::warn!(target: "items", pid = player.0, "new wallet not stored: {other:?}");
                    return;
                }
            }
        }
        other => {
            // No wallet: the shop refuses this player rather than guess.
            tracing::warn!(target: "items", pid = player.0, "wallet not read: {other:?}");
            return;
        }
    };
    let now = zone.now().0;
    let cooldowns = zone
        .res
        .get_mut::<SavedCooldowns>()
        .and_then(|s| s.0.remove(&key))
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.ready_at > now)
        .collect();
    if let Some(a) = accounts(zone) {
        a.borrow_mut().accounts.insert(
            player,
            Account {
                key: key.clone(),
                money,
                exp,
                hulls,
            },
        );
    }
    if let Some(p) = zone.players.get_mut(player) {
        p.ext.insert(Wallet {
            key,
            cooldowns,
            ..Default::default()
        });
    }
}

/// Cooldowns still running when their player left, by stored name, so a
/// reconnect doesn't reset them. Kept in memory only (a restart clears
/// them), pruned of expired ones whenever a player leaves, and at most
/// [`SAVED_COOLDOWNS_MAX`] names (those whose cooldowns end soonest go
/// first).
#[derive(Default)]
struct SavedCooldowns(std::collections::HashMap<String, Vec<Ready>>);

/// Most player names whose running cooldowns are kept after they log out.
pub const SAVED_COOLDOWNS_MAX: usize = 4096;

fn save_cooldowns(zone: &mut Zone, player: PlayerId) {
    let now = zone.now().0;
    let Some(w) = zone.players.get(player).and_then(|p| p.ext.get::<Wallet>()) else {
        return;
    };
    let key = w.key.clone();
    let running: Vec<Ready> = w
        .cooldowns
        .iter()
        .filter(|r| r.ready_at > now)
        .cloned()
        .collect();
    let saved = &mut zone.res.get_or_default::<SavedCooldowns>().0;
    saved.retain(|_, c| c.iter().any(|r| r.ready_at > now));
    if running.is_empty() {
        saved.remove(&key);
        return;
    }
    saved.insert(key, running);
    while saved.len() > SAVED_COOLDOWNS_MAX {
        let soonest = saved
            .iter()
            .min_by_key(|(_, c)| c.iter().map(|r| r.ready_at).max().unwrap_or(0))
            .map(|(k, _)| k.clone());
        match soonest {
            Some(k) => {
                saved.remove(&k);
            }
            None => break,
        }
    }
}

fn on_player_action(zone: &mut Zone, ev: &PlayerAction) {
    match ev.action {
        Action::Connect => on_connect(zone, ev.player),
        Action::Disconnect => {
            save_cooldowns(zone, ev.player);
            if let Some(a) = accounts(zone) {
                a.borrow_mut().forget(ev.player);
            }
            if let Some(p) = zone.players.get_mut(ev.player) {
                p.ext.remove::<Wallet>();
            }
        }
        Action::EnterArena => {
            if ev.arena.is_some_and(|a| runs_in(zone, a)) {
                if apply_effects(zone, ev.player) {
                    send_settings(zone, ev.player);
                }
                send_all(zone, ev.player);
            }
        }
        Action::LeaveArena => {
            // clientset drops the overrides with the arena.
            if let Some(w) = wallet_mut(zone, ev.player) {
                w.applied.clear();
            }
        }
        Action::PreEnterArena => {}
    }
}

fn on_ship_change(zone: &mut Zone, ev: &ShipFreqChange) {
    if ev.ship_change && runs_in(zone, ev.arena) {
        send_inventory(zone, ev.player);
        if !shop_on(zone, ev.arena) {
            return;
        }
        if let Some(pack) = holds_pack(zone, ev.player) {
            send_cooldowns(zone, ev.player, &pack);
        }
    }
}

// ---- chat commands ----------------------------------------------------------------

/// The native shop answers in the arena a command was typed in: a reload
/// may have set `Items:Shop = 0` since the command was added.
fn native_shop(zone: &Zone, inv: &Invocation<'_>) -> bool {
    inv.arena.is_some_and(|a| shop_on(zone, a))
}

/// The item a player typed: its id, or its name (case-insensitive, whole or
/// a part only one item's name contains).
fn find_item(catalog: &Catalog, text: &str) -> Option<u16> {
    let t = text.trim();
    if let Ok(id) = t.parse::<u16>() {
        return Some(id);
    }
    let lower = t.to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if let Some(i) = catalog
        .items
        .iter()
        .find(|i| i.name.eq_ignore_ascii_case(t))
    {
        return Some(i.item_id);
    }
    let mut hits = catalog
        .items
        .iter()
        .filter(|i| i.name.to_ascii_lowercase().contains(&lower));
    match (hits.next(), hits.next()) {
        (Some(i), None) => Some(i.item_id),
        _ => None,
    }
}

/// `<item> [count]`.
fn item_and_count(catalog: &Catalog, params: &str) -> Option<(u16, u16)> {
    let params = params.trim();
    if let Some((head, last)) = params.rsplit_once(' ')
        && let Ok(n) = last.parse::<u16>()
        && find_item(catalog, head).is_some()
    {
        return Some((find_item(catalog, head)?, n));
    }
    Some((find_item(catalog, params)?, 1))
}

fn c_trade(zone: &mut Zone, inv: &Invocation<'_>, buy: bool) {
    if !native_shop(zone, inv) {
        return;
    }
    let me = inv.sender;
    let Some(arena) = inv.arena else { return };
    let Some(catalog) = shop(zone).map(|s| s.catalog.clone()) else {
        return;
    };
    if wallet(zone, me).is_none() {
        message(zone, me, "The shop is not available to you right now.");
        return;
    }
    if inv.params.trim().is_empty() {
        let verb = if buy { "buy" } else { "sell" };
        message(
            zone,
            me,
            &format!("Usage: ?{verb} <item name or id> [count]. ?shop lists the items."),
        );
        return;
    }
    let Some((item_id, count)) = item_and_count(&catalog, inv.params) else {
        message(
            zone,
            me,
            "There is no such item (or more than one matches).",
        );
        return;
    };
    if count == 0 {
        message(zone, me, "The count must be 1 or more.");
        return;
    }
    let request = if buy {
        Request::Buy {
            req: 0,
            item_id,
            count,
        }
    } else {
        Request::Sell {
            req: 0,
            item_id,
            count,
        }
    };
    let Some(send) = run_request(zone, me, arena, request, false) else {
        return;
    };
    if let Some(ShopMessage::Result(r)) = send.first() {
        message(zone, me, &r.message);
    }
    // A pack holder's window stays current whichever way they bought.
    let pack = holds_pack(zone, me);
    let rest: Vec<ShopMessage> = send.into_iter().skip(1).collect();
    if let Some(pack) = &pack {
        for m in &rest {
            send_msg(zone, me, pack, m);
        }
    }
    let ok = !rest.is_empty();
    if ok && apply_effects(zone, me) {
        send_settings(zone, me);
    }
}

fn c_use(zone: &mut Zone, inv: &Invocation<'_>) {
    if !native_shop(zone, inv) {
        return;
    }
    let me = inv.sender;
    let Some(arena) = inv.arena else { return };
    let Some(catalog) = shop(zone).map(|s| s.catalog.clone()) else {
        return;
    };
    if wallet(zone, me).is_none() {
        message(zone, me, "The shop is not available to you right now.");
        return;
    }
    if inv.params.trim().is_empty() {
        message(zone, me, "Usage: ?use <item name or id>.");
        return;
    }
    let Some(item_id) = find_item(&catalog, inv.params.trim()) else {
        message(
            zone,
            me,
            "There is no such item (or more than one matches).",
        );
        return;
    };
    let Some(send) = run_request(zone, me, arena, Request::Use { req: 0, item_id }, false) else {
        return;
    };
    if let Some(ShopMessage::Result(r)) = send.first() {
        message(zone, me, &r.message);
    }
    if let Some(pack) = holds_pack(zone, me) {
        for m in send.iter().skip(1) {
            send_msg(zone, me, &pack, m);
        }
    }
    if send.len() > 1 && apply_effects(zone, me) {
        send_settings(zone, me);
    }
}

fn ships_text(mask: u8) -> String {
    if mask == 0xFF {
        return "all ships".into();
    }
    SHIP_NAMES
        .iter()
        .enumerate()
        .filter(|(i, _)| mask & (1 << i) != 0)
        .map(|(_, n)| *n)
        .collect::<Vec<_>>()
        .join(", ")
}

fn props_text(props: &[Prop]) -> String {
    props
        .iter()
        .map(|p| format!("{} {:+}", p.key, p.delta))
        .collect::<Vec<_>>()
        .join(", ")
}

fn c_shop(zone: &mut Zone, inv: &Invocation<'_>) {
    if !native_shop(zone, inv) {
        return;
    }
    let me = inv.sender;
    let Some(catalog) = shop(zone).map(|s| s.catalog.clone()) else {
        return;
    };
    let current = shop_player(zone, me);
    if catalog.items.is_empty() {
        message(zone, me, "The shop has nothing for sale.");
        return;
    }
    for c in &catalog.categories {
        let items: Vec<&Item> = catalog
            .items
            .iter()
            .filter(|i| i.category_id == c.category_id)
            .collect();
        if items.is_empty() {
            continue;
        }
        message(zone, me, &format!("{}:", c.name));
        for i in items {
            let have = current.as_ref().map_or(0, |p| p.count(i.item_id));
            let fits = current.as_ref().is_some_and(|p| i.fits(p.ship));
            message(
                zone,
                me,
                &format!(
                    "{:>4} {:<20} buy {:>6} sell {:>6}  {have}/{}{}  {}",
                    i.item_id,
                    i.name,
                    i.buy_price,
                    i.sell_price,
                    i.max_count,
                    if fits { "" } else { " (not this ship)" },
                    props_text(&i.props)
                ),
            );
        }
    }
}

fn c_money(zone: &mut Zone, inv: &Invocation<'_>) {
    let me = inv.sender;
    match money(zone, me) {
        Some(m) => match exp(zone, me).unwrap_or(0) {
            0 => message(zone, me, &format!("You have {m}.")),
            e => message(zone, me, &format!("You have {m}. Experience: {e}.")),
        },
        None => message(zone, me, "The shop is not available to you right now."),
    }
}

fn c_iteminfo(zone: &mut Zone, inv: &Invocation<'_>) {
    if !native_shop(zone, inv) {
        return;
    }
    let me = inv.sender;
    let Some(catalog) = shop(zone).map(|s| s.catalog.clone()) else {
        return;
    };
    let Some(item) = find_item(&catalog, inv.params).and_then(|id| catalog.item(id)) else {
        message(
            zone,
            me,
            "There is no such item (or more than one matches).",
        );
        return;
    };
    message(zone, me, &format!("{} (item {})", item.name, item.item_id));
    if !item.description.is_empty() {
        message(zone, me, &item.description);
    }
    message(
        zone,
        me,
        &format!(
            "Buy {}, sell {}, at most {} per hull, for {}.",
            item.buy_price,
            item.sell_price,
            item.max_count,
            ships_text(item.ships)
        ),
    );
    if !item.props.is_empty() {
        message(zone, me, &format!("Effects: {}.", props_text(&item.props)));
    }
}

fn c_shipitems(zone: &mut Zone, inv: &Invocation<'_>) {
    if !native_shop(zone, inv) {
        return;
    }
    let me = inv.sender;
    let Some(catalog) = shop(zone).map(|s| s.catalog.clone()) else {
        return;
    };
    let Some(mut p) = shop_player(zone, me) else {
        message(zone, me, "The shop is not available to you right now.");
        return;
    };
    if p.ship >= shop::SPECTATOR {
        message(zone, me, "Spectators have no hull.");
        return;
    }
    visible(zone, &mut p.items);
    if p.items.is_empty() {
        message(
            zone,
            me,
            &format!("Your {} carries no items.", SHIP_NAMES[usize::from(p.ship)]),
        );
        return;
    }
    message(
        zone,
        me,
        &format!("Your {} carries:", SHIP_NAMES[usize::from(p.ship)]),
    );
    for s in &p.items {
        let name = catalog
            .item(s.item_id)
            .map_or("(withdrawn item)", |i| &i.name);
        message(zone, me, &format!("{:>4} {name} x {}", s.item_id, s.count));
    }
}

// ---- module ---------------------------------------------------------------------

/// The `items` module. Load it after `persist` (and `extension`, for the
/// shop pack); attach it to the arenas where the shop runs.
pub struct ItemsModule;

impl Module for ItemsModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        let failed = |reason: String| ModuleError::Failed {
            module: "items".into(),
            reason,
        };
        match persist::with_db(zone, migrate) {
            Some(Ok(())) => {}
            Some(Err(e)) => return Err(failed(format!("creating the tables: {e}"))),
            None => return Err(failed("load persist first".into())),
        }
        let cfg = zone.cfg.global();
        let hidden = super::packrewards::reserved_ids(zone, "item").map_err(failed)?;
        let (catalog, warnings) = catalog_excluding(cfg, &hidden);
        for w in &warnings {
            tracing::warn!(target: "items", "catalogue: {w}");
        }
        let catalog_msg: Arc<[u8]> = ShopMessage::Catalog(catalog.clone())
            .encode()
            .map_err(|e| failed(format!("the catalogue can't be encoded: {e}")))?
            .into();
        let keys = catalog
            .items
            .iter()
            .filter_map(|i| Some((i.key.clone()?, i.item_id)))
            .collect();
        let Some(db) = persist::db_handle(zone) else {
            return Err(failed("load persist first".into()));
        };
        let most = catalog
            .items
            .iter()
            .map(|i| (i.item_id, i.max_count))
            .collect();
        let k = NEXT_ACCOUNTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        zone.res.insert(AccountsKey { k, db, keys, most });
        let shop = Shop {
            me,
            pack: cfg.get("Items", "Pack").unwrap_or(DEFAULT_PACK).to_owned(),
            start_money: u32::try_from(cfg.get_int(
                "Items",
                "StartMoney",
                DEFAULT_START_MONEY as i32,
            ))
            .unwrap_or(0),
            burst: u32::try_from(cfg.get_int("Items", "Burst", DEFAULT_BURST as i32).max(1))
                .unwrap_or(DEFAULT_BURST),
            window: u64::try_from(cfg.get_int("Items", "Window", DEFAULT_WINDOW as i32).max(1))
                .unwrap_or(DEFAULT_WINDOW),
            catalog: Arc::new(catalog),
            catalog_msg,
            reward_category: None,
            hidden,
        };
        tracing::info!(target: "items", items = shop.catalog.items.len(), catalog_id = shop.catalog.catalog_id, pack = %shop.pack, "catalogue loaded");
        for (item_id, stacks) in withdrawn_items(zone, &shop.catalog) {
            tracing::warn!(target: "items", item_id, stacks, "players hold an item the catalogue no longer has; it has no effect and can't be sold");
        }
        zone.res.insert(shop);
        zone.on::<PlayerAction>(me, Scope::Global, on_player_action);
        zone.on::<ShipFreqChange>(me, Scope::Global, on_ship_change);
        zone.on::<Kill>(me, Scope::Global, abilities::on_kill);
        zone.on::<ShipFreqChange>(me, Scope::Global, abilities::on_ship_change);
        zone.on::<ExtensionData>(me, Scope::Global, on_data);
        zone.on::<ArenaAction>(me, Scope::Global, move |z, ev| {
            if ev.action == ArenaActionKind::ConfChanged && runs_in(z, ev.arena) {
                add_commands(z, me, ev.arena);
            }
        });
        // Players already logged in (the module loaded late) get wallets now.
        for id in zone.players.ids() {
            if zone.players.get(id).is_some_and(|p| p.arena.is_some()) {
                on_connect(zone, id);
            }
        }
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        for id in zone.players.ids() {
            if let Some(p) = zone.players.get_mut(id) {
                p.ext.remove::<Wallet>();
            }
        }
        zone.res.remove::<Shop>();
        if let Some(key) = zone.res.remove::<AccountsKey>() {
            ACCOUNTS.with(|a| a.borrow_mut().remove(&key.k));
        }
    }

    fn attach(&self, zone: &mut Zone, me: Owner, arena: ArenaId) -> Result<(), ModuleError> {
        add_commands(zone, me, arena);
        Ok(())
    }
}

/// The arena's commands: `?money`, and the shop's unless it sets
/// `Items:Shop = 0`. Run on attaching and again when the arena's settings
/// change, so a reload turns the shop's commands on or off.
fn add_commands(zone: &mut Zone, me: Owner, arena: ArenaId) {
    zone.commands.remove_owner_in_arena(me, arena);
    {
        zone.add_command(
            me,
            "money",
            Some(arena),
            Some("Module: items\nTargets: none\nArgs: none\nShows your money.\n"),
            c_money,
        );
        if !shop_on(zone, arena) {
            return;
        }
        zone.add_command(
            me,
            "buy",
            Some(arena),
            Some(
                "Module: items\nTargets: none\nArgs: <item name or id> [count]\nBuys items for your current ship's hull. ?shop lists them.\n",
            ),
            |z, inv| c_trade(z, inv, true),
        );
        zone.add_command(
            me,
            "sell",
            Some(arena),
            Some(
                "Module: items\nTargets: none\nArgs: <item name or id> [count]\nSells items from your current ship's hull.\n",
            ),
            |z, inv| c_trade(z, inv, false),
        );
        zone.add_command(
            me,
            "use",
            Some(arena),
            Some(
                "Module: items\nTargets: none\nArgs: <item name or id>\nUses an ability your current ship's hull holds, where the arena allows abilities.\n",
            ),
            c_use,
        );
        zone.add_command(
            me,
            "shop",
            Some(arena),
            Some("Module: items\nTargets: none\nArgs: none\nLists the items for sale, with prices and what your hull holds.\n"),
            c_shop,
        );
        zone.add_command(
            me,
            "iteminfo",
            Some(arena),
            Some("Module: items\nTargets: none\nArgs: <item name or id>\nDescribes an item.\n"),
            c_iteminfo,
        );
        zone.add_command(
            me,
            "shipitems",
            Some(arena),
            Some("Module: items\nTargets: none\nArgs: none\nLists what your current ship's hull holds.\n"),
            c_shipitems,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_player_who_leaves_takes_their_windows_and_gets_them_back_from_rows() {
        let db = Connection::open_in_memory().expect("db");
        migrate(&db).expect("tables");
        let mut a = Accounts {
            db: std::sync::Arc::new(std::sync::Mutex::new(db)),
            accounts: HashMap::new(),
            keys: BTreeMap::new(),
            most: HashMap::new(),
            windows: HashMap::new(),
            clock: 0,
        };
        let (alpha, beta) = (PlayerId(1), PlayerId(2));
        for (p, key) in [(alpha, "alpha"), (beta, "beta")] {
            a.accounts.insert(
                p,
                Account {
                    key: key.into(),
                    money: 1000,
                    ..Account::default()
                },
            );
        }
        let t = a.now(0);
        for (p, name) in [(alpha, "alpha"), (beta, "beta")] {
            assert_eq!(a.window("bank", name, t), Move::default());
            a.commit(&Commit {
                pid: p.0,
                module: "bank".into(),
                reason: "pay".into(),
                at: t,
                change: LuaChange::Wallet { money: 100, exp: 0 },
            })
            .expect("stored");
        }
        a.forget(alpha);
        let names: Vec<&str> = a.windows.keys().map(|(_, n)| n.as_str()).collect();
        assert_eq!(names, ["beta"], "only beta's windows are kept");
        // alpha comes back: the window is read from the rows again
        a.accounts.insert(
            alpha,
            Account {
                key: "alpha".into(),
                money: 1100,
                ..Account::default()
            },
        );
        assert_eq!(a.window("bank", "alpha", t).earned_money, 100);
    }

    fn two_accounts() -> Accounts {
        let db = Connection::open_in_memory().expect("db");
        migrate(&db).expect("tables");
        let mut a = Accounts {
            db: std::sync::Arc::new(std::sync::Mutex::new(db)),
            accounts: HashMap::new(),
            keys: BTreeMap::from([("fuel".to_owned(), 4)]),
            most: HashMap::from([(4, 10)]),
            windows: HashMap::new(),
            clock: 0,
        };
        for (p, key) in [(PlayerId(1), "alpha"), (PlayerId(2), "beta")] {
            a.accounts.insert(
                p,
                Account {
                    key: key.into(),
                    money: 100,
                    ..Account::default()
                },
            );
        }
        a
    }

    fn step(pid: u16, t: i64, change: LuaChange) -> Commit {
        Commit {
            pid,
            module: "shop".into(),
            reason: "trade".into(),
            at: t,
            change,
        }
    }

    fn rows(a: &Accounts) -> Vec<(String, i64, i64, Option<i64>)> {
        let db = a.db.lock().expect("db");
        db.prepare("SELECT name, delta, item_delta, txn FROM items_ledger ORDER BY id")
            .expect("query")
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .expect("rows")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    }

    #[test]
    fn a_transaction_stores_one_row_a_change_sharing_a_new_txn() {
        let mut a = two_accounts();
        let t = a.now(0);
        a.commit(&step(1, t, LuaChange::Wallet { money: 5, exp: 0 }))
            .expect("single");
        let buy = [
            step(1, t, LuaChange::Wallet { money: -30, exp: 0 }),
            step(
                1,
                t,
                LuaChange::Item {
                    key: "fuel".into(),
                    ship: 0,
                    delta: 2,
                    count: 2,
                },
            ),
            // the second step on fuel sees the first
            step(
                1,
                t,
                LuaChange::Item {
                    key: "fuel".into(),
                    ship: 0,
                    delta: -1,
                    count: 1,
                },
            ),
            step(2, t, LuaChange::Wallet { money: 30, exp: 0 }),
        ];
        assert_eq!(a.commit_all(&buy), Ok(1));
        assert_eq!(a.commit_all(&buy[3..]), Ok(2));
        assert_eq!(
            rows(&a),
            [
                ("alpha".into(), 5, 0, None),
                ("alpha".into(), -30, 0, Some(1)),
                ("alpha".into(), 0, 2, Some(1)),
                ("alpha".into(), 0, -1, Some(1)),
                ("beta".into(), 30, 0, Some(1)),
                ("beta".into(), 30, 0, Some(2)),
            ]
        );
        let alpha = a.purse(1).expect("alpha");
        assert_eq!((alpha.money, alpha.hulls[0].get("fuel")), (75, Some(&1)));
        assert_eq!(a.purse(2).expect("beta").money, 160);
        // the windows count every row
        assert_eq!(a.window("shop", "beta", t).earned_money, 60);
    }

    #[test]
    fn a_transaction_with_a_step_that_cannot_apply_stores_nothing() {
        let mut a = two_accounts();
        let t = a.now(0);
        let bad = [
            step(1, t, LuaChange::Wallet { money: 50, exp: 0 }),
            // more than alpha will have
            step(
                1,
                t,
                LuaChange::Wallet {
                    money: -151,
                    exp: 0,
                },
            ),
        ];
        assert!(a.commit_all(&bad).is_err());
        assert!(rows(&a).is_empty());
        assert_eq!(a.purse(1).expect("alpha").money, 100);
        let gone = [
            step(1, t, LuaChange::Wallet { money: 1, exp: 0 }),
            step(9, t, LuaChange::Wallet { money: 1, exp: 0 }),
        ];
        assert!(a.commit_all(&gone).is_err());
        assert!(rows(&a).is_empty());
        assert_eq!(a.purse(1).expect("alpha").money, 100);
    }

    /// The tables as they were before lua-server-api 0.5 (shop 0.2.0):
    /// experience, but no `module`, `at_ms` or `item_delta`.
    const BEFORE_0_5: &str = "
        CREATE TABLE items_wallet (name TEXT PRIMARY KEY NOT NULL, money INTEGER NOT NULL,
            exp INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE items_hull (name TEXT NOT NULL, ship INTEGER NOT NULL,
            item_id INTEGER NOT NULL, count INTEGER NOT NULL, PRIMARY KEY (name, ship, item_id));
        CREATE TABLE items_ledger (id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL,
            name TEXT NOT NULL, delta INTEGER NOT NULL, balance INTEGER NOT NULL,
            reason TEXT NOT NULL, item_id INTEGER NOT NULL, count INTEGER NOT NULL,
            exp_delta INTEGER NOT NULL DEFAULT 0, exp INTEGER NOT NULL DEFAULT 0);
        INSERT INTO items_wallet VALUES ('alpha', 700, 12);
        INSERT INTO items_hull VALUES ('alpha', 0, 1, 2);
        INSERT INTO items_ledger (at, name, delta, balance, reason, item_id, count, exp_delta, exp)
            VALUES (1, 'alpha', 1000, 1000, 'start', 0, 0, 0, 0),
                   (2, 'alpha', -300, 700, 'buy', 1, 1, 0, 0);
    ";

    #[test]
    fn a_database_from_before_0_5_migrates_in_place_twice() {
        let db = Connection::open_in_memory().expect("db");
        db.execute_batch(BEFORE_0_5).expect("old tables");
        migrate(&db).expect("first migration");
        migrate(&db).expect("second migration changes nothing");
        let (money, exp, hulls) = read(&db, "alpha").expect("read").expect("row");
        assert_eq!((money, exp), (700, 12));
        assert_eq!(
            hulls[0],
            vec![Stack {
                item_id: 1,
                count: 2
            }]
        );
        let rows: Vec<(String, String, i64, i64)> = db
            .prepare("SELECT reason, module, at_ms, item_delta FROM items_ledger ORDER BY id")
            .expect("query")
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .expect("rows")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert_eq!(
            rows,
            [
                ("start".into(), String::new(), 0, 0),
                ("buy".into(), String::new(), 0, 0)
            ]
        );
        let txn: Vec<Option<i64>> = db
            .prepare("SELECT txn FROM items_ledger ORDER BY id")
            .expect("query")
            .query_map([], |r| r.get(0))
            .expect("rows")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert_eq!(txn, [None, None], "old rows are in no transaction");
        // old rows belong to no module, so no module's hourly limit counts them
        assert!(
            read_moves(
                &std::sync::Arc::new(std::sync::Mutex::new(db)),
                "bank",
                "alpha",
                -1
            )
            .is_empty()
        );
    }

    #[test]
    fn every_effect_names_real_settings_for_every_ship() {
        for (prop, settings) in EFFECTS {
            for ship in SHIP_NAMES {
                for s in *settings {
                    assert!(
                        OverrideKey::lookup(ship, s).is_some(),
                        "{prop}: {ship}:{s} is not a client setting"
                    );
                }
            }
        }
    }

    #[test]
    fn ships_parse_by_name_number_or_all() {
        assert_eq!(parse_ships("all"), Some(0xFF));
        assert_eq!(parse_ships("warbird 2"), Some(0b11));
        assert_eq!(parse_ships("Shark"), Some(0x80));
        assert_eq!(parse_ships("9"), None);
        assert_eq!(parse_ships(""), None);
    }

    #[test]
    fn overrides_add_to_the_arena_value_and_stay_in_the_field() {
        let cat = Catalog {
            catalog_id: 1,
            categories: vec![Category {
                category_id: 1,
                name: "Hull".into(),
            }],
            items: vec![Item {
                item_id: 1,
                category_id: 1,
                name: "Cell".into(),
                description: String::new(),
                buy_price: 1,
                sell_price: 0,
                ships: 0xFF,
                max_count: 9,
                usable: false,
                consumed: false,
                cooldown: 0,
                props: vec![
                    Prop {
                        key: "energy".into(),
                        delta: 100,
                    },
                    Prop {
                        key: "guns".into(),
                        delta: 5,
                    },
                ],
                key: None,
            }],
        };
        let mut hulls: [Vec<Stack>; 8] = Default::default();
        hulls[1] = vec![Stack {
            item_id: 1,
            count: 3,
        }];
        let got = wanted_overrides(&cat, &hulls, &|_| 1000);
        let energy = OverrideKey::lookup("Javelin", "InitialEnergy").unwrap();
        let guns = OverrideKey::lookup("Javelin", "MaxGuns").unwrap();
        assert!(got.contains(&(energy, 1300)));
        // a 2-bit field holds at most 3
        assert!(got.contains(&(guns, 3)));
        assert!(
            got.iter()
                .all(|(k, _)| *k != OverrideKey::lookup("Warbird", "InitialEnergy").unwrap()),
            "other hulls are untouched"
        );
    }
}
