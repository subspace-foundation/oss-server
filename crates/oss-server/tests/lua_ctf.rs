//! The capture the flag example module (`examples/lua/ctf`) in a zone, on an
//! invented map with two bases, played by test players: a flag is picked
//! up, dropped and sent home; a capture scores; the first team to the
//! target wins, or the leader when the clock runs out; a reload hands the
//! flags back; and a base given as an owner's rectangle (`ctf:BaseA`, Lua
//! server API 0.9.0) is used by its name like any region.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login, SetShip};
use oss_proto::common::chat_type;
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::lua::hud::{self, Message as Hud, Style};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::flagcore::{self, FlagState};
use oss_server::modules::game;
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const MAIN: &str = include_str!("../../../examples/lua/ctf/main.lua");
const MANIFEST: &str = include_str!("../../../examples/lua/ctf/module.toml");

/// Red's base: tiles 100–109 square. Blue's: tiles 200–209 square.
const RED: (u16, u16) = (105, 105);
const BLUE: (u16, u16) = (205, 205);
/// A tile in neither base.
const FIELD: (u16, u16) = (150, 150);
/// The tile at the centre of each base's box: where its flag stands.
const RED_HOME: (i32, i32) = (105, 105);
const BLUE_HOME: (i32, i32) = (205, 205);
/// The owner rectangle's region: tiles 300–309 square.
const OWNED: (u16, u16) = (305, 305);
const OWNED_HOME: (i32, i32) = (305, 305);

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

/// A zone whose default arena runs the module with the `[ctf]` lines
/// `section`, on a map with the regions `red-base`, `blue-base` and
/// `ctf:BaseA` (as a zone names an owner's rectangle for `BaseA`).
fn zone(section: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-ctf-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let arena = format!(
        "[General]\nMap = ctf-test.lvl\n[Misc]\nRegionCheckInterval = 10\n[Lua]\nModules = ctf\nHudPack = {HUD_PACK}\n[ctf]\n{section}"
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
            b"[default]\ncmd_luareload = 1\ncmd_luastatus = 1\ncmd_ctf = 1\n".to_vec(),
        ),
        ("conf/staff.conf".into(), Vec::new()),
        (format!("packs/{HUD_PACK}-1.0.0.zip"), hud_archive()),
        ("arenas/(default)/arena.conf".into(), arena.into_bytes()),
        ("lua/ctf/main.lua".into(), MAIN.as_bytes().to_vec()),
        ("lua/ctf/module.toml".into(), MANIFEST.as_bytes().to_vec()),
        (
            "maps/ctf-test.lvl".into(),
            level_with(&[
                ("red-base", 100..110, 100..110),
                ("blue-base", 200..210, 200..210),
                ("ctf:BaseA", 300..310, 300..310),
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

/// The usual bases, two captures to win, quick rounds.
const RULES: &str = "BaseA = red-base\nBaseB = blue-base\nCapturesToWin = 2\nRoundSecs = 60\n\
                     ReturnSecs = 5\nOverSecs = 2\nCapturePoints = 50\n";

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

    fn points(&self, p: PlayerId) -> i64 {
        let pl = self.zone.players.get(p).expect("player");
        i64::from(pl.score.flag_points)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Flag {
    At(i32, i32),
    Carried(PlayerId),
    Off,
}

/// The two flags stand at home; `?ctf` says the score.
fn home_and_score(h: &mut H, p: PlayerId, red: u32, blue: u32) {
    assert_eq!(h.flag(0), Flag::At(RED_HOME.0, RED_HOME.1));
    assert_eq!(h.flag(1), Flag::At(BLUE_HOME.0, BLUE_HOME.1));
    h.texts(p);
    h.chat(p, "?ctf");
    let texts = h.texts(p);
    let want = format!("Red {red} (flag at home), Blue {blue} (flag at home)");
    assert!(texts.iter().any(|t| t.contains(&want)), "{texts:?}");
}

#[test]
fn flags_stand_at_home_and_a_capture_scores_until_a_team_wins() {
    let dir = zone(RULES);
    let mut h = H::new(&dir);
    let red = h.player("red-pilot", 0);
    let blue = h.player("blue-pilot", 1);
    assert_eq!(flagcore::flag_count(&h.zone, h.arena()), 2);
    home_and_score(&mut h, red, 0, 0);

    // your own flag at home stays there; a spectator or another team touches nothing
    h.touch(red, 0);
    assert_eq!(h.flag(0), Flag::At(RED_HOME.0, RED_HOME.1));
    let watcher = h.join("watcher");
    h.touch(watcher, 1);
    assert_eq!(h.flag(1), Flag::At(BLUE_HOME.0, BLUE_HOME.1));
    let third = h.player("green-pilot", 7);
    h.touch(third, 1);
    assert_eq!(h.flag(1), Flag::At(BLUE_HOME.0, BLUE_HOME.1));

    // red picks up blue's flag, carries it home and scores
    h.texts(blue);
    h.touch(red, 1);
    assert_eq!(h.flag(1), Flag::Carried(red));
    let texts = h.texts(blue);
    assert!(
        texts.iter().any(|t| t == "red-pilot has Blue's flag."),
        "{texts:?}"
    );
    h.at(red, RED);
    let texts = h.texts(blue);
    assert!(
        texts
            .iter()
            .any(|t| t == "red-pilot captured Blue's flag: Red 1, Blue 0."),
        "{texts:?}"
    );
    assert_eq!(h.points(red), 50, "CapturePoints");
    home_and_score(&mut h, blue, 1, 0);

    // the second capture wins the round; the flags leave the map until the next
    h.at(red, FIELD);
    h.touch(red, 1);
    h.at(red, RED);
    let texts = h.texts(blue);
    assert!(
        texts
            .iter()
            .any(|t| t == "Red wins round 1 (red-pilot made the winning capture), 2 to 0."),
        "{texts:?}"
    );
    assert_eq!((h.flag(0), h.flag(1)), (Flag::Off, Flag::Off));
    h.touch(blue, 0);
    assert_eq!(h.flag(0), Flag::Off, "nothing to touch between rounds");
    h.tick(220);
    let texts = h.texts(blue);
    assert!(
        texts
            .iter()
            .any(|t| t == "Round 2: capture the flag, first to 2."),
        "{texts:?}"
    );
    home_and_score(&mut h, blue, 0, 0);
}

#[test]
fn a_dropped_flag_waits_goes_home_when_its_team_touches_it_or_after_return_secs() {
    let dir = zone(RULES);
    let mut h = H::new(&dir);
    let red = h.player("red-pilot", 0);
    let blue = h.player("blue-pilot", 1);

    // red takes blue's flag and drops it in the field by changing ship
    h.touch(red, 1);
    h.at(red, FIELD);
    h.texts(blue);
    h.set_ship(red, 2);
    let texts = h.texts(blue);
    assert!(
        texts.iter().any(|t| t == "red-pilot dropped Blue's flag."),
        "{texts:?}"
    );
    let dropped = h.flag(1);
    assert!(matches!(dropped, Flag::At(..)), "{dropped:?}");
    assert_ne!(dropped, Flag::At(BLUE_HOME.0, BLUE_HOME.1));

    // blue touches its own dropped flag: home it goes
    h.touch(blue, 1);
    assert_eq!(h.flag(1), Flag::At(BLUE_HOME.0, BLUE_HOME.1));
    let texts = h.texts(blue);
    assert!(
        texts
            .iter()
            .any(|t| t == "blue-pilot returned Blue's flag."),
        "{texts:?}"
    );

    // dropped again and left alone: after ReturnSecs it is back, and not before
    h.at(red, FIELD);
    h.touch(red, 1);
    h.set_ship(red, 1);
    h.tick(400);
    assert!(matches!(h.flag(1), Flag::At(..)));
    assert_ne!(h.flag(1), Flag::At(BLUE_HOME.0, BLUE_HOME.1), "not yet");
    h.texts(blue);
    h.tick(120);
    assert_eq!(h.flag(1), Flag::At(BLUE_HOME.0, BLUE_HOME.1));
    let texts = h.texts(blue);
    assert!(
        texts
            .iter()
            .any(|t| t == "Blue's flag is back in its base."),
        "{texts:?}"
    );

    // a flag picked up again before its time keeps going: the return is off
    h.touch(red, 1);
    h.set_ship(red, 2);
    h.tick(300);
    h.touch(red, 1);
    h.tick(400);
    assert_eq!(
        h.flag(1),
        Flag::Carried(red),
        "the old return does not take it"
    );
}

#[test]
fn no_capture_while_your_own_flag_is_away() {
    let dir = zone(RULES);
    let mut h = H::new(&dir);
    let red = h.player("red-pilot", 0);
    let blue = h.player("blue-pilot", 1);
    h.touch(blue, 0);
    assert_eq!(h.flag(0), Flag::Carried(blue));
    h.touch(red, 1);
    h.at(red, RED);
    assert_eq!(
        h.flag(1),
        Flag::Carried(red),
        "red's flag is away: no capture"
    );
    h.at(blue, BLUE);
    assert_eq!(
        h.flag(1),
        Flag::Carried(red),
        "nor for blue, whose flag red holds"
    );
    assert_eq!(h.flag(0), Flag::Carried(blue));
}

#[test]
fn when_time_is_up_the_leader_wins_and_level_is_a_draw() {
    let dir = zone(&RULES.replace("RoundSecs = 60", "RoundSecs = 10"));
    let mut h = H::new(&dir);
    let red = h.player("red-pilot", 0);
    let blue = h.player("blue-pilot", 1);
    h.touch(blue, 0);
    h.at(blue, BLUE);
    h.texts(red);
    h.tick(1000);
    let texts = h.texts(red);
    assert!(
        texts
            .iter()
            .any(|t| t == "Blue wins round 1 (time is up), 1 to 0."),
        "{texts:?}"
    );
    h.tick(220);
    h.texts(red);
    h.tick(1000);
    let texts = h.texts(red);
    assert!(
        texts
            .iter()
            .any(|t| t == "Round 2 is a draw (time is up), 0 to 0."),
        "{texts:?}"
    );
}

#[test]
fn a_reload_hands_the_flags_back_and_nothing_stays_carried() {
    let dir = zone(RULES);
    let mut h = H::new(&dir);
    let red = h.player("red-pilot", 0);
    h.touch(red, 1);
    assert_eq!(h.flag(1), Flag::Carried(red));
    std::fs::write(dir.0.join("lua/ctf/main.lua"), "print('no flags')").expect("write");
    std::fs::write(
        dir.0.join("lua/ctf/module.toml"),
        "id = \"ctf\"\nname = \"Off\"\nversion = \"0.0.1\"\napi = \"0.8.0\"\n",
    )
    .expect("write");
    h.chat(red, "?luareload");
    assert_eq!(flagcore::flag_count(&h.zone, h.arena()), 0);
    assert_eq!(h.zone.players.get(red).expect("player").flags_carried, 0);
}

#[test]
fn an_owner_rectangle_is_a_base_by_the_name_the_zone_gives_it() {
    let dir = zone(&RULES.replace("BaseA = red-base", "BaseA = ctf:BaseA"));
    let mut h = H::new(&dir);
    let red = h.player("red-pilot", 0);
    let blue = h.player("blue-pilot", 1);
    assert_eq!(h.flag(0), Flag::At(OWNED_HOME.0, OWNED_HOME.1));
    h.touch(red, 1);
    h.at(red, RED);
    assert_eq!(
        h.flag(1),
        Flag::Carried(red),
        "red-base is no base of red's now"
    );
    h.texts(blue);
    h.at(red, OWNED);
    let texts = h.texts(blue);
    assert!(
        texts
            .iter()
            .any(|t| t == "red-pilot captured Blue's flag: Red 1, Blue 0."),
        "{texts:?}"
    );
}

#[test]
fn a_base_the_map_lacks_or_two_teams_alike_keep_the_module_off() {
    for (section, why) in [
        (
            RULES.replace("BaseB = blue-base", "BaseB = nowhere"),
            "BaseB",
        ),
        (
            RULES.replace("BaseB = blue-base", "BaseB = red-base"),
            "BaseA and BaseB are the same region, red-base",
        ),
        (
            format!("{RULES}TeamB = 0\n"),
            "TeamA and TeamB are the same frequency, 0",
        ),
    ] {
        let dir = zone(&section);
        let mut h = H::new(&dir);
        let red = h.player("red-pilot", 0);
        assert_eq!(flagcore::flag_count(&h.zone, h.arena()), 0, "{section}");
        h.texts(red);
        h.chat(red, "?luastatus");
        let texts = h.texts(red).join("\n");
        assert!(texts.contains(why), "{section}: {texts}");
    }
}

#[test]
fn a_carrier_killed_by_the_flag_s_own_team_sends_it_home() {
    let dir = zone(RULES);
    let mut h = H::new(&dir);
    let red = h.player("red-pilot", 0);
    let blue = h.player("blue-pilot", 1);
    h.touch(red, 1);
    assert_eq!(h.flag(1), Flag::Carried(red));
    h.texts(blue);
    let mut buf = Vec::new();
    c2s::Death {
        killer: blue.0 as i16,
        bounty: 10,
    }
    .encode(&mut buf);
    h.zone.handle_packet(red, &buf);
    h.tick(30);
    assert_eq!(h.flag(1), Flag::At(BLUE_HOME.0, BLUE_HOME.1));
    let texts = h.texts(blue);
    assert!(
        texts
            .iter()
            .any(|t| t == "blue-pilot returned Blue's flag."),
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
fn a_round_win_banner_names_the_winner_and_captures_and_draws_none() {
    let dir = zone(RULES);
    let mut h = H::new(&dir);
    let eye = h.eye("eye-pilot");
    let red = h.player("red-pilot", 0);
    let _blue = h.player("blue-pilot", 1);
    h.hud(eye);
    for _ in 0..2 {
        h.at(red, FIELD);
        h.touch(red, 1);
        h.at(red, RED);
    }
    let b = banners(&h.hud(eye));
    assert!(
        b.contains(&(
            Style::Win,
            None,
            "red-pilot captured Blue's flag: Red 1, Blue 0.".into()
        )),
        "a capture is no result: {b:?}"
    );
    assert!(
        b.contains(&(
            Style::Win,
            Some(0),
            "Red wins round 1 (red-pilot made the winning capture), 2 to 0.".into()
        )),
        "{b:?}"
    );

    let dir = zone(&RULES.replace("RoundSecs = 60", "RoundSecs = 10"));
    let mut h = H::new(&dir);
    let eye = h.eye("eye-pilot");
    h.hud(eye);
    h.tick(1100);
    let b = banners(&h.hud(eye));
    assert!(
        b.contains(&(
            Style::Info,
            None,
            "Round 1 is a draw (time is up), 0 to 0.".into()
        )),
        "{b:?}"
    );
}
