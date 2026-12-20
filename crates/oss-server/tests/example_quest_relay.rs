//! The `quest-relay` example pack, end to end: the map generator's output, the
//! pack's own files, and a scripted player who runs the whole quest line
//! against a local zone — each quest refused before its predecessor is done,
//! then completed in order.

#[path = "../examples/make_quest_relay_map.rs"]
mod relay_map;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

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
use oss_server::modules::npc;
use oss_server::modules::npc::quest;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const PLACES: &str = include_str!("../../../examples/npc/quest-relay/server/places.toml");
const OPERATOR: &str =
    include_str!("../../../examples/npc/quest-relay/server/npcs/operator.npc.toml");
const SCRAP: &str = include_str!("../../../examples/npc/quest-relay/server/npcs/scrap.npc.toml");
const RIVE: &str = include_str!("../../../examples/npc/quest-relay/server/npcs/rive.npc.toml");
const LIGHT_ALPHA: &str =
    include_str!("../../../examples/npc/quest-relay/server/quests/light-alpha.quest.toml");
const SIGNAL_RUN: &str =
    include_str!("../../../examples/npc/quest-relay/server/quests/signal-run.quest.toml");
const FLAG_RELAY: &str =
    include_str!("../../../examples/npc/quest-relay/server/quests/flag-relay.quest.toml");
const CLEAR_THE_BELT: &str =
    include_str!("../../../examples/npc/quest-relay/server/quests/clear-the-belt.quest.toml");
const THREAD_THE_NEEDLE: &str =
    include_str!("../../../examples/npc/quest-relay/server/quests/thread-the-needle.quest.toml");
const RACE_RIVE: &str =
    include_str!("../../../examples/npc/quest-relay/server/quests/race-rive.quest.toml");
const RELIGHT_ALL: &str =
    include_str!("../../../examples/npc/quest-relay/server/quests/relight-all.quest.toml");

const SHIPPED_DEFAULT_GROUP: &[u8] = include_bytes!("../../../zone/conf/groupdef.dir/default");

/// The Controller's position: the Cradle, where a player talks to her.
const CRADLE: (i16, i16) = (1024, 8192);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A zone whose arena `relay` runs the quest-relay pack on the generated map.
fn zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "oss-quest-relay-{}-{nanos}-{n}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let arena = "[General]\nMap = relay.lvl\n[Npc]\nPacks = packs/relay.npcs\nSpawn1 = operator 1024 8192\n"
        .to_string();
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            b"[Chat]\nMessageReliable = 1\nFloodLimit = 0\n".to_vec(),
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
        ("maps/relay.lvl".into(), relay_map::level().to_bytes()),
        ("arenas/relay/arena.conf".into(), arena.into_bytes()),
        ("packs/relay.npcs/server/places.toml".into(), PLACES.into()),
        (
            "packs/relay.npcs/server/npcs/operator.npc.toml".into(),
            OPERATOR.into(),
        ),
        (
            "packs/relay.npcs/server/npcs/scrap.npc.toml".into(),
            SCRAP.into(),
        ),
        (
            "packs/relay.npcs/server/npcs/rive.npc.toml".into(),
            RIVE.into(),
        ),
        (
            "packs/relay.npcs/server/quests/light-alpha.quest.toml".into(),
            LIGHT_ALPHA.into(),
        ),
        (
            "packs/relay.npcs/server/quests/signal-run.quest.toml".into(),
            SIGNAL_RUN.into(),
        ),
        (
            "packs/relay.npcs/server/quests/flag-relay.quest.toml".into(),
            FLAG_RELAY.into(),
        ),
        (
            "packs/relay.npcs/server/quests/clear-the-belt.quest.toml".into(),
            CLEAR_THE_BELT.into(),
        ),
        (
            "packs/relay.npcs/server/quests/thread-the-needle.quest.toml".into(),
            THREAD_THE_NEEDLE.into(),
        ),
        (
            "packs/relay.npcs/server/quests/race-rive.quest.toml".into(),
            RACE_RIVE.into(),
        ),
        (
            "packs/relay.npcs/server/quests/relight-all.quest.toml".into(),
            RELIGHT_ALL.into(),
        ),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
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
    _dir: TempDir,
}

impl H {
    fn new() -> Self {
        let dir = zone();
        let mut zone = ServerBuilder::new(&dir.0)
            .modules(modules())
            .build_zone()
            .expect("zone");
        zone.res.insert(quest::WallClock(1_900_000_000));
        let mut h = Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            _dir: dir,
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

    fn join(&mut self, name: &str) -> PlayerId {
        let p = self.login(name);
        self.go(p);
        p
    }

    /// Sends `p` to the relay arena, then to the Cradle by the Controller.
    fn go(&mut self, p: PlayerId) {
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: -3,
            arena: FixedStr::new(b"relay"),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(20);
        let a = self.arena_of(p);
        assert!(npc::has_world(&self.zone, a), "relay has a world");
        self.at(p, CRADLE);
    }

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
        quest::status(&self.zone, self.arena_of(p)).expect("the arena runs quests")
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

    /// NPC `n` of `p`'s arena dies to player `p`'s shot.
    fn sink(&mut self, p: PlayerId, n: usize) {
        let a = self.arena_of(p);
        npc::with(&self.zone, |w| {
            let world = &mut w.arenas.get_mut(&a).expect("a world").world;
            world.hit(n, i64::from(p.0), None, "bullet", 1000)
        })
        .expect("loaded");
        self.tick(5);
    }

    fn body(&self, p: PlayerId, name: &str) -> PlayerId {
        let a = self.arena_of(p);
        self.zone
            .players
            .iter()
            .find(|x| x.kind == ClientKind::Fake && x.name == name && x.arena == Some(a))
            .map(|x| x.id)
            .expect("the NPC's body")
    }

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

    /// `p` picks NPC `name`'s option `n` (from 1).
    fn pick(&mut self, p: PlayerId, name: &str, n: usize) {
        self.talk(p, name, "hi");
        self.talk(p, name, &n.to_string());
        self.talk(p, name, "bye");
    }

    /// `p` is dealt a start of `quest` in `arena`, as dialogue deals one.
    fn start(&mut self, arena: ArenaId, p: PlayerId, quest: &str) {
        let pid = i64::from(p.0);
        let quest = quest.to_owned();
        quest::fire(&mut self.zone, arena, Trigger::StartQuest { pid, quest });
        self.tick(3);
    }

    fn chats(&mut self, p: PlayerId) -> Vec<String> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
            .filter_map(|(d, _)| {
                let c = S2CChat::decode(&d).expect("chat").0;
                (c.kind != chat_type::PRIVATE)
                    .then(|| String::from_utf8_lossy(&c.text).into_owned())
            })
            .collect()
    }
}

fn has(lines: &[String], line: &str) -> bool {
    lines.iter().any(|l| l == line)
}

#[test]
fn the_pack_passes_the_checker_without_warnings() {
    use oss_npc::{CheckContext, check, parse_pack};
    let files: Vec<(String, String)> = [
        ("server/places.toml", PLACES),
        ("server/npcs/operator.npc.toml", OPERATOR),
        ("server/npcs/scrap.npc.toml", SCRAP),
        ("server/npcs/rive.npc.toml", RIVE),
        ("server/quests/light-alpha.quest.toml", LIGHT_ALPHA),
        ("server/quests/signal-run.quest.toml", SIGNAL_RUN),
        ("server/quests/flag-relay.quest.toml", FLAG_RELAY),
        ("server/quests/clear-the-belt.quest.toml", CLEAR_THE_BELT),
        (
            "server/quests/thread-the-needle.quest.toml",
            THREAD_THE_NEEDLE,
        ),
        ("server/quests/race-rive.quest.toml", RACE_RIVE),
        ("server/quests/relight-all.quest.toml", RELIGHT_ALL),
    ]
    .into_iter()
    .map(|(p, t)| (p.to_owned(), t.to_owned()))
    .collect();
    let pack = parse_pack(files);
    let level = relay_map::level();
    let regions: BTreeSet<String> = level
        .metadata
        .iter()
        .flat_map(|m| m.regions())
        .filter_map(|r| r.name().map(str::to_owned))
        .collect();
    let cx = CheckContext {
        regions: Some(regions),
        ..CheckContext::default()
    };
    let problems = check(&pack, &cx);
    assert!(
        problems.is_empty(),
        "the pack must check clean: {problems:#?}"
    );
}

#[test]
fn the_generated_map_is_deterministic_and_names_every_place() {
    let bytes = relay_map::level().to_bytes();
    assert_eq!(
        relay_map::level().to_bytes(),
        bytes,
        "the map is reproducible"
    );
    let level = oss_formats::Level::parse(&bytes).expect("map");
    let names: Vec<&str> = level
        .metadata
        .iter()
        .flat_map(|m| m.regions())
        .filter_map(|r| r.name())
        .collect();
    for place in [
        "cradle",
        "relay_alpha",
        "signal_depot",
        "relay_beta",
        "debris_field",
        "gate_a",
        "gate_b",
        "gate_c",
        "relay_gamma",
        "relay_delta",
        "finish",
        "pit",
    ] {
        assert!(names.contains(&place), "the map labels {place}");
    }
}

#[test]
fn a_scripted_pilot_runs_the_whole_line_in_order() {
    let mut h = H::new();
    let p = h.join("relay-pilot");
    let a = h.arena_of(p);
    assert_eq!(h.status(p).running, 0);

    // Each later quest is refused while its predecessor is undone.
    h.start(a, p, "signal-run");
    assert!(has(
        &h.chats(p),
        "Carry the Signal: not started: you don't meet its requirements.",
    ));

    // 1. First Light: start it from the Controller's dialogue, fly to Alpha.
    h.pick(p, "Controller Nyx", 1);
    h.tick(5);
    assert!(has(&h.chats(p), "First Light: started."));
    assert_eq!(h.status(p).running, 1);
    h.at(p, relay_map::px(relay_map::RELAY_ALPHA));
    let said = h.chats(p);
    assert!(
        has(&said, "First Light: Reach Relay Alpha: done."),
        "{said:?}"
    );
    assert!(has(&said, "First Light: complete."), "{said:?}");
    assert_eq!(h.status(p).running, 0);

    h.start(a, p, "flag-relay");
    assert!(has(
        &h.chats(p),
        "Relay the Flag: not started: you don't meet its requirements.",
    ));

    // 2. Carry the Signal: pick up the ball.
    h.start(a, p, "signal-run");
    assert!(has(&h.chats(p), "Carry the Signal: started."));
    h.zone.fire(&BallPickup {
        arena: a,
        player: p,
        ball: 0,
    });
    h.tick(3);
    let said = h.chats(p);
    assert!(
        has(&said, "Carry the Signal: Pick up the signal ball: done."),
        "{said:?}"
    );
    assert!(has(&said, "Carry the Signal: complete."), "{said:?}");

    h.start(a, p, "clear-the-belt");
    assert!(has(
        &h.chats(p),
        "Clear the Belt: not started: you don't meet its requirements.",
    ));

    // 3. Relay the Flag: take it, then plant it on Beta.
    h.start(a, p, "flag-relay");
    assert!(has(&h.chats(p), "Relay the Flag: started."));
    h.zone.fire(&FlagGain {
        arena: a,
        player: p,
        fid: 0,
        how: GainHow::Pickup,
    });
    h.tick(3);
    assert!(has(
        &h.chats(p),
        "Relay the Flag: Take the signal flag: done."
    ));
    h.zone.fire(&FlagLost {
        arena: a,
        player: p,
        fid: 0,
        reason: Cleanup::Dropped,
    });
    h.zone.fire(&FlagOnMap {
        arena: a,
        fid: 0,
        x: 320,
        y: 512,
        freq: -1,
    });
    h.tick(3);
    let said = h.chats(p);
    assert!(
        has(&said, "Relay the Flag: Plant the flag on Beta: done."),
        "{said:?}"
    );
    assert!(has(&said, "Relay the Flag: complete."), "{said:?}");

    h.start(a, p, "thread-the-needle");
    assert!(has(
        &h.chats(p),
        "Thread the Needle: not started: you don't meet its requirements.",
    ));

    // 4. Clear the Belt: sink the two scrap drones the quest spawns.
    h.start(a, p, "clear-the-belt");
    assert!(has(&h.chats(p), "Clear the Belt: started."));
    let scraps = h.spawned(p);
    assert_eq!(scraps.len(), 2, "the quest spawns two scraps");
    for n in scraps {
        h.sink(p, n);
    }
    let said = h.chats(p);
    assert!(has(&said, "Clear the Belt: Scraps sunk: done."), "{said:?}");
    assert!(has(&said, "Clear the Belt: complete."), "{said:?}");

    h.start(a, p, "race-rive");
    assert!(has(
        &h.chats(p),
        "Race Rive: not started: you don't meet its requirements.",
    ));

    // 5. Thread the Needle: enter the gates in order.
    h.start(a, p, "thread-the-needle");
    assert!(has(&h.chats(p), "Thread the Needle: started."));
    for gate in [relay_map::GATE_A, relay_map::GATE_B, relay_map::GATE_C] {
        h.at(p, relay_map::px(gate));
    }
    let said = h.chats(p);
    assert!(has(&said, "Thread the Needle: Gates: done."), "{said:?}");
    assert!(has(&said, "Thread the Needle: complete."), "{said:?}");

    h.start(a, p, "relight-all");
    assert!(has(
        &h.chats(p),
        "Relight the Belt: not started: you don't meet its requirements.",
    ));

    // 6. Race Rive: reach the finish inside the time limit.
    h.start(a, p, "race-rive");
    assert!(has(&h.chats(p), "Race Rive: started."));
    h.at(p, relay_map::px(relay_map::FINISH));
    let said = h.chats(p);
    assert!(has(&said, "Race Rive: Reach the finish: done."), "{said:?}");
    assert!(has(&said, "Race Rive: complete."), "{said:?}");

    // 7. Relight the Belt: Gamma, then Delta.
    h.start(a, p, "relight-all");
    assert!(has(&h.chats(p), "Relight the Belt: started."));
    h.at(p, relay_map::px(relay_map::RELAY_GAMMA));
    assert!(has(
        &h.chats(p),
        "Relight the Belt: Reach Relay Gamma: done."
    ));
    h.at(p, relay_map::px(relay_map::RELAY_DELTA));
    let said = h.chats(p);
    assert!(
        has(&said, "Relight the Belt: Reach Relay Delta: done."),
        "{said:?}"
    );
    assert!(has(&said, "Relight the Belt: complete."), "{said:?}");
    assert!(
        has(
            &said,
            "The Belt Relay glows again, from the Cradle to the rim. Rive tips a wing and falls in behind you.",
        ),
        "{said:?}"
    );
    assert_eq!(h.status(p).running, 0);
}
