//! What matchmaking keeps: ratings, matches and their players, holds, and
//! duel records.
//!
//! [`Store`] is the interface, so a later backend (such as a PostgreSQL
//! stats database) can stand in. [`SqliteStore`] keeps everything in one
//! SQLite file, its tables created and migrated by a schema version;
//! [`MemoryStore`] keeps it in memory, for tests, and can be told to fail.
//!
//! The game loop never writes itself: it hands writes to a [`Writer`],
//! which runs them on a thread of its own, in order. A write that fails for
//! a reason that can pass (the file busy or locked, the disk full or
//! failing) is reported and retried until it is stored; one no store can
//! keep is refused before it is queued, and one the store refuses for good
//! is reported as dropped. Nothing is dropped without a report. The queue
//! is bounded, and reads and shutting down wait a bounded time. Reads go
//! through the writer too, so they see every write handed to it before
//! them.
//!
//! Players are keyed by their authenticated name, as given.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::rating::Rating;

/// A store's error: what went wrong, for the log, and whether trying again
/// can help.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreError {
    /// What went wrong.
    pub message: String,
    /// Whether it can pass (busy, locked, I/O, a full disk): the
    /// [`Writer`] retries only these.
    pub transient: bool,
}

impl StoreError {
    /// An error that trying again won't fix, such as a value out of range.
    pub fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: false,
        }
    }

    /// An error that can pass.
    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: true,
        }
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    /// SQLite's busy, locked, I/O, full, can't-open, out-of-memory and
    /// read-only errors can pass; the rest (constraints, conversions,
    /// SQL) can't.
    fn from(e: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode as C;
        let transient = matches!(
            &e,
            rusqlite::Error::SqliteFailure(f, _) if matches!(
                f.code,
                C::DatabaseBusy | C::DatabaseLocked | C::SystemIoFailure | C::DiskFull
                    | C::CannotOpen | C::OutOfMemory | C::ReadOnly
            )
        );
        Self {
            message: e.to_string(),
            transient,
        }
    }
}

/// The result of a store call.
pub type Result<T> = std::result::Result<T, StoreError>;

/// A player's rating in one rating group and season.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerRating {
    /// The player's authenticated name.
    pub player: String,
    /// The rating group.
    pub group: String,
    /// The season's name ([`crate::rating::Seasons::season_at`]).
    pub season: String,
    /// The belief.
    pub rating: Rating,
    /// Rated matches played in this season.
    pub games: u32,
    /// When the last one ended, seconds since the Unix epoch (0: never).
    pub last_played: u64,
    /// The name as the player last played under, in its own case, for
    /// lists such as a leaderboard; empty for a row from before schema 3.
    pub name: String,
    /// Rated matches won, lost and drawn in this season, counted from
    /// schema 3 on (a row from before it starts at 0).
    pub wins: u32,
    /// See `wins`.
    pub losses: u32,
    /// See `wins`.
    pub draws: u32,
}

/// One match, as saved when it ends.
#[derive(Clone, Debug, PartialEq)]
pub struct MatchRecord {
    /// The match's id, chosen by the caller ([`Store::next_match_id`]).
    pub id: u64,
    /// The queue it was made from.
    pub queue: String,
    /// Its type, such as `2v2`.
    pub kind: String,
    /// Start and end, seconds since the Unix epoch.
    pub start: u64,
    /// See `start`.
    pub end: u64,
    /// The winning team's index, `None` for a draw.
    pub winner: Option<u8>,
    /// How it ended, such as `win`, `time` or `abandoned`.
    pub reason: String,
    /// Everyone who played in it.
    pub players: Vec<MatchPlayer>,
}

/// One player's part in a match.
#[derive(Clone, Debug, PartialEq)]
pub struct MatchPlayer {
    /// The player's authenticated name.
    pub player: String,
    /// Their team's index.
    pub team: u8,
    /// Seconds they played.
    pub seconds: u32,
    /// Their rating before the match.
    pub before: Rating,
    /// And after.
    pub after: Rating,
}

/// A queue hold: the player can't join a queue until `until`.
#[derive(Clone, Debug, PartialEq)]
pub struct Hold {
    /// The player's authenticated name.
    pub player: String,
    /// When it was given, seconds since the Unix epoch.
    pub at: u64,
    /// When it ends.
    pub until: u64,
    /// Why, such as `not_ready` or `left`.
    pub reason: String,
}

/// A player's duel record (match type `duel`): rated duels only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DuelStats {
    /// The player's authenticated name.
    pub player: String,
    /// The rating group of their last duel, where their rating is read.
    pub group: String,
    /// Rated duels played.
    pub played: u32,
    /// Of those, won.
    pub wins: u32,
    /// Lost.
    pub losses: u32,
    /// Drawn.
    pub draws: u32,
    /// Kills in rated duels.
    pub kills: u32,
    /// Deaths in rated duels.
    pub deaths: u32,
    /// The best displayed rating after a duel, once there was one.
    pub best_rating: Option<u16>,
    /// Duels won in a row, up to the last.
    pub streak: u32,
    /// The longest such run.
    pub best_streak: u32,
}

/// Where matchmaking's records are kept.
pub trait Store: Send {
    /// The player's rating in `group` in its latest season, if any.
    fn rating(&mut self, player: &str, group: &str) -> Result<Option<PlayerRating>>;
    /// Stores a rating (one row per player, group and season).
    fn put_rating(&mut self, r: &PlayerRating) -> Result<()>;
    /// How many seasons staff have started in `group` by hand.
    fn manual_season(&mut self, group: &str) -> Result<u32>;
    /// Sets that count.
    fn set_manual_season(&mut self, group: &str, n: u32) -> Result<()>;
    /// An id no saved match has: one more than the highest.
    fn next_match_id(&mut self) -> Result<u64>;
    /// Saves a match and its players. Saving the same id again replaces it.
    fn save_match(&mut self, m: &MatchRecord) -> Result<()>;
    /// A saved match.
    fn get_match(&mut self, id: u64) -> Result<Option<MatchRecord>>;
    /// Stores a hold.
    fn put_hold(&mut self, h: &Hold) -> Result<()>;
    /// The player's holds given at or after `since`, oldest first.
    fn holds_since(&mut self, player: &str, since: u64) -> Result<Vec<Hold>>;
    /// Ends every hold the player has that is still running at `now`, so
    /// they can queue; the holds stay on record.
    fn clear_holds(&mut self, player: &str, now: u64) -> Result<()>;
    /// The player's duel record, if any.
    fn duel_stats(&mut self, _player: &str) -> Result<Option<DuelStats>> {
        Ok(None)
    }
    /// Stores a duel record (one row per player). A store that keeps none
    /// refuses it.
    fn put_duel_stats(&mut self, _s: &DuelStats) -> Result<()> {
        Err(StoreError::permanent("this store keeps no duel stats"))
    }
    /// Applies `writes` together: all of them, or (on an error) none. The
    /// default applies them one by one, which a store whose writes can't
    /// fail part-way may keep.
    fn apply_batch(&mut self, writes: &[Write]) -> Result<()> {
        for w in writes {
            w.apply(self.as_dyn())?;
        }
        Ok(())
    }
    /// What a server needs at start: every player's rating in its latest
    /// season, the holds given at or after `holds_since`, the manual season
    /// counts and the next match id.
    fn snapshot(&mut self, holds_since: u64) -> Result<Snapshot>;
    /// `self` as a trait object (for the default [`Store::apply_batch`]).
    fn as_dyn(&mut self) -> &mut dyn Store;
}

/// What [`Store::snapshot`] returns.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    /// Each player's rating in each group, in its latest season.
    pub ratings: Vec<PlayerRating>,
    /// The holds asked for, oldest first.
    pub holds: Vec<Hold>,
    /// Each group's manual season count, where staff have started one.
    pub manual_seasons: Vec<(String, u32)>,
    /// Every player's duel record.
    pub duel_stats: Vec<DuelStats>,
    /// [`Store::next_match_id`].
    pub next_match_id: u64,
}

// ---- SQLite ---------------------------------------------------------------

/// Each step brings the schema from its index to the next version.
const MIGRATIONS: &[&str] = &[
    // 0 -> 1
    "CREATE TABLE rating (player TEXT NOT NULL, rating_group TEXT NOT NULL,
        season TEXT NOT NULL, mu REAL NOT NULL, sigma REAL NOT NULL,
        games INTEGER NOT NULL, last_played INTEGER NOT NULL, updated INTEGER NOT NULL,
        PRIMARY KEY (player, rating_group, season));
     CREATE TABLE match (id INTEGER PRIMARY KEY, queue TEXT NOT NULL, kind TEXT NOT NULL,
        start INTEGER NOT NULL, end INTEGER NOT NULL, winner INTEGER, reason TEXT NOT NULL);
     CREATE TABLE match_player (match INTEGER NOT NULL REFERENCES match(id) ON DELETE CASCADE,
        player TEXT NOT NULL, team INTEGER NOT NULL, seconds INTEGER NOT NULL,
        mu_before REAL NOT NULL, sigma_before REAL NOT NULL,
        mu_after REAL NOT NULL, sigma_after REAL NOT NULL, PRIMARY KEY (match, player));
     CREATE TABLE hold (id INTEGER PRIMARY KEY AUTOINCREMENT, player TEXT NOT NULL,
        at INTEGER NOT NULL, until INTEGER NOT NULL, reason TEXT NOT NULL);
     CREATE INDEX hold_player ON hold (player, at);
     CREATE TABLE season (rating_group TEXT PRIMARY KEY, manual INTEGER NOT NULL);",
    // 1 -> 2: duel stats
    "CREATE TABLE duel_stats (player TEXT PRIMARY KEY, rating_group TEXT NOT NULL,
        played INTEGER NOT NULL, wins INTEGER NOT NULL, losses INTEGER NOT NULL,
        draws INTEGER NOT NULL, kills INTEGER NOT NULL, deaths INTEGER NOT NULL,
        best_rating INTEGER, streak INTEGER NOT NULL, best_streak INTEGER NOT NULL);",
    // 2 -> 3: a season's record and the name as played, for leaderboards
    "ALTER TABLE rating ADD COLUMN name TEXT NOT NULL DEFAULT '';
     ALTER TABLE rating ADD COLUMN wins INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE rating ADD COLUMN losses INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE rating ADD COLUMN draws INTEGER NOT NULL DEFAULT 0;",
];

/// The schema version this crate writes.
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

/// Everything in one SQLite file (normally `data/matchmaking.db`).
pub struct SqliteStore {
    db: rusqlite::Connection,
    /// Rows written, so a rating's latest season is the last one written.
    seq: i64,
}

impl SqliteStore {
    /// Opens (creating it if need be) and migrates the file at `path`, in
    /// write-ahead-log mode.
    ///
    /// A commit appends to `<file>-wal` rather than creating and deleting a
    /// rollback journal beside the file each time. On Windows that delete
    /// fails while another process (a virus scanner, the search indexer)
    /// still has the new journal open, and the [`Writer`] then retries the
    /// write with growing waits, so writes fell seconds behind. The file
    /// keeps `-wal` and `-shm` files beside it while it is open; moving or
    /// copying the store means all three, with the zone stopped.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|e| StoreError::transient(e.to_string()))?;
        }
        let db = rusqlite::Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        // a file system without the shared memory WAL needs keeps the old
        // mode, which still works ([`journal_mode`](Self::journal_mode) says)
        let _mode: String = db.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        Self::from_connection(db)
    }

    /// The file's journal mode: `wal` for a store [`open`](Self::open)ed
    /// from a file where the file system allows it, `memory` for one in
    /// memory.
    pub fn journal_mode(&self) -> Result<String> {
        Ok(self.db.query_row("PRAGMA journal_mode", [], |r| r.get(0))?)
    }

    /// An in-memory SQLite database (for tests).
    pub fn open_in_memory() -> Result<Self> {
        Self::from_connection(rusqlite::Connection::open_in_memory()?)
    }

    fn from_connection(db: rusqlite::Connection) -> Result<Self> {
        db.busy_timeout(Duration::from_secs(5))?;
        db.pragma_update(None, "foreign_keys", true)?;
        migrate(&db)?;
        let seq = db.query_row("SELECT COALESCE(MAX(updated), 0) FROM rating", [], |r| {
            r.get(0)
        })?;
        Ok(Self { db, seq })
    }

    /// How long a write waits for the file while another connection holds
    /// it (5 seconds unless set) before failing with a busy error, which
    /// the [`Writer`] retries.
    pub fn set_busy_timeout(&mut self, t: Duration) -> Result<()> {
        Ok(self.db.busy_timeout(t)?)
    }

    /// The file's schema version.
    pub fn schema_version(&self) -> Result<i64> {
        Ok(self.db.query_row("PRAGMA user_version", [], |r| r.get(0))?)
    }
}

fn migrate(db: &rusqlite::Connection) -> Result<()> {
    let have: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if have > SCHEMA_VERSION {
        return Err(StoreError::permanent(format!(
            "the matchmaking database is schema version {have}, newer than this server's {SCHEMA_VERSION}"
        )));
    }
    if have < 0 {
        return Err(StoreError::permanent(format!(
            "the matchmaking database has schema version {have}, which no server writes"
        )));
    }
    for (v, sql) in MIGRATIONS.iter().enumerate().skip(have as usize) {
        let tx = db.unchecked_transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", v as i64 + 1)?;
        tx.commit()?;
    }
    Ok(())
}

fn to_i64(n: u64) -> Result<i64> {
    i64::try_from(n).map_err(|_| StoreError::permanent(format!("{n} is out of range")))
}

/// A rating a store can keep: finite, with a positive sigma.
fn check_rating(r: &Rating) -> Result<()> {
    if r.mu.is_finite() && r.sigma.is_finite() && r.sigma > 0.0 {
        Ok(())
    } else {
        Err(StoreError::permanent(format!("{r:?} isn't a rating")))
    }
}

impl Store for SqliteStore {
    fn rating(&mut self, player: &str, group: &str) -> Result<Option<PlayerRating>> {
        let mut st = self.db.prepare_cached(
            "SELECT season, mu, sigma, games, last_played, name, wins, losses, draws FROM rating
             WHERE player = ?1 AND rating_group = ?2 ORDER BY updated DESC LIMIT 1",
        )?;
        let mut rows = st.query(rusqlite::params![player, group])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some(PlayerRating {
            player: player.to_owned(),
            group: group.to_owned(),
            season: row.get(0)?,
            rating: Rating {
                mu: row.get(1)?,
                sigma: row.get(2)?,
            },
            games: row.get(3)?,
            last_played: row.get::<_, i64>(4)? as u64,
            name: row.get(5)?,
            wins: row.get(6)?,
            losses: row.get(7)?,
            draws: row.get(8)?,
        }))
    }

    fn put_rating(&mut self, r: &PlayerRating) -> Result<()> {
        check_player_rating(r)?;
        self.seq += 1;
        self.db.execute(
            "INSERT INTO rating (player, rating_group, season, mu, sigma, games, last_played,
               updated, name, wins, losses, draws)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT (player, rating_group, season) DO UPDATE SET mu = ?4, sigma = ?5,
               games = ?6, last_played = ?7, updated = ?8, name = ?9, wins = ?10,
               losses = ?11, draws = ?12",
            rusqlite::params![
                r.player,
                r.group,
                r.season,
                r.rating.mu,
                r.rating.sigma,
                r.games,
                to_i64(r.last_played)?,
                self.seq,
                r.name,
                r.wins,
                r.losses,
                r.draws
            ],
        )?;
        Ok(())
    }

    fn manual_season(&mut self, group: &str) -> Result<u32> {
        let n: Option<u32> = self
            .db
            .query_row(
                "SELECT manual FROM season WHERE rating_group = ?1",
                [group],
                |r| r.get(0),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            })?;
        Ok(n.unwrap_or(0))
    }

    fn set_manual_season(&mut self, group: &str, n: u32) -> Result<()> {
        self.db.execute(
            "INSERT INTO season (rating_group, manual) VALUES (?1, ?2)
             ON CONFLICT (rating_group) DO UPDATE SET manual = ?2",
            rusqlite::params![group, n],
        )?;
        Ok(())
    }

    fn next_match_id(&mut self) -> Result<u64> {
        let max: i64 = self
            .db
            .query_row("SELECT COALESCE(MAX(id), 0) FROM match", [], |r| r.get(0))?;
        Ok(max as u64 + 1)
    }

    fn save_match(&mut self, m: &MatchRecord) -> Result<()> {
        check_match(m)?;
        // a savepoint, so a match can be saved inside a batch
        let tx = self.db.savepoint()?;
        let id = to_i64(m.id)?;
        tx.execute("DELETE FROM match WHERE id = ?1", [id])?;
        tx.execute(
            "INSERT INTO match (id, queue, kind, start, end, winner, reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                id,
                m.queue,
                m.kind,
                to_i64(m.start)?,
                to_i64(m.end)?,
                m.winner,
                m.reason
            ],
        )?;
        for p in &m.players {
            tx.execute(
                "INSERT INTO match_player (match, player, team, seconds, mu_before, sigma_before,
                   mu_after, sigma_after) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                rusqlite::params![
                    id,
                    p.player,
                    p.team,
                    p.seconds,
                    p.before.mu,
                    p.before.sigma,
                    p.after.mu,
                    p.after.sigma
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn get_match(&mut self, id: u64) -> Result<Option<MatchRecord>> {
        let id = to_i64(id)?;
        let m = self.db.query_row(
            "SELECT queue, kind, start, end, winner, reason FROM match WHERE id = ?1",
            [id],
            |r| {
                Ok(MatchRecord {
                    id: id as u64,
                    queue: r.get(0)?,
                    kind: r.get(1)?,
                    start: r.get::<_, i64>(2)? as u64,
                    end: r.get::<_, i64>(3)? as u64,
                    winner: r.get(4)?,
                    reason: r.get(5)?,
                    players: Vec::new(),
                })
            },
        );
        let mut m = match m {
            Ok(m) => m,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut st = self.db.prepare_cached(
            "SELECT player, team, seconds, mu_before, sigma_before, mu_after, sigma_after
             FROM match_player WHERE match = ?1 ORDER BY team, player",
        )?;
        m.players = st
            .query_map([id], |r| {
                Ok(MatchPlayer {
                    player: r.get(0)?,
                    team: r.get(1)?,
                    seconds: r.get(2)?,
                    before: Rating {
                        mu: r.get(3)?,
                        sigma: r.get(4)?,
                    },
                    after: Rating {
                        mu: r.get(5)?,
                        sigma: r.get(6)?,
                    },
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Some(m))
    }

    fn put_hold(&mut self, h: &Hold) -> Result<()> {
        self.db.execute(
            "INSERT INTO hold (player, at, until, reason) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![h.player, to_i64(h.at)?, to_i64(h.until)?, h.reason],
        )?;
        Ok(())
    }

    fn holds_since(&mut self, player: &str, since: u64) -> Result<Vec<Hold>> {
        let mut st = self.db.prepare_cached(
            "SELECT at, until, reason FROM hold WHERE player = ?1 AND at >= ?2 ORDER BY at, id",
        )?;
        let holds = st
            .query_map(rusqlite::params![player, to_i64(since)?], |r| {
                Ok(Hold {
                    player: player.to_owned(),
                    at: r.get::<_, i64>(0)? as u64,
                    until: r.get::<_, i64>(1)? as u64,
                    reason: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(holds)
    }

    fn clear_holds(&mut self, player: &str, now: u64) -> Result<()> {
        let now = to_i64(now)?;
        self.db.execute(
            "UPDATE hold SET until = ?2 WHERE player = ?1 AND until > ?2",
            rusqlite::params![player, now],
        )?;
        Ok(())
    }

    /// In one SQLite transaction (a savepoint), so a batch is one commit
    /// to disk.
    fn apply_batch(&mut self, writes: &[Write]) -> Result<()> {
        // the outermost batch is its own transaction; one inside another
        // (a batch in a batch) is a savepoint of it
        let outer = self.db.is_autocommit();
        self.db.execute_batch("SAVEPOINT batch")?;
        let seq = self.seq;
        let done = writes
            .iter()
            .try_for_each(|w| w.apply(self))
            // releasing the outermost savepoint commits, which can fail
            // (the file busy): then the batch is undone like any other
            .and_then(|()| Ok(self.db.execute_batch("RELEASE batch")?));
        if let Err(e) = done {
            self.seq = seq;
            let undo = if outer {
                "ROLLBACK"
            } else {
                "ROLLBACK TO batch; RELEASE batch"
            };
            if self.db.execute_batch(undo).is_err() || (outer && !self.db.is_autocommit()) {
                // never leave a transaction open for later writes to nest in
                let _ = self.db.execute_batch("ROLLBACK");
            }
            return Err(e);
        }
        Ok(())
    }

    fn duel_stats(&mut self, player: &str) -> Result<Option<DuelStats>> {
        let mut st = self.db.prepare_cached(DUEL_SELECT_ONE)?;
        let mut rows = st.query_map([player], duel_row)?;
        Ok(rows.next().transpose()?)
    }

    fn put_duel_stats(&mut self, d: &DuelStats) -> Result<()> {
        self.db.execute(
            "INSERT INTO duel_stats (player, rating_group, played, wins, losses, draws, kills,
               deaths, best_rating, streak, best_streak)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT (player) DO UPDATE SET rating_group = ?2, played = ?3, wins = ?4,
               losses = ?5, draws = ?6, kills = ?7, deaths = ?8, best_rating = ?9,
               streak = ?10, best_streak = ?11",
            rusqlite::params![
                d.player,
                d.group,
                d.played,
                d.wins,
                d.losses,
                d.draws,
                d.kills,
                d.deaths,
                d.best_rating,
                d.streak,
                d.best_streak
            ],
        )?;
        Ok(())
    }

    fn snapshot(&mut self, holds_since: u64) -> Result<Snapshot> {
        let mut st = self.db.prepare_cached(
            "SELECT player, rating_group, season, mu, sigma, games, last_played, name, wins,
               losses, draws FROM rating r
             WHERE updated = (SELECT MAX(updated) FROM rating
                              WHERE player = r.player AND rating_group = r.rating_group)
             ORDER BY player, rating_group",
        )?;
        let ratings = st
            .query_map([], |r| {
                Ok(PlayerRating {
                    player: r.get(0)?,
                    group: r.get(1)?,
                    season: r.get(2)?,
                    rating: Rating {
                        mu: r.get(3)?,
                        sigma: r.get(4)?,
                    },
                    games: r.get(5)?,
                    last_played: r.get::<_, i64>(6)? as u64,
                    name: r.get(7)?,
                    wins: r.get(8)?,
                    losses: r.get(9)?,
                    draws: r.get(10)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(st);
        let mut st = self.db.prepare_cached(
            "SELECT player, at, until, reason FROM hold WHERE at >= ?1 ORDER BY at, id",
        )?;
        let holds = st
            .query_map([to_i64(holds_since)?], |r| {
                Ok(Hold {
                    player: r.get(0)?,
                    at: r.get::<_, i64>(1)? as u64,
                    until: r.get::<_, i64>(2)? as u64,
                    reason: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(st);
        let mut st = self
            .db
            .prepare_cached("SELECT rating_group, manual FROM season ORDER BY rating_group")?;
        let manual_seasons = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(st);
        let mut st = self.db.prepare_cached(DUEL_SELECT_ALL)?;
        let duel_stats = st
            .query_map([], duel_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(st);
        Ok(Snapshot {
            ratings,
            holds,
            manual_seasons,
            duel_stats,
            next_match_id: self.next_match_id()?,
        })
    }

    fn as_dyn(&mut self) -> &mut dyn Store {
        self
    }
}

const DUEL_SELECT_ONE: &str = "SELECT player, rating_group, played, wins, losses, draws, kills, deaths, best_rating, streak, best_streak FROM duel_stats WHERE player = ?1";
const DUEL_SELECT_ALL: &str = "SELECT player, rating_group, played, wins, losses, draws, kills, deaths, best_rating, streak, best_streak FROM duel_stats ORDER BY player";

fn duel_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<DuelStats> {
    Ok(DuelStats {
        player: r.get(0)?,
        group: r.get(1)?,
        played: r.get(2)?,
        wins: r.get(3)?,
        losses: r.get(4)?,
        draws: r.get(5)?,
        kills: r.get(6)?,
        deaths: r.get(7)?,
        best_rating: r.get(8)?,
        streak: r.get(9)?,
        best_streak: r.get(10)?,
    })
}

// ---- in memory ------------------------------------------------------------

/// Everything in memory, for tests. [`MemoryStore::fail_next`] makes the
/// next calls fail, to test what happens when the disk does. It checks
/// writes as [`SqliteStore`] does.
#[derive(Clone, Default)]
pub struct MemoryStore {
    /// Ratings by player, group and season, with the order written.
    ratings: BTreeMap<(String, String, String), (u64, PlayerRating)>,
    seq: u64,
    seasons: BTreeMap<String, u32>,
    matches: BTreeMap<u64, MatchRecord>,
    holds: Vec<Hold>,
    duels: BTreeMap<String, DuelStats>,
    failing: u32,
    failing_transient: bool,
    /// Calls to let through before `failing` starts.
    passing: u32,
    /// Calls made, failed ones included.
    pub calls: u32,
}

impl MemoryStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes the next `n` calls fail, with errors that can pass
    /// (`transient`) or can't.
    pub fn fail_next(&mut self, n: u32, transient: bool) {
        self.fail_after(0, n, transient);
    }

    /// Lets `pass` calls through, then makes the `n` after them fail.
    pub fn fail_after(&mut self, pass: u32, n: u32, transient: bool) {
        self.passing = pass;
        self.failing = n;
        self.failing_transient = transient;
    }

    fn call(&mut self) -> Result<()> {
        self.calls += 1;
        if self.passing > 0 {
            self.passing -= 1;
            return Ok(());
        }
        if self.failing > 0 {
            self.failing -= 1;
            return Err(StoreError {
                message: "the store is failing, as told".into(),
                transient: self.failing_transient,
            });
        }
        Ok(())
    }
}

impl Store for MemoryStore {
    fn rating(&mut self, player: &str, group: &str) -> Result<Option<PlayerRating>> {
        self.call()?;
        Ok(self
            .ratings
            .iter()
            .filter(|((p, g, _), _)| p == player && g == group)
            .max_by_key(|(_, (seq, _))| *seq)
            .map(|(_, (_, r))| r.clone()))
    }

    fn put_rating(&mut self, r: &PlayerRating) -> Result<()> {
        self.call()?;
        check_player_rating(r)?;
        self.seq += 1;
        let k = (r.player.clone(), r.group.clone(), r.season.clone());
        self.ratings.insert(k, (self.seq, r.clone()));
        Ok(())
    }

    fn manual_season(&mut self, group: &str) -> Result<u32> {
        self.call()?;
        Ok(self.seasons.get(group).copied().unwrap_or(0))
    }

    fn set_manual_season(&mut self, group: &str, n: u32) -> Result<()> {
        self.call()?;
        self.seasons.insert(group.to_owned(), n);
        Ok(())
    }

    fn next_match_id(&mut self) -> Result<u64> {
        self.call()?;
        Ok(self.matches.keys().next_back().map_or(1, |m| m + 1))
    }

    fn save_match(&mut self, m: &MatchRecord) -> Result<()> {
        self.call()?;
        check_match(m)?;
        let mut m = m.clone();
        m.players
            .sort_by(|a, b| (a.team, &a.player).cmp(&(b.team, &b.player)));
        self.matches.insert(m.id, m);
        Ok(())
    }

    fn get_match(&mut self, id: u64) -> Result<Option<MatchRecord>> {
        self.call()?;
        Ok(self.matches.get(&id).cloned())
    }

    fn put_hold(&mut self, h: &Hold) -> Result<()> {
        self.call()?;
        check_hold(h)?;
        self.holds.push(h.clone());
        Ok(())
    }

    fn holds_since(&mut self, player: &str, since: u64) -> Result<Vec<Hold>> {
        self.call()?;
        let mut out: Vec<Hold> = self
            .holds
            .iter()
            .filter(|h| h.player == player && h.at >= since)
            .cloned()
            .collect();
        out.sort_by_key(|h| h.at);
        Ok(out)
    }

    fn clear_holds(&mut self, player: &str, now: u64) -> Result<()> {
        self.call()?;
        for h in self
            .holds
            .iter_mut()
            .filter(|h| h.player == player && h.until > now)
        {
            h.until = now;
        }
        Ok(())
    }

    fn duel_stats(&mut self, player: &str) -> Result<Option<DuelStats>> {
        self.call()?;
        Ok(self.duels.get(player).cloned())
    }

    fn put_duel_stats(&mut self, d: &DuelStats) -> Result<()> {
        self.call()?;
        self.duels.insert(d.player.clone(), d.clone());
        Ok(())
    }

    /// All or none: on an error the store is put back as it was (the
    /// calls count and any failures still told stay as they are). Only a
    /// store told to fail can fail part-way, so only then is it copied
    /// first.
    fn apply_batch(&mut self, writes: &[Write]) -> Result<()> {
        writes.iter().try_for_each(Write::check)?;
        if self.failing == 0 {
            return writes.iter().try_for_each(|w| w.apply(self));
        }
        let before = self.clone();
        let done = writes.iter().try_for_each(|w| w.apply(self));
        if done.is_err() {
            let (calls, failing, passing) = (self.calls, self.failing, self.passing);
            *self = before;
            self.calls = calls;
            self.failing = failing;
            self.passing = passing;
        }
        done
    }

    fn snapshot(&mut self, holds_since: u64) -> Result<Snapshot> {
        self.call()?;
        let mut latest: BTreeMap<(String, String), (u64, PlayerRating)> = BTreeMap::new();
        for ((p, g, _), (seq, r)) in &self.ratings {
            let k = (p.clone(), g.clone());
            if latest.get(&k).is_none_or(|(s, _)| s < seq) {
                latest.insert(k, (*seq, r.clone()));
            }
        }
        let mut holds: Vec<Hold> = self
            .holds
            .iter()
            .filter(|h| h.at >= holds_since)
            .cloned()
            .collect();
        holds.sort_by_key(|h| h.at);
        Ok(Snapshot {
            ratings: latest.into_values().map(|(_, r)| r).collect(),
            holds,
            manual_seasons: self.seasons.iter().map(|(g, n)| (g.clone(), *n)).collect(),
            duel_stats: self.duels.values().cloned().collect(),
            next_match_id: self.matches.keys().next_back().map_or(1, |m| m + 1),
        })
    }

    fn as_dyn(&mut self) -> &mut dyn Store {
        self
    }
}

// ---- checks ---------------------------------------------------------------

/// A rating row a store can keep.
pub fn check_player_rating(r: &PlayerRating) -> Result<()> {
    check_rating(&r.rating)?;
    to_i64(r.last_played).map(drop)
}

/// A match a store can keep.
pub fn check_match(m: &MatchRecord) -> Result<()> {
    for n in [m.id, m.start, m.end] {
        to_i64(n)?;
    }
    for p in &m.players {
        check_rating(&p.before)?;
        check_rating(&p.after)?;
    }
    Ok(())
}

/// A hold a store can keep.
pub fn check_hold(h: &Hold) -> Result<()> {
    to_i64(h.at)?;
    to_i64(h.until).map(drop)
}

// ---- the writer thread ----------------------------------------------------

/// A write handed to the [`Writer`].
#[derive(Clone, Debug, PartialEq)]
pub enum Write {
    /// [`Store::put_rating`].
    Rating(PlayerRating),
    /// [`Store::save_match`].
    Match(MatchRecord),
    /// [`Store::put_hold`].
    Hold(Hold),
    /// [`Store::clear_holds`]: player, now.
    ClearHolds(String, u64),
    /// [`Store::set_manual_season`]: group, count.
    ManualSeason(String, u32),
    /// [`Store::put_duel_stats`].
    DuelStats(DuelStats),
    /// [`Store::apply_batch`]: these writes together, in one transaction
    /// (one commit to disk), such as a match and its players' ratings.
    Batch(Vec<Write>),
}

impl Write {
    /// Whether a store can keep it: finite ratings, times and ids in range.
    pub fn check(&self) -> Result<()> {
        match self {
            Self::Rating(r) => check_player_rating(r),
            Self::Match(m) => check_match(m),
            Self::Hold(h) => check_hold(h),
            Self::ClearHolds(_, now) => to_i64(*now).map(drop),
            Self::ManualSeason(..) | Self::DuelStats(_) => Ok(()),
            Self::Batch(ws) => ws.iter().try_for_each(Write::check),
        }
    }

    /// Applies it to `s`.
    pub fn apply(&self, s: &mut dyn Store) -> Result<()> {
        match self {
            Self::Rating(r) => s.put_rating(r),
            Self::Match(m) => s.save_match(m),
            Self::Hold(h) => s.put_hold(h),
            Self::ClearHolds(p, now) => s.clear_holds(p, *now),
            Self::ManualSeason(g, n) => s.set_manual_season(g, *n),
            Self::DuelStats(d) => s.put_duel_stats(d),
            Self::Batch(ws) => s.apply_batch(ws),
        }
    }

    /// What it is, for the log.
    pub fn what(&self) -> String {
        match self {
            Self::Rating(r) => format!("the rating of {} in {}", r.player, r.group),
            Self::Match(m) => format!("match {}", m.id),
            Self::Hold(h) => format!("a hold on {}", h.player),
            Self::ClearHolds(p, _) => format!("clearing the holds on {p}"),
            Self::ManualSeason(g, _) => format!("the season of {g}"),
            Self::DuelStats(d) => format!("the duel stats of {}", d.player),
            Self::Batch(ws) => match ws.first() {
                Some(w) if ws.len() > 1 => format!("{} and {} more", w.what(), ws.len() - 1),
                Some(w) => w.what(),
                None => "an empty batch".into(),
            },
        }
    }
}

/// A write the [`Writer`] didn't take, handed back so the caller can keep
/// it.
#[derive(Debug, PartialEq)]
pub enum Refused {
    /// No store can keep it (the error says why); queueing it would only
    /// fail.
    Invalid(Box<Write>, StoreError),
    /// The queue is full: the store has fallen [`Limits::capacity`] writes
    /// behind. Keep the write and hand it over again later.
    Full(Box<Write>),
}

/// Why [`Writer::read`] has no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// The queue stayed full for the whole timeout.
    Full,
    /// No answer within the time given: the store is behind or stuck. The
    /// read still runs in its turn; its answer is thrown away.
    Timeout,
}

/// A failed write, as reported.
#[derive(Debug)]
pub struct Failure<'a> {
    /// The write ([`Write::what`]).
    pub what: &'a str,
    /// The error.
    pub error: &'a StoreError,
    /// The attempt that failed, 1 for the first.
    pub attempt: u32,
    /// Whether the write is given up: the error can't pass, or the writer
    /// was shutting down and ran out of time. Otherwise it is retried.
    pub dropped: bool,
}

/// How the writer reports a failed write (the server logs it).
pub type Report = Box<dyn Fn(&Failure<'_>) + Send>;

/// The writer's bounds.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Writes and reads that may wait in the queue.
    pub capacity: usize,
    /// The first wait before retrying; it doubles to `max_backoff`.
    pub backoff: Duration,
    /// The longest wait between retries.
    pub max_backoff: Duration,
    /// How long dropping the writer waits for the queue to be stored.
    pub shutdown: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            capacity: 10_000,
            backoff: Duration::from_millis(50),
            max_backoff: Duration::from_secs(5),
            shutdown: Duration::from_secs(10),
        }
    }
}

type ReadFn = Box<dyn FnOnce(&mut dyn Store) + Send>;

enum Job {
    Write(Write),
    Read(ReadFn),
}

/// Runs a [`Store`] on a thread of its own.
///
/// - Writes are checked ([`Write::check`]), queued and applied in order.
/// - A write that fails with an error that can pass is reported and retried
///   (waiting [`Limits::backoff`], doubling to [`Limits::max_backoff`])
///   until it is stored; the writes after it wait their turn. One the store
///   refuses for good is reported as dropped, and the next goes on.
/// - The queue holds [`Limits::capacity`] jobs; when it is full,
///   [`Writer::write`] hands the write back ([`Refused::Full`]) rather than
///   block the game loop or drop it.
/// - Dropping the writer stores what is queued, waiting at most
///   [`Limits::shutdown`]; if the store is still failing then, each write
///   left is reported as dropped and the drop returns.
pub struct Writer {
    tx: Option<mpsc::SyncSender<Job>>,
    done: mpsc::Receiver<()>,
    give_up: Arc<AtomicBool>,
    shutdown: Duration,
    thread: Option<JoinHandle<()>>,
}

impl Writer {
    /// Starts the thread, with the default [`Limits`].
    pub fn spawn(store: Box<dyn Store>, report: Report) -> Self {
        Self::spawn_with(store, report, Limits::default())
    }

    /// Starts the thread.
    pub fn spawn_with(mut store: Box<dyn Store>, report: Report, limits: Limits) -> Self {
        let (tx, rx) = mpsc::sync_channel::<Job>(limits.capacity.max(1));
        let (done_tx, done) = mpsc::channel();
        let give_up = Arc::new(AtomicBool::new(false));
        let stop = give_up.clone();
        let thread = std::thread::Builder::new()
            .name("matchmaking-store".into())
            .spawn(move || {
                for job in rx {
                    match job {
                        Job::Read(f) => f(store.as_mut()),
                        Job::Write(w) => store_one(store.as_mut(), &w, &report, &limits, &stop),
                    }
                }
                let _ = done_tx.send(());
            })
            .expect("the matchmaking store thread starts");
        Self {
            tx: Some(tx),
            done,
            give_up,
            shutdown: limits.shutdown,
            thread: Some(thread),
        }
    }

    /// Queues a write; returns at once. A write no store can keep, or one
    /// that finds the queue full, is handed back.
    pub fn write(&self, w: Write) -> std::result::Result<(), Refused> {
        if let Err(e) = w.check() {
            return Err(Refused::Invalid(Box::new(w), e));
        }
        let tx = self.tx.as_ref().expect("the writer is running");
        match tx.try_send(Job::Write(w)) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(Job::Write(w))) => Err(Refused::Full(Box::new(w))),
            Err(_) => unreachable!("the thread runs until the writer is dropped"),
        }
    }

    /// Runs `f` on the store once every write queued before it is stored,
    /// and waits up to `timeout`, for room in the queue and then for its
    /// answer. For start-up and staff
    /// commands, not for every tick.
    pub fn read<T: Send + 'static>(
        &self,
        timeout: Duration,
        f: impl FnOnce(&mut dyn Store) -> T + Send + 'static,
    ) -> std::result::Result<T, ReadError> {
        let (tx, rx) = mpsc::channel();
        let job = Job::Read(Box::new(move |s| {
            let _ = tx.send(f(s));
        }));
        let queue = self.tx.as_ref().expect("the writer is running");
        // a full queue empties as the writer works: wait for room within
        // the timeout too
        let deadline = Instant::now() + timeout;
        let mut job = job;
        loop {
            match queue.try_send(job) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(back)) if Instant::now() < deadline => {
                    job = back;
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => return Err(ReadError::Full),
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        rx.recv_timeout(left).map_err(|_| ReadError::Timeout)
    }

    /// Waits up to `timeout` until every write queued so far is stored.
    pub fn flush(&self, timeout: Duration) -> std::result::Result<(), ReadError> {
        self.read(timeout, |_| ())
    }
}

/// Applies one write, retrying while the error can pass, unless the writer
/// is told to give up.
fn store_one(
    store: &mut dyn Store,
    w: &Write,
    report: &Report,
    limits: &Limits,
    stop: &AtomicBool,
) {
    let what = w.what();
    let mut wait = limits.backoff;
    let mut attempt = 1;
    loop {
        if stop.load(Ordering::Relaxed) {
            let error = StoreError::permanent("the writer shut down before it was stored");
            report(&Failure {
                what: &what,
                error: &error,
                attempt,
                dropped: true,
            });
            return;
        }
        let Err(error) = w.apply(store) else {
            return;
        };
        let dropped = !error.transient;
        report(&Failure {
            what: &what,
            error: &error,
            attempt,
            dropped,
        });
        if dropped {
            return;
        }
        // sleep in slices, so a shutdown isn't kept waiting
        let until = Instant::now() + wait;
        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
            std::thread::sleep((until - Instant::now()).min(Duration::from_millis(10)));
        }
        wait = (wait * 2).min(limits.max_backoff);
        attempt += 1;
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.tx.take();
        match self.done.recv_timeout(self.shutdown) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                if let Some(t) = self.thread.take() {
                    let _ = t.join();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // the thread reports each write left as dropped and ends;
                // it isn't waited for, since a store call may itself hang
                self.give_up.store(true, Ordering::Relaxed);
            }
        }
    }
}
