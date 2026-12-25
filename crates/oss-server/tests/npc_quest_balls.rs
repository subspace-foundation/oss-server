//! The quest host and the zone's balls (npc 0.19.0): a ball its carrier
//! loses (to a death, a ship or team change, or leaving the arena) is no
//! `ball_drop`, a thrown ball is one, and switching to spectating ends a
//! carry. A carry ends however the zone takes the ball (oss-server#517): a
//! throw with no quest running, a game's end, a lower ball count, a ball
//! placed anew, and a loss while the engines are out for their step. Every
//! name, pack and map here is invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_npc::quest::Trigger;
use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::position::C2SPosition;
use oss_proto::wire::FixedStr;
use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::balls::{self, Ball, BallPickup, BallState};
use oss_server::modules::game::{self, Kill};
use oss_server::modules::npc::{self, quest};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const SHIPPED_DEFAULT_GROUP: &[u8] = include_bytes!("../../../zone/conf/groupdef.dir/default");

/// Started by a signal and never met, so the arena is fed everything.
const WATCH: &str = r#"format = 1
id = "watch"
name = "Watch"
start = { on = "signal", name = "watch" }
[[stage]]
id = "go"
text = "Wait."
goals = [ { id = "never", on = "signal", name = "never" } ]
"#;

/// Any ball carried into the goal box; it can be taken again once done.
const RUN: &str = r#"format = 1
id = "run"
name = "Run"
repeat = "always"
start = { on = "signal", name = "run" }
[[stage]]
id = "go"
text = "Carry a ball to the box."
goals = [ { id = "in", on = "ball_carry", to = "box" } ]
"#;

/// Done when any ball is scored; never met by a ball the zone takes.
const SCORE: &str = r#"format = 1
id = "score"
name = "Score"
repeat = "always"
start = { on = "signal", name = "score" }
[[stage]]
id = "go"
text = "Score a ball."
goals = [ { id = "goal", on = "ball_goal" } ]
"#;

const PLACES: &str = "[rect]\nbox = { x = 9000, y = 9000, w = 400, h = 400 }\n";

const START: (i16, i16) = (8100, 8100);
const BOX: (i16, i16) = (9200, 9200);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A zone with arena `field`: one game ball, and a pack with the quests
/// above.
fn zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "oss-npc-quest-balls-{}-{nanos}-{n}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let p = "packs/field.npcs/server";
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            b"[Chat]\nMessageReliable = 1\nFloodLimit = 0\n".to_vec(),
        ),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\n#include groupdef.dir/default\n".to_vec(),
        ),
        (
            "conf/groupdef.dir/default".into(),
            SHIPPED_DEFAULT_GROUP.to_vec(),
        ),
        (
            "maps/field.lvl".into(),
            oss_formats::Level::default().to_bytes(),
        ),
        (
            "arenas/field/arena.conf".into(),
            b"[General]\nMap = field.lvl\n[Soccer]\nBallCount = 1\n[Npc]\nPacks = packs/field.npcs\n"
                .to_vec(),
        ),
        (format!("{p}/places.toml"), PLACES.into()),
        (format!("{p}/quests/watch.quest.toml"), WATCH.into()),
        (format!("{p}/quests/run.quest.toml"), RUN.into()),
        (format!("{p}/quests/score.quest.toml"), SCORE.into()),
    ];
    for (path, data) in files {
        let path = owned.0.join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, data).expect("write");
    }
    owned
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    _dir: TempDir,
}

impl H {
    fn new() -> Self {
        let dir = zone();
        let mut modules: Vec<&'static str> = DEFAULT_MODULES.to_vec();
        modules.extend(["fake", "npc", "rpg"]);
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        let mut h = Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            _dir: dir,
        };
        h.tick(2);
        h
    }

    fn tick(&mut self, n: u64) {
        for _ in 0..n {
            self.t += 1;
            self.zone.set_now(Ticks(self.t));
            oss_server::timers::run_due(&mut self.zone);
            self.lo.collect(&mut self.zone);
        }
    }

    fn send(&mut self, p: PlayerId, data: &[u8]) {
        self.zone.handle_packet(p, data);
        self.lo.collect(&mut self.zone);
    }

    fn join(&mut self, name: &str) -> PlayerId {
        let p = core_new(&mut self.zone);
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
        self.send(p, &buf);
        self.tick(10);
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: -3,
            arena: FixedStr::new(b"field"),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(20);
        assert!(npc::has_world(&self.zone, self.arena_of(p)), "a world");
        self.at(p, START);
        p
    }

    fn at(&mut self, p: PlayerId, (x, y): (i16, i16)) {
        let mut buf = Vec::new();
        C2SPosition {
            x,
            y,
            time: self.t as u32,
            energy: 1000,
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(5);
    }

    fn ship(&mut self, p: PlayerId, ship: u8) {
        let mut buf = Vec::new();
        c2s::SetShip { ship }.encode(&mut buf);
        self.send(p, &buf);
        self.tick(5);
    }

    fn arena_of(&self, p: PlayerId) -> ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("in an arena")
    }

    fn status(&self, a: ArenaId) -> quest::Status {
        quest::status(&self.zone, a).expect("the arena runs quests")
    }

    fn start(&mut self, a: ArenaId, p: PlayerId, quest: &str) {
        let pid = i64::from(p.0);
        let quest = quest.to_owned();
        quest::fire(&mut self.zone, a, Trigger::StartQuest { pid, quest });
        self.tick(2);
    }

    /// `p` holds ball 0, as the balls module and the quest host both see it.
    fn carry(&mut self, p: PlayerId) {
        let a = self.arena_of(p);
        let pos = self
            .zone
            .players
            .get(p)
            .map_or((0, 0), |x| (x.pos.x, x.pos.y));
        balls::place_ball(
            &mut self.zone,
            a,
            0,
            Ball {
                state: BallState::Carried,
                x: pos.0,
                y: pos.1,
                carrier: Some(p),
                ..Ball::default()
            },
        );
        self.zone.fire(&BallPickup {
            arena: a,
            player: p,
            ball: 0,
        });
        self.tick(5);
        assert_eq!(balls::balls(&self.zone, a)[0].state, BallState::Carried);
    }

    /// `p` throws ball 0 from where it is, as its client does.
    fn throw(&mut self, p: PlayerId) {
        let mut buf = Vec::new();
        c2s::ShootBall {
            ball_id: 0,
            x: 8200,
            y: 8200,
            x_speed: 0,
            y_speed: 0,
            pid: i16::try_from(p.0).expect("a pid"),
            time: u32::try_from(self.t).expect("a time"),
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(5);
    }
}

fn core_new(zone: &mut Zone) -> PlayerId {
    oss_server::modules::core::new_connection(zone, ClientKind::Vie, None).expect("slot")
}

/// The ways a carrier loses the ball, each done through the zone.
const LOSSES: [&str; 4] = ["death", "ship change", "team change", "leaving"];

fn lose(h: &mut H, p: PlayerId, by: PlayerId, how: &str) {
    let a = h.arena_of(p);
    match how {
        "death" => {
            h.zone.fire(&Kill {
                arena: a,
                killer: by,
                killed: p,
                bounty: 0,
                flags: 0,
                points: std::cell::Cell::new(0),
                green: std::cell::Cell::new(0),
            });
            h.tick(5);
        }
        "ship change" => h.ship(p, 2),
        "team change" => {
            // a team the player isn't on
            let now = h.zone.players.get(p).map_or(0, |x| x.freq);
            game::set_freq(&mut h.zone, p, if now == 7 { 6 } else { 7 });
            h.tick(5);
        }
        _ => {
            h.send(p, &[c2s::kind::LEAVE_ARENA]);
            h.tick(5);
        }
    }
}

#[test]
fn a_ball_its_carrier_loses_is_no_ball_drop() {
    // each way, checked before any is asserted, so a failure names them all
    let mut fed_as_drop = Vec::new();
    for how in LOSSES {
        let mut h = H::new();
        let p = h.join("forward");
        let w = h.join("watcher");
        let a = h.arena_of(p);
        // a quest runs in the arena, so every trigger is fed
        h.start(a, w, "watch");
        h.carry(p);
        let before = h.status(a).fed;
        lose(&mut h, p, w, how);
        let ball = balls::balls(&h.zone, a)[0];
        assert!(
            !(ball.state == BallState::Carried && ball.carrier == Some(p)),
            "{how}: the zone took the ball off them"
        );
        if h.status(a).fed != before {
            fed_as_drop.push(how);
        }
    }
    assert!(
        fed_as_drop.is_empty(),
        "fed as a ball_drop: {fed_as_drop:?}"
    );
}

#[test]
fn a_thrown_ball_is_a_ball_drop() {
    let mut h = H::new();
    let p = h.join("forward");
    let w = h.join("watcher");
    let a = h.arena_of(p);
    h.start(a, w, "watch");
    h.carry(p);
    let before = h.status(a).fed;
    h.throw(p);
    assert_eq!(
        h.status(a).fed,
        before + 1,
        "the throw is fed as a ball_drop"
    );
}

#[test]
fn switching_to_spectating_ends_a_carry() {
    for spectate in [false, true] {
        let mut h = H::new();
        let p = h.join("forward");
        h.ship(p, 0);
        let a = h.arena_of(p);
        h.start(a, p, "run");
        h.carry(p);
        if spectate {
            h.ship(p, 8);
        }
        h.at(p, BOX);
        h.tick(5);
        assert_eq!(
            h.status(a).running,
            usize::from(spectate),
            "spectating {spectate}: the goal is met only while they carry it"
        );
    }
}

#[test]
fn a_ball_thrown_with_no_quest_running_still_ends_a_carry_an_attempt_saw() {
    // oss-server#517: the ball is taken during an attempt, which then ends;
    // the throw comes with nothing running, and a later quest must not
    // count the ball
    let mut h = H::new();
    let p = h.join("forward");
    let a = h.arena_of(p);
    h.start(a, p, "run");
    h.carry(p);
    h.at(p, BOX);
    h.tick(5);
    assert_eq!(h.status(a).running, 0, "the first attempt");
    h.at(p, START);
    h.throw(p);
    assert_ne!(
        balls::balls(&h.zone, a)[0].state,
        BallState::Carried,
        "the zone took the throw"
    );
    h.start(a, p, "run");
    assert_eq!(h.status(a).running, 1, "the second attempt");
    h.at(p, BOX);
    h.tick(5);
    assert_eq!(h.status(a).running, 1, "the ball was thrown before");
    // and a ball taken again is carried again
    h.at(p, START);
    h.carry(p);
    h.at(p, BOX);
    h.tick(5);
    assert_eq!(h.status(a).running, 0, "carried again");
}

/// The ways the zone takes a ball from its carrier with no throw.
const TAKINGS: [&str; 3] = ["game end", "lower ball count", "placed anew"];

#[test]
fn a_ball_the_zone_takes_from_its_carrier_ends_the_carry() {
    // oss-server#517: each way, checked before any is asserted, so a
    // failure names them all
    let mut still_carried = Vec::new();
    let mut fed_as_drop = Vec::new();
    let mut scored = Vec::new();
    for how in TAKINGS {
        let mut h = H::new();
        let p = h.join("forward");
        let a = h.arena_of(p);
        h.start(a, p, "run");
        h.start(a, p, "score");
        assert_eq!(h.status(a).running, 2, "{how}: both quests run");
        h.carry(p);
        let before = h.status(a).fed;
        match how {
            "game end" => balls::end_game(&mut h.zone, a),
            "lower ball count" => balls::set_ball_count(&mut h.zone, a, 0),
            _ => balls::place_ball(
                &mut h.zone,
                a,
                0,
                Ball {
                    state: BallState::OnMap,
                    x: START.0,
                    y: START.1,
                    ..Ball::default()
                },
            ),
        }
        h.tick(5);
        assert!(
            balls::balls(&h.zone, a)
                .first()
                .is_none_or(|b| b.state != BallState::Carried),
            "{how}: the zone took the ball"
        );
        if h.status(a).fed != before {
            fed_as_drop.push(how);
        }
        // no ball_goal: the score quest still runs
        if h.status(a).running != 2 {
            scored.push(how);
        }
        h.at(p, BOX);
        h.tick(5);
        if h.status(a).running < 2 {
            still_carried.push(how);
        }
    }
    assert!(
        still_carried.is_empty(),
        "still carried for the quest: {still_carried:?}"
    );
    assert!(scored.is_empty(), "met a ball_goal: {scored:?}");
    assert!(
        fed_as_drop.is_empty(),
        "fed as a ball_drop: {fed_as_drop:?}"
    );
}

#[test]
fn a_ball_lost_while_the_engines_are_out_is_no_ball_drop() {
    // oss-server#517: the carrier dies while the engines are out for their
    // step, as a handler run during the quest tick sees them
    let mut h = H::new();
    let p = h.join("forward");
    let w = h.join("watcher");
    let a = h.arena_of(p);
    h.start(a, w, "watch");
    h.carry(p);
    let before = h.status(a).fed;
    let engines = quest::take_engines(&mut h.zone).expect("the npc module is loaded");
    h.zone.fire(&Kill {
        arena: a,
        killer: w,
        killed: p,
        bounty: 0,
        flags: 0,
        points: std::cell::Cell::new(0),
        green: std::cell::Cell::new(0),
    });
    quest::put_engines(&mut h.zone, engines);
    assert_ne!(
        balls::balls(&h.zone, a)[0].state,
        BallState::Carried,
        "the zone took the ball off them"
    );
    h.tick(5);
    assert_eq!(h.status(a).fed, before, "the loss is no ball_drop");
}

#[test]
fn a_ball_handed_straight_to_another_carrier_is_theirs_to_throw() {
    // oss-server#595: the zone places a carried ball on someone else, with
    // no pickup; the new carrier's throw is still a ball_drop
    let mut h = H::new();
    let p = h.join("forward");
    let q = h.join("winger");
    let a = h.arena_of(p);
    h.start(a, q, "watch");
    h.carry(p);
    let at = h.zone.players.get(q).map_or((0, 0), |x| (x.pos.x, x.pos.y));
    balls::place_ball(
        &mut h.zone,
        a,
        0,
        Ball {
            state: BallState::Carried,
            x: at.0,
            y: at.1,
            carrier: Some(q),
            ..Ball::default()
        },
    );
    h.tick(5);
    let (carried, lost) = quest::ball_record(&h.zone, a).expect("a record");
    assert_eq!(carried.get(&0), Some(&q), "the new carrier has it");
    assert!(lost.is_empty(), "no lost mark: {lost:?}");
    let before = h.status(a).fed;
    h.throw(q);
    assert_eq!(h.status(a).fed, before + 1, "their throw is a ball_drop");
}

#[test]
fn a_ball_handed_to_a_player_in_the_box_is_carried_there() {
    // oss-server#595: the handover is a ball_carry by the new carrier, so a
    // `run` player handed the ball inside the box meets the goal
    let mut h = H::new();
    let p = h.join("forward");
    let q = h.join("winger");
    h.ship(q, 0);
    let a = h.arena_of(p);
    h.start(a, q, "run");
    h.at(q, BOX);
    h.carry(p);
    assert_eq!(h.status(a).running, 1, "not met by someone else's carry");
    balls::place_ball(
        &mut h.zone,
        a,
        0,
        Ball {
            state: BallState::Carried,
            x: BOX.0,
            y: BOX.1,
            carrier: Some(q),
            ..Ball::default()
        },
    );
    h.tick(5);
    h.at(q, BOX);
    h.tick(5);
    assert_eq!(
        h.status(a).running,
        0,
        "the handed ball, carried in the box"
    );
}

#[test]
fn the_ball_record_goes_with_its_arena() {
    // oss-server#595: an arena's record is dropped when the arena is
    let mut h = H::new();
    let p = h.join("forward");
    let a = h.arena_of(p);
    h.carry(p);
    assert!(quest::ball_record(&h.zone, a).is_some(), "a record");
    h.send(p, &[c2s::kind::LEAVE_ARENA]);
    h.tick(500);
    assert!(h.zone.arenas.get(a).is_none(), "the empty arena is gone");
    assert_eq!(quest::ball_record(&h.zone, a), None);
}

#[test]
fn the_ball_record_goes_when_the_npc_module_is_unloaded() {
    // oss-server#595
    let mut h = H::new();
    let p = h.join("forward");
    let a = h.arena_of(p);
    h.carry(p);
    assert!(quest::ball_record(&h.zone, a).is_some(), "a record");
    oss_server::module::unload(&mut h.zone, "npc").expect("unload");
    assert_eq!(quest::ball_record(&h.zone, a), None);
}
