//! The server-side estimate of NPCs' hits on players (oss-server#432): an
//! NPC's shot is flown in the arena's oss-sim copy and tested against where
//! the players' positions put them. Every name, pack and map here is
//! invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::position::{C2SPosition, status};
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::npc;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

/// A hostile that closes to between 100 and 300 px of whoever comes near
/// and fires aimed bullets at them.
const HUNTER: &str = "format = 1\nid = \"hunter\"\nname = \"Hunter\"\nattitude = \"hostile\"\nflight = \"drone\"\n\
[stats]\nhp = 1000\nship = 1\nspeed = 600\nposition_hz = 20\n\
[behaviour]\ninitial = \"w\"\naggro_radius = 600\nleash = { radius = 3000 }\n\
states = [\n\
  { id = \"w\", kind = \"wander\", region = \"field\" },\n\
  { id = \"fight\", kind = \"chase\", keep = [100, 300] },\n\
]\n\
on = [ { from = \"w\", when = \"aggro\", to = \"fight\" } ]\n\
[[skill]]\nid = \"shoot\"\ncooldown_ms = 300\nsteps = [\n\
  { at_ms = 0, do = \"emit\", pattern = \"aimed\", target = \"top_threat\", weapon = \"bullet\", level = 1 },\n\
]\n";

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An open map with a region `field` round the hunter's spawn.
fn level() -> Vec<u8> {
    use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap};
    let mut tiles = RegionBitmap::new();
    for x in 495..505 {
        for y in 495..505 {
            tiles.set(x, y, true);
        }
    }
    Level {
        metadata: Some(Metadata {
            reserved: 0,
            chunks: vec![Chunk::Region(Region::new("field", &tiles))],
        }),
        ..Level::default()
    }
    .to_bytes()
}

fn zone_dir() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-hitest-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let arena = "[General]\nMap = open.lvl\n\
         [Bullet]\nBulletDamageLevel = 200\nBulletDamageUpgrade = 100\nBulletAliveTime = 550\n\
         [Warbird]\nBulletSpeed = 2000\n[Javelin]\nBulletSpeed = 2000\n\
         [Npc]\nPacks = packs/test.npcs\nSpawn1 = hunter 8000 8000\n";
    let files: Vec<(&str, Vec<u8>)> = vec![
        (
            "conf/global.conf",
            b"[Chat]\nMessageReliable = 1\n".to_vec(),
        ),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        ("conf/groupdef.conf", b"[default]\n".to_vec()),
        ("conf/staff.conf", Vec::new()),
        ("arenas/(default)/arena.conf", arena.as_bytes().to_vec()),
        ("maps/open.lvl", level()),
        (
            "packs/test.npcs/server/npcs/hunter.npc.toml",
            HUNTER.as_bytes().to_vec(),
        ),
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
        let dir = zone_dir();
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "shipvisual", "fake", "npc"]);
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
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

    /// Tells the zone `p` is at (`x`, `y`) moving at (`vx`, `vy`) pixels
    /// per 10 s, with status bits `st`.
    fn at(&mut self, p: PlayerId, (x, y): (i16, i16), (vx, vy): (i16, i16), st: u8) {
        let mut buf = Vec::new();
        C2SPosition {
            x,
            y,
            x_speed: vx,
            y_speed: vy,
            status: st,
            time: self.t as u32,
            energy: 1000,
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
    }

    /// The estimated hits, by pid, so far (those no report answered).
    fn estimated(&self) -> Vec<i64> {
        let a = self.arena();
        npc::with(&self.zone, |n| {
            n.arenas.get(&a).map(|st| st.estimated.clone())
        })
        .flatten()
        .unwrap_or_default()
    }

    /// Where the hunter is.
    fn hunter(&self) -> (i64, i64) {
        let a = self.arena();
        npc::with(&self.zone, |n| {
            n.arenas.get(&a).and_then(|st| {
                let s = st.world.summary();
                let h = s.as_array()?.first()?.clone();
                Some((h["x"].as_i64()?, h["y"].as_i64()?))
            })
        })
        .flatten()
        .expect("a hunter")
    }

    /// The weapons the hunter's body sent `p` this tick.
    fn shots(&mut self, p: PlayerId) -> usize {
        self.lo
            .take(p)
            .iter()
            .filter(|(d, _)| d[0] == oss_proto::s2c::kind::WEAPON)
            .count()
    }

    /// Brings `p` within the hunter's reach, at (8250, 8000), until it has
    /// closed in and stopped; then puts them 250 px due east of it, so its
    /// aimed shots, whose direction is one of a ship's 40, go straight at
    /// them. Returns that point.
    fn in_line(&mut self, p: PlayerId) -> (i16, i16) {
        for _ in 0..200 {
            self.at(p, (8250, 8000), (0, 0), 0);
            self.tick(1);
        }
        let (x, y) = self.hunter();
        ((x + 250) as i16, y as i16)
    }
}

/// A player who holds still in the hunter's line of fire, and whose client
/// never reports damage, is estimated hit.
#[test]
fn a_player_standing_in_the_line_of_fire_is_estimated_hit() {
    let mut h = H::new();
    let p = h.join("Wren");
    let at = h.in_line(p);
    let mut shots = 0;
    for _ in 0..300 {
        h.at(p, at, (0, 0), 0);
        h.tick(1);
        shots += h.shots(p);
    }
    assert!(shots > 0, "it fired");
    assert_eq!(h.estimated(), vec![i64::from(p.0)]);
}

/// One who keeps flying across the line of fire, gone from where each
/// aimed shot was aimed by the time it arrives, is not.
#[test]
fn a_player_flying_across_the_line_of_fire_is_not_estimated_hit() {
    let mut h = H::new();
    let p = h.join("Wren");
    let (x, y) = h.in_line(p);
    // north to south across it at 600 px/s
    let mut shots = 0;
    for i in 0..300i32 {
        let yi = i32::from(y) - 900 + i * 6;
        h.at(p, (x, yi as i16), (0, 6000), 0);
        h.tick(1);
        shots += h.shots(p);
    }
    assert!(shots > 0, "it fired");
    assert!(h.estimated().is_empty(), "{:?}", h.estimated());
}

/// One in a safe zone takes no damage, so isn't estimated hit.
#[test]
fn a_player_in_a_safe_zone_is_not_estimated_hit() {
    let mut h = H::new();
    let p = h.join("Wren");
    let at = h.in_line(p);
    let mut shots = 0;
    for _ in 0..300 {
        h.at(p, at, (0, 0), status::SAFEZONE);
        h.tick(1);
        shots += h.shots(p);
    }
    assert!(shots > 0, "it fired");
    assert!(h.estimated().is_empty(), "{:?}", h.estimated());
}
