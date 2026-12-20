//! The `quest-line` example pack (`examples/npc/quest-line`), end to end:
//! the pack as it ships passes the npc checker with no problem at all, the
//! Keeper's six options are gated a quest at a time, and a player who plays
//! the line through completes all six in order on the map
//! `examples/make_quest_line_map.rs` generates.

use std::path::PathBuf;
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
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::balls::BallPickup;
use oss_server::modules::core as core_mod;
use oss_server::modules::flagcore::{Cleanup, FlagGain, FlagLost, FlagOnMap, GainHow};
use oss_server::modules::game::GreenPickup;
use oss_server::modules::npc;
use oss_server::modules::npc::quest;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

#[path = "../examples/make_quest_line_map.rs"]
mod quest_line_map;

const KEEPER: &str = include_str!("../../../examples/npc/quest-line/server/npcs/keeper.npc.toml");
const WRECKER: &str = include_str!("../../../examples/npc/quest-line/server/npcs/wrecker.npc.toml");
const DARK_BEACON: &str =
    include_str!("../../../examples/npc/quest-line/server/quests/the_dark_beacon.quest.toml");
const OIL: &str =
    include_str!("../../../examples/npc/quest-line/server/quests/oil_for_the_flame.quest.toml");
const COLOUR: &str =
    include_str!("../../../examples/npc/quest-line/server/quests/the_colour_mounted.quest.toml");
const MARKED: &str =
    include_str!("../../../examples/npc/quest-line/server/quests/the_channel_marked.quest.toml");
const PRIZE: &str =
    include_str!("../../../examples/npc/quest-line/server/quests/a_prize_from_the_deep.quest.toml");
const WRECKERS: &str =
    include_str!("../../../examples/npc/quest-line/server/quests/wreckers_at_the_bar.quest.toml");

const SHIPPED_DEFAULT_GROUP: &[u8] = include_bytes!("../../../zone/conf/groupdef.dir/default");

const PACK: &str = "quest-line.npcs";
const ARENA: &str = "cove";

/// The Keeper's six options, as a classic client is shown them before any
/// quest is done: the first is open, the rest are locked.
const OPTIONS: [&str; 6] = [
    "1. Why is the lamp dark?",
    "2. Fetch the oil. (locked)",
    "3. Take the colour down. (locked)",
    "4. Mark the channel. (locked)",
    "5. Take the deep's prize. (locked)",
    "6. Run the wreckers off. (locked)",
];

/// The line, in order: `(id, name)`.
const LINE: [(&str, &str); 6] = [
    ("the_dark_beacon", "The Dark Beacon"),
    ("oil_for_the_flame", "Oil for the Flame"),
    ("the_colour_mounted", "The Colour Mounted"),
    ("the_channel_marked", "The Channel Marked"),
    ("a_prize_from_the_deep", "A Prize from the Deep"),
    ("wreckers_at_the_bar", "Wreckers at the Bar"),
];

/// Where a player comes alongside the Keeper: inside the cove's `Dock`, 32
/// pixels from it and well within its talk range.
const NEAR: (i16, i16) = (6432, 8192);
/// The centre of the map's `lamp_room` region, where the beacon burns.
const LAMP: (i16, i16) = (9688, 8152);
/// The tiles of the `channel_shoal` the colour is planted on.
const SHOAL: (i16, i16) = (484, 606);
/// The prize the fifth quest asks for, by its checker name.
const THOR: i16 = 24;

/// The pack as it ships, by pack path.
fn pack_files() -> Vec<(String, String)> {
    [
        ("npcs/keeper.npc.toml", KEEPER),
        ("npcs/wrecker.npc.toml", WRECKER),
        ("quests/the_dark_beacon.quest.toml", DARK_BEACON),
        ("quests/oil_for_the_flame.quest.toml", OIL),
        ("quests/the_colour_mounted.quest.toml", COLOUR),
        ("quests/the_channel_marked.quest.toml", MARKED),
        ("quests/a_prize_from_the_deep.quest.toml", PRIZE),
        ("quests/wreckers_at_the_bar.quest.toml", WRECKERS),
    ]
    .into_iter()
    .map(|(p, t)| (format!("server/{p}"), t.to_owned()))
    .collect()
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A zone whose one arena `cove` runs `packs/quest-line.npcs` on the
/// generated map, with the Keeper moored at the dock.
fn zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-quest-line-{nanos}-{n}",));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let arena = format!(
        "[General]\nMap = cove.lvl\n[Npc]\nPacks = packs/{PACK}\nSpawn1 = keeper 6400 8192\n"
    );
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            b"[Chat]\nMessageReliable = 1\nFloodLimit = 0\n[Npc]\n".to_vec(),
        ),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\n#include groupdef.dir/default\n".to_vec(),
        ),
        (
            "conf/groupdef.dir/default".into(),
            SHIPPED_DEFAULT_GROUP.to_vec(),
        ),
        ("maps/cove.lvl".into(), quest_line_map::level().to_bytes()),
        (format!("arenas/{ARENA}/arena.conf"), arena.into_bytes()),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    let pack = owned.0.join(format!("packs/{PACK}"));
    for (path, text) in pack_files() {
        let p = pack.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, text).expect("write the pack");
    }
    owned
}

fn modules() -> Vec<&'static str> {
    let mut m: Vec<&str> = DEFAULT_MODULES.to_vec();
    m.extend([
        "extension",
        "lua",
        "items",
        "shipvisual",
        "fake",
        "npc",
        "rpg",
    ]);
    m
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    #[allow(dead_code)]
    dir: TempDir,
}

impl H {
    fn new() -> Self {
        let dir = zone();
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules())
            .build_zone()
            .expect("zone");
        let mut h = Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            dir,
        };
        h.tick(2);
        h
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

    /// Logs in as `name`, as a classic client (no HUD pack: the line is read
    /// in private messages).
    fn login(&mut self, name: &str) -> PlayerId {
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
        p
    }

    /// Logs in and enters the cove, alongside the Keeper.
    fn join(&mut self, name: &str) -> PlayerId {
        let p = self.login(name);
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: -3,
            arena: FixedStr::new(ARENA.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(20);
        let a = self.arena_of(p);
        assert!(npc::has_world(&self.zone, a), "the cove has a world");
        self.at(p, NEAR);
        p
    }

    /// `p` reports a position.
    fn at(&mut self, p: PlayerId, (x, y): (i16, i16)) {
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
        self.tick(5);
    }

    fn arena_of(&self, p: PlayerId) -> ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("in an arena")
    }

    fn status(&self, p: PlayerId) -> quest::Status {
        quest::status(&self.zone, self.arena_of(p)).expect("the cove runs quests")
    }

    /// The living NPCs of `id` in `p`'s arena, by number.
    fn npcs(&self, p: PlayerId, id: &str) -> Vec<usize> {
        let a = self.arena_of(p);
        npc::with(&self.zone, |n| {
            n.arenas.get(&a).map(|st| {
                st.world
                    .summary()
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|x| x["alive"].as_bool() == Some(true) && x["id"] == id)
                    .filter_map(|x| x["npc"].as_u64())
                    .map(|n| n as usize)
                    .collect()
            })
        })
        .flatten()
        .unwrap_or_default()
    }

    /// The NPCs the quests spawned in `p`'s arena, by number.
    fn spawned(&self, p: PlayerId) -> Vec<usize> {
        let a = self.arena_of(p);
        npc::with(&self.zone, |n| {
            n.arenas
                .get(&a)
                .map(|st| st.quest_spawns.keys().copied().collect())
        })
        .flatten()
        .unwrap_or_default()
    }

    /// NPC `n` dies by player `p`'s hand.
    fn sink(&mut self, p: PlayerId, n: usize) {
        let a = self.arena_of(p);
        npc::with(&self.zone, |w| {
            let world = &mut w.arenas.get_mut(&a).expect("a world").world;
            world.hit(n, i64::from(p.0), None, "bullet", 1000)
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

    /// `p` says `said` to NPC `name` in a private message.
    fn talk(&mut self, p: PlayerId, name: &str, said: &str) {
        let to = self.body(p, name);
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PRIVATE,
            sound: 0,
            pid: to.0 as i16,
            text: said.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(25);
    }

    /// `p` picks the Keeper's option `n` (from 1).
    fn pick(&mut self, p: PlayerId, n: usize) {
        self.talk(p, "Keeper", "hi");
        self.talk(p, "Keeper", &n.to_string());
        self.talk(p, "Keeper", "bye");
    }

    /// `pid` is dealt a start of `quest`, as dialogue deals one.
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

    fn got(&mut self, p: PlayerId) -> Vec<Sent> {
        self.lo
            .take(p)
            .into_iter()
            .filter_map(|(d, _)| match d.first() {
                Some(&s2c::kind::CHAT) => {
                    let c = S2CChat::decode(&d).expect("chat").0;
                    let text = String::from_utf8_lossy(&c.text).into_owned();
                    Some(if c.kind == chat_type::PRIVATE {
                        Sent::Private(text)
                    } else {
                        Sent::Chat(text)
                    })
                }
                _ => None,
            })
            .collect()
    }

    fn chats(&mut self, p: PlayerId) -> Vec<String> {
        self.got(p)
            .into_iter()
            .filter_map(|g| match g {
                Sent::Chat(t) => Some(t),
                _ => None,
            })
            .collect()
    }

    fn privates(&mut self, p: PlayerId) -> Vec<String> {
        self.got(p)
            .into_iter()
            .filter_map(|g| match g {
                Sent::Private(t) => Some(t),
                _ => None,
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Sent {
    Chat(String),
    Private(String),
}

fn has(lines: &[String], line: &str) -> bool {
    lines.iter().any(|l| l == line)
}

/// A checker report's problems, errors and warnings alike, as one line each.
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

#[test]
fn the_pack_passes_its_own_check_with_no_problem_at_all() {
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
    assert_eq!(report.npcs.len(), 2, "the Keeper and the wrecker");
    assert_eq!(report.quests.len(), LINE.len(), "the six quests");
}

#[test]
fn the_generated_map_is_the_map_the_checker_and_the_zone_see() {
    // the generator's bytes, parsed back the way the zone parses a map file
    let bytes = quest_line_map::level().to_bytes();
    let level = oss_formats::Level::parse(&bytes).expect("the generated map parses back");
    // the regions read off the map the way the npc world reads them: this is
    // the `oss-npc check <pack> --map <map>` gate, in process
    let regions = oss_npc::engine::map_regions(&level).expect("the map's regions are usable");
    let names: std::collections::BTreeSet<String> = regions.keys().cloned().collect();
    assert_eq!(
        names,
        quest_line_map::region_names(),
        "the map carries every place the pack names"
    );
    let report = check_report(
        &parse_pack(pack_files()),
        &CheckContext {
            regions: Some(names),
            ..CheckContext::default()
        },
    );
    let problems = problems(&report);
    assert!(report.valid, "errors: {problems:?}");
    assert!(problems.is_empty(), "the pack on its own map: {problems:?}");
}

#[test]
fn the_line_is_gated_until_each_quest_before_it_is_done() {
    let mut h = H::new();
    let p = h.join("cove-hand");
    assert_eq!(h.status(p).running, 0);

    // the Keeper's node, as a classic client reads it: the first option open,
    // the rest locked with the reason
    h.got(p);
    h.talk(p, "Keeper", "hi");
    let said = h.privates(p);
    for o in OPTIONS {
        assert!(has(&said, o), "{o:?} missing in {said:?}");
    }
    assert!(
        has(&said, npc::dialogue::CLASSIC_HINT),
        "the hint: {said:?}"
    );

    // a locked option, picked, is never taken: nothing happens at all
    h.got(p);
    h.talk(p, "Keeper", "6");
    let said = h.chats(p);
    assert!(said.is_empty(), "a locked option does nothing: {said:?}");
    assert_eq!(h.status(p).running, 0);
    h.talk(p, "Keeper", "bye");

    // and the engine refuses each of them when it is dealt one from outside
    // the dialogue, by the same requirement the option is gated on
    for (id, name) in &LINE[1..] {
        h.got(p);
        h.start(p, id);
        let said = h.chats(p);
        assert!(
            has(
                &said,
                &format!("{name}: not started: you don't meet its requirements.")
            ),
            "{id}: {said:?}"
        );
    }
    assert_eq!(h.status(p).running, 0, "none of them started");
    assert!(
        quest::states(&h.zone, p)
            .values()
            .all(|s| s == "none" || s.is_empty()),
        "no state was stored"
    );
}

#[test]
fn the_line_plays_through_in_order_and_ends_all_six_done() {
    let mut h = H::new();
    let p = h.join("lamp-wright");
    let a = h.arena_of(p);
    assert_eq!(h.status(p).running, 0);

    // 1. the beacon: reached by going to the lamp room
    h.pick(p, 1);
    let said = h.chats(p);
    assert!(has(&said, "The Dark Beacon: started."), "{said:?}");
    assert!(
        has(
            &said,
            "The Dark Beacon: Fly east to the lamp room and see what is wrong."
        ),
        "{said:?}"
    );
    h.at(p, LAMP);
    h.tick(10);
    let said = h.chats(p);
    assert!(
        has(&said, "The Dark Beacon: Lamp room reached: done."),
        "{said:?}"
    );
    assert!(has(&said, "The Dark Beacon: complete."), "{said:?}");
    assert_eq!(h.status(p).running, 0);
    h.at(p, NEAR);

    // 2. the oil: carried like any other ball
    h.got(p);
    h.pick(p, 2);
    let said = h.chats(p);
    assert!(has(&said, "Oil for the Flame: started."), "{said:?}");
    h.zone.fire(&BallPickup {
        arena: a,
        player: p,
        ball: 0,
    });
    h.tick(5);
    let said = h.chats(p);
    assert!(
        has(&said, "Oil for the Flame: Oil drum carried: done."),
        "{said:?}"
    );
    assert!(has(&said, "Oil for the Flame: complete."), "{said:?}");

    // 3. the colour: taken down
    h.got(p);
    h.pick(p, 3);
    let said = h.chats(p);
    assert!(has(&said, "The Colour Mounted: started."), "{said:?}");
    h.zone.fire(&FlagGain {
        arena: a,
        player: p,
        fid: 0,
        how: GainHow::Pickup,
    });
    h.tick(5);
    let said = h.chats(p);
    assert!(
        has(&said, "The Colour Mounted: Colour taken: done."),
        "{said:?}"
    );
    assert!(has(&said, "The Colour Mounted: complete."), "{said:?}");

    // 4. the shoal: marked by planting the colour there
    h.got(p);
    h.pick(p, 4);
    let said = h.chats(p);
    assert!(has(&said, "The Channel Marked: started."), "{said:?}");
    h.zone.fire(&FlagLost {
        arena: a,
        player: p,
        fid: 0,
        reason: Cleanup::Dropped,
    });
    h.zone.fire(&FlagOnMap {
        arena: a,
        fid: 0,
        x: SHOAL.0,
        y: SHOAL.1,
        freq: -1,
    });
    h.tick(5);
    let said = h.chats(p);
    assert!(
        has(&said, "The Channel Marked: Shoal marked: done."),
        "{said:?}"
    );
    assert!(has(&said, "The Channel Marked: complete."), "{said:?}");

    // 5. the prize: raised from the deep
    h.got(p);
    h.pick(p, 5);
    let said = h.chats(p);
    assert!(has(&said, "A Prize from the Deep: started."), "{said:?}");
    h.zone.fire(&GreenPickup {
        arena: a,
        player: p,
        x: 10,
        y: 10,
        prize: THOR,
        broadcast: true,
    });
    h.tick(5);
    let said = h.chats(p);
    assert!(
        has(&said, "A Prize from the Deep: Thor taken: done."),
        "{said:?}"
    );
    assert!(has(&said, "A Prize from the Deep: complete."), "{said:?}");

    // 6. the wreckers: the quest spawns its own foe at the bar, and the kill
    // of that foe is what it asks for
    h.got(p);
    h.pick(p, 6);
    let said = h.chats(p);
    assert!(has(&said, "Wreckers at the Bar: started."), "{said:?}");
    assert!(
        has(&said, "Wreckers at the Bar: Run the wreckers off the bar."),
        "{said:?}"
    );
    assert!(
        has(&said, "Wreckers are at the bar."),
        "the message: {said:?}"
    );
    let foe = h.spawned(p);
    assert_eq!(foe.len(), 1, "the wrecker it spawned");
    assert_eq!(h.npcs(p, "wrecker").len(), 1, "one wrecker alive");
    h.sink(p, foe[0]);
    h.tick(10);
    let said = h.chats(p);
    assert!(
        has(
            &said,
            "The wrecker at the bar goes down. Harrow Cove's lamp burns again."
        ),
        "the line's closing beat: {said:?}"
    );
    assert!(
        has(&said, "Wreckers at the Bar: Wrecker downed: done."),
        "{said:?}"
    );
    assert!(has(&said, "Wreckers at the Bar: complete."), "{said:?}");
    assert_eq!(h.status(p).running, 0, "the line is done");

    let done = quest::states(&h.zone, p);
    for (id, name) in &LINE {
        assert_eq!(
            done.get(*id).map(String::as_str),
            Some("done"),
            "{name} ({id}) is not done: {done:?}"
        );
    }
}
