//! The `quest-line` example pack (`examples/npc/quest-line`), end to end.
//!
//! The zone here is installed the way the pack's README says, step by step:
//! the bundled zone as `--init-zone` writes it, the README's lines added to
//! `conf/modules.conf`, the pack copied into `packs/`, the shipped
//! `arena.conf` and the generated map in `arenas/cove/`. Nothing else is
//! set, so a README step the arena needs and the README lacks fails here.
//!
//! On that zone a classic client (no HUD pack: the line is read in private
//! messages) logs in with the zone password the zone made, as a player
//! would, and plays the whole line through the Keeper's dialogue: the ball,
//! the flags and the bricks are the arena's own, picked up, fired and
//! dropped with the packets a client sends; the NPCs are the ones the quests
//! spawn.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use oss_npc::check::{CheckContext, check_report, parse_pack};
use oss_npc::quest::Trigger;
use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::position::C2SPosition;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::modules::core as core_mod;
use oss_server::modules::flagcore::{self, FlagState};
use oss_server::modules::npc::quest;
use oss_server::modules::{balls, chat, npc};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

#[path = "../examples/make_quest_line_map.rs"]
mod quest_line_map;

const PACK: &str = "quest-line.npcs";
const ARENA: &str = "cove";

/// The README's install steps, line for line. The test below does each of
/// them to its zone, and checks that the README still says exactly this.
const INSTALL: &[&str] = &[
    "cargo run --release -p oss-server -- --init-zone myzone",
    "mkdir -p myzone/packs/quest-line.npcs myzone/arenas/cove",
    "cp -R examples/npc/quest-line/server myzone/packs/quest-line.npcs/",
    "cp examples/npc/quest-line/arena.conf myzone/arenas/cove/arena.conf",
    "cargo run -p oss-server --example make_quest_line_map -- myzone/arenas/cove/cove.lvl",
    "printf 'npc\\nrpg\\n' >> myzone/conf/modules.conf",
    "cargo run --release -p oss-server -- --zone myzone",
];

/// The modules the README's `printf` adds to `conf/modules.conf`.
const ADDED_MODULES: &str = "npc\nrpg\n";

/// The line, in order: `(id, name, the Keeper's option for it)`.
const LINE: [(&str, &str, &str); 6] = [
    ("the_dark_lamp", "The Dark Lamp", "The dark lamp"),
    ("oil_for_the_lamp", "Oil for the Lamp", "Oil for the lamp"),
    ("the_cove_colour", "The Cove's Colour", "The cove's colour"),
    (
        "wreckers_at_gull_rock",
        "Wreckers at Gull Rock",
        "Wreckers at Gull Rock",
    ),
    ("hold_the_lamp", "Hold the Lamp", "Hold the lamp"),
    ("the_captains_run", "The Captain's Run", "The captain's run"),
];

/// Each named place and the grid square (as the radar shows it) the texts
/// give for it.
const SQUARES: [(&str, &str); 7] = [
    ("dock", "H11"),
    ("storehouse", "I9"),
    ("galley", "I12"),
    ("lamp_room", "L10"),
    ("gull_rock", "J9"),
    ("channel_shoal", "K12"),
    ("the_bar", "L9"),
];

fn example_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/npc/quest-line")
}

/// Every file under `server/`, as `(pack path, text)`, read from the
/// example folder as it ships.
fn pack_files() -> Vec<(String, String)> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, String)>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .expect("the example's folder")
            .map(|e| e.expect("entry").path())
            .collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                walk(&p, base, out);
            } else {
                let rel = p.strip_prefix(base).expect("under the example");
                let rel = rel.to_string_lossy().replace('\\', "/");
                out.push((rel, std::fs::read_to_string(&p).expect("text")));
            }
        }
    }
    let base = example_dir();
    let mut out = Vec::new();
    walk(&base.join("server"), &base, &mut out);
    out
}

fn readme() -> String {
    std::fs::read_to_string(example_dir().join("README.md")).expect("README.md")
}

fn shipped_arena_conf() -> String {
    std::fs::read_to_string(example_dir().join("arena.conf")).expect("arena.conf")
}

/// The grid square of a point in tiles: a letter for the column and a
/// number for the row, each of the 20 a twentieth of the map.
fn square(tx: u32, ty: u32) -> String {
    let col = char::from(b'A' + u8::try_from(tx * 20 / 1024).expect("on the map"));
    format!("{col}{}", ty * 20 / 1024 + 1)
}

/// The centre of a region, in tiles: the middle of the box round it.
fn centre(name: &str) -> (u32, u32) {
    let quest_line_map::Area(_, x, y) = quest_line_map::area(name);
    (
        u32::from(x.start() + x.end()) / 2,
        u32::from(y.start() + y.end()) / 2,
    )
}

/// Whether tile `(x, y)` is in the region `name`.
fn inside(name: &str, (x, y): (u32, u32)) -> bool {
    let quest_line_map::Area(_, xs, ys) = quest_line_map::area(name);
    u16::try_from(x).is_ok_and(|x| xs.contains(&x))
        && u16::try_from(y).is_ok_and(|y| ys.contains(&y))
}

/// The middle of tile `(tx, ty)`, in pixels.
fn px((tx, ty): (u32, u32)) -> (i16, i16) {
    (
        i16::try_from(tx * 16 + 8).expect("px"),
        i16::try_from(ty * 16 + 8).expect("px"),
    )
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A zone installed by the README's steps.
fn install() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("oss-quest-line-{}-{nanos}-{n}", std::process::id()));
    let owned = TempDir(dir.clone());
    // --init-zone
    oss_server::default_zone::write_to(&dir).expect("the bundled zone");
    // mkdir -p, then cp -R the pack
    let pack = dir.join("packs").join(PACK);
    for (path, text) in pack_files() {
        let p = pack.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, text).expect("write the pack");
    }
    // the arena: its conf and its map
    let arena = dir.join("arenas").join(ARENA);
    std::fs::create_dir_all(&arena).expect("mkdir");
    std::fs::write(arena.join("arena.conf"), shipped_arena_conf()).expect("arena.conf");
    std::fs::write(arena.join("cove.lvl"), quest_line_map::level().to_bytes()).expect("map");
    // the modules
    let modules = dir.join("conf/modules.conf");
    let mut conf = std::fs::read_to_string(&modules).expect("modules.conf");
    conf.push_str(ADDED_MODULES);
    std::fs::write(&modules, conf).expect("modules.conf");
    owned
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    /// Everything sent to each player and not yet read.
    inbox: BTreeMap<PlayerId, Vec<Vec<u8>>>,
    /// The zone password the zone made on its first start.
    password: String,
    #[allow(dead_code)]
    dir: TempDir,
}

impl H {
    fn new() -> Self {
        let dir = install();
        let zone = ServerBuilder::new(&dir.0).build_zone().expect("zone");
        // what the server prints on its first start, as written to passwd.conf
        let passwd = std::fs::read_to_string(dir.0.join("conf/passwd.conf")).expect("passwd");
        let password = passwd
            .lines()
            .filter(|l| l.contains("ZonePassword") && !l.trim_start().starts_with(';'))
            .find_map(|l| l.split_once('=').map(|(_, v)| v.trim().to_owned()))
            .expect("a zone password was made");
        let mut h = Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            inbox: BTreeMap::new(),
            password,
            dir,
        };
        h.tick(2);
        h
    }

    fn collect(&mut self) {
        self.lo.collect(&mut self.zone);
        let ids: Vec<PlayerId> = self.zone.players.iter().map(|p| p.id).collect();
        for p in ids {
            let got = self.lo.take(p);
            self.inbox
                .entry(p)
                .or_default()
                .extend(got.into_iter().map(|(d, _)| d));
        }
    }

    fn tick(&mut self, n: u64) {
        for _ in 0..n {
            self.t += 1;
            self.zone.set_now(Ticks(self.t));
            // chat's flood counter decays by the wall clock: keep it with
            // the zone's time, so talking once a second is what it is
            self.zone
                .res
                .insert(chat::WallClock(1_800_000_000 + self.t / 100));
            oss_server::timers::run_due(&mut self.zone);
            self.collect();
        }
    }

    fn send(&mut self, p: PlayerId, data: &[u8]) {
        self.zone.handle_packet(p, data);
        self.collect();
    }

    fn send_packet(&mut self, p: PlayerId, pkt: &impl Packet) {
        let mut buf = Vec::new();
        pkt.encode(&mut buf);
        self.send(p, &buf);
    }

    /// Logs in as `name`, a classic client, with the zone password.
    fn login(&mut self, name: &str) -> PlayerId {
        let p = core_mod::new_connection(&mut self.zone, ClientKind::Vie, None).expect("slot");
        let password = self.password.clone();
        self.send_packet(
            p,
            &Login {
                kind: c2s::kind::LOGIN,
                flags: 0,
                name: FixedStr::new(name.as_bytes()),
                password: FixedStr::new(password.as_bytes()),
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
            },
        );
        self.tick(10);
        p
    }

    /// Logs in and enters the cove in a warbird, where the arena spawns
    /// players: on the jetty, beside the Keeper.
    fn join(&mut self, name: &str) -> PlayerId {
        let p = self.login(name);
        self.send_packet(
            p,
            &GoArena {
                ship: 0,
                x_res: 1024,
                y_res: 768,
                arena_type: -3,
                arena: FixedStr::new(ARENA.as_bytes()),
                ..Default::default()
            },
        );
        self.tick(20);
        let a = self.arena_of(p);
        assert!(npc::has_world(&self.zone, a), "the cove has a world");
        self.at(p, spawn_px());
        p
    }

    /// `p` reports a position.
    fn at(&mut self, p: PlayerId, (x, y): (i16, i16)) {
        self.send_packet(
            p,
            &C2SPosition {
                x,
                y,
                time: self.t as u32,
                energy: 1000,
                ..Default::default()
            },
        );
        self.tick(5);
    }

    /// `p` stays at `pos` for `secs` seconds, reporting it twice a second.
    fn stay(&mut self, p: PlayerId, pos: (i16, i16), secs: u64) {
        for _ in 0..secs * 2 {
            self.at(p, pos);
            self.tick(45);
        }
    }

    fn arena_of(&self, p: PlayerId) -> ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("in an arena")
    }

    fn running(&self, p: PlayerId) -> usize {
        quest::status(&self.zone, self.arena_of(p))
            .expect("the cove runs quests")
            .running
    }

    /// The living NPCs of `id` in `p`'s arena: `(number, x, y)`.
    fn npcs(&self, p: PlayerId, id: &str) -> Vec<(usize, i64, i64)> {
        let a = self.arena_of(p);
        npc::with(&self.zone, |n| {
            n.arenas.get(&a).map(|st| {
                st.world
                    .run(|eng| eng.summary())
                    .expect("the world is free")
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|x| x["alive"].as_bool() == Some(true) && x["id"] == id)
                    .filter_map(|x| {
                        Some((
                            x["npc"].as_u64()? as usize,
                            x["x"].as_i64().unwrap_or(0),
                            x["y"].as_i64().unwrap_or(0),
                        ))
                    })
                    .collect()
            })
        })
        .flatten()
        .unwrap_or_default()
    }

    /// NPC `n` dies by player `p`'s hand.
    fn sink(&mut self, p: PlayerId, n: usize) {
        let a = self.arena_of(p);
        npc::with(&self.zone, |w| {
            let world = &mut w.arenas.get_mut(&a).expect("a world").world;
            world.run(|eng| eng.hit(n, i64::from(p.0), None, "bullet", 100_000))
        })
        .expect("loaded");
        self.tick(5);
    }

    /// The body of NPC `name` in `p`'s arena.
    fn body(&self, p: PlayerId, name: &str) -> PlayerId {
        let a = self.arena_of(p);
        self.zone
            .players
            .iter()
            .find(|x| x.kind == ClientKind::Fake && x.name == name && x.arena == Some(a))
            .map(|x| x.id)
            .expect("the NPC's body")
    }

    /// `p` says `said` to NPC `name` in a private message, and takes a
    /// second over it, as a person typing does.
    fn talk(&mut self, p: PlayerId, name: &str, said: &str) {
        let to = self.body(p, name);
        self.send_packet(
            p,
            &c2s::C2SChat(ChatBody {
                kind: chat_type::PRIVATE,
                sound: 0,
                pid: to.0 as i16,
                text: said.as_bytes().to_vec(),
            }),
        );
        self.tick(100);
    }

    /// `p` hails the Keeper and returns the lines the Keeper sends.
    fn hail(&mut self, p: PlayerId) -> Vec<String> {
        self.drain(p);
        self.talk(p, "Keeper", "hi");
        let said = self.privates(p);
        self.talk(p, "Keeper", "bye");
        said
    }

    /// `p` takes the Keeper's job `n` (from 1): the option on the first
    /// node, then the job's first option.
    fn take_job(&mut self, p: PlayerId, n: usize) {
        self.talk(p, "Keeper", "hi");
        self.talk(p, "Keeper", &n.to_string());
        self.talk(p, "Keeper", "1");
    }

    /// `pid` is dealt a start of `quest` from outside the dialogue.
    fn start(&mut self, p: PlayerId, quest: &str) {
        let a = self.arena_of(p);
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

    fn drain(&mut self, p: PlayerId) -> Vec<Vec<u8>> {
        self.inbox.remove(&p).unwrap_or_default()
    }

    fn texts(&mut self, p: PlayerId, private: bool) -> Vec<String> {
        self.drain(p)
            .into_iter()
            .filter(|d| d.first() == Some(&s2c::kind::CHAT))
            .filter_map(|d| S2CChat::decode(&d).ok().map(|c| c.0))
            .filter(|c| (c.kind == chat_type::PRIVATE) == private)
            .map(|c| String::from_utf8_lossy(&c.text).into_owned())
            .collect()
    }

    fn chats(&mut self, p: PlayerId) -> Vec<String> {
        self.texts(p, false)
    }

    fn privates(&mut self, p: PlayerId) -> Vec<String> {
        self.texts(p, true)
    }

    /// The packets of kind `kind` sent to `p` since last read (the rest are
    /// read and dropped).
    fn packets(&mut self, p: PlayerId, kind: u8) -> Vec<Vec<u8>> {
        self.drain(p)
            .into_iter()
            .filter(|d| d.first() == Some(&kind))
            .collect()
    }
}

/// Where players spawn, by the shipped arena.conf: the jetty.
fn spawn_px() -> (i16, i16) {
    px((402, 512))
}

fn has(lines: &[String], line: &str) -> bool {
    lines.iter().any(|l| l == line)
}

/// A checker report's problems, errors and warnings alike, one line each.
fn problems(report: &oss_npc::Report) -> Vec<String> {
    report
        .problems
        .iter()
        .map(|p| {
            format!(
                "{} {} {:?} {:?}: {}",
                p.severity.as_str(),
                p.code,
                p.file,
                p.field,
                p.message
            )
        })
        .collect()
}

/// After `done` quests of the line, the Keeper offers the next one and
/// keeps the rest locked, and the engine refuses each locked one.
fn check_offer(h: &mut H, p: PlayerId, done: usize) {
    let said = h.hail(p);
    for (i, (_, _, option)) in LINE.iter().enumerate() {
        let open = format!("{}. {option}", i + 1);
        let locked = format!("{open} (locked)");
        if i <= done {
            assert!(has(&said, &open), "after {done}: {open:?} in {said:?}");
        } else {
            assert!(has(&said, &locked), "after {done}: {locked:?} in {said:?}");
        }
    }
    for (id, name, _) in LINE.iter().skip(done + 1) {
        h.drain(p);
        h.start(p, id);
        let said = h.chats(p);
        assert!(
            has(
                &said,
                &format!("{name}: not started: you don't meet its requirements.")
            ),
            "after {done}, {id} refused: {said:?}"
        );
    }
    assert_eq!(h.running(p), 0, "after {done}: nothing runs");
}

/// `p` flies back to the Keeper and hails them, ending quest `n` (from 1).
fn report(h: &mut H, p: PlayerId, n: usize) {
    let (_, name, _) = LINE[n - 1];
    h.at(p, spawn_px());
    h.drain(p);
    h.talk(p, "Keeper", "hi");
    h.talk(p, "Keeper", "bye");
    let said = h.chats(p);
    assert!(has(&said, &format!("{name}: complete.")), "{said:?}");
}

/// `p`, carrying the ball in the lamp house, fires it into the lamp: the
/// packets a client sends, the shot and then the goal as the ball reaches
/// the lamp's goal tiles.
fn fire_into_lamp(h: &mut H, p: PlayerId) {
    let (x, y) = px(centre("lamp_room"));
    let time = h.t as u32;
    h.send_packet(
        p,
        &c2s::ShootBall {
            ball_id: 0,
            x,
            y,
            x_speed: 400,
            y_speed: -200,
            pid: p.0 as i16,
            time,
        },
    );
    h.tick(20);
    let (gx, gy) = quest_line_map::LAMP[0];
    h.send_packet(
        p,
        &c2s::Goal {
            ball_id: 0,
            x: gx as i16,
            y: gy as i16,
        },
    );
    h.tick(10);
}

// ---- the pack and the map

#[test]
fn the_pack_passes_its_own_check_on_its_map_with_no_problem_at_all() {
    let report = check_report(
        &parse_pack(pack_files()),
        &CheckContext {
            regions: Some(quest_line_map::region_names()),
            ..CheckContext::default()
        },
    );
    let problems = problems(&report);
    assert!(report.valid, "errors: {problems:?}");
    assert!(problems.is_empty(), "the pack as it ships: {problems:?}");
    assert_eq!(report.npcs.len(), 3, "the Keeper, the wrecker, the captain");
    assert_eq!(report.quests.len(), LINE.len(), "the six quests");
}

#[test]
fn the_generator_is_deterministic_and_its_map_carries_every_place() {
    let bytes = quest_line_map::level().to_bytes();
    assert_eq!(
        bytes,
        quest_line_map::level().to_bytes(),
        "same bytes twice"
    );
    let level = oss_formats::Level::parse(&bytes).expect("the map parses back");
    let regions = oss_npc::engine::map_regions(&level).expect("usable regions");
    let names: BTreeSet<String> = regions.keys().cloned().collect();
    assert_eq!(names, quest_line_map::region_names());
    assert_eq!(
        names,
        SQUARES.iter().map(|(n, _)| (*n).to_owned()).collect(),
        "every region has its grid square in the texts"
    );
    // the lamp is goal tiles inside the lamp room, where a fired ball scores
    for &(x, y) in &quest_line_map::LAMP {
        assert!(inside("lamp_room", (u32::from(x), u32::from(y))));
        assert!(
            level
                .tiles
                .iter()
                .any(|t| (t.x, t.y, t.tile) == (x, y, 172)),
            "a goal tile at ({x}, {y})"
        );
    }
}

/// Every place a quest or NPC names is a region of the map or a place of
/// `places.toml`, and none of them is in a wall: region centres, points and
/// path corners are open tiles, and so is every tile along the captain's
/// run, with a tile to spare on each side. The things that start in the
/// arena (the spawn, the Keeper, the ball, the flags) are open and in the
/// places the texts say.
#[test]
fn every_named_place_is_labelled_and_open() {
    let walls = quest_line_map::walls();
    let open = |tx: u32, ty: u32| {
        !walls.contains(&(
            u16::try_from(tx).expect("tile"),
            u16::try_from(ty).expect("tile"),
        ))
    };
    let places: toml::Table = pack_files()
        .into_iter()
        .find(|(p, _)| p == "server/places.toml")
        .map(|(_, t)| toml::from_str(&t).expect("places.toml"))
        .expect("places.toml ships");
    let tile = |v: &toml::Value| -> (u32, u32) {
        let a = v.as_array().expect("[x, y]");
        let n = |i: usize| u32::try_from(a[i].as_integer().expect("int")).expect("px") / 16;
        (n(0), n(1))
    };
    for name in quest_line_map::region_names() {
        let (x, y) = centre(&name);
        assert!(open(x, y), "{name}'s centre ({x}, {y}) is in a wall");
    }
    let mut known: BTreeSet<String> = quest_line_map::region_names();
    for (name, v) in places["point"].as_table().expect("points") {
        let (x, y) = tile(v);
        assert!(open(x, y), "point {name} ({x}, {y}) is in a wall");
        known.insert(name.clone());
    }
    for (name, v) in places["path"].as_table().expect("paths") {
        let pts: Vec<(u32, u32)> = v.as_array().expect("points").iter().map(tile).collect();
        for &(x, y) in &pts {
            assert!(open(x, y), "path {name} corner ({x}, {y}) is in a wall");
        }
        known.insert(name.clone());
        if name != "captains_run" {
            continue;
        }
        for w in pts.windows(2) {
            let ((x0, y0), (x1, y1)) = (w[0], w[1]);
            let steps = x0.abs_diff(x1).max(y0.abs_diff(y1)).max(1);
            for s in 0..=steps {
                let lerp = |a: u32, b: u32| {
                    let (a, b) = (i64::from(a), i64::from(b));
                    u32::try_from(a + (b - a) * i64::from(s) / i64::from(steps)).expect("tile")
                };
                let (x, y) = (lerp(x0, x1), lerp(y0, y1));
                for (cx, cy) in [(x, y), (x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)] {
                    assert!(
                        open(cx, cy),
                        "the captain's run passes a wall at ({cx}, {cy})"
                    );
                }
            }
        }
    }
    // the place names the quests and NPCs use: `region`, `at` and `path`
    // anywhere, a trigger's `to`, and the `id` of a bricks action
    let mut named = 0;
    for (path, text) in pack_files() {
        if path == "server/places.toml" {
            continue;
        }
        let doc = toml::Value::Table(toml::from_str(&text).expect("toml"));
        let mut stack = vec![doc];
        while let Some(v) = stack.pop() {
            match v {
                toml::Value::Table(t) => {
                    let bricks = t
                        .get("do")
                        .and_then(|d| d.as_str())
                        .is_some_and(|d| d.ends_with("bricks"));
                    let trigger = t.contains_key("on") && !t.contains_key("from");
                    for (k, v) in &t {
                        let Some(s) = v.as_str() else { continue };
                        let place = match k.as_str() {
                            "region" | "at" | "path" => true,
                            "to" => trigger,
                            "id" => bricks,
                            _ => false,
                        };
                        if place && !s.starts_with('@') {
                            named += 1;
                            assert!(known.contains(s), "{path}: {k} = {s:?} names no place");
                        }
                    }
                    stack.extend(t.into_iter().map(|(_, v)| v));
                }
                toml::Value::Array(a) => stack.extend(a),
                _ => {}
            }
        }
    }
    assert!(named >= 12, "the pack names its places ({named} found)");
    // where things start: the spawn, the Keeper, the ball and the flags
    let conf = shipped_arena_conf();
    let get = |section: &str, key: &str| -> u32 {
        let mut in_section = false;
        for line in conf.lines() {
            let l = line.trim();
            if l.starts_with('[') {
                in_section = l
                    .trim_matches(['[', ']', ' '])
                    .eq_ignore_ascii_case(section);
            } else if in_section
                && let Some((k, v)) = l.split_once('=')
                && k.trim() == key
            {
                return v.trim().parse().expect("a number");
            }
        }
        panic!("arena.conf has no {section}:{key}")
    };
    for team in 0..4 {
        let spawn = (
            get("Spawn", &format!("Team{team}-X")),
            get("Spawn", &format!("Team{team}-Y")),
        );
        assert!(open(spawn.0, spawn.1) && inside("dock", spawn), "spawn");
        assert_eq!(px(spawn), spawn_px(), "team {team} spawns on the jetty");
    }
    let ball = (get("Soccer", "SpawnX"), get("Soccer", "SpawnY"));
    assert!(open(ball.0, ball.1) && inside("storehouse", ball), "ball");
    let flag = (get("Flag", "SpawnX"), get("Flag", "SpawnY"));
    assert!(open(flag.0, flag.1) && inside("galley", flag), "flags");
    let keeper = conf
        .lines()
        .find_map(|l| l.trim().strip_prefix("Spawn1 = keeper "))
        .expect("the Keeper's spawn line");
    let k: Vec<u32> = keeper.split(' ').map(|n| n.parse().expect("px")).collect();
    let k = (k[0] / 16, k[1] / 16);
    assert!(open(k.0, k.1) && inside("dock", k), "the Keeper");
}

/// The grid square in every text is the right one for the place it names.
#[test]
fn the_texts_give_each_place_its_grid_square() {
    for (name, sq) in SQUARES {
        let (x, y) = centre(name);
        assert_eq!(square(x, y), sq, "{name}");
    }
    let squares: BTreeSet<&str> = SQUARES.iter().map(|(_, s)| *s).collect();
    let mut seen = BTreeSet::new();
    for (path, text) in pack_files() {
        for (i, _) in text.match_indices('(') {
            let inner: String = text[i + 1..].chars().take_while(|c| *c != ')').collect();
            let looks_like_square = (2..=3).contains(&inner.len())
                && inner.starts_with(|c: char| c.is_ascii_uppercase())
                && inner[1..].chars().all(|c| c.is_ascii_digit());
            if looks_like_square {
                assert!(squares.contains(inner.as_str()), "{path}: ({inner})");
                seen.insert(inner);
            }
        }
    }
    assert_eq!(seen.len(), squares.len(), "every place is pointed to");
}

#[test]
fn the_readme_install_steps_are_the_ones_this_test_runs() {
    let readme = readme();
    let block: Vec<&str> = readme
        .split("```sh\n")
        .nth(1)
        .and_then(|rest| rest.split("```").next())
        .expect("the README's install block")
        .lines()
        .collect();
    assert_eq!(block, INSTALL, "the README's install block");
    assert!(
        INSTALL[5].contains(&ADDED_MODULES.replace('\n', "\\n")),
        "the printf adds the modules the test adds"
    );
}

// ---- playing it

#[test]
fn the_installed_zone_runs_the_pack_with_a_ball_flags_and_the_keeper() {
    let mut h = H::new();
    let p = h.join("cove-hand");
    let a = h.arena_of(p);
    assert_eq!(h.npcs(p, "keeper").len(), 1, "the Keeper on the jetty");
    // the flag game places its flags on its first round, within 5 s
    h.stay(p, spawn_px(), 6);
    let b = balls::balls(&h.zone, a);
    assert_eq!(b.len(), 1, "one ball: the oil drum");
    let tile = (b[0].x as u32 / 16, b[0].y as u32 / 16);
    assert!(
        inside("storehouse", tile),
        "the ball is in the storehouse: {tile:?}"
    );
    let flags: Vec<_> = (0..flagcore::flag_count(&h.zone, a))
        .filter_map(|f| flagcore::get_flag(&h.zone, a, f))
        .collect();
    assert_eq!(flags.len(), 2, "two flags");
    for f in &flags {
        assert_eq!(f.state, FlagState::OnMap);
        let tile = (f.x as u32, f.y as u32);
        assert!(inside("galley", tile), "a flag in the galley: {tile:?}");
    }
    // the Keeper's bark tells a new player how to talk
    let said = h.chats(p);
    assert!(
        said.iter()
            .any(|l| l.starts_with("Keeper: ") && l.contains("?talk")),
        "the bark: {said:?}"
    );
}

#[test]
fn at_the_start_only_the_first_job_is_offered() {
    let mut h = H::new();
    let p = h.join("cove-hand");
    let said = h.hail(p);
    assert!(
        has(&said, npc::dialogue::CLASSIC_HINT),
        "how to answer: {said:?}"
    );
    check_offer(&mut h, p, 0);
    // a locked option, picked, does nothing
    h.talk(p, "Keeper", "hi");
    h.drain(p);
    h.talk(p, "Keeper", "6");
    h.talk(p, "Keeper", "bye");
    assert!(h.chats(p).is_empty(), "nothing happens");
    assert_eq!(h.running(p), 0);
}

#[test]
fn the_line_plays_through_in_order_through_the_keeper() {
    let mut h = H::new();
    let p = h.join("lamp-wright");
    let a = h.arena_of(p);
    let lamp = px(centre("lamp_room"));

    // 1. the dark lamp: fly there, come back
    h.drain(p);
    h.take_job(p, 1);
    let said = h.chats(p);
    assert!(has(&said, "The Dark Lamp: started."), "{said:?}");
    h.at(p, lamp);
    h.tick(10);
    let said = h.chats(p);
    assert!(
        has(&said, "The Dark Lamp: Lamp house reached: done."),
        "{said:?}"
    );
    report(&mut h, p, 1);
    check_offer(&mut h, p, 1);

    // 2. the oil: the arena's ball, picked up in the storehouse, carried
    // into the lamp house and fired into the lamp
    h.take_job(p, 2);
    let ball = balls::balls(&h.zone, a)[0];
    h.at(p, (ball.x, ball.y));
    h.drain(p);
    h.send_packet(
        p,
        &c2s::PickupBall {
            ball_id: 0,
            time: ball.time,
        },
    );
    h.tick(5);
    let said = h.chats(p);
    assert!(
        has(&said, "Oil for the Lamp: Oil drum aboard: done."),
        "{said:?}"
    );
    h.at(p, lamp);
    fire_into_lamp(&mut h, p);
    let said = h.chats(p);
    assert!(
        has(&said, "Oil for the Lamp: Oil in the lamp: done."),
        "{said:?}"
    );
    report(&mut h, p, 2);
    check_offer(&mut h, p, 2);

    // 3. the colour: a flag from the galley, dropped (the client's timer
    // runs out) inside the shoal's ring
    h.take_job(p, 3);
    let f = flagcore::get_flag(&h.zone, a, 0).expect("a flag");
    h.at(p, (f.x * 16 + 8, f.y * 16 + 8));
    h.drain(p);
    h.send_packet(p, &c2s::PickupFlag { flag_id: 0 });
    h.tick(5);
    let said = h.chats(p);
    assert!(
        has(&said, "The Cove's Colour: Colour taken: done."),
        "{said:?}"
    );
    h.at(p, px(centre("channel_shoal")));
    h.send_packet(p, &c2s::DropFlags {});
    h.tick(10);
    let said = h.chats(p);
    assert!(
        has(&said, "The Cove's Colour: Shoal marked: done."),
        "{said:?}"
    );
    report(&mut h, p, 3);
    check_offer(&mut h, p, 3);

    // 4. the wreckers: three of the quest's own, sunk
    h.take_job(p, 4);
    let w = h.npcs(p, "wrecker");
    assert_eq!(w.len(), 3, "three wreckers at gull rock");
    for &(n, x, y) in &w {
        let tile = ((x / 16) as u32, (y / 16) as u32);
        assert!(inside("gull_rock", tile), "{tile:?}");
        h.sink(p, n);
    }
    h.tick(5);
    let said = h.chats(p);
    assert_eq!(
        said.iter()
            .filter(|l| *l == "Wreckers at Gull Rock: Wrecker sunk: done.")
            .count(),
        3,
        "{said:?}"
    );
    report(&mut h, p, 4);
    check_offer(&mut h, p, 4);

    // 5. hold the lamp: the east door bricked, raiders at the west door
    h.take_job(p, 5);
    h.at(p, lamp);
    h.tick(5);
    assert!(
        !h.packets(p, s2c::kind::BRICK).is_empty(),
        "the east door is bricked up"
    );
    assert_eq!(h.npcs(p, "wrecker").len(), 2, "two raiders at first");
    h.stay(p, lamp, 9);
    assert_eq!(h.npcs(p, "wrecker").len(), 4, "two more after 8 s");
    h.stay(p, lamp, 12);
    let said = h.chats(p);
    assert!(
        has(&said, "Hold the Lamp: Lamp house held: done."),
        "{said:?}"
    );
    assert!(h.npcs(p, "wrecker").is_empty(), "the raiders fall back");
    report(&mut h, p, 5);
    check_offer(&mut h, p, 5);

    // 6. the captain: sunk before he reaches the bar
    h.take_job(p, 6);
    let cap = h.npcs(p, "captain");
    assert_eq!(cap.len(), 1, "the captain at gull rock");
    h.sink(p, cap[0].0);
    let said = h.chats(p);
    assert!(
        has(&said, "The Captain's Run: Captain sunk: done."),
        "{said:?}"
    );
    h.at(p, spawn_px());
    h.drain(p);
    h.talk(p, "Keeper", "hi");
    h.talk(p, "Keeper", "bye");
    let said = h.chats(p);
    assert!(has(&said, "The Captain's Run: complete."), "{said:?}");
    assert!(
        has(
            &said,
            "Keeper: The wreckers are gone and the lamp burns. Harrow Cove is safe. Thank you."
        ),
        "the line's end: {said:?}"
    );

    let done = quest::states(&h.zone, p);
    for (id, name, _) in &LINE {
        assert_eq!(
            done.get(*id).map(String::as_str),
            Some("done"),
            "{name}: {done:?}"
        );
    }
}

/// Left alone, the captain waits by his boat, then runs the path to the bar
/// and the quest fails; he is gone, and the quest can be taken again.
#[test]
fn the_captain_runs_for_the_bar_and_escapes_if_left_alone() {
    let mut h = H::new();
    let p = h.join("slow-boat");
    play_to(&mut h, p, 5);
    h.take_job(p, 6);
    let start = h.npcs(p, "captain")[0];
    h.stay(p, spawn_px(), 5);
    let now = h.npcs(p, "captain")[0];
    assert_eq!((now.1, now.2), (start.1, start.2), "he waits by his boat");
    h.drain(p);
    let mut moved = false;
    for _ in 0..60 {
        h.stay(p, spawn_px(), 1);
        if let Some(c) = h.npcs(p, "captain").first() {
            moved |= (c.1, c.2) != (start.1, start.2);
        }
        if h.running(p) == 0 {
            break;
        }
    }
    assert!(moved, "the captain ran");
    let said = h.chats(p);
    assert!(
        has(
            &said,
            "The Captain's Run: failed. The captain reached the bar and got away. Hail the Keeper to try again."
        ),
        "{said:?}"
    );
    assert!(h.npcs(p, "captain").is_empty(), "he is gone");
    h.drain(p);
    h.take_job(p, 6);
    let said = h.chats(p);
    assert!(has(&said, "The Captain's Run: started."), "{said:?}");
}

/// The wreckers shoot at a player who comes near, and a player who goes
/// down fails the quest and takes them away.
#[test]
fn the_wreckers_fight_back_and_a_death_fails_the_quest_cleanly() {
    let mut h = H::new();
    let p = h.join("gull-hunter");
    play_to(&mut h, p, 3);
    h.take_job(p, 4);
    let near = px((508, 462));
    h.drain(p);
    h.stay(p, near, 4);
    let shots = h.packets(p, s2c::kind::WEAPON);
    assert!(!shots.is_empty(), "the wreckers shoot");
    let killer = h.body(p, "Wrecker");
    h.send_packet(
        p,
        &c2s::Death {
            killer: killer.0 as i16,
            bounty: 0,
        },
    );
    h.tick(10);
    let said = h.chats(p);
    assert!(
        has(
            &said,
            "Wreckers at Gull Rock: failed. The wreckers got you. Hail the Keeper to try again."
        ),
        "{said:?}"
    );
    assert!(
        h.npcs(p, "wrecker").is_empty(),
        "the wreckers are taken away"
    );
}

/// The fights count a foe sunk by anyone: a second player who takes the
/// kills (and so does all the damage) still ends the holder's goals, where
/// a `kill` goal would credit only the top damager and leave them stuck.
#[test]
fn another_players_kill_still_counts_for_the_quest() {
    let mut h = H::new();
    let p = h.join("cove-hand");
    let q = h.join("passer-by");
    assert_eq!(h.arena_of(p), h.arena_of(q), "both in the cove");
    play_to(&mut h, p, 3);
    h.take_job(p, 4);
    h.drain(p);
    for (n, _, _) in h.npcs(p, "wrecker") {
        h.sink(q, n);
    }
    h.tick(5);
    let said = h.chats(p);
    assert_eq!(
        said.iter()
            .filter(|l| *l == "Wreckers at Gull Rock: Wrecker sunk: done.")
            .count(),
        3,
        "{said:?}"
    );
    report(&mut h, p, 4);
    play_to_from(&mut h, p, 5, 5);
    h.take_job(p, 6);
    h.drain(p);
    let cap = h.npcs(p, "captain");
    assert_eq!(cap.len(), 1, "the captain at gull rock");
    h.sink(q, cap[0].0);
    let said = h.chats(p);
    assert!(
        has(&said, "The Captain's Run: Captain sunk: done."),
        "{said:?}"
    );
}

/// Plays the first `n` quests of the line the shortest way, for the tests
/// of a later quest.
fn play_to(h: &mut H, p: PlayerId, n: usize) {
    play_to_from(h, p, 1, n);
}

/// Plays quests `from` to `n` of the line the shortest way, the ones
/// before them done.
fn play_to_from(h: &mut H, p: PlayerId, from: usize, n: usize) {
    let a = h.arena_of(p);
    let lamp = px(centre("lamp_room"));
    for q in from..=n {
        h.take_job(p, q);
        match q {
            1 => h.at(p, lamp),
            2 => {
                let ball = balls::balls(&h.zone, a)[0];
                h.at(p, (ball.x, ball.y));
                h.send_packet(
                    p,
                    &c2s::PickupBall {
                        ball_id: 0,
                        time: ball.time,
                    },
                );
                h.tick(5);
                h.at(p, lamp);
                fire_into_lamp(h, p);
            }
            3 => {
                let f = (0..flagcore::flag_count(&h.zone, a))
                    .find(|&f| {
                        flagcore::get_flag(&h.zone, a, f)
                            .is_some_and(|f| f.state == FlagState::OnMap)
                    })
                    .expect("a flag on the map");
                let fi = flagcore::get_flag(&h.zone, a, f).expect("flag");
                h.at(p, (fi.x * 16 + 8, fi.y * 16 + 8));
                h.send_packet(p, &c2s::PickupFlag { flag_id: f as i16 });
                h.tick(5);
                h.at(p, px(centre("channel_shoal")));
                h.send_packet(p, &c2s::DropFlags {});
            }
            4 => {
                for (n, _, _) in h.npcs(p, "wrecker") {
                    h.sink(p, n);
                }
            }
            5 => {
                h.at(p, lamp);
                h.stay(p, lamp, 22);
            }
            _ => unreachable!(),
        }
        h.tick(10);
        report(h, p, q);
    }
}
