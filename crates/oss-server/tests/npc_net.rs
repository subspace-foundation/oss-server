//! What players see of an NPC against where the server has it: an NPC's
//! position packets carry the engine's own velocity and facing, go out at
//! once when it stops or turns, and stop when it dies; players' shots at it
//! are flown on by their packet's age, so a shot aimed where the shooter saw
//! a moving NPC hits it. Every name, pack and map here is invented for the
//! test.

use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::position::{C2SPosition, S2CPosition, weapon_type};
use oss_proto::s2c;
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::npc;
use oss_server::net::{Loopback, SendFlags};
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

/// A ship that flies to a point and stops there, sending its position once
/// a second when nothing changes.
const SHUTTLE: &str = "format = 1\nid = \"shuttle\"\nname = \"Shuttle\"\nattitude = \"neutral\"\n\
[stats]\nhp = 100\nship = 3\nspeed = 200\nposition_hz = 1\n\
[behaviour]\ninitial = \"h\"\nstates = [ { id = \"h\", kind = \"hold\", at = [8300, 8160] } ]\n";

/// A ship that flies a long lane at its top speed, 2 pixels a tick.
const RUNNER: &str = "format = 1\nid = \"runner\"\nname = \"Runner\"\nattitude = \"neutral\"\n\
[stats]\nhp = 10000\nship = 3\nspeed = 200\nradius = 10\n\
[behaviour]\ninitial = \"p\"\n\
states = [ { id = \"p\", kind = \"patrol\", path = [[7000, 8160], [12000, 8160]] } ]\n";

/// A drone that keeps its distance from a pilot and faces them: standing
/// still, it turns at once wherever they go.
const WATCHER: &str = "format = 1\nid = \"watcher\"\nname = \"Watcher\"\nattitude = \"hostile\"\n\
flight = \"drone\"\n\
[stats]\nhp = 100\nship = 3\nspeed = 200\nposition_hz = 1\n\
[behaviour]\ninitial = \"c\"\naggro_radius = 600\n\
states = [ { id = \"c\", kind = \"chase\", keep = [100, 500] } ]\n";

struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

type Sent = Vec<(Vec<u8>, SendFlags)>;

/// An NPC's motion: pixels, velocity (milli-pixels a tick), facing, alive.
type Motion = ((i64, i64), (i64, i64), usize, bool);

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    _dir: TempDir,
}

impl H {
    /// A zone whose public arena has the test pack and `npc` in `[Npc]`.
    fn new(npc: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("oss-npc-net-{}-{nanos}-{n}", std::process::id()));
        std::fs::create_dir(&dir).expect("a directory of this name already exists");
        let owned = TempDir(dir);
        let arena = format!(
            "[General]\nMap = net-test.lvl\n\
             [Bullet]\nBulletDamageLevel = 200\nBulletAliveTime = 550\n\
             [Warbird]\nBulletSpeed = 2000\n\
             [Npc]\nPacks = packs/net.npcs\n{npc}"
        );
        let files: [(&str, Vec<u8>); 8] = [
            ("conf/global.conf", b"".to_vec()),
            (
                "conf/passwd.conf",
                b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
            ),
            ("conf/groupdef.conf", b"[default]\n".to_vec()),
            ("arenas/(default)/arena.conf", arena.into_bytes()),
            (
                "maps/net-test.lvl",
                oss_formats::Level::default().to_bytes(),
            ),
            (
                "packs/net.npcs/server/npcs/shuttle.npc.toml",
                SHUTTLE.as_bytes().to_vec(),
            ),
            (
                "packs/net.npcs/server/npcs/runner.npc.toml",
                RUNNER.as_bytes().to_vec(),
            ),
            (
                "packs/net.npcs/server/npcs/watcher.npc.toml",
                WATCHER.as_bytes().to_vec(),
            ),
        ];
        for (path, data) in files {
            let p = owned.0.join(path);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::fs::write(p, data).expect("write");
        }
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "shipvisual", "fake", "npc"]);
        let zone = ServerBuilder::new(&owned.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        H {
            zone,
            lo: Loopback::default(),
            t: 0,
            _dir: owned,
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

    fn send(&mut self, p: PlayerId, data: &[u8]) {
        self.zone.handle_packet(p, data);
        self.lo.collect(&mut self.zone);
    }

    /// Logs in and enters the public arena in a warbird.
    fn join(&mut self, name: &str) -> PlayerId {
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
        self.send(p, &buf);
        self.tick(10);
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            arena: FixedStr::new(b""),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(20);
        self.lo.take(p);
        p
    }

    fn arena(&self) -> ArenaId {
        self.zone.arenas.ids().into_iter().next().expect("an arena")
    }

    /// `p` at (`x`, `y`), facing `rot`, reporting it `age` ticks ago, with
    /// `weapon` fired (0: none).
    fn report(&mut self, p: PlayerId, (x, y): (i16, i16), rot: i8, weapon: u8, age: u64) {
        let mut pos = C2SPosition {
            x,
            y,
            rotation: rot,
            time: self.t.saturating_sub(age) as u32,
            energy: 1000,
            ..Default::default()
        };
        pos.weapon.set_kind(weapon);
        let mut buf = Vec::new();
        pos.encode(&mut buf);
        self.send(p, &buf);
    }

    /// One tick with `p` held at (`x`, `y`), returning what `p` was sent.
    fn hold(&mut self, p: PlayerId, at: (i16, i16)) -> Sent {
        self.report(p, at, 0, 0, 0);
        self.tick(1);
        self.lo.take(p)
    }

    /// The fake player named `name`.
    fn fake(&self, name: &str) -> PlayerId {
        self.zone
            .players
            .iter()
            .find(|p| p.kind == ClientKind::Fake && p.name == name)
            .map(|p| p.id)
            .expect("the NPC's fake")
    }

    /// NPC `n`'s motion as the engine has it: pixels, velocity, facing,
    /// alive.
    fn motion(&self, n: usize) -> Option<Motion> {
        let a = self.arena();
        npc::with(&self.zone, |w| {
            let m = w.arenas.get(&a)?.world.run(|eng| eng.motion(n)).flatten()?;
            Some((
                (m.x.div_euclid(1000), m.y.div_euclid(1000)),
                (m.vx, m.vy),
                m.rot,
                m.alive,
            ))
        })
        .flatten()
    }

    fn hp(&self, n: usize) -> i64 {
        let a = self.arena();
        npc::with(&self.zone, |w| {
            w.arenas.get(&a).and_then(|st| {
                st.world
                    .run(|eng| eng.summary())
                    .expect("the world is free")
                    .as_array()
                    .and_then(|all| {
                        all.iter()
                            .find(|x| x["npc"].as_u64() == Some(n as u64))
                            .and_then(|x| x["hp"].as_i64())
                    })
            })
        })
        .flatten()
        .expect("the NPC")
    }
}

/// The position packets of player `t` in `sent`.
fn positions(sent: &Sent, t: PlayerId) -> Vec<S2CPosition> {
    sent.iter()
        .filter(|(d, _)| d[0] == s2c::kind::POSITION)
        .map(|(d, _)| S2CPosition::decode(d).expect("position"))
        .filter(|p| u16::from(p.player_id) == t.0)
        .collect()
}

#[test]
fn a_stop_goes_out_at_once_with_velocity_zero() {
    let mut h = H::new("Spawn1 = shuttle 8000 8160\n");
    let viewer = h.join("viewer");
    let body = h.fake("Shuttle");
    // tick by tick: the engine's motion, and the packets sent on that tick
    let mut ticks = Vec::new();
    for _ in 0..600 {
        let sent = h.hold(viewer, (8150, 8300));
        let m = h.motion(0).expect("the shuttle");
        ticks.push((m, positions(&sent, body)));
    }
    let moved = ticks
        .iter()
        .position(|((_, v, _, _), _)| *v != (0, 0))
        .expect("it flies");
    let stop = moved
        + ticks[moved..]
            .iter()
            .position(|((_, v, _, _), _)| *v == (0, 0))
            .expect("it stops");
    // the stop is sent on the tick the engine stops, though its rate is
    // once a second, with velocity zero where the engine has it
    let ((at, _, rot, _), sent) = &ticks[stop];
    let p = sent.last().expect("a position on the stop's tick");
    assert_eq!((p.x_speed, p.y_speed), (0, 0));
    assert_eq!((i64::from(p.x), i64::from(p.y)), *at);
    assert_eq!(p.rotation as usize, *rot);
    // so the last velocity a client had before was the engine's at the
    // previous packet, never one carried past the stop
    let after: Vec<&S2CPosition> = ticks[stop..].iter().flat_map(|(_, s)| s).collect();
    assert!(after.iter().all(|p| (p.x_speed, p.y_speed) == (0, 0)));
    // standing still, nothing changes: once a second
    assert!(
        (3..=6).contains(&after.len()),
        "{} positions in {} still ticks",
        after.len(),
        ticks.len() - stop
    );
}

#[test]
fn every_position_carries_the_engines_velocity_and_facing() {
    let mut h = H::new("Spawn1 = shuttle 8000 8160\n");
    let viewer = h.join("viewer");
    let body = h.fake("Shuttle");
    let mut sent_any = 0;
    let mut turned = 0;
    let mut last_rot = None;
    // the facing clients have, and the tick it was sent
    let mut shown: Option<(usize, u64)> = None;
    for t in 0..600 {
        let sent = h.hold(viewer, (8150, 8300));
        let (_, (vx, vy), rot, _) = h.motion(0).expect("the shuttle");
        for p in positions(&sent, body) {
            // pixels per 10 seconds is milli-pixels a tick: the engine's own
            assert_eq!((i64::from(p.x_speed), i64::from(p.y_speed)), (vx, vy));
            assert_eq!(p.rotation as usize, rot);
            sent_any += 1;
            shown = Some((rot, t));
        }
        if last_rot.is_some_and(|r| r != rot) {
            turned += 1;
        }
        last_rot = Some(rot);
        // a new facing goes out at once, or as soon as TURN_GAP (4) ticks
        // have passed since the last packet: clients are never further
        // behind than that
        if let Some((r, at)) = shown {
            assert!(
                r == rot || t < at + 4,
                "tick {t}: shown {r} since {at}, the engine {rot}"
            );
        }
    }
    // it turns from facing down to facing right before it flies (at the
    // arena's rotation, which may take a few rotations a tick)
    assert!(turned >= 1, "{turned} turns");
    assert_eq!(last_rot, Some(10));
    assert!(sent_any > turned, "{sent_any}");
}

#[test]
fn a_shot_aimed_where_the_shooter_saw_a_moving_npc_hits() {
    const LAG: u64 = 30;
    let mut h = H::new("Spawn1 = runner 7000 8160\n");
    let pilot = h.join("pilot");
    // the runner reaches its top speed, 2 pixels a tick to the right
    let mut xs = Vec::new();
    for _ in 0..300 {
        h.hold(pilot, (8000, 8400));
        xs.push(h.motion(0).expect("the runner").0.0);
    }
    assert_eq!(h.motion(0).expect("the runner").1, (2000, 0));
    // the pilot's packet arrives LAG ticks after it fired: then the runner
    // was where it is now less LAG ticks. 200 pixels below its lane, a
    // bullet (2 pixels a tick) takes 100 ticks to cross it, in which the
    // runner flies 200 pixels: so the pilot fired 200 pixels ahead of where
    // it saw the runner
    let seen = xs[xs.len() - 1 - LAG as usize];
    let x = (seen + 200) as i16;
    let before = h.hp(0);
    h.report(pilot, (x, 8360), 0, weapon_type::BULLET, LAG);
    for _ in 0..150 {
        h.hold(pilot, (x, 8360));
    }
    assert!(h.hp(0) < before, "the shot hits: hp {}", h.hp(0));
}

#[test]
fn a_dead_npc_sends_nothing_more() {
    let mut h = H::new("Spawn1 = runner 7000 8160\n");
    let viewer = h.join("viewer");
    let body = h.fake("Runner");
    for _ in 0..200 {
        h.hold(viewer, (7300, 8300));
    }
    assert_ne!(h.motion(0).expect("the runner").1, (0, 0), "it is flying");
    let a = h.arena();
    npc::with(&h.zone, |w| {
        w.arenas
            .get_mut(&a)
            .expect("a world")
            .world
            .run(|eng| eng.hit(0, i64::from(viewer.0), None, "bullet", 1_000_000))
    })
    .expect("loaded");
    let mut after = Vec::new();
    for _ in 0..200 {
        after.extend(positions(&h.hold(viewer, (7300, 8300)), body));
    }
    // the engine keeps its last velocity, but nothing is sent from it
    if let Some((_, _, _, alive)) = h.motion(0) {
        assert!(!alive);
    }
    assert!(
        after.is_empty(),
        "{} positions after its death",
        after.len()
    );
}

#[test]
fn a_jittering_npc_sends_at_most_one_turn_every_turn_gap() {
    let mut h = H::new("Spawn1 = watcher 8000 8160\n");
    let pilot = h.join("pilot");
    let body = h.fake("Watcher");
    // the pilot jumps from one side of it to the other every tick, so the
    // engine turns it the other way every tick
    let sides = [(8300, 8160), (7700, 8160)];
    for k in 0..100 {
        h.hold(pilot, sides[k % 2]);
    }
    let (mut sent, mut rots) = (0, Vec::new());
    for k in 0..200 {
        sent += positions(&h.hold(pilot, sides[k % 2]), body).len();
        let (_, v, rot, _) = h.motion(0).expect("the watcher");
        assert_eq!(v, (0, 0), "it stands still");
        rots.push(rot);
    }
    assert!(rots.windows(2).all(|w| w[0] != w[1]), "it turns every tick");
    // two seconds: one every TURN_GAP (4) ticks at most, not one a tick (it
    // is every 5 here, as 4 ticks on it faces the way last sent again)
    assert!((35..=52).contains(&sent), "{sent} positions in 200 ticks");
}

#[test]
fn an_npc_stopping_and_starting_every_tick_sends_at_most_one_every_turn_gap() {
    let mut h = H::new("Spawn1 = watcher 8000 8160\n");
    let pilot = h.join("pilot");
    let body = h.fake("Watcher");
    // the pilot stands just outside its keep band (500) one tick, so it
    // steps toward them, and inside it the next, so it stops
    let near = |h: &H, k: usize| {
        let x = h.motion(0).expect("the watcher").0.0;
        (
            (x + if k.is_multiple_of(2) { 520 } else { 300 }) as i16,
            8160,
        )
    };
    for k in 0..100 {
        let at = near(&h, k);
        h.hold(pilot, at);
    }
    // a drone has no engine velocity: whether it moved is whether its
    // position changed (its packets carry that movement as velocity)
    let (mut sent, mut moving) = (0, Vec::new());
    let mut x = h.motion(0).expect("the watcher").0.0;
    for k in 0..200 {
        let at = near(&h, k);
        sent += positions(&h.hold(pilot, at), body).len();
        let now = h.motion(0).expect("the watcher").0.0;
        moving.push(now != x);
        x = now;
    }
    assert!(
        moving.windows(2).all(|w| w[0] != w[1]),
        "it stops and starts every tick"
    );
    // two seconds: one every TURN_GAP (4) ticks at most, not one a tick
    assert!((35..=52).contains(&sent), "{sent} positions in 200 ticks");
}
