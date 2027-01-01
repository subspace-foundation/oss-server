//! The server-side estimate of NPCs' hits on players (oss-server#432): an
//! NPC's shot is flown in the arena's oss-sim copy and tested against where
//! the players' positions put them, and a hit no report of the player's
//! answers is a quest's `hit_taken`. Every name, pack and map here is
//! invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_npc::quest::Trigger;
use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::position::{C2SPosition, status};
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::npc::{self, quest};
use oss_server::modules::watchdamage;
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

/// A no-hit run: five seconds untouched; a hit fails it.
const UNTOUCHED: &str = r#"format = 1
id = "untouched"
name = "Untouched"
repeat = "always"
start = { on = "signal", name = "untouched" }
[[stage]]
id = "run"
text = "Fly five seconds untouched."
rules = [ { on = "hit_taken", do = [ { do = "fail", text = "You were hit." } ] } ]
goals = [ { id = "ok", on = "elapsed", seconds = 5, text = "Untouched" } ]
"#;

/// Done at the second hit: counts each hit as the quest host passes it on.
const TWO_HITS: &str = r#"format = 1
id = "two_hits"
name = "Two Hits"
repeat = "always"
start = { on = "signal", name = "two_hits" }
[[stage]]
id = "run"
text = "Take two hits."
goals = [ { id = "hits", on = "hit_taken", count = 2, text = "Hits" } ]
"#;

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
         [Brick]\nBrickTime = 1000\n\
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
        (
            "packs/test.npcs/server/quests/untouched.quest.toml",
            UNTOUCHED.as_bytes().to_vec(),
        ),
        (
            "packs/test.npcs/server/quests/two_hits.quest.toml",
            TWO_HITS.as_bytes().to_vec(),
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
        modules.extend(["extension", "shipvisual", "fake", "npc", "watchdamage"]);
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
    fn at(&mut self, p: PlayerId, at: (i16, i16), v: (i16, i16), st: u8) {
        self.at_late(p, at, v, st, 0);
    }

    /// [`H::at`] in a packet stamped `late` ticks ago.
    fn at_late(
        &mut self,
        p: PlayerId,
        (x, y): (i16, i16),
        (vx, vy): (i16, i16),
        st: u8,
        late: u64,
    ) {
        let mut buf = Vec::new();
        C2SPosition {
            x,
            y,
            x_speed: vx,
            y_speed: vy,
            status: st,
            time: self.t.saturating_sub(late) as u32,
            energy: 1000,
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
    }

    /// The players with estimated hits so far (those no report answered).
    fn estimated(&self) -> Vec<i64> {
        let a = self.arena();
        npc::with(&self.zone, |n| {
            n.arenas
                .get(&a)
                .map(|st| st.estimated.keys().copied().collect())
        })
        .flatten()
        .unwrap_or_default()
    }

    /// How many hits `p` has been estimated to take so far.
    fn hits(&self, p: PlayerId) -> u64 {
        let a = self.arena();
        npc::with(&self.zone, |n| {
            n.arenas
                .get(&a)
                .and_then(|st| st.estimated.get(&i64::from(p.0)).copied())
        })
        .flatten()
        .unwrap_or(0)
    }

    /// Drops a brick of frequency 7 (no one's here) from tile `(x, y1)` to
    /// `(x, y2)` with the bricks module, to lift with [`H::lift`].
    fn brick(&mut self, x: i32, y1: i32, y2: i32) -> oss_proto::common::Brick {
        let a = self.arena();
        oss_server::modules::bricks::drop_brick_as(&mut self.zone, a, 7, (x, y1, x, y2))
            .expect("the arena has bricks")
    }

    /// Lifts `brick` early, as an encounter does.
    fn lift(&mut self, brick: oss_proto::common::Brick) {
        let a = self.arena();
        oss_server::modules::bricks::lift_bricks(&mut self.zone, a, &[brick]);
    }

    /// Whether an estimate waits on a report.
    fn waiting(&self) -> bool {
        let a = self.arena();
        npc::with(&self.zone, |n| {
            n.arenas.get(&a).map(|st| !st.estimates.is_empty())
        })
        .flatten()
        .unwrap_or(false)
    }

    /// Starts `quest` for `p`.
    fn start(&mut self, p: PlayerId, quest: &str) {
        let a = self.arena();
        quest::fire(
            &mut self.zone,
            a,
            Trigger::StartQuest {
                pid: i64::from(p.0),
                quest: quest.to_owned(),
            },
        );
        self.tick(2);
    }

    /// `quest`'s state for `p`.
    fn state(&self, p: PlayerId, quest: &str) -> Option<String> {
        quest::states(&self.zone, p).get(quest).cloned()
    }

    /// `p`'s client reports damage, as watchdamage passes it on.
    fn report(&mut self, p: PlayerId) {
        let arena = self.arena();
        self.zone.fire(&watchdamage::PlayerDamage {
            arena,
            player: p,
            time: 0,
            entries: Vec::new(),
        });
    }

    /// Where the hunter is.
    fn hunter(&self) -> (i64, i64) {
        let a = self.arena();
        npc::with(&self.zone, |n| {
            n.arenas.get(&a).and_then(|st| {
                let s = st
                    .world
                    .run(|eng| eng.summary())
                    .expect("the world is free");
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

/// The estimate follows the arena's bricks (#621): once the hunter's copy
/// of the arena is built, a brick dropped between the hunter and a player
/// standing in its line of fire stops its shots in the copy too, and once
/// the brick is lifted they reach the player again.
#[test]
fn a_brick_between_the_hunter_and_a_player_blocks_the_estimate_until_lifted() {
    let mut h = H::new();
    let p = h.join("Wren");
    let at = h.in_line(p);
    let stand = |h: &mut H, ticks: u32| {
        let mut shots = 0;
        for _ in 0..ticks {
            h.at(p, at, (0, 0), 0);
            h.tick(1);
            shots += h.shots(p);
        }
        shots
    };
    stand(&mut h, 300);
    assert!(h.hits(p) > 0, "estimated hit with no brick");

    // a column of bricks halfway between the hunter and the player
    let (hx, hy) = h.hunter();
    let (x, y) = (((hx + 125) / 16) as i32, (hy / 16) as i32);
    let brick = h.brick(x, y - 6, y + 6);
    // shots already past the brick, and strikes already waiting, settle
    stand(&mut h, 200);
    let walled = h.hits(p);
    assert!(stand(&mut h, 300) > 0, "it still fires");
    assert_eq!(h.hits(p), walled, "the brick stops its shots");

    h.lift(brick);
    stand(&mut h, 300);
    assert!(
        h.hits(p) > walled,
        "lifted, its shots reach the player again"
    );
}

/// A brick of the hunter's own frequency, dropped by the bricks module
/// between it and a player, lets its shots through in the copy as clients
/// do (#626), so the player is still estimated hit; another frequency's
/// stops them.
#[test]
fn the_hunter_s_own_brick_lets_its_shots_through_the_estimate() {
    let walled = |own: bool| {
        let mut h = H::new();
        let p = h.join("Wren");
        let at = h.in_line(p);
        let stand = |h: &mut H, ticks: u32| {
            for _ in 0..ticks {
                h.at(p, at, (0, 0), 0);
                h.tick(1);
                h.shots(p);
            }
        };
        stand(&mut h, 300);
        assert!(h.hits(p) > 0, "estimated hit with no brick");
        let hunter_freq = h
            .zone
            .players
            .iter()
            .find(|q| q.kind == ClientKind::Fake && q.name == "Hunter")
            .expect("the hunter's body")
            .freq;
        let freq = if own { hunter_freq } else { hunter_freq ^ 1 };
        let (hx, hy) = h.hunter();
        let (x, y) = (((hx + 125) / 16) as i32, (hy / 16) as i32);
        let a = h.arena();
        oss_server::modules::bricks::drop_brick(&mut h.zone, a, freq as i16, (x, y - 6, x, y + 6));
        stand(&mut h, 200);
        let before = h.hits(p);
        stand(&mut h, 300);
        h.hits(p) == before
    };
    assert!(!walled(true), "its own brick lets its shots through");
    assert!(walled(false), "another frequency's stops them");
}

/// A brick stops the hunter's shots only for `Brick:BrickTime` (1000
/// ticks here), as clients keep it: after that its shots reach the player
/// again, though the server, with no brick event since, still lists it.
#[test]
fn a_brick_past_its_time_no_longer_blocks_the_estimate() {
    let mut h = H::new();
    let p = h.join("Wren");
    let at = h.in_line(p);
    let stand = |h: &mut H, ticks: u32| {
        for _ in 0..ticks {
            h.at(p, at, (0, 0), 0);
            h.tick(1);
            h.shots(p);
        }
    };
    stand(&mut h, 300);
    assert!(h.hits(p) > 0, "estimated hit with no brick");
    let (hx, hy) = h.hunter();
    let (x, y) = (((hx + 125) / 16) as i32, (hy / 16) as i32);
    h.brick(x, y - 6, y + 6);
    stand(&mut h, 200);
    let walled = h.hits(p);
    stand(&mut h, 300);
    assert_eq!(h.hits(p), walled, "the brick stops its shots");
    // past its time, 1000 ticks after it dropped
    stand(&mut h, 700);
    let a = h.arena();
    assert_eq!(
        oss_server::modules::bricks::live_bricks(&h.zone, a).len(),
        1,
        "the server still lists it"
    );
    let gone = h.hits(p);
    stand(&mut h, 300);
    assert!(h.hits(p) > gone, "its shots reach the player again");
}

/// A player who leaves the arena takes nothing of theirs with them in its
/// NPC state (#594): no count of estimated hits and no strike waiting, so a
/// pid used again starts with none. Another player keeps the arena going.
#[test]
fn a_player_who_leaves_keeps_no_estimates() {
    let mut h = H::new();
    let p = h.join("Wren");
    let stays = h.join("Moss");
    let at = h.in_line(p);
    let mut waited = false;
    for _ in 0..300 {
        h.at(p, at, (0, 0), 0);
        h.at(stays, (100, 100), (0, 0), 0);
        h.tick(1);
        h.shots(p);
        waited |= h.waiting();
        if waited && !h.estimated().is_empty() {
            break;
        }
    }
    assert_eq!(h.estimated(), vec![i64::from(p.0)], "estimated hit");
    // stand in line until a strike waits again
    for _ in 0..300 {
        if h.waiting() {
            break;
        }
        h.at(p, at, (0, 0), 0);
        h.tick(1);
        h.shots(p);
    }
    assert!(h.waiting(), "a strike waits on them");
    h.send(p, &[c2s::kind::LEAVE_ARENA]);
    h.tick(2);
    assert!(h.estimated().is_empty(), "{:?}", h.estimated());
    assert!(!h.waiting(), "no strike waits on them");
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

/// One weaving just north of the line of fire, never nearer it than 15 px,
/// whose packets all arrive 150 ms late, isn't hit: moved on by its
/// velocity, a stale packet puts them in the line at each turn, but the
/// packets that arrive for that moment show they had turned.
#[test]
fn a_late_dodger_turning_short_of_the_line_of_fire_is_not_estimated_hit() {
    let mut h = H::new();
    let p = h.join("Wren");
    let (x, y) = h.in_line(p);
    let mut shots = 0;
    // between 15 and 55 px north of the line, at 300 px/s
    let (mut off, mut v) = (55i32, -3000i32);
    for _ in 0..400 {
        h.at_late(p, (x, (i32::from(y) - off) as i16), (0, (-v) as i16), 0, 15);
        h.tick(1);
        shots += h.shots(p);
        off += v / 1000;
        if !(15..=55).contains(&off) {
            v = -v;
            off = off.clamp(15, 55);
        }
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

/// The issue's case: a client that never reports damage, held in an NPC's
/// line of fire, fails a no-hit goal on the server's estimate alone.
#[test]
fn a_silent_client_in_the_line_of_fire_fails_a_no_hit_goal() {
    let mut h = H::new();
    let p = h.join("Wren");
    let at = h.in_line(p);
    h.start(p, "untouched");
    assert_eq!(h.state(p, "untouched").as_deref(), Some("active"));
    for _ in 0..300 {
        h.at(p, at, (0, 0), 0);
        h.tick(1);
    }
    assert_eq!(h.state(p, "untouched").as_deref(), Some("failed"));
}

/// One who keeps circling the NPC at 600 px/s, gone from where each aimed
/// shot was aimed long before it arrives, passes it.
#[test]
fn a_client_circling_out_of_the_line_of_fire_passes_a_no_hit_goal() {
    let mut h = H::new();
    let p = h.join("Wren");
    h.in_line(p);
    h.start(p, "untouched");
    let mut shots = 0;
    for i in 0..600 {
        let (cx, cy) = h.hunter();
        // 250 px out, 2.4 rad/s, from the side away from the shots already
        // fired at the point due east
        let a = std::f64::consts::PI + f64::from(i) * 0.024;
        let (s, c) = a.sin_cos();
        let at = (
            (cx as f64 + 250.0 * c) as i16,
            (cy as f64 + 250.0 * s) as i16,
        );
        let v = ((-6000.0 * s) as i16, (6000.0 * c) as i16);
        h.at(p, at, v, 0);
        h.tick(1);
        shots += h.shots(p);
    }
    assert!(shots > 0, "it fired");
    assert_eq!(h.state(p, "untouched").as_deref(), Some("done"));
}

/// A client that reports its hit is counted once: the report is the hit,
/// and the estimate of the same hit is dropped.
#[test]
fn a_reported_hit_is_counted_once() {
    let mut h = H::new();
    let p = h.join("Wren");
    let (x, y) = h.in_line(p);
    h.start(p, "two_hits");
    // held in line until the first shot is estimated to strike, and
    // reporting that hit
    let mut struck = false;
    for _ in 0..300 {
        h.at(p, (x, y), (0, 0), 0);
        h.tick(1);
        if h.waiting() {
            h.report(p);
            struck = true;
            break;
        }
    }
    assert!(struck, "a shot struck");
    // then away north out of the line, at 600 px/s
    for i in 0..300i32 {
        h.at(p, (x, (i32::from(y) - i * 6) as i16), (0, -6000), 0);
        h.tick(1);
    }
    assert!(h.estimated().is_empty(), "{:?}", h.estimated());
    assert_eq!(
        h.state(p, "two_hits").as_deref(),
        Some("active"),
        "one hit, not two"
    );
    // a second report is the second hit
    h.report(p);
    h.tick(5);
    assert_eq!(h.state(p, "two_hits").as_deref(), Some("done"));
}
