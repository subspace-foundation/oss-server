//! Encounter bricks (`oss_server::modules::npc::encounter`): a boss's
//! encounter locks its gates with bricks when it engages, keeps them up past
//! `Brick:BrickTime`, and lifts them on a wipe, on its death and when it is
//! removed; it engages again after it respawns. A phase change raises a
//! shield and a `bricks` step's wall, which is lifted when its time is up.
//! Every name, pack and map here is invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::position::C2SPosition;
use oss_proto::s2c::{self, ChatBody, S2CChat};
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

/// A boss on its own frequency whose encounter on the yard locks the gate
/// and the post. Below half health it enters phase two, which shields it
/// for two seconds and walls the yard's east side for a second and a half.
const KEEPER: &str = r#"format = 1
id = "keeper"
name = "Gate Keeper"
attitude = "hostile"
prominence = 3
[stats]
hp = 1000
ship = 4
freq = 4321
[behaviour]
initial = "i"
aggro_radius = 0
states = [ { id = "i", kind = "idle" } ]
[encounter]
trigger = "yard"
lock = ["gate", "post"]
reset_after = 1
respawn = 3
[[phase]]
id = "one"
until_hp = 0.5
[[phase]]
id = "two"
on_enter = [
  { at_ms = 0, do = "shield", ms = 2000 },
  { at_ms = 0, do = "bricks", at = [[8800, 8000], [8800, 8063]], ms = 1500 },
]
"#;

const GROUPS: &str = "[default]\ncmd_npc = 1\n\
[smod]\ncmd_npc = 1\nmanagenpcs\n";

/// The lock's bricks: the gate, 6 tiles wide and 2 high, a brick a row,
/// split around the map's wall in its third column; the post, 1 wide and 4
/// high, a brick a column, on the tiles of phase two's wall.
const LOCK: [(i16, i16, i16, i16); 5] = [
    (540, 500, 541, 500),
    (543, 500, 545, 500),
    (540, 501, 541, 501),
    (543, 501, 545, 501),
    (550, 500, 550, 503),
];

/// The map's wall tiles inside the gate.
const GATE_WALL: [(u16, u16); 2] = [(542, 500), (542, 501)];

/// Phase two's wall: the column from (8800, 8000) to (8800, 8063), the
/// post's tiles.
const WALL: (i16, i16, i16, i16) = (550, 500, 550, 503);

const FREQ: i16 = 4321;

/// Inside the yard, and outside it.
const IN: (i16, i16) = (8100, 8100);
const OUT: (i16, i16) = (9500, 9500);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A level whose regions are `(name, x0..x1, y0..y1)` squares of tiles,
/// with wall tiles (tile 1) at `walls`.
fn level_with(
    regions: &[(&str, std::ops::Range<u32>, std::ops::Range<u32>)],
    walls: &[(u16, u16)],
) -> Vec<u8> {
    use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap, TileEntry};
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
        tiles: walls
            .iter()
            .map(|&(x, y)| TileEntry { x, y, tile: 1 })
            .collect(),
        ..Level::default()
    }
    .to_bytes()
}

/// A zone with the keeper's pack, the keeper at home in the yard, and
/// `brick` as the arena's `[Brick]` lines.
fn zone(brick: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("oss-npc-bricks-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let arena = format!(
        "[General]\nMap = npc-test.lvl\n[Brick]\n{brick}\n\
         [Npc]\nPacks = packs/test.npcs\nSpawn1 = keeper 8160 8160\n"
    );
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            b"[Chat]\nMessageReliable = 1\n".to_vec(),
        ),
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
            level_with(
                &[
                    ("yard", 500..520, 500..520),
                    ("gate", 540..546, 500..502),
                    ("post", 550..551, 500..504),
                ],
                &GATE_WALL,
            ),
        ),
        (
            "packs/test.npcs/server/npcs/keeper.npc.toml".into(),
            KEEPER.as_bytes().to_vec(),
        ),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

type Sent = Vec<(Vec<u8>, SendFlags)>;

/// A brick as sent: `(x1, y1, x2, y2, freq)`.
type Seen = (i16, i16, i16, i16, i16);

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    _dir: TempDir,
}

impl H {
    fn new(brick: &str) -> Self {
        let dir = zone(brick);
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

    fn arena(&self) -> ArenaId {
        self.zone.arenas.ids().into_iter().next().expect("an arena")
    }

    fn move_to(&mut self, p: PlayerId, (x, y): (i16, i16)) {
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

    /// Ticks `n` times with `p` held at `at`, keeping what was sent to `p`.
    fn hold(&mut self, p: PlayerId, at: (i16, i16), n: u64) -> Sent {
        let mut seen = Vec::new();
        for _ in 0..n {
            self.move_to(p, at);
            self.tick(1);
            seen.extend(self.lo.take(p));
        }
        seen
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
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
            .map(|(d, _)| {
                String::from_utf8_lossy(&S2CChat::decode(&d).expect("chat").0.text).into_owned()
            })
            .collect()
    }

    /// The keeper's index, health and phase, if it is alive.
    fn keeper(&self) -> Option<(usize, i64, i64)> {
        let a = self.arena();
        npc::with(&self.zone, |n| {
            n.arenas.get(&a).and_then(|st| {
                st.world
                    .run(|eng| eng.summary())
                    .expect("the world is free")
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|x| x["id"] == "keeper" && x["alive"].as_bool() == Some(true))
                    .map(|x| {
                        (
                            x["npc"].as_u64().unwrap_or(0) as usize,
                            x["hp"].as_i64().unwrap_or(0),
                            x["phase"].as_i64().unwrap_or(0),
                        )
                    })
            })
        })
        .flatten()
    }

    fn hit(&mut self, p: PlayerId, damage: i64) {
        let (n, ..) = self.keeper().expect("the keeper");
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
}

/// The server map's tile at (`x`, `y`).
fn tile(h: &H, x: i32, y: i32) -> u8 {
    oss_server::modules::mapdata::arena_map(&h.zone, h.arena())
        .expect("a map")
        .tile(x, y)
}

/// The server map's security checksum for an invented key.
fn checksum(h: &H) -> u32 {
    oss_server::modules::mapdata::arena_map(&h.zone, h.arena())
        .expect("a map")
        .checksum(0x5eed_1234)
}

/// True if the server's map has tile (`x`, `y`) solid: a brick counts as a
/// wall (`Brick:CountBricksAsWalls`, on by default).
fn solid(h: &H, x: i32, y: i32) -> bool {
    oss_server::modules::mapdata::arena_map(&h.zone, h.arena())
        .expect("a map")
        .tile(x, y)
        != 0
}

/// Each bricks packet sent, as its bricks `(x1, y1, x2, y2, freq)`; an empty
/// one is a clear.
fn bricks(sent: &Sent) -> Vec<Vec<Seen>> {
    sent.iter()
        .filter(|(d, _)| d.first() == Some(&s2c::kind::BRICK))
        .map(|(d, _)| {
            s2c::Bricks::decode(d)
                .expect("bricks")
                .bricks
                .iter()
                .map(|b| (b.x1, b.y1, b.x2, b.y2, b.freq))
                .collect()
        })
        .collect()
}

/// The bricks dropped one by one in `sent`, without clears or resends.
fn dropped(sent: &Sent) -> Vec<Seen> {
    bricks(sent)
        .into_iter()
        .filter(|b| b.len() == 1)
        .flatten()
        .collect()
}

fn lock() -> Vec<Seen> {
    LOCK.iter()
        .map(|&(x1, y1, x2, y2)| (x1, y1, x2, y2, FREQ))
        .collect()
}

fn clears(sent: &Sent) -> usize {
    bricks(sent).iter().filter(|b| b.is_empty()).count()
}

/// Joins a pilot, and engages the keeper by holding them in the yard.
fn engaged(h: &mut H) -> (PlayerId, Sent) {
    let pilot = h.join("pilot");
    let sent = h.hold(pilot, IN, 20);
    (pilot, sent)
}

#[test]
fn an_engage_locks_the_gates_on_the_keeper_s_frequency() {
    let mut h = H::new("");
    let (pilot, sent) = engaged(&mut h);
    assert_eq!(dropped(&sent), lock());
    assert_eq!(clears(&sent), 0);
    assert!(solid(&h, 540, 500) && solid(&h, 545, 501) && solid(&h, 550, 503));
    assert!(!solid(&h, 546, 500));
    let staffer = h.join("staffer");
    let (n, ..) = h.keeper().expect("the keeper");
    let status = h.command(staffer, &format!("?npc status {n}"));
    assert!(
        status
            .iter()
            .any(|l| l.ends_with("encounter engaged, bricks 5")),
        "{status:?}"
    );
    // nothing more while the brick time lasts
    let later = h.hold(pilot, IN, 200);
    assert!(bricks(&later).is_empty());
}

#[test]
fn a_wipe_lifts_the_lock_and_another_engage_locks_it_again() {
    let mut h = H::new("");
    let pilot = h.join("pilot");
    let before = checksum(&h);
    h.hold(pilot, IN, 20);
    // the map's wall inside the gate is left as it is
    assert_eq!(tile(&h, 542, 500), 1);
    // out of the yard for reset_after (1 s): the encounter resets
    let sent = h.hold(pilot, OUT, 150);
    let packets = bricks(&sent);
    assert_eq!(
        packets,
        vec![Vec::new()],
        "one clear, nothing live to resend"
    );
    assert!(!solid(&h, 540, 500) && !solid(&h, 550, 501));
    assert_eq!((tile(&h, 542, 500), tile(&h, 542, 501)), (1, 1));
    assert_eq!(checksum(&h), before, "the map is as it was");
    let staffer = h.join("staffer");
    let (n, hp, phase) = h.keeper().expect("the keeper");
    assert_eq!((hp, phase), (1000, 0));
    let status = h.command(staffer, &format!("?npc status {n}"));
    assert!(
        status.iter().any(|l| l.ends_with("encounter idle")),
        "{status:?}"
    );
    let again = h.hold(pilot, IN, 20);
    assert_eq!(dropped(&again), lock());
}

#[test]
fn the_lock_is_dropped_again_before_the_brick_time_runs_out() {
    // bricks last 2 s (and 10 ticks): dropped again after 3/4 of that
    let mut h = H::new("BrickTime = 200");
    let (pilot, first) = engaged(&mut h);
    assert_eq!(dropped(&first), lock());
    let sent = h.hold(pilot, IN, 150);
    assert_eq!(dropped(&sent), lock(), "dropped again");
    assert_eq!(clears(&sent), 0);
    // the first drop runs out; a player entering expires it before the next
    // drop, and the second drop's walls stay
    h.hold(pilot, IN, 50);
    h.join("late");
    assert!(solid(&h, 540, 500) && solid(&h, 545, 501) && solid(&h, 550, 502));
    // a wipe lifts every drop: the last packet is a clear with nothing
    // live to resend, and none of the lock's tiles is solid
    let sent = h.hold(pilot, OUT, 150);
    assert_eq!(bricks(&sent).last(), Some(&Vec::new()));
    assert_eq!(clears(&sent), 1);
    assert!(!solid(&h, 540, 500) && !solid(&h, 545, 501) && !solid(&h, 550, 502));
}

#[test]
fn phase_two_shields_the_keeper_and_walls_the_yard_for_its_time() {
    let mut h = H::new("");
    let (pilot, _) = engaged(&mut h);
    let other = h.join("other");
    h.hit(pilot, 600);
    let sent = h.hold(pilot, IN, 2);
    let (_, hp, phase) = h.keeper().expect("the keeper");
    assert_eq!((hp, phase), (400, 2));
    assert_eq!(dropped(&sent), vec![(WALL.0, WALL.1, WALL.2, WALL.3, FREQ)]);
    // shielded: a hit does nothing
    h.hit(pilot, 100);
    h.hold(pilot, IN, 2);
    assert_eq!(h.keeper().map(|k| k.1), Some(400));
    // the wall comes down after 1.5 s; the lock is sent again, to the
    // player in the yard and to the one outside it
    h.lo.take(other);
    let sent = h.hold(pilot, IN, 150);
    let packets = bricks(&sent);
    assert_eq!(packets.len(), 2, "{packets:?}");
    assert!(packets[0].is_empty(), "a clear");
    assert_eq!(packets[1], lock());
    assert_eq!(bricks(&h.lo.take(other)), packets);
    // the post is still up on the wall's tiles
    assert!(solid(&h, 550, 500) && solid(&h, 550, 503));
    // the shield is down after 2 s
    h.hold(pilot, IN, 60);
    h.hit(pilot, 100);
    h.hold(pilot, IN, 2);
    assert_eq!(h.keeper().map(|k| k.1), Some(300));
}

#[test]
fn a_defeat_lifts_the_lock_and_the_respawn_locks_again_on_engage() {
    let mut h = H::new("");
    let (pilot, _) = engaged(&mut h);
    h.hit(pilot, 600);
    h.hold(pilot, IN, 260);
    h.hit(pilot, 600);
    let sent = h.hold(pilot, IN, 2);
    assert!(h.keeper().is_none(), "defeated");
    let packets = bricks(&sent);
    assert_eq!(packets, vec![Vec::new()], "one clear");
    // respawn after 3 s, home in the yard: the pilot there engages it
    let sent = h.hold(pilot, IN, 320);
    let (_, hp, _) = h.keeper().expect("respawned");
    assert_eq!(hp, 1000);
    assert_eq!(dropped(&sent), lock());
}

#[test]
fn a_despawn_or_a_dropped_world_lifts_the_lock() {
    let mut h = H::new("");
    let (pilot, _) = engaged(&mut h);
    let staffer = h.join("staffer");
    let (n, ..) = h.keeper().expect("the keeper");
    h.command(staffer, &format!("?npc despawn {n}"));
    assert_eq!(bricks(&h.lo.take(pilot)), vec![Vec::new()]);

    let mut h = H::new("");
    let (pilot, _) = engaged(&mut h);
    let a = h.arena();
    npc::drop_world(&mut h.zone, a);
    h.lo.collect(&mut h.zone);
    assert_eq!(bricks(&h.lo.take(pilot)), vec![Vec::new()]);
}

#[test]
fn a_player_entering_is_sent_the_lock() {
    let mut h = H::new("");
    engaged(&mut h);
    let p = core_mod::new_connection(&mut h.zone, ClientKind::Vie, None).expect("slot");
    let mut buf = Vec::new();
    Login {
        kind: c2s::kind::LOGIN,
        flags: 0,
        name: FixedStr::new(b"late"),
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
    h.send(p, &buf);
    h.tick(10);
    h.lo.take(p);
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
    h.send(p, &buf);
    h.tick(20);
    let sent = h.lo.take(p);
    let got: Vec<_> = bricks(&sent).into_iter().flatten().collect();
    assert_eq!(got, lock());
}
