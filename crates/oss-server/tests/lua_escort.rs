//! The Escort example module (`examples/lua/escort`) on the bundled
//! `escort` arena's map, played by test players: the beacon is escorted,
//! held and goes back; checkpoints add time and move the spawns; the
//! attackers win at the end of the route and the defenders when time runs
//! out; a HUD pack client gets the beacon and the track.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login, SetShip};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, S2CChat, WarpTo};
use oss_proto::wire::FixedStr;
use oss_server::lua::hud::{self, Message as Hud, Motion, Track};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::matchmaking::{self as mm, lifecycle};
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

#[path = "../examples/make_escort_map.rs"]
mod escort_map;

const MAIN: &str = include_str!("../../../examples/lua/escort/main.lua");
const MANIFEST: &str = include_str!("../../../examples/lua/escort/module.toml");
const ARENA_CONF: &str = include_str!("../../../zone/arenas/escort/arena.conf");
const MAP: &[u8] = include_bytes!("../../../zone/arenas/escort/escort.lvl");

/// The HUD pack, with an invented archive (an empty zip's end record).
const HUD_PACK: &str = "foundation.escort-hud";
/// An invented pack archive, one the zone's pack checks take.
static HUD_ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(HUD_PACK, "1.0.0", "", &[]));

/// The arena's own `[escort]` lines (commented out there), uncommented, and
/// quicker rounds.
fn escort_section(extra: &str) -> String {
    let mut s = String::from("[escort]\n");
    let mut on = false;
    for line in ARENA_CONF.lines() {
        if line.starts_with("; [ escort ]") {
            on = true;
        } else if on
            && let Some(kv) = line.strip_prefix("; ")
            && kv.contains(" = ")
        {
            s.push_str(kv);
            s.push('\n');
        }
    }
    s.push_str(
        "SetupSecs = 1\nRoundSecs = 20\nCheckpointSecs = 10\nOverSecs = 2\nSpeed = 400\n\
         PusherBonus = 0\nRollbackDelaySecs = 1\nRollbackSpeed = 400\nOvertimeGraceSecs = 1\n",
    );
    s.push_str(extra);
    s
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A zone whose default arena is the escort arena with the module running.
fn zone(extra: &str) -> TempDir {
    zone_with(extra, "")
}

/// [`zone`], with `global` added to the zone's global configuration.
fn zone_with(extra: &str, global: &str) -> TempDir {
    zone_running(extra, global, MAIN)
}

/// [`zone_with`], running `main` as the module's `main.lua`.
fn zone_running(extra: &str, global: &str, main: &str) -> TempDir {
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-escort-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).expect("mkdir");
    let owned = TempDir(dir);
    let arena = format!(
        "[General]\nMap = escort.lvl\n[Lua]\nModules = escort\nHudPack = {HUD_PACK}\n{}",
        escort_section(extra)
    );
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            format!("[Chat]\nMessageReliable = 1\n[Packs]\nOptional = {HUD_PACK} 1.0.0\n{global}")
                .into_bytes(),
        ),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_escort = 1\ncmd_escortrestart = 1\ncmd_luastatus = 1\ncmd_luareload = 1\n\
              cmd_next = 1\ncmd_ready = 1\n"
                .to_vec(),
        ),
        ("conf/staff.conf".into(), Vec::new()),
        ("arenas/(default)/arena.conf".into(), arena.into_bytes()),
        ("maps/escort.lvl".into(), MAP.to_vec()),
        (format!("packs/{HUD_PACK}-1.0.0.zip"), HUD_ARCHIVE.to_vec()),
        ("lua/escort/main.lua".into(), main.as_bytes().to_vec()),
        (
            "lua/escort/module.toml".into(),
            MANIFEST.as_bytes().to_vec(),
        ),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(data).into()
}

/// What a player was sent.
#[derive(Default)]
struct Seen {
    /// Chat lines with their sounds.
    chat: Vec<(String, u8)>,
    /// Game HUD messages.
    hud: Vec<Hud>,
    /// Warps, in tiles.
    warps: Vec<(i16, i16)>,
    /// Ship resets.
    resets: usize,
    /// Flags put on the map: id, x and y tiles, owner frequency.
    flags: Vec<(u16, u16, u16, u16)>,
    /// Flags picked up: id, by whom.
    pickups: Vec<(i16, i16)>,
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        Self::with(dir, &[])
    }

    /// [`H::new`], with `more` modules loaded before `lua`.
    fn with(dir: &TempDir, more: &[&'static str]) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.push("extension");
        modules.extend(more);
        modules.push("lua");
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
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

    /// `p` reports its position at world pixel `x`, `y`.
    fn at(&mut self, p: PlayerId, x: u16, y: u16) {
        let pos = oss_proto::position::C2SPosition {
            time: self.t as u32 + 1,
            x: x as i16,
            y: y as i16,
            ..Default::default()
        };
        let mut buf = Vec::new();
        pos.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
    }

    /// A player joins the arena, holding the HUD pack if `hud`, on `freq`
    /// in a warbird (`None`: as a spectator).
    fn join(&mut self, name: &str, hud: bool, freq: Option<u16>) -> PlayerId {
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
        if hud {
            let caps = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities::default(),
                packs: vec![PackEntry {
                    id: HUD_PACK.into(),
                    version: [1, 0, 0],
                    sha256: sha256(&HUD_ARCHIVE[..]),
                }],
            }));
            self.zone
                .handle_packet(p, &caps.encode(Via::DATAGRAM).expect("encode"));
            self.tick(2);
        }
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        if let Some(freq) = freq {
            oss_server::modules::game::set_freq(&mut self.zone, p, freq);
            self.ship(p, 0);
        }
        p
    }

    fn ship(&mut self, p: PlayerId, ship: u8) {
        let mut buf = Vec::new();
        SetShip { ship }.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    /// `p` touches flag `id`, as a classic client does when it flies over
    /// one.
    fn touch(&mut self, p: PlayerId, id: i16) {
        let mut buf = Vec::new();
        c2s::PickupFlag { flag_id: id }.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    fn leave(&mut self, p: PlayerId) {
        let mut buf = Vec::new();
        c2s::LeaveArena {}.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    /// What `?escort` tells `p`.
    fn status(&mut self, p: PlayerId) -> String {
        self.take(p);
        self.command(p, "?escort");
        self.take(p)
            .chat
            .into_iter()
            .map(|(t, _)| t)
            .find(|t| t.starts_with("Round "))
            .expect("?escort")
    }

    /// `?luastatus` for `p`: the module runs, with no warning or error.
    fn assert_running(&mut self, p: PlayerId) {
        self.take(p);
        self.command(p, "?luastatus");
        let st: Vec<String> = self.take(p).chat.into_iter().map(|(t, _)| t).collect();
        assert!(
            st.iter()
                .any(|t| t.starts_with("escort") && t.contains("running")),
            "{st:?}"
        );
        assert!(
            !st.iter()
                .any(|t| t.contains("warning") || t.contains("error")),
            "{st:?}"
        );
    }

    fn command(&mut self, p: PlayerId, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(oss_proto::s2c::ChatBody {
            kind: oss_proto::common::chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    fn take(&mut self, p: PlayerId) -> Seen {
        let mut seen = Seen::default();
        for (d, _) in self.lo.take(p) {
            match d.first() {
                Some(&ext::TYPE) => {
                    if let Ok(f) = Frame::decode(&d, Via::DATAGRAM)
                        && let Message::Data(payload) = f.message
                    {
                        seen.hud
                            .push(hud::decode(&payload).expect("a game HUD message"));
                    }
                }
                Some(&s2c::kind::CHAT) => {
                    let c = S2CChat::decode(&d).expect("chat").0;
                    seen.chat
                        .push((String::from_utf8_lossy(&c.text).into_owned(), c.sound));
                }
                Some(&s2c::kind::SHIP_RESET) => seen.resets += 1,
                Some(&s2c::kind::FLAG_LOCATION) => {
                    let f = s2c::FlagLocation::decode(&d).expect("flag location");
                    seen.flags.push((f.flag_id, f.x, f.y, f.freq));
                }
                Some(&s2c::kind::FLAG_PICKUP) => {
                    let f = s2c::FlagPickup::decode(&d).expect("flag pickup");
                    seen.pickups.push((f.flag_id, f.pid));
                }
                Some(&s2c::kind::WARP_TO) => {
                    let w = WarpTo::decode(&d).expect("warp");
                    seen.warps.push((w.x, w.y));
                }
                _ => {}
            }
        }
        seen
    }
}

/// The game as a HUD pack client sees it, kept up from its messages.
#[derive(Default)]
struct View {
    beacon: Option<(u16, u16, Motion)>,
    track: Option<Track>,
    clock_ms: Option<u32>,
    chat: Vec<(String, u8)>,
    markers: usize,
    tracks: usize,
}

impl View {
    fn read(&mut self, h: &mut H, p: PlayerId) -> Seen {
        let seen = h.take(p);
        for m in &seen.hud {
            match m {
                Hud::Marker {
                    id: 0,
                    marker: Some(k),
                } => {
                    self.beacon = Some((k.x, k.y, k.state));
                    self.markers += 1;
                }
                Hud::Track(t) => {
                    self.track = t.clone();
                    self.tracks += 1;
                }
                Hud::State(s) => self.clock_ms = s.clock.map(|c| c.ms),
                _ => {}
            }
        }
        self.chat.extend(seen.chat.iter().cloned());
        seen
    }

    fn said(&self, text: &str) -> bool {
        self.chat.iter().any(|(t, _)| t.starts_with(text))
    }

    fn progress(&self) -> u16 {
        self.track.as_ref().map_or(0, |t| t.progress)
    }

    fn reached(&self) -> u8 {
        self.track.as_ref().map_or(0, |t| t.reached)
    }
}

/// Plays for `ms`: every 100 ms the observer `eye` reads the HUD and each
/// of `with` reports its position at the beacon.
fn play(h: &mut H, eye: PlayerId, v: &mut View, with: &[PlayerId], ms: u64) {
    for _ in 0..ms / 100 {
        v.read(h, eye);
        if let Some((x, y, _)) = v.beacon {
            for &p in with {
                h.at(p, x, y);
            }
        }
        h.tick(10);
    }
    v.read(h, eye);
}

/// Plays until `done` or `ms` have passed.
fn play_until(
    h: &mut H,
    eye: PlayerId,
    v: &mut View,
    with: &[PlayerId],
    ms: u64,
    done: impl Fn(&View) -> bool,
) {
    for _ in 0..ms / 100 {
        play(h, eye, v, with, 100);
        if done(v) {
            return;
        }
    }
    panic!("not done in {ms} ms");
}

/// Whether tile `t` is in the map region `name`.
fn in_region(name: &str, t: (i16, i16)) -> bool {
    let level = oss_formats::Level::parse(MAP).expect("map");
    level
        .metadata
        .expect("eLVL")
        .regions()
        .find(|r| r.name() == Some(name))
        .expect("region")
        .tiles()
        .expect("tiles")
        .contains(t.0 as u32, t.1 as u32)
}

#[test]
fn the_committed_map_is_the_generators() {
    assert!(
        escort_map::level().to_bytes() == MAP,
        "zone/arenas/escort/escort.lvl is stale: run `cargo run --example make_escort_map`"
    );
    // and the arena's route is the generator's
    let route: Vec<String> = escort_map::ROUTE
        .iter()
        .map(|(x, y)| format!("{x},{y}"))
        .collect();
    assert!(ARENA_CONF.contains(&format!("; Route = {}", route.join("; "))));
}

#[test]
fn the_module_runs_with_no_warnings() {
    let dir = zone("");
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false, None);
    h.assert_running(a);
}

/// Rectangles in staged spawns, as an arena's owner sets them (zone-link
/// 0.13.0): the module reads them as regions of its own, with no warnings,
/// and each side is put at its first stage's rectangle. Both rectangles are
/// on the beacon's route, where there are no walls.
#[test]
fn rectangles_in_staged_spawns_are_where_each_side_starts() {
    let dir = zone(
        "AttackerSpawns = rect:420,512,421,513; AttackForward\n\
         DefenderSpawns = rect:470,470,471,471; DefendSecond; DefendThird; DefendLast\n",
    );
    let mut h = H::new(&dir);
    let att = h.join("alpha-tester", false, Some(0));
    let def = h.join("beta-tester", false, Some(1));
    h.assert_running(att);
    h.take(att);
    h.take(def);
    h.command(att, "?escortrestart");
    let inside = |(x1, y1, x2, y2): (i16, i16, i16, i16), (x, y): (i16, i16)| {
        (x1..=x2).contains(&x) && (y1..=y2).contains(&y)
    };
    let warps = h.take(att).warps;
    assert!(
        warps.iter().any(|&w| inside((420, 512, 421, 513), w)),
        "{warps:?}"
    );
    let warps = h.take(def).warps;
    assert!(
        warps.iter().any(|&w| inside((470, 470, 471, 471), w)),
        "{warps:?}"
    );
}

/// Every checkpoint is a HUD marker after the beacon's, so a route with
/// more checkpoints than markers keeps the first 14 and the end.
#[test]
fn a_route_with_fifteen_checkpoints_before_its_end_still_runs() {
    let route: Vec<String> = (0..17).map(|i| format!("{},512", 400 + 12 * i)).collect();
    let stops: Vec<String> = (1..16).map(|i| i.to_string()).collect();
    let dir = zone(&format!(
        "Route = {}\nCheckpoints = {}\n",
        route.join("; "),
        stops.join(", ")
    ));
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false, Some(0));
    let b = h.join("beta-tester", false, Some(1));
    h.assert_running(a);
    let st = h.status(b);
    assert!(st.contains("checkpoint 0 of 15"), "{st}");
}

/// One attacker escorts the beacon to the end: each checkpoint adds time and
/// moves the spawns, and the attackers win; the HUD client sees it all.
#[test]
fn attackers_escort_the_beacon_to_the_end_and_win() {
    let dir = zone("");
    let mut h = H::new(&dir);
    let eye = h.join("eye-tester", true, None);
    let att = h.join("alpha-tester", false, Some(0));
    let def = h.join("beta-tester", false, Some(1));
    let mut v = View::default();
    // from the top, now that everyone is here: each side is put at its
    // first spawn
    h.take(att);
    h.take(def);
    h.command(att, "?escortrestart");
    let warps = h.take(att).warps;
    assert!(
        warps.iter().any(|&w| in_region("AttackStart", w)),
        "{warps:?}"
    );
    let warps = h.take(def).warps;
    assert!(
        warps.iter().any(|&w| in_region("DefendFirst", w)),
        "{warps:?}"
    );

    // the beacon waits out the setup
    play(&mut h, eye, &mut v, &[att], 800);
    assert_eq!(v.progress(), 0);
    play_until(&mut h, eye, &mut v, &[att], 20_000, |v| v.reached() == 1);
    assert!(v.said("Checkpoint 1 of 4 reached: +10 s"), "{:?}", v.chat);
    let clock = v.clock_ms.expect("a clock");
    assert!(clock > 20_000, "{clock}");

    // the defenders now spawn at their second stage, the attackers still at
    // their first
    h.ship(def, 8);
    h.ship(def, 0);
    assert!(
        h.take(def)
            .warps
            .iter()
            .any(|&w| in_region("DefendSecond", w))
    );
    play_until(&mut h, eye, &mut v, &[att], 20_000, |v| v.reached() == 2);
    h.ship(att, 8);
    h.ship(att, 0);
    assert!(
        h.take(att)
            .warps
            .iter()
            .any(|&w| in_region("AttackForward", w))
    );

    play_until(&mut h, eye, &mut v, &[att], 30_000, |v| {
        v.said("Team 0 wins")
    });
    assert!(v.said("Checkpoint 3 of 4"), "{:?}", v.chat);
    let win = v
        .chat
        .iter()
        .find(|(t, _)| t.starts_with("Team 0 wins round 1"))
        .expect("win");
    assert_eq!(win.1, 7, "the win sound");
    // the track's last update follows within its 100 ms pacing
    play(&mut h, eye, &mut v, &[], 300);
    assert!(v.markers > 0 && v.tracks > 0);
    assert_eq!(v.reached(), 4);
    assert_eq!(v.progress(), 65535);
    // a restart now goes on to the next round: the win stays counted
    h.take(att);
    h.command(att, "?escortrestart");
    let chat = h.take(att).chat;
    assert!(
        chat.iter()
            .any(|(t, _)| t.starts_with("Round 2: Team 1 escorts")),
        "{chat:?}"
    );
}

/// A defender at the beacon holds it; left alone it goes back, but not past
/// the last checkpoint.
#[test]
fn the_beacon_is_held_and_goes_back_to_the_last_checkpoint() {
    let dir = zone("");
    let mut h = H::new(&dir);
    let eye = h.join("eye-tester", true, None);
    let att = h.join("alpha-tester", false, Some(0));
    let def = h.join("beta-tester", false, Some(1));
    let mut v = View::default();
    play(&mut h, eye, &mut v, &[att], 1200);
    play_until(&mut h, eye, &mut v, &[att], 20_000, |v| v.reached() == 1);
    play(&mut h, eye, &mut v, &[att], 500);
    let pushed = v.progress();

    // held: it doesn't move with a defender there too
    play(&mut h, eye, &mut v, &[att, def], 1000);
    assert!(matches!(v.beacon, Some((_, _, Motion::Contested))));
    assert!(v.said("The beacon is held!"));
    let held = v.progress();
    assert!(held.abs_diff(pushed) < 700, "{pushed} {held}");

    // left alone: it goes back after the delay, to the checkpoint and no
    // further
    h.at(att, 100, 100);
    h.at(def, 100, 100);
    play(&mut h, eye, &mut v, &[], 600);
    assert_eq!(v.progress(), held);
    play(&mut h, eye, &mut v, &[], 3000);
    assert!(v.said("The beacon is going back"));
    let stop = v.track.as_ref().expect("track").stops[0];
    assert_eq!(v.progress(), stop);
    assert_eq!(v.reached(), 1);

    // a defender in and out at the edge doesn't say it over and over
    let held = |v: &View| {
        v.chat
            .iter()
            .filter(|(t, _)| t == "The beacon is held!")
            .count()
    };
    play(&mut h, eye, &mut v, &[att], 6000);
    let before = held(&v);
    for _ in 0..10 {
        play(&mut h, eye, &mut v, &[att, def], 200);
        h.at(def, 100, 100);
        play(&mut h, eye, &mut v, &[att], 200);
    }
    assert_eq!(held(&v), before + 1, "{:?}", v.chat);
}

/// A side with no one in a ship stops the round: the beacon stays and the
/// clock stops, and no one wins, until the side has a player again.
#[test]
fn the_round_waits_while_a_side_has_no_one() {
    let dir = zone("");
    let mut h = H::new(&dir);
    let eye = h.join("eye-tester", true, None);
    let att = h.join("alpha-tester", false, Some(0));
    let def = h.join("beta-tester", false, Some(1));
    let mut v = View::default();
    play(&mut h, eye, &mut v, &[att], 1500);
    let moved = v.progress();
    assert!(moved > 0);

    // the only attacker leaves mid-round
    h.leave(att);
    play(&mut h, eye, &mut v, &[], 300);
    assert!(
        v.said("Escort waits for players on both teams"),
        "{:?}",
        v.chat
    );
    let st = h.status(def);
    assert!(st.contains("(waiting for players)"), "{st}");
    let progress = v.progress();
    play(&mut h, eye, &mut v, &[], 30_000);
    assert_eq!(v.progress(), progress, "the beacon stays");
    assert!(!v.said("Team 1 wins"), "{:?}", v.chat);
    assert_eq!(h.status(def), st, "the clock stops");

    // a new attacker: play goes on from where it was
    let att = h.join("gamma-tester", false, Some(0));
    play(&mut h, eye, &mut v, &[], 300);
    assert!(v.said("Both teams are here: play on"), "{:?}", v.chat);
    play(&mut h, eye, &mut v, &[att], 1000);
    assert!(v.progress() > progress);
}

/// `?luareload` mid-round starts the game afresh, with nothing left over.
#[test]
fn a_reload_mid_round_starts_afresh() {
    let dir = zone("");
    let mut h = H::new(&dir);
    let eye = h.join("eye-tester", true, None);
    let att = h.join("alpha-tester", false, Some(0));
    let _def = h.join("beta-tester", false, Some(1));
    let mut v = View::default();
    play(&mut h, eye, &mut v, &[att], 1500);
    assert!(v.progress() > 0);

    h.command(att, "?luareload");
    v.chat.clear();
    play(&mut h, eye, &mut v, &[], 300);
    assert!(v.said("Round 1: Team 0 escorts"), "{:?}", v.chat);
    assert_eq!(v.progress(), 0);
    h.assert_running(att);
}

/// A round start in a big arena stays within the action quota and the
/// sandbox's budgets: each player is reset and warped once, and all of them
/// before play starts, even with no setup time.
#[test]
fn a_round_start_in_a_big_arena_moves_everyone_once_before_play() {
    let dir = zone("SetupSecs = 0\n");
    let mut h = H::new(&dir);
    let eye = h.join("eye-tester", false, None);
    let players: Vec<(PlayerId, u16)> = (0..40)
        .map(|i| {
            let freq = (i % 2) as u16;
            (h.join(&format!("tester-{i}"), false, Some(freq)), freq)
        })
        .collect();
    h.tick(300);
    for &(p, _) in &players {
        h.take(p);
    }
    h.take(eye);
    h.command(eye, "?escortrestart");

    let mut moved = vec![(0usize, 0usize, None::<(i16, i16)>); players.len()];
    let mut go = None;
    for step in 0..200 {
        for (i, &(p, _)) in players.iter().enumerate() {
            let seen = h.take(p);
            moved[i].0 += seen.resets;
            moved[i].1 += seen.warps.len();
            if let Some(&w) = seen.warps.first() {
                moved[i].2 = Some(w);
                assert!(go.is_none(), "tester-{i} moved after play started");
            }
        }
        if go.is_none() && h.take(eye).chat.iter().any(|(t, _)| t.starts_with("Go!")) {
            go = Some(step);
        }
        h.tick(10);
    }
    // the module was never stopped (a stopped one would never start play)
    h.assert_running(eye);
    assert!(go.is_some(), "play started");
    for (i, &(_, freq)) in players.iter().enumerate() {
        let (resets, warps, at) = moved[i];
        assert_eq!((resets, warps), (1, 1), "tester-{i}");
        let first = if freq == 0 {
            "AttackStart"
        } else {
            "DefendFirst"
        };
        assert!(
            in_region(first, at.expect("a warp")),
            "tester-{i} at {at:?}"
        );
    }
}

/// A ship or team change in play puts the player at their side's spawn.
#[test]
fn a_ship_or_team_change_warps_to_the_sides_spawn() {
    let dir = zone("");
    let mut h = H::new(&dir);
    let att = h.join("alpha-tester", false, Some(0));
    let def = h.join("beta-tester", false, Some(1));
    h.tick(150);

    h.take(att);
    h.ship(att, 1);
    let warps = h.take(att).warps;
    assert_eq!(warps.len(), 1, "{warps:?}");
    assert!(in_region("AttackStart", warps[0]), "{warps:?}");

    h.take(def);
    oss_server::modules::game::set_freq(&mut h.zone, def, 0);
    h.tick(2);
    let warps = h.take(def).warps;
    assert_eq!(warps.len(), 1, "{warps:?}");
    assert!(in_region("AttackStart", warps[0]), "{warps:?}");
}

/// With no one escorting, the defenders win when time runs out; with an
/// attacker at the beacon then, overtime goes on until none is.
#[test]
fn defenders_win_on_time_after_overtime() {
    let dir = zone("");
    let mut h = H::new(&dir);
    let eye = h.join("eye-tester", true, None);
    let att = h.join("alpha-tester", false, Some(0));
    let def = h.join("beta-tester", false, Some(1));
    let mut v = View::default();
    // the attacker sits at the beacon, held by the defender, as time runs out
    play(&mut h, eye, &mut v, &[att, def], 22_000);
    assert!(v.said("Overtime!"), "{:?}", v.chat);
    assert!(!v.said("Team 1 wins"));
    // the attacker leaves: the defenders win after the grace
    h.at(att, 100, 100);
    play_until(&mut h, eye, &mut v, &[def], 3000, |v| {
        v.said("Team 1 wins round 1")
    });

    // the sides swap for round 2, and with nobody at the beacon the
    // defenders (now team 0) win on time
    play_until(&mut h, eye, &mut v, &[], 4000, |v| {
        v.said("Round 2: Team 1 escorts")
    });
    play_until(&mut h, eye, &mut v, &[], 25_000, |v| {
        v.said("Team 0 wins round 2: time is up")
    });
}

#[test]
fn escort_tells_the_state_of_play() {
    let dir = zone("");
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false, Some(0));
    let _b = h.join("beta-tester", false, Some(1));
    h.tick(200);
    h.take(a);
    h.command(a, "?escort");
    let chat = h.take(a).chat;
    assert!(
        chat.iter().any(|(t, _)| t
            .starts_with("Round 1 (playing): Team 0 attacks, checkpoint 0 of 4, 0% along,")),
        "{chat:?}"
    );
    h.command(a, "?escortrestart");
    let chat = h.take(a).chat;
    assert!(
        chat.iter()
            .any(|(t, _)| t.starts_with("Round 1: Team 0 escorts")),
        "{chat:?}"
    );
}

/// The results matchmaking recorded for ratings.
struct Results(std::sync::Arc<std::sync::Mutex<Vec<mm::MatchResult>>>);

impl mm::Ratings for Results {
    fn rating(&self, _: &mut Zone, _: &str, _: &str) -> Option<u16> {
        Some(500)
    }
    fn record(&self, _: &mut Zone, r: &mm::MatchResult) -> Vec<mm::RatingChange> {
        self.0.lock().expect("results").push(r.clone());
        Vec::new()
    }
}

/// The arena's Escort plays the match type `escort`.
const MATCHED: &str = "MatchType = escort\n";

/// An `escort-5v5` queue (one a side here) whose mode is Escort's type.
const QUEUE: &str = "[Matchmaking]\nQueues = escort-5v5\nArriveSeconds = 10\n\
ReadySeconds = 10\nCountdownSeconds = 2\nReturnSeconds = 5\nSubPrioritySeconds = 0\n\
[Queue.escort-5v5]\nTeams = 2\nTeamSize = 1\nArena = 0\nMode = escort\nTimeLimitSeconds = 120\n";

/// Two players matched in `escort-5v5`, ready and playing, with the HUD
/// client `eye` watching from before play starts: the match, its attacking
/// team, and that team's player.
fn matched(
    h: &mut H,
    eye: PlayerId,
    v: &mut View,
    a: PlayerId,
    b: PlayerId,
) -> (mm::MatchId, u16, PlayerId) {
    h.command(a, "?next escort-5v5");
    h.command(b, "?next escort-5v5");
    h.tick(100);
    let ids = lifecycle::matches(&mut h.zone);
    assert_eq!(ids.len(), 1, "one match");
    let id = ids[0];
    v.read(h, eye);
    h.command(a, "?ready");
    h.command(b, "?ready");
    play(h, eye, v, &[], 3000);
    let view = lifecycle::view(&mut h.zone, id).expect("the match");
    assert_eq!(view.phase, lifecycle::Phase::Playing);
    let attack = view.teams[0].freq;
    let att = if h.zone.players.get(a).map(|x| x.freq) == Some(attack) {
        a
    } else {
        b
    };
    (id, attack, att)
}

/// With matchmaking, Escort waits for a match; a match is one round on its
/// teams, the first escorting, and the round's winner ends the match.
#[test]
fn a_matched_round_runs_to_match_end() {
    let dir = zone_with(MATCHED, QUEUE);
    let mut h = H::with(&dir, &["matchmaking"]);
    let results = std::sync::Arc::default();
    mm::set_ratings(
        &mut h.zone,
        std::sync::Arc::new(Results(std::sync::Arc::clone(&results))),
    );
    let eye = h.join("eye-tester", true, None);
    let a = h.join("alpha-tester", false, None);
    let b = h.join("beta-tester", false, None);
    h.assert_running(a);
    assert!(mm::mode_names(&h.zone).contains(&"escort".to_owned()));
    let st = h.status(a);
    assert!(st.contains("waiting for a match"), "{st}");

    let mut v = View::default();
    let (id, attack, att) = matched(&mut h, eye, &mut v, a, b);
    assert!(
        v.said(&format!("Round 1: Team {attack} escorts the beacon")),
        "{:?}",
        v.chat
    );
    play_until(&mut h, eye, &mut v, &[att], 60_000, |v| {
        v.said(&format!("Team {attack} wins round 1"))
    });
    h.tick(10);
    assert!(
        lifecycle::view(&mut h.zone, id).is_none(),
        "the match ended"
    );
    assert_eq!(lifecycle::match_of(&mut h.zone, a), None);
    assert_eq!(lifecycle::match_of(&mut h.zone, b), None);
    let r = results.lock().expect("results").clone();
    assert_eq!(r.len(), 1, "one result");
    assert!(r[0].rated);
    assert_eq!(
        (r[0].winner, r[0].reason),
        (Some(attack), mm::EndReason::Decided)
    );
    // after the pause between rounds, Escort waits for the next match
    h.tick(300);
    let st = h.status(eye);
    assert!(st.contains("waiting for a match"), "{st}");
    h.assert_running(a);
    // a classic player saw the beacon's flag in the attackers' colour while
    // the match was played, and saw it taken off the map when it ended
    let flags = h.take(b).flags;
    assert!(
        flags
            .iter()
            .any(|&(id, _, _, freq)| id == 0 && freq == attack),
        "{flags:?}"
    );
    assert_eq!(
        flags.last(),
        Some(&(0, 0xFFFF, 0xFFFF, 0xFFFF)),
        "removed at the match's end: {flags:?}"
    );
}

/// The queue's time limit, shorter than Escort's own clock, ends the round:
/// the defenders held out, and the match is rated as theirs.
#[test]
fn the_queues_time_limit_is_a_defenders_win() {
    let dir = zone_with(
        MATCHED,
        &QUEUE.replace("TimeLimitSeconds = 120", "TimeLimitSeconds = 8"),
    );
    let mut h = H::with(&dir, &["matchmaking"]);
    let results = std::sync::Arc::default();
    mm::set_ratings(
        &mut h.zone,
        std::sync::Arc::new(Results(std::sync::Arc::clone(&results))),
    );
    let eye = h.join("eye-tester", true, None);
    let a = h.join("alpha-tester", false, None);
    let b = h.join("beta-tester", false, None);
    let mut v = View::default();
    let (id, attack, _) = matched(&mut h, eye, &mut v, a, b);
    let defend = lifecycle::view(&mut h.zone, id).expect("match").teams[1].freq;
    // no one escorts: the beacon stays, and the queue's clock runs out
    play_until(&mut h, eye, &mut v, &[], 15_000, |v| {
        v.said(&format!("Team {defend} wins round 1: time is up"))
    });
    h.tick(10);
    assert!(lifecycle::view(&mut h.zone, id).is_none());
    let r = results.lock().expect("results").clone();
    assert_eq!(r.len(), 1);
    assert!(r[0].rated);
    assert_eq!(
        (r[0].winner, r[0].reason),
        (Some(defend), mm::EndReason::TimeLimit)
    );
    assert_ne!(attack, defend);
    h.assert_running(a);
}

type Recorded = std::sync::Arc<std::sync::Mutex<Vec<mm::MatchResult>>>;

/// A zone with Escort playing `escort`, `arena` added to the arena's
/// configuration, `queue` as the matchmaking configuration and `main` as the
/// module: the harness, and the results recorded for ratings.
fn matched_zone(arena: &str, queue: &str, main: &str) -> (TempDir, H, Recorded) {
    let dir = zone_running(&format!("{MATCHED}{arena}"), queue, main);
    let mut h = H::with(&dir, &["matchmaking"]);
    let results = Recorded::default();
    mm::set_ratings(
        &mut h.zone,
        std::sync::Arc::new(Results(std::sync::Arc::clone(&results))),
    );
    (dir, h, results)
}

/// Players join, queue and ready together.
fn queue_all(h: &mut H, names: &[&str]) -> Vec<PlayerId> {
    let ps: Vec<PlayerId> = names.iter().map(|n| h.join(n, false, None)).collect();
    for &p in &ps {
        h.command(p, "?next escort-5v5");
    }
    h.tick(100);
    for &p in &ps {
        h.command(p, "?ready");
    }
    h.tick(300);
    ps
}

/// The module's prints so far.
fn prints(h: &H, p: PlayerId) -> Vec<String> {
    let arena = h.zone.players.get(p).and_then(|x| x.arena).expect("arena");
    oss_server::lua::host::module_log(&h.zone, arena, "escort")
        .into_iter()
        .map(|l| l.text)
        .collect()
}

/// `mm.finish` turned away (as over the action quota) is tried again until
/// it is taken: the match still ends, with the round's result.
#[test]
fn a_refused_finish_is_tried_again() {
    let refuse = format!(
        "local real, refused = mm.finish, 0
mm.finish = function(...)
  if refused < 3 then refused = refused + 1 print('finish refused') return false end
  return real(...)
end
{MAIN}"
    );
    let (_dir, mut h, results) = matched_zone("", QUEUE, &refuse);
    let eye = h.join("eye-tester", true, None);
    let a = h.join("alpha-tester", false, None);
    let b = h.join("beta-tester", false, None);
    let mut v = View::default();
    let (id, attack, att) = matched(&mut h, eye, &mut v, a, b);
    play_until(&mut h, eye, &mut v, &[att], 60_000, |v| {
        v.said(&format!("Team {attack} wins round 1"))
    });
    play(&mut h, eye, &mut v, &[], 1000);
    assert!(
        lifecycle::view(&mut h.zone, id).is_none(),
        "the match ended"
    );
    let n = prints(&h, a)
        .iter()
        .filter(|t| *t == "finish refused")
        .count();
    assert_eq!(n, 3);
    let r = results.lock().expect("results").clone();
    assert_eq!(r.len(), 1);
    assert!(r[0].rated);
    assert_eq!(r[0].winner, Some(attack));
}

/// A match the zone ends (staff cancel it) stops the round: Escort waits
/// for the next match, and nothing is left running.
#[test]
fn a_match_the_zone_ends_stops_the_round() {
    let (_dir, mut h, _results) = matched_zone("", QUEUE, MAIN);
    let eye = h.join("eye-tester", true, None);
    let a = h.join("alpha-tester", false, None);
    let b = h.join("beta-tester", false, None);
    let mut v = View::default();
    let (id, _, att) = matched(&mut h, eye, &mut v, a, b);
    play(&mut h, eye, &mut v, &[att], 2000);
    assert!(lifecycle::cancel(&mut h.zone, id));
    play(&mut h, eye, &mut v, &[att], 1000);
    assert!(v.said("Escort match over (cancelled)"), "{:?}", v.chat);
    let st = h.status(eye);
    assert!(st.contains("waiting for a match"), "{st}");
    // the beacon stays put: no round runs
    let before = v.progress();
    play(&mut h, eye, &mut v, &[att], 3000);
    assert_eq!(v.progress(), before);
    h.assert_running(a);
}

const FOUR: [&str; 4] = [
    "alpha-tester",
    "beta-tester",
    "gamma-tester",
    "delta-tester",
];

/// Four players queue at once: the second match can't be played in the
/// arena while the first is, and ends at once, unrated.
#[test]
fn a_second_match_at_once_ends_unrated() {
    let (_dir, mut h, results) = matched_zone("", QUEUE, MAIN);
    let eye = h.join("eye-tester", true, None);
    queue_all(&mut h, &FOUR);
    assert_eq!(
        lifecycle::matches(&mut h.zone).len(),
        1,
        "one match plays on"
    );
    let r = results.lock().expect("results").clone();
    assert_eq!(r.len(), 1, "{r:?}");
    assert!(!r[0].rated);
    assert_eq!(r[0].reason, mm::EndReason::Cancelled);
    let st = h.status(eye);
    assert!(st.starts_with("Round 1 ("), "{st}");
}

/// With one block of frequencies (`Team:MaxFrequency` just above the
/// queue's `FreqBase`), the arena has one match at a time: the second waits.
#[test]
fn one_block_of_frequencies_keeps_one_match_at_a_time() {
    let (_dir, mut h, results) = matched_zone("[Team]\nMaxFrequency = 102\n", QUEUE, MAIN);
    queue_all(&mut h, &FOUR);
    assert_eq!(lifecycle::matches(&mut h.zone).len(), 1, "one match");
    assert!(results.lock().expect("results").is_empty(), "none ended");
}

/// A queue whose matches Escort can't play (three teams) ends each at once,
/// unrated, rather than playing a round on two of them.
#[test]
fn a_match_escort_cant_play_ends_unrated() {
    let (_dir, mut h, results) = matched_zone("", &QUEUE.replace("Teams = 2", "Teams = 3"), MAIN);
    let ps = queue_all(&mut h, &FOUR[..3]);
    assert!(lifecycle::matches(&mut h.zone).is_empty());
    let r = results.lock().expect("results").clone();
    assert_eq!(r.len(), 1);
    assert!(!r[0].rated);
    assert_eq!(r[0].reason, mm::EndReason::Cancelled);
    let st = h.status(ps[0]);
    assert!(st.contains("waiting for a match"), "{st}");
}

/// Players without the HUD pack see the beacon as a flag in the attackers'
/// colour (CartAsFlag, on by default): it starts at the start of the route,
/// follows the beacon about once a second, and no one can pick it up.
#[test]
fn classic_players_see_the_beacon_as_a_flag_they_cant_pick_up() {
    assert!(
        MANIFEST.contains("key = \"CartAsFlag\"\ntype = \"bool\""),
        "the setting"
    );
    let dir = zone("");
    let mut h = H::new(&dir);
    let eye = h.join("eye-tester", true, None);
    let att = h.join("alpha-tester", false, Some(0));
    let def = h.join("beta-tester", false, Some(1));
    h.assert_running(att);
    h.command(att, "?escortrestart");
    // since they came in: at the start of the route (404, 512), in the
    // attackers' colour
    let seen = h.take(def);
    assert_eq!(
        seen.flags.last(),
        Some(&(0, 404, 512, 0)),
        "{:?}",
        seen.flags
    );

    let mut v = View::default();
    // (tick, x, y) of each move a classic player was sent
    let mut moves: Vec<(u64, u16, u16)> = Vec::new();
    for _ in 0..80 {
        play(&mut h, eye, &mut v, &[att], 100);
        let seen = h.take(def);
        assert!(seen.pickups.is_empty(), "{:?}", seen.pickups);
        for &(id, x, y, freq) in &seen.flags {
            assert_eq!((id, freq), (0, 0));
            moves.push((h.t, x, y));
            // where the beacon is now, give or take the second between moves
            let (bx, by, _) = v.beacon.expect("the beacon");
            let (dx, dy) = (
                i32::from(bx / 16) - i32::from(x),
                i32::from(by / 16) - i32::from(y),
            );
            assert!(dx.abs() + dy.abs() <= 30, "flag {x},{y}, beacon {bx},{by}");
        }
    }
    assert!(v.progress() > 0, "the beacon moved");
    assert!(moves.len() >= 4, "it follows the beacon: {moves:?}");
    for w in moves.windows(2) {
        assert!(w[1].0 - w[0].0 >= 90, "about once a second: {moves:?}");
        assert_ne!((w[0].1, w[0].2), (w[1].1, w[1].2), "only when it moves");
    }

    // touching it picks nothing up, for either side, and it stays on the map
    h.touch(att, 0);
    h.touch(def, 0);
    play(&mut h, eye, &mut v, &[], 300);
    for p in [att, def] {
        let seen = h.take(p);
        assert!(seen.pickups.is_empty(), "{:?}", seen.pickups);
    }
    h.assert_running(att);
    // a player who comes in later is shown where it is
    let late = h.join("gamma-tester", false, None);
    let seen = h.take(late);
    let (_, x, y) = *moves.last().expect("a move");
    assert!(
        seen.flags.iter().any(|&(id, fx, fy, _)| id == 0
            && (fx, fy) != (404, 512)
            && (fx.abs_diff(x) + fy.abs_diff(y)) <= 30),
        "{:?}",
        seen.flags
    );
}

/// With CartAsFlag off the module leaves the arena's flags alone.
#[test]
fn cart_as_flag_off_puts_no_flag() {
    let dir = zone("CartAsFlag = 0\n");
    let mut h = H::new(&dir);
    let eye = h.join("eye-tester", true, None);
    let att = h.join("alpha-tester", false, Some(0));
    let def = h.join("beta-tester", false, Some(1));
    h.take(def);
    h.command(att, "?escortrestart");
    let mut v = View::default();
    play(&mut h, eye, &mut v, &[att], 4000);
    assert!(v.progress() > 0, "the beacon moved");
    assert!(h.take(def).flags.is_empty());
    h.assert_running(att);
}

/// When the sides swap for the next round, the flag goes back to the start
/// of the route in the new attackers' colour.
#[test]
fn the_flag_takes_the_new_attackers_colour_when_sides_swap() {
    let dir = zone("");
    let mut h = H::new(&dir);
    let eye = h.join("eye-tester", true, None);
    let att = h.join("alpha-tester", false, Some(0));
    let def = h.join("beta-tester", false, Some(1));
    h.command(att, "?escortrestart");
    let mut v = View::default();
    play_until(&mut h, eye, &mut v, &[att], 60_000, |v| {
        v.said("Team 0 wins round 1")
    });
    let flags = h.take(def).flags;
    assert!(flags.iter().all(|&(_, _, _, freq)| freq == 0), "{flags:?}");
    // the pause between rounds, then round 2 with team 1 escorting
    play_until(&mut h, eye, &mut v, &[], 5_000, |v| {
        v.said("Round 2: Team 1 escorts")
    });
    h.tick(20);
    let flags = h.take(def).flags;
    assert_eq!(flags.last(), Some(&(0, 404, 512, 1)), "{flags:?}");
}
