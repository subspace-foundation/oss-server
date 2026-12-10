//! The hold the base example module (`examples/lua/hold-base`) in a zone, on
//! an invented map with one base, played by test players: a team alone in
//! the base scores a second each second, a contested or empty base scores
//! nothing, dead ships and spectators don't count, the first team to the
//! target wins, or the leader when the clock runs out (level is a draw), a
//! reload starts afresh, and a base given as an owner's rectangle
//! (`hold-base:Base`, Lua server API 0.9.0) is used by its name like any
//! region.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login, SetShip};
use oss_proto::common::chat_type;
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::lua::hud::{self, Marker, MarkerKind, Message as Hud, Motion, Style};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::game;
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const MAIN: &str = include_str!("../../../examples/lua/hold-base/main.lua");
const MANIFEST: &str = include_str!("../../../examples/lua/hold-base/module.toml");

/// A tile in the map's base region (tiles 100–109 square).
const BASE: (u16, u16) = (105, 105);
/// A tile outside every region.
const FIELD: (u16, u16) = (150, 150);
/// A tile in the owner rectangle's region (tiles 300–309 square).
const OWNED: (u16, u16) = (305, 305);
/// Ticks of 10 ms in a second.
const SEC: u64 = 100;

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

/// A zone whose default arena runs the module with the `[hold-base]` lines
/// `section`, on a map with the regions `base` and `hold-base:Base` (as a
/// zone names an owner's rectangle for `Base`).
fn zone(section: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("oss-hold-base-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let arena = format!(
        "[General]\nMap = hold-test.lvl\n[Misc]\nRegionCheckInterval = 10\n[Lua]\nModules = hold-base\nHudPack = {HUD_PACK}\n[hold-base]\n{section}"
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
            b"[default]\ncmd_luareload = 1\ncmd_luastatus = 1\ncmd_hold = 1\n".to_vec(),
        ),
        ("conf/staff.conf".into(), Vec::new()),
        (format!("packs/{HUD_PACK}-1.0.0.zip"), hud_archive()),
        ("arenas/(default)/arena.conf".into(), arena.into_bytes()),
        ("lua/hold-base/main.lua".into(), MAIN.as_bytes().to_vec()),
        (
            "lua/hold-base/module.toml".into(),
            MANIFEST.as_bytes().to_vec(),
        ),
        (
            "maps/hold-test.lvl".into(),
            level_with(&[
                ("base", 100..110, 100..110),
                ("hold-base:Base", 300..310, 300..310),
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

/// Five seconds to win, quick rounds.
const RULES: &str = "Base = base\nHoldSecs = 5\nRoundSecs = 60\nOverSecs = 2\n";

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

    /// Whether `p` was sent `line` since the last call.
    fn heard(&mut self, p: PlayerId, line: &str) -> bool {
        let texts = self.texts(p);
        let found = texts.iter().any(|t| t == line);
        if !found {
            eprintln!("{texts:?}");
        }
        found
    }

    /// What `?hold` tells `p`.
    fn hold(&mut self, p: PlayerId) -> String {
        self.texts(p);
        self.chat(p, "?hold");
        let texts = self.texts(p);
        texts
            .into_iter()
            .find(|t| t.starts_with("Round "))
            .unwrap_or_else(|| panic!("no ?hold answer"))
    }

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
}

#[test]
fn a_team_alone_in_the_base_holds_it_and_wins_at_hold_secs() {
    let dir = zone(RULES);
    let mut h = H::new(&dir);
    let red = h.player("red-pilot", 0);
    let blue = h.player("blue-pilot", 1);
    assert!(
        h.hold(blue)
            .contains("nobody has held the base; the base is empty")
    );

    h.texts(blue);
    h.at(red, BASE);
    h.tick(SEC);
    assert!(h.heard(blue, "Freq 0 holds the base."));
    h.tick(2 * SEC);
    let s = h.hold(blue);
    assert!(s.contains("freq 0 3s; the base is held by freq 0"), "{s}");

    // seconds add up: out and back in, the count goes on from where it was
    h.at(red, FIELD);
    h.tick(3 * SEC);
    let s = h.hold(blue);
    assert!(s.contains("freq 0 3s; the base is empty"), "{s}");
    h.at(red, BASE);
    h.tick(SEC);
    let s = h.hold(blue);
    assert!(s.contains("freq 0 4s"), "{s}");
    h.tick(SEC);
    assert!(h.heard(blue, "Freq 0 wins round 1 (held the base 5 seconds)."));

    // between rounds nothing counts; then every team starts again at 0
    h.tick(SEC);
    assert!(h.hold(blue).contains("round over"));
    h.tick(2 * SEC);
    assert!(h.heard(blue, "Round 2: hold the base for 5 seconds to win."));
    let s = h.hold(blue);
    assert!(s.starts_with("Round 2, 5 to win: freq 0 "), "{s}");
}

#[test]
fn a_contested_or_empty_base_counts_for_nobody_nor_do_dead_ships_or_spectators() {
    let dir = zone(RULES);
    let mut h = H::new(&dir);
    let red = h.player("red-pilot", 0);
    let blue = h.player("blue-pilot", 1);
    let watcher = h.join("watcher");

    h.at(red, BASE);
    h.at(blue, BASE);
    h.texts(watcher);
    h.tick(SEC);
    assert!(h.heard(watcher, "The base is contested."));
    h.tick(3 * SEC);
    let s = h.hold(watcher);
    assert!(
        s.contains("nobody has held the base; the base is contested"),
        "{s}"
    );

    // blue dies in the base: red alone has a ship alive there
    h.die(blue, red);
    h.tick(SEC);
    assert!(h.heard(watcher, "Freq 0 holds the base."));
    // blue comes back into play elsewhere
    h.at(blue, FIELD);

    // red goes to spectator mode, at the same spot: the base is empty
    h.set_ship(red, 8);
    h.tick(SEC);
    let before = h.hold(watcher);
    assert!(before.contains("the base is empty"), "{before}");
    h.tick(3 * SEC);
    let after = h.hold(watcher);
    assert_eq!(
        before.split(';').next(),
        after.split(';').next(),
        "an empty base adds nothing"
    );
    assert!(!after.contains("freq 1"), "{after}");
}

#[test]
fn when_time_is_up_the_longest_holder_wins_and_level_is_a_draw() {
    let dir = zone(
        &RULES
            .replace("HoldSecs = 5", "HoldSecs = 100")
            .replace("RoundSecs = 60", "RoundSecs = 10"),
    );
    let mut h = H::new(&dir);
    let red = h.player("red-pilot", 0);
    let blue = h.player("blue-pilot", 1);
    h.at(blue, BASE);
    h.tick(3 * SEC);
    h.at(blue, FIELD);
    h.at(red, BASE);
    h.tick(SEC);
    h.at(red, FIELD);
    h.texts(red);
    h.tick(8 * SEC);
    let texts = h.texts(red);
    assert!(
        texts
            .iter()
            .any(|t| t.starts_with("Freq 1 wins round 1 (time is up, ")
                && t.ends_with(" seconds held).")),
        "{texts:?}"
    );

    // nobody holds round 2: a draw
    h.tick(2 * SEC);
    h.texts(red);
    h.tick(11 * SEC);
    assert!(h.heard(red, "Round 2 is a draw (time is up)."));
}

#[test]
fn a_reload_starts_the_game_afresh() {
    let dir = zone(RULES);
    let mut h = H::new(&dir);
    let red = h.player("red-pilot", 0);
    h.at(red, BASE);
    h.tick(3 * SEC);
    assert!(h.hold(red).contains("freq 0 "));
    h.at(red, FIELD);
    h.texts(red);
    h.chat(red, "?luareload");
    h.tick(SEC);
    assert!(h.heard(red, "Round 1: hold the base for 5 seconds to win."));
    let s = h.hold(red);
    assert!(
        s.starts_with("Round 1, 5 to win: nobody has held the base"),
        "{s}"
    );
}

#[test]
fn an_owner_rectangle_is_the_base_by_the_name_the_zone_gives_it() {
    let dir = zone(&RULES.replace("Base = base", "Base = hold-base:Base"));
    let mut h = H::new(&dir);
    let red = h.player("red-pilot", 0);
    h.at(red, BASE);
    h.tick(2 * SEC);
    let s = h.hold(red);
    assert!(
        s.contains("the base is empty"),
        "the map's base is not the base now: {s}"
    );
    h.texts(red);
    h.at(red, OWNED);
    h.tick(SEC);
    assert!(h.heard(red, "Freq 0 holds the base."));
}

#[test]
fn a_base_the_map_lacks_keeps_the_module_off() {
    let dir = zone(&RULES.replace("Base = base", "Base = nowhere"));
    let mut h = H::new(&dir);
    let red = h.player("red-pilot", 0);
    h.texts(red);
    h.chat(red, "?luastatus");
    let texts = h.texts(red).join("\n");
    assert!(texts.contains("setting Base has no valid value"), "{texts}");
}

/// The base's marker as `hud` last set it.
fn base_marker(hud: &[Hud]) -> Option<Option<Marker>> {
    hud.iter().rev().find_map(|m| match m {
        Hud::Marker { id: 0, marker } => Some(*marker),
        _ => None,
    })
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

/// The marker of the base (tiles 100–109 square: centre pixel 1680,
/// radius half its 160 pixels) with `freq` and `state`.
fn base(freq: Option<u16>, state: Motion) -> Option<Option<Marker>> {
    Some(Some(Marker {
        kind: MarkerKind::Zone,
        freq,
        x: 1680,
        y: 1680,
        state,
        radius: 80,
    }))
}

#[test]
fn the_base_marker_says_held_contested_or_empty() {
    let dir = zone(RULES);
    let mut h = H::new(&dir);
    let eye = h.eye("eye-pilot");
    assert_eq!(base_marker(&h.hud(eye)), base(None, Motion::Idle), "empty");
    let red = h.player("red-pilot", 0);
    let blue = h.player("blue-pilot", 1);
    h.hud(eye);

    h.at(red, BASE);
    h.tick(SEC);
    assert_eq!(
        base_marker(&h.hud(eye)),
        base(Some(0), Motion::Moving),
        "held"
    );
    h.at(blue, BASE);
    h.tick(SEC);
    assert_eq!(base_marker(&h.hud(eye)), base(None, Motion::Contested));
    h.at(blue, FIELD);
    h.tick(SEC);
    assert_eq!(base_marker(&h.hud(eye)), base(Some(0), Motion::Moving));
    h.at(red, FIELD);
    h.tick(SEC);
    assert_eq!(base_marker(&h.hud(eye)), base(None, Motion::Idle));
    h.tick(2 * SEC);
    assert_eq!(base_marker(&h.hud(eye)), None, "sent on a change only");

    // a newcomer gets the marker as it is
    h.at(blue, BASE);
    h.tick(SEC);
    let late = h.eye("late-pilot");
    assert_eq!(base_marker(&h.hud(late)), base(Some(1), Motion::Moving));
}

#[test]
fn a_win_banner_names_the_winner_and_a_draw_none() {
    let dir = zone(RULES);
    let mut h = H::new(&dir);
    let eye = h.eye("eye-pilot");
    let red = h.player("red-pilot", 0);
    h.hud(eye);
    h.at(red, BASE);
    h.tick(6 * SEC);
    let b = banners(&h.hud(eye));
    assert!(
        b.contains(&(Style::Alert, None, "Freq 0 holds the base.".into())),
        "{b:?}"
    );
    assert!(
        b.contains(&(
            Style::Win,
            Some(0),
            "Freq 0 wins round 1 (held the base 5 seconds).".into()
        )),
        "{b:?}"
    );

    let dir = zone(
        &RULES
            .replace("HoldSecs = 5", "HoldSecs = 100")
            .replace("RoundSecs = 60", "RoundSecs = 10"),
    );
    let mut h = H::new(&dir);
    let eye = h.eye("eye-pilot");
    h.hud(eye);
    h.tick(11 * SEC);
    let b = banners(&h.hud(eye));
    assert!(
        b.contains(&(Style::Info, None, "Round 1 is a draw (time is up).".into())),
        "{b:?}"
    );
}
