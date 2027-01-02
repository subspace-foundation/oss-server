//! The `matchmaking` module's rating matcher, stored ratings and holds:
//! picking and balancing teams, the estimated wait, ratings updated at the
//! end of a match and kept in the store, seasons, decay and substitutes'
//! weighting, the holds for not readying and leaving, and the staff
//! commands. A stub game mode stands in for a real one. Every name here is
//! invented.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_mm::rating::{Model, Rating};
use oss_mm::store::{
    Hold, MatchRecord, MemoryStore, PlayerRating, Result as StoreResult, Snapshot, Store,
    StoreError,
};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::matchmaking::board::{self, PAGE_LINES};
use oss_server::modules::matchmaking::holds::{self, LEAVE_SECS, NOT_READY_SECS, StoredHolds};
use oss_server::modules::matchmaking::lifecycle::{self, Phase};
use oss_server::modules::matchmaking::matcher::{
    self, MAX_PENDING, MIN_SHARE, QUEUE_STEPS, RECENT_WAITS, RatingMatcher, StoredRatings,
    TICK_STEPS, split, update,
};
use oss_server::modules::matchmaking::queue;
use oss_server::modules::matchmaking::{
    self as mm, EndReason, Events, HoldKind, Holds, MatchEnd, MatchId, MatchInfo, Matcher, Mode,
    Ratings, Waiting,
};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const GLOBAL: &str = "[Chat]\nMessageReliable = 1\n\
[Matchmaking]\nQueues = duel, 2v2\nArriveSeconds = 10\nReadySeconds = 10\n\
CountdownSeconds = 2\nReturnSeconds = 5\nSubPrioritySeconds = 0\nRatingGap = 5000\n\
[Queue.duel]\nTeams = 2\nTeamSize = 1\nArena = duel\nMode = stub\n\
[Queue.2v2]\nTeams = 2\nTeamSize = 2\nArena = twos\nMode = stub\nRatingGroup = teams\n";

const GROUPDEF: &str = "[default]\ncmd_go = 1\ncmd_next = 1\ncmd_cancel = 1\ncmd_group = 1\n\
cmd_ready = 1\ncmd_return = 1\ncmd_sub = 1\ncmd_requestsub = 1\ncmd_mm = 1\ncmd_duelstats = 1\n\
cmd_insmod = 1\ncmd_rmmod = 1\nmatchmaking_admin = 1\n";

/// Everyone as [`GROUPDEF`], but nobody is matchmaking staff.
const PLAIN_GROUPDEF: &str = "[default]\ncmd_go = 1\ncmd_next = 1\ncmd_ready = 1\ncmd_mm = 1\n";

/// 2026-12-01 00:00 UTC.
const DEC_1: u64 = 1_796_083_200;
/// 2027-01-01 00:00 UTC.
const JAN_1: u64 = 1_798_761_600;
const DAY: u64 = 86_400;
const WAIT: Duration = Duration::from_secs(10);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn temp_zone(global: &str, groupdef: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-mmm-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: [(&str, &str); 5] = [
        ("conf/global.conf", global),
        (
            "conf/passwd.conf",
            "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", groupdef),
        ("conf/staff.conf", ""),
        ("arenas/(default)/arena.conf", "[Misc]\nA = 1\n"),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

#[derive(Default)]
struct Seen {
    started: Vec<MatchInfo>,
    ends: Vec<MatchEnd>,
}

type Log = Arc<Mutex<Seen>>;

struct Stub(Log);

impl Mode for Stub {
    fn start(&self, _: &mut Zone, m: &MatchInfo) {
        self.0.lock().expect("log").started.push(m.clone());
    }
}

impl Events for Stub {
    fn match_ended(&self, _: &mut Zone, end: &MatchEnd) {
        self.0.lock().expect("log").ends.push(end.clone());
    }
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    log: Log,
    dir: TempDir,
}

fn build(dir: &TempDir) -> (Zone, Log) {
    let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
    modules.push("matchmaking");
    let mut zone = ServerBuilder::new(&dir.0)
        .modules(modules)
        .build_zone()
        .expect("zone");
    let log: Log = Arc::default();
    let stub = Arc::new(Stub(log.clone()));
    assert!(mm::register_mode(&mut zone, "stub", stub.clone()));
    // the Duel mode's match type, for the duel records
    assert!(mm::register_mode(&mut zone, "duel", stub.clone()));
    mm::add_events(&mut zone, stub);
    (zone, log)
}

impl H {
    fn new() -> Self {
        Self::with(GLOBAL)
    }

    fn with(global: &str) -> Self {
        Self::with_groups(global, GROUPDEF)
    }

    fn with_groups(global: &str, groupdef: &str) -> Self {
        // the store's thread reports a write that fails and is retried; a
        // read that waits long is then explained in the output
        let _ = tracing_subscriber::fmt()
            .with_env_filter("matchmaking=warn")
            .with_test_writer()
            .try_init();
        let dir = temp_zone(global, groupdef);
        let (zone, log) = build(&dir);
        let mut h = Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            log,
            dir,
        };
        h.clock(DEC_1);
        h
    }

    /// Stops the zone (storing what it had queued) and starts it again on
    /// the same files.
    fn restart(&mut self) {
        // as a new process would, start once the old store has everything
        matcher::with_store(&mut self.zone, WAIT, |_| ()).expect("flushed");
        let (zone, log) = build(&self.dir);
        // the old zone, and its store's writer, drop here
        self.zone = zone;
        self.log = log;
        self.lo = Loopback::default();
        self.t = 0;
    }

    fn clock(&mut self, unix: u64) {
        matcher::set_clock(&mut self.zone, unix);
    }

    fn tick(&mut self, n: u64) {
        for _ in 0..n {
            self.t += 1;
            self.zone.set_now(Ticks(self.t));
            oss_server::timers::run_due(&mut self.zone);
            self.lo.collect(&mut self.zone);
        }
    }

    fn seconds(&mut self, s: u64) {
        self.tick(s * 100);
    }

    fn send(&mut self, p: PlayerId, data: &[u8]) {
        self.zone.handle_packet(p, data);
        self.tick(2);
    }

    fn login(&mut self, name: &str) -> PlayerId {
        let p = core_mod::new_connection(&mut self.zone, ClientKind::Vie, None).expect("slot");
        let mut buf = Vec::new();
        Login {
            kind: c2s::kind::LOGIN,
            flags: 0,
            name: FixedStr::new(name.as_bytes()),
            password: FixedStr::new(b"x"),
            machine_id: 1,
            connect_type: 4,
            timezone_bias: 0,
            unknown1: 0,
            client_version: 134,
            field444: 444,
            bound_ip: 0,
            permission_id: 1,
            server_ip: 0,
            bound_port: 0,
            redirect_id: 0,
            using_proxy: 0,
            unused: 0,
            cont_id: None,
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(10);
        p
    }

    fn join(&mut self, name: &str, arena: &str) -> PlayerId {
        let p = self.login(name);
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -3,
            arena: FixedStr::new(arena.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        self.lo.take(p);
        p
    }

    fn say(&mut self, p: PlayerId, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
    }

    fn heard(&mut self, p: PlayerId) -> Vec<String> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
            .filter_map(|(d, _)| S2CChat::decode(&d).ok())
            .map(|c| String::from_utf8_lossy(&c.0.text).into_owned())
            .collect()
    }

    fn heard_has(&mut self, p: PlayerId, what: &str) {
        self.heard_all(p, &[what]);
    }

    /// Every one of `whats` is in some line `p` was sent since the last call.
    fn heard_all(&mut self, p: PlayerId, whats: &[&str]) {
        let lines = self.heard(p);
        for what in whats {
            assert!(
                lines.iter().any(|l| l.contains(what)),
                "{what:?} not in {lines:?}"
            );
        }
    }

    /// Everyone in `players` searches `queue`; a match is made and played.
    fn play(&mut self, players: &[PlayerId], queue: &str) -> (MatchId, MatchInfo) {
        let before = lifecycle::matches(&mut self.zone);
        for &p in players {
            self.say(p, &format!("?next {queue}"));
        }
        self.seconds(1);
        let id = *lifecycle::matches(&mut self.zone)
            .iter()
            .find(|m| !before.contains(m))
            .expect("a new match");
        for &p in players {
            self.say(p, "?ready");
        }
        self.seconds(3);
        assert_eq!(
            lifecycle::view(&mut self.zone, id).map(|v| v.phase),
            Some(Phase::Playing)
        );
        let info = self
            .log
            .lock()
            .expect("log")
            .started
            .iter()
            .find(|m| m.id == id)
            .cloned()
            .expect("started");
        for &p in players {
            self.heard(p);
        }
        (id, info)
    }

    /// A duel `winner` wins against `loser`.
    fn duel(&mut self, winner: PlayerId, loser: PlayerId) -> MatchEnd {
        self.duel_in("duel", winner, loser)
    }

    /// [`H::duel`] in `queue`.
    fn duel_in(&mut self, queue: &str, winner: PlayerId, loser: PlayerId) -> MatchEnd {
        let (id, info) = self.play(&[winner, loser], queue);
        let freq = info
            .teams
            .iter()
            .find(|t| t.players.contains(&winner))
            .expect("team")
            .freq;
        assert!(lifecycle::finish(
            &mut self.zone,
            id,
            Some(freq),
            EndReason::Decided
        ));
        self.tick(2);
        self.log
            .lock()
            .expect("log")
            .ends
            .iter()
            .find(|e| e.id == id)
            .cloned()
            .expect("ended")
    }

    fn rating(&mut self, name: &str, group: &str) -> Option<u16> {
        StoredRatings.rating(&mut self.zone, name, group)
    }

    fn stored(&mut self, name: &str, group: &str) -> Option<PlayerRating> {
        let (n, g) = (name.to_owned(), group.to_owned());
        matcher::with_store(&mut self.zone, WAIT, move |s| {
            s.rating(&n, &g).expect("read")
        })
        .expect("answer")
    }
}

fn r(mu: f64, sigma: f64) -> Rating {
    Rating { mu, sigma }
}

fn entry(n: usize, since: u64) -> Waiting {
    Waiting {
        players: (0..n).map(|_| PlayerId(0)).collect(),
        since: Ticks(since * 100),
    }
}

// ---- the matcher, alone -----------------------------------------------------

#[test]
fn the_longest_waiting_entries_are_taken() {
    let m = RatingMatcher::new(1000.0, 0.0);
    let waiting = [entry(1, 5), entry(1, 1), entry(1, 9), entry(1, 3)];
    let ratings = vec![vec![Some(500)]; 4];
    let pick = m
        .pick(Ticks(1000), "duel", 2, 1, &waiting, &ratings)
        .expect("a match");
    let mut got: Vec<usize> = pick.concat();
    got.sort_unstable();
    assert_eq!(got, [1, 3], "the two that waited longest");
    assert_eq!(
        m.pick(Ticks(1000), "duel", 2, 1, &waiting[..1], &ratings),
        None
    );
}

#[test]
fn teams_are_split_to_close_the_gap() {
    let m = RatingMatcher::new(1000.0, 0.0);
    let waiting: Vec<Waiting> = (0..4).map(|i| entry(1, i)).collect();
    let ratings = vec![
        vec![Some(900)],
        vec![Some(700)],
        vec![Some(600)],
        vec![Some(400)],
    ];
    let pick = m
        .pick(Ticks(1000), "2v2", 2, 2, &waiting, &ratings)
        .expect("a match");
    let mut teams: Vec<Vec<usize>> = pick
        .into_iter()
        .map(|mut t| {
            t.sort_unstable();
            t
        })
        .collect();
    teams.sort();
    assert_eq!(
        teams,
        [vec![0, 3], vec![1, 2]],
        "900 + 400 against 700 + 600"
    );
    // split alone: the gap between team averages
    let (_, gap) = split(&[(1, 900.0), (1, 700.0), (1, 600.0), (1, 400.0)], 2, 2).expect("split");
    assert_eq!(gap, 0.0);
    let (_, gap) = split(&[(1, 900.0), (1, 800.0), (1, 600.0), (1, 400.0)], 2, 2).expect("split");
    assert_eq!(gap, 50.0, "1300 / 2 against 1400 / 2");
    // three teams
    let es: Vec<(usize, f64)> = [100.0, 200.0, 300.0, 400.0, 500.0, 600.0]
        .iter()
        .map(|&x| (1, x))
        .collect();
    let (assign, gap) = split(&es, 3, 2).expect("split");
    assert_eq!(gap, 0.0, "{assign:?}");
}

/// The smallest gap over every split, by brute force.
fn best_gap(es: &[(usize, f64)], teams: usize, size: usize) -> Option<f64> {
    let mut best: Option<f64> = None;
    let n = es.len();
    let mut assign = vec![0usize; n];
    loop {
        let mut fill = vec![0usize; teams];
        let mut sums = vec![0.0; teams];
        for (k, &t) in assign.iter().enumerate() {
            fill[t] += es[k].0;
            sums[t] += es[k].1;
        }
        if fill.iter().all(|&f| f == size) {
            let hi = sums.iter().copied().fold(f64::MIN, f64::max);
            let lo = sums.iter().copied().fold(f64::MAX, f64::min);
            let gap = (hi - lo) / size as f64;
            best = Some(best.map_or(gap, |b: f64| b.min(gap)));
        }
        // next assignment
        let mut k = 0;
        while k < n {
            assign[k] += 1;
            if assign[k] < teams {
                break;
            }
            assign[k] = 0;
            k += 1;
        }
        if k == n {
            return best;
        }
    }
}

#[test]
fn the_split_is_the_best_there_is() {
    let mut seed: u64 = 0x5eed;
    let mut next = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        seed >> 33
    };
    for case in 0..300 {
        let (teams, size) = [(2, 3), (3, 2), (2, 4), (4, 2)][case % 4];
        // solos and pairs that add up to the teams
        let mut es = Vec::new();
        let mut left = teams * size;
        while left > 0 {
            let n = if left >= 2 && next() % 3 == 0 { 2 } else { 1 };
            es.push((n, (100 + next() % 1500) as f64 * n as f64));
            left -= n;
        }
        let want = best_gap(&es, teams, size);
        let got = split(&es, teams, size);
        match (want, got) {
            (None, None) => {}
            (Some(w), Some((assign, g))) => {
                assert!(
                    (g - w).abs() < 1e-9,
                    "{es:?} into {teams}x{size}: {g} vs best {w}"
                );
                let mut fill = vec![0; teams];
                for (k, &t) in assign.iter().enumerate() {
                    fill[t] += es[k].0;
                }
                assert!(fill.iter().all(|&f| f == size), "{assign:?}");
            }
            (w, g) => panic!("{es:?} into {teams}x{size}: {g:?} vs best {w:?}"),
        }
    }
}

#[test]
fn groups_stay_together() {
    let m = RatingMatcher::new(1000.0, 0.0);
    // a strong pair, and two weak solos: the pair can't be split
    let waiting = [entry(2, 0), entry(1, 1), entry(1, 2)];
    let ratings = vec![vec![Some(900), Some(900)], vec![Some(300)], vec![Some(300)]];
    let pick = m
        .pick(Ticks(1000), "2v2", 2, 2, &waiting, &ratings)
        .expect("a match");
    assert!(pick.contains(&vec![0]), "the pair on one team: {pick:?}");
    // an entry too big for a team is passed over
    let waiting = [entry(3, 0), entry(1, 1), entry(1, 2)];
    let ratings = vec![vec![Some(500); 3], vec![Some(500)], vec![Some(500)]];
    let pick = m
        .pick(Ticks(1000), "duel", 2, 1, &waiting, &ratings)
        .expect("a match");
    assert!(!pick.concat().contains(&0));
    // sizes that can't fill teams of 3 (2 + 2 + 2) wait for a solo
    let waiting = [entry(2, 0), entry(2, 1), entry(2, 2)];
    let ratings = vec![vec![Some(500); 2]; 3];
    assert_eq!(m.pick(Ticks(1000), "3v3", 2, 3, &waiting, &ratings), None);
    let mut more = waiting.to_vec();
    more.push(entry(1, 3));
    more.push(entry(1, 4));
    let ratings = vec![
        vec![Some(500); 2],
        vec![Some(500); 2],
        vec![Some(500); 2],
        vec![Some(500)],
        vec![Some(500)],
    ];
    let pick = m
        .pick(Ticks(1000), "3v3", 2, 3, &more, &ratings)
        .expect("a match");
    let mut got = pick.concat();
    got.sort_unstable();
    assert_eq!(
        got,
        [0, 1, 3, 4],
        "two pairs and two solos; the third pair waits"
    );
}

#[test]
fn the_allowed_gap_widens_with_the_oldest_wait() {
    let m = RatingMatcher::new(100.0, 2.0);
    let waiting = [entry(1, 0), entry(1, 30)];
    let ratings = vec![vec![Some(900)], vec![Some(600)]];
    // a 300-point gap: 100 + 2 per second needs 100 seconds of waiting
    assert_eq!(
        m.pick(Ticks(99 * 100), "duel", 2, 1, &waiting, &ratings),
        None
    );
    assert!(
        m.pick(Ticks(100 * 100), "duel", 2, 1, &waiting, &ratings)
            .is_some()
    );
    // a player with no rating to show counts as 500
    let ratings = vec![vec![None], vec![Some(600)]];
    assert!(m.pick(Ticks(0), "duel", 2, 1, &waiting, &ratings).is_some());
    let ratings = vec![vec![None], vec![Some(601)]];
    assert_eq!(m.pick(Ticks(0), "duel", 2, 1, &waiting, &ratings), None);
}

#[test]
fn the_estimate_is_a_moving_average_of_recent_waits() {
    let m = RatingMatcher::new(1000.0, 0.0);
    assert_eq!(
        m.estimate(Ticks(0), "duel", 2, 1, &[]),
        None,
        "none until a match"
    );
    let ratings = vec![vec![Some(500)]; 2];
    // waits of 10 and 20 seconds
    m.pick(
        Ticks(30 * 100),
        "duel",
        2,
        1,
        &[entry(1, 20), entry(1, 10)],
        &ratings,
    )
    .expect("a match");
    assert_eq!(m.estimate(Ticks(0), "duel", 2, 1, &[]), Some(15));
    assert_eq!(m.estimate(Ticks(0), "2v2", 2, 2, &[]), None, "per queue");
    // the last RECENT_WAITS waits only
    for _ in 0..RECENT_WAITS {
        m.pick(
            Ticks(100 * 100),
            "duel",
            2,
            1,
            &[entry(1, 100), entry(1, 100)],
            &ratings,
        )
        .expect("a match");
    }
    assert_eq!(m.estimate(Ticks(0), "duel", 2, 1, &[]), Some(0));
}

#[test]
fn the_search_spends_at_most_its_budget_a_tick_across_queues() {
    // four teams of four solos, spread so no split is even: each pick
    // searches until it runs out of steps
    let m = RatingMatcher::new(0.0, 0.0);
    let waiting: Vec<Waiting> = (0..16).map(|i| entry(1, i)).collect();
    let ratings: Vec<Vec<Option<u16>>> = (0..16u16).map(|i| vec![Some(137 + i * i * 13)]).collect();
    let now = Ticks(5000);
    let start = std::time::Instant::now();
    // the module's most: 8 queues, 8 picks each, in one tick
    for q in 0..8 {
        for _ in 0..8 {
            assert_eq!(
                m.pick(now, &format!("q{q}"), 4, 4, &waiting, &ratings),
                None
            );
        }
    }
    let used = m.steps_used(now);
    assert!(used > 0 && used <= TICK_STEPS, "{used}");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    // each queue spends at most its share, however often it is picked
    for _ in 0..64 {
        let _ = m.pick(now, "q0", 4, 4, &waiting, &ratings);
    }
    assert_eq!(m.steps_used(now), TICK_STEPS, "8 queues, 8 full shares");
    assert!(m.steps_used(Ticks(5001)) == 0, "a new tick, a new budget");
}

#[test]
fn a_queue_that_never_matches_leaves_the_others_their_share() {
    // one matcher, gap growth 0: the costly queue's spread-out ratings
    // never fit a gap of 0, and it is picked first every tick
    let m = RatingMatcher::new(0.0, 0.0);
    let costly: Vec<Waiting> = (0..16).map(|i| entry(1, i)).collect();
    let spread: Vec<Vec<Option<u16>>> = (0..16u16).map(|i| vec![Some(137 + i * i * 13)]).collect();
    // the other queue is costly too, but has an even split
    let other: Vec<Waiting> = (0..16).map(|i| entry(1, i)).collect();
    let even: Vec<Vec<Option<u16>>> = (0..16u16)
        .map(|i| vec![Some(400 + (i % 2) * 200)])
        .collect();
    let mut matched = None;
    for tick in 0..3 {
        let now = Ticks(9000 + tick);
        for _ in 0..8 {
            assert_eq!(m.pick(now, "costly", 4, 4, &costly, &spread), None);
        }
        assert!(m.steps_used(now) <= QUEUE_STEPS, "its share only");
        if let Some(teams) = m.pick(now, "other", 4, 4, &other, &even) {
            matched = Some((tick, teams));
            break;
        }
    }
    let (tick, teams) = matched.expect("the other queue matches");
    assert_eq!(tick, 0, "in the first tick");
    assert_eq!(teams.len(), 4);
}

/// Sixteen solo ratings whose one even split (gap 0) the search finds only
/// after several ticks' share of steps.
const DEEP: [u16; 16] = [
    752, 1926, 1875, 1829, 330, 953, 1927, 499, 1361, 1240, 1686, 1858, 1987, 1901, 1069, 1269,
];

fn solos(ratings: &[u16]) -> (Vec<Waiting>, Vec<Vec<Option<u16>>>) {
    let waiting = (0..ratings.len())
        .map(|i| Waiting {
            players: vec![PlayerId(i as u16 + 1)],
            since: Ticks(i as u64),
        })
        .collect();
    (waiting, ratings.iter().map(|&r| vec![Some(r)]).collect())
}

/// Each team's average rating, and the gap between the highest and lowest.
fn real_gap(teams: &[Vec<usize>], ratings: &[Vec<Option<u16>>], size: usize) -> f64 {
    let sums: Vec<f64> = teams
        .iter()
        .map(|t| t.iter().map(|&i| f64::from(ratings[i][0].unwrap())).sum())
        .collect();
    let hi = sums.iter().copied().fold(f64::MIN, f64::max);
    let lo = sums.iter().copied().fold(f64::MAX, f64::min);
    (hi - lo) / size as f64
}

#[test]
fn a_long_search_goes_on_across_ticks_until_it_finds_the_split() {
    // gap growth 0: only the even split will do, and it lies deeper than
    // one tick's share; searching afresh each tick would never reach it
    let m = RatingMatcher::new(0.0, 0.0);
    let (waiting, ratings) = solos(&DEEP);
    let mut matched = None;
    for tick in 0..50 {
        let now = Ticks(100_000 + tick);
        let got = m.pick(now, "2v8", 2, 8, &waiting, &ratings);
        assert!(
            m.steps_used(now) <= QUEUE_STEPS,
            "tick {tick}: its share only"
        );
        if let Some(teams) = got {
            matched = Some((tick, teams));
            break;
        }
    }
    let (tick, teams) = matched.expect("it matches");
    assert!(tick > 0, "more than one tick's share was needed");
    assert!(tick < 20, "within a bounded number of ticks: {tick}");
    assert!(teams.iter().all(|t| t.len() == 8));
    assert_eq!(real_gap(&teams, &ratings, 8), 0.0);
}

#[test]
fn a_paused_search_never_pairs_an_entry_that_has_left() {
    let m = RatingMatcher::new(0.0, 0.0);
    let (mut waiting, mut ratings) = solos(&DEEP);
    // the search pauses on these sixteen
    assert_eq!(
        m.pick(Ticks(200_000), "2v8", 2, 8, &waiting, &ratings),
        None
    );
    // one leaves, and a newcomer with the same rating takes the place
    let gone = waiting.remove(3).players[0];
    let r = ratings.remove(3);
    waiting.push(Waiting {
        players: vec![PlayerId(99)],
        since: Ticks(50),
    });
    ratings.push(r);
    let mut matched = None;
    for tick in 1..50 {
        if let Some(teams) = m.pick(Ticks(200_000 + tick), "2v8", 2, 8, &waiting, &ratings) {
            matched = Some(teams);
            break;
        }
    }
    let teams = matched.expect("it matches");
    let picked: Vec<PlayerId> = teams
        .iter()
        .flatten()
        .map(|&i| waiting[i].players[0])
        .collect();
    assert_eq!(picked.len(), 16);
    assert!(!picked.contains(&gone), "the player who left");
    assert!(picked.contains(&PlayerId(99)), "the newcomer");
    assert_eq!(
        real_gap(&teams, &ratings, 8),
        0.0,
        "split by today's ratings"
    );
}

#[test]
fn a_finished_search_costs_nothing_on_later_ticks() {
    // four solos with no even split: the search finishes in its first tick,
    // and later ticks only check the gap again as it widens
    let m = RatingMatcher::new(0.0, 10.0);
    let (waiting, ratings) = solos(&[1000, 1100, 1300, 1700]);
    let now = Ticks(0);
    assert_eq!(m.pick(now, "2v2", 2, 2, &waiting, &ratings), None);
    assert!(m.steps_used(now) > 0);
    let later = Ticks(500);
    assert_eq!(m.pick(later, "2v2", 2, 2, &waiting, &ratings), None);
    assert_eq!(m.steps_used(later), 0, "nothing left to search");
    // after 50 seconds the gap allowed is 500
    let teams = m
        .pick(Ticks(5_000), "2v2", 2, 2, &waiting, &ratings)
        .expect("a match");
    assert_eq!(real_gap(&teams, &ratings, 2), 150.0, "the best split");
}

// ---- substitutes' weighting -------------------------------------------------

#[test]
fn a_shared_slot_counts_once_and_each_change_is_scaled_by_time_played() {
    let model = Model::default();
    let p = model.rating();
    // a slot two equal players shared half and half, against one player
    let shared = update(
        &model,
        &[vec![(0.5, p), (0.5, p)], vec![(1.0, p)]],
        &[0.0, 1.0],
    )
    .expect("rated");
    let alone = update(&model, &[vec![(1.0, p)], vec![(1.0, p)]], &[0.0, 1.0]).expect("rated");
    let full = model.rate(&[vec![p], vec![p]], &[0.0, 1.0]).expect("rate");
    assert!(
        (alone[0][0].mu - full[0][0].mu).abs() < 1e-9,
        "a full share is Model::rate"
    );
    assert!((alone[0][0].sigma - full[0][0].sigma).abs() < 1e-9);
    // the slot counts as one player: the other side changes as in a 1v1
    assert!((shared[1][0].mu - alone[1][0].mu).abs() < 1e-9);
    assert!((shared[1][0].sigma - alone[1][0].sigma).abs() < 1e-9);
    // each sharer gets half the change
    let gained = alone[0][0].mu - p.mu;
    for s in &shared[0] {
        assert!((s.mu - p.mu - gained / 2.0).abs() < 1e-9, "{s:?}");
        assert!(s.sigma < p.sigma.hypot(model.tau) && s.sigma > alone[0][0].sigma);
    }
    // a player who barely played keeps their rating
    let brief = update(
        &model,
        &[
            vec![(1.0, p), (MIN_SHARE / 2.0, r(30.0, 3.0))],
            vec![(1.0, p), (1.0, p)],
        ],
        &[0.0, 1.0],
    )
    .expect("rated");
    assert_eq!(brief[0][1], r(30.0, 3.0));
    // a team where nobody played isn't rated
    assert_eq!(
        update(&model, &[vec![(0.0, p)], vec![(1.0, p)]], &[0.0, 1.0]),
        None
    );
}

// ---- ratings in the zone ----------------------------------------------------

#[test]
fn ratings_are_updated_at_the_end_and_saved_in_one_batch() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    let end = h.duel(a, b);
    assert_eq!(end.changes.len(), 2);
    assert!(
        end.changes.iter().all(|(_, _, c)| *c == 0),
        "placement shows no change"
    );
    let ace = h.stored("ace-pilot", "duel").expect("saved");
    let bolt = h.stored("bolt-pilot", "duel").expect("saved");
    assert!(ace.rating.mu > 25.0 && bolt.rating.mu < 25.0);
    assert_eq!((ace.games, ace.season.as_str()), (1, "s0"));
    let m: Option<MatchRecord> =
        matcher::with_store(&mut h.zone, WAIT, |s| s.get_match(1).expect("read")).expect("answer");
    let m = m.expect("the match is saved");
    assert_eq!(
        (m.queue.as_str(), m.kind.as_str(), m.reason.as_str()),
        ("duel", "1v1", "decided")
    );
    assert_eq!(m.players.len(), 2);
    let won = m
        .players
        .iter()
        .find(|p| p.player == "ace-pilot")
        .expect("ace");
    assert_eq!(Some(won.team), m.winner);
    assert_eq!(won.after, ace.rating);
}

#[test]
fn placement_shows_no_rating_for_five_matches_then_the_change() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    for n in 0..5 {
        assert_eq!(h.rating("ace-pilot", "duel"), None, "after {n} matches");
        h.duel(a, b);
    }
    let ace = h.rating("ace-pilot", "duel").expect("shown after 5");
    let bolt = h.rating("bolt-pilot", "duel").expect("shown after 5");
    assert!(ace > bolt && bolt >= 100);
    let end = h.duel(a, b);
    let change = |name: &str| {
        end.changes
            .iter()
            .find(|c| c.0 == name)
            .map(|c| c.2)
            .expect("change")
    };
    assert_eq!(
        i32::from(change("ace-pilot")),
        i32::from(h.rating("ace-pilot", "duel").expect("r")) - i32::from(ace)
    );
    assert!(change("bolt-pilot") < 0);
    h.say(a, "?mm rating ace-pilot duel");
    h.heard_all(a, &["ace-pilot in duel (season s0): ", "6 game(s)"]);
}

#[test]
fn ratings_last_through_a_restart() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    h.duel(a, b);
    let before = h.stored("ace-pilot", "duel").expect("saved");
    h.restart();
    h.clock(DEC_1);
    let a = h.join("ace-pilot", "duel");
    h.say(a, "?mm rating Ace-Pilot duel");
    h.heard_all(a, &[&format!("mu {:.2}", before.rating.mu), "1 game(s)"]);
    // and the next match id goes on from the saved ones
    let b = h.join("bolt-pilot", "duel");
    h.duel(a, b);
    let ids: Vec<bool> = matcher::with_store(&mut h.zone, WAIT, |s| {
        vec![
            s.get_match(1).expect("read").is_some(),
            s.get_match(2).expect("read").is_some(),
        ]
    })
    .expect("answer");
    assert_eq!(ids, [true, true]);
}

#[test]
fn an_unrated_match_is_saved_but_changes_nobody() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    let (id, _) = h.play(&[a, b], "duel");
    h.say(a, &format!("?mm cancel {id}"));
    h.tick(2);
    assert_eq!(h.stored("ace-pilot", "duel"), None);
    let m: Option<MatchRecord> =
        matcher::with_store(&mut h.zone, WAIT, |s| s.get_match(1).expect("read")).expect("answer");
    let m = m.expect("saved");
    assert_eq!((m.reason.as_str(), m.winner), ("cancelled", None));
    assert!(m.players.iter().all(|p| p.before == p.after));
}

#[test]
fn decay_raises_the_uncertainty_and_keeps_the_mean() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    for _ in 0..5 {
        h.duel(a, b);
    }
    let now = h.rating("ace-pilot", "duel").expect("shown");
    let saved = h.stored("ace-pilot", "duel").expect("saved");
    h.clock(DEC_1 + 30 * DAY);
    let later = h.rating("ace-pilot", "duel").expect("shown");
    assert!(later < now, "{later} < {now}");
    h.say(a, "?mm rating ace-pilot duel");
    let lines = h.heard(a);
    assert!(
        lines
            .iter()
            .any(|l| l.contains(&format!("mu {:.2}", saved.rating.mu))),
        "{lines:?}"
    );
}

#[test]
fn staff_start_a_season_that_keeps_the_mean() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    for _ in 0..5 {
        h.duel(a, b);
    }
    let old = h.stored("ace-pilot", "duel").expect("saved");
    h.say(a, "?mm season new DUEL");
    h.heard_has(a, "duel is now in season s1");
    assert_eq!(h.rating("ace-pilot", "duel"), None, "placement again");
    h.say(a, "?mm rating ace-pilot duel");
    let raised = Model::default().new_season(old.rating);
    assert!(raised.sigma > old.rating.sigma);
    h.heard_has(
        a,
        &format!(
            "(season s1): placement, 0 of 5 played; not ranked until 5 more; mu {:.2}, sigma {:.2}",
            old.rating.mu, raised.sigma
        ),
    );
    h.duel(a, b);
    let new = h.stored("ace-pilot", "duel").expect("saved");
    assert_eq!((new.season.as_str(), new.games), ("s1", 1));
    // the other group is untouched, and the count lasts through a restart
    assert_eq!(h.stored("ace-pilot", "teams"), None);
    h.say(a, "?mm season new nothing");
    h.heard_has(a, "No queue uses the rating group nothing.");
    h.restart();
    h.clock(DEC_1);
    let a = h.join("ace-pilot", "duel");
    h.say(a, "?mm rating ace-pilot duel");
    h.heard_has(a, "(season s1)");
}

#[test]
fn monthly_seasons_are_per_rating_group() {
    let global = GLOBAL.replace(
        "RatingGap = 5000\n",
        "RatingGap = 5000\nMonthlySeasons = duel\n",
    );
    let mut h = H::with(&global);
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    h.duel(a, b);
    assert_eq!(
        h.stored("ace-pilot", "duel").expect("saved").season,
        "2026-12"
    );
    h.say(a, "?mm rating ace-pilot teams");
    h.heard_has(a, "(season s0)");
    h.clock(JAN_1);
    h.say(a, "?mm rating ace-pilot duel");
    h.heard_has(a, "(season 2027-01): placement, 0 of 5 played");
}

#[test]
fn the_wait_estimate_reaches_the_queue_view() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    let (v, _) = queue::view(&mut h.zone, a);
    assert_eq!(v[0].est_wait, None);
    let b = h.join("bolt-pilot", "duel");
    h.say(a, "?next duel");
    h.seconds(4);
    h.say(b, "?next duel");
    h.seconds(1);
    let (v, _) = queue::view(&mut h.zone, a);
    assert!(matches!(v[0].est_wait, Some(2..=4)), "{:?}", v[0].est_wait);
}

#[test]
fn players_far_apart_wait_for_the_gap_to_widen() {
    let global = GLOBAL.replace(
        "RatingGap = 5000\n",
        "RatingGap = 0\nRatingGapPerSecond = 50\n",
    );
    let mut h = H::with(&global);
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    // two players placed far apart
    h.zone.set_now(Ticks(h.t));
    for _ in 0..5 {
        h.duel(a, b);
    }
    let gap = u64::from(
        h.rating("ace-pilot", "duel").expect("r") - h.rating("bolt-pilot", "duel").expect("r"),
    );
    assert!(gap > 100);
    h.say(a, "?next duel");
    h.say(b, "?next duel");
    h.seconds(1);
    assert!(
        lifecycle::matches(&mut h.zone).is_empty(),
        "too far apart at first"
    );
    h.seconds(gap / 50 + 1);
    assert_eq!(
        lifecycle::matches(&mut h.zone).len(),
        1,
        "matched once the gap widened"
    );
}

// ---- holds -------------------------------------------------------------------

#[test]
fn not_readying_holds_three_minutes_and_next_says_so() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    h.say(a, "?next duel");
    h.say(b, "?next duel");
    h.seconds(1);
    h.say(a, "?ready");
    h.seconds(11);
    assert!(lifecycle::matches(&mut h.zone).is_empty());
    h.heard(b);
    h.say(b, "?next duel");
    h.heard_has(b, "You may search again in 2:5");
    h.seconds(NOT_READY_SECS);
    h.say(b, "?next duel");
    let lines = h.heard(b);
    assert!(
        !lines.iter().any(|l| l.contains("may search again")),
        "{lines:?}"
    );
}

#[test]
fn leaving_holds_5_then_15_then_60_minutes_within_a_day() {
    let mut h = H::new();
    let left = HoldKind::Left { decided: false };
    let mut held = Vec::new();
    for _ in 0..4 {
        StoredHolds.record(&mut h.zone, "moth-pilot", left);
        held.push(u64::from(StoredHolds.hold_left(&mut h.zone, "moth-pilot")));
        holds::clear(&mut h.zone, "moth-pilot");
    }
    assert_eq!(
        held,
        [LEAVE_SECS[0], LEAVE_SECS[1], LEAVE_SECS[2], LEAVE_SECS[2]]
    );
    assert_eq!(LEAVE_SECS, [300, 900, 3600]);
    // a day after the first, the count starts over
    h.clock(DEC_1 + DAY + 1);
    StoredHolds.record(&mut h.zone, "Moth-Pilot", left);
    assert_eq!(
        u64::from(StoredHolds.hold_left(&mut h.zone, "moth-pilot")),
        LEAVE_SECS[0]
    );
}

#[test]
fn no_hold_once_the_match_is_decided() {
    let mut h = H::new();
    StoredHolds.record(&mut h.zone, "moth-pilot", HoldKind::Left { decided: true });
    assert_eq!(StoredHolds.hold_left(&mut h.zone, "moth-pilot"), 0);
    // and it doesn't count toward the next one
    StoredHolds.record(&mut h.zone, "moth-pilot", HoldKind::Left { decided: false });
    assert_eq!(
        u64::from(StoredHolds.hold_left(&mut h.zone, "moth-pilot")),
        LEAVE_SECS[0]
    );
}

#[test]
fn holds_are_stored_and_staff_clear_them() {
    let mut h = H::new();
    // the store reads back the last day's holds by the real clock
    let t0 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("time")
        .as_secs();
    h.clock(t0);
    let a = h.join("ace-pilot", "duel");
    StoredHolds.record(&mut h.zone, "moth-pilot", HoldKind::NotReady);
    h.restart();
    h.clock(t0 + 60);
    assert_eq!(
        u64::from(StoredHolds.hold_left(&mut h.zone, "moth-pilot")),
        NOT_READY_SECS - 60,
        "kept through a restart"
    );
    let a2 = h.join("ace-pilot", "duel");
    let _ = a;
    h.say(a2, "?mm hold clear moth-pilot");
    h.heard_has(a2, "moth-pilot's hold is cleared.");
    assert_eq!(StoredHolds.hold_left(&mut h.zone, "moth-pilot"), 0);
    h.say(a2, "?mm hold clear moth-pilot");
    h.heard_has(a2, "moth-pilot has no hold.");
    h.say(a2, "?mm hold");
    h.heard_has(a2, "Usage: ?mm hold clear <name>");
    let stored: Vec<Hold> = matcher::with_store(&mut h.zone, WAIT, |s| {
        s.holds_since("moth-pilot", 0).expect("read")
    })
    .expect("answer");
    assert_eq!(stored.len(), 1, "cleared, still on record");
    assert_eq!(stored[0].until, t0 + 60);
}

// ---- a store that falls behind -----------------------------------------------

/// A store whose holds and manual seasons each wait for a go-ahead.
struct Gate {
    inner: Box<dyn Store>,
    go: mpsc::Receiver<()>,
}

impl Gate {
    fn wait(&self) -> StoreResult<()> {
        self.go
            .recv()
            .map_err(|_| StoreError::permanent("the gate is gone"))
    }
}

impl Store for Gate {
    fn rating(&mut self, p: &str, g: &str) -> StoreResult<Option<PlayerRating>> {
        self.inner.rating(p, g)
    }
    fn put_rating(&mut self, r: &PlayerRating) -> StoreResult<()> {
        self.inner.put_rating(r)
    }
    fn manual_season(&mut self, g: &str) -> StoreResult<u32> {
        self.inner.manual_season(g)
    }
    fn set_manual_season(&mut self, g: &str, n: u32) -> StoreResult<()> {
        self.wait()?;
        self.inner.set_manual_season(g, n)
    }
    fn next_match_id(&mut self) -> StoreResult<u64> {
        self.inner.next_match_id()
    }
    fn save_match(&mut self, m: &MatchRecord) -> StoreResult<()> {
        self.inner.save_match(m)
    }
    fn get_match(&mut self, id: u64) -> StoreResult<Option<MatchRecord>> {
        self.inner.get_match(id)
    }
    fn put_hold(&mut self, h: &Hold) -> StoreResult<()> {
        self.wait()?;
        self.inner.put_hold(h)
    }
    fn holds_since(&mut self, p: &str, since: u64) -> StoreResult<Vec<Hold>> {
        self.inner.holds_since(p, since)
    }
    fn clear_holds(&mut self, p: &str, now: u64) -> StoreResult<()> {
        self.inner.clear_holds(p, now)
    }
    fn snapshot(&mut self, since: u64) -> StoreResult<Snapshot> {
        self.inner.snapshot(since)
    }
    fn as_dyn(&mut self) -> &mut dyn Store {
        self
    }
}

/// A store that counts its batches.
struct Counting {
    inner: MemoryStore,
    batches: Arc<Mutex<Vec<usize>>>,
}

impl Store for Counting {
    fn rating(&mut self, p: &str, g: &str) -> StoreResult<Option<PlayerRating>> {
        self.inner.rating(p, g)
    }
    fn put_rating(&mut self, r: &PlayerRating) -> StoreResult<()> {
        self.inner.put_rating(r)
    }
    fn manual_season(&mut self, g: &str) -> StoreResult<u32> {
        self.inner.manual_season(g)
    }
    fn set_manual_season(&mut self, g: &str, n: u32) -> StoreResult<()> {
        self.inner.set_manual_season(g, n)
    }
    fn next_match_id(&mut self) -> StoreResult<u64> {
        self.inner.next_match_id()
    }
    fn save_match(&mut self, m: &MatchRecord) -> StoreResult<()> {
        self.inner.save_match(m)
    }
    fn get_match(&mut self, id: u64) -> StoreResult<Option<MatchRecord>> {
        self.inner.get_match(id)
    }
    fn put_hold(&mut self, h: &Hold) -> StoreResult<()> {
        self.inner.put_hold(h)
    }
    fn holds_since(&mut self, p: &str, since: u64) -> StoreResult<Vec<Hold>> {
        self.inner.holds_since(p, since)
    }
    fn clear_holds(&mut self, p: &str, now: u64) -> StoreResult<()> {
        self.inner.clear_holds(p, now)
    }
    fn apply_batch(&mut self, writes: &[oss_mm::store::Write]) -> StoreResult<()> {
        self.batches.lock().expect("lock").push(writes.len());
        self.inner.apply_batch(writes)
    }
    fn snapshot(&mut self, since: u64) -> StoreResult<Snapshot> {
        self.inner.snapshot(since)
    }
    fn as_dyn(&mut self) -> &mut dyn Store {
        self
    }
}

#[test]
fn a_match_and_its_ratings_are_one_batch() {
    let mut h = H::new();
    let batches = Arc::new(Mutex::new(Vec::new()));
    matcher::use_store(
        &mut h.zone,
        Box::new(Counting {
            inner: MemoryStore::new(),
            batches: batches.clone(),
        }),
        100,
    );
    let a = h.join("ace-pilot", "twos");
    let b = h.join("bolt-pilot", "twos");
    let c = h.join("cove-pilot", "twos");
    let d = h.join("dune-pilot", "twos");
    let (id, info) = h.play(&[a, b, c, d], "2v2");
    assert!(lifecycle::finish(
        &mut h.zone,
        id,
        Some(info.teams[0].freq),
        EndReason::Decided
    ));
    h.tick(2);
    let saved: Option<MatchRecord> =
        matcher::with_store(&mut h.zone, WAIT, |s| s.get_match(1).expect("read")).expect("answer");
    assert_eq!(saved.expect("saved").kind, "2v2");
    assert_eq!(
        *batches.lock().expect("lock"),
        [5],
        "the match and four ratings, together"
    );
}

#[test]
fn writes_a_full_store_queue_refuses_wait_and_are_handed_over_later() {
    let mut h = H::new();
    let (go, rx) = mpsc::channel();
    matcher::use_store(
        &mut h.zone,
        Box::new(Gate {
            inner: Box::new(MemoryStore::new()),
            go: rx,
        }),
        1,
    );
    // the thread holds the first hold at the gate; the second fills the
    // queue; the rest wait in the zone
    for i in 0..5 {
        StoredHolds.record(&mut h.zone, &format!("pilot-{i}"), HoldKind::NotReady);
    }
    std::thread::sleep(Duration::from_millis(50));
    h.seconds(1);
    assert!(
        matcher::pending_writes(&mut h.zone) >= 2,
        "{}",
        matcher::pending_writes(&mut h.zone)
    );
    // the store catches up: each second hands over what fits
    for _ in 0..5 {
        go.send(()).expect("go");
    }
    for _ in 0..50 {
        if matcher::pending_writes(&mut h.zone) == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
        h.seconds(1);
    }
    assert_eq!(matcher::pending_writes(&mut h.zone), 0);
    let n: usize = matcher::with_store(&mut h.zone, WAIT, |s| {
        (0..5)
            .filter(|i| {
                !s.holds_since(&format!("pilot-{i}"), 0)
                    .expect("read")
                    .is_empty()
            })
            .count()
    })
    .expect("answer");
    assert_eq!(n, 5, "every hold stored, none dropped");
}

#[test]
fn reloading_the_module_hands_over_every_write_first() {
    let mut h = H::new();
    let t0 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("time")
        .as_secs();
    h.clock(t0);
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    h.duel(a, b);
    // the store, behind a gate, falls behind with holds queued and waiting
    let path = h.dir.0.join("data/matchmaking.db");
    let (go, rx) = mpsc::channel();
    matcher::use_store(
        &mut h.zone,
        Box::new(Gate {
            inner: Box::new(oss_mm::store::SqliteStore::open(&path).expect("open")),
            go: rx,
        }),
        1,
    );
    for i in 0..5 {
        StoredHolds.record(&mut h.zone, &format!("pilot-{i}"), HoldKind::NotReady);
    }
    assert!(matcher::pending_writes(&mut h.zone) >= 2);
    // the gate opens while the old writer finishes
    let opener = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        for _ in 0..5 {
            let _ = go.send(());
        }
    });
    h.say(a, "?rmmod matchmaking");
    h.say(a, "?insmod matchmaking");
    opener.join().expect("opener");
    let stub = Arc::new(Stub(h.log.clone()));
    assert!(mm::register_mode(&mut h.zone, "stub", stub.clone()));
    mm::add_events(&mut h.zone, stub);
    h.clock(t0);
    for i in 0..5 {
        assert!(
            StoredHolds.hold_left(&mut h.zone, &format!("pilot-{i}")) > 0,
            "pilot-{i} is still held"
        );
    }
    // the next match gets a new id: the first is kept
    let end = h.duel(a, b);
    assert_eq!(end.changes.len(), 2);
    let kept: Vec<bool> = matcher::with_store(&mut h.zone, WAIT, |s| {
        let one = s.get_match(1).expect("read");
        let two = s.get_match(2).expect("read");
        vec![one.is_some_and(|m| m.reason == "decided"), two.is_some()]
    })
    .expect("answer");
    assert_eq!(kept, [true, true]);
    let held: usize = matcher::with_store(&mut h.zone, WAIT, |s| {
        (0..5)
            .filter(|i| {
                !s.holds_since(&format!("pilot-{i}"), 0)
                    .expect("read")
                    .is_empty()
            })
            .count()
    })
    .expect("answer");
    assert_eq!(held, 5);
}

#[test]
fn unloading_the_module_stores_every_write_and_closes_the_store() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    // the store, behind a gate, falls behind with holds queued and waiting
    let path = h.dir.0.join("data/matchmaking.db");
    let (go, rx) = mpsc::channel();
    matcher::use_store(
        &mut h.zone,
        Box::new(Gate {
            inner: Box::new(oss_mm::store::SqliteStore::open(&path).expect("open")),
            go: rx,
        }),
        1,
    );
    for i in 0..5 {
        StoredHolds.record(&mut h.zone, &format!("pilot-{i}"), HoldKind::NotReady);
    }
    assert!(matcher::pending_writes(&mut h.zone) >= 2);
    assert!(matcher::store_open(&h.zone));
    // the gate opens while the writer finishes
    let opener = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        for _ in 0..5 {
            let _ = go.send(());
        }
    });
    h.say(a, "?rmmod matchmaking");
    opener.join().expect("opener");
    assert!(!matcher::store_open(&h.zone), "the store is closed");
    // every hold is in the file, with the module still unloaded
    let mut s = oss_mm::store::SqliteStore::open(&path).expect("open");
    let held = (0..5)
        .filter(|i| {
            !oss_mm::store::Store::holds_since(&mut s, &format!("pilot-{i}"), 0)
                .expect("read")
                .is_empty()
        })
        .count();
    assert_eq!(held, 5);
}

#[test]
fn waiting_writes_are_capped_and_the_oldest_dropped() {
    let mut h = H::new();
    let (go, rx) = mpsc::channel();
    matcher::use_store(
        &mut h.zone,
        Box::new(Gate {
            inner: Box::new(MemoryStore::new()),
            go: rx,
        }),
        1,
    );
    for i in 0..MAX_PENDING + 10 {
        StoredHolds.record(&mut h.zone, &format!("p{i}"), HoldKind::NotReady);
    }
    assert_eq!(matcher::pending_writes(&mut h.zone), MAX_PENDING);
    drop(go);
}

#[test]
fn the_rating_command_takes_a_group_in_any_case() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "twos");
    h.say(a, "?mm rating ace-pilot TEAMS");
    h.heard_has(a, "ace-pilot in teams (season s0)");
}

// ---- duel records ----------------------------------------------------------------

/// A queue of the Duel mode, by its old name, which reads as `duel`.
const DUEL_GLOBAL: &str = "[Chat]\nMessageReliable = 1\n\
[Matchmaking]\nQueues = rated\nArriveSeconds = 10\nReadySeconds = 10\n\
CountdownSeconds = 2\nReturnSeconds = 5\nSubPrioritySeconds = 0\nRatingGap = 5000\n\
[Queue.rated]\nTeams = 2\nTeamSize = 1\nArena = pit\nMode = lives-duel\n";

impl H {
    fn duel_stats(&mut self, name: &str) -> Option<mm::DuelStats> {
        StoredRatings.duel_stats(&mut self.zone, name)
    }

    fn stored_duel(&mut self, name: &str) -> Option<oss_mm::store::DuelStats> {
        let n = name.to_owned();
        matcher::with_store(&mut self.zone, WAIT, move |s| {
            s.duel_stats(&n).expect("read")
        })
        .expect("answer")
    }

    /// `killer` kills `killed` in arena `pit`.
    fn kill(&mut self, killer: PlayerId, killed: PlayerId) {
        let arena = self
            .zone
            .players
            .get(killed)
            .and_then(|p| p.arena)
            .expect("in an arena");
        self.zone.fire(&oss_server::modules::game::Kill {
            arena,
            killer,
            killed,
            bounty: 0,
            flags: 0,
            points: std::cell::Cell::new(0),
            green: std::cell::Cell::new(0),
        });
    }
}

/// `(played, wins, losses, draws, streak, best streak)`.
fn tally(d: &mm::DuelStats) -> (u32, u32, u32, u32, u32, u32) {
    (d.played, d.wins, d.losses, d.draws, d.streak, d.best_streak)
}

#[test]
fn rated_duels_count_wins_losses_and_streaks() {
    let mut h = H::with(DUEL_GLOBAL);
    let a = h.join("ace-pilot", "pit");
    let b = h.join("bolt-pilot", "pit");
    assert_eq!(h.duel_stats("ace-pilot"), None);
    h.duel_in("rated", a, b);
    h.duel_in("rated", a, b);
    let ace = h.duel_stats("ace-pilot").expect("ace");
    assert_eq!(tally(&ace), (2, 2, 0, 0, 2, 2));
    assert_eq!((ace.rating, ace.placement_left), (None, 3));
    h.duel_in("rated", b, a);
    let ace = h.duel_stats("Ace-Pilot").expect("ace");
    assert_eq!(tally(&ace), (3, 2, 1, 0, 0, 2), "a loss ends the run");
    let bolt = h.duel_stats("bolt-pilot").expect("bolt");
    assert_eq!(tally(&bolt), (3, 1, 2, 0, 1, 1));
    // the store has them, and so does the next start
    let stored = h.stored_duel("ace-pilot").expect("stored");
    assert_eq!(
        (stored.played, stored.wins, stored.group.as_str()),
        (3, 2, "rated")
    );
    h.restart();
    h.clock(DEC_1);
    assert_eq!(
        tally(&h.duel_stats("ace-pilot").expect("after a restart")),
        (3, 2, 1, 0, 0, 2)
    );
}

#[test]
fn a_rated_draw_counts_and_ends_the_run_an_unrated_one_counts_for_nothing() {
    let mut h = H::with(DUEL_GLOBAL);
    let a = h.join("ace-pilot", "pit");
    let b = h.join("bolt-pilot", "pit");
    h.duel_in("rated", a, b);
    // a draw at the time limit, rated
    let (id, _) = h.play(&[a, b], "rated");
    assert!(lifecycle::finish(
        &mut h.zone,
        id,
        None,
        EndReason::TimeLimit
    ));
    h.tick(2);
    assert_eq!(
        tally(&h.duel_stats("ace-pilot").expect("ace")),
        (2, 1, 0, 1, 0, 1)
    );
    h.heard_has(a, "Duel: rating shown after 3 more rated duels, 1-0-1");
    // a cancelled match: not rated, so nothing changes
    let (id, _) = h.play(&[a, b], "rated");
    h.say(a, &format!("?mm cancel {id}"));
    h.tick(2);
    assert_eq!(
        tally(&h.duel_stats("ace-pilot").expect("ace")),
        (2, 1, 0, 1, 0, 1)
    );
    assert!(
        !h.heard(a).iter().any(|l| l.starts_with("Duel: ")),
        "no line after an unrated end"
    );
    // a player who has played only unrated duels has no record
    let c = h.join("cove-pilot", "pit");
    let d = h.join("dune-pilot", "pit");
    h.play(&[c, d], "rated");
    // the mode stops (a reload would): the match ends unrated
    mm::unregister_mode(&mut h.zone, "duel");
    h.tick(2);
    assert_eq!(h.duel_stats("cove-pilot"), None);
    h.say(c, "?duelstats");
    h.heard_has(c, "cove-pilot has played no rated duels.");
}

#[test]
fn kills_deaths_the_line_after_each_duel_and_duelstats() {
    let mut h = H::with(DUEL_GLOBAL);
    let a = h.join("ace-pilot", "pit");
    let b = h.join("bolt-pilot", "pit");
    for n in 1..=5 {
        let (id, info) = h.play(&[a, b], "rated");
        h.kill(a, b);
        h.kill(a, b);
        h.kill(b, a);
        let freq = info
            .teams
            .iter()
            .find(|t| t.players.contains(&a))
            .expect("team")
            .freq;
        assert!(lifecycle::finish(
            &mut h.zone,
            id,
            Some(freq),
            EndReason::Decided
        ));
        h.tick(2);
        if n < 5 {
            let left = 5 - n;
            h.heard_has(
                a,
                &format!(
                    "Duel: rating shown after {left} more rated duel{}, {n}-0",
                    if left == 1 { "" } else { "s" }
                ),
            );
        }
    }
    let ace = h.duel_stats("ace-pilot").expect("ace");
    assert_eq!((ace.kills, ace.deaths), (10, 5));
    let shown = ace.rating.expect("shown after 5");
    assert_eq!(ace.best_rating, Some(shown));
    assert!(ace.uncertainty > 0);
    assert_eq!(h.rating("ace-pilot", "rated"), Some(shown));
    // the fifth duel's line shows the rating and its change
    let line = h
        .heard(b)
        .into_iter()
        .find(|l| l.starts_with("Duel: rating "))
        .expect("bolt's line");
    assert!(line.ends_with(", 0-5"), "{line}");
    h.say(b, "?duelstats ace-pilot");
    h.heard_has(
        b,
        &format!(
            "ace-pilot: 5 rated duels, 5-0, 10 kills, 5 deaths; rating {shown} +/-{} (best {shown}); streak 5 (best 5).",
            ace.uncertainty
        ),
    );
}

#[test]
fn a_player_out_of_a_match_kills_nothing_for_it() {
    let mut h = H::with(DUEL_GLOBAL);
    let a = h.join("ace-pilot", "pit");
    let b = h.join("bolt-pilot", "pit");
    let watcher = h.join("cove-pilot", "pit");
    let (id, info) = h.play(&[a, b], "rated");
    h.kill(watcher, a);
    h.kill(a, watcher);
    let freq = info
        .teams
        .iter()
        .find(|t| t.players.contains(&b))
        .expect("team")
        .freq;
    assert!(lifecycle::finish(
        &mut h.zone,
        id,
        Some(freq),
        EndReason::Decided
    ));
    h.tick(2);
    let ace = h.duel_stats("ace-pilot").expect("ace");
    assert_eq!(
        (ace.kills, ace.deaths),
        (1, 1),
        "the match player's own only"
    );
    assert_eq!(h.duel_stats("cove-pilot"), None);
}

#[test]
fn add_duel_keeps_the_best_rating_and_run() {
    use matcher::{Outcome, add_duel};
    let mut d = oss_mm::store::DuelStats::default();
    add_duel(&mut d, "g", Outcome::Win, 2, 1, None);
    add_duel(&mut d, "g", Outcome::Win, 1, 0, Some(540));
    add_duel(&mut d, "g", Outcome::Win, 0, 0, Some(560));
    add_duel(&mut d, "g", Outcome::Loss, 0, 3, Some(548));
    add_duel(&mut d, "g", Outcome::Win, 1, 0, Some(552));
    add_duel(&mut d, "g", Outcome::Draw, 0, 0, Some(551));
    assert_eq!(
        (d.played, d.wins, d.losses, d.draws, d.kills, d.deaths),
        (6, 4, 1, 1, 4, 4)
    );
    assert_eq!((d.streak, d.best_streak, d.best_rating), (0, 3, Some(560)));
}

// ---- choosing from the whole queue (#692) -------------------------------------

/// A small random-number source, so each run draws the same cases.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

/// Each team's sum for entries `chosen` split as `teams`, and the gap.
fn split_gap(
    es: &[matcher::Entry],
    chosen: &[usize],
    teams: &[usize],
    n: usize,
    size: usize,
) -> f64 {
    let mut sums = vec![0.0; n];
    let mut fill = vec![0; n];
    for (&e, &t) in chosen.iter().zip(teams) {
        sums[t] += es[e].sum;
        fill[t] += es[e].players;
    }
    assert!(fill.iter().all(|&f| f == size), "{fill:?}");
    let hi = sums.iter().copied().fold(f64::MIN, f64::max);
    let lo = sums.iter().copied().fold(f64::MAX, f64::min);
    (hi - lo) / size as f64
}

/// The smallest gap of any split of these entries, groups whole.
fn brute_split(es: &[matcher::Entry], chosen: &[usize], teams: usize, size: usize) -> Option<f64> {
    let k = chosen.len();
    let mut best: Option<f64> = None;
    let mut assign = vec![0usize; k];
    loop {
        let mut fill = vec![0; teams];
        let mut sums = vec![0.0; teams];
        for (j, &t) in assign.iter().enumerate() {
            fill[t] += es[chosen[j]].players;
            sums[t] += es[chosen[j]].sum;
        }
        if fill.iter().all(|&f| f == size) {
            let hi = sums.iter().copied().fold(f64::MIN, f64::max);
            let lo = sums.iter().copied().fold(f64::MAX, f64::min);
            let gap = (hi - lo) / size as f64;
            best = Some(best.map_or(gap, |b: f64| b.min(gap)));
        }
        let mut j = 0;
        while j < k {
            assign[j] += 1;
            if assign[j] < teams {
                break;
            }
            assign[j] = 0;
            j += 1;
        }
        if j == k {
            return best;
        }
    }
}

/// The match the preference order picks, by trying every set of entries:
/// the entries (longest-waiting first) and the gap. Entries are given
/// longest-waiting first.
fn brute_pick(
    es: &[matcher::Entry],
    teams: usize,
    size: usize,
    gap: f64,
    per_second: f64,
    patience: u64,
) -> Option<(Vec<usize>, f64)> {
    let n = es.len();
    let patient = es.iter().take_while(|e| e.wait_secs >= patience).count();
    // better: out-of-patience entries held (the longest-waiting first), then
    // the longest-waiting entry, then the gap, then the longer-waiting entries
    type Key = (Vec<bool>, std::cmp::Reverse<usize>, f64, Vec<bool>);
    let mut best: Option<(Key, Vec<usize>, f64)> = None;
    for mask in 1u32..(1 << n) {
        let chosen: Vec<usize> = (0..n).filter(|&i| mask & (1 << i) != 0).collect();
        if chosen
            .iter()
            .any(|&i| es[i].players == 0 || es[i].players > size)
        {
            continue;
        }
        if chosen.iter().map(|&i| es[i].players).sum::<usize>() != teams * size {
            continue;
        }
        let Some(g) = brute_split(es, &chosen, teams, size) else {
            continue;
        };
        let first = chosen[0];
        if g > gap + per_second * es[first].wait_secs as f64 + 1e-9 {
            continue;
        }
        let held = |p: usize| mask & (1 << p) != 0;
        let key: Key = (
            (0..patient).map(held).collect(),
            std::cmp::Reverse(first),
            -g,
            (0..n).map(held).collect(),
        );
        let better = best
            .as_ref()
            .is_none_or(|(b, _, _)| key.partial_cmp(b) == Some(std::cmp::Ordering::Greater));
        if better {
            best = Some((key, chosen, g));
        }
    }
    best.map(|(_, c, g)| (c, g))
}

/// Queues of up to ten entries, solos and groups, mixed ratings and waits.
fn oracle_case(rng: &mut Lcg) -> (Vec<matcher::Entry>, usize, usize) {
    let (teams, size) = [(2, 1), (2, 2), (2, 3), (3, 2), (2, 4), (3, 1)][rng.next() as usize % 6];
    let n = 2 + rng.next() as usize % 9;
    let mut wait = 60 + rng.next() % 400;
    let es = (0..n)
        .map(|_| {
            let players = match rng.next() % 10 {
                0..=5 => 1,
                6..=8 => 2,
                _ => 3,
            };
            let sum = (0..players).map(|_| (100 + rng.next() % 1500) as f64).sum();
            let e = matcher::Entry {
                players,
                sum,
                wait_secs: wait,
            };
            wait = wait.saturating_sub(rng.next() % 60);
            e
        })
        .collect();
    (es, teams, size)
}

#[test]
fn the_pick_is_what_trying_every_set_of_entries_picks() {
    let mut rng = Lcg(0x692);
    let mut matched = 0;
    for case in 0..1500 {
        let (es, teams, size) = oracle_case(&mut rng);
        let gap = [0.0, 50.0, 100.0, 250.0][case % 4];
        let per_second = [0.0, 1.0, 2.0][case % 3];
        let patience = [0, 120, 200, 3600][(case / 4) % 4];
        let m = RatingMatcher::new(gap, per_second).with_patience(patience);
        let (got, complete) = m.choose(&es, teams, size);
        assert!(
            complete,
            "case {case}: a small queue is searched to the end"
        );
        let want = brute_pick(&es, teams, size, gap, per_second, patience);
        match (want, got) {
            (None, None) => {}
            (Some((entries, g)), Some(c)) => {
                assert_eq!(
                    (&c.entries, c.gap),
                    (&entries, g),
                    "case {case}: {es:?} into {teams}x{size}, gap {gap} + {per_second}/s, patience {patience}"
                );
                assert_eq!(split_gap(&es, &c.entries, &c.teams, teams, size), c.gap);
                matched += 1;
            }
            (w, g) => panic!(
                "case {case}: {es:?} into {teams}x{size}, gap {gap} + {per_second}/s, patience {patience}: {g:?} vs {w:?}"
            ),
        }
    }
    assert!(matched > 500, "enough cases make a match: {matched}");
}

/// Waiting entries for `es` (longest-waiting first), at tick `now`.
fn waiting_for(es: &[matcher::Entry], now: Ticks) -> (Vec<Waiting>, Vec<Vec<Option<u16>>>) {
    let mut id = 0u16;
    let mut waiting = Vec::new();
    let mut ratings = Vec::new();
    for e in es {
        let players = (0..e.players)
            .map(|_| {
                id += 1;
                PlayerId(id)
            })
            .collect();
        waiting.push(Waiting {
            players,
            since: Ticks(now.0 - e.wait_secs * 100),
        });
        // the sum, spread as evenly as whole ratings allow
        let each = e.sum as u16 / e.players as u16;
        let extra = e.sum as u16 - each * e.players as u16;
        ratings.push(
            (0..e.players as u16)
                .map(|k| Some(each + u16::from(k < extra)))
                .collect(),
        );
    }
    (waiting, ratings)
}

#[test]
fn a_pick_over_ticks_is_the_searched_to_the_end_pick() {
    let mut rng = Lcg(0xbeef);
    for case in 0..300 {
        let (es, teams, size) = oracle_case(&mut rng);
        let m = RatingMatcher::new(100.0, 2.0);
        let (want, _) = m.choose(&es, teams, size);
        let now = Ticks(1_000_000);
        let (waiting, ratings) = waiting_for(&es, now);
        // within one second the rule stays the same
        let got =
            (0..99).find_map(|k| m.pick(Ticks(now.0 + k), "q", teams, size, &waiting, &ratings));
        match (want, got) {
            (None, None) => {}
            (Some(c), Some(picked)) => {
                let mut got: Vec<usize> = picked.concat();
                got.sort_unstable();
                assert_eq!(got, c.entries, "case {case}");
                assert_eq!(real_gap_of(&picked, &ratings, size), c.gap, "case {case}");
            }
            (w, g) => panic!("case {case}: {g:?} vs {w:?}"),
        }
    }
}

/// [`real_gap`] for entries of any size.
fn real_gap_of(teams: &[Vec<usize>], ratings: &[Vec<Option<u16>>], size: usize) -> f64 {
    let sums: Vec<f64> = teams
        .iter()
        .map(|t| {
            t.iter()
                .flat_map(|&i| ratings[i].iter().map(|r| f64::from(r.unwrap())))
                .sum()
        })
        .collect();
    let hi = sums.iter().copied().fold(f64::MIN, f64::max);
    let lo = sums.iter().copied().fold(f64::MAX, f64::min);
    (hi - lo) / size as f64
}

#[test]
fn an_entry_that_cannot_be_matched_holds_nobody_up() {
    let m = RatingMatcher::new(100.0, 0.0);
    // the longest-waiting player is far from everyone; the two behind match
    let waiting = [entry(1, 0), entry(1, 1), entry(1, 2)];
    let ratings = vec![vec![Some(2000)], vec![Some(500)], vec![Some(520)]];
    let pick = m
        .pick(Ticks(1000), "duel", 2, 1, &waiting, &ratings)
        .expect("a match behind the first");
    let mut got = pick.concat();
    got.sort_unstable();
    assert_eq!(got, [1, 2]);
    // a strong pair first in a 2v2 queue: the solos and the pair behind it match
    let waiting = [entry(2, 0), entry(1, 1), entry(2, 2), entry(1, 3)];
    let ratings = vec![
        vec![Some(2000); 2],
        vec![Some(500)],
        vec![Some(500); 2],
        vec![Some(500)],
    ];
    let pick = m
        .pick(Ticks(1000), "2v2", 2, 2, &waiting, &ratings)
        .expect("a match behind the pair");
    let mut got = pick.concat();
    got.sort_unstable();
    assert_eq!(got, [1, 2, 3]);
    assert!(pick.contains(&vec![2]), "the pair on one team: {pick:?}");
}

#[test]
fn an_entry_out_of_patience_goes_in_ahead_of_a_closer_gap() {
    // A waited 300 s, B 200 s, C 10 s: A with C is even, A with B 90 apart
    let waiting = [entry(1, 0), entry(1, 100), entry(1, 290)];
    let ratings = vec![vec![Some(1000)], vec![Some(1090)], vec![Some(1000)]];
    let now = Ticks(300 * 100);
    let picked = |m: RatingMatcher| {
        let mut got = m
            .pick(now, "duel", 2, 1, &waiting, &ratings)
            .expect("a match")
            .concat();
        got.sort_unstable();
        got
    };
    assert_eq!(
        picked(RatingMatcher::new(100.0, 0.0).with_patience(3600)),
        [0, 2],
        "with patience to spare, the closer gap"
    );
    assert_eq!(
        picked(RatingMatcher::new(100.0, 0.0)),
        [0, 1],
        "past 120 s, B goes with A"
    );
    // but never past the allowed gap
    let ratings = vec![vec![Some(1000)], vec![Some(1200)], vec![Some(1000)]];
    let got = RatingMatcher::new(100.0, 0.0)
        .pick(now, "duel", 2, 1, &waiting, &ratings)
        .expect("a match")
        .concat();
    assert!(!got.contains(&1), "B is 200 apart: {got:?}");
}

#[test]
fn patience_is_read_from_the_settings_and_kept_in_range() {
    assert_eq!(RatingMatcher::new(100.0, 2.0).patience_secs, 120);
    assert_eq!(
        RatingMatcher::new(100.0, 2.0)
            .with_patience(99_999)
            .patience_secs,
        3600
    );
}

/// 64 players waiting for 10v10, picked once a second as the module does:
/// the search keeps to its share each time and finds a match within 10
/// seconds. In a release build (`cargo test --release`) each pick's search
/// must also be quick.
#[test]
fn sixty_four_players_for_ten_a_side_within_the_budget() {
    let mut rng = Lcg(64);
    let waiting: Vec<Waiting> = (0..64)
        .map(|i| Waiting {
            players: vec![PlayerId(i + 1)],
            since: Ticks(u64::from(i) * 50),
        })
        .collect();
    let ratings: Vec<Vec<Option<u16>>> = (0..64)
        .map(|_| vec![Some(700 + (rng.next() % 900) as u16)])
        .collect();
    let m = RatingMatcher::default();
    let start = Ticks(10_000);
    let mut slowest = Duration::ZERO;
    let mut matched = None;
    for second in 0..60 {
        let now = Ticks(start.0 + second * oss_server::time::TICKS_PER_SECOND);
        let t = std::time::Instant::now();
        let got = m.pick(now, "10v10", 2, 10, &waiting, &ratings);
        slowest = slowest.max(t.elapsed());
        let used = m.steps_used(now);
        assert!(used <= QUEUE_STEPS, "second {second}: {used} steps");
        if let Some(teams) = got {
            matched = Some((second, teams));
            break;
        }
    }
    let (second, teams) = matched.expect("a match");
    assert!(second <= 10, "within 10 seconds: {second}");
    assert!(teams.iter().all(|t| t.len() == 10));
    assert!(
        teams.concat().contains(&0),
        "the longest-waiting player is in it"
    );
    let gap = real_gap_of(&teams, &ratings, 10);
    assert!(gap <= 100.0 + 2.0 * 100.0, "within the allowed gap: {gap}");
    if !cfg!(debug_assertions) {
        assert!(
            slowest < Duration::from_millis(5),
            "the slowest pick's search took {slowest:?}"
        );
    }
}

/// The longest-waiting entry is odd and everyone else even, so no 3v3 with
/// it is ever even, yet no rating bound rules it out: its level has far
/// more sets than its share of steps can try. The search leaves that level
/// and, picked once a second, matches the entries behind it within 10
/// seconds.
#[test]
fn a_level_that_cannot_finish_in_its_share_is_left_for_the_next() {
    let mut rng = Lcg(3);
    let mut ratings = vec![vec![Some(1001)]];
    ratings.extend((0..30).map(|_| vec![Some(2 * (250 + (rng.next() % 500) as u16))]));
    let waiting: Vec<Waiting> = (0..31).map(|i| entry(1, i)).collect();
    let m = RatingMatcher::new(0.0, 0.0);
    let es: Vec<matcher::Entry> = ratings
        .iter()
        .enumerate()
        .map(|(i, r)| matcher::Entry {
            players: 1,
            sum: f64::from(r[0].unwrap()),
            wait_secs: 1000 - i as u64,
        })
        .collect();
    let (choice, complete) = m.choose(&es, 2, 3);
    assert!(!complete, "the first level was left unfinished");
    assert!(!choice.expect("a match").entries.contains(&0));
    let mut matched = None;
    for second in 0..60 {
        let now = Ticks(500_000 + second * oss_server::time::TICKS_PER_SECOND);
        let got = m.pick(now, "3v3", 2, 3, &waiting, &ratings);
        assert!(m.steps_used(now) <= QUEUE_STEPS);
        if let Some(teams) = got {
            matched = Some((second, teams));
            break;
        }
    }
    let (second, teams) = matched.expect("a match behind the first entry");
    assert!(second > 0 && second <= 10, "within 10 seconds: {second}");
    assert!(!teams.concat().contains(&0));
    assert_eq!(real_gap_of(&teams, &ratings, 3), 0.0);
}

/// A busy queue, picked once a second: a player joins every second and one
/// leaves every other, while the search works through a first level that
/// takes seconds to leave (the odd player first, as above). Joins wait for
/// the search in progress, and the search forgets one who leaves and goes on, so
/// the players behind the first are matched within 15 seconds.
#[test]
fn joins_and_leaves_during_a_long_search_still_match_in_bounded_time() {
    let mut rng = Lcg(5);
    let mut next_id = 1u16;
    let mut player = |since: u64, rating: u16| {
        next_id += 1;
        (
            Waiting {
                players: vec![PlayerId(next_id)],
                since: Ticks(since),
            },
            vec![Some(rating)],
        )
    };
    let (odd, odd_rating) = player(0, 1001);
    let first = odd.players[0];
    let mut queue = vec![(odd, odd_rating)];
    for i in 1..31 {
        queue.push(player(i, 2 * (250 + (rng.next() % 500) as u16)));
    }
    let m = RatingMatcher::new(0.0, 0.0);
    let start = 600_000;
    let mut matched = None;
    for second in 0..60u64 {
        let now = Ticks(start + second * oss_server::time::TICKS_PER_SECOND);
        if second > 0 {
            queue.push(player(now.0, 2 * (250 + (rng.next() % 500) as u16)));
        }
        if second % 2 == 1 {
            // someone behind the first leaves
            queue.remove(1 + (rng.next() as usize % (queue.len() - 1)));
        }
        let waiting: Vec<Waiting> = queue.iter().map(|q| q.0.clone()).collect();
        let ratings: Vec<Vec<Option<u16>>> = queue.iter().map(|q| q.1.clone()).collect();
        let got = m.pick(now, "3v3", 2, 3, &waiting, &ratings);
        assert!(m.steps_used(now) <= QUEUE_STEPS, "second {second}");
        if let Some(teams) = got {
            matched = Some((second, teams, waiting, ratings));
            break;
        }
    }
    let (second, teams, waiting, ratings) = matched.expect("a match in a busy queue");
    assert!(second <= 15, "within 15 seconds: {second}");
    let picked: Vec<PlayerId> = teams
        .concat()
        .iter()
        .map(|&i| waiting[i].players[0])
        .collect();
    assert_eq!(picked.len(), 6);
    assert!(!picked.contains(&first), "never the odd player");
    assert_eq!(real_gap_of(&teams, &ratings, 3), 0.0);
}

// ---- leaderboards and ranks ------------------------------------------------

/// A rating row of `group`'s season `s0`, played now (no decay), showing
/// `shown` once placed.
fn seeded(name: &str, group: &str, shown: u16, games: u32) -> PlayerRating {
    // displayed = 500 + 20 (mu - 3 sigma), with sigma 2
    let mu = (f64::from(shown) - 500.0) / 20.0 + 6.0;
    PlayerRating {
        player: name.to_ascii_lowercase(),
        group: group.into(),
        season: "s0".into(),
        rating: Rating { mu, sigma: 2.0 },
        games,
        last_played: DEC_1,
        name: name.into(),
        wins: games,
        losses: 0,
        draws: 0,
    }
}

impl H {
    /// Puts `rows` in the store and restarts the zone, which reads them.
    fn seed(&mut self, rows: Vec<PlayerRating>) {
        matcher::with_store(&mut self.zone, WAIT, move |s| {
            for r in &rows {
                s.put_rating(r).expect("write");
            }
        })
        .expect("answer");
        self.restart();
        self.clock(DEC_1);
    }

    /// The board's (place, name, rating), best first.
    fn board(&mut self, group: &str) -> Vec<(usize, String, u16)> {
        board::leaderboard(&mut self.zone, group)
            .into_iter()
            .map(|l| (l.place, l.name, l.rating))
            .collect()
    }
}

#[test]
fn the_board_ranks_placed_players_by_rating_and_ties_share_a_place() {
    let mut h = H::new();
    h.seed(vec![
        seeded("Moth-Pilot", "duel", 700, 9),
        seeded("zed-pilot", "duel", 820, 5),
        seeded("Ace-Pilot", "duel", 820, 12),
        seeded("kite-pilot", "duel", 910, 7),
        seeded("bolt-pilot", "duel", 820, 6),
        // still placing: left out, whatever their rating
        seeded("Newt-Pilot", "duel", 990, 4),
    ]);
    let want = [
        (1, "kite-pilot", 910),
        (2, "Ace-Pilot", 820),
        (2, "bolt-pilot", 820),
        (2, "zed-pilot", 820),
        (5, "Moth-Pilot", 700),
    ];
    assert_eq!(
        h.board("DUEL"),
        want.map(|(p, n, r)| (p, n.to_owned(), r)).to_vec()
    );
    let a = h.join("ace-pilot", "duel");
    h.say(a, "?mm top duel");
    let lines = h.heard(a);
    assert_eq!(
        lines,
        [
            "duel, season s0: page 1 of 1, 5 ranked.",
            "   1. kite-pilot 910 (7-0)",
            "   2. Ace-Pilot 820 (12-0)",
            "   2. bolt-pilot 820 (6-0)",
            "   2. zed-pilot 820 (5-0)",
            "   5. Moth-Pilot 700 (9-0)",
        ]
    );
    h.say(a, "?mm rating zed-pilot duel");
    h.heard_has(
        a,
        "zed-pilot in duel (season s0): rating 820, rank 2 of 5, 5-0",
    );
    h.say(a, "?mm rating newt-pilot duel");
    h.heard_has(
        a,
        "newt-pilot in duel (season s0): placement, 4 of 5 played; not ranked until 1 more",
    );
    assert_eq!(board::rank(&mut h.zone, "newt-pilot", "duel"), None);
    assert_eq!(board::rank(&mut h.zone, "MOTH-PILOT", "duel"), Some((5, 5)));
}

#[test]
fn the_board_pages_and_says_when_a_page_is_past_its_end() {
    let mut h = H::new();
    let rows: Vec<PlayerRating> = (0..23u16)
        .map(|i| seeded(&format!("pilot-{i:02}"), "duel", 600 + i, 5))
        .collect();
    h.seed(rows);
    let a = h.join("ace-pilot", "duel");
    h.say(a, "?mm top duel 3");
    let lines = h.heard(a);
    assert_eq!(
        lines,
        [
            "duel, season s0: page 3 of 3, 23 ranked.",
            "  21. pilot-02 602 (5-0)",
            "  22. pilot-01 601 (5-0)",
            "  23. pilot-00 600 (5-0)",
        ]
    );
    h.say(a, "?mm top duel");
    let lines = h.heard(a);
    assert_eq!(lines.len(), 1 + PAGE_LINES, "{lines:?}");
    assert_eq!(lines[1], "   1. pilot-22 622 (5-0)");
    h.say(a, "?mm top duel 4");
    h.heard_has(a, "duel has 3 pages of rankings this season.");
    h.say(a, "?mm top duel 0");
    h.heard_has(a, "Usage: ?mm top <group> [page]");
}

#[test]
fn a_group_nobody_played_or_no_queue_uses_says_so() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    h.say(a, "?mm top teams");
    h.heard_has(
        a,
        "Nobody in teams has finished this season's 5 placement matches yet.",
    );
    assert!(h.board("teams").is_empty());
    h.say(a, "?mm top nothing");
    h.heard_has(a, "No queue uses the rating group nothing.");
    h.say(a, "?mm top");
    h.heard_has(a, "Usage: ?mm top <group> [page]. Groups: duel, teams.");
}

#[test]
fn the_rank_moves_after_a_match_and_the_record_counts() {
    let mut h = H::new();
    let a = h.join("Ace-Pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    let c = h.join("Cy-Pilot", "duel");
    for _ in 0..5 {
        h.duel(a, b);
    }
    assert_eq!(board::rank(&mut h.zone, "ace-pilot", "duel"), Some((1, 2)));
    assert_eq!(board::rank(&mut h.zone, "bolt-pilot", "duel"), Some((2, 2)));
    assert_eq!(
        board::rank(&mut h.zone, "cy-pilot", "duel"),
        None,
        "never played"
    );
    for _ in 0..5 {
        h.duel(c, b);
    }
    // bolt lost all ten: last, behind a newly placed Cy
    assert_eq!(board::rank(&mut h.zone, "bolt-pilot", "duel"), Some((3, 3)));
    assert!(board::rank(&mut h.zone, "cy-pilot", "duel").is_some());
    let board = h.board("duel");
    let by_rating: Vec<u16> = board.iter().map(|(_, _, r)| *r).collect();
    assert!(by_rating.windows(2).all(|w| w[0] >= w[1]), "{board:?}");
    // the names as played, and the season's record
    assert!(board.iter().any(|(_, n, _)| n == "Ace-Pilot"), "{board:?}");
    h.say(b, "?mm rating");
    h.heard_has(b, "bolt-pilot in duel (season s0): rating ");
    h.say(b, "?mm rating bolt-pilot duel");
    h.heard_has(b, ", rank 3 of 3, 0-10");
    let saved = h.stored("cy-pilot", "duel").expect("saved");
    assert_eq!(
        (saved.name.as_str(), saved.wins, saved.losses, saved.draws),
        ("Cy-Pilot", 5, 0, 0)
    );
}

#[test]
fn a_draw_counts_in_the_record() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    let (id, _) = h.play(&[a, b], "duel");
    assert!(lifecycle::finish(&mut h.zone, id, None, EndReason::Decided));
    h.tick(2);
    let saved = h.stored("ace-pilot", "duel").expect("saved");
    assert_eq!((saved.wins, saved.losses, saved.draws), (0, 0, 1));
}

#[test]
fn a_new_season_empties_the_board_and_restarts_the_record() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    for _ in 0..5 {
        h.duel(a, b);
    }
    assert_eq!(h.board("duel").len(), 2);
    h.say(a, "?mm season new duel");
    assert!(h.board("duel").is_empty(), "everyone placing again");
    h.say(a, "?mm top duel");
    h.heard_has(
        a,
        "Nobody in duel has finished this season's 5 placement matches yet.",
    );
    h.duel(a, b);
    let saved = h.stored("ace-pilot", "duel").expect("saved");
    assert_eq!(
        (saved.season.as_str(), saved.games, saved.wins),
        ("s1", 1, 1)
    );
}

#[test]
fn a_monthly_season_starts_a_new_board() {
    let global = GLOBAL.replace(
        "RatingGap = 5000\n",
        "RatingGap = 5000\nMonthlySeasons = duel\n",
    );
    let mut h = H::with(&global);
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    for _ in 0..5 {
        h.duel(a, b);
    }
    assert_eq!(h.board("duel").len(), 2);
    h.clock(JAN_1);
    assert!(h.board("duel").is_empty(), "the board of 2027-01");
}

#[test]
fn decay_reaches_the_board_within_a_minute() {
    let mut h = H::new();
    h.seed(vec![seeded("ace-pilot", "duel", 800, 5)]);
    assert_eq!(h.board("duel")[0].2, 800);
    let later = DEC_1 + 30 * DAY;
    h.clock(later);
    let decayed = h.rating("ace-pilot", "duel").expect("shown");
    assert!(decayed < 800);
    assert_eq!(h.board("duel")[0].2, decayed);
}

#[test]
fn everyone_reads_the_board_and_only_staff_see_the_rest() {
    let mut h = H::with_groups(GLOBAL, PLAIN_GROUPDEF);
    h.seed(vec![seeded("ace-pilot", "duel", 800, 5)]);
    let p = h.join("moth-pilot", "duel");
    h.say(p, "?mm top duel");
    h.heard_has(p, "   1. ace-pilot 800 (5-0)");
    h.say(p, "?mm rating ace-pilot duel");
    let lines = h.heard(p);
    assert_eq!(
        lines,
        ["ace-pilot in duel (season s0): rating 800, rank 1 of 1, 5-0"],
        "no mean or uncertainty"
    );
    h.say(p, "?mm queues");
    h.heard_has(p, "The rest of ?mm is for matchmaking staff");
    h.say(p, "?mm season new duel");
    h.heard_has(p, "The rest of ?mm is for matchmaking staff");
    assert_eq!(h.board("duel").len(), 1, "no new season");
}

#[test]
fn staff_also_see_the_mean_and_uncertainty() {
    let mut h = H::new();
    h.seed(vec![seeded("ace-pilot", "duel", 800, 5)]);
    let a = h.join("ace-pilot", "duel");
    h.say(a, "?mm rating ace-pilot duel");
    h.heard_has(
        a,
        "rating 800, rank 1 of 1, 5-0; mu 21.00, sigma 2.00, 5 game(s)",
    );
}

#[test]
fn a_name_with_a_space_is_looked_up_with_or_without_a_group() {
    let mut h = H::new();
    h.seed(vec![
        seeded("Bolt Pilot", "duel", 800, 5),
        seeded("Bolt", "duel", 700, 5),
    ]);
    let a = h.join("ace-pilot", "duel");
    h.say(a, "?mm rating Bolt Pilot");
    h.heard_all(
        a,
        &[
            "Bolt Pilot in duel (season s0): rating 800, rank 1 of 2, 5-0",
            "Bolt Pilot in teams (season s0): placement, 0 of 5 played",
        ],
    );
    h.say(a, "?mm rating Bolt Pilot DUEL");
    let lines = h.heard(a);
    assert_eq!(
        lines,
        [
            "Bolt Pilot in duel (season s0): rating 800, rank 1 of 2, 5-0; mu 21.00, sigma 2.00, 5 game(s)"
        ]
    );
    // a last word no queue uses is part of the name
    h.say(a, "?mm rating Bolt Pilot nothing");
    h.heard_has(
        a,
        "Bolt Pilot nothing in duel (season s0): placement, 0 of 5 played",
    );
    h.say(a, "?mm top duel");
    h.heard_has(a, "   1. Bolt Pilot 800 (5-0)");
}

#[test]
fn a_group_alone_is_the_askers_own_rating_there() {
    let mut h = H::new();
    h.seed(vec![seeded("Bolt Pilot", "duel", 800, 5)]);
    let b = h.join("Bolt Pilot", "duel");
    h.say(b, "?mm rating duel");
    let lines = h.heard(b);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with("Bolt Pilot in duel (season s0): rating 800, rank 1 of 1"),
        "{lines:?}"
    );
    h.say(b, "?mm rating");
    h.heard_all(b, &["Bolt Pilot in duel", "Bolt Pilot in teams"]);
}

#[test]
fn a_group_spelled_two_ways_is_one_group() {
    let mut h = H::new();
    // stored under two spellings, as two queues' RatingGroup could write
    // them: the row played last is the player's rating, though the store
    // lists "Duel" before "duel"
    let older = PlayerRating {
        last_played: DEC_1 - DAY,
        ..seeded("ace-pilot", "duel", 650, 5)
    };
    h.seed(vec![older, seeded("ace-pilot", "Duel", 800, 5)]);
    assert_eq!(h.board("duel"), [(1, "ace-pilot".to_owned(), 800)]);
    assert_eq!(h.board("DUEL"), h.board("duel"));
    assert_eq!(h.rating("ace-pilot", "Duel"), Some(800));
    let a = h.join("ace-pilot", "duel");
    h.say(a, "?mm rating ace-pilot Duel");
    h.heard_has(a, "rating 800, rank 1 of 1");
}
