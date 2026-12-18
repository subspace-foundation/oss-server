//! The quest host (`oss_server::modules::npc::quest`): a quest started from
//! a dialogue's `start_quest`, a kill goal shown as `HUD_QUEST` and as
//! messages to a classic client, a cooldown kept by name across arenas and a
//! restart, a timed world flag kept across a restart until its time is up,
//! one `npc_death` for each death, and an arena with no running quest fed
//! nothing. Every name, pack and map here is invented for the test.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message as ExtMessage, PackEntry, Via};
use oss_proto::position::C2SPosition;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::lua::hud::{self, Message, Quest};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::npc::quest;
use oss_server::modules::{npc, pack_archive, persist};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const HUD_PACK: &str = "example.quest-hud";

static HUD_ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(HUD_PACK, "1.0.0", "game_hud = \"0.3.0\"", &[]));

const SKIFF: &str = r#"format = 1
id = "skiff"
name = "Skiff"
attitude = "neutral"
[stats]
hp = 100
ship = 3
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
"#;

const WARDEN: &str = r#"format = 1
id = "warden"
name = "Warden"
attitude = "friendly"
[stats]
hp = 500
ship = 2
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
[dialogue]
start = "s"
[[dialogue.node]]
id = "s"
text = "The harbour needs hands."
options = [
  { text = "Sweep the skiffs.", do = "start_quest", arg = "skiffs", go = "s" },
  { text = "Raise the tide.", do = "start_quest", arg = "tide", go = "s" },
  { text = "Light the lantern.", do = "start_quest", arg = "lantern", go = "s" },
]
"#;

/// Two kills, then a cooldown of an hour; every skiff's death counts toward
/// an optional goal of five.
const SKIFFS: &str = r#"format = 1
id = "skiffs"
name = "Skiff Sweep"
repeat = "always"
cooldown_s = 3600
start = { on = "signal", name = "sweep" }
[[stage]]
id = "hunt"
text = "Sink two skiffs."
goals = [
  { id = "sink", on = "kill", npc = "skiff", count = 2, text = "Skiffs sunk" },
  { id = "lost", on = "npc_death", npc = "skiff", count = 5, optional = true, text = "Skiffs lost" },
]
"#;

/// Sets a world flag for 30 seconds.
const TIDE: &str = r#"format = 1
id = "tide"
name = "High Tide"
repeat = "always"
start = { on = "signal", name = "tide" }
[[stage]]
id = "rise"
on_enter = [ { do = "world_flag", flag = "high_tide", for = 30 }, { do = "complete" } ]
"#;

/// Starts only while the flag is set.
const LANTERN: &str = r#"format = 1
id = "lantern"
name = "Lantern Watch"
repeat = "always"
requires = "world:high_tide"
start = { on = "signal", name = "lantern" }
[[stage]]
id = "lit"
on_enter = [ { do = "complete" } ]
"#;

const SPAWNS: &str = "Spawn1 = warden 8100 8100\nSpawn2 = skiff 8400 8400\nSpawn3 = skiff 8450 8400\n\
Spawn4 = skiff 8500 8400\nSpawn5 = skiff 8550 8400\nSpawn6 = skiff 8600 8400\n";
const NEAR: (i16, i16) = (8120, 8110);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(data).into()
}

/// A zone whose arena `harbour` (and its numbered copies) runs
/// `packs/harbour.npcs`.
fn zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("oss-npc-quest-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let global = format!(
        "[Chat]\nMessageReliable = 1\nFloodLimit = 0\n[Packs]\nOptional = {HUD_PACK} 1.0.0\n"
    );
    let arena = format!("[General]\nMap = quest.lvl\n[Npc]\nPacks = packs/harbour.npcs\n{SPAWNS}");
    let files: Vec<(String, Vec<u8>)> = vec![
        ("conf/global.conf".into(), global.into_bytes()),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_go = 1\ncmd_quest = 1\n".to_vec(),
        ),
        (
            "maps/quest.lvl".into(),
            oss_formats::Level::default().to_bytes(),
        ),
        (format!("packs/{HUD_PACK}-1.0.0.zip"), HUD_ARCHIVE.clone()),
        ("arenas/harbour/arena.conf".into(), arena.into_bytes()),
        (
            "packs/harbour.npcs/server/npcs/skiff.npc.toml".into(),
            SKIFF.into(),
        ),
        (
            "packs/harbour.npcs/server/npcs/warden.npc.toml".into(),
            WARDEN.into(),
        ),
        (
            "packs/harbour.npcs/server/quests/skiffs.quest.toml".into(),
            SKIFFS.into(),
        ),
        (
            "packs/harbour.npcs/server/quests/tide.quest.toml".into(),
            TIDE.into(),
        ),
        (
            "packs/harbour.npcs/server/quests/lantern.quest.toml".into(),
            LANTERN.into(),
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
    dir: TempDir,
}

/// What a player was sent that the tests look at.
#[derive(Debug, Clone, PartialEq)]
enum Got {
    Chat(String),
    Quest(Option<Quest>),
}

impl H {
    fn new() -> Self {
        Self::open(zone())
    }

    fn open(dir: TempDir) -> Self {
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

    fn restart(self) -> Self {
        let H { zone, dir, .. } = self;
        drop(zone);
        Self::open(dir)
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

    /// Logs in (with the HUD pack when `window`) and enters `arena`.
    fn join(&mut self, name: &str, window: bool, arena: &str) -> PlayerId {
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
        if window {
            let f = Frame::control(ExtMessage::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities::default(),
                packs: vec![PackEntry {
                    id: HUD_PACK.into(),
                    version: [1, 0, 0],
                    sha256: sha256(&HUD_ARCHIVE),
                }],
            }));
            self.send(p, &f.encode(Via::DATAGRAM).expect("encode"));
            self.tick(2);
        }
        self.go(p, arena);
        p
    }

    /// Sends `p` to `arena` in a ship, near the warden.
    fn go(&mut self, p: PlayerId, arena: &str) {
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: -3,
            arena: FixedStr::new(arena.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(20);
        let a = self.arena_of(p);
        assert!(npc::has_world(&self.zone, a), "{arena} has a world");
        self.at(p, NEAR);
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
        quest::status(&self.zone, self.arena_of(p)).expect("the arena runs quests")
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

    /// `p` alone kills the first living skiff.
    fn kill_skiff(&mut self, p: PlayerId) {
        let a = self.arena_of(p);
        let n = self.npcs(p, "skiff")[0];
        npc::with(&self.zone, |w| {
            w.arenas.get_mut(&a).expect("a world").world.hit(
                n,
                i64::from(p.0),
                None,
                "bullet",
                1000,
            )
        })
        .expect("loaded");
        self.tick(5);
        assert!(!self.npcs(p, "skiff").contains(&n), "skiff #{n} died");
    }

    /// `p` says `said` to the warden in a private message.
    fn talk(&mut self, p: PlayerId, said: &str) {
        let a = self.arena_of(p);
        let to = self
            .zone
            .players
            .iter()
            .find(|x| x.kind == ClientKind::Fake && x.name == "Warden" && x.arena == Some(a))
            .map(|x| x.id)
            .expect("the warden's body");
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

    /// `p` picks the warden's option `n` (from 1).
    fn pick(&mut self, p: PlayerId, n: usize) {
        self.talk(p, "hi");
        self.talk(p, &n.to_string());
        self.talk(p, "bye");
    }

    /// `p` types `?quest`.
    fn quest_cmd(&mut self, p: PlayerId) -> Vec<String> {
        self.got(p);
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: -1,
            text: b"?quest".to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(2);
        self.chats(p)
    }

    fn got(&mut self, p: PlayerId) -> Vec<Got> {
        self.lo
            .take(p)
            .into_iter()
            .filter_map(|(d, _)| match d.first() {
                Some(&s2c::kind::CHAT) => {
                    let c = S2CChat::decode(&d).expect("chat").0;
                    (c.kind != chat_type::PRIVATE)
                        .then(|| Got::Chat(String::from_utf8_lossy(&c.text).into_owned()))
                }
                Some(&ext::TYPE) => match Frame::decode(&d, Via::DATAGRAM).ok()?.message {
                    ExtMessage::Data(b) => match hud::decode(&b) {
                        Ok(Message::Quest(q)) => Some(Got::Quest(q)),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    fn chats(&mut self, p: PlayerId) -> Vec<String> {
        self.got(p)
            .into_iter()
            .filter_map(|g| match g {
                Got::Chat(t) => Some(t),
                Got::Quest(_) => None,
            })
            .collect()
    }

    fn trackers(&mut self, p: PlayerId) -> Vec<Option<Quest>> {
        self.got(p)
            .into_iter()
            .filter_map(|g| match g {
                Got::Quest(q) => Some(q),
                Got::Chat(_) => None,
            })
            .collect()
    }

    /// The world flags the store keeps, with their ends.
    fn flags(&self) -> Vec<(String, Option<i64>)> {
        persist::with_db(&self.zone, |db| {
            let mut q = db
                .prepare("SELECT flag, until FROM npc_world_flags ORDER BY flag")
                .expect("the table");
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .expect("read")
                .map(|r| r.expect("a row"))
                .collect()
        })
        .expect("persist")
    }
}

#[test]
fn a_quest_starts_from_dialogue_and_question_mark_quest_lists_it() {
    let mut h = H::new();
    let p = h.join("deck-hand", false, "harbour");
    assert_eq!(h.status(p).running, 0);
    assert_eq!(h.quest_cmd(p), vec!["You have no quest running."]);
    h.pick(p, 1);
    assert_eq!(h.status(p).running, 1, "the engine runs it");
    assert_eq!(h.quest_cmd(p), vec!["Skiff Sweep: Sink two skiffs."]);
}

#[test]
fn a_kill_goal_shows_on_the_hud_and_in_messages_and_completes() {
    let mut h = H::new();
    let w = h.join("lamp-wright", true, "harbour");
    let c = h.join("net-mender", false, "harbour");
    h.pick(w, 1);
    h.tick(15);
    let shown = h.trackers(w);
    let first = shown.last().cloned().flatten().expect("a tracker");
    assert_eq!(first.name, b"Skiff Sweep".to_vec());
    assert_eq!(first.stage, b"Sink two skiffs.".to_vec());
    assert_eq!(first.goals[0].count, Some((0, 2)));
    assert_eq!(first.goals[0].text, Some(b"Skiffs sunk".to_vec()));
    h.kill_skiff(w);
    h.tick(15);
    let after = h.trackers(w);
    let q = after.last().cloned().flatten().expect("an updated tracker");
    assert_eq!(q.goals[0].count, Some((1, 2)));
    assert!(!q.goals[0].done);
    h.kill_skiff(w);
    h.tick(15);
    assert_eq!(h.trackers(w).last(), Some(&None), "cleared at the end");
    assert_eq!(h.status(w).running, 0);
    // the classic client is told in messages
    h.got(c);
    h.pick(c, 1);
    let started = h.chats(c);
    assert!(
        started.contains(&"Skiff Sweep: started.".to_owned()),
        "{started:?}"
    );
    assert!(started.contains(&"Skiff Sweep: Sink two skiffs.".to_owned()));
    h.kill_skiff(c);
    assert!(
        h.chats(c)
            .contains(&"Skiff Sweep: Skiffs sunk: 1/2.".to_owned())
    );
    h.kill_skiff(c);
    let end = h.chats(c);
    assert!(
        end.contains(&"Skiff Sweep: Skiffs sunk: done.".to_owned()),
        "{end:?}"
    );
    assert!(end.contains(&"Skiff Sweep: complete.".to_owned()));
}

const COOLING: &str = "Skiff Sweep: not started: it is cooling down.";

#[test]
fn a_cooldown_is_kept_by_name_across_arenas_rejoins_and_a_restart() {
    let mut h = H::new();
    let p = h.join("rope-coiler", false, "harbour");
    h.pick(p, 1);
    h.kill_skiff(p);
    h.kill_skiff(p);
    assert!(h.chats(p).contains(&"Skiff Sweep: complete.".to_owned()));
    h.pick(p, 1);
    assert!(h.chats(p).contains(&COOLING.to_owned()));
    // another arena of the pack, and back
    h.go(p, "harbour2");
    h.got(p);
    h.pick(p, 1);
    assert!(h.chats(p).contains(&COOLING.to_owned()), "in another arena");
    h.go(p, "harbour");
    h.got(p);
    h.pick(p, 1);
    assert!(h.chats(p).contains(&COOLING.to_owned()), "back again");
    assert_eq!(h.status(p).running, 0);
    let mut h = h.restart();
    let p = h.join("rope-coiler", false, "harbour");
    h.got(p);
    h.pick(p, 1);
    assert!(h.chats(p).contains(&COOLING.to_owned()), "after a restart");
    assert_eq!(h.status(p).running, 0);
    // someone else may start it
    let q = h.join("sail-patcher", false, "harbour");
    h.pick(q, 1);
    assert_eq!(h.status(q).running, 1);
}

#[test]
fn a_timed_world_flag_lasts_across_a_restart_until_its_time_is_up() {
    let mut h = H::new();
    let p = h.join("tide-reader", false, "harbour");
    h.pick(p, 3);
    assert!(
        h.chats(p)
            .contains(&"Lantern Watch: not started: you don't meet its requirements.".to_owned())
    );
    h.pick(p, 2);
    let flags = h.flags();
    assert_eq!(flags.len(), 1, "{flags:?}");
    assert_eq!(flags[0].0, "high_tide");
    assert!(flags[0].1.is_some(), "with its end");
    h.pick(p, 3);
    assert!(h.chats(p).contains(&"Lantern Watch: complete.".to_owned()));
    let mut h = h.restart();
    let p = h.join("tide-reader", false, "harbour");
    assert_eq!(h.flags().len(), 1, "kept across the restart");
    h.got(p);
    h.pick(p, 3);
    let said = h.chats(p);
    assert!(
        said.contains(&"Lantern Watch: complete.".to_owned()),
        "the engine has it again: {said:?} {:?}",
        h.flags()
    );
    h.tick(40 * 100);
    assert!(h.flags().is_empty(), "its time is up");
    h.got(p);
    h.pick(p, 3);
    assert!(
        h.chats(p)
            .contains(&"Lantern Watch: not started: you don't meet its requirements.".to_owned())
    );
}

#[test]
fn an_npc_death_counts_once() {
    let mut h = H::new();
    let p = h.join("bilge-pump", true, "harbour");
    h.pick(p, 1);
    h.kill_skiff(p);
    h.tick(15);
    let q = h.trackers(p).last().cloned().flatten().expect("a tracker");
    assert_eq!(q.goals[1].text, Some(b"Skiffs lost".to_vec()));
    assert_eq!(q.goals[1].count, Some((1, 5)), "one death, counted once");
}

#[test]
fn an_arena_with_no_running_quest_is_fed_nothing() {
    let mut h = H::new();
    let p = h.join("dock-sweeper", false, "harbour");
    let idle = h.status(p);
    assert!(idle.subscribed.is_empty(), "{idle:?}");
    assert!(!idle.positions);
    // moving and a death feed nothing
    h.at(p, (8200, 8200));
    h.at(p, NEAR);
    h.kill_skiff(p);
    h.tick(50);
    assert_eq!(h.status(p).fed, idle.fed, "nothing fed");
    h.pick(p, 1);
    let running = h.status(p);
    assert_eq!(running.running, 1);
    assert!(running.positions);
    assert!(running.subscribed.contains(&"kill"));
    h.tick(10);
    assert!(h.status(p).fed > running.fed, "positions are fed");
    h.kill_skiff(p);
    h.kill_skiff(p);
    h.tick(2);
    let after = h.status(p);
    assert_eq!(after.running, 0);
    assert!(after.subscribed.is_empty() && !after.positions);
    h.tick(20);
    assert_eq!(h.status(p).fed, after.fed, "nothing fed again");
}
