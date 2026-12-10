//! The `matchmaking` module's core, through the commands classic clients
//! type: queues, groups, the match phases, lag-outs and substitutes. A stub
//! game mode stands in for a real one. Every name here is invented.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login, SetFreq, SetShip};
use oss_proto::common::chat_type;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::matchmaking::lifecycle::{self, Phase};
use oss_server::modules::matchmaking::queue::{self, QueueState};
use oss_server::modules::matchmaking::{
    self as mm, EndReason, Events, HoldKind, Holds, MatchEnd, MatchId, MatchInfo, MatchResult,
    Mode, RatingChange, Ratings, Status,
};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const GLOBAL: &str = "[Chat]\nMessageReliable = 1\n\
[Matchmaking]\nQueues = duel, 2v2, squads, timed\nArriveSeconds = 10\nReadySeconds = 10\n\
CountdownSeconds = 2\nReturnSeconds = 5\nInviteSeconds = 20\nSubPrioritySeconds = 0\n\
[Queue.duel]\nDescription = One on one.\nTeams = 2\nTeamSize = 1\nArena = duel\nMode = stub\n\
[Queue.2v2]\nTeams = 2\nTeamSize = 2\nArena = twos\nTimeLimitSeconds = 60\n\
[Queue.squads]\nTeams = 2\nTeamSize = 2\nSolo = 0\nArena = squads\nMode = stub\n\
[Queue.timed]\nTeams = 2\nTeamSize = 1\nArena = timed\nMode = stub\nTimeLimitSeconds = 20\n";

const GROUPDEF: &str = "[default]\ncmd_go = 1\ncmd_next = 1\ncmd_cancel = 1\ncmd_group = 1\n\
cmd_ready = 1\ncmd_return = 1\ncmd_sub = 1\ncmd_requestsub = 1\ncmd_mm = 1\n\
matchmaking_admin = 1\n";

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
    let dir = std::env::temp_dir().join(format!("oss-mm-{}-{nanos}-{n}", std::process::id()));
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

/// What the stub mode, ratings, holds and listener saw.
#[derive(Default)]
struct Seen {
    started: Vec<MatchInfo>,
    returned: Vec<(MatchId, PlayerId)>,
    subbed: Vec<(MatchId, u16, String, PlayerId)>,
    ended: Vec<MatchId>,
    results: Vec<MatchResult>,
    holds: Vec<(String, HoldKind)>,
    ends: Vec<MatchEnd>,
    lagged: Vec<(MatchId, u16, String)>,
    opened: Vec<(MatchId, u16, String)>,
    /// The frequency the stub mode names the winner when time runs out.
    tiebreak: Option<u16>,
    /// Players whose chat lines a pack would show instead.
    quiet: Vec<String>,
}

type Log = Arc<Mutex<Seen>>;

struct Stub(Log);

impl Mode for Stub {
    fn start(&self, _: &mut Zone, m: &MatchInfo) {
        self.0.lock().expect("log").started.push(m.clone());
    }
    fn returned(&self, _: &mut Zone, id: MatchId, p: PlayerId) {
        self.0.lock().expect("log").returned.push((id, p));
    }
    fn subbed(&self, _: &mut Zone, id: MatchId, freq: u16, replaced: &str, p: PlayerId) {
        self.0
            .lock()
            .expect("log")
            .subbed
            .push((id, freq, replaced.to_owned(), p));
    }
    fn ended(&self, _: &mut Zone, id: MatchId) {
        self.0.lock().expect("log").ended.push(id);
    }
    fn lagged_out(&self, _: &mut Zone, id: MatchId, freq: u16, name: &str) {
        self.0
            .lock()
            .expect("log")
            .lagged
            .push((id, freq, name.to_owned()));
    }
    fn slot_opened(&self, _: &mut Zone, id: MatchId, freq: u16, name: &str) {
        self.0
            .lock()
            .expect("log")
            .opened
            .push((id, freq, name.to_owned()));
    }
    fn time_up(&self, zone: &mut Zone, id: MatchId) {
        let tiebreak = self.0.lock().expect("log").tiebreak;
        if let Some(f) = tiebreak {
            lifecycle::finish(zone, id, Some(f), EndReason::TimeLimit);
        }
    }
}

struct Rec(Log, u32);

impl Ratings for Rec {
    fn rating(&self, _: &mut Zone, _: &str, _: &str) -> Option<u16> {
        Some(500)
    }
    fn record(&self, _: &mut Zone, r: &MatchResult) -> Vec<RatingChange> {
        self.0.lock().expect("log").results.push(r.clone());
        r.teams
            .iter()
            .flat_map(|(f, ps)| ps.iter().map(|p| (p.name.clone(), *f, 7)))
            .collect()
    }
}

impl Holds for Rec {
    fn hold_left(&self, _: &mut Zone, name: &str) -> u32 {
        if name == "held-pilot" { self.1 } else { 0 }
    }
    fn record(&self, _: &mut Zone, name: &str, kind: HoldKind) {
        self.0
            .lock()
            .expect("log")
            .holds
            .push((name.to_owned(), kind));
    }
}

impl Events for Rec {
    fn match_ended(&self, _: &mut Zone, end: &MatchEnd) {
        self.0.lock().expect("log").ends.push(end.clone());
    }
    fn quiet(&self, zone: &mut Zone, p: PlayerId) -> bool {
        let Some(name) = zone.players.get(p).map(|x| x.name.clone()) else {
            return false;
        };
        self.0.lock().expect("log").quiet.contains(&name)
    }
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    log: Log,
    _dir: TempDir,
}

impl H {
    fn new() -> Self {
        Self::with(GLOBAL)
    }

    fn with(global: &str) -> Self {
        Self::build(global, GROUPDEF)
    }

    fn build(global: &str, groupdef: &str) -> Self {
        let dir = temp_zone(global, groupdef);
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.push("matchmaking");
        let mut zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        let log: Log = Arc::default();
        assert!(mm::register_mode(
            &mut zone,
            "stub",
            Arc::new(Stub(log.clone()))
        ));
        let rec = Arc::new(Rec(log.clone(), 90));
        mm::set_ratings(&mut zone, rec.clone());
        mm::set_holds(&mut zone, rec.clone());
        mm::add_events(&mut zone, rec);
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            log,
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

    /// Enters (or moves to) `arena`.
    fn go(&mut self, p: PlayerId, arena: &str) {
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
        assert_eq!(self.arena(p).as_deref(), Some(arena));
    }

    fn join(&mut self, name: &str, arena: &str) -> PlayerId {
        let p = self.login(name);
        self.go(p, arena);
        self.lo.take(p);
        p
    }

    fn arena(&self, p: PlayerId) -> Option<String> {
        let a = self.zone.players.get(p)?.arena?;
        Some(self.zone.arenas.get(a)?.name.clone())
    }

    fn ship_freq(&self, p: PlayerId) -> (u8, u16) {
        let x = self.zone.players.get(p).expect("player");
        (x.ship.0, x.freq)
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

    fn ship(&mut self, p: PlayerId, ship: u8) {
        let mut buf = Vec::new();
        SetShip { ship }.encode(&mut buf);
        self.send(p, &buf);
    }

    /// Every chat line `p` was sent since the last call.
    fn heard(&mut self, p: PlayerId) -> Vec<String> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
            .filter_map(|(d, _)| S2CChat::decode(&d).ok())
            .map(|c| String::from_utf8_lossy(&c.0.text).into_owned())
            .collect()
    }

    fn heard_has(&mut self, p: PlayerId, what: &str) -> bool {
        let lines = self.heard(p);
        let ok = lines.iter().any(|l| l.contains(what));
        assert!(ok, "{what:?} not in {lines:?}");
        ok
    }

    fn state(&mut self, p: PlayerId, queue: &str) -> QueueState {
        let (v, _) = queue::view(&mut self.zone, p);
        v.into_iter()
            .find(|q| q.name == queue)
            .map(|q| q.state)
            .expect("queue")
    }

    fn the_match(&mut self) -> MatchId {
        let ids = lifecycle::matches(&mut self.zone);
        assert_eq!(ids.len(), 1, "one match");
        ids[0]
    }

    fn phase(&mut self, id: MatchId) -> Option<Phase> {
        lifecycle::view(&mut self.zone, id).map(|v| v.phase)
    }

    /// Two players matched in `duel` and taken to play.
    fn duel(&mut self) -> (PlayerId, PlayerId, MatchId) {
        let a = self.join("ace-pilot", "duel");
        let b = self.join("bolt-pilot", "duel");
        self.say(a, "?next duel");
        self.say(b, "?next duel");
        self.seconds(1);
        let id = self.the_match();
        self.say(a, "?ready");
        self.say(b, "?ready");
        self.seconds(3);
        assert_eq!(self.phase(id), Some(Phase::Playing));
        self.heard(a);
        self.heard(b);
        (a, b, id)
    }
}

#[test]
fn two_players_queue_ready_play_and_finish() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    h.say(a, "?next duel");
    assert!(h.heard_has(a, "Searching for a duel match"));
    assert_eq!(h.state(a, "duel"), QueueState::Searching);
    h.say(b, "?next duel");
    h.seconds(1);

    let id = h.the_match();
    assert_eq!(
        h.phase(id),
        Some(Phase::ReadyCheck),
        "both were in the arena already"
    );
    assert_eq!(h.ship_freq(a), (0, 100));
    assert_eq!(h.ship_freq(b), (0, 101));
    assert!(h.heard_has(a, "Ready check"));
    assert_eq!(h.state(a, "duel"), QueueState::Playing);

    h.say(a, "?ready");
    assert_eq!(h.phase(id), Some(Phase::ReadyCheck));
    h.say(b, "?ready");
    assert_eq!(h.phase(id), Some(Phase::Countdown));
    h.seconds(3);
    assert_eq!(h.phase(id), Some(Phase::Playing));
    {
        let log = h.log.lock().expect("log");
        assert_eq!(log.started.len(), 1);
        let m = &log.started[0];
        assert_eq!((m.id, m.queue.as_str()), (id, "duel"));
        assert_eq!(m.teams.len(), 2);
        assert_eq!((m.teams[0].freq, &m.teams[0].players), (100, &vec![a]));
        assert_eq!((m.teams[1].freq, &m.teams[1].players), (101, &vec![b]));
    }

    h.seconds(4);
    assert!(lifecycle::finish(
        &mut h.zone,
        id,
        Some(100),
        EndReason::Decided
    ));
    assert!(
        !lifecycle::finish(&mut h.zone, id, Some(100), EndReason::Decided),
        "once"
    );
    h.tick(2);
    assert!(h.heard_has(a, "freq 100 won"));
    assert!(lifecycle::matches(&mut h.zone).is_empty());
    assert_eq!(h.state(a, "duel"), QueueState::None);
    let log = h.log.lock().expect("log");
    assert_eq!(log.ended, vec![id]);
    let r = &log.results[0];
    assert!(r.rated);
    assert_eq!(r.winner, Some(100));
    assert_eq!(r.teams[0].1[0].name, "ace-pilot");
    assert!(r.teams[0].1[0].ticks >= 400, "played about 4 s");
    let end = log.ends.last().expect("an end");
    assert_eq!(end.winner, Some(100));
    assert_eq!(end.changes.len(), 2, "the ratings' changes are passed on");
}

#[test]
fn next_with_no_queue_uses_this_arena_and_a_match_ends_other_searches() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    h.say(a, "?next");
    assert_eq!(h.state(a, "duel"), QueueState::Searching);
    h.say(a, "?next 2v2");
    assert_eq!(
        h.state(a, "2v2"),
        QueueState::Searching,
        "several queues at once"
    );
    h.say(a, "?next duel");
    assert!(h.heard_has(a, "Already searching"));

    let b = h.join("bolt-pilot", "duel");
    h.say(b, "?next duel");
    h.seconds(1);
    h.the_match();
    assert_eq!(
        h.state(a, "2v2"),
        QueueState::None,
        "matched: out of the other queue"
    );

    let c = h.join("comet-pilot", "lobby");
    h.say(c, "?next");
    assert!(h.heard_has(c, "Queues: duel, 2v2, squads"));
    h.say(c, "?next nowhere");
    assert!(h.heard_has(c, "No queue named nowhere"));
}

#[test]
fn cancel_stops_searching() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    h.say(a, "?cancel");
    assert!(h.heard_has(a, "aren't searching"));
    h.say(a, "?next duel,2v2");
    h.say(a, "?cancel 2v2");
    assert_eq!(h.state(a, "2v2"), QueueState::None);
    assert_eq!(h.state(a, "duel"), QueueState::Searching);
    let out = queue::leave(&mut h.zone, a, None);
    assert_eq!(out.status, Status::Ok);
    assert_eq!(h.state(a, "duel"), QueueState::None);
}

#[test]
fn a_held_player_cannot_search() {
    let mut h = H::new();
    let p = h.join("held-pilot", "duel");
    let out = queue::join(&mut h.zone, p, "duel");
    assert_eq!(out.status, Status::Hold);
    assert!(out.message.contains("1:30"), "{}", out.message);
}

#[test]
fn players_elsewhere_are_told_where_to_go_and_placed_when_they_arrive() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "lobby");
    let b = h.join("bolt-pilot", "lobby");
    h.say(a, "?next duel");
    h.say(b, "?next duel");
    h.seconds(1);
    let id = h.the_match();
    assert!(h.heard_has(a, "?go duel"));
    assert_eq!(h.phase(id), Some(Phase::Arriving));
    h.go(a, "duel");
    h.seconds(1);
    assert_eq!(h.ship_freq(a), (0, 100));
    assert_eq!(h.phase(id), Some(Phase::Arriving));
    h.go(b, "duel");
    h.seconds(1);
    assert_eq!(h.phase(id), Some(Phase::ReadyCheck));
}

#[test]
fn whoever_does_not_arrive_is_held_and_the_rest_go_back_to_their_places() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "lobby");
    h.say(a, "?next duel");
    let since = h.t;
    h.say(b, "?next duel");
    h.seconds(1);
    let id = h.the_match();
    h.seconds(11);
    assert_eq!(h.phase(id), None, "the match fell through");
    assert!(h.heard_has(a, "bolt-pilot didn't arrive in time"));
    assert_eq!(h.state(a, "duel"), QueueState::Searching);
    assert_eq!(h.state(b, "duel"), QueueState::None);
    let (v, _) = queue::view(&mut h.zone, a);
    let wait = v[0].wait as u64;
    assert!(
        wait * 100 + 100 >= h.t - since,
        "kept its place: waited {wait} s"
    );
    assert_eq!(h.ship_freq(a).0, 8, "back to spectator");
    let log = h.log.lock().expect("log");
    assert_eq!(
        log.holds,
        vec![("bolt-pilot".to_owned(), HoldKind::NotReady)]
    );
    assert_eq!(
        log.ends.last().map(|e| e.reason),
        Some(EndReason::Cancelled)
    );
    assert!(log.started.is_empty());
}

#[test]
fn whoever_does_not_ready_is_held() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    h.say(a, "?next duel");
    h.say(b, "?next duel");
    h.seconds(1);
    h.say(b, "?ready");
    h.say(b, "?ready");
    assert!(h.heard_has(b, "You're not ready"), "?ready toggles");
    h.say(a, "?ready on");
    h.seconds(11);
    assert!(lifecycle::matches(&mut h.zone).is_empty());
    assert_eq!(h.state(a, "duel"), QueueState::Searching);
    assert_eq!(h.state(b, "duel"), QueueState::None);
    let log = h.log.lock().expect("log");
    assert_eq!(
        log.holds,
        vec![("bolt-pilot".to_owned(), HoldKind::NotReady)]
    );
}

#[test]
fn ready_outside_a_ready_check_is_no_match() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    assert_eq!(
        lifecycle::set_ready(&mut h.zone, a, true).status,
        Status::NoMatch
    );
}

#[test]
fn leaving_the_arena_before_the_start_cancels_the_match() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    h.say(a, "?next duel");
    h.say(b, "?next duel");
    h.seconds(1);
    h.go(b, "lobby");
    assert!(lifecycle::matches(&mut h.zone).is_empty());
    assert!(h.heard_has(a, "bolt-pilot left before the start"));
    assert_eq!(h.state(a, "duel"), QueueState::Searching);
}

#[test]
fn groups_search_and_play_as_one_team() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "squads");
    let b = h.join("bolt-pilot", "squads");
    let c = h.join("comet-pilot", "squads");
    let d = h.join("dart-pilot", "squads");

    h.say(a, "?next squads");
    assert!(h.heard_has(a, "for groups only"));
    h.say(a, "?group invite bolt-pilot");
    assert!(h.heard_has(b, "?group accept ace-pilot"));
    h.say(b, "?group accept ace-pilot");
    assert!(h.heard_has(a, "bolt-pilot joined your group"));
    h.say(b, "?group invite comet-pilot");
    assert!(h.heard_has(b, "Only your group's leader invites"));
    h.say(c, "?group invite dart-pilot");
    h.say(d, "?group accept comet-pilot");

    h.say(b, "?next squads");
    assert!(h.heard_has(a, "started your group's search"));
    assert_eq!(h.state(a, "squads"), QueueState::Searching);
    h.say(a, "?next duel");
    assert!(h.heard_has(a, "larger than a duel team"));
    h.say(d, "?next squads");
    h.seconds(1);

    let id = h.the_match();
    let v = lifecycle::view(&mut h.zone, id).expect("view");
    let team = |n: &str| {
        v.teams
            .iter()
            .position(|t| t.slots.iter().any(|s| s.name == n))
            .expect("on a team")
    };
    assert_eq!(team("ace-pilot"), team("bolt-pilot"));
    assert_eq!(team("comet-pilot"), team("dart-pilot"));
    assert_ne!(team("ace-pilot"), team("comet-pilot"));
}

#[test]
fn a_group_that_changes_stops_searching() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "squads");
    let b = h.join("bolt-pilot", "squads");
    h.say(a, "?group invite bolt-pilot");
    h.say(b, "?group accept ace-pilot");
    h.say(a, "?next squads");
    h.say(b, "?group leave");
    assert!(h.heard_has(a, "its search stopped"));
    assert_eq!(h.state(a, "squads"), QueueState::None);
    assert_eq!(
        oss_server::modules::matchmaking::group::of(&mut h.zone, a),
        None
    );
}

#[test]
fn group_invites_lapse_and_can_be_declined() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "squads");
    let b = h.join("bolt-pilot", "squads");
    h.say(a, "?group invite bolt-pilot");
    h.say(b, "?group decline ace-pilot");
    assert!(h.heard_has(a, "declined"));
    h.say(a, "?group invite bolt-pilot");
    h.seconds(21);
    h.say(b, "?group accept ace-pilot");
    assert!(h.heard_has(b, "No invite from ace-pilot"));
    h.say(a, "?group invite nobody-here");
    assert!(h.heard_has(a, "No player named nobody-here"));
}

#[test]
fn a_lagged_out_player_returns_to_their_slot() {
    let mut h = H::new();
    let (a, b, id) = h.duel();
    h.ship(a, 8);
    assert!(h.heard_has(b, "ace-pilot lagged out"));
    let v = lifecycle::view(&mut h.zone, id).expect("view");
    assert!(v.teams[0].slots[0].lagged_out);
    h.seconds(2);
    h.say(a, "?return");
    assert!(h.heard_has(a, "Welcome back"));
    assert_eq!(h.ship_freq(a), (0, 100));
    let v = lifecycle::view(&mut h.zone, id).expect("view");
    assert!(!v.teams[0].slots[0].lagged_out);
    assert_eq!(v.teams[0].slots[0].lagouts, 1);
    assert_eq!(h.log.lock().expect("log").returned, vec![(id, a)]);
}

#[test]
fn a_slot_opens_for_a_sub_when_its_player_does_not_return() {
    let mut h = H::new();
    let (a, b, id) = h.duel();
    let c = h.join("comet-pilot", "duel");
    core_mod::kick(&mut h.zone, a);
    h.seconds(1);
    h.say(c, "?sub");
    assert!(h.heard_has(c, "No open slot"), "not open yet");
    h.seconds(5);
    assert!(h.heard_has(c, "?sub to take it"));
    assert!(
        !h.heard(b).iter().any(|l| l.contains("?sub")),
        "the match's own players aren't offered it"
    );
    h.say(c, "?sub");
    assert!(h.heard_has(c, "took the open slot on freq 100"));
    assert_eq!(h.ship_freq(c), (0, 100));
    {
        let log = h.log.lock().expect("log");
        assert_eq!(
            log.holds,
            vec![("ace-pilot".to_owned(), HoldKind::Left { decided: false })]
        );
        assert_eq!(log.subbed, vec![(id, 100, "ace-pilot".to_owned(), c)]);
    }
    assert!(lifecycle::finish(
        &mut h.zone,
        id,
        Some(101),
        EndReason::Decided
    ));
    let log = h.log.lock().expect("log");
    let team0: Vec<&str> = log.results[0].teams[0]
        .1
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(
        team0,
        vec!["comet-pilot", "ace-pilot"],
        "both count, by time played"
    );
}

#[test]
fn request_sub_keeps_the_player_in_until_a_sub_comes() {
    let mut h = H::new();
    let (a, b, id) = h.duel();
    let c = h.join("comet-pilot", "duel");
    h.say(a, "?requestsub");
    assert!(h.heard_has(a, "Play on until one takes it"));
    assert!(h.heard_has(c, "?sub to take it"));
    assert_eq!(h.ship_freq(a), (0, 100), "still playing");
    let v = lifecycle::view(&mut h.zone, id).expect("view");
    assert!(v.teams[0].slots[0].sub_wanted);
    assert_eq!(v.teams[0].slots[0].name, "ace-pilot");
    h.say(a, "?requestsub");
    assert!(h.heard_has(a, "already offered"));
    h.seconds(3);
    h.say(c, "?sub");
    assert!(h.heard_has(a, "comet-pilot took your slot"));
    assert_eq!(h.ship_freq(a).0, 8);
    assert_eq!(h.ship_freq(c), (0, 100));
    {
        let log = h.log.lock().expect("log");
        assert!(log.holds.is_empty(), "no hold for asking");
        assert_eq!(log.opened, vec![(id, 100, "ace-pilot".to_owned())]);
    }
    // the requester can't come straight back in, and counts once
    h.say(b, "?requestsub");
    h.say(a, "?sub");
    assert!(h.heard_has(a, &format!("already played in match {id}")));
    assert!(lifecycle::finish(
        &mut h.zone,
        id,
        Some(100),
        EndReason::Decided
    ));
    let log = h.log.lock().expect("log");
    let names: Vec<&str> = log.results[0]
        .teams
        .iter()
        .flat_map(|(_, ps)| ps.iter().map(|p| p.name.as_str()))
        .collect();
    assert_eq!(names, vec!["comet-pilot", "ace-pilot", "bolt-pilot"]);
}

#[test]
fn request_sub_does_not_dodge_a_hold() {
    let mut h = H::new();
    let (a, _b, _id) = h.duel();
    // lagged out in spectator: refused
    h.ship(a, 8);
    h.say(a, "?requestsub");
    assert!(h.heard_has(a, "You've lagged out"));
    h.say(a, "?return");
    // asked, then left: their time to return runs out and they are held
    h.say(a, "?requestsub");
    h.go(a, "lobby");
    h.seconds(6);
    let log = h.log.lock().expect("log");
    assert_eq!(
        log.holds,
        vec![("ace-pilot".to_owned(), HoldKind::Left { decided: false })]
    );
}

#[test]
fn leaving_the_zone_ends_searches_and_groups() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "squads");
    let b = h.join("bolt-pilot", "squads");
    h.say(a, "?group invite bolt-pilot");
    h.say(b, "?group accept ace-pilot");
    h.say(a, "?next squads");
    h.say(a, "?next 2v2");
    core_mod::kick(&mut h.zone, b);
    h.seconds(1);
    assert_eq!(h.state(a, "squads"), QueueState::None);
    assert_eq!(h.state(a, "2v2"), QueueState::None);
    assert_eq!(
        oss_server::modules::matchmaking::group::of(&mut h.zone, a),
        None
    );
}

#[test]
fn the_time_limit_ends_an_unfinished_match_unrated() {
    let mut h = H::new();
    let ps: Vec<PlayerId> = ["ace-pilot", "bolt-pilot", "comet-pilot", "dart-pilot"]
        .iter()
        .map(|n| h.join(n, "twos"))
        .collect();
    for &p in &ps {
        h.say(p, "?next 2v2");
    }
    h.seconds(1);
    let id = h.the_match();
    for &p in &ps {
        h.say(p, "?ready");
    }
    h.seconds(3);
    assert_eq!(h.phase(id), Some(Phase::Playing), "team_versus plays it");
    h.seconds(59);
    assert_eq!(h.phase(id), Some(Phase::Playing));
    h.seconds(2);
    assert_eq!(h.phase(id), None);
    assert!(h.heard_has(ps[0], "time limit ran out. Not rated"));
    let log = h.log.lock().expect("log");
    let r = log.results.last().expect("recorded");
    assert!(!r.rated);
    assert_eq!(r.reason, EndReason::TimeLimit);
}

#[test]
fn staff_see_the_queues_and_can_cancel_a_match() {
    let mut h = H::new();
    let (a, _b, id) = h.duel();
    h.say(a, "?mm queues");
    assert!(h.heard_has(a, "duel: 2x1 in duel, mode stub, 0 searching, 1 match(es)"));
    h.say(a, &format!("?mm cancel {id}"));
    assert!(lifecycle::matches(&mut h.zone).is_empty());
    let log = h.log.lock().expect("log");
    assert!(!log.results.last().expect("recorded").rated);
    assert_eq!(log.ended, vec![id]);
}

#[test]
fn a_queue_whose_mode_is_missing_refuses_joins_and_bad_queues_are_skipped() {
    let mut h = H::with(
        "[Matchmaking]\nQueues = ok, nomode, toolarge, waytoolongqueuename\n\
         [Queue.ok]\nMode = stub\n[Queue.nomode]\nMode = absent\n\
         [Queue.toolarge]\nTeams = 4\nTeamSize = 8\n",
    );
    let names: Vec<String> = queue::queues(&mut h.zone)
        .into_iter()
        .map(|q| q.name)
        .collect();
    assert_eq!(names, vec!["ok", "nomode"]);
    let a = h.join("ace-pilot", "ok");
    assert_eq!(
        queue::join(&mut h.zone, a, "nomode").status,
        Status::Refused
    );
    assert_eq!(queue::join(&mut h.zone, a, "ok").status, Status::Ok);
}

#[test]
fn matches_in_one_arena_use_their_own_frequencies() {
    let mut h = H::new();
    let ps: Vec<PlayerId> = ["ace-pilot", "bolt-pilot", "comet-pilot", "dart-pilot"]
        .iter()
        .map(|n| h.join(n, "duel"))
        .collect();
    for &p in &ps {
        h.say(p, "?next duel");
    }
    h.seconds(1);
    assert_eq!(lifecycle::matches(&mut h.zone).len(), 2);
    let mut freqs: Vec<u16> = ps.iter().map(|&p| h.ship_freq(p).1).collect();
    freqs.sort();
    assert_eq!(freqs, vec![100, 101, 102, 103]);
}

/// Every player named searches in `queue` from `arena`, and the matches
/// made from them are readied and started.
fn play(h: &mut H, names: &[&str], arena: &str, queue: &str) -> Vec<PlayerId> {
    let ps: Vec<PlayerId> = names.iter().map(|n| h.join(n, arena)).collect();
    for &p in &ps {
        h.say(p, &format!("?next {queue}"));
    }
    h.seconds(1);
    for &p in &ps {
        h.say(p, "?ready");
    }
    h.seconds(3);
    for &p in &ps {
        h.heard(p);
    }
    ps
}

#[test]
fn no_player_is_in_two_matches() {
    let mut h = H::new();
    let ps = play(
        &mut h,
        &["ace-pilot", "bolt-pilot", "comet-pilot", "dart-pilot"],
        "duel",
        "duel",
    );
    let ids = lifecycle::matches(&mut h.zone);
    assert_eq!(ids.len(), 2);
    let (a, d) = (ps[0], ps[3]);
    let x = lifecycle::match_of(&mut h.zone, a).expect("in a match");
    // ace lags out of their match, comes back to the arena, and tries the
    // other match's open slot
    h.go(a, "lobby");
    h.go(a, "duel");
    h.say(d, "?requestsub");
    h.say(a, "?sub");
    assert!(h.heard_has(a, "match to ?return to"));
    assert_eq!(lifecycle::match_of(&mut h.zone, a), None);
    h.say(a, "?return");
    assert!(h.heard_has(a, "Welcome back"));
    assert_eq!(lifecycle::match_of(&mut h.zone, a), Some(x));
    let log = h.log.lock().expect("log");
    assert_eq!(log.lagged, vec![(x, 100, "ace-pilot".to_owned())]);
}

#[test]
fn a_sub_keeps_their_place_in_other_queues() {
    let mut h = H::new();
    let (_a, b, id) = h.duel();
    let c = h.join("comet-pilot", "duel");
    h.say(c, "?next 2v2");
    h.seconds(2);
    h.say(b, "?requestsub");
    h.say(c, "?sub");
    assert_eq!(lifecycle::match_of(&mut h.zone, c), Some(id));
    assert_eq!(h.state(c, "2v2"), QueueState::Searching, "kept their place");
    assert_eq!(h.state(c, "duel"), QueueState::Playing);
    // while they play, the queue doesn't match them
    for n in ["dart-pilot", "echo-pilot", "flint-pilot"] {
        let p = h.join(n, "twos");
        h.say(p, "?next 2v2");
    }
    h.seconds(2);
    assert_eq!(lifecycle::matches(&mut h.zone), vec![id]);
    // once free, they are matched from their old place
    assert!(lifecycle::finish(
        &mut h.zone,
        id,
        Some(100),
        EndReason::Decided
    ));
    h.seconds(1);
    let next = lifecycle::match_of(&mut h.zone, c).expect("matched");
    let kind = lifecycle::view(&mut h.zone, next).map(|v| v.match_type);
    assert_eq!(kind.as_deref(), Some("2v2"));
}

#[test]
fn mm_needs_the_admin_capability() {
    let plain = GROUPDEF.replace("matchmaking_admin = 1\n", "");
    let mut h = H::build(GLOBAL, &plain);
    let a = h.join("ace-pilot", "duel");
    h.say(a, "?mm queues");
    assert!(h.heard_has(a, "matchmaking_admin"));
    assert!(lifecycle::matches(&mut h.zone).is_empty());
}

#[test]
fn modules_add_mm_subcommands() {
    let mut h = H::new();
    let ping: mm::MmCommand = Arc::new(|z: &mut Zone, p: PlayerId, rest: &str| {
        oss_server::modules::chat::message(z, p, &format!("pong {rest}"));
    });
    assert!(mm::register_mm_command(
        &mut h.zone,
        "ping",
        "<word>",
        ping.clone()
    ));
    assert!(!mm::register_mm_command(
        &mut h.zone,
        "ping",
        "",
        ping.clone()
    ));
    assert!(!mm::register_mm_command(&mut h.zone, "cancel", "", ping));
    let a = h.join("ace-pilot", "duel");
    h.say(a, "?mm ping hello there");
    assert!(h.heard_has(a, "pong hello there"));
    h.say(a, "?mm nothing");
    // other modules add their own subcommands too; the core ones stay
    let lines = h.heard(a);
    let usage = lines
        .iter()
        .find(|l| l.starts_with("Usage: ?mm ["))
        .unwrap_or_else(|| panic!("no usage line in {lines:?}"));
    for part in ["queues", "cancel <match>", "ping <word>"] {
        assert!(usage.contains(part), "{part:?} not in {usage:?}");
    }
}

#[test]
fn a_pack_holder_is_spared_the_chat_lines_but_not_replies() {
    let mut h = H::new();
    h.log.lock().expect("log").quiet.push("bolt-pilot".into());
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "duel");
    h.say(a, "?next duel");
    h.say(b, "?next duel");
    h.seconds(1);
    assert!(h.heard_has(a, "Ready check"));
    let heard = h.heard(b);
    assert!(
        heard
            .iter()
            .any(|l| l.contains("Searching for a duel match")),
        "the reply: {heard:?}"
    );
    assert!(
        !heard.iter().any(|l| l.contains("Ready check")),
        "{heard:?}"
    );
    h.say(b, "?ready");
    assert!(h.heard_has(b, "You're ready."));
}

struct Estimating(Arc<Mutex<Vec<String>>>);

impl mm::Matcher for Estimating {
    fn pick(
        &self,
        now: Ticks,
        queue: &str,
        teams: usize,
        size: usize,
        waiting: &[mm::Waiting],
        ratings: &[Vec<Option<u16>>],
    ) -> Option<Vec<Vec<usize>>> {
        self.0.lock().expect("seen").push(queue.to_owned());
        mm::matcher::FirstCome.pick(now, queue, teams, size, waiting, ratings)
    }
    fn estimate(
        &self,
        _: Ticks,
        queue: &str,
        _: usize,
        _: usize,
        w: &[mm::Waiting],
    ) -> Option<u32> {
        (queue == "duel").then_some(40 + w.len() as u32)
    }
}

#[test]
fn the_matcher_sees_the_queue_and_estimates_the_wait() {
    let mut h = H::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    mm::set_matcher(&mut h.zone, Arc::new(Estimating(seen.clone())));
    let a = h.join("ace-pilot", "duel");
    h.say(a, "?next duel");
    let (v, _) = queue::view(&mut h.zone, a);
    assert_eq!(v[0].est_wait, Some(41));
    assert_eq!(v[1].est_wait, None);
    let b = h.join("bolt-pilot", "duel");
    h.say(b, "?next duel");
    h.seconds(1);
    assert!(seen.lock().expect("seen").contains(&"duel".to_owned()));
    assert_eq!(lifecycle::matches(&mut h.zone).len(), 1);
}

#[test]
fn the_mode_breaks_a_tie_when_time_runs_out() {
    let mut h = H::new();
    h.log.lock().expect("log").tiebreak = Some(101);
    play(&mut h, &["ace-pilot", "bolt-pilot"], "timed", "timed");
    let id = lifecycle::matches(&mut h.zone)[0];
    h.seconds(21);
    assert!(lifecycle::matches(&mut h.zone).is_empty());
    let log = h.log.lock().expect("log");
    let r = log.results.last().expect("recorded");
    assert_eq!(
        (r.id, r.winner, r.reason, r.rated),
        (id, Some(101), EndReason::TimeLimit, true)
    );
}

#[test]
fn a_match_everyone_left_ends_as_a_forfeit() {
    let mut h = H::new();
    let (a, b, id) = h.duel();
    h.go(a, "lobby");
    h.go(b, "lobby");
    h.seconds(7);
    assert!(lifecycle::matches(&mut h.zone).is_empty());
    let log = h.log.lock().expect("log");
    let r = log.results.last().expect("recorded");
    assert_eq!((r.id, r.reason, r.rated), (id, EndReason::Forfeit, false));
}

#[test]
fn a_held_player_cannot_sub() {
    let mut h = H::new();
    let (a, _b, _id) = h.duel();
    let p = h.join("held-pilot", "duel");
    h.say(a, "?requestsub");
    h.say(p, "?sub");
    assert!(h.heard_has(p, "You may play again in 1:30"));
}

#[test]
fn searchers_get_an_open_slot_first() {
    let mut h = H::with(&GLOBAL.replace("SubPrioritySeconds = 0", "SubPrioritySeconds = 10"));
    let (a, _b, id) = h.duel();
    let c = h.join("comet-pilot", "duel");
    let d = h.join("dart-pilot", "lobby");
    h.say(d, "?next duel");
    h.say(a, "?requestsub");
    assert!(
        h.heard_has(d, "?sub to take it"),
        "searchers elsewhere hear of it"
    );
    h.say(c, "?sub");
    assert!(h.heard_has(c, "get the slot first: try again in 10 s"));
    h.go(d, "duel");
    h.say(d, "?sub");
    assert_eq!(lifecycle::match_of(&mut h.zone, d), Some(id));
}

#[test]
fn matches_keep_off_the_spectator_and_last_frequencies() {
    let mut h = H::with(
        "[Matchmaking]\nQueues = mid, edge, bad1, bad2\n\
         [Queue.mid]\nTeamSize = 1\nMode = stub\nFreqBase = 8022\n\
         [Queue.edge]\nTeamSize = 1\nMode = stub\nFreqBase = 9996\n\
         [Queue.bad1]\nMode = stub\nFreqBase = 8024\n\
         [Queue.bad2]\nMode = stub\nFreqBase = 9999\n",
    );
    let names: Vec<String> = queue::queues(&mut h.zone)
        .into_iter()
        .map(|q| q.name)
        .collect();
    assert_eq!(names, vec!["mid", "edge"], "bad blocks are refused");
    let mid: Vec<PlayerId> = ["a1", "a2", "a3", "a4"]
        .iter()
        .map(|n| h.join(n, "mid"))
        .collect();
    for &p in &mid {
        h.say(p, "?next mid");
    }
    h.seconds(1);
    let mut freqs: Vec<u16> = mid.iter().map(|&p| h.ship_freq(p).1).collect();
    freqs.sort();
    assert_eq!(
        freqs,
        vec![8022, 8023, 8026, 8027],
        "8025 is the spectators'"
    );
    let edge: Vec<PlayerId> = ["b1", "b2", "b3", "b4", "b5", "b6"]
        .iter()
        .map(|n| h.join(n, "edge"))
        .collect();
    for &p in &edge {
        h.say(p, "?next edge");
    }
    h.seconds(1);
    assert_eq!(
        lifecycle::matches(&mut h.zone).len(),
        4,
        "no third block below 10000"
    );
    assert_eq!(h.state(edge[4], "edge"), QueueState::Searching);
}

#[test]
fn others_cannot_join_a_match_frequency() {
    let mut h = H::new();
    let (_a, _b, _id) = h.duel();
    let c = h.join("comet-pilot", "duel");
    let mut buf = Vec::new();
    SetFreq { freq: 100 }.encode(&mut buf);
    h.send(c, &buf);
    h.tick(10);
    assert_ne!(h.ship_freq(c).1, 100);
    assert!(h.heard_has(c, "Freq 100 is playing match"));
}

#[test]
fn an_arrived_player_who_spectates_has_not_arrived() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "lobby");
    let b = h.join("bolt-pilot", "lobby");
    h.say(a, "?next duel");
    h.say(b, "?next duel");
    h.seconds(1);
    let id = h.the_match();
    h.go(a, "duel");
    h.seconds(1);
    assert_eq!(h.ship_freq(a), (0, 100));
    h.ship(a, 8);
    h.seconds(1);
    assert_eq!(h.ship_freq(a).0, 8, "not put back");
    h.go(b, "duel");
    h.seconds(1);
    assert_eq!(h.phase(id), Some(Phase::Arriving), "ace hasn't arrived");
    h.ship(a, 1);
    h.seconds(1);
    assert_eq!(h.ship_freq(a), (1, 100));
    assert_eq!(h.phase(id), Some(Phase::ReadyCheck));
}

fn set_freq(h: &mut H, p: PlayerId, freq: i16) {
    let mut buf = Vec::new();
    SetFreq { freq }.encode(&mut buf);
    h.send(p, &buf);
    h.tick(10);
}

#[test]
fn a_frequency_change_in_play_lags_out_to_spectator() {
    let mut h = H::new();
    let (a, b, id) = h.duel();
    set_freq(&mut h, a, 101);
    assert!(h.heard_has(b, "ace-pilot lagged out"));
    assert_eq!(h.ship_freq(a).0, 8, "not left on the other team");
    assert_ne!(h.ship_freq(a).1, 101);
    let v = lifecycle::view(&mut h.zone, id).expect("view");
    assert!(v.teams[0].slots[0].lagged_out);
    h.say(a, "?return");
    assert_eq!(h.ship_freq(a), (0, 100));
}

#[test]
fn an_arriving_player_who_changes_frequency_is_put_back() {
    let mut h = H::new();
    let a = h.join("ace-pilot", "duel");
    let b = h.join("bolt-pilot", "lobby");
    h.say(a, "?next duel");
    h.say(b, "?next duel");
    h.seconds(1);
    let id = h.the_match();
    assert_eq!(h.ship_freq(a), (0, 100));
    set_freq(&mut h, a, 300);
    assert_eq!(h.ship_freq(a), (0, 100), "straight back onto the team");
    h.go(b, "duel");
    h.seconds(1);
    assert_eq!(h.phase(id), Some(Phase::ReadyCheck));
}
