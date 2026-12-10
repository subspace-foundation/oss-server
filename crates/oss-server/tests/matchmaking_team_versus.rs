//! The built-in `team_versus` mode, played in a test zone through the
//! commands and death packets a classic client sends, with stub ratings that
//! record each result. Every name here is invented.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::matchmaking::lifecycle::{self, Phase};
use oss_server::modules::matchmaking::{
    self as mm, EndReason, MatchId, MatchResult, RatingChange, Ratings,
};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const GLOBAL: &str = "[Chat]\nMessageReliable = 1\nFloodLimit = 1000\nCommandLimit = 1000\n\
[Matchmaking]\nQueues = 2v2, duel, timed, endless\nArriveSeconds = 10\nReadySeconds = 10\n\
CountdownSeconds = 2\nReturnSeconds = 2\nSubPrioritySeconds = 0\n\
[Queue.2v2]\nTeams = 2\nTeamSize = 2\nArena = twos\nLives = 2\n\
[Queue.duel]\nTeams = 2\nTeamSize = 1\nArena = duel\nLives = 3\n\
[Queue.timed]\nTeams = 2\nTeamSize = 1\nArena = timed\nTimeLimitSeconds = 10\n\
[Queue.endless]\nTeams = 2\nTeamSize = 1\nArena = endless\nLives = 0\nTimeLimitSeconds = 10\n";

const GROUPDEF: &str = "[default]\ncmd_go = 1\ncmd_next = 1\ncmd_cancel = 1\ncmd_group = 1\n\
cmd_ready = 1\ncmd_return = 1\ncmd_sub = 1\ncmd_requestsub = 1\n";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn temp_zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-mmtv-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: [(&str, &str); 5] = [
        ("conf/global.conf", GLOBAL),
        (
            "conf/passwd.conf",
            "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", GROUPDEF),
        ("conf/staff.conf", ""),
        (
            "arenas/(default)/arena.conf",
            "[Misc]\nA = 1\n[Kill]\nEnterDelay = 10\n",
        ),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

/// Stub ratings: everyone 500, no changes, every result recorded.
#[derive(Default)]
struct Stub(Mutex<Vec<MatchResult>>);

impl Ratings for Stub {
    fn rating(&self, _: &mut Zone, _: &str, _: &str) -> Option<u16> {
        Some(500)
    }
    fn record(&self, _: &mut Zone, r: &MatchResult) -> Vec<RatingChange> {
        self.0.lock().expect("results").push(r.clone());
        Vec::new()
    }
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    results: Arc<Stub>,
    _dir: TempDir,
}

impl H {
    fn new() -> Self {
        let dir = temp_zone();
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.push("matchmaking");
        let mut zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        let results = Arc::new(Stub::default());
        mm::set_ratings(&mut zone, results.clone());
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            results,
            _dir: dir,
        }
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

    fn join(&mut self, name: &str, arena: &str) -> PlayerId {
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

    fn ship_freq(&self, p: PlayerId) -> (u8, u16) {
        let x = self.zone.players.get(p).expect("player");
        (x.ship.0, x.freq)
    }

    fn kill(&mut self, killer: PlayerId, killed: PlayerId) {
        let mut buf = Vec::new();
        c2s::Death {
            killer: killer.0 as i16,
            bounty: 0,
        }
        .encode(&mut buf);
        self.send(killed, &buf);
        // past Kill:EnterDelay, so the dead ship is back
        self.tick(20);
    }

    /// Everyone named searches in `queue` from `arena`, the match is made
    /// and readied, and play starts. Returns the players in team order.
    fn play(&mut self, names: &[&str], arena: &str, queue: &str) -> (MatchId, Vec<Vec<PlayerId>>) {
        let ps: Vec<PlayerId> = names.iter().map(|n| self.join(n, arena)).collect();
        for &p in &ps {
            self.say(p, &format!("?next {queue}"));
        }
        self.seconds(1);
        for &p in &ps {
            self.say(p, "?ready");
        }
        self.seconds(3);
        let id = lifecycle::match_of(&mut self.zone, ps[0]).expect("matched");
        assert_eq!(self.phase(id), Some(Phase::Playing));
        let v = lifecycle::view(&mut self.zone, id).expect("view");
        let teams = v
            .teams
            .iter()
            .map(|t| {
                t.slots
                    .iter()
                    .map(|s| {
                        *ps.iter()
                            .find(|&&p| self.zone.players.get(p).is_some_and(|x| x.name == s.name))
                            .expect("player")
                    })
                    .collect()
            })
            .collect();
        for &p in &ps {
            self.heard(p);
        }
        (id, teams)
    }

    fn phase(&mut self, id: MatchId) -> Option<Phase> {
        lifecycle::view(&mut self.zone, id).map(|v| v.phase)
    }

    fn lives(&mut self, id: MatchId, p: PlayerId) -> Option<u8> {
        let name = self.zone.players.get(p).expect("player").name.clone();
        let v = lifecycle::view(&mut self.zone, id).expect("view");
        v.teams
            .iter()
            .flat_map(|t| &t.slots)
            .find(|s| s.name == name)
            .expect("slot")
            .lives
    }

    fn scores(&mut self, id: MatchId) -> Vec<(u16, u16)> {
        let v = lifecycle::view(&mut self.zone, id).expect("view");
        v.teams.iter().map(|t| (t.freq, t.score)).collect()
    }

    fn last_result(&self) -> MatchResult {
        self.results
            .0
            .lock()
            .expect("results")
            .last()
            .cloned()
            .expect("a result")
    }
}

#[test]
fn a_two_on_two_is_played_to_the_last_team_standing() {
    let mut h = H::new();
    let (id, teams) = h.play(
        &["ash-pilot", "birch-pilot", "cedar-pilot", "dune-pilot"],
        "twos",
        "2v2",
    );
    let (a, b) = (teams[0].clone(), teams[1].clone());
    let (fa, fb) = (h.ship_freq(a[0]).1, h.ship_freq(b[0]).1);
    for &p in a.iter().chain(&b) {
        assert_eq!(h.lives(id, p), Some(2), "the queue's Lives");
    }
    assert_eq!(h.scores(id), vec![(fa, 0), (fb, 0)]);

    // team A kills b0 twice: out, to spectator, and not lagged out
    h.kill(a[0], b[0]);
    assert_eq!(h.lives(id, b[0]), Some(1));
    assert_eq!(h.scores(id), vec![(fa, 1), (fb, 0)]);
    h.kill(a[1], b[0]);
    assert_eq!(h.lives(id, b[0]), Some(0));
    assert_eq!(h.ship_freq(b[0]).0, 8, "out: in spectator");
    assert!(h.heard(b[0]).iter().any(|l| l.contains("out of lives")));
    let v = lifecycle::view(&mut h.zone, id).expect("still on");
    assert!(
        v.teams
            .iter()
            .flat_map(|t| &t.slots)
            .all(|s| !s.lagged_out && !s.sub_wanted),
        "an out player isn't a lag-out"
    );
    assert!(
        !h.heard(a[0]).iter().any(|l| l.contains("lagged out")),
        "no lag-out news"
    );

    // the out player can't fly again
    h.send(b[0], &[c2s::kind::SET_SHIP, 1]);
    assert_eq!(h.ship_freq(b[0]).0, 8);
    assert!(
        h.heard(b[0])
            .iter()
            .any(|l| l.contains("until the match ends"))
    );

    // the other team scores back
    h.kill(b[1], a[0]);
    assert_eq!(h.scores(id), vec![(fa, 2), (fb, 1)]);
    assert_eq!(h.lives(id, a[0]), Some(1));

    // b1 goes the same way: team A is the last standing
    h.kill(a[0], b[1]);
    h.kill(a[1], b[1]);
    assert_eq!(lifecycle::matches(&mut h.zone), Vec::<MatchId>::new());
    let r = h.last_result();
    assert_eq!(
        (r.id, r.winner, r.reason, r.rated),
        (id, Some(fa), EndReason::Decided, true)
    );
    assert_eq!(r.teams.len(), 2);
}

#[test]
fn a_team_kill_costs_a_life_and_scores_nothing() {
    let mut h = H::new();
    let (id, teams) = h.play(
        &["ash-pilot", "birch-pilot", "cedar-pilot", "dune-pilot"],
        "twos",
        "2v2",
    );
    let fa = h.ship_freq(teams[0][0]).1;
    let fb = h.ship_freq(teams[1][0]).1;
    h.kill(teams[0][0], teams[0][1]);
    assert_eq!(h.lives(id, teams[0][1]), Some(1));
    assert_eq!(h.scores(id), vec![(fa, 0), (fb, 0)]);
}

#[test]
fn kills_from_outside_the_match_do_not_count() {
    let mut h = H::new();
    let (id, teams) = h.play(&["ash-pilot", "birch-pilot"], "duel", "duel");
    let stranger = h.join("elm-pilot", "duel");
    h.send(stranger, &[c2s::kind::SET_SHIP, 0]);
    h.kill(stranger, teams[0][0]);
    assert_eq!(h.lives(id, teams[0][0]), Some(3));
}

#[test]
fn time_runs_out_and_the_higher_score_wins() {
    let mut h = H::new();
    let (id, teams) = h.play(&["ash-pilot", "birch-pilot"], "timed", "timed");
    let fa = h.ship_freq(teams[0][0]).1;
    assert_eq!(h.lives(id, teams[0][0]), Some(3), "the default Lives");
    h.kill(teams[0][0], teams[1][0]);
    h.seconds(11);
    assert!(lifecycle::matches(&mut h.zone).is_empty());
    let r = h.last_result();
    assert_eq!(
        (r.id, r.winner, r.reason, r.rated),
        (id, Some(fa), EndReason::TimeLimit, true)
    );
}

#[test]
fn level_scores_at_the_time_limit_are_a_draw() {
    let mut h = H::new();
    let (id, teams) = h.play(&["ash-pilot", "birch-pilot"], "timed", "timed");
    h.kill(teams[0][0], teams[1][0]);
    h.kill(teams[1][0], teams[0][0]);
    h.seconds(11);
    let r = h.last_result();
    assert_eq!(
        (r.id, r.winner, r.reason, r.rated),
        (id, None, EndReason::TimeLimit, false)
    );
}

#[test]
fn with_no_life_limit_no_one_is_put_out() {
    let mut h = H::new();
    let (id, teams) = h.play(&["ash-pilot", "birch-pilot"], "endless", "endless");
    assert_eq!(h.lives(id, teams[1][0]), None);
    for _ in 0..5 {
        h.kill(teams[0][0], teams[1][0]);
    }
    assert_eq!(h.ship_freq(teams[1][0]).0, 0, "still flying");
    assert_eq!(h.phase(id), Some(Phase::Playing));
    assert_eq!(h.scores(id)[0].1, 5);
}

#[test]
fn a_substitute_takes_over_the_lives_left() {
    let mut h = H::new();
    let (id, teams) = h.play(&["ash-pilot", "birch-pilot"], "duel", "duel");
    let (a, b) = (teams[0][0], teams[1][0]);
    h.kill(a, b);
    assert_eq!(h.lives(id, b), Some(2));
    let sub = h.join("fern-pilot", "duel");
    h.say(b, "?requestsub");
    h.say(sub, "?sub");
    assert_eq!(lifecycle::match_of(&mut h.zone, sub), Some(id));
    assert_eq!(h.lives(id, sub), Some(2));
    h.kill(a, sub);
    h.kill(a, sub);
    let r = h.last_result();
    assert_eq!((r.id, r.reason), (id, EndReason::Decided));
}

#[test]
fn an_out_player_cannot_hand_their_slot_to_a_sub() {
    let mut h = H::new();
    let (id, teams) = h.play(
        &["ash-pilot", "birch-pilot", "cedar-pilot", "dune-pilot"],
        "twos",
        "2v2",
    );
    let (a, b) = (teams[0].clone(), teams[1].clone());
    h.kill(a[0], b[0]);
    h.kill(a[0], b[0]);
    assert_eq!(h.lives(id, b[0]), Some(0));
    h.heard(b[0]);
    h.say(b[0], "?requestsub");
    assert!(
        h.heard(b[0]).iter().any(|l| l.contains("out of lives")),
        "refused"
    );
    let v = lifecycle::view(&mut h.zone, id).expect("view");
    assert!(v.teams.iter().flat_map(|t| &t.slots).all(|s| !s.sub_wanted));
    let sub = h.join("fern-pilot", "twos");
    h.say(sub, "?sub");
    assert_eq!(lifecycle::match_of(&mut h.zone, sub), None);
    // the team still falls when its last player does
    h.kill(a[0], b[1]);
    h.kill(a[0], b[1]);
    let r = h.last_result();
    assert_eq!(
        (r.id, r.winner, r.reason),
        (id, Some(h.ship_freq(a[0]).1), EndReason::Decided)
    );
}

#[test]
fn two_open_slots_on_one_team_each_keep_their_own_lives() {
    let mut h = H::new();
    let (id, teams) = h.play(
        &["ash-pilot", "birch-pilot", "cedar-pilot", "dune-pilot"],
        "twos",
        "2v2",
    );
    let (a, b) = (teams[0].clone(), teams[1].clone());
    let fa = h.ship_freq(a[0]).1;
    h.kill(a[0], b[0]);
    assert_eq!((h.lives(id, b[0]), h.lives(id, b[1])), (Some(1), Some(2)));
    // both leave and don't return: two slots open on one team at once
    core_mod::kick(&mut h.zone, b[0]);
    core_mod::kick(&mut h.zone, b[1]);
    h.seconds(3);
    let v = lifecycle::view(&mut h.zone, id).expect("still on");
    assert_eq!(
        v.teams
            .iter()
            .flat_map(|t| &t.slots)
            .filter(|s| s.sub_wanted)
            .count(),
        2
    );
    let s1 = h.join("fern-pilot", "twos");
    let s2 = h.join("gale-pilot", "twos");
    h.say(s1, "?sub");
    h.say(s2, "?sub");
    assert_eq!(lifecycle::match_of(&mut h.zone, s1), Some(id));
    assert_eq!(lifecycle::match_of(&mut h.zone, s2), Some(id));
    let mut lives = [h.lives(id, s1), h.lives(id, s2)];
    lives.sort();
    assert_eq!(lives, [Some(1), Some(2)], "each slot's own lives");
    // three deaths between them knock the team out: no stale names linger
    for _ in 0..3 {
        let target = if h.lives(id, s1) != Some(0) { s1 } else { s2 };
        h.kill(a[0], target);
    }
    let r = h.last_result();
    assert_eq!(
        (r.id, r.winner, r.reason),
        (id, Some(fa), EndReason::Decided)
    );
}
