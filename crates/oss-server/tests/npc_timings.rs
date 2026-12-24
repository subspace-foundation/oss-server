//! The NPC timing counters (oss-server#430): per arena, the npc tick's time
//! and hit tracking's, read from the running module after real zone ticks.
//! An arena with no NPC pack takes none.
use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::position::{C2SPosition, weapon_type};
use oss_proto::wire::FixedStr;
use oss_server::arena::ArenaId;
use oss_server::modules::npc::world::{self, Timings};
use oss_server::modules::{DEFAULT_MODULES, core as core_mod, npc};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use std::{fs, path::PathBuf};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The bench's NPC pack, a few of its flecks, and its bullets.
const PACKED: &str = "[General]\nMap = bench.lvl\n[Bullet]\nBulletDamageLevel = 200\n\
                      BulletAliveTime = 550\n[Warbird]\nBulletSpeed = 2000\n\
                      [Npc]\nPacks = packs/bench.npcs\n\
                      Spawn1 = fleck 8000 8000\nSpawn2 = fleck 8040 8000\nSpawn3 = fleck 8080 8000\n";

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    _dir: TempDir,
}

impl H {
    /// A zone whose public arena runs the bench's pack when `packed`, and
    /// an arena `quiet` with none.
    fn new(packed: bool) -> Self {
        let root = std::env::temp_dir().join(format!(
            "npc-timings-{}-{packed}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir(&root).unwrap();
        let dir = TempDir(root);
        let write = |path: &str, data: &[u8]| {
            let file = dir.0.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, data).unwrap();
        };
        write("conf/global.conf", b"");
        write(
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        );
        write("conf/groupdef.conf", b"[default]\ncmd_go = 1\n");
        write("conf/staff.conf", b"");
        write("maps/bench.lvl", &oss_formats::Level::default().to_bytes());
        let path = "packs/bench.npcs/server/npcs";
        for entry in fs::read_dir(PathBuf::from("tests/fixtures/npc-bench").join(path)).unwrap() {
            let file = entry.unwrap();
            write(
                &format!("{path}/{}", file.file_name().to_str().unwrap()),
                &fs::read(file.path()).unwrap(),
            );
        }
        let public = if packed {
            PACKED
        } else {
            "[General]\nMap = bench.lvl\n"
        };
        write("arenas/(default)/arena.conf", public.as_bytes());
        write("arenas/quiet/arena.conf", b"[General]\nMap = bench.lvl\n");
        let mut modules = DEFAULT_MODULES.to_vec();
        modules.extend(["fake", "npc"]);
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .unwrap();
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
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

    fn send(&mut self, p: PlayerId, data: &[u8]) {
        self.zone.handle_packet(p, data);
        self.lo.collect(&mut self.zone);
    }

    /// Logs `name` in and enters `arena` ("" for the public one) in a
    /// warbird.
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
        self.send(p, &buf);
        self.tick(10);
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: if arena.is_empty() {
                -1
            } else {
                c2s::arena_type::NAMED
            },
            arena: FixedStr::new(arena.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        // a named arena is made first
        self.tick(60);
        p
    }

    fn arena_of(&self, p: PlayerId) -> ArenaId {
        self.zone.players.get(p).and_then(|x| x.arena).expect("in")
    }

    /// `p`'s position at (`x`, `y`), flying north, firing a bullet if `shot`.
    fn fly(&mut self, p: PlayerId, (x, y): (i16, i16), shot: bool) {
        let mut pos = C2SPosition {
            x,
            y,
            y_speed: -1000,
            time: self.t as u32,
            energy: 1000,
            ..Default::default()
        };
        if shot {
            pos.weapon.set_kind(weapon_type::BULLET);
        }
        let mut buf = Vec::new();
        pos.encode(&mut buf);
        self.send(p, &buf);
    }
}

#[test]
fn an_arena_with_a_pack_counts_each_npc_tick_and_its_hit_tracking() {
    let mut h = H::new(true);
    let p = h.join("Gunner", "");
    let q = h.join("Idler", "quiet");
    let (packed, quiet) = (h.arena_of(p), h.arena_of(q));
    assert_ne!(packed, quiet);
    assert!(npc::has_world(&h.zone, packed));
    assert!(!npc::has_world(&h.zone, quiet));
    let before = world::timings(&h.zone, packed);
    assert!(before.ticks > 0, "the world steps from its build on");
    // a second of zone ticks, one npc tick each, and bullets fired at the
    // flecks from below
    for t in 0..100 {
        h.fly(p, (8040, 8300), t % 10 == 0);
        h.fly(q, (8040, 8300), t % 10 == 0);
        h.tick(1);
    }
    let after = world::timings(&h.zone, packed);
    assert_eq!(after.ticks - before.ticks, 100, "one a tick");
    assert!(after.tick_ns > before.tick_ns, "{after:?}");
    // the ten shots taken, and the tap's steps of them in flight
    assert!(after.track_calls - before.track_calls >= 10, "{after:?}");
    assert!(after.track_ns > before.track_ns, "{after:?}");
    // one shot, as it comes in: the tap takes it
    h.tick(300);
    let before = world::timings(&h.zone, packed);
    h.fly(p, (8040, 8300), true);
    let shot = world::timings(&h.zone, packed);
    assert_eq!(shot.track_calls - before.track_calls, 1, "the shot");
    assert!(shot.track_ns > before.track_ns);
    assert_eq!(shot.ticks, before.ticks, "no tick yet");
    // and the next tick steps it in flight
    h.tick(1);
    let stepped = world::timings(&h.zone, packed);
    assert_eq!(stepped.ticks - shot.ticks, 1);
    assert_eq!(stepped.track_calls - shot.track_calls, 1, "its step");
    // no pack: no world, no npc tick, no tracking
    assert_eq!(world::timings(&h.zone, quiet), Timings::default());
}

#[test]
fn shots_far_from_every_npc_are_not_tracked() {
    let mut h = H::new(true);
    let p = h.join("Wide", "");
    let a = h.arena_of(p);
    let before = world::timings(&h.zone, a);
    for t in 0..100 {
        h.fly(p, (2000, 2000), t % 10 == 0);
        h.tick(1);
    }
    let after = world::timings(&h.zone, a);
    assert_eq!(after.ticks - before.ticks, 100);
    assert_eq!(after.track_calls, before.track_calls, "{after:?}");
    assert_eq!(after.track_ns, before.track_ns);
}

#[test]
fn a_zone_with_no_npc_pack_steps_no_world_and_taps_nothing() {
    let mut h = H::new(false);
    let p = h.join("Plain", "");
    let q = h.join("Quiet", "quiet");
    for t in 0..100 {
        h.fly(p, (8040, 8300), t % 10 == 0);
        h.fly(q, (8040, 8300), t % 10 == 0);
        h.tick(1);
    }
    assert!(!npc::tap_registered(&h.zone), "no weapon tap");
    for x in [p, q] {
        let a = h.arena_of(x);
        assert!(!npc::has_world(&h.zone, a));
        assert_eq!(world::timings(&h.zone, a), Timings::default());
    }
}
