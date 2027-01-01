//! The `npc` module: NPC packs from `[Npc] Packs`, spawn lines, fake players
//! for bodies and emitters with positions, `SHIP_VISUAL` for an NPC's radius,
//! reserved ships, the staff commands, teardown and unload; and the combat
//! outputs: weapons, kills, bounty and messages. Every name, pack and map
//! here is invented for the test.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, Via};
use oss_proto::position::{C2SPosition, S2CPosition, S2CWeapon, status};
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaman::{ArenaAction, ArenaActionKind};
use oss_server::modules::core as core_mod;
use oss_server::modules::game::SHIP_RESERVED;
use oss_server::modules::npc::{self, world};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const DRONE: &str = "format = 1\nid = \"drone\"\nname = \"Drone\"\nattitude = \"neutral\"\nflight = \"drone\"\n\
[stats]\nhp = 100\nship = 3\nspeed = 400\nposition_hz = 5\n\
[behaviour]\ninitial = \"w\"\nstates = [ { id = \"w\", kind = \"wander\", region = \"field\" } ]\n";

const WARDEN: &str = "format = 1\nid = \"warden\"\nname = \"Warden\"\nattitude = \"neutral\"\n\
classic_hp_bounty = true\n\
look = { sheet = \"art/warden.png\", sprite = \"warden\", radius = 40 }\n\
[stats]\nhp = 500\nship = 5\nfreq = 1234\nposition_hz = 20\n\
[[emitter]]\nid = \"gun\"\nship = 2\nat = [8400, 8400]\n\
[behaviour]\ninitial = \"i\"\nstates = [ { id = \"i\", kind = \"idle\" } ]\n";

/// An NPC with no health and a ship that doesn't exist.
const LOST: &str = "format = 1\nid = \"lost\"\nname = \"Lost\"\nattitude = \"neutral\"\n\
[stats]\nhp = 0\nship = 12\n\
[behaviour]\ninitial = \"w\"\nstates = [ { id = \"w\", kind = \"wander\", region = \"nowhere\" } ]\n";

/// A hostile drone (it flies as one, instantly): wanders, aggroes, chases and fires, flees when hurt,
/// and goes home on its leash.
const HUNTER: &str = "format = 1\nid = \"hunter\"\nname = \"Hunter\"\nattitude = \"hostile\"\nflight = \"drone\"\n\
classic_hp_bounty = true\n\
[stats]\nhp = 100\nship = 1\nspeed = 600\nposition_hz = 20\n\
[behaviour]\ninitial = \"w\"\naggro_radius = 400\nleash = { radius = 1200 }\n\
states = [\n\
  { id = \"w\", kind = \"wander\", region = \"field\" },\n\
  { id = \"fight\", kind = \"chase\", keep = [100, 300] },\n\
  { id = \"run\", kind = \"flee\" },\n\
  { id = \"home\", kind = \"return\", heal = true },\n\
]\n\
on = [\n\
  { from = \"w\", when = \"aggro\", to = \"fight\" },\n\
  { from = \"*\", when = \"hp < 0.3\", to = \"run\" },\n\
  { from = \"*\", when = \"leash\", to = \"home\" },\n\
  { from = \"home\", when = \"home_reached\", to = \"w\" },\n\
]\n\
[dialogue]\nbarks = [ { when = \"aggro\", lines = [\"Got you.\"] } ]\n\
[[skill]]\nid = \"shoot\"\ncooldown_ms = 500\nsteps = [\n\
  { at_ms = 0, do = \"say\", text = \"Hunt!\", to = \"arena\" },\n\
  { at_ms = 0, do = \"emit\", pattern = \"aimed\", target = \"top_threat\", weapon = \"bullet\", level = 2 },\n\
]\n";

/// An idle hostile of the social group `pack`.
const PUP: &str = "format = 1\nid = \"pup\"\nname = \"Pup\"\nattitude = \"hostile\"\n\
[stats]\nhp = 100\nship = 2\nspeed = 300\n\
[behaviour]\ninitial = \"i\"\naggro_radius = 300\nsocial = { group = \"pack\", radius = 600 }\n\
states = [ { id = \"i\", kind = \"idle\" } ]\n";

/// A sprayer: a ring of 40 every 100 ms from a hidden emitter that stands
/// in a region, and mines around itself from its body.
const SPRAY: &str = "format = 1\nid = \"spray\"\nname = \"Spray\"\nattitude = \"hostile\"\nflight = \"drone\"\n\
[stats]\nhp = 1000\nship = 4\n\
[behaviour]\ninitial = \"i\"\naggro_radius = 600\nstates = [ { id = \"i\", kind = \"idle\" } ]\n\
[[emitter]]\nid = \"vent\"\nship = 6\nat = \"vent\"\n\
[[skill]]\nid = \"ring\"\nemitters = [\"vent\"]\nsteps = [\n\
  { at_ms = 0, do = \"emit\", pattern = \"ring\", count = 40, shots = 1000, every_ms = 100 },\n\
]\n";

/// A still target with a weak point above its body.
const DUMMY: &str = "format = 1\nid = \"dummy\"\nname = \"Dummy\"\nattitude = \"neutral\"\n\
[stats]\nhp = 10000\nship = 6\nradius = 20\n\
[behaviour]\ninitial = \"i\"\nstates = [ { id = \"i\", kind = \"idle\" } ]\n\
[[part]]\nid = \"eye\"\noffset = [0, -40]\nradius = 8\nmult = 3.0\n";

/// A target that takes no damage.
const ROCK: &str = "format = 1\nid = \"rock\"\nname = \"Rock\"\nattitude = \"neutral\"\n\
[stats]\nhp = 500\nship = 7\ninvulnerable = true\n\
[behaviour]\ninitial = \"i\"\nstates = [ { id = \"i\", kind = \"idle\" } ]\n";

const GROUPS: &str = "[default]\ncmd_npc = 1\ncmd_npcstatus = 1\n\
[smod]\ncmd_npc = 1\ncmd_npcstatus = 1\nmanagenpcs\n";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A level whose regions are `(name, x0..x1, y0..y1)` squares of tiles.
fn level_with(regions: &[(&str, std::ops::Range<u32>, std::ops::Range<u32>)]) -> Vec<u8> {
    use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap};
    let chunks = regions
        .iter()
        .map(|(name, xs, ys)| {
            let mut tiles = RegionBitmap::new();
            for x in xs.clone() {
                for y in ys.clone() {
                    tiles.set(x, y, true);
                }
            }
            Chunk::Region(Region::new(*name, &tiles))
        })
        .collect();
    Level {
        metadata: Some(Metadata {
            reserved: 0,
            chunks,
        }),
        ..Level::default()
    }
    .to_bytes()
}

/// A zone whose default arena has the `[Npc]` lines `npc`, with the drone
/// and warden pack at `packs/test.npcs` (and `lost` too when `broken`).
fn zone(npc: &str, broken: bool, global: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-npc-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let arena = format!(
        "[General]\nMap = npc-test.lvl\n\
         [Bullet]\nBulletDamageLevel = 200\nBulletDamageUpgrade = 100\nBulletAliveTime = 550\n\
         [Bomb]\nBombDamageLevel = 800\nBombExplodePixels = 80\nBombAliveTime = 800\n\
         [Warbird]\nBulletSpeed = 2000\nBombSpeed = 1500\n[Npc]\n{npc}"
    );
    let mut files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            format!("[Chat]\nMessageReliable = 1\n{global}").into_bytes(),
        ),
        // staff groups need a checked password
        (
            "conf/passwd.conf".into(),
            format!(
                "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[Users]\nstaffer = {}\n",
                oss_server::modules::auth_file::hash_password("staffer", "x")
            )
            .into_bytes(),
        ),
        ("conf/groupdef.conf".into(), GROUPS.as_bytes().to_vec()),
        (
            "conf/staff.conf".into(),
            b"[(global)]\nstaffer = smod\n".to_vec(),
        ),
        ("arenas/(default)/arena.conf".into(), arena.into_bytes()),
        (
            "maps/npc-test.lvl".into(),
            level_with(&[("field", 500..520, 500..520), ("vent", 600..601, 500..501)]),
        ),
        (
            "packs/test.npcs/server/npcs/drone.npc.toml".into(),
            DRONE.as_bytes().to_vec(),
        ),
        (
            "packs/test.npcs/server/npcs/warden.npc.toml".into(),
            WARDEN.as_bytes().to_vec(),
        ),
        (
            "packs/test.npcs/server/npcs/hunter.npc.toml".into(),
            HUNTER.as_bytes().to_vec(),
        ),
        (
            "packs/test.npcs/server/npcs/pup.npc.toml".into(),
            PUP.as_bytes().to_vec(),
        ),
        (
            "packs/test.npcs/server/npcs/spray.npc.toml".into(),
            SPRAY.as_bytes().to_vec(),
        ),
        (
            "packs/test.npcs/server/npcs/dummy.npc.toml".into(),
            DUMMY.as_bytes().to_vec(),
        ),
        (
            "packs/test.npcs/server/npcs/rock.npc.toml".into(),
            ROCK.as_bytes().to_vec(),
        ),
    ];
    if broken {
        files.push((
            "packs/test.npcs/server/npcs/lost.npc.toml".into(),
            LOST.as_bytes().to_vec(),
        ));
    }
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
    fn new(npc: &str) -> Self {
        Self::with(npc, false)
    }

    fn with(npc: &str, broken: bool) -> Self {
        Self::zone_of(zone(npc, broken, ""))
    }

    /// The zone of `dir`, with the npc module and what it uses.
    fn zone_of(dir: TempDir) -> Self {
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

    /// Logs in (offering `ship_visual` when `granted`) and enters the public
    /// arena in `ship`.
    fn join(&mut self, name: &str, ship: u8, granted: bool) -> PlayerId {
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
        if granted {
            let f = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities {
                    ship_visual: true,
                    ..Capabilities::default()
                },
                packs: vec![],
            }));
            self.send(p, &f.encode(Via::DATAGRAM).expect("encode"));
            self.tick(2);
        }
        let mut buf = Vec::new();
        GoArena {
            ship,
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

    /// Tells the zone `p` is at (`x`, `y`) pixels.
    fn move_to(&mut self, p: PlayerId, x: i16, y: i16) {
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
    }

    fn command(&mut self, p: PlayerId, text: &str) -> Vec<String> {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(2);
        self.chat(p)
    }

    fn chat(&mut self, p: PlayerId) -> Vec<String> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
            .map(|(d, _)| {
                String::from_utf8_lossy(&S2CChat::decode(&d).expect("chat").0.text).into_owned()
            })
            .collect()
    }

    /// Fake players named `name`.
    fn fakes_named(&self, name: &str) -> Vec<PlayerId> {
        self.zone
            .players
            .iter()
            .filter(|p| p.kind == ClientKind::Fake && p.name == name)
            .map(|p| p.id)
            .collect()
    }

    fn one(&self, name: &str) -> PlayerId {
        let f = self.fakes_named(name);
        assert_eq!(f.len(), 1, "one fake named {name}");
        f[0]
    }
}

/// Positions (x, y, status) of player `t` in what was sent.
fn positions(pkts: &[(Vec<u8>, oss_server::net::SendFlags)], t: PlayerId) -> Vec<(i16, i16, u8)> {
    pkts.iter()
        .filter_map(|(d, _)| match d[0] {
            s2c::kind::WEAPON => {
                let w = S2CWeapon::decode(d).expect("weapon");
                (w.player_id == t.0).then_some((w.x, w.y, w.status))
            }
            s2c::kind::POSITION => {
                let p = S2CPosition::decode(d).expect("position");
                (u16::from(p.player_id) == t.0).then_some((p.x, p.y, p.status))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn an_arena_without_packs_has_no_world() {
    let mut h = H::new("ReservedShips = Shark\n");
    h.join("pilot", 8, false);
    let a = h.arena();
    h.tick(200);
    assert!(!npc::has_world(&h.zone, a));
    assert_eq!(npc::alive(&h.zone, None), 0);
    assert!(h.zone.players.iter().all(|p| p.kind != ClientKind::Fake));
}

#[test]
fn the_pack_loads_and_spawn_lines_place_npcs() {
    let mut h =
        H::new("Packs = packs/test.npcs\nSpawn1 = drone 8100 8100\nSpawn2 = warden 8300 8300\n");
    h.join("viewer", 8, false);
    let a = h.arena();
    assert!(
        npc::has_world(&h.zone, a),
        "{:?}",
        world::build(&h.zone, a).err()
    );
    h.tick(5);
    assert_eq!(npc::alive(&h.zone, Some(a)), 2);
    let drone = h.one("Drone");
    let warden = h.one("Warden");
    let gun = h.one("Warden·gun");
    let (d, w, g) = (
        h.zone.players.get(drone).expect("drone"),
        h.zone.players.get(warden).expect("warden"),
        h.zone.players.get(gun).expect("gun"),
    );
    assert_eq!((d.ship.0, d.freq, d.arena), (2, 9999, Some(a)));
    assert_eq!((w.ship.0, w.freq), (4, 1234));
    assert_eq!((g.ship.0, g.freq), (1, 1234));
    let mut fakes = world::fakes_of(&h.zone, a);
    fakes.sort();
    let mut want = vec![drone, warden, gun];
    want.sort();
    assert_eq!(fakes, want);
}

#[test]
fn positions_go_out_at_position_hz_and_emitters_are_hidden() {
    let mut h =
        H::new("Packs = packs/test.npcs\nSpawn1 = drone 8100 8100\nSpawn2 = warden 8300 8300\n");
    let viewer = h.join("viewer", 0, false);
    h.move_to(viewer, 8200, 8200);
    h.tick(10);
    h.lo.take(viewer);
    let (drone, gun) = (h.one("Drone"), h.one("Warden·gun"));
    let mut seen = Vec::new();
    for _ in 0..200 {
        h.move_to(viewer, 8200, 8200);
        h.tick(1);
        seen.extend(h.lo.take(viewer));
    }
    // two seconds: the warden (position_hz 20, idle) at the arena's 10 a
    // second, the drone at its own position_hz of 5 (10), and besides at
    // once on each stop and start and, at most once every 4 ticks, on a new
    // heading (tests/npc_net.rs): 13 here, wandering between two points
    let w = positions(&seen, h.one("Warden"));
    assert!((18..=21).contains(&w.len()), "{} warden positions", w.len());
    let d = positions(&seen, drone);
    assert!((9..=16).contains(&d.len()), "{} drone positions", d.len());
    let field = 500 * 16..520 * 16;
    assert!(
        d.iter()
            .all(|&(x, y, _)| field.contains(&x) && field.contains(&y)),
        "{d:?}"
    );
    assert!(
        d.windows(2).any(|w| w[0].0 != w[1].0 || w[0].1 != w[1].1),
        "the drone wanders"
    );
    // the emitter stands at its point, stealthed and cloaked
    let g = h.zone.players.get(gun).expect("gun");
    assert_eq!((g.pos.x, g.pos.y), (8400, 8400));
    assert_eq!(
        g.pos.status & (status::STEALTH | status::CLOAK),
        status::STEALTH | status::CLOAK
    );
    let body = h.zone.players.get(drone).expect("drone");
    assert_eq!(body.pos.status & (status::STEALTH | status::CLOAK), 0);
}

#[test]
fn only_the_body_carries_the_health_bounty() {
    let mut h = H::new("Packs = packs/test.npcs\nSpawn1 = warden 8300 8300\n");
    let viewer = h.join("viewer", 0, false);
    let seen = h.hold(viewer, 8200, 8200, 50);
    for (name, expected) in [("Warden", 100), ("Warden·gun", 0)] {
        let pid = h.one(name);
        let bounties: Vec<_> = seen
            .iter()
            .filter(|(d, _)| d[0] == s2c::kind::POSITION)
            .map(|(d, _)| S2CPosition::decode(d).expect("position"))
            .filter(|p| u16::from(p.player_id) == pid.0)
            .map(|p| p.bounty)
            .collect();
        assert!(!bounties.is_empty(), "{name}");
        assert!(
            bounties.iter().all(|&b| b == expected),
            "{name}: {bounties:?}"
        );
    }
}

#[test]
fn an_npc_radius_reaches_only_granted_clients() {
    let mut h = H::new("Packs = packs/test.npcs\n");
    let granted = h.join("granted", 8, true);
    let classic = h.join("classic", 8, false);
    let staffer = h.join("staffer", 8, false);
    h.lo.take(granted);
    let said = h.command(staffer, "?npc spawn warden 8300 8300");
    assert!(
        said.iter().any(|l| l.starts_with("Spawned warden")),
        "{said:?}"
    );
    h.tick(3);
    let warden = h.one("Warden");
    let visuals: Vec<ext::ShipVisual> =
        h.lo.take(granted)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&ext::TYPE))
            .filter_map(
                |(d, _)| match Frame::decode(&d, Via::DATAGRAM).expect("frame").message {
                    Message::ShipVisual(v) => Some(v),
                    _ => None,
                },
            )
            .collect();
    assert_eq!(visuals.len(), 1, "{visuals:?}");
    assert_eq!(
        (visuals[0].pid, visuals[0].radius_px, visuals[0].ship_kind),
        (warden.0, 40, 4)
    );
    let to_classic =
        h.lo.take(classic)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&ext::TYPE))
            .count();
    assert_eq!(to_classic, 0);
    // a granted client entering later hears it too
    let late = h.join_keeping("late", true);
    assert!(
        late.iter().any(|v| v.pid == warden.0 && v.radius_px == 40),
        "{late:?}"
    );
}

impl H {
    /// Like [`H::join`] in spectator mode, returning the `SHIP_VISUAL`s it got.
    fn join_keeping(&mut self, name: &str, granted: bool) -> Vec<ext::ShipVisual> {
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
        if granted {
            let f = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities {
                    ship_visual: true,
                    ..Capabilities::default()
                },
                packs: vec![],
            }));
            self.send(p, &f.encode(Via::DATAGRAM).expect("encode"));
            self.tick(2);
        }
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            arena: FixedStr::new(b""),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(20);
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&ext::TYPE))
            .filter_map(
                |(d, _)| match Frame::decode(&d, Via::DATAGRAM).expect("frame").message {
                    Message::ShipVisual(v) => Some(v),
                    _ => None,
                },
            )
            .collect()
    }
}

#[test]
fn reserved_ships_are_refused_to_players() {
    let mut h = H::new("ReservedShips = Shark, 2\n");
    let p = h.join("pilot", 8, false);
    h.send(p, &[c2s::kind::SET_SHIP, 7]);
    h.tick(2);
    assert_eq!(h.zone.players.get(p).expect("pilot").ship.0, 8);
    assert!(h.chat(p).iter().any(|l| l == SHIP_RESERVED));
    h.send(p, &[c2s::kind::SET_SHIP, 1]);
    h.tick(2);
    assert_eq!(
        h.zone.players.get(p).expect("pilot").ship.0,
        8,
        "Javelin is ship 2"
    );
    h.send(p, &[c2s::kind::SET_SHIP, 0]);
    h.tick(2);
    assert_eq!(
        h.zone.players.get(p).expect("pilot").ship.0,
        0,
        "a Warbird is allowed"
    );
}

#[test]
fn staff_commands_spawn_list_and_despawn_and_others_are_refused() {
    let mut h = H::new("Packs = packs/test.npcs\nMaxPerArena = 2\n");
    let staffer = h.join("staffer", 8, false);
    let player = h.join("player", 8, false);
    let a = h.arena();
    // the arena has packs, so it has a world, with no NPCs yet
    assert!(npc::has_world(&h.zone, a));
    let said = h.command(player, "?npc spawn drone 8100 8100");
    assert!(said.iter().any(|l| l.contains("managenpcs")), "{said:?}");
    assert_eq!(npc::alive(&h.zone, Some(a)), 0);

    let said = h.command(staffer, "?npc spawn drone 8100 8100");
    assert!(said.iter().any(|l| l == "Spawned drone as #0."), "{said:?}");
    let said = h.command(staffer, "?npc spawn drone 8150 8100");
    assert!(said.iter().any(|l| l == "Spawned drone as #1."), "{said:?}");
    let said = h.command(staffer, "?npc spawn drone 8150 8150");
    assert!(said.iter().any(|l| l == "full"), "{said:?}");
    let said = h.command(staffer, "?npc spawn nobody");
    assert!(said.iter().any(|l| l.contains("No NPC nobody")), "{said:?}");
    assert_eq!(h.fakes_named("Drone").len(), 2);

    let said = h.command(staffer, "?npc list");
    assert!(said.iter().any(|l| l.starts_with("NPCs: 2")), "{said:?}");
    assert!(
        said.iter().any(|l| l.starts_with("#1 drone 100/100 hp")),
        "{said:?}"
    );
    let said = h.command(staffer, "?npcstatus");
    assert!(
        said.iter()
            .any(|l| l.starts_with("NPCs 2/64, fake players 2/96")),
        "{said:?}"
    );

    let said = h.command(staffer, "?npc despawn 0");
    assert!(said.iter().any(|l| l == "NPC #0 removed."), "{said:?}");
    assert_eq!(h.fakes_named("Drone").len(), 1);
    let said = h.command(staffer, "?npc kill 1");
    assert!(said.iter().any(|l| l == "NPC #1 killed."), "{said:?}");
    h.tick(2);
    assert!(h.fakes_named("Drone").is_empty());
    let said = h.command(staffer, "?npc status 1");
    assert!(said.iter().any(|l| l == "No NPC #1 here."), "{said:?}");
}

#[test]
fn a_world_is_dropped_a_minute_after_its_last_npc() {
    let mut h = H::new("Packs = packs/test.npcs\nSpawn1 = drone 8100 8100\n");
    let staffer = h.join("staffer", 8, false);
    let a = h.arena();
    h.command(staffer, "?npc despawn 0");
    assert!(npc::has_world(&h.zone, a));
    h.tick(5800);
    assert!(npc::has_world(&h.zone, a), "still kept before 60 s");
    h.tick(400);
    assert!(!npc::has_world(&h.zone, a), "dropped after 60 s");
    // a later spawn builds it again, without the spawn lines
    let said = h.command(staffer, "?npc spawn warden 8300 8300");
    assert!(
        said.iter().any(|l| l == "Spawned warden as #0."),
        "{said:?}"
    );
    assert!(npc::has_world(&h.zone, a));
    h.tick(2);
    assert!(h.fakes_named("Drone").is_empty());
    assert_eq!(h.fakes_named("Warden").len(), 1);
}

#[test]
fn an_invalid_pack_spawns_nothing() {
    let mut h = H::with("Packs = packs/test.npcs\nSpawn1 = drone 8100 8100\n", true);
    h.join("pilot", 8, false);
    let a = h.arena();
    h.tick(10);
    assert!(!npc::has_world(&h.zone, a));
    match world::build(&h.zone, a) {
        Err(world::BuildError::Pack(problems)) => {
            assert!(
                problems.iter().any(|p| p.contains("lost.npc.toml")),
                "{problems:?}"
            )
        }
        other => panic!("expected pack problems, got {:?}", other.err()),
    }
    assert!(h.zone.players.iter().all(|p| p.kind != ClientKind::Fake));
}

#[test]
fn unloading_the_module_ends_every_fake() {
    let mut h =
        H::new("Packs = packs/test.npcs\nSpawn1 = drone 8100 8100\nSpawn2 = warden 8300 8300\n");
    h.join("pilot", 8, false);
    h.tick(5);
    assert_eq!(
        h.zone
            .players
            .iter()
            .filter(|p| p.kind == ClientKind::Fake)
            .count(),
        3
    );
    oss_server::module::unload(&mut h.zone, "npc").expect("unload");
    assert!(h.zone.players.iter().all(|p| p.kind != ClientKind::Fake));
    assert!(!npc::has_world(&h.zone, h.arena()));
}

impl H {
    /// Sets `[Npc] key = value` in the arena's config, as a reload would.
    fn set_npc(&mut self, key: &str, value: &str) {
        let arena = self.arena();
        let a = self.zone.arenas.get_mut(arena).expect("arena");
        let mut cfg = (*a.cfg).clone();
        cfg.set("Npc", key, value);
        a.cfg = Arc::new(cfg);
        self.zone.fire(&ArenaAction {
            arena,
            action: ArenaActionKind::ConfChanged,
        });
        self.tick(2);
    }
}

#[test]
fn a_zone_built_on_one_thread_runs_npcs_on_another() {
    // the server builds the zone, loading modules, then runs it on its game thread
    let mut h = H::new("Packs = packs/test.npcs\nSpawn1 = drone 8100 8100\n");
    let got = std::thread::spawn(move || {
        let staffer = h.join("staffer", 8, false);
        h.tick(5);
        let a = h.arena();
        let first = (npc::has_world(&h.zone, a), npc::alive(&h.zone, Some(a)));
        let said = h.command(staffer, "?npc spawn warden 8300 8300");
        h.tick(2);
        (first, said, h.fakes_named("Warden").len())
    })
    .join()
    .expect("game thread");
    assert_eq!(got.0, (true, 1));
    assert!(
        got.1.iter().any(|l| l == "Spawned warden as #1."),
        "{:?}",
        got.1
    );
    assert_eq!(got.2, 1);
}

#[test]
fn spawns_past_max_npc_fake_are_refused() {
    // the warden needs two fakes (body and gun), each drone one
    let dir = zone(
        "Packs = packs/test.npcs\nSpawn1 = warden 8300 8300\nSpawn2 = drone 8100 8100\n",
        false,
        "[Npc]\nMaxNpcFake = 2\n",
    );
    let mut h = H::zone_of(dir);
    let staffer = h.join("staffer", 8, false);
    h.tick(5);
    let a = h.arena();
    // the spawn line's drone found no room and was removed
    assert_eq!(npc::alive(&h.zone, Some(a)), 1);
    assert_eq!(h.fakes_named("Warden").len(), 1);
    assert!(h.fakes_named("Drone").is_empty());
    let said = h.command(staffer, "?npc spawn drone 8100 8100");
    assert!(said.iter().any(|l| l == "full"), "{said:?}");
    assert!(h.fakes_named("Drone").is_empty());
    let said = h.command(staffer, "?npcstatus");
    assert!(
        said.iter().any(|l| l.contains("fake players 2/2")),
        "{said:?}"
    );
}

#[test]
fn destroying_the_arena_drops_its_world_and_fakes() {
    let mut h =
        H::new("Packs = packs/test.npcs\nSpawn1 = drone 8100 8100\nSpawn2 = warden 8300 8300\n");
    h.join("pilot", 8, false);
    h.tick(5);
    let a = h.arena();
    assert_eq!(world::fakes_of(&h.zone, a).len(), 3);
    h.zone.fire(&ArenaAction {
        arena: a,
        action: ArenaActionKind::Destroy,
    });
    assert!(!npc::has_world(&h.zone, a));
    assert!(h.zone.players.iter().all(|p| p.kind != ClientKind::Fake));
}

#[test]
fn a_world_dropped_while_the_worlds_are_taken_is_dropped_when_they_are_back() {
    let mut h = H::new("Packs = packs/test.npcs\nSpawn1 = drone 8100 8100\n");
    h.join("pilot", 8, false);
    h.tick(5);
    let a = h.arena();
    let taken = npc::take(&h.zone).expect("loaded");
    // as an arena destroyed by a handler running during a tick
    npc::drop_world(&mut h.zone, a);
    assert_eq!(h.fakes_named("Drone").len(), 1, "waits for the worlds");
    npc::put(&mut h.zone, taken);
    assert!(!npc::has_world(&h.zone, a));
    assert!(h.fakes_named("Drone").is_empty());
}

#[test]
fn a_config_change_applies_position_hz_at_once_and_rebuilds_for_engine_limits() {
    let mut h = H::new("Packs = packs/test.npcs\nSpawn1 = warden 8300 8300\n");
    let viewer = h.join("viewer", 0, false);
    let warden = h.one("Warden");
    let count = |h: &mut H| {
        let mut seen = Vec::new();
        for _ in 0..200 {
            h.move_to(viewer, 8300, 8250);
            h.tick(1);
            seen.extend(h.lo.take(viewer));
        }
        positions(&seen, warden).len()
    };
    let before = count(&mut h);
    assert!((18..=21).contains(&before), "{before} at 10 a second");
    h.set_npc("PositionHz", "20");
    let after = count(&mut h);
    assert!((38..=41).contains(&after), "{after} at 20 a second");
    let a = h.arena();
    let age = |h: &H| npc::with(&h.zone, |n| n.arenas.get(&a).map(|st| st.t)).flatten();
    assert!(
        age(&h).is_some_and(|t| t > 400),
        "the same world: {:?}",
        age(&h)
    );
    // an engine limit rebuilds the world, placing the spawn lines again
    h.set_npc("MaxPerArena", "5");
    assert!(
        age(&h).is_some_and(|t| t < 10),
        "a new world: {:?}",
        age(&h)
    );
    assert_eq!(npc::alive(&h.zone, Some(a)), 1);
    assert_eq!(h.fakes_named("Warden").len(), 1);
}

/// One NPC as the engine sees it.
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    npc: usize,
    id: String,
    state: String,
    hp: i64,
    x: i64,
    y: i64,
    target: Option<i64>,
}

impl H {
    /// The arena's NPCs, living or not, as the engine sees them.
    fn npcs(&self) -> Vec<Seen> {
        let a = self.arena();
        npc::with(&self.zone, |n| {
            n.arenas.get(&a).map(|st| {
                st.world
                    .run(|eng| eng.summary())
                    .expect("the world is free")
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|x| x["alive"].as_bool() == Some(true))
                    .map(|x| Seen {
                        npc: x["npc"].as_u64().unwrap_or(0) as usize,
                        id: x["id"].as_str().unwrap_or("").to_owned(),
                        state: x["state"].as_str().unwrap_or("").to_owned(),
                        hp: x["hp"].as_i64().unwrap_or(0),
                        x: x["x"].as_i64().unwrap_or(0),
                        y: x["y"].as_i64().unwrap_or(0),
                        target: x["target"].as_i64(),
                    })
                    .collect()
            })
        })
        .flatten()
        .unwrap_or_default()
    }

    fn npc(&self, id: &str) -> Seen {
        let all: Vec<Seen> = self.npcs().into_iter().filter(|n| n.id == id).collect();
        assert_eq!(all.len(), 1, "one living {id}: {all:?}");
        all[0].clone()
    }

    /// A player's shot hitting NPC `n`, as the weapon tap will report it.
    fn hit(&mut self, n: usize, p: PlayerId, damage: i64) {
        let a = self.arena();
        npc::with(&self.zone, |w| {
            w.arenas
                .get_mut(&a)
                .expect("a world")
                .world
                .run(|eng| eng.hit(n, i64::from(p.0), None, "bullet", damage))
        })
        .expect("loaded");
    }

    /// Ticks `n` times with `p` held at (`x`, `y`), keeping what was sent to
    /// `p`.
    fn hold(
        &mut self,
        p: PlayerId,
        x: i16,
        y: i16,
        n: u64,
    ) -> Vec<(Vec<u8>, oss_server::net::SendFlags)> {
        let mut seen = Vec::new();
        for _ in 0..n {
            self.move_to(p, x, y);
            self.tick(1);
            seen.extend(self.lo.take(p));
        }
        seen
    }
}

fn dist(a: (i64, i64), b: (i64, i64)) -> i64 {
    let (dx, dy) = (a.0 - b.0, a.1 - b.1);
    ((dx * dx + dy * dy) as f64).sqrt() as i64
}

/// The weapon packets of player `t` in what was sent: (x, y, weapon type, level).
fn weapons(pkts: &[(Vec<u8>, oss_server::net::SendFlags)], t: PlayerId) -> Vec<(i16, i16, u8, u8)> {
    pkts.iter()
        .filter(|(d, _)| d[0] == s2c::kind::WEAPON)
        .map(|(d, _)| S2CWeapon::decode(d).expect("weapon"))
        .filter(|w| w.player_id == t.0 && w.weapon.kind() != 0)
        .map(|w| (w.x, w.y, w.weapon.kind(), w.weapon.level()))
        .collect()
}

/// Chat lines (sound, text) in what was sent.
fn chats(pkts: &[(Vec<u8>, oss_server::net::SendFlags)]) -> Vec<(u8, String)> {
    pkts.iter()
        .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
        .map(|(d, _)| {
            let c = S2CChat::decode(d).expect("chat").0;
            (c.sound, String::from_utf8_lossy(&c.text).into_owned())
        })
        .collect()
}

/// The kill packets (killer, killed) in what was sent.
fn kills(pkts: &[(Vec<u8>, oss_server::net::SendFlags)]) -> Vec<(i16, i16)> {
    pkts.iter()
        .filter(|(d, _)| d.first() == Some(&s2c::kind::KILL))
        .map(|(d, _)| {
            let k = s2c::Kill::decode(d).expect("kill");
            (k.killer, k.killed)
        })
        .collect()
}

#[test]
fn a_wandering_drone_aggroes_chases_fires_and_flees() {
    let mut h = H::new("Packs = packs/test.npcs\nSpawn1 = hunter 8000 8160\n");
    let pilot = h.join("pilot", 0, false);
    let hunter = h.one("Hunter");
    // out of its aggro radius, it wanders
    h.hold(pilot, 9000, 8160, 50);
    assert_eq!(h.npc("hunter").state, "w");
    // within 400 px: it takes the pilot and closes to its keep range
    let seen = h.hold(pilot, 8400, 8160, 300);
    let n = h.npc("hunter");
    assert_eq!(
        (n.state.as_str(), n.target),
        ("fight", Some(i64::from(pilot.0)))
    );
    assert!(dist((n.x, n.y), (8400, 8160)) <= 310, "it chased: {n:?}");
    // and fires level-2 bullets at it, from its body
    let shots = weapons(&seen, hunter);
    assert!(shots.len() >= 4, "{shots:?}");
    assert!(
        shots
            .iter()
            .all(|&(_, _, kind, level)| kind == 1 && level == 1),
        "{shots:?}"
    );
    // hurt below 30 % it flees
    h.hit(n.npc, pilot, 75);
    h.hold(pilot, 8400, 8160, 5);
    let before = dist((h.npc("hunter").x, h.npc("hunter").y), (8400, 8160));
    h.hold(pilot, 8400, 8160, 100);
    let n = h.npc("hunter");
    assert_eq!(n.state, "run");
    assert!(
        dist((n.x, n.y), (8400, 8160)) > before + 200,
        "it fled: {n:?} from {before}"
    );
}

#[test]
fn social_aggro_pulls_its_group() {
    let mut h = H::new(
        "Packs = packs/test.npcs\nSpawn1 = pup 8000 8000\nSpawn2 = pup 8500 8000\nSpawn3 = pup 9300 8000\n",
    );
    let pilot = h.join("pilot", 0, false);
    h.hold(pilot, 8100, 8000, 20);
    let pid = Some(i64::from(pilot.0));
    let by_x = |h: &H| {
        let mut v = h.npcs();
        v.sort_by_key(|n| n.x);
        v.into_iter().map(|n| n.target).collect::<Vec<_>>()
    };
    // the nearest took aggro; the second, 500 px off and out of its own
    // radius, was pulled; the third, 1300 px off, was not
    assert_eq!(by_x(&h), vec![pid, pid, None]);
}

#[test]
fn leash_returns_it_home_and_heals_it() {
    let mut h = H::new("Packs = packs/test.npcs\nSpawn1 = hunter 8000 8160\n");
    let pilot = h.join("pilot", 0, false);
    h.hold(pilot, 8300, 8160, 100);
    let n = h.npc("hunter");
    assert_eq!(n.state, "fight");
    h.hit(n.npc, pilot, 40);
    h.tick(2);
    assert_eq!(h.npc("hunter").hp, 60);
    // lead it away: it follows past its 1200 px leash, then turns home
    let mut states = Vec::new();
    for x in (8300..10_000).step_by(5) {
        h.hold(pilot, x as i16, 8160, 1);
        states.push(h.npc("hunter").state);
    }
    assert!(states.iter().any(|s| s == "home"), "it was leashed");
    h.hold(pilot, 10_000, 8160, 600);
    let n = h.npc("hunter");
    assert_eq!(n.hp, 100, "healed: {n:?}");
    assert!(dist((n.x, n.y), (8000, 8160)) < 400, "home: {n:?}");
}

#[test]
fn the_emit_budgets_drop_and_count_the_excess() {
    let mut h = H::new("Packs = packs/test.npcs\nSpawn1 = spray 8160 8160\nEmitsPerNpc = 50\n");
    let staffer = h.join("staffer", 0, false);
    let vent = h.one("Spray·vent");
    // two seconds in its aggro radius, near enough to see the vent's shots
    let seen = h.hold(staffer, 8600, 8100, 200);
    let shots = weapons(&seen, vent);
    // 50 a second (200 ticks touch three of the engine's seconds), each
    // from the body's nose (npc 0.16.0: an emitter does not move the shots),
    // the spray facing down, 14 pixels below its middle
    assert!((80..=150).contains(&shots.len()), "{}", shots.len());
    assert!(
        shots.iter().all(|&(x, y, _, _)| (x, y) == (8160, 8174)),
        "{:?}",
        &shots[..3]
    );
    // between emits the vent stands where it last fired from
    let (x, y, _) = *positions(&seen, vent).last().expect("the vent's positions");
    assert_eq!((x, y), (8160, 8174));
    let said = h.command(staffer, "?npcstatus");
    let line = said
        .iter()
        .find(|l| l.starts_with("Emits "))
        .unwrap_or_else(|| panic!("{said:?}"));
    // every ring is 40; what was not sent was dropped and counted
    let nums: Vec<u64> = line
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|w| w.parse().ok())
        .collect();
    let (emits, sent, dropped) = (nums[0], nums[1], nums[2]);
    assert!(sent >= shots.len() as u64, "{line}");
    assert!(dropped > sent, "{line}");
    assert_eq!(sent + dropped, emits * 40, "{line}");
}

#[test]
fn a_classic_client_sees_npc_weapons_kills_bounty_and_messages() {
    let mut h = H::new("Packs = packs/test.npcs\nSpawn1 = hunter 8000 8160\n");
    let a = h.join("ace", 0, false);
    let b = h.join("bee", 0, false);
    let hunter = h.one("Hunter");
    let mut seen = Vec::new();
    for _ in 0..200 {
        h.move_to(b, 8350, 8200);
        seen.extend(h.hold(a, 8300, 8160, 1));
    }
    // a bark to those near, without a sound; its skill's arena message, with one
    let said = chats(&seen);
    assert!(
        said.contains(&(0, "Hunter: Got you.".to_string())),
        "{said:?}"
    );
    assert!(said.contains(&(1, "Hunter: Hunt!".to_string())), "{said:?}");
    assert!(!weapons(&seen, hunter).is_empty());
    // its bounty is its health in percent
    let n = h.npc("hunter");
    h.hit(n.npc, b, 10);
    h.hit(n.npc, a, 55);
    let seen = h.hold(a, 8300, 8160, 20);
    let bounties: Vec<u8> = seen
        .iter()
        .filter(|(d, _)| d[0] == s2c::kind::POSITION)
        .map(|(d, _)| S2CPosition::decode(d).expect("position"))
        .filter(|p| u16::from(p.player_id) == hunter.0)
        .map(|p| p.bounty)
        .collect();
    assert_eq!(bounties.last(), Some(&35), "{bounties:?}");
    // bee lands the killing hit (40 in all), but ace did the most damage
    // (55): ace's kill
    h.hit(n.npc, b, 35);
    let seen = h.hold(a, 8300, 8160, 3);
    assert_eq!(kills(&seen), vec![(a.0 as i16, hunter.0 as i16)]);
    assert!(h.fakes_named("Hunter").is_empty());
}

#[test]
fn a_staff_kill_sends_no_kill_packet() {
    let mut h = H::new("Packs = packs/test.npcs\nSpawn1 = hunter 8000 8160\n");
    let staffer = h.join("staffer", 0, false);
    h.hold(staffer, 8300, 8160, 50);
    let n = h.npc("hunter");
    h.hit(n.npc, staffer, 20);
    h.tick(2);
    let mut buf = Vec::new();
    c2s::C2SChat(ChatBody {
        kind: chat_type::PUBLIC,
        sound: 0,
        pid: 0,
        text: format!("?npc kill {}", n.npc).into_bytes(),
    })
    .encode(&mut buf);
    h.send(staffer, &buf);
    let seen = h.hold(staffer, 8300, 8160, 3);
    assert!(kills(&seen).is_empty());
    assert!(h.fakes_named("Hunter").is_empty());
}

#[test]
fn a_player_leaving_is_removed_before_the_next_step() {
    let mut h = H::new("Packs = packs/test.npcs\nSpawn1 = hunter 8000 8160\n");
    let pilot = h.join("pilot", 0, false);
    h.hold(pilot, 8300, 8160, 100);
    assert_eq!(h.npc("hunter").target, Some(i64::from(pilot.0)));
    h.zone.fire(&core_mod::PlayerAction {
        player: pilot,
        action: core_mod::Action::LeaveArena,
        arena: Some(h.arena()),
    });
    npc::with(&h.zone, |n| {
        assert!(!n.arenas[&h.arena()].players.contains(&i64::from(pilot.0)))
    })
    .unwrap();
    // Reuse the same pid outside aggro range before the next feed.
    h.hold(pilot, 8900, 8160, 1);
    assert_eq!(h.npc("hunter").target, None);
}

#[test]
fn a_player_killed_is_dead_to_npcs_until_they_respawn() {
    let mut h = H::new("Packs = packs/test.npcs\nSpawn1 = hunter 8000 8160\n");
    let pilot = h.join("pilot", 0, false);
    let hunter = h.one("Hunter");
    h.hold(pilot, 8300, 8160, 100);
    assert_eq!(h.npc("hunter").target, Some(i64::from(pilot.0)));
    // the hunter's shot kills the pilot (as the pilot's client reports it)
    let mut buf = Vec::new();
    oss_proto::c2s::Death {
        killer: hunter.0 as i16,
        bounty: 0,
    }
    .encode(&mut buf);
    h.send(pilot, &buf);
    h.hold(pilot, 8300, 8160, 5);
    assert_eq!(h.npc("hunter").target, None, "the dead leave its table");
    // back after Kill:EnterDelay (100 ticks), it is taken again
    h.hold(pilot, 8300, 8160, 120);
    assert_eq!(h.npc("hunter").target, Some(i64::from(pilot.0)));
}

impl H {
    /// `p` at (`x`, `y`) facing `rot` (0–39) fires `kind` at `level` (0–3).
    fn shoot(&mut self, p: PlayerId, (x, y): (i16, i16), rot: i8, kind: u8, level: u8) {
        let mut pos = C2SPosition {
            x,
            y,
            rotation: rot,
            time: self.t as u32,
            energy: 1000,
            ..Default::default()
        };
        pos.weapon.set_kind(kind);
        pos.weapon.set_level(level);
        let mut buf = Vec::new();
        pos.encode(&mut buf);
        self.send(p, &buf);
    }

    fn hp(&self, id: &str) -> i64 {
        self.npc(id).hp
    }
}

use oss_proto::position::weapon_type;

#[test]
fn players_shots_damage_npcs_by_the_formula() {
    let mut h =
        H::new("Packs = packs/test.npcs\nSpawn1 = dummy 8160 8160\nSpawn2 = rock 8400 8160\n");
    let pilot = h.join("pilot", 0, false);
    h.hold(pilot, 8160, 8400, 5);
    assert_eq!(h.hp("dummy"), 10000);
    // a level-1 bullet from below, up into its body: 200
    h.shoot(pilot, (8160, 8400), 0, weapon_type::BULLET, 0);
    h.hold(pilot, 8160, 8400, 300);
    assert_eq!(h.hp("dummy"), 9800);
    // level 3: 200 + 2 × 100
    h.shoot(pilot, (8160, 8400), 0, weapon_type::BULLET, 2);
    h.hold(pilot, 8160, 8400, 300);
    assert_eq!(h.hp("dummy"), 9400);
    // from above, down into its eye first: the eye's 3 × 200
    h.shoot(pilot, (8160, 7900), 20, weapon_type::BULLET, 0);
    h.hold(pilot, 8160, 7900, 300);
    assert_eq!(h.hp("dummy"), 8800);
    // a level-1 bomb: 800 falling off over 80 px from where it struck
    h.shoot(pilot, (8160, 8400), 0, weapon_type::BOMB, 0);
    h.hold(pilot, 8160, 8400, 400);
    let lost = 8800 - h.hp("dummy");
    assert!((600..=800).contains(&lost), "{lost}");
    // the rock is invulnerable: blocked
    h.shoot(pilot, (8400, 8400), 0, weapon_type::BULLET, 0);
    h.hold(pilot, 8400, 8400, 300);
    assert_eq!(h.hp("rock"), 500);
    // its own frequency's shots pass through
    let npc_freq = h.zone.players.get(h.one("Dummy")).map(|p| p.freq).unwrap();
    h.zone.players.get_mut(pilot).unwrap().freq = npc_freq;
    let before = h.hp("dummy");
    h.shoot(pilot, (8160, 8400), 0, weapon_type::BULLET, 0);
    h.hold(pilot, 8160, 8400, 300);
    assert_eq!(h.hp("dummy"), before);
}

/// A brick of the shooter's own team, dropped by the bricks module between
/// them and an NPC, lets their shot through in the copy as clients do
/// (#626); another team's brick stops it.
#[test]
fn a_players_shot_passes_their_own_teams_brick_to_the_npc() {
    // `copy_first`: the arena's copy is built (by a first shot) before the
    // brick drops, else at the shot after it
    let through = |own: bool, copy_first: bool| {
        let mut h = H::new("Packs = packs/test.npcs\nSpawn1 = dummy 8160 8160\n");
        let pilot = h.join("pilot", 0, false);
        h.hold(pilot, 8160, 8400, 5);
        if copy_first {
            h.shoot(pilot, (8160, 8400), 0, weapon_type::BULLET, 0);
            h.hold(pilot, 8160, 8400, 300);
            assert!(h.hp("dummy") < 10000, "hit with no brick");
        }
        let before = h.hp("dummy");
        let a = h.arena();
        let freq = h.zone.players.get(pilot).expect("the pilot").freq as i16;
        let brick_freq = if own { freq } else { freq ^ 1 };
        // a horizontal brick at y tile 517 (pixels 8272-8287), across the
        // shot's path up from (8160, 8400)
        oss_server::modules::bricks::drop_brick(&mut h.zone, a, brick_freq, (505, 517, 515, 517));
        h.hold(pilot, 8160, 8400, 5);
        h.shoot(pilot, (8160, 8400), 0, weapon_type::BULLET, 0);
        h.hold(pilot, 8160, 8400, 300);
        h.hp("dummy") < before
    };
    assert!(through(true, true), "the pilot's own team's brick");
    assert!(through(true, false), "the same, the copy built after it");
    assert!(!through(false, true), "another team's brick");
    assert!(!through(false, false), "the same, the copy built after it");
}

#[test]
fn shots_beyond_track_px_are_not_flown() {
    let mut h = H::new("Packs = packs/test.npcs\nSpawn1 = dummy 8160 8160\nTrackPx = 300\n");
    let pilot = h.join("pilot", 0, false);
    h.hold(pilot, 8160, 8600, 5);
    // 440 px off, aimed straight at it
    h.shoot(pilot, (8160, 8600), 0, weapon_type::BULLET, 0);
    h.hold(pilot, 8160, 8600, 400);
    assert_eq!(h.hp("dummy"), 10000);
    // from 240 px it is
    h.shoot(pilot, (8160, 8400), 0, weapon_type::BULLET, 0);
    h.hold(pilot, 8160, 8400, 300);
    assert_eq!(h.hp("dummy"), 9800);
}

#[test]
fn the_weapon_tap_is_registered_only_while_the_zone_has_a_world() {
    // no packs: no world, no tap
    let mut h = H::new("ReservedShips = Shark\n");
    h.join("pilot", 0, false);
    h.tick(50);
    assert!(!npc::has_world(&h.zone, h.arena()));
    assert!(!npc::tap_registered(&h.zone));

    // with an NPC, until 60 s after its last NPC goes
    let mut h = H::new("Packs = packs/test.npcs\nSpawn1 = dummy 8160 8160\n");
    let staffer = h.join("staffer", 8, false);
    let pilot2 = h.join("pilot", 0, false);
    let a = h.arena();
    assert!(npc::tap_registered(&h.zone));
    h.command(staffer, "?npc despawn 0");
    h.tick(5800);
    assert!(npc::tap_registered(&h.zone), "still there before 60 s");
    h.tick(400);
    assert!(!npc::has_world(&h.zone, a));
    assert!(!npc::tap_registered(&h.zone), "gone after 60 s");
    // and back with the next world, shots and all
    h.command(staffer, "?npc spawn dummy 8160 8160");
    assert!(npc::tap_registered(&h.zone));
    h.hold(pilot2, 8160, 8400, 5);
    h.shoot(pilot2, (8160, 8400), 0, weapon_type::BULLET, 0);
    h.hold(pilot2, 8160, 8400, 300);
    assert_eq!(h.hp("dummy"), 9800);
}
