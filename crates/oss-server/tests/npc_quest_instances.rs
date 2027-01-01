//! The quest host and several NPCs of one pack id (npc 0.20.0): each NPC
//! is reported with its own instance number, so a `near` on the id is near
//! the living ones only, and an `npc_hp` on the id reads the lowest health
//! among them. Every name, pack and map here is invented for the test.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_npc::engine::KillMode;
use oss_npc::quest::Trigger;
use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::position::C2SPosition;
use oss_proto::wire::FixedStr;
use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::npc::{self, quest};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const SHIPPED_DEFAULT_GROUP: &[u8] = include_bytes!("../../../zone/conf/groupdef.dir/default");

const DRONE: &str = r#"format = 1
id = "drone"
name = "Drone"
attitude = "neutral"
[stats]
hp = 100
ship = 5
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
"#;

/// Done by coming near a drone. No quest of the pack wants deaths.
const MEET: &str = r#"format = 1
id = "meet"
name = "Meet"
start = { on = "signal", name = "meet" }
[[stage]]
id = "go"
text = "Reach a drone."
goals = [ { id = "near", on = "near", npc = "drone", radius = 100 } ]
"#;

/// Done when the drones' health rises above a half.
const MEND: &str = r#"format = 1
id = "mend"
name = "Mend"
start = { on = "signal", name = "mend" }
[[stage]]
id = "go"
text = "Wait for the drones."
goals = [ { id = "up", on = "npc_hp", npc = "drone", above = 0.5 } ]
"#;

/// Fails after a second: done when the drones' health rises above a half.
const BRIEF: &str = r#"format = 1
id = "brief"
name = "Brief"
time_limit = 1
start = { on = "signal", name = "brief" }
[[stage]]
id = "go"
text = "Wait for the drones."
goals = [ { id = "up", on = "npc_hp", npc = "drone", above = 0.5 } ]
"#;

/// Done when the drones' health falls below a half.
const SAG: &str = r#"format = 1
id = "sag"
name = "Sag"
start = { on = "signal", name = "sag" }
[[stage]]
id = "go"
text = "Wear the drones down."
goals = [ { id = "down", on = "npc_hp", npc = "drone", below = 0.5 } ]
"#;

/// Done when a drone dies.
const DOWN: &str = r#"format = 1
id = "down"
name = "Down"
start = { on = "signal", name = "down" }
[[stage]]
id = "go"
text = "Bring a drone down."
goals = [ { id = "dead", on = "npc_death", npc = "drone" } ]
"#;

/// Where the arena spawns its two drones, in this order.
const FIRST: (i16, i16) = (8300, 8300);
const SECOND: (i16, i16) = (8900, 8300);
const AWAY: (i16, i16) = (8600, 8800);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A zone with arena `dock`: two drones, and a pack with `quests`, by
/// file name. `global` is added to the zone's `global.conf`.
fn zone(quests: &[(&str, &str)], global: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "oss-npc-quest-instances-{}-{nanos}-{n}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let p = "packs/dock.npcs/server";
    let arena = format!(
        "[General]\nMap = dock.lvl\n[Npc]\nPacks = packs/dock.npcs\n\
         Spawn1 = drone {} {}\nSpawn2 = drone {} {}\n",
        FIRST.0, FIRST.1, SECOND.0, SECOND.1
    );
    let mut files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            format!("[Chat]\nMessageReliable = 1\nFloodLimit = 0\n{global}").into_bytes(),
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
        (
            "maps/dock.lvl".into(),
            oss_formats::Level::default().to_bytes(),
        ),
        ("arenas/dock/arena.conf".into(), arena.into_bytes()),
        (format!("{p}/npcs/drone.npc.toml"), DRONE.into()),
    ];
    for (name, text) in quests {
        files.push((
            format!("{p}/quests/{name}.quest.toml"),
            text.as_bytes().to_vec(),
        ));
    }
    for (path, data) in files {
        let path = owned.0.join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, data).expect("write");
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
    fn new(quests: &[(&str, &str)]) -> Self {
        Self::with_global(quests, "")
    }

    fn with_global(quests: &[(&str, &str)], global: &str) -> Self {
        let dir = zone(quests, global);
        let mut modules: Vec<&'static str> = DEFAULT_MODULES.to_vec();
        modules.extend(["fake", "npc", "rpg"]);
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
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

    fn join(&mut self, name: &str) -> PlayerId {
        let p = oss_server::modules::core::new_connection(&mut self.zone, ClientKind::Vie, None)
            .expect("slot");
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
            arena_type: -3,
            arena: FixedStr::new(b"dock"),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(20);
        assert!(npc::has_world(&self.zone, self.arena_of(p)), "a world");
        self.at(p, AWAY);
        p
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

    fn running(&self, a: ArenaId) -> usize {
        quest::status(&self.zone, a)
            .expect("the arena runs quests")
            .running
    }

    fn start(&mut self, a: ArenaId, p: PlayerId, quest: &str) {
        let pid = i64::from(p.0);
        let quest = quest.to_owned();
        quest::fire(&mut self.zone, a, Trigger::StartQuest { pid, quest });
        self.tick(2);
    }

    /// The living drones of arena `a`, by index, with where each is.
    fn drones(&self, a: ArenaId) -> BTreeMap<usize, (i64, i64)> {
        npc::with(&self.zone, |w| {
            w.arenas.get(&a).map(|st| {
                st.world
                    .run(|eng| eng.summary())
                    .expect("the world is free")
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|x| x["alive"].as_bool() == Some(true) && x["id"] == "drone")
                    .filter_map(|x| {
                        let n = usize::try_from(x["npc"].as_u64()?).ok()?;
                        Some((n, (x["x"].as_i64()?, x["y"].as_i64()?)))
                    })
                    .collect()
            })
        })
        .flatten()
        .unwrap_or_default()
    }

    /// The drone of arena `a` standing nearest `at`.
    fn drone_at(&self, a: ArenaId, at: (i16, i16)) -> usize {
        let at = (i64::from(at.0), i64::from(at.1));
        let all = self.drones(a);
        let d = |p: (i64, i64)| (p.0 - at.0).pow(2) + (p.1 - at.1).pow(2);
        *all.iter()
            .min_by_key(|&(_, &p)| d(p))
            .map(|(n, _)| n)
            .expect("a drone")
    }

    fn world(&mut self, a: ArenaId, f: impl FnOnce(&mut oss_npc::engine::World)) {
        npc::with(&self.zone, |w| {
            w.arenas
                .get(&a)
                .expect("a world")
                .world
                .run(f)
                .expect("the world is free");
        })
        .expect("loaded");
        self.tick(5);
    }

    /// Despawns NPC `n` of arena `a`, as `?npc despawn` does.
    fn despawn(&mut self, a: ArenaId, n: usize) {
        let mut npcs = npc::take(&self.zone).expect("loaded");
        let st = npcs.arenas.get_mut(&a).expect("a world");
        npc::world::despawn(&mut self.zone, a, st, n);
        npc::put(&mut self.zone, npcs);
        self.tick(5);
    }
}

#[test]
fn a_near_on_an_id_is_near_its_living_npcs_only() {
    // no quest reads the drones' health, so a death alone ends a drone's
    // part in the near
    let mut h = H::new(&[("meet", MEET)]);
    let p = h.join("dock-hand");
    let a = h.arena_of(p);
    assert_eq!(h.drones(a).len(), 2);
    h.start(a, p, "meet");
    assert_eq!(h.running(a), 1);
    // the drone spawned last dies with no killer, while no quest wants
    // deaths: its place no longer counts
    let second = h.drone_at(a, SECOND);
    h.world(a, |w| w.kill(second, None, KillMode::NoRewards));
    assert_eq!(h.drones(a).len(), 1);
    h.at(p, SECOND);
    assert_eq!(h.running(a), 1, "not near a dead drone");
    // the other drone, never moved since its spawn, still counts
    h.at(p, AWAY);
    h.at(p, FIRST);
    assert_eq!(h.running(a), 0, "near a living drone");
}

#[test]
fn a_drone_spawned_again_is_a_new_npc_to_a_near() {
    let mut h = H::new(&[("meet", MEET)]);
    let p = h.join("dock-hand");
    let a = h.arena_of(p);
    let first = h.drone_at(a, FIRST);
    let second = h.drone_at(a, SECOND);
    h.world(a, |w| {
        w.kill(first, None, KillMode::NoRewards);
        w.kill(second, None, KillMode::NoRewards);
    });
    assert!(h.drones(a).is_empty());
    // a drone again, elsewhere: its own number, alive
    h.world(a, |w| {
        w.spawn("drone", (8600, 8300), BTreeMap::new())
            .expect("spawned");
    });
    h.start(a, p, "meet");
    assert_eq!(h.running(a), 1);
    for gone in [FIRST, SECOND] {
        h.at(p, gone);
        assert_eq!(h.running(a), 1, "not near where a drone died");
    }
    h.at(p, (8600, 8300));
    assert_eq!(h.running(a), 0, "near the new drone");
}

#[test]
fn an_npc_hp_on_an_id_reads_the_lowest_health_of_its_npcs() {
    let mut h = H::new(&[("mend", MEND)]);
    let p = h.join("dock-hand");
    let a = h.arena_of(p);
    h.start(a, p, "mend");
    assert_eq!(h.running(a), 1);
    let first = h.drone_at(a, FIRST);
    let second = h.drone_at(a, SECOND);
    let pid = i64::from(p.0);
    // one drone falls to 0.4; then the other is grazed, to 0.9: the lowest
    // health stays 0.4, so the health doesn't rise above a half (were the
    // drones one NPC, it would cross from 0.4 to 0.9)
    h.world(a, |w| {
        w.hit(first, pid, None, "bullet", 60);
    });
    h.world(a, |w| {
        w.hit(second, pid, None, "bullet", 10);
    });
    assert_eq!(h.running(a), 1, "the lowest is 0.4");
}

#[test]
fn a_near_on_an_id_is_near_any_of_its_living_npcs() {
    // each drone's place meets the near, not only the one last reported
    for place in [FIRST, SECOND] {
        let mut h = H::new(&[("meet", MEET)]);
        let p = h.join("dock-hand");
        let a = h.arena_of(p);
        assert_eq!(h.drones(a).len(), 2);
        h.start(a, p, "meet");
        assert_eq!(h.running(a), 1);
        h.at(p, place);
        assert_eq!(h.running(a), 0, "near the drone at {place:?}");
    }
}

#[test]
fn a_drone_removed_at_its_spawn_is_no_npc_to_a_near() {
    // room for one drone's fake player: the second is removed as it spawns
    let mut h = H::with_global(&[("meet", MEET)], "[Npc]\nMaxNpcFake = 1\n");
    let p = h.join("dock-hand");
    let a = h.arena_of(p);
    h.tick(300);
    assert_eq!(h.drones(a).len(), 1, "one drone kept");
    let kept = h.drones(a).into_values().next().expect("a drone");
    let (kept, removed) = if kept == (i64::from(FIRST.0), i64::from(FIRST.1)) {
        (FIRST, SECOND)
    } else {
        (SECOND, FIRST)
    };
    h.start(a, p, "meet");
    assert_eq!(h.running(a), 1);
    h.at(p, removed);
    assert_eq!(h.running(a), 1, "not near where a drone was removed");
    h.at(p, AWAY);
    h.at(p, kept);
    assert_eq!(h.running(a), 0, "near the kept drone");
}

#[test]
fn a_reset_drone_no_longer_holds_its_ids_health_down() {
    let mut h = H::new(&[("mend", MEND)]);
    let p = h.join("dock-hand");
    let a = h.arena_of(p);
    h.start(a, p, "mend");
    let first = h.drone_at(a, FIRST);
    let pid = i64::from(p.0);
    h.world(a, |w| w.hit(first, pid, None, "bullet", 60));
    assert_eq!(h.running(a), 1, "the lowest is 0.4");
    // a reset gives the drone its full health back, with no heal: the
    // lowest is full again, crossing above a half
    h.world(a, |w| w.reset(first));
    assert_eq!(h.running(a), 0, "the lowest rose above a half");
}

#[test]
fn a_drone_healed_while_no_quest_reads_health_no_longer_holds_it_down() {
    let mut h = H::new(&[("brief", BRIEF), ("sag", SAG)]);
    let p = h.join("dock-hand");
    let a = h.arena_of(p);
    let first = h.drone_at(a, FIRST);
    let second = h.drone_at(a, SECOND);
    let pid = i64::from(p.0);
    // read while Brief runs: one drone at 0.4
    h.start(a, p, "brief");
    h.world(a, |w| w.hit(first, pid, None, "bullet", 60));
    h.tick(150);
    assert_eq!(h.running(a), 0, "Brief ran out of time");
    // healed while no quest reads health
    h.world(a, |w| w.heal(first, 60));
    // Sag then sees the other drone fall to 0.45: the lowest falls below a
    // half (from the healed drone's full health, not its old 0.4)
    h.start(a, p, "sag");
    assert_eq!(h.running(a), 1);
    h.world(a, |w| w.hit(second, pid, None, "bullet", 55));
    assert_eq!(h.running(a), 0, "the lowest fell below a half");
}

#[test]
fn a_despawned_drone_is_no_npc_to_an_npc_hp() {
    let mut h = H::new(&[("mend", MEND)]);
    let p = h.join("dock-hand");
    let a = h.arena_of(p);
    h.start(a, p, "mend");
    let first = h.drone_at(a, FIRST);
    let second = h.drone_at(a, SECOND);
    let pid = i64::from(p.0);
    h.world(a, |w| w.hit(first, pid, None, "bullet", 60));
    h.world(a, |w| w.hit(second, pid, None, "bullet", 55));
    assert_eq!(h.running(a), 1, "the lowest is 0.4");
    // the damaged drone leaves without dying: no death, and its 0.4 is no
    // longer read, so the lowest is the other's 0.45
    h.despawn(a, first);
    assert_eq!(h.drones(a).len(), 1);
    assert_eq!(h.running(a), 1, "gone crosses nothing");
    h.world(a, |w| w.heal(second, 10));
    assert_eq!(h.running(a), 0, "the lowest rose above a half");
}

#[test]
fn a_despawned_drone_is_no_npc_to_a_near() {
    let mut h = H::new(&[("meet", MEET)]);
    let p = h.join("dock-hand");
    let a = h.arena_of(p);
    let first = h.drone_at(a, FIRST);
    let pid = i64::from(p.0);
    h.start(a, p, "meet");
    h.world(a, |w| w.hit(first, pid, None, "bullet", 60));
    h.despawn(a, first);
    assert_eq!(h.running(a), 1);
    h.at(p, FIRST);
    assert_eq!(h.running(a), 1, "not near where a drone was despawned");
    h.at(p, AWAY);
    h.at(p, SECOND);
    assert_eq!(h.running(a), 0, "near the drone still there");
}

#[test]
fn a_despawned_drone_is_no_death() {
    let mut h = H::new(&[("down", DOWN)]);
    let p = h.join("dock-hand");
    let a = h.arena_of(p);
    let first = h.drone_at(a, FIRST);
    let second = h.drone_at(a, SECOND);
    h.start(a, p, "down");
    h.despawn(a, first);
    assert_eq!(h.running(a), 1, "a despawn is no death");
    h.world(a, |w| w.kill(second, None, KillMode::NoRewards));
    assert_eq!(h.running(a), 0, "a death is");
}
