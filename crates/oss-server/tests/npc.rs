//! The `npc` module, part one: NPC packs from `[Npc] Packs`, spawn lines,
//! fake players for bodies and emitters with positions, `SHIP_VISUAL` for an
//! NPC's radius, reserved ships, the staff commands, teardown and unload.
//! Every name, pack and map here is invented for the test.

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

const DRONE: &str = "format = 1\nid = \"drone\"\nname = \"Drone\"\nattitude = \"neutral\"\n\
[stats]\nhp = 100\nship = 3\nspeed = 400\nposition_hz = 5\n\
[behaviour]\ninitial = \"w\"\nstates = [ { id = \"w\", kind = \"wander\", region = \"field\" } ]\n";

const WARDEN: &str = "format = 1\nid = \"warden\"\nname = \"Warden\"\nattitude = \"neutral\"\n\
look = { sheet = \"art/warden.png\", sprite = \"warden\", radius = 40 }\n\
[stats]\nhp = 500\nship = 5\nfreq = 1234\nposition_hz = 20\n\
[[emitter]]\nid = \"gun\"\nship = 2\nat = [8400, 8400]\n\
[behaviour]\ninitial = \"i\"\nstates = [ { id = \"i\", kind = \"idle\" } ]\n";

/// An NPC with no health and a ship that doesn't exist.
const LOST: &str = "format = 1\nid = \"lost\"\nname = \"Lost\"\nattitude = \"neutral\"\n\
[stats]\nhp = 0\nship = 12\n\
[behaviour]\ninitial = \"w\"\nstates = [ { id = \"w\", kind = \"wander\", region = \"nowhere\" } ]\n";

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
    let arena = format!("[General]\nMap = npc-test.lvl\n[Npc]\n{npc}");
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
            level_with(&[("field", 500..520, 500..520)]),
        ),
        (
            "packs/test.npcs/server/npcs/drone.npc.toml".into(),
            DRONE.as_bytes().to_vec(),
        ),
        (
            "packs/test.npcs/server/npcs/warden.npc.toml".into(),
            WARDEN.as_bytes().to_vec(),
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
    // two seconds: the warden (position_hz 20) at the arena's 10 a second,
    // the drone at its own position_hz of 5
    let w = positions(&seen, h.one("Warden"));
    assert!((18..=21).contains(&w.len()), "{} warden positions", w.len());
    let d = positions(&seen, drone);
    assert!((9..=11).contains(&d.len()), "{} drone positions", d.len());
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
