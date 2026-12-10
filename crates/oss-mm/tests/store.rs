//! The stores: the SQLite and in-memory versions keep the same records the
//! same way; the SQLite file is created, migrated and versioned; and the
//! writer thread stores everything handed to it, in order, retrying (and
//! reporting) a write that fails rather than dropping it.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_mm::rating::Rating;
use oss_mm::store::{
    Hold, MatchPlayer, MatchRecord, MemoryStore, PlayerRating, SCHEMA_VERSION, SqliteStore, Store,
    Write, Writer,
};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);

fn temp_dir() -> TempDir {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let d = std::env::temp_dir().join(format!("oss-mm-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir_all(&d).expect("temp dir");
    TempDir(d)
}

fn rating(player: &str, season: &str, mu: f64, games: u32) -> PlayerRating {
    PlayerRating {
        player: player.into(),
        group: "2v2".into(),
        season: season.into(),
        rating: Rating { mu, sigma: 4.0 },
        games,
        last_played: 1_000 + u64::from(games),
    }
}

fn a_match(id: u64) -> MatchRecord {
    let p = |name: &str, team: u8, seconds: u32| MatchPlayer {
        player: name.into(),
        team,
        seconds,
        before: Rating {
            mu: 25.0,
            sigma: 8.0,
        },
        after: Rating {
            mu: if team == 0 { 27.0 } else { 23.0 },
            sigma: 7.5,
        },
    };
    MatchRecord {
        id,
        queue: "2v2".into(),
        kind: "2v2".into(),
        start: 5_000,
        end: 5_600,
        winner: Some(0),
        reason: "win".into(),
        players: vec![
            p("kestrel", 1, 600),
            p("ace", 0, 600),
            p("moth", 1, 200),
            p("wren", 0, 600),
        ],
    }
}

/// The same checks for every store.
fn keeps_records(s: &mut dyn Store) {
    // ratings: none, then the latest season written
    assert_eq!(s.rating("ace", "2v2").expect("read"), None);
    s.put_rating(&rating("ace", "s0", 27.0, 3)).expect("write");
    s.put_rating(&rating("ace", "s0", 28.0, 4)).expect("write");
    assert_eq!(
        s.rating("ace", "2v2").expect("read"),
        Some(rating("ace", "s0", 28.0, 4))
    );
    s.put_rating(&rating("ace", "s1", 28.0, 0)).expect("write");
    assert_eq!(
        s.rating("ace", "2v2").expect("read").expect("row").season,
        "s1"
    );
    assert_eq!(s.rating("ace", "3v3").expect("read"), None, "per group");
    assert_eq!(s.rating("moth", "2v2").expect("read"), None, "per player");

    // the manual season count
    assert_eq!(s.manual_season("2v2").expect("read"), 0);
    s.set_manual_season("2v2", 2).expect("write");
    assert_eq!(s.manual_season("2v2").expect("read"), 2);
    assert_eq!(s.manual_season("3v3").expect("read"), 0);

    // matches: ids, saving, replacing
    assert_eq!(s.next_match_id().expect("read"), 1);
    s.save_match(&a_match(7)).expect("write");
    assert_eq!(s.next_match_id().expect("read"), 8);
    let got = s.get_match(7).expect("read").expect("saved");
    let names: Vec<&str> = got.players.iter().map(|p| p.player.as_str()).collect();
    assert_eq!(
        names,
        ["ace", "wren", "kestrel", "moth"],
        "by team, then name"
    );
    let mut sorted = a_match(7);
    sorted.players = got.players.clone();
    assert_eq!(got, sorted);
    let mut again = a_match(7);
    again.winner = None;
    again.reason = "time".into();
    again.players.truncate(2);
    s.save_match(&again).expect("write");
    let got = s.get_match(7).expect("read").expect("saved");
    assert_eq!(
        (got.winner, got.reason.as_str(), got.players.len()),
        (None, "time", 2)
    );
    assert_eq!(s.get_match(8).expect("read"), None);

    // holds: kept on record, cleared early by staff
    let hold = |at: u64, until: u64, reason: &str| Hold {
        player: "moth".into(),
        at,
        until,
        reason: reason.into(),
    };
    s.put_hold(&hold(100, 400, "left")).expect("write");
    s.put_hold(&hold(1_000, 1_900, "left")).expect("write");
    s.put_hold(&hold(2_000, 2_180, "not_ready")).expect("write");
    assert_eq!(s.holds_since("moth", 0).expect("read").len(), 3);
    assert_eq!(
        s.holds_since("moth", 1_000).expect("read"),
        [hold(1_000, 1_900, "left"), hold(2_000, 2_180, "not_ready")]
    );
    assert!(s.holds_since("ace", 0).expect("read").is_empty());
    s.clear_holds("moth", 1_500).expect("write");
    let after = s.holds_since("moth", 0).expect("read");
    let untils: Vec<u64> = after.iter().map(|h| h.until).collect();
    assert_eq!(
        untils,
        [400, 1_500, 1_500],
        "running holds end now; old ones stay as they were"
    );
}

#[test]
fn the_memory_store_keeps_records() {
    keeps_records(&mut MemoryStore::new());
}

#[test]
fn the_sqlite_store_keeps_records() {
    keeps_records(&mut SqliteStore::open_in_memory().expect("open"));
}

#[test]
fn the_sqlite_file_is_created_versioned_and_kept() {
    let dir = temp_dir();
    let path = dir.0.join("data/matchmaking.db");
    {
        let mut s = SqliteStore::open(&path).expect("create");
        assert_eq!(s.schema_version().expect("version"), SCHEMA_VERSION);
        s.put_rating(&rating("ace", "s0", 27.0, 3)).expect("write");
        s.save_match(&a_match(3)).expect("write");
    }
    let mut s = SqliteStore::open(&path).expect("reopen");
    assert_eq!(
        s.rating("ace", "2v2").expect("read"),
        Some(rating("ace", "s0", 27.0, 3))
    );
    assert_eq!(s.next_match_id().expect("read"), 4);
    // the latest season is still the last written after reopening
    s.put_rating(&rating("ace", "s1", 27.0, 0)).expect("write");
    s.put_rating(&rating("ace", "s0", 29.0, 4)).expect("write");
    drop(s);
    let mut s = SqliteStore::open(&path).expect("reopen");
    assert_eq!(
        s.rating("ace", "2v2").expect("read").expect("row").season,
        "s0"
    );
    let tables: Vec<String> = {
        let db = rusqlite::Connection::open(&path).expect("open");
        let mut st = db
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .expect("prepare");
        st.query_map([], |r| r.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    };
    assert_eq!(
        tables,
        ["hold", "match", "match_player", "rating", "season"]
    );
}

#[test]
fn an_empty_file_is_migrated_and_a_newer_one_refused() {
    let dir = temp_dir();
    let path = dir.0.join("old.db");
    {
        // a file from before the schema: version 0, no tables
        let db = rusqlite::Connection::open(&path).expect("open");
        db.execute_batch("CREATE TABLE unrelated (x INTEGER);")
            .expect("create");
    }
    let s = SqliteStore::open(&path).expect("migrate");
    assert_eq!(s.schema_version().expect("version"), SCHEMA_VERSION);
    drop(s);
    {
        let db = rusqlite::Connection::open(&path).expect("open");
        db.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .expect("bump");
    }
    let err = SqliteStore::open(&path).err().expect("refused");
    assert!(err.0.contains("newer than this server's"), "{err}");
}

type Reports = Arc<Mutex<Vec<(String, u32)>>>;

fn writer(store: Box<dyn Store>) -> (Writer, Reports) {
    let reports: Reports = Arc::default();
    let r = reports.clone();
    let w = Writer::spawn(
        store,
        Box::new(move |what, _, attempt| r.lock().expect("lock").push((what.to_owned(), attempt))),
    );
    (w, reports)
}

#[test]
fn the_writer_stores_writes_in_order() {
    let (w, reports) = writer(Box::new(MemoryStore::new()));
    for games in 0..50 {
        w.write(Write::Rating(rating(
            "ace",
            "s0",
            25.0 + f64::from(games),
            games,
        )));
    }
    w.write(Write::Match(a_match(1)));
    w.write(Write::ManualSeason("2v2".into(), 1));
    let (r, m, season) = w.read(|s| {
        (
            s.rating("ace", "2v2").expect("read"),
            s.get_match(1).expect("read"),
            s.manual_season("2v2").expect("read"),
        )
    });
    assert_eq!(r.expect("row").games, 49, "the last write wins");
    assert!(m.is_some());
    assert_eq!(season, 1);
    assert!(reports.lock().expect("lock").is_empty());
}

#[test]
fn a_failed_write_is_reported_and_retried_never_dropped() {
    let mut store = MemoryStore::new();
    store.fail_next(3);
    let (w, reports) = writer(Box::new(store));
    w.write(Write::Match(a_match(9)));
    w.write(Write::Hold(Hold {
        player: "moth".into(),
        at: 10,
        until: 190,
        reason: "not_ready".into(),
    }));
    w.flush();
    let got = reports.lock().expect("lock").clone();
    assert_eq!(
        got,
        [
            ("match 9".to_string(), 1),
            ("match 9".to_string(), 2),
            ("match 9".to_string(), 3)
        ]
    );
    let (m, holds) = w.read(|s| {
        (
            s.get_match(9).expect("read"),
            s.holds_since("moth", 0).expect("read"),
        )
    });
    assert!(m.is_some(), "stored on the fourth try");
    assert_eq!(holds.len(), 1, "and the write after it, in its turn");
}

#[test]
fn dropping_the_writer_stores_what_is_queued() {
    let dir = temp_dir();
    let path = dir.0.join("matchmaking.db");
    {
        let (w, _) = writer(Box::new(SqliteStore::open(&path).expect("open")));
        for id in 1..=20 {
            w.write(Write::Match(a_match(id)));
        }
        w.write(Write::ClearHolds("moth".into(), 50));
    }
    let mut s = SqliteStore::open(&path).expect("reopen");
    assert_eq!(s.next_match_id().expect("read"), 21);
}
