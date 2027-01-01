//! The stores: the SQLite and in-memory versions keep the same records the
//! same way; the SQLite file is created, migrated and versioned; and the
//! writer thread stores everything handed to it, in order, retrying (and
//! reporting) a write that fails rather than dropping it.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_mm::rating::Rating;
use oss_mm::store::{
    DuelStats, Hold, Limits, MatchPlayer, MatchRecord, MemoryStore, PlayerRating, ReadError,
    Refused, SCHEMA_VERSION, Snapshot, SqliteStore, Store, StoreError, Write, Writer,
};
use std::sync::mpsc;
use std::time::{Duration, Instant};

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
        name: player.to_ascii_uppercase(),
        wins: games / 2,
        losses: games - games / 2,
        draws: 0,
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

/// Batches are all or none, and the snapshot holds the latest of each.
fn batches_and_snapshots(s: &mut dyn Store) {
    let mut late = a_match(2);
    late.end = u64::MAX;
    let bad = [
        Write::Rating(rating("ace", "s0", 27.0, 3)),
        Write::Hold(Hold {
            player: "ace".into(),
            at: 50,
            until: 230,
            reason: "not_ready".into(),
        }),
        Write::Match(late),
    ];
    assert!(s.apply_batch(&bad).is_err());
    assert_eq!(s.rating("ace", "2v2").expect("read"), None, "rolled back");
    assert!(
        s.holds_since("ace", 0).expect("read").is_empty(),
        "rolled back"
    );
    let good = [
        Write::Match(a_match(4)),
        Write::Rating(rating("ace", "s0", 27.0, 3)),
        Write::Rating(rating("ace", "s1", 28.0, 1)),
        Write::Rating(rating("moth", "s0", 22.0, 9)),
        Write::Batch(vec![Write::ManualSeason("2v2".into(), 1)]),
        Write::Hold(Hold {
            player: "moth".into(),
            at: 50,
            until: 230,
            reason: "left".into(),
        }),
    ];
    s.apply_batch(&good).expect("batch");
    assert!(s.get_match(4).expect("read").is_some());
    let snap = s.snapshot(40).expect("snapshot");
    assert_eq!(
        snap.ratings,
        [rating("ace", "s1", 28.0, 1), rating("moth", "s0", 22.0, 9)],
        "the latest season of each"
    );
    assert_eq!(snap.holds.len(), 1);
    assert!(s.snapshot(51).expect("snapshot").holds.is_empty());
    assert_eq!(snap.manual_seasons, [("2v2".to_string(), 1)]);
    assert_eq!(snap.next_match_id, 5);
}

#[test]
fn batches_are_all_or_none_in_memory() {
    batches_and_snapshots(&mut MemoryStore::new());
}

#[test]
fn batches_are_all_or_none_in_sqlite() {
    batches_and_snapshots(&mut SqliteStore::open_in_memory().expect("open"));
}

/// A file store commits to a write-ahead log: no rollback journal is made
/// and deleted beside the file for each commit (which, on Windows, fails
/// while another process still has the new journal open). A file written
/// in the old mode is moved to it when opened.
#[test]
fn a_file_store_writes_ahead_and_makes_no_journal_per_commit() {
    let dir = temp_dir();
    let path = dir.0.join("old.db");
    {
        let old = rusqlite::Connection::open(&path).expect("open");
        let mode: String = old
            .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
            .expect("mode");
        assert_eq!(mode, "delete");
    }
    let mut s = SqliteStore::open(&path).expect("open");
    assert_eq!(s.journal_mode().expect("mode"), "wal");
    for i in 0..3 {
        s.apply_batch(&[Write::Rating(rating("ace", "s0", 25.0 + f64::from(i), i))])
            .expect("batch");
        assert!(
            !dir.0.join("old.db-journal").exists(),
            "no rollback journal after commit {i}"
        );
    }
    drop(s);
    let again = SqliteStore::open(&path).expect("open");
    assert_eq!(again.journal_mode().expect("mode"), "wal");
    assert_eq!(
        SqliteStore::open_in_memory()
            .expect("open")
            .journal_mode()
            .expect("mode"),
        "memory"
    );
}

#[test]
fn a_batch_whose_commit_fails_is_undone_and_leaves_no_transaction_open() {
    let dir = temp_dir();
    let path = dir.0.join("busy.db");
    let mut s = SqliteStore::open(&path).expect("open");
    s.set_busy_timeout(Duration::from_millis(50))
        .expect("timeout");
    // another connection holding the write lock keeps the batch from
    // writing (in WAL mode a reader alone wouldn't)
    let reader = rusqlite::Connection::open(&path).expect("open");
    reader.execute_batch("BEGIN IMMEDIATE;").expect("lock");
    let err = s
        .apply_batch(&[
            Write::Rating(rating("ace", "s0", 27.0, 3)),
            Write::Match(a_match(3)),
        ])
        .expect_err("the batch is busy");
    assert!(err.transient, "{err}");
    reader.execute_batch("COMMIT").expect("end");
    // the next batch commits on its own: it isn't nested in the failed one
    s.apply_batch(&[Write::Rating(rating("moth", "s0", 22.0, 1))])
        .expect("batch");
    let other = rusqlite::Connection::open(&path).expect("open");
    let players: Vec<String> = {
        let mut st = other
            .prepare("SELECT player FROM rating ORDER BY player")
            .expect("prepare");
        st.query_map([], |r| r.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    };
    assert_eq!(players, ["moth"], "the failed batch left nothing");
    let matches: i64 = other
        .query_row("SELECT COUNT(*) FROM match", [], |r| r.get(0))
        .expect("count");
    assert_eq!(matches, 0);
    // and the writer retries a busy batch until it commits
    let reader = rusqlite::Connection::open(&path).expect("open");
    reader.execute_batch("BEGIN IMMEDIATE;").expect("lock");
    let (w, reports) = writer(Box::new(s));
    w.write(Write::Batch(vec![Write::Match(a_match(4))]))
        .expect("queued");
    // hold the file until the writer has found it busy at least once
    let start = Instant::now();
    while reports.lock().expect("lock").is_empty() {
        assert!(start.elapsed() < WAIT, "the busy tries are reported");
        std::thread::sleep(Duration::from_millis(5));
    }
    reader.execute_batch("COMMIT").expect("end");
    w.flush(WAIT).expect("flushed");
    assert!(
        reports.lock().expect("lock").iter().all(|r| !r.2),
        "retried, not dropped"
    );
    let n: i64 = other
        .query_row("SELECT COUNT(*) FROM match", [], |r| r.get(0))
        .expect("count");
    assert_eq!(n, 1);
}

#[test]
fn a_batch_is_retried_whole() {
    // the batch's second write fails, then the first write of its retry
    let mut store = MemoryStore::new();
    store.fail_after(1, 2, true);
    let (w, reports) = writer(Box::new(store));
    w.write(Write::Batch(vec![
        Write::Match(a_match(6)),
        Write::Rating(rating("ace", "s0", 26.0, 1)),
    ]))
    .expect("queued");
    let (m, r) = w
        .read(WAIT, |s| {
            (
                s.get_match(6).expect("read").is_some(),
                s.rating("ace", "2v2").expect("read").is_some(),
            )
        })
        .expect("answer");
    assert!(m && r, "stored whole on the third try");
    let what = "match 6 and 1 more".to_string();
    assert_eq!(
        *reports.lock().expect("lock"),
        [(what.clone(), 1, false), (what, 2, false)]
    );
}

#[test]
fn a_batch_a_store_cant_keep_is_handed_back() {
    let (w, _) = writer(Box::new(MemoryStore::new()));
    let mut late = a_match(1);
    late.end = u64::MAX;
    let batch = Write::Batch(vec![
        Write::Rating(rating("ace", "s0", 26.0, 1)),
        Write::Match(late),
    ]);
    assert!(matches!(w.write(batch), Err(Refused::Invalid(..))));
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
        [
            "duel_stats",
            "hold",
            "match",
            "match_player",
            "rating",
            "season"
        ]
    );
}

#[test]
fn an_empty_file_is_migrated_and_a_newer_or_negative_one_refused() {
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
    let set = |v: i64| {
        let db = rusqlite::Connection::open(&path).expect("open");
        db.pragma_update(None, "user_version", v).expect("set");
    };
    set(SCHEMA_VERSION + 1);
    let err = SqliteStore::open(&path).err().expect("refused");
    assert!(err.message.contains("newer than this server's"), "{err}");
    assert!(!err.transient);
    set(-1);
    let err = SqliteStore::open(&path).err().expect("refused");
    assert!(err.message.contains("no server writes"), "{err}");
}

#[test]
fn values_a_store_cant_keep_are_refused_for_good() {
    let mut nan = rating("ace", "s0", f64::NAN, 1);
    let mut far = rating("ace", "s0", 25.0, 1);
    far.last_played = u64::MAX;
    let mut late = a_match(1);
    late.end = u64::MAX;
    for s in [
        &mut SqliteStore::open_in_memory().expect("open") as &mut dyn Store,
        &mut MemoryStore::new(),
    ] {
        for r in [&nan, &far] {
            let err = s.put_rating(r).expect_err("refused");
            assert!(!err.transient, "{err}");
        }
        assert!(!s.save_match(&late).expect_err("refused").transient);
        assert_eq!(s.rating("ace", "2v2").expect("read"), None);
    }
    nan.rating.sigma = 0.0;
    assert!(Write::Rating(nan).check().is_err());
}

/// What the writer reported: (write, attempt, dropped).
type Reports = Arc<Mutex<Vec<(String, u32, bool)>>>;

fn quick() -> Limits {
    Limits {
        backoff: Duration::from_millis(5),
        max_backoff: Duration::from_millis(20),
        shutdown: Duration::from_secs(2),
        ..Limits::default()
    }
}

fn writer_with(store: Box<dyn Store>, limits: Limits) -> (Writer, Reports) {
    let reports: Reports = Arc::default();
    let r = reports.clone();
    let w = Writer::spawn_with(
        store,
        Box::new(move |f| {
            r.lock()
                .expect("lock")
                .push((f.what.to_owned(), f.attempt, f.dropped))
        }),
        limits,
    );
    (w, reports)
}

fn writer(store: Box<dyn Store>) -> (Writer, Reports) {
    writer_with(store, quick())
}

const WAIT: Duration = Duration::from_secs(10);

fn hold(player: &str) -> Hold {
    Hold {
        player: player.into(),
        at: 10,
        until: 190,
        reason: "not_ready".into(),
    }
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
        )))
        .expect("queued");
    }
    w.write(Write::Match(a_match(1))).expect("queued");
    w.write(Write::ManualSeason("2v2".into(), 1))
        .expect("queued");
    let (r, m, season) = w
        .read(WAIT, |s| {
            (
                s.rating("ace", "2v2").expect("read"),
                s.get_match(1).expect("read"),
                s.manual_season("2v2").expect("read"),
            )
        })
        .expect("answer");
    assert_eq!(r.expect("row").games, 49, "the last write wins");
    assert!(m.is_some());
    assert_eq!(season, 1);
    assert!(reports.lock().expect("lock").is_empty());
}

#[test]
fn a_write_that_fails_for_a_while_is_reported_and_retried() {
    let mut store = MemoryStore::new();
    store.fail_next(3, true);
    let (w, reports) = writer(Box::new(store));
    w.write(Write::Match(a_match(9))).expect("queued");
    w.write(Write::Hold(hold("moth"))).expect("queued");
    w.flush(WAIT).expect("flushed");
    let got = reports.lock().expect("lock").clone();
    let m = "match 9".to_string();
    assert_eq!(
        got,
        [(m.clone(), 1, false), (m.clone(), 2, false), (m, 3, false)]
    );
    let (m, holds) = w
        .read(WAIT, |s| {
            (
                s.get_match(9).expect("read"),
                s.holds_since("moth", 0).expect("read"),
            )
        })
        .expect("answer");
    assert!(m.is_some(), "stored on the fourth try");
    assert_eq!(holds.len(), 1, "and the write after it, in its turn");
}

#[test]
fn a_write_the_store_refuses_for_good_is_reported_dropped_and_the_rest_go_on() {
    let mut store = MemoryStore::new();
    store.fail_next(1, false);
    let (w, reports) = writer(Box::new(store));
    w.write(Write::Match(a_match(9))).expect("queued");
    w.write(Write::Hold(hold("moth"))).expect("queued");
    let (m, holds) = w
        .read(WAIT, |s| {
            (
                s.get_match(9).expect("read"),
                s.holds_since("moth", 0).expect("read"),
            )
        })
        .expect("answer");
    assert_eq!(
        *reports.lock().expect("lock"),
        [("match 9".to_string(), 1, true)]
    );
    assert!(m.is_none(), "tried once");
    assert_eq!(holds.len(), 1);
}

#[test]
fn a_write_no_store_can_keep_is_handed_back_not_queued() {
    let (w, reports) = writer(Box::new(MemoryStore::new()));
    let nan = Write::Rating(rating("ace", "s0", f64::NAN, 1));
    let Err(Refused::Invalid(back, err)) = w.write(nan.clone()) else {
        panic!("a NaN mean is refused");
    };
    // (NaN isn't equal to itself, so compare what it is)
    assert_eq!((back.what(), err.transient), (nan.what(), false));
    let mut late = a_match(1);
    late.start = u64::MAX;
    assert!(matches!(
        w.write(Write::Match(late)),
        Err(Refused::Invalid(..))
    ));
    assert!(matches!(
        w.write(Write::ClearHolds("moth".into(), u64::MAX)),
        Err(Refused::Invalid(..))
    ));
    // the writer isn't wedged: a good write after them is stored
    w.write(Write::Hold(hold("moth"))).expect("queued");
    let n = w
        .read(WAIT, |s| s.holds_since("moth", 0).expect("read").len())
        .expect("answer");
    assert_eq!(n, 1);
    assert!(reports.lock().expect("lock").is_empty());
}

/// A store whose holds each wait for a go-ahead, to hold the writer busy;
/// it says when it is waiting.
struct Gate {
    inner: MemoryStore,
    go: mpsc::Receiver<()>,
    waiting: mpsc::Sender<()>,
}

impl Store for Gate {
    fn rating(&mut self, p: &str, g: &str) -> oss_mm::store::Result<Option<PlayerRating>> {
        self.inner.rating(p, g)
    }
    fn put_rating(&mut self, r: &PlayerRating) -> oss_mm::store::Result<()> {
        self.inner.put_rating(r)
    }
    fn manual_season(&mut self, g: &str) -> oss_mm::store::Result<u32> {
        self.inner.manual_season(g)
    }
    fn set_manual_season(&mut self, g: &str, n: u32) -> oss_mm::store::Result<()> {
        self.inner.set_manual_season(g, n)
    }
    fn next_match_id(&mut self) -> oss_mm::store::Result<u64> {
        self.inner.next_match_id()
    }
    fn save_match(&mut self, m: &MatchRecord) -> oss_mm::store::Result<()> {
        self.inner.save_match(m)
    }
    fn get_match(&mut self, id: u64) -> oss_mm::store::Result<Option<MatchRecord>> {
        self.inner.get_match(id)
    }
    fn put_hold(&mut self, h: &Hold) -> oss_mm::store::Result<()> {
        let _ = self.waiting.send(());
        self.go
            .recv()
            .map_err(|_| StoreError::permanent("the gate is gone"))?;
        self.inner.put_hold(h)
    }
    fn holds_since(&mut self, p: &str, since: u64) -> oss_mm::store::Result<Vec<Hold>> {
        self.inner.holds_since(p, since)
    }
    fn clear_holds(&mut self, p: &str, now: u64) -> oss_mm::store::Result<()> {
        self.inner.clear_holds(p, now)
    }
    fn snapshot(&mut self, since: u64) -> oss_mm::store::Result<Snapshot> {
        self.inner.snapshot(since)
    }
    fn as_dyn(&mut self) -> &mut dyn Store {
        self
    }
}

#[test]
fn a_full_queue_hands_writes_back_and_reads_time_out() {
    let (go, rx) = mpsc::channel();
    let (waiting, at_gate) = mpsc::channel();
    let gate = Gate {
        inner: MemoryStore::new(),
        go: rx,
        waiting,
    };
    let limits = Limits {
        capacity: 2,
        ..quick()
    };
    let (w, _) = writer_with(Box::new(gate), limits);
    // the thread takes "a" and waits at the gate; "b" and "c" fill the
    // queue, and "d" is handed back whole
    w.write(Write::Hold(hold("a"))).expect("queued");
    at_gate.recv_timeout(WAIT).expect("at the gate");
    for p in ["b", "c"] {
        w.write(Write::Hold(hold(p))).expect("queued");
    }
    let Err(Refused::Full(back)) = w.write(Write::Hold(hold("d"))) else {
        panic!("the queue should be full");
    };
    assert_eq!(*back, Write::Hold(hold("d")), "handed back whole");
    // a read waits for room, within its timeout
    assert_eq!(
        w.read(Duration::from_millis(50), |_| ()),
        Err(ReadError::Full)
    );
    // let "a" through: the thread takes "b" and waits again, leaving room
    // for a read, which times out behind it
    go.send(()).expect("go");
    at_gate.recv_timeout(WAIT).expect("at the gate");
    let count = |s: &mut dyn Store| {
        ["a", "b", "c", "d"]
            .iter()
            .filter(|p| !s.holds_since(p, 0).expect("read").is_empty())
            .count()
    };
    assert_eq!(
        w.read(Duration::from_millis(100), count),
        Err(ReadError::Timeout)
    );
    // open the gate: everything taken is stored, in order
    // (the timed-out read keeps its place in the queue until it runs, so
    // wait for room)
    go.send(()).expect("go");
    go.send(()).expect("go");
    let start = Instant::now();
    let stored = loop {
        match w.read(WAIT, count) {
            Err(ReadError::Full) if start.elapsed() < WAIT => {
                std::thread::sleep(Duration::from_millis(5))
            }
            r => break r,
        }
    };
    assert_eq!(stored, Ok(3));
}

#[test]
fn dropping_the_writer_stores_what_is_queued() {
    let dir = temp_dir();
    let path = dir.0.join("matchmaking.db");
    let reports = {
        // time enough for a slow disk: this checks that the queue is
        // stored, not the shutdown limit
        let limits = Limits {
            shutdown: Duration::from_secs(120),
            ..quick()
        };
        let (w, reports) = writer_with(Box::new(SqliteStore::open(&path).expect("open")), limits);
        for id in 1..=20 {
            w.write(Write::Match(a_match(id))).expect("queued");
        }
        w.write(Write::ClearHolds("moth".into(), 50))
            .expect("queued");
        reports // the writer is dropped here, after storing the queue
    };
    let mut s = SqliteStore::open(&path).expect("reopen");
    assert_eq!(s.next_match_id().expect("read"), 21);
    assert!(reports.lock().expect("lock").is_empty());
}

#[test]
fn dropping_a_writer_whose_store_keeps_failing_gives_up_in_time() {
    let mut store = MemoryStore::new();
    store.fail_next(u32::MAX, true);
    let limits = Limits {
        shutdown: Duration::from_millis(200),
        ..quick()
    };
    let (w, reports) = writer_with(Box::new(store), limits);
    w.write(Write::Match(a_match(1))).expect("queued");
    w.write(Write::Match(a_match(2))).expect("queued");
    let start = Instant::now();
    drop(w);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    // the thread reports each write it gave up on
    let start = Instant::now();
    loop {
        let got = reports.lock().expect("lock").clone();
        let dropped: Vec<&str> = got
            .iter()
            .filter(|(_, _, d)| *d)
            .map(|(w, _, _)| w.as_str())
            .collect();
        if dropped == ["match 1", "match 2"] {
            assert!(
                got.iter()
                    .filter(|(_, _, d)| !d)
                    .all(|(w, _, _)| w == "match 1")
            );
            break;
        }
        assert!(start.elapsed() < WAIT, "{got:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn duel(player: &str, played: u32) -> DuelStats {
    DuelStats {
        player: player.into(),
        group: "duel-1v1".into(),
        played,
        wins: played - 1,
        losses: 1,
        draws: 0,
        kills: 3 * played,
        deaths: 2,
        best_rating: Some(612),
        streak: 2,
        best_streak: 4,
    }
}

fn keeps_duel_stats(s: &mut dyn Store) {
    assert_eq!(s.duel_stats("ace").expect("read"), None);
    s.put_duel_stats(&duel("ace", 5)).expect("write");
    s.put_duel_stats(&duel("ace", 6)).expect("write");
    let mut none = duel("bo", 1);
    none.best_rating = None;
    s.put_duel_stats(&none).expect("write");
    assert_eq!(s.duel_stats("ace").expect("read"), Some(duel("ace", 6)));
    let snap = s.snapshot(0).expect("snapshot");
    assert_eq!(snap.duel_stats, vec![duel("ace", 6), none]);
    // and in a batch, with a match
    s.apply_batch(&[Write::Match(a_match(9)), Write::DuelStats(duel("cy", 2))])
        .expect("batch");
    assert_eq!(s.duel_stats("cy").expect("read"), Some(duel("cy", 2)));
}

#[test]
fn both_stores_keep_duel_stats() {
    keeps_duel_stats(&mut MemoryStore::new());
    keeps_duel_stats(&mut SqliteStore::open_in_memory().expect("open"));
}

#[test]
fn a_version_1_file_gains_duel_stats_and_keeps_its_ratings() {
    let dir = temp_dir();
    let path = dir.0.join("v1.db");
    {
        let mut s = SqliteStore::open(&path).expect("create");
        s.put_rating(&rating("ace", "s0", 27.0, 3)).expect("write");
    }
    {
        // back to version 1, as a server before duel stats left it
        let db = rusqlite::Connection::open(&path).expect("open");
        db.execute_batch(
            "DROP TABLE duel_stats; ALTER TABLE rating DROP COLUMN name;
             ALTER TABLE rating DROP COLUMN wins; ALTER TABLE rating DROP COLUMN losses;
             ALTER TABLE rating DROP COLUMN draws; PRAGMA user_version = 1;",
        )
        .expect("downgrade");
    }
    let mut s = SqliteStore::open(&path).expect("migrate");
    assert_eq!(s.schema_version().expect("version"), SCHEMA_VERSION);
    // the rating is kept; its name and record (schema 3) start empty
    assert_eq!(
        s.rating("ace", "2v2").expect("read"),
        Some(PlayerRating {
            name: String::new(),
            wins: 0,
            losses: 0,
            draws: 0,
            ..rating("ace", "s0", 27.0, 3)
        })
    );
    s.put_duel_stats(&duel("ace", 3)).expect("write");
    assert_eq!(s.duel_stats("ace").expect("read"), Some(duel("ace", 3)));
}

#[test]
fn a_version_2_file_gains_a_record_and_a_name_and_keeps_its_ratings() {
    let dir = temp_dir();
    let path = dir.0.join("v2.db");
    {
        SqliteStore::open(&path).expect("create");
    }
    {
        // back to version 2, as a server before leaderboards left it, with
        // a rating it wrote
        let db = rusqlite::Connection::open(&path).expect("open");
        db.execute_batch(
            "ALTER TABLE rating DROP COLUMN name; ALTER TABLE rating DROP COLUMN wins;
             ALTER TABLE rating DROP COLUMN losses; ALTER TABLE rating DROP COLUMN draws;
             INSERT INTO rating (player, rating_group, season, mu, sigma, games, last_played, updated)
               VALUES ('ace', '2v2', 's0', 27.0, 4.0, 3, 1003, 1);
             PRAGMA user_version = 2;",
        )
        .expect("downgrade");
    }
    let mut s = SqliteStore::open(&path).expect("migrate");
    assert_eq!(s.schema_version().expect("version"), SCHEMA_VERSION);
    assert_eq!(SCHEMA_VERSION, 3);
    // no name and no record before this version: they count from here
    let old = PlayerRating {
        name: String::new(),
        wins: 0,
        losses: 0,
        draws: 0,
        ..rating("ace", "s0", 27.0, 3)
    };
    assert_eq!(s.rating("ace", "2v2").expect("read"), Some(old.clone()));
    assert_eq!(s.snapshot(0).expect("snapshot").ratings, vec![old]);
    let new = PlayerRating {
        draws: 1,
        ..rating("ace", "s0", 28.0, 4)
    };
    s.put_rating(&new).expect("write");
    assert_eq!(s.rating("ace", "2v2").expect("read"), Some(new.clone()));
    assert_eq!(s.snapshot(0).expect("snapshot").ratings, vec![new]);
}
