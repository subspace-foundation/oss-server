//! The RPG layer's store: each player's lasting progress in an NPC pack,
//! one record per player, pack and scope, in the zone's persist database
//! (table `npc_progress`).
//!
//! - **Player.** A player is kept by name, compared without case, as the
//!   zone's names are.
//! - **Scope.** [`ZONE`] for a pack whose progress is the zone's (its
//!   `feature.toml` sets `progress = "zone"`, or nothing), or
//!   `arena:<group>` for one that sets `progress = "arena"`, where the
//!   group is the arena's `General:ScoreGroup` when it is set and not
//!   empty, else its base name ([`arena_scope`]). Standing is always the
//!   zone's, so it is kept in the pack's [`ZONE`] record.
//! - **Record.** Experience, the pack's player flags and its standings by
//!   faction, as JSON, at most [`MAX_RECORD`] bytes counting the room its
//!   experience could take ([`MAX_XP`]), so a change of flags or standing
//!   that would make it longer is refused, and experience never is. A
//!   stored record that doesn't read is left as it is: nothing is written
//!   over it.
//!
//! Nothing here resets on its own.
//!
//! The quest host ([`super::quest`]) keeps two more tables here:
//! `npc_quest_state`, each player's repeat state and quest states in a pack
//! (one JSON object, by [`player_key`] and pack id), and `npc_world_flags`,
//! each arena's world flags by arena name and pack id, with the Unix second
//! a timed one ends.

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
    /// Experience, at most [`MAX_XP`].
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

/// Makes the table, if it isn't there.
pub fn init(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(SCHEMA)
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
CREATE TABLE IF NOT EXISTS npc_world_flags (
    arena TEXT NOT NULL,
    pack TEXT NOT NULL,
    flag TEXT NOT NULL,
    until INTEGER,
    PRIMARY KEY (arena, pack, flag)
)";

/// Makes the quest host's tables, if they aren't there.
pub fn quest_init(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(QUEST_SCHEMA)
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

/// The world flags kept for `arena` (its name) and `pack`, with the Unix
/// second each timed one ends. A row whose columns don't read is left out.
pub fn load_world_flags(
    db: &Connection,
    arena: &str,
    pack: &str,
) -> rusqlite::Result<BTreeMap<String, Option<i64>>> {
    let mut q =
        db.prepare("SELECT flag, until FROM npc_world_flags WHERE arena = ?1 AND pack = ?2")?;
    let rows = q.query_map(params![arena, pack], |r| {
        Ok((r.get::<_, Value>(0)?, r.get::<_, Value>(1)?))
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        match row? {
            (Value::Text(flag), Value::Integer(t)) => {
                out.insert(flag, Some(t));
            }
            (Value::Text(flag), Value::Null) => {
                out.insert(flag, None);
            }
            _ => {
                tracing::warn!(target: "npc", arena, pack, "a world flag row that doesn't read: left as it is");
            }
        }
    }
    Ok(out)
}

/// Keeps world flag `flag` of `arena` and `pack`, ending at the Unix second
/// `until` if it is timed, or forgets it (`set` false).
pub fn save_world_flag(
    db: &Connection,
    (arena, pack): (&str, &str),
    flag: &str,
    set: bool,
    until: Option<i64>,
) -> rusqlite::Result<()> {
    if set {
        db.execute(
            "INSERT INTO npc_world_flags (arena, pack, flag, until) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (arena, pack, flag) DO UPDATE SET until = excluded.until",
            params![arena, pack, flag, until],
        )?;
    } else {
        db.execute(
            "DELETE FROM npc_world_flags WHERE arena = ?1 AND pack = ?2 AND flag = ?3",
            params![arena, pack, flag],
        )?;
    }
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

    #[test]
    fn quest_state_and_world_flags_round_trip() {
        let db = db();
        quest_init(&db).expect("the quest tables");
        assert_eq!(load_quest_state(&db, "lamp-pilot", "dock.npcs"), Ok(None));
        save_quest_state(&db, "lamp-pilot", "dock.npcs", "{\"quests\":{}}").expect("saved");
        let got = load_quest_state(&db, "lamp-pilot", "dock.npcs").expect("read");
        assert_eq!(got, Some(serde_json::json!({"quests": {}})));
        save_quest_state(&db, "lamp-pilot", "quay.npcs", "[1]").expect("saved");
        assert!(load_quest_state(&db, "lamp-pilot", "quay.npcs").is_err());
        let at = ("harbour", "dock.npcs");
        save_world_flag(&db, at, "storm", true, Some(1_000)).expect("saved");
        save_world_flag(&db, at, "calm", true, None).expect("saved");
        save_world_flag(&db, ("harbour2", "dock.npcs"), "storm", true, None).expect("saved");
        let flags = load_world_flags(&db, "harbour", "dock.npcs").expect("read");
        assert_eq!(
            flags,
            BTreeMap::from([("calm".to_owned(), None), ("storm".to_owned(), Some(1_000))])
        );
        save_world_flag(&db, at, "storm", false, None).expect("cleared");
        assert_eq!(
            load_world_flags(&db, "harbour", "dock.npcs")
                .expect("read")
                .len(),
            1
        );
    }
}
