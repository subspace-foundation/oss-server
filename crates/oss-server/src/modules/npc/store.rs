//! The RPG layer's store: each player's lasting progress in the zone's
//! persist database, their experience in the zone (table `npc_xp`) and
//! their flags and standing in each NPC pack, one record per player, pack
//! and scope (table `npc_progress`).
//!
//! - **Player.** A player is kept by name, compared without case, as the
//!   zone's names are.
//! - **Scope.** [`ZONE`] for a pack whose progress is the zone's (its
//!   `feature.toml` sets `progress = "zone"`, or nothing), or
//!   `arena:<group>` for one that sets `progress = "arena"`, where the
//!   group is the arena's `General:ScoreGroup` when it is set and not
//!   empty, else its base name ([`arena_scope`]). Standing is always the
//!   zone's, so it is kept in the pack's [`ZONE`] record.
//! - **Experience** is one total per player in the zone, at most
//!   [`MAX_XP`], whatever pack or arena gave it ([`load_xp`], [`save_xp`]).
//!   Records kept per pack before held experience of their own: when the
//!   store is first opened by a zone that keeps it zone-wide, each player's
//!   experience in those records is added to their total once ([`init`]).
//!   The records keep that old value, which is never read again.
//! - **Record times** are one best (lowest) time per player and board in
//!   the zone (table `npc_records`), whatever pack's quest or arena kept it,
//!   as npc.md's "Lasting results" says ([`save_record`], [`load_records`]).
//!   The quest host kept them in its per-pack quest state before: the first
//!   time its tables are made, each player's times there are folded in,
//!   lowest winning, and taken out of that state ([`quest_init`]).
//! - **Record.** The pack's player flags and its standings by faction, as
//!   JSON, at most [`MAX_RECORD`] bytes counting the room an old experience
//!   value could take ([`MAX_XP`]), so a change of flags or standing that
//!   would make it longer is refused. A stored record that doesn't read is
//!   left as it is: nothing is written over it.
//!
//! Nothing here resets on its own.
//!
//! The quest host ([`super::quest`]) keeps one more table here,
//! `npc_quest_state`: each player's repeat state and quest states in a pack
//! (one JSON object, by [`player_key`] and pack id).

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::types::Value;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::arena::ArenaId;
use crate::zone::Zone;

/// The scope of progress the zone keeps for every arena.
pub const ZONE: &str = "zone";

/// The longest record, in bytes of its JSON: for each player, pack and
/// scope.
pub const MAX_RECORD: usize = 4096;

/// Experience beyond this is not counted.
pub const MAX_XP: u64 = 1_000_000_000_000;

/// A player's progress in one pack at one scope.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Experience the record held before experience was the zone's, at
    /// most [`MAX_XP`]: kept as it was, and never added to or read for a
    /// level ([`init`] has added it to the player's total).
    #[serde(default)]
    pub xp: u64,
    /// The pack's flags the player has.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub flags: BTreeSet<String>,
    /// Standing by the pack's faction, −1000 to 1000; in the [`ZONE`]
    /// record only.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub standing: BTreeMap<String, i64>,
}

impl Record {
    /// The record's JSON, if it is at most [`MAX_RECORD`] bytes with its
    /// experience at [`MAX_XP`].
    pub fn encode(&self) -> Option<String> {
        let s = serde_json::to_string(self).ok()?;
        let room = MAX_XP.to_string().len() - self.xp.min(MAX_XP).to_string().len();
        (s.len() + room <= MAX_RECORD).then_some(s)
    }
}

/// Where a record is kept.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key {
    /// The pack id.
    pub pack: String,
    /// [`ZONE`], or `arena:<group>`.
    pub scope: String,
}

/// The key a player is kept by: their name in lower case.
pub fn player_key(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// The scope of an `arena` pack's progress in `arena`: `arena:` and its
/// group, `General:ScoreGroup` when it is set and not empty, else its base
/// name. `None` for an arena that doesn't exist.
pub fn arena_scope(zone: &Zone, arena: ArenaId) -> Option<String> {
    let a = zone.arenas.get(arena)?;
    let group = a
        .cfg
        .get("General", "ScoreGroup")
        .filter(|g| !g.is_empty())
        .unwrap_or(&a.basename);
    Some(format!("arena:{group}"))
}

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS npc_progress (
    player TEXT NOT NULL,
    pack TEXT NOT NULL,
    scope TEXT NOT NULL,
    data TEXT NOT NULL,
    PRIMARY KEY (player, pack, scope)
)";

const XP_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS npc_xp (
    player TEXT NOT NULL PRIMARY KEY,
    xp INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS npc_store (
    name TEXT NOT NULL PRIMARY KEY,
    value TEXT NOT NULL
)";

/// The `npc_store` row that says the per-pack experience was added to the
/// players' totals.
const XP_MERGED: &str = "xp_merged";

/// Makes the tables, if they aren't there, and the first time adds each
/// player's experience in the per-pack records to their total (warning of
/// how many players had some). Done once: in one transaction with the row
/// that says so, so opening the store again adds nothing.
pub fn init(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(SCHEMA)?;
    db.execute_batch(XP_SCHEMA)?;
    let tx = db.unchecked_transaction()?;
    let done: i64 = tx.query_row(
        "SELECT COUNT(*) FROM npc_store WHERE name = ?1",
        params![XP_MERGED],
        |r| r.get(0),
    )?;
    if done == 0 {
        let n = merge_xp(&tx)?;
        tx.execute(
            "INSERT INTO npc_store (name, value) VALUES (?1, '1')",
            params![XP_MERGED],
        )?;
        if n > 0 {
            tracing::warn!(target: "npc", players = n, "experience is now one total per player: their per-pack experience was added to it");
        }
    }
    tx.commit()
}

/// Adds each player's experience in the per-pack records to their total;
/// returns how many players had some. A record that doesn't read adds
/// nothing.
fn merge_xp(db: &Connection) -> rusqlite::Result<usize> {
    let mut sums: BTreeMap<String, u64> = BTreeMap::new();
    {
        let mut q = db.prepare("SELECT player, data FROM npc_progress")?;
        let rows = q.query_map([], |r| Ok((r.get::<_, Value>(0)?, r.get::<_, Value>(1)?)))?;
        for row in rows {
            let (Value::Text(player), Value::Text(data)) = row? else {
                continue;
            };
            let Ok(rec) = serde_json::from_str::<Record>(&data) else {
                continue;
            };
            if rec.xp > 0 {
                let sum = sums.entry(player).or_insert(0);
                *sum = sum.saturating_add(rec.xp.min(MAX_XP)).min(MAX_XP);
            }
        }
    }
    for (player, sum) in &sums {
        // a total already there that doesn't read is left as it is, as
        // everywhere else: nothing is written over it
        let Ok(had) = load_xp(db, player) else {
            tracing::warn!(target: "npc", player, "per-pack experience not added: the stored total doesn't read");
            continue;
        };
        save_xp(db, player, had.saturating_add(*sum).min(MAX_XP))?;
    }
    Ok(sums.len())
}

/// `player`'s experience in the zone: 0 for none. `Err` for a database
/// error or a stored value that isn't a whole number from 0, which the
/// caller leaves as it is.
pub fn load_xp(db: &Connection, player: &str) -> Result<u64, String> {
    let row: Option<Value> = db
        .query_row(
            "SELECT xp FROM npc_xp WHERE player = ?1",
            params![player],
            |r| r.get(0),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e.to_string()),
        })?;
    match row {
        None => Ok(0),
        Some(Value::Integer(n)) => u64::try_from(n)
            .map(|n| n.min(MAX_XP))
            .map_err(|_| format!("experience {n} is below 0")),
        Some(other) => Err(format!(
            "its experience is {:?}, not a number",
            other.data_type()
        )),
    }
}

/// Writes `xp` as `player`'s experience in the zone; 0 deletes it.
pub fn save_xp(db: &Connection, player: &str, xp: u64) -> rusqlite::Result<()> {
    let xp = xp.min(MAX_XP);
    if xp == 0 {
        db.execute("DELETE FROM npc_xp WHERE player = ?1", params![player])?;
    } else {
        db.execute(
            "INSERT INTO npc_xp (player, xp) VALUES (?1, ?2)
             ON CONFLICT (player) DO UPDATE SET xp = excluded.xp",
            params![player, i64::try_from(xp).unwrap_or(i64::MAX)],
        )?;
    }
    Ok(())
}

/// Every record of `player` (a [`player_key`]), and the keys of those that
/// don't read, which are warned of: the caller leaves those as they are.
pub fn load(
    db: &Connection,
    player: &str,
) -> rusqlite::Result<(BTreeMap<Key, Record>, BTreeSet<Key>)> {
    let mut q = db.prepare("SELECT pack, scope, data FROM npc_progress WHERE player = ?1")?;
    // read as whatever they hold: a row changed from outside, with a column
    // that isn't text, is that row's problem and not the player's
    let rows = q.query_map(params![player], |r| {
        Ok((
            r.get::<_, Value>(0)?,
            r.get::<_, Value>(1)?,
            r.get::<_, Value>(2)?,
        ))
    })?;
    let mut out = BTreeMap::new();
    let mut bad = BTreeSet::new();
    for row in rows {
        let (Value::Text(pack), Value::Text(scope), data) = row? else {
            // no key of ours names it, so nothing is written over it
            tracing::warn!(target: "npc", player, "a progress row without a text pack and scope: left as it is");
            continue;
        };
        let read = match data {
            Value::Text(t) => serde_json::from_str::<Record>(&t).map_err(|e| e.to_string()),
            other => Err(format!("its data is {:?}, not text", other.data_type())),
        };
        match read {
            Ok(mut rec) => {
                rec.xp = rec.xp.min(MAX_XP);
                for v in rec.standing.values_mut() {
                    *v = (*v).clamp(-1000, 1000);
                }
                out.insert(Key { pack, scope }, rec);
            }
            Err(e) => {
                tracing::warn!(target: "npc", player, pack, scope, "progress record not read, and kept as it is: {e}");
                bad.insert(Key { pack, scope });
            }
        }
    }
    Ok((out, bad))
}

/// How many players have a record at `key`.
pub fn count(db: &Connection, key: &Key) -> rusqlite::Result<i64> {
    db.query_row(
        "SELECT COUNT(*) FROM npc_progress WHERE pack = ?1 AND scope = ?2",
        params![key.pack, key.scope],
        |r| r.get(0),
    )
}

/// How many records `pack` has, in any scope.
pub fn count_pack(db: &Connection, pack: &str) -> rusqlite::Result<i64> {
    db.query_row(
        "SELECT COUNT(*) FROM npc_progress WHERE pack = ?1",
        params![pack],
        |r| r.get(0),
    )
}

/// Deletes every player's record at `key`; returns how many there were.
pub fn clear(db: &Connection, key: &Key) -> rusqlite::Result<usize> {
    db.execute(
        "DELETE FROM npc_progress WHERE pack = ?1 AND scope = ?2",
        params![key.pack, key.scope],
    )
}

/// Writes `rec` for `player` at `key`, whose JSON is `data` (from
/// [`Record::encode`]); an empty record is deleted instead.
pub fn save(
    db: &Connection,
    player: &str,
    key: &Key,
    rec: &Record,
    data: &str,
) -> rusqlite::Result<()> {
    if *rec == Record::default() {
        db.execute(
            "DELETE FROM npc_progress WHERE player = ?1 AND pack = ?2 AND scope = ?3",
            params![player, key.pack, key.scope],
        )?;
    } else {
        db.execute(
            "INSERT INTO npc_progress (player, pack, scope, data) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (player, pack, scope) DO UPDATE SET data = excluded.data",
            params![player, key.pack, key.scope, data],
        )?;
    }
    Ok(())
}

const QUEST_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS npc_quest_state (
    player TEXT NOT NULL,
    pack TEXT NOT NULL,
    data TEXT NOT NULL,
    PRIMARY KEY (player, pack)
);
CREATE TABLE IF NOT EXISTS npc_records (
    player TEXT NOT NULL,
    board TEXT NOT NULL,
    ms INTEGER NOT NULL,
    PRIMARY KEY (player, board)
);
CREATE TABLE IF NOT EXISTS npc_store (
    name TEXT NOT NULL PRIMARY KEY,
    value TEXT NOT NULL
)";

/// The `npc_store` row that says the record times in the quest state were
/// folded into `npc_records`.
const RECORDS_MERGED: &str = "records_merged";

/// Makes the quest host's tables, if they aren't there, and the first time
/// folds each player's record times in their per-pack quest state into
/// their zone-wide times, the lowest winning (warning of how many players
/// had some). Done once: in one transaction with the row that says so and
/// with taking the times out of the quest state, so a crash part way leaves
/// all of it as it was, and opening the store again folds nothing.
pub fn quest_init(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(QUEST_SCHEMA)?;
    let tx = db.unchecked_transaction()?;
    let done: i64 = tx.query_row(
        "SELECT COUNT(*) FROM npc_store WHERE name = ?1",
        params![RECORDS_MERGED],
        |r| r.get(0),
    )?;
    if done == 0 {
        let n = fold_records(&tx)?;
        tx.execute(
            "INSERT INTO npc_store (name, value) VALUES (?1, '1')",
            params![RECORDS_MERGED],
        )?;
        if n > 0 {
            tracing::warn!(target: "npc", players = n, "record times are now the zone's: each player's best on a board in any pack is kept once");
        }
    }
    tx.commit()
}

/// Folds every `records` member of the quest state into `npc_records`
/// (lowest winning, so folding twice changes nothing) and takes it out of
/// that state; returns how many players had a time. A stored value that
/// isn't a JSON object is left as it is. A time that isn't a whole number
/// from 0 is not folded, and goes with the rest of its `records` member.
fn fold_records(db: &Connection) -> rusqlite::Result<usize> {
    let mut rows = Vec::new();
    {
        let mut q = db.prepare("SELECT player, pack, data FROM npc_quest_state")?;
        let it = q.query_map([], |r| {
            Ok((
                r.get::<_, Value>(0)?,
                r.get::<_, Value>(1)?,
                r.get::<_, Value>(2)?,
            ))
        })?;
        for row in it {
            if let (Value::Text(player), Value::Text(pack), Value::Text(data)) = row? {
                rows.push((player, pack, data));
            }
        }
    }
    let mut players = std::collections::BTreeSet::new();
    for (player, pack, data) in rows {
        let Ok(serde_json::Value::Object(mut state)) = serde_json::from_str(&data) else {
            continue;
        };
        let Some(records) = state.remove("records") else {
            continue;
        };
        for (board, ms) in records.as_object().into_iter().flatten() {
            if let Some(ms) = ms.as_i64().filter(|&ms| ms >= 0) {
                save_record(db, &player, board, ms)?;
                players.insert(player.clone());
            }
        }
        let data = serde_json::Value::Object(state).to_string();
        save_quest_state(db, &player, &pack, &data)?;
    }
    Ok(players.len())
}

/// Keeps `ms` as `player`'s best time on `board` if it beats the one stored
/// (or none is): the lower wins, and a tie keeps the one stored.
pub fn save_record(db: &Connection, player: &str, board: &str, ms: i64) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO npc_records (player, board, ms) VALUES (?1, ?2, ?3)
         ON CONFLICT (player, board) DO UPDATE SET ms = MIN(ms, excluded.ms)",
        params![player, board, ms],
    )?;
    Ok(())
}

/// `player`'s best time on each board, in milliseconds. A stored time that
/// isn't a whole number is left out.
pub fn load_records(db: &Connection, player: &str) -> rusqlite::Result<BTreeMap<String, i64>> {
    let mut q = db.prepare("SELECT board, ms FROM npc_records WHERE player = ?1")?;
    let rows = q.query_map(params![player], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Value>(1)?))
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        if let (board, Value::Integer(ms)) = row? {
            out.insert(board, ms);
        }
    }
    Ok(out)
}

/// What is stored of `player` (a [`player_key`]) in `pack` for the quest
/// host: `Ok(None)` for nothing, `Err` for a database error or a stored
/// value that isn't a JSON object, which the caller leaves as it is.
pub fn load_quest_state(
    db: &Connection,
    player: &str,
    pack: &str,
) -> Result<Option<serde_json::Value>, String> {
    let row: Option<Value> = db
        .query_row(
            "SELECT data FROM npc_quest_state WHERE player = ?1 AND pack = ?2",
            params![player, pack],
            |r| r.get(0),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e.to_string()),
        })?;
    match row {
        None => Ok(None),
        Some(Value::Text(t)) => match serde_json::from_str::<serde_json::Value>(&t) {
            Ok(v) if v.is_object() => Ok(Some(v)),
            Ok(_) => Err("not a JSON object".into()),
            Err(e) => Err(e.to_string()),
        },
        Some(other) => Err(format!("its data is {:?}, not text", other.data_type())),
    }
}

/// Writes `data` as what is stored of `player` in `pack`.
pub fn save_quest_state(
    db: &Connection,
    player: &str,
    pack: &str,
    data: &str,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO npc_quest_state (player, pack, data) VALUES (?1, ?2, ?3)
         ON CONFLICT (player, pack) DO UPDATE SET data = excluded.data",
        params![player, pack, data],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let db = Connection::open_in_memory().expect("an in-memory database");
        init(&db).expect("the table");
        db
    }

    fn key(scope: &str) -> Key {
        Key {
            pack: "lantern-run".into(),
            scope: scope.into(),
        }
    }

    #[test]
    fn records_round_trip_by_player_pack_and_scope() {
        let db = db();
        let mut a = Record {
            xp: 120,
            ..Record::default()
        };
        a.flags.insert("sworn".into());
        let mut b = Record::default();
        b.standing.insert("dock".into(), -40);
        b.xp = 7;
        for (k, r) in [(key(ZONE), &b), (key("arena:turf"), &a)] {
            let data = r.encode().expect("short");
            save(&db, "lamp-pilot", &k, r, &data).expect("saved");
        }
        let (got, bad) = load(&db, "lamp-pilot").expect("loaded");
        assert!(bad.is_empty());
        assert_eq!(got.len(), 2);
        assert_eq!(got[&key("arena:turf")], a);
        assert_eq!(got[&key(ZONE)], b);
        assert!(load(&db, "other-pilot").expect("loaded").0.is_empty());
        // an empty record goes away
        let empty = Record::default();
        save(&db, "lamp-pilot", &key(ZONE), &empty, "{}").expect("deleted");
        assert_eq!(load(&db, "lamp-pilot").expect("loaded").0.len(), 1);
    }

    #[test]
    fn a_record_is_at_most_four_kibibytes() {
        let mut r = Record::default();
        let mut n = 0;
        while r.encode().is_some() {
            r.flags.insert(format!("flag-{n:04}"));
            n += 1;
        }
        r.flags.remove(&format!("flag-{:04}", n - 1));
        let s = r.encode().expect("fits again");
        // room is left for the most experience
        let room = MAX_XP.to_string().len() - 1;
        assert!(s.len() + room <= MAX_RECORD, "{}", s.len());
        assert!(s.len() + room > MAX_RECORD - 16, "{}", s.len());
        r.xp = MAX_XP;
        assert!(r.encode().is_some_and(|s| s.len() <= MAX_RECORD));
    }

    #[test]
    fn a_record_that_does_not_read_is_named_and_not_loaded() {
        let db = db();
        db.execute(
            "INSERT INTO npc_progress VALUES ('lamp-pilot', 'lantern-run', 'zone', 'not json')",
            [],
        )
        .expect("inserted");
        let (got, bad) = load(&db, "lamp-pilot").expect("loaded");
        assert!(got.is_empty());
        assert_eq!(bad.into_iter().collect::<Vec<_>>(), vec![key(ZONE)]);
    }

    #[test]
    fn a_standing_out_of_range_is_read_within_it() {
        let db = db();
        db.execute(
            "INSERT INTO npc_progress VALUES ('lamp-pilot', 'lantern-run', 'zone', \
             '{\"xp\":0,\"flags\":[],\"standing\":{\"dock\":-9223372036854775808,\"quay\":5000}}')",
            [],
        )
        .expect("inserted");
        let (got, bad) = load(&db, "lamp-pilot").expect("loaded");
        assert!(bad.is_empty());
        let standing = &got[&key(ZONE)].standing;
        assert_eq!(standing.get("dock"), Some(&-1000));
        assert_eq!(standing.get("quay"), Some(&1000));
    }

    #[test]
    fn a_row_whose_columns_are_not_text_is_that_row_s_problem() {
        let db = db();
        let good = Record {
            xp: 9,
            ..Record::default()
        };
        let data = good.encode().expect("short");
        save(&db, "lamp-pilot", &key("arena:turf"), &good, &data).expect("saved");
        for row in [
            "('lamp-pilot', 'lantern-run', 'zone', x'7b7d')",
            // the column is text: 42 is kept as the text "42", not a record
            "('lamp-pilot', 'lantern-run', 'arena:dock', 42)",
            "('lamp-pilot', x'37', 'zone', '{}')",
        ] {
            db.execute(&format!("INSERT INTO npc_progress VALUES {row}"), [])
                .expect("inserted");
        }
        let (got, bad) = load(&db, "lamp-pilot").expect("the others still load");
        assert_eq!(
            got.into_iter().collect::<Vec<_>>(),
            vec![(key("arena:turf"), good)]
        );
        assert_eq!(
            bad.into_iter().collect::<Vec<_>>(),
            vec![key("arena:dock"), key(ZONE)]
        );
    }

    fn put(db: &Connection, player: &str, scope: &str, pack: &str, xp: u64) {
        let rec = Record {
            xp,
            ..Record::default()
        };
        let k = Key {
            pack: pack.into(),
            scope: scope.into(),
        };
        save(db, player, &k, &rec, &rec.encode().expect("short")).expect("saved");
    }

    #[test]
    fn experience_round_trips_and_stops_at_the_most() {
        let db = db();
        assert_eq!(load_xp(&db, "lamp-pilot"), Ok(0));
        save_xp(&db, "lamp-pilot", 250).expect("saved");
        assert_eq!(load_xp(&db, "lamp-pilot"), Ok(250));
        save_xp(&db, "lamp-pilot", MAX_XP + 5).expect("saved");
        assert_eq!(load_xp(&db, "lamp-pilot"), Ok(MAX_XP));
        save_xp(&db, "lamp-pilot", 0).expect("deleted");
        let rows: i64 = db
            .query_row("SELECT COUNT(*) FROM npc_xp", [], |r| r.get(0))
            .expect("counted");
        assert_eq!(rows, 0);
        db.execute("INSERT INTO npc_xp VALUES ('dock-pilot', 'lots')", [])
            .expect("inserted");
        assert!(load_xp(&db, "dock-pilot").is_err());
        db.execute("INSERT INTO npc_xp VALUES ('quay-pilot', -3)", [])
            .expect("inserted");
        assert!(load_xp(&db, "quay-pilot").is_err());
    }

    #[test]
    fn per_pack_experience_is_added_to_the_total_once() {
        // a database as a zone that kept experience per pack left it
        let db = Connection::open_in_memory().expect("an in-memory database");
        db.execute_batch(SCHEMA).expect("the old table");
        put(&db, "lamp-pilot", ZONE, "lantern-run", 120);
        put(&db, "lamp-pilot", "arena:turf", "lantern-run", 30);
        put(&db, "lamp-pilot", ZONE, "dock.npcs", 50);
        put(&db, "dock-pilot", ZONE, "dock.npcs", MAX_XP);
        put(&db, "dock-pilot", ZONE, "lantern-run", 9);
        db.execute(
            "INSERT INTO npc_progress VALUES ('lamp-pilot', 'quay.npcs', 'zone', 'not json')",
            [],
        )
        .expect("inserted");
        init(&db).expect("opened");
        assert_eq!(load_xp(&db, "lamp-pilot"), Ok(200));
        assert_eq!(load_xp(&db, "dock-pilot"), Ok(MAX_XP), "clamped");
        // the records keep their old value
        let (recs, bad) = load(&db, "lamp-pilot").expect("loaded");
        assert_eq!(recs.values().map(|r| r.xp).sum::<u64>(), 200);
        assert_eq!(bad.len(), 1);
        // opening it again adds nothing
        save_xp(&db, "lamp-pilot", 210).expect("a later gain");
        init(&db).expect("opened again");
        assert_eq!(load_xp(&db, "lamp-pilot"), Ok(210));
    }

    #[test]
    fn the_merge_leaves_a_total_that_does_not_read_as_it_is() {
        let db = Connection::open_in_memory().expect("an in-memory database");
        db.execute_batch(SCHEMA).expect("the old table");
        db.execute_batch(XP_SCHEMA).expect("the total's table");
        put(&db, "lamp-pilot", ZONE, "lantern-run", 120);
        put(&db, "dock-pilot", ZONE, "lantern-run", 30);
        db.execute("INSERT INTO npc_xp VALUES ('lamp-pilot', 'lots')", [])
            .expect("inserted");
        init(&db).expect("opened");
        let kept: String = db
            .query_row(
                "SELECT xp FROM npc_xp WHERE player = 'lamp-pilot'",
                [],
                |r| r.get(0),
            )
            .expect("the row");
        assert_eq!(kept, "lots");
        assert_eq!(load_xp(&db, "dock-pilot"), Ok(30), "the others are added");
    }

    #[test]
    fn a_new_store_merges_nothing_and_still_marks_it_done() {
        let db = db();
        put(&db, "lamp-pilot", ZONE, "lantern-run", 40);
        // records written after the merge hold no experience of their own;
        // one that does (as here) is not added by a later opening
        init(&db).expect("opened again");
        assert_eq!(load_xp(&db, "lamp-pilot"), Ok(0));
    }

    #[test]
    fn quest_state_round_trips() {
        let db = db();
        quest_init(&db).expect("the quest table");
        assert_eq!(load_quest_state(&db, "lamp-pilot", "dock.npcs"), Ok(None));
        save_quest_state(&db, "lamp-pilot", "dock.npcs", "{\"quests\":{}}").expect("saved");
        let got = load_quest_state(&db, "lamp-pilot", "dock.npcs").expect("read");
        assert_eq!(got, Some(serde_json::json!({"quests": {}})));
        save_quest_state(&db, "lamp-pilot", "quay.npcs", "[1]").expect("saved");
        assert!(load_quest_state(&db, "lamp-pilot", "quay.npcs").is_err());
    }

    fn quest_db() -> Connection {
        let db = Connection::open_in_memory().expect("an in-memory database");
        db.execute_batch(QUEST_SCHEMA).expect("the tables");
        db
    }

    fn state(db: &Connection, player: &str, pack: &str) -> serde_json::Value {
        load_quest_state(db, player, pack)
            .expect("read")
            .unwrap_or_default()
    }

    #[test]
    fn two_packs_legacy_times_fold_once_into_the_zone_s_lowest_winning() {
        let db = quest_db();
        let alpha = r#"{"quests": {"lap": "done"}, "records": {"time": 900, "loop": 40}}"#;
        let beta = r#"{"quests": {"sprint": "done"}, "records": {"time": 500, "bad": -1}}"#;
        save_quest_state(&db, "dock-pilot", "alpha.npcs", alpha).expect("saved");
        save_quest_state(&db, "dock-pilot", "beta.npcs", beta).expect("saved");
        save_quest_state(&db, "other-pilot", "alpha.npcs", "[1]").expect("saved");
        quest_init(&db).expect("folded");
        let got = load_records(&db, "dock-pilot").expect("read");
        assert_eq!(
            got,
            BTreeMap::from([("loop".into(), 40), ("time".into(), 500)])
        );
        // taken out of the quest state, the rest left as it was
        assert_eq!(
            state(&db, "dock-pilot", "alpha.npcs"),
            serde_json::json!({"quests": {"lap": "done"}})
        );
        assert_eq!(
            state(&db, "dock-pilot", "beta.npcs")["records"],
            serde_json::Value::Null
        );
        // a stored value that doesn't read is left as it is
        assert!(load_quest_state(&db, "other-pilot", "alpha.npcs").is_err());
        // opening again folds nothing: a time put back in the state stays there
        save_quest_state(
            &db,
            "dock-pilot",
            "alpha.npcs",
            r#"{"records": {"time": 1}}"#,
        )
        .expect("saved");
        quest_init(&db).expect("opened");
        assert_eq!(load_records(&db, "dock-pilot").expect("read")["time"], 500);
    }

    #[test]
    fn a_fold_cut_short_leaves_everything_as_it_was_and_runs_again() {
        let db = quest_db();
        let alpha = r#"{"records": {"time": 900}}"#;
        let beta = r#"{"records": {"time": 500}}"#;
        save_quest_state(&db, "dock-pilot", "alpha.npcs", alpha).expect("saved");
        save_quest_state(&db, "dock-pilot", "beta.npcs", beta).expect("saved");
        // the quest state can't be written again: the fold stops after it
        // wrote the first pack's time to the zone's
        db.execute_batch(
            "CREATE TRIGGER stop BEFORE UPDATE ON npc_quest_state \
             BEGIN SELECT RAISE(ABORT, 'stopped'); END",
        )
        .expect("trigger");
        assert!(quest_init(&db).is_err());
        assert!(load_records(&db, "dock-pilot").expect("read").is_empty());
        let marked: i64 = db
            .query_row("SELECT COUNT(*) FROM npc_store", [], |r| r.get(0))
            .expect("read");
        assert_eq!(marked, 0);
        assert_eq!(
            state(&db, "dock-pilot", "alpha.npcs")["records"]["time"],
            900
        );
        // run again, it folds all of it once
        db.execute_batch("DROP TRIGGER stop").expect("dropped");
        quest_init(&db).expect("folded");
        quest_init(&db).expect("opened");
        assert_eq!(
            load_records(&db, "dock-pilot").expect("read"),
            BTreeMap::from([("time".into(), 500)])
        );
        assert_eq!(
            state(&db, "dock-pilot", "alpha.npcs")["records"],
            serde_json::Value::Null
        );
        // folding is lowest-wins: a time already kept is not raised
        save_quest_state(&db, "dock-pilot", "alpha.npcs", alpha).expect("saved");
        assert_eq!(fold_records(&db).expect("folded"), 1);
        assert_eq!(load_records(&db, "dock-pilot").expect("read")["time"], 500);
    }

    #[test]
    fn a_time_is_kept_only_when_it_beats_the_stored_one() {
        let db = quest_db();
        save_record(&db, "dock-pilot", "time", 900).expect("saved");
        save_record(&db, "dock-pilot", "time", 1200).expect("saved");
        assert_eq!(load_records(&db, "dock-pilot").expect("read")["time"], 900);
        save_record(&db, "dock-pilot", "time", 700).expect("saved");
        assert_eq!(load_records(&db, "dock-pilot").expect("read")["time"], 700);
        assert!(load_records(&db, "other-pilot").expect("read").is_empty());
    }
}
