//! Bricks that share tiles (oss-server#400, after #342): with
//! `Brick:CountBricksAsWalls`, when the older of two overlapping bricks
//! expires, the tiles of the newer one stay solid on the server's map.
//!
//! Two players' requests never overlap there: each brick is laid on open
//! tiles only, and the other's bricks are walls. A player's bricks share
//! tiles in two ways, both through the same expiry: a cage's four sides,
//! laid out together on the same map, share their corners; and a module's
//! brick (an NPC lock's, say) may be dropped over a player's.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, DropBrick, GoArena, Login};
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// How long a brick lasts here, `Brick:BrickTime`, in ticks; the zone adds
/// 10 for lag.
const BRICK_TIME: u64 = 100;

/// An empty level with one wall tile far from where the bricks go.
fn level() -> Vec<u8> {
    use oss_formats::{Level, TileEntry};
    Level {
        tiles: vec![TileEntry {
            x: 10,
            y: 10,
            tile: 1,
        }],
        ..Level::default()
    }
    .to_bytes()
}

/// A zone whose arenas drop players' bricks as a cage, 5 tiles across,
/// that last [`BRICK_TIME`] and count as walls.
fn zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "oss-bricks-overlap-{}-{nanos}-{n}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let arena = format!(
        "[General]\nMap = bricks.lvl\n[Brick]\nBrickMode = BRICK_CAGE\nBrickSpan = 5\n\
         BrickTime = {BRICK_TIME}\nCountBricksAsWalls = 1\n"
    );
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("conf/global.conf", Vec::new()),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        ("arenas/(default)/arena.conf", arena.into_bytes()),
        ("maps/bricks.lvl", level()),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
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
        let zone = ServerBuilder::new(&dir.0)
            .modules(DEFAULT_MODULES.to_vec())
            .build_zone()
            .expect("zone");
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

    /// Logs in as `name` and enters the public arena in a warbird.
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

    /// `p` asks for a brick at tile (`x`, `y`), as a client does.
    fn brick(&mut self, p: PlayerId, (x, y): (i16, i16)) {
        let mut buf = Vec::new();
        DropBrick { x, y }.encode(&mut buf);
        self.send(p, &buf);
    }

    fn arena(&self) -> ArenaId {
        self.zone.arenas.ids().into_iter().next().expect("an arena")
    }

    /// Whether the server's map has tile (`x`, `y`) solid.
    fn solid(&self, x: i32, y: i32) -> bool {
        oss_server::modules::mapdata::arena_map(&self.zone, self.arena())
            .expect("a map")
            .tile(x, y)
            != 0
    }
}

/// A cage dropped at (300, 300), 5 across: its top side is the row 298,
/// x 298 to 303, and its left side the column 298, y 298 to 303. They share
/// the corner (298, 298); the top's other corner, (303, 298), it shares with
/// the right side.
const TOP: (std::ops::RangeInclusive<i32>, i32) = (298..=303, 298);
const LEFT: (i32, std::ops::RangeInclusive<i32>) = (298, 298..=303);

#[test]
fn a_cage_corner_stays_solid_while_the_side_dropped_after_it_lives() {
    let mut h = H::new();
    let p = h.join("Cage Dropper");
    h.tick(5);
    // the top side is dropped first, at this tick, and the left side two
    // ticks after it (each brick's start time is one past the last)
    let dropped = h.t;
    h.brick(p, (300, 300));
    assert!(TOP.0.clone().all(|x| h.solid(x, TOP.1)), "the top side");
    assert!(LEFT.1.clone().all(|y| h.solid(LEFT.0, y)), "the left side");
    // one tick past the top side's time and the zone's 10 for lag, while
    // the left side lives; bricks expire when the next one drops, so drop
    // one far away
    h.tick(dropped + BRICK_TIME + 10 + 1 - h.t);
    h.brick(p, (700, 700));
    assert!(
        (299..=302).all(|x| !h.solid(x, TOP.1)),
        "the top side is gone between its corners"
    );
    assert!(
        LEFT.1.clone().all(|y| h.solid(LEFT.0, y)),
        "the left side, its corner with the top side included, stays solid"
    );
}

#[test]
fn a_module_brick_over_a_players_stays_solid_when_the_players_expires() {
    let mut h = H::new();
    let p = h.join("Cage Dropper");
    h.tick(5);
    h.brick(p, (300, 300));
    h.tick(BRICK_TIME / 2);
    // a module drops a brick over the top side's row, later
    let a = h.arena();
    oss_server::modules::bricks::drop_brick(&mut h.zone, a, 1, (298, 298, 303, 298));
    // past every side of the cage's time, not the module brick's
    h.tick(BRICK_TIME / 2 + 20);
    h.brick(p, (700, 700));
    assert!(
        LEFT.1.clone().skip(1).all(|y| !h.solid(LEFT.0, y)),
        "the cage is gone"
    );
    assert!(
        TOP.0.clone().all(|x| h.solid(x, TOP.1)),
        "the module's brick stays solid on the row the cage shared"
    );
    // and once it expires too, the row is open again
    h.tick(BRICK_TIME);
    h.brick(p, (900, 900));
    assert!(TOP.0.clone().all(|x| !h.solid(x, TOP.1)));
}
