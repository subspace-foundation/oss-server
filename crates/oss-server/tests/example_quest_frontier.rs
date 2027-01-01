//! The `quest-frontier` example pack (`examples/npc/quest-frontier`), end to
//! end.
//!
//! The zone here is installed the way the pack's README says, step by step:
//! the bundled zone as `--init-zone` writes it, the README's lines added to
//! `conf/modules.conf`, the pack copied into `packs/`, the shipped
//! `arena.conf` and the generated map in `arenas/frontier/`. Nothing else is
//! set, so a README step the arena needs and the README lacks fails here.
//!
//! On that zone a classic client (no HUD pack: the line is read in private
//! messages) logs in with the zone password the zone made, as a player
//! would, and plays the whole line through the Foreman's dialogue. The NPCs
//! are the ones the quests spawn, and the hits of "Hold the Depot" are the
//! damage reports a client sends.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use oss_npc::check::{CheckContext, check_report, parse_pack};
use oss_npc::quest::Trigger;
use oss_proto::Packet;
use oss_proto::c2s::{self, C2SDamage, GoArena, Login};
use oss_proto::common::{DamageData, chat_type};
use oss_proto::position::C2SPosition;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::modules::core as core_mod;
use oss_server::modules::npc::quest;
use oss_server::modules::{chat, mapdata, npc};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

#[path = "../examples/make_quest_frontier_map.rs"]
mod quest_frontier_map;

const PACK: &str = "quest-frontier.npcs";
const ARENA: &str = "frontier";

/// The README's install steps, line for line. The test below does each of
/// them to its zone, and checks that the README still says exactly this.
const INSTALL: &[&str] = &[
    "cargo run --release -p oss-server -- --init-zone myzone",
    "mkdir -p myzone/packs/quest-frontier.npcs myzone/arenas/frontier",
    "cp -R examples/npc/quest-frontier/server myzone/packs/quest-frontier.npcs/",
    "cp examples/npc/quest-frontier/arena.conf myzone/arenas/frontier/arena.conf",
    "cargo run -p oss-server --example make_quest_frontier_map -- myzone/arenas/frontier/frontier.lvl",
    "printf 'npc\\nrpg\\nwatchdamage\\n' >> myzone/conf/modules.conf",
    "cargo run --release -p oss-server -- --zone myzone",
];

/// The modules the README's `printf` adds to `conf/modules.conf`.
const ADDED_MODULES: &str = "npc\nrpg\nwatchdamage\n";

/// The line, in order: `(id, name, the Foreman's option for it)`.
const LINE: [(&str, &str, &str); 6] = [
    ("report", "Report for Duty", "Report for duty"),
    ("beacons", "Light the Beacons", "Light the beacons"),
    ("clear", "Clear the Road", "Clear the road"),
    ("hold", "Hold the Depot", "Hold the depot"),
    ("supply", "The Supply Run", "The supply run"),
    ("open", "Open the Frontier", "Open the Frontier"),
];

/// Each named place and the grid square (as the radar shows it) the texts
/// give for it.
const SQUARES: [(&str, &str); 6] = [
    ("colony", "I11"),
    ("beacon_1", "J11"),
    ("beacon_2", "K11"),
    ("beacon_3", "K11"),
    ("frontier", "L11"),
    ("depot", "K9"),
];

fn example_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/npc/quest-frontier")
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
    let quest_frontier_map::Area(_, x, y) = quest_frontier_map::area(name);
    (
        u32::from(x.start() + x.end()) / 2,
        u32::from(y.start() + y.end()) / 2,
    )
}

/// Whether tile `(x, y)` is in the region `name`.
fn inside(name: &str, (x, y): (u32, u32)) -> bool {
    let quest_frontier_map::Area(_, xs, ys) = quest_frontier_map::area(name);
    u16::try_from(x).is_ok_and(|x| xs.contains(&x))
        && u16::try_from(y).is_ok_and(|y| ys.contains(&y))
}

/// Where a guard holds the depot untouched: its north-west corner, behind
/// the walls from the raiders at its south door. The server estimates the
/// raiders' hits (oss-server#432), so a guard standing in the door's line of
/// fire is hit whether or not their client reports it.
fn depot_cover() -> (i16, i16) {
    let quest_frontier_map::Area(_, xs, ys) = quest_frontier_map::area("depot");
    px((u32::from(*xs.start()) + 1, u32::from(*ys.start()) + 1))
}

/// The middle of tile `(tx, ty)`, in pixels.
fn px((tx, ty): (u32, u32)) -> (i16, i16) {
    (
        i16::try_from(tx * 16 + 8).expect("px"),
        i16::try_from(ty * 16 + 8).expect("px"),
    )
}

/// The tile under pixel `(x, y)`.
fn tile_of(x: i64, y: i64) -> (u32, u32) {
    (
        u32::try_from(x / 16).expect("tile"),
        u32::try_from(y / 16).expect("tile"),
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
    let dir = std::env::temp_dir().join(format!(
        "oss-quest-frontier-{}-{nanos}-{n}",
        std::process::id()
    ));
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
    std::fs::write(
        arena.join("frontier.lvl"),
        quest_frontier_map::level().to_bytes(),
    )
    .expect("map");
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

    /// Logs in and enters the Frontier road in a warbird, where the arena
    /// spawns players: in the Colony's yard, beside the Foreman.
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
        assert!(npc::has_world(&self.zone, a), "the arena has a world");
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
            .expect("the arena runs quests")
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

    /// `p` hails the Foreman and returns the lines the Foreman sends.
    fn hail(&mut self, p: PlayerId) -> Vec<String> {
        self.drain(p);
        self.talk(p, "Foreman", "hi");
        let said = self.privates(p);
        self.talk(p, "Foreman", "bye");
        said
    }

    /// `p` takes the Foreman's job `n` (from 1): the option on the first
    /// node, then the job's first option.
    fn take_job(&mut self, p: PlayerId, n: usize) {
        self.talk(p, "Foreman", "hi");
        self.talk(p, "Foreman", &n.to_string());
        self.talk(p, "Foreman", "1");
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

    /// `p`'s client reports a hit: the damage packet a client sends while
    /// the zone watches its damage.
    fn hit(&mut self, p: PlayerId, by: PlayerId) {
        let time = self.t as u32;
        self.send_packet(
            p,
            &C2SDamage {
                time,
                entries: vec![DamageData {
                    attacker: by.0 as i16,
                    energy: 1000,
                    damage: 200,
                    ..Default::default()
                }],
            },
        );
        self.tick(5);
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

/// Where players spawn, by the shipped arena.conf: the Colony's yard.
fn spawn_px() -> (i16, i16) {
    px((434, 512))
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

/// After `done` quests of the line, the Foreman offers the next one and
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

/// `p` flies back to the Foreman and hails them, ending quest `n` (from 1).
fn report(h: &mut H, p: PlayerId, n: usize) {
    let (_, name, _) = LINE[n - 1];
    h.at(p, spawn_px());
    h.drain(p);
    h.talk(p, "Foreman", "hi");
    h.talk(p, "Foreman", "bye");
    let said = h.chats(p);
    assert!(has(&said, &format!("{name}: complete.")), "{said:?}");
}

/// `p` waits at the yard until a line in `lines` is said, for up to `secs`
/// seconds, and returns everything said meanwhile.
fn wait_for(h: &mut H, p: PlayerId, line: &str, secs: u64) -> Vec<String> {
    let mut said = Vec::new();
    for _ in 0..secs {
        h.stay(p, spawn_px(), 1);
        said.extend(h.chats(p));
        if has(&said, line) {
            break;
        }
    }
    said
}

// ---- the pack and the map

#[test]
fn the_pack_passes_its_own_check_on_its_map_with_no_problem_at_all() {
    let report = check_report(
        &parse_pack(pack_files()),
        &CheckContext {
            regions: Some(quest_frontier_map::region_names()),
            ..CheckContext::default()
        },
    );
    let problems = problems(&report);
    assert!(report.valid, "errors: {problems:?}");
    assert!(problems.is_empty(), "the pack as it ships: {problems:?}");
    assert_eq!(
        report.npcs.len(),
        4,
        "the Foreman, the hauler, the raider, the chief"
    );
    assert_eq!(report.quests.len(), LINE.len(), "the six quests");
}

#[test]
fn the_generator_is_deterministic_and_its_map_carries_every_place() {
    let bytes = quest_frontier_map::level().to_bytes();
    assert_eq!(
        bytes,
        quest_frontier_map::level().to_bytes(),
        "same bytes twice"
    );
    let level = oss_formats::Level::parse(&bytes).expect("the map parses back");
    let regions = oss_npc::engine::map_regions(&level).expect("usable regions");
    let names: BTreeSet<String> = regions.keys().cloned().collect();
    assert_eq!(names, quest_frontier_map::region_names());
    assert_eq!(
        names,
        SQUARES.iter().map(|(n, _)| (*n).to_owned()).collect(),
        "every region has its grid square in the texts"
    );
    // the gate wall splits the field: its only gap is the road's
    let walls = quest_frontier_map::walls();
    let gate: Vec<u16> = (441..=563)
        .filter(|&y| !walls.contains(&(quest_frontier_map::GATE_X, y)))
        .collect();
    let gap: Vec<u16> = quest_frontier_map::GATE_GAP.collect();
    assert_eq!(gate, gap, "the gate wall's only gap is the road");
}

/// Every place a quest or NPC names is a region of the map or a place of
/// `places.toml`, and none of them is in a wall: region centres, points and
/// path corners are open tiles, and so is every tile along the hauler's
/// road, with a tile to spare on each side. The bricked gate fills the gate
/// wall's gap. The spawn and the Foreman are open and in the Colony's yard.
#[test]
fn every_named_place_is_labelled_and_open() {
    let walls = quest_frontier_map::walls();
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
    for name in quest_frontier_map::region_names() {
        let (x, y) = centre(&name);
        assert!(open(x, y), "{name}'s centre ({x}, {y}) is in a wall");
    }
    let mut known: BTreeSet<String> = quest_frontier_map::region_names();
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
        if name == "gate" {
            let gap: Vec<u32> = quest_frontier_map::GATE_GAP.map(u32::from).collect();
            let x = u32::from(quest_frontier_map::GATE_X);
            assert_eq!(pts, vec![(x, gap[0]), (x, gap[gap.len() - 1])], "gate");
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
                    assert!(open(cx, cy), "path {name} passes a wall at ({cx}, {cy})");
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
    assert!(named >= 15, "the pack names its places ({named} found)");
    // where things start: the spawn and the Foreman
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
        assert!(open(spawn.0, spawn.1) && inside("colony", spawn), "spawn");
        assert_eq!(px(spawn), spawn_px(), "team {team} spawns in the yard");
    }
    let foreman = conf
        .lines()
        .find_map(|l| l.trim().strip_prefix("Spawn1 = foreman "))
        .expect("the Foreman's spawn line");
    let f: Vec<u32> = foreman.split(' ').map(|n| n.parse().expect("px")).collect();
    let f = (f[0] / 16, f[1] / 16);
    assert!(open(f.0, f.1) && inside("colony", f), "the Foreman");
    assert!(
        !conf.lines().any(|l| l.trim().starts_with("Spawn2")),
        "only the Foreman is the arena's: the quests spawn the rest"
    );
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
fn the_installed_zone_runs_the_pack_with_the_foreman_alone() {
    let mut h = H::new();
    let p = h.join("new-runner");
    assert_eq!(h.npcs(p, "foreman").len(), 1, "the Foreman in the yard");
    for id in ["hauler", "raider", "chief"] {
        assert!(h.npcs(p, id).is_empty(), "no {id} before a quest wants one");
    }
    // the Foreman's bark tells a new player how to talk
    h.stay(p, spawn_px(), 1);
    let said = h.chats(p);
    assert!(
        said.iter()
            .any(|l| l.starts_with("Foreman: ") && l.contains("?talk")),
        "the bark: {said:?}"
    );
}

#[test]
fn at_the_start_only_the_first_job_is_offered() {
    let mut h = H::new();
    let p = h.join("new-runner");
    let said = h.hail(p);
    assert!(
        has(&said, npc::dialogue::CLASSIC_HINT),
        "how to answer: {said:?}"
    );
    check_offer(&mut h, p, 0);
    // a locked option, picked, does nothing
    h.talk(p, "Foreman", "hi");
    h.drain(p);
    h.talk(p, "Foreman", "6");
    h.talk(p, "Foreman", "bye");
    assert!(h.chats(p).is_empty(), "nothing happens");
    assert_eq!(h.running(p), 0);
}

#[test]
fn the_line_plays_through_in_order_through_the_foreman() {
    let mut h = H::new();
    let p = h.join("road-runner");

    // 1. report for duty: fly to Beacon One, come back
    h.drain(p);
    h.take_job(p, 1);
    let said = h.chats(p);
    assert!(has(&said, "Report for Duty: started."), "{said:?}");
    h.at(p, px(centre("beacon_1")));
    h.tick(10);
    let said = h.chats(p);
    assert!(
        has(&said, "Report for Duty: At Beacon One: done."),
        "{said:?}"
    );
    report(&mut h, p, 1);
    check_offer(&mut h, p, 1);

    // 2. the beacons: the gate is bricked until Beacon Two is lit, so
    // Beacon Three counts only after it
    h.take_job(p, 2);
    h.tick(5);
    assert!(
        !h.packets(p, s2c::kind::BRICK).is_empty(),
        "the gate is bricked shut"
    );
    h.at(p, px(centre("beacon_3")));
    h.tick(10);
    let said = h.chats(p);
    assert!(
        !said.iter().any(|l| l.contains("Beacon Three lit")),
        "Beacon Three waits for Beacon Two: {said:?}"
    );
    h.at(p, px(centre("beacon_2")));
    h.tick(10);
    let said = h.chats(p);
    assert!(
        has(&said, "Light the Beacons: Beacon Two lit: done."),
        "{said:?}"
    );
    assert!(
        has(&said, "Foreman: The gate's open! On to Beacon Three."),
        "{said:?}"
    );
    h.at(p, px(centre("beacon_3")));
    h.tick(10);
    let said = h.chats(p);
    assert!(
        has(&said, "Light the Beacons: Beacon Three lit: done."),
        "{said:?}"
    );
    report(&mut h, p, 2);
    check_offer(&mut h, p, 2);

    // 3. the road: two raiders of the quest's own, between Beacon Two and
    // the gate, sunk
    h.take_job(p, 3);
    let r = h.npcs(p, "raider");
    assert_eq!(r.len(), 2, "two raiders on the road");
    for &(n, x, _) in &r {
        let (tx, _) = tile_of(x, 0);
        assert!(
            tx > centre("beacon_2").0 && tx < u32::from(quest_frontier_map::GATE_X),
            "between Beacon Two and the gate: {tx}"
        );
        h.sink(p, n);
    }
    h.tick(5);
    let said = h.chats(p);
    assert_eq!(
        said.iter()
            .filter(|l| *l == "Clear the Road: Raider sunk: done.")
            .count(),
        2,
        "{said:?}"
    );
    report(&mut h, p, 3);
    check_offer(&mut h, p, 3);

    // 4. the depot: held for 15 seconds while raiders come, two then three
    let depot = px(centre("depot"));
    h.take_job(p, 4);
    h.at(p, depot);
    h.tick(5);
    assert_eq!(h.npcs(p, "raider").len(), 2, "two raiders at first");
    h.stay(p, depot_cover(), 7);
    assert_eq!(h.npcs(p, "raider").len(), 3, "one more after 6 s");
    h.stay(p, depot_cover(), 9);
    let said = h.chats(p);
    assert!(has(&said, "Hold the Depot: Depot held: done."), "{said:?}");
    assert!(h.npcs(p, "raider").is_empty(), "the raiders fall back");
    report(&mut h, p, 4);
    check_offer(&mut h, p, 4);

    // 5. the supply run: the hauler rolls; at Beacon One raiders wait at
    // Beacon Three; sunk in time, the hauler gets through
    h.take_job(p, 5);
    assert_eq!(h.npcs(p, "hauler").len(), 1, "the hauler in the yard");
    let said = wait_for(&mut h, p, "The Supply Run: Hauler at Beacon One: done.", 20);
    assert!(
        has(&said, "The Supply Run: Hauler at Beacon One: done."),
        "{said:?}"
    );
    let r = h.npcs(p, "raider");
    assert_eq!(r.len(), 2, "the ambush");
    for &(n, x, y) in &r {
        assert!(inside("beacon_3", tile_of(x, y)), "at Beacon Three");
        h.sink(p, n);
    }
    let said = wait_for(
        &mut h,
        p,
        "The Supply Run: Hauler at the Frontier: done.",
        60,
    );
    assert!(
        has(&said, "The Supply Run: Hauler at the Frontier: done."),
        "{said:?}"
    );
    report(&mut h, p, 5);
    assert!(h.npcs(p, "hauler").is_empty(), "the hauler is unloaded");
    check_offer(&mut h, p, 5);

    // 6. the chief: broken in the mine, then the mine entered
    h.take_job(p, 6);
    let chief = h.npcs(p, "chief");
    assert_eq!(chief.len(), 1, "the chief");
    assert!(inside("frontier", tile_of(chief[0].1, chief[0].2)));
    h.sink(p, chief[0].0);
    let said = h.chats(p);
    assert!(
        has(&said, "Open the Frontier: Chief broken: done."),
        "{said:?}"
    );
    h.at(p, px(centre("frontier")));
    h.tick(10);
    let said = h.chats(p);
    assert!(
        has(&said, "Open the Frontier: Frontier reached: done."),
        "{said:?}"
    );
    h.at(p, spawn_px());
    h.drain(p);
    h.talk(p, "Foreman", "hi");
    h.talk(p, "Foreman", "bye");
    let said = h.chats(p);
    assert!(has(&said, "Open the Frontier: complete."), "{said:?}");
    assert!(
        has(
            &said,
            "Foreman: The road is open and the mine is working again. The Colony won't go dry. Thank you, runner."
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

/// Left alone, the ambush at Beacon Three takes the hauler: the quest fails,
/// the hauler and the raiders are gone, and the job can be taken again.
#[test]
fn the_ambush_takes_the_hauler_if_the_raiders_are_left_alone() {
    let mut h = H::new();
    let p = h.join("slow-runner");
    play_to(&mut h, p, 4);
    h.take_job(p, 5);
    let line = "The Supply Run: failed. The raiders took the hauler at Beacon Three. Hail the Foreman to try again.";
    let said = wait_for(&mut h, p, line, 60);
    assert!(has(&said, line), "{said:?}");
    assert!(h.npcs(p, "hauler").is_empty(), "the hauler is gone");
    assert!(h.npcs(p, "raider").is_empty(), "the raiders are gone");
    assert_eq!(h.running(p), 0);
    h.drain(p);
    h.take_job(p, 5);
    let said = h.chats(p);
    assert!(has(&said, "The Supply Run: started."), "{said:?}");
    assert_eq!(h.npcs(p, "hauler").len(), 1, "a new hauler");
}

/// The depot is lost on the third hit the client reports, not before: the
/// quest fails and its raiders are taken away. (A hit the server estimates
/// counts the same way, [`a_guard_in_the_doors_line_of_fire_loses_the_depot_unreported`].)
#[test]
fn three_hits_lose_the_depot() {
    let mut h = H::new();
    let p = h.join("depot-guard");
    play_to(&mut h, p, 3);
    let depot = px(centre("depot"));
    h.take_job(p, 4);
    h.at(p, depot);
    h.tick(5);
    let raider = h.body(p, "Raider");
    h.hit(p, raider);
    h.hit(p, raider);
    assert_eq!(h.running(p), 1, "two hits: still holding");
    h.drain(p);
    h.hit(p, raider);
    h.tick(5);
    let said = h.chats(p);
    assert!(
        has(
            &said,
            "Hold the Depot: failed. Three hits: the raiders took the depot. Hail the Foreman to try again."
        ),
        "{said:?}"
    );
    assert!(h.npcs(p, "raider").is_empty(), "the raiders are taken away");
}

/// A guard who stands in the middle of the depot, in the line of fire
/// through its door, loses it though their client never reports a hit: the
/// server estimates the raiders' hits (oss-server#432).
#[test]
fn a_guard_in_the_doors_line_of_fire_loses_the_depot_unreported() {
    let mut h = H::new();
    let p = h.join("depot-sitter");
    play_to(&mut h, p, 3);
    let depot = px(centre("depot"));
    h.take_job(p, 4);
    h.at(p, depot);
    h.tick(5);
    h.stay(p, depot, 16);
    let said = h.chats(p);
    assert!(
        has(
            &said,
            "Hold the Depot: failed. Three hits: the raiders took the depot. Hail the Foreman to try again."
        ),
        "{said:?}"
    );
}

/// The raiders shoot at a player who comes near, and a player who goes
/// down fails the quest and takes them away.
#[test]
fn the_raiders_fight_back_and_a_death_fails_the_quest_cleanly() {
    let mut h = H::new();
    let p = h.join("road-hand");
    play_to(&mut h, p, 2);
    h.take_job(p, 3);
    let near = px((524, 512));
    h.drain(p);
    h.stay(p, near, 4);
    let shots = h.packets(p, s2c::kind::WEAPON);
    assert!(!shots.is_empty(), "the raiders shoot");
    let killer = h.body(p, "Raider");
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
            "Clear the Road: failed. You went down. Hail the Foreman to try again."
        ),
        "{said:?}"
    );
    assert!(h.npcs(p, "raider").is_empty(), "the raiders are taken away");
}

/// The fights count a foe sunk by anyone: a second player who takes the
/// kills (and so does all the damage) still ends the holder's goals, where
/// a `kill` goal would credit only the top damager and leave them stuck.
#[test]
fn another_players_kill_still_counts_for_the_quest() {
    let mut h = H::new();
    let p = h.join("road-hand");
    let q = h.join("passer-by");
    assert_eq!(h.arena_of(p), h.arena_of(q), "both in the frontier");
    play_to(&mut h, p, 2);

    // 3. the road's raiders
    h.take_job(p, 3);
    h.drain(p);
    for (n, _, _) in h.npcs(p, "raider") {
        h.sink(q, n);
    }
    h.tick(5);
    let said = h.chats(p);
    assert_eq!(
        said.iter()
            .filter(|l| *l == "Clear the Road: Raider sunk: done.")
            .count(),
        2,
        "{said:?}"
    );
    report(&mut h, p, 3);
    play_to_from(&mut h, p, 4, 4);

    // 5. the ambush
    h.take_job(p, 5);
    let said = wait_for(&mut h, p, "The Supply Run: Hauler at Beacon One: done.", 20);
    assert!(
        has(&said, "The Supply Run: Hauler at Beacon One: done."),
        "{said:?}"
    );
    for (n, _, _) in h.npcs(p, "raider") {
        h.sink(q, n);
    }
    let said = wait_for(
        &mut h,
        p,
        "The Supply Run: Hauler at the Frontier: done.",
        60,
    );
    assert!(
        has(&said, "The Supply Run: Hauler at the Frontier: done."),
        "{said:?}"
    );
    report(&mut h, p, 5);

    // 6. the chief
    h.take_job(p, 6);
    h.drain(p);
    let chief = h.npcs(p, "chief");
    assert_eq!(chief.len(), 1, "the chief");
    h.sink(q, chief[0].0);
    let said = h.chats(p);
    assert!(
        has(&said, "Open the Frontier: Chief broken: done."),
        "{said:?}"
    );
}

/// Whether the gate's gap at Beacon Three is bricked shut in `p`'s arena.
fn gate_shut(h: &H, p: PlayerId) -> bool {
    let a = h.arena_of(p);
    let m = mapdata::arena_map(&h.zone, a).expect("the arena's map");
    let x = i32::from(quest_frontier_map::GATE_X);
    let mut gap = quest_frontier_map::GATE_GAP;
    gap.any(|y| m.tile(x, i32::from(y)) != 0)
}

/// The gate's bricks block everyone, so they can't stay: a player who takes
/// "Light the Beacons" and idles shuts the gate for at most 20 seconds, and
/// another player then gets through the gate to the ambush and the mine.
#[test]
fn an_idle_player_cant_keep_the_gate_shut_for_everyone() {
    let mut h = H::new();
    let a = h.join("idler");
    let b = h.join("runner");
    assert!(!gate_shut(&h, a), "the gate is open at first");
    play_to(&mut h, a, 1);
    h.take_job(a, 2);
    h.stay(a, spawn_px(), 2);
    assert!(gate_shut(&h, a), "the idler's job bricks the gate");
    h.stay(a, spawn_px(), 20);
    assert!(!gate_shut(&h, a), "the bricks are lifted after 20 s");
    assert_eq!(h.running(a), 1, "the idler's job still runs");
    // the runner plays the whole line meanwhile, through the gate
    play_to(&mut h, b, 5);
    h.take_job(b, 6);
    let chief = h.npcs(b, "chief");
    assert_eq!(chief.len(), 1, "the chief");
    h.sink(b, chief[0].0);
    h.at(b, px(centre("frontier")));
    h.tick(10);
    let said = h.chats(b);
    assert!(
        has(&said, "Open the Frontier: Frontier reached: done."),
        "{said:?}"
    );
    assert!(!gate_shut(&h, a), "the gate stays open");
}

/// Plays the first `n` quests of the line the shortest way, for the tests
/// of a later quest.
fn play_to(h: &mut H, p: PlayerId, n: usize) {
    play_to_from(h, p, 1, n);
}

/// Plays quests `from` to `n` of the line the shortest way, the ones
/// before them done.
fn play_to_from(h: &mut H, p: PlayerId, from: usize, n: usize) {
    for q in from..=n {
        h.take_job(p, q);
        match q {
            1 => h.at(p, px(centre("beacon_1"))),
            2 => {
                h.at(p, px(centre("beacon_2")));
                h.at(p, px(centre("beacon_3")));
            }
            3 => {
                for (n, _, _) in h.npcs(p, "raider") {
                    h.sink(p, n);
                }
            }
            4 => {
                let depot = px(centre("depot"));
                h.at(p, depot);
                h.stay(p, depot_cover(), 16);
            }
            5 => {
                let line = "The Supply Run: Hauler at Beacon One: done.";
                assert!(has(&wait_for(h, p, line, 20), line));
                for (n, _, _) in h.npcs(p, "raider") {
                    h.sink(p, n);
                }
                let line = "The Supply Run: Hauler at the Frontier: done.";
                assert!(has(&wait_for(h, p, line, 60), line));
            }
            _ => unreachable!(),
        }
        h.tick(10);
        report(h, p, q);
    }
}
