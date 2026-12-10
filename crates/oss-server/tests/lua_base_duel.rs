//! The base duel example module (`examples/lua/base-duel`) in a zone, on an
//! invented map with two bases, played by test players: a countdown puts
//! both teams at their spawns; a pilot reaching the other base wins the
//! round, whether the win point is a region, a one-tile point, an owner's
//! rectangle (`base-duel:SpawnB`, Lua server API 0.9.0) or a flag standing
//! on a tile; with respawn off a wiped-out team loses and the dead sit
//! out, with respawn on deaths never end a round; the clock gives a draw
//! or the team closest to its win point; and the settings that keep it
//! from starting.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login, SetShip};
use oss_proto::common::chat_type;
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, ChatBody, S2CChat, WarpTo};
use oss_proto::wire::FixedStr;
use oss_server::lua::hud::{self, Message as Hud, Phase, Style};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::flagcore::{self, FlagState};
use oss_server::modules::game;
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId, Ship};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const MAIN: &str = include_str!("../../../examples/lua/base-duel/main.lua");
const MANIFEST: &str = include_str!("../../../examples/lua/base-duel/module.toml");

/// Red's base: tiles 100–109 square. Blue's: tiles 200–209 square.
const RED: (u16, u16) = (105, 105);
const BLUE: (u16, u16) = (205, 205);
/// The owner rectangles' regions: tiles 300–309 and 400–409 square.
const OWNED_A: (u16, u16) = (305, 305);
const OWNED_B: (u16, u16) = (405, 405);
/// The one-tile regions, and a tile beside `spot-b`.
const SPOT_A: (u16, u16) = (120, 120);
const SPOT_B: (u16, u16) = (220, 220);
const BESIDE_B: (u16, u16) = (221, 220);
/// A tile in no region.
const FIELD: (u16, u16) = (150, 150);

/// Bases at the map's regions, each team's win point the other's base,
/// short countdowns and pauses, two round wins for the match.
const RULES: &str = "SpawnA = red-base\nSpawnB = blue-base\nGoalA = blue-base\nGoalB = red-base\n\
                     CountdownSecs = 1\nOverSecs = 1\nRoundSecs = 30\nWinsNeeded = 2\n";

/// The arena's HUD pack, with an invented archive.
const HUD_PACK: &str = "example.test-hud";

fn hud_archive() -> Vec<u8> {
    pack_archive::build_archive(HUD_PACK, "1.0.0", "", &[])
}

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

/// A zone whose default arena runs the module with the `[base-duel]` lines
/// `section`, on a map with the regions `red-base`, `blue-base`,
/// `base-duel:SpawnA` and `base-duel:SpawnB` (as a zone names an owner's
/// rectangles for `SpawnA` and `SpawnB`), and the one-tile regions
/// `spot-a` and `spot-b`.
fn zone(section: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("oss-base-duel-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let arena = format!(
        "[General]\nMap = duel-test.lvl\n[Misc]\nRegionCheckInterval = 10\n[Lua]\nModules = base-duel\nHudPack = {HUD_PACK}\n[base-duel]\n{section}"
    );
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            format!("[Chat]\nMessageReliable = 1\n[Packs]\nOptional = {HUD_PACK} 1.0.0\n")
                .into_bytes(),
        ),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_luareload = 1\ncmd_luastatus = 1\ncmd_baseduel = 1\n".to_vec(),
        ),
        ("conf/staff.conf".into(), Vec::new()),
        (format!("packs/{HUD_PACK}-1.0.0.zip"), hud_archive()),
        ("arenas/(default)/arena.conf".into(), arena.into_bytes()),
        ("lua/base-duel/main.lua".into(), MAIN.as_bytes().to_vec()),
        (
            "lua/base-duel/module.toml".into(),
            MANIFEST.as_bytes().to_vec(),
        ),
        (
            "maps/duel-test.lvl".into(),
            level_with(&[
                ("red-base", 100..110, 100..110),
                ("blue-base", 200..210, 200..210),
                ("base-duel:SpawnA", 300..310, 300..310),
                ("base-duel:SpawnB", 400..410, 400..410),
                ("spot-a", 120..121, 120..121),
                ("spot-b", 220..221, 220..221),
            ]),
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
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "lua"]);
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

    /// Runs `n` ticks of 10 ms.
    fn tick(&mut self, n: u64) {
        for _ in 0..n {
            self.t += 1;
            self.zone.set_now(Ticks(self.t));
            oss_server::timers::run_due(&mut self.zone);
            self.lo.collect(&mut self.zone);
        }
    }

    fn join(&mut self, name: &str) -> PlayerId {
        self.join_with(name, false)
    }

    /// A spectator holding the arena's HUD pack, so it gets the game HUD.
    fn eye(&mut self, name: &str) -> PlayerId {
        self.join_with(name, true)
    }

    /// The game HUD messages `p` was sent since the last call; other
    /// packets are dropped.
    fn hud(&mut self, p: PlayerId) -> Vec<Hud> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&ext::TYPE))
            .filter_map(
                |(d, _)| match Frame::decode(&d, Via::DATAGRAM).ok()?.message {
                    Message::Data(payload) => hud::decode(&payload).ok(),
                    _ => None,
                },
            )
            .collect()
    }

    fn join_with(&mut self, name: &str, holds_pack: bool) -> PlayerId {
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
        if holds_pack {
            use sha2::Digest;
            let archive = hud_archive();
            let caps = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities::default(),
                packs: vec![PackEntry {
                    id: HUD_PACK.into(),
                    version: [1, 0, 0],
                    sha256: sha2::Sha256::digest(&archive).into(),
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
        p
    }

    /// Joins `name` in a ship on `freq`, standing in the field.
    fn player(&mut self, name: &str, freq: u16) -> PlayerId {
        let p = self.join(name);
        self.set_ship(p, 1);
        game::set_freq(&mut self.zone, p, freq);
        self.tick(2);
        self.at(p, FIELD);
        p
    }

    fn set_ship(&mut self, p: PlayerId, ship: u8) {
        let mut buf = Vec::new();
        SetShip { ship }.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    /// `p` reports its position at `tile`, then a quarter second passes.
    fn at(&mut self, p: PlayerId, tile: (u16, u16)) {
        let pos = oss_proto::position::C2SPosition {
            time: self.t as u32 + 1,
            x: (tile.0 * 16) as i16,
            y: (tile.1 * 16) as i16,
            ..Default::default()
        };
        let mut buf = Vec::new();
        pos.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(25);
    }

    fn touch(&mut self, p: PlayerId, flag: i16) {
        let mut buf = Vec::new();
        c2s::PickupFlag { flag_id: flag }.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    fn chat(&mut self, p: PlayerId, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    /// The chat lines `p` was sent since the last call.
    fn texts(&mut self, p: PlayerId) -> Vec<String> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
            .map(|(d, _)| {
                let c = S2CChat::decode(&d).expect("chat").0;
                String::from_utf8_lossy(&c.text).into_owned()
            })
            .collect()
    }

    fn arena(&self) -> oss_server::arena::ArenaId {
        self.zone.arenas.ids().first().copied().expect("arena")
    }

    /// Flag `id`: on the map at tile `(x, y)`, carried by a player, or off the map.
    fn flag(&self, id: usize) -> Flag {
        let f = flagcore::get_flag(&self.zone, self.arena(), id).expect("flag");
        match f.state {
            FlagState::OnMap => Flag::At(i32::from(f.x), i32::from(f.y)),
            FlagState::Carried => Flag::Carried(f.carrier.expect("carrier")),
            _ => Flag::Off,
        }
    }

    /// `p` was killed by `killer`.
    fn die(&mut self, p: PlayerId, killer: PlayerId) {
        let mut buf = Vec::new();
        c2s::Death {
            killer: killer.0 as i16,
            bounty: 10,
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    /// The tiles `p` was warped to since the last call; other packets are
    /// dropped.
    fn warps(&mut self, p: PlayerId) -> Vec<(i16, i16)> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::WARP_TO))
            .map(|(d, _)| {
                let w = WarpTo::decode(&d).expect("warp");
                (w.x, w.y)
            })
            .collect()
    }

    fn ship(&self, p: PlayerId) -> Ship {
        self.zone.players.get(p).expect("player").ship
    }

    /// What `?baseduel` tells `p`.
    fn score(&mut self, p: PlayerId) -> String {
        self.texts(p);
        self.chat(p, "?baseduel");
        self.texts(p)
            .into_iter()
            .find(|t| t.starts_with("Round "))
            .unwrap_or_else(|| panic!("no ?baseduel answer"))
    }

    /// Ticks until the round is on: the countdown (1 s) has run.
    fn until_go(&mut self) {
        self.tick(150);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Flag {
    At(i32, i32),
    Carried(PlayerId),
    Off,
}

/// Whether any of `texts` is `want`.
fn said(texts: &[String], want: &str) -> bool {
    texts.iter().any(|t| t == want)
}

/// A round with `rules`: red and blue pilots, each in the field, and the
/// round on.
fn round(rules: &str) -> (TempDir, H, PlayerId, PlayerId) {
    let dir = zone(rules);
    let mut h = H::new(&dir);
    let red = h.player("red-pilot", 0);
    let blue = h.player("blue-pilot", 1);
    h.until_go();
    (dir, h, red, blue)
}

#[test]
fn a_countdown_puts_both_teams_at_their_spawns_and_a_pilot_at_the_other_base_wins() {
    let dir = zone(RULES);
    let mut h = H::new(&dir);
    let watch = h.join("watcher");
    let red = h.player("red-pilot", 0);
    let blue = h.player("blue-pilot", 1);
    let texts = h.texts(watch);
    assert!(
        said(&texts, "Round 1 starts in 1s: Red 0, Blue 0."),
        "{texts:?}"
    );
    // at the other base during the countdown wins nothing
    h.at(red, BLUE);
    h.at(red, FIELD);
    h.warps(red);
    h.warps(blue);
    h.until_go();
    let texts = h.texts(watch);
    assert!(
        said(&texts, "Round 1: go! reach the other base."),
        "{texts:?}"
    );
    // the start puts each team at its spawn: a tile of its base
    let (r, b) = (h.warps(red), h.warps(blue));
    let inside =
        |w: &(i16, i16), lo: i16| (lo..lo + 10).contains(&w.0) && (lo..lo + 10).contains(&w.1);
    assert!(!r.is_empty() && r.iter().all(|w| inside(w, 100)), "{r:?}");
    assert!(!b.is_empty() && b.iter().all(|w| inside(w, 200)), "{b:?}");

    // red's own base is no win point of red's; blue's is
    h.at(red, RED);
    assert!(h.score(blue).ends_with("left"), "the round goes on");
    h.at(red, BLUE);
    let texts = h.texts(blue);
    assert!(
        said(
            &texts,
            "Red wins round 1 (red-pilot reached Blue's base): Red 1, Blue 0."
        ),
        "{texts:?}"
    );
    assert!(h.score(blue).ends_with("round over"));

    // the next round, then blue's win point and the match
    h.at(red, FIELD);
    h.tick(100);
    let texts = h.texts(blue);
    assert!(
        said(&texts, "Round 2 starts in 1s: Red 1, Blue 0."),
        "{texts:?}"
    );
    h.until_go();
    h.at(blue, RED);
    let texts = h.texts(red);
    assert!(
        said(
            &texts,
            "Blue wins round 2 (blue-pilot reached Red's base): Red 1, Blue 1."
        ),
        "{texts:?}"
    );
    h.at(blue, FIELD);
    h.tick(100);
    h.until_go();
    h.at(red, BLUE);
    let texts = h.texts(blue);
    assert!(said(&texts, "Red wins the match, 2 to 1."), "{texts:?}");
    // a new match starts from 0 to 0
    h.at(red, FIELD);
    h.tick(100);
    let texts = h.texts(blue);
    assert!(
        said(&texts, "Round 4 starts in 1s: Red 0, Blue 0."),
        "{texts:?}"
    );
}

#[test]
fn a_one_tile_win_point_is_that_tile_alone() {
    let (_dir, mut h, red, blue) = round(&RULES.replace("GoalA = blue-base", "GoalA = spot-b"));
    h.at(blue, SPOT_B);
    assert!(
        h.score(red).ends_with("left"),
        "spot-b is red's tile, not blue's"
    );
    h.at(red, BESIDE_B);
    assert!(
        h.score(blue).ends_with("left"),
        "beside the tile is not on it"
    );
    h.texts(blue);
    h.at(red, SPOT_B);
    let texts = h.texts(blue);
    assert!(
        said(
            &texts,
            "Red wins round 1 (red-pilot reached Blue's base): Red 1, Blue 0."
        ),
        "{texts:?}"
    );
}

#[test]
fn win_points_default_to_the_other_team_s_spawn_an_owner_draws() {
    let rules = "SpawnA = base-duel:SpawnA\nSpawnB = base-duel:SpawnB\nCountdownSecs = 1\n";
    let (_dir, mut h, red, blue) = round(rules);
    // each at its own spawn: nothing
    h.at(red, OWNED_A);
    h.at(blue, OWNED_B);
    assert!(h.score(blue).ends_with("left"));
    h.texts(red);
    h.at(blue, OWNED_A);
    let texts = h.texts(red);
    assert!(
        said(
            &texts,
            "Blue wins round 1 (blue-pilot reached Red's base): Red 0, Blue 1."
        ),
        "{texts:?}"
    );
}

#[test]
fn with_win_by_flag_touching_the_defenders_flag_wins_and_nobody_carries_it() {
    let rules = format!(
        "{}WinBy = flag\n",
        RULES
            .replace("GoalA = blue-base", "GoalA = spot-b")
            .replace("GoalB = red-base", "GoalB = spot-a")
    );
    let dir = zone(&rules);
    let mut h = H::new(&dir);
    let red = h.player("red-pilot", 0);
    assert_eq!(flagcore::flag_count(&h.zone, h.arena()), 2);
    assert_eq!(
        (h.flag(0), h.flag(1)),
        (Flag::Off, Flag::Off),
        "no flags before the round"
    );
    let blue = h.player("blue-pilot", 1);
    h.until_go();
    // flag 0 stands on red's win point (blue's flag spot), flag 1 on blue's
    assert_eq!(
        h.flag(0),
        Flag::At(i32::from(SPOT_B.0), i32::from(SPOT_B.1))
    );
    assert_eq!(
        h.flag(1),
        Flag::At(i32::from(SPOT_A.0), i32::from(SPOT_A.1))
    );
    // being on the tile is not enough, and a defender's touch does nothing
    h.at(red, SPOT_B);
    h.touch(blue, 0);
    h.touch(red, 1);
    assert_eq!(
        h.flag(0),
        Flag::At(i32::from(SPOT_B.0), i32::from(SPOT_B.1))
    );
    assert_eq!(
        h.flag(1),
        Flag::At(i32::from(SPOT_A.0), i32::from(SPOT_A.1))
    );
    assert!(h.score(blue).ends_with("left"));
    h.touch(red, 0);
    let texts = h.texts(blue);
    assert!(
        said(
            &texts,
            "Red wins round 1 (red-pilot touched Blue's flag): Red 1, Blue 0."
        ),
        "{texts:?}"
    );
    assert_eq!(
        (h.flag(0), h.flag(1)),
        (Flag::Off, Flag::Off),
        "nobody carries one"
    );
}

#[test]
fn with_respawn_off_the_dead_sit_out_and_a_wiped_out_team_loses() {
    let dir = zone(&format!("{RULES}Respawn = off\n"));
    let mut h = H::new(&dir);
    let eye = h.eye("eye-pilot");
    let red = h.player("red-pilot", 0);
    let red2 = h.player("red-second", 0);
    let blue = h.player("blue-pilot", 1);
    h.until_go();
    let texts = h.texts(blue);
    assert!(
        said(
            &texts,
            "Round 1: go! reach the other base or wipe out the other team."
        ),
        "{texts:?}"
    );
    let score = h.score(blue);
    assert!(score.contains("(2 and 1 alive)"), "{score}");

    // a dead pilot is out until the round ends: back as a spectator
    h.hud(eye);
    h.die(red2, blue);
    h.tick(20);
    assert!(h.score(blue).contains("(1 and 1 alive)"));
    let objective = h.hud(eye).into_iter().rev().find_map(|m| match m {
        Hud::State(s) => Some(String::from_utf8_lossy(&s.objective).into_owned()),
        _ => None,
    });
    assert_eq!(objective.as_deref(), Some("Red 1 alive, Blue 1 alive"));
    h.tick(150);
    assert_eq!(h.ship(red2), Ship::SPEC, "sits out after the respawn delay");

    // the last blue dies: red wins, and red's second pilot comes back
    h.die(blue, red);
    let texts = h.texts(red);
    assert!(
        said(
            &texts,
            "Red wins round 1 (Blue is wiped out): Red 1, Blue 0."
        ),
        "{texts:?}"
    );
    h.tick(5);
    let back = h.zone.players.get(red2).expect("player");
    assert_eq!((back.ship, back.freq), (Ship(1), 0));
}

#[test]
fn with_respawn_on_deaths_never_end_a_round_and_the_dead_come_back_at_their_spawn() {
    let (_dir, mut h, red, blue) = round(RULES);
    h.warps(blue);
    for _ in 0..3 {
        h.die(blue, red);
        h.tick(150);
    }
    assert!(h.score(red).ends_with("left"), "the round goes on");
    assert_eq!(h.ship(blue), Ship(1));
    let w = h.warps(blue);
    assert!(
        !w.is_empty()
            && w.iter()
                .all(|w| (200..210).contains(&w.0) && (200..210).contains(&w.1)),
        "back at blue's spawn: {w:?}"
    );
}

#[test]
fn when_time_is_up_it_is_a_draw_or_the_team_closest_to_its_win_point_wins() {
    let (_dir, mut h, red, _blue) =
        round(&RULES.replace("RoundSecs = 30", "RoundSecs = 30\nTimeUp = draw"));
    h.texts(red);
    h.tick(3000);
    let texts = h.texts(red);
    assert!(said(&texts, "Round 1 is a draw (time is up)."), "{texts:?}");

    let (_dir, mut h, red, blue) = round(&format!("{RULES}TimeUp = ground\n"));
    h.at(red, (190, 190));
    h.at(blue, (130, 130));
    h.texts(red);
    h.tick(3000);
    let texts = h.texts(red);
    assert!(
        said(
            &texts,
            "Red wins round 1 (time is up, Red got closest): Red 1, Blue 0."
        ),
        "{texts:?}"
    );
}

/// The banners in `hud`: style, freq and text.
fn banners(hud: &[Hud]) -> Vec<(Style, Option<u16>, String)> {
    hud.iter()
        .filter_map(|m| match m {
            Hud::Banner {
                style, freq, text, ..
            } => Some((*style, *freq, String::from_utf8_lossy(text).into_owned())),
            _ => None,
        })
        .collect()
}

#[test]
fn the_hud_has_the_phase_the_round_wins_and_a_win_banner_for_the_winner() {
    let dir = zone(RULES);
    let mut h = H::new(&dir);
    let eye = h.eye("eye-pilot");
    let red = h.player("red-pilot", 0);
    let _blue = h.player("blue-pilot", 1);
    h.until_go();
    h.hud(eye);
    h.at(red, BLUE);
    let hud = h.hud(eye);
    let b = banners(&hud);
    assert!(
        b.contains(&(Style::Win, Some(0), "Red wins round 1".into())),
        "{b:?}"
    );
    let state = hud
        .iter()
        .rev()
        .find_map(|m| match m {
            Hud::State(s) => Some(s.clone()),
            _ => None,
        })
        .expect("a state");
    assert_eq!(state.phase, Phase::Over);
    assert_eq!(state.round, 1);
    let mut scores = state.scores.clone();
    scores.sort();
    assert_eq!(scores, vec![(0, 1), (1, 0)]);
}

#[test]
fn settings_that_cannot_work_keep_the_module_off() {
    for (section, why) in [
        (
            RULES.replace("SpawnB = blue-base", "SpawnB = nowhere"),
            "SpawnB",
        ),
        (
            RULES.replace("SpawnB = blue-base", "SpawnB = red-base"),
            "SpawnA and SpawnB are the same region, red-base",
        ),
        (
            RULES.replace("GoalB = red-base", "GoalB = blue-base"),
            "GoalA and GoalB are the same region, blue-base",
        ),
        (
            RULES
                .replace("GoalA = blue-base", "GoalA = red-base")
                .replace("GoalB = red-base", "GoalB = spot-a"),
            "GoalA is the team's own spawn, red-base",
        ),
        (
            format!("{RULES}TeamB = 0\n"),
            "TeamA and TeamB are the same frequency, 0",
        ),
        (
            RULES.replace("GoalA = blue-base", "GoalA = nowhere"),
            "GoalA",
        ),
    ] {
        let dir = zone(&section);
        let mut h = H::new(&dir);
        let red = h.player("red-pilot", 0);
        h.texts(red);
        h.chat(red, "?luastatus");
        let texts = h.texts(red).join("\n");
        assert!(texts.contains(why), "{section}: {texts}");
    }
}
