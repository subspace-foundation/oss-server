//! The RPG layer (`oss_server::modules::npc::rpg`, module `rpg`): kill and
//! dialogue experience land in the player's record for the arena's pack and
//! show on the HUD as `HUD_PROGRESS`, a level-up comes at the curve's
//! boundary (in a chat message for a classic client), the kill falloff
//! reads the stored level, flags and standing are kept, everything lasts
//! across a restart, a pack's `progress` scope keeps it zone-wide or per
//! arena group, fake players earn nothing, and a record stops at 4 KiB.
//! A kill's loot is paid through the zone's ledger and shown as
//! `HUD_LOOT`, or in a chat line to a classic client. Staff reset a pack's
//! progress with `?npc resetprogress`, and the standard settings reach the
//! world.
//! Every name, pack and map here is invented for the test.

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
use oss_server::lua::hud::{self, Loot, LootKind, LootRow, Message, Progress, Reason};
use oss_server::lua::ledger::Store;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::bots::BotMark;
use oss_server::modules::core as core_mod;
use oss_server::modules::npc::dialogue::Progression;
use oss_server::modules::npc::store::{self, MAX_RECORD, MAX_XP};
use oss_server::modules::npc::world;
use oss_server::modules::stats::{Stats, stat};
use oss_server::modules::{arenaman, items, persist};
use oss_server::modules::{npc, pack_archive};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId, Ship};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const HUD_PACK: &str = "example.rpg-hud";

static HUD_ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(HUD_PACK, "1.0.0", "game_hud = \"0.3.0\"", &[]));

/// Level 1, 100 health, a reward of 60 experience.
const DRONE: &str = r#"format = 1
id = "drone"
name = "Drone"
attitude = "neutral"
[stats]
hp = 100
ship = 3
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
[rewards]
xp = 60
"#;

/// Level 2 and no reward of its own: 20 experience, less for players above
/// level 2.
const HULK: &str = r#"format = 1
id = "hulk"
name = "Hulk"
level = 2
attitude = "neutral"
[stats]
hp = 100
ship = 4
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
"#;

/// Sure drops of every kind, a rolled one never won, and 10 experience.
const CACHE: &str = r#"format = 1
id = "cache"
name = "Cache"
attitude = "neutral"
[stats]
hp = 100
ship = 6
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
[rewards]
xp = 10
drops = [
  { points = 30 },
  { credits = 25 },
  { item = "lamp_oil", count = 2 },
  { item = "brass_key", chance = 0.0 },
]
"#;

/// More drops than `HUD_LOOT` carries, all sure, and experience.
const HOARD: &str = r#"format = 1
id = "hoard"
name = "Hoard"
attitude = "neutral"
[stats]
hp = 100
ship = 7
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
[rewards]
xp = 5
drops = [
  { points = 1 }, { points = 2 }, { points = 3 }, { points = 4 }, { points = 5 },
  { points = 6 }, { points = 7 }, { points = 8 }, { points = 9 },
]
"#;

/// Hostile and still: with a target, it rings every second at the normal
/// rate.
const BELL: &str = r#"format = 1
id = "bell"
name = "Bell"
attitude = "hostile"
[stats]
hp = 100
ship = 8
[behaviour]
initial = "i"
aggro_radius = 2000
states = [ { id = "i", kind = "idle" } ]
[[skill]]
id = "ring"
cooldown_ms = 1000
steps = [ { at_ms = 0, do = "say", text = "Ring!", to = "arena" } ]
"#;

const KEEPER: &str = r#"format = 1
id = "keeper"
name = "Keeper"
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
text = "Mind the lamp."
options = [
  { text = "Light the lamp.", do = "set_flag", arg = "lamp", go = "s" },
  { text = "The lamp is lit.", go = "s", if = "flag:lamp", else_text = "[Dark]" },
  { text = "Well met.", do = "give_xp", amount = 40, go = "s" },
]
"#;

const ENVOY: &str = r#"format = 1
id = "envoy"
name = "Envoy"
attitude = "friendly"
faction = "dock"
[stats]
hp = 500
ship = 5
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
[dialogue]
start = "s"
[[dialogue.node]]
id = "s"
text = "The dock remembers its friends."
options = [
  { text = "I'll put in a word.", do = "standing", arg = "dock", amount = 20, go = "s" },
  { text = "Friend of the dock.", go = "s", if = "standing:dock >= 20", else_text = "[Friend]" },
  { text = "I'll run the errand.", do = "start_quest", arg = "errand", go = "s" },
  { text = "Back from the errand.", go = "s", if = "quest:errand = active", else_text = "[Errand]" },
]
"#;

/// Where the NPCs stand, and where a player stays to talk to them.
const SPAWNS: &str = "Spawn1 = drone 8192 8192\nSpawn2 = drone 8300 8192\n\
Spawn3 = hulk 8192 8300\nSpawn6 = hulk 8300 8300\nSpawn4 = keeper 8100 8100\nSpawn5 = envoy 8150 8100\n\
Spawn11 = hoard 8600 8600\nSpawn7 = cache 8400 8400\nSpawn8 = cache 8450 8400\nSpawn9 = cache 8500 8400\nSpawn10 = cache 8550 8400\n";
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

/// A zone whose arenas `arenas` (by base name) all run the pack
/// `packs/dock.npcs`, whose
/// `feature.toml` is `feature` (none if `None`).
fn zone(arenas: &[&str], feature: Option<&str>) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-npc-rpg-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let global = format!(
        "[Chat]\nMessageReliable = 1\nFloodLimit = 0\n[Packs]\nOptional = {HUD_PACK} 1.0.0\n\
         [Rpg]\nXpFirst = 100\nXpGrowth = 120\nMaxLevel = 10\n\
         [Items]\nStartMoney = 100\nCategory1 = Salvage\n\
         [Item1]\nName = Lamp Oil\nKey = lamp_oil\nCategory = 1\nBuy = 5\nSell = 1\nShips = all\nMax = 5\n\
         [Item2]\nName = Brass Key\nKey = brass_key\nCategory = 1\nBuy = 5\nSell = 1\nShips = all\nMax = 1\n"
    );
    let arena = arena_conf("packs/dock.npcs").into_bytes();
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("conf/global.conf".into(), global.into_bytes()),
        // staff groups need a checked password
        (
            "conf/passwd.conf".into(),
            format!(
                "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[Users]\nharbour-master = {}\n",
                oss_server::modules::auth_file::hash_password("harbour-master", "x")
            )
            .into_bytes(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_go = 1\ncmd_npc = 1\n[smod]\ncmd_go = 1\ncmd_npc = 1\nmanagenpcs\n"
                .to_vec(),
        ),
        (
            "conf/staff.conf".into(),
            b"[(global)]\nharbour-master = smod\n".to_vec(),
        ),
        (
            "maps/rpg.lvl".into(),
            oss_formats::Level::default().to_bytes(),
        ),
        (format!("packs/{HUD_PACK}-1.0.0.zip"), HUD_ARCHIVE.clone()),
        (
            "packs/dock.npcs/server/npcs/drone.npc.toml".into(),
            DRONE.into(),
        ),
        (
            "packs/dock.npcs/server/npcs/hulk.npc.toml".into(),
            HULK.into(),
        ),
        (
            "packs/dock.npcs/server/npcs/keeper.npc.toml".into(),
            KEEPER.into(),
        ),
        (
            "packs/dock.npcs/server/npcs/envoy.npc.toml".into(),
            ENVOY.into(),
        ),
        (
            "packs/dock.npcs/server/npcs/cache.npc.toml".into(),
            CACHE.into(),
        ),
        (
            "packs/dock.npcs/server/npcs/hoard.npc.toml".into(),
            HOARD.into(),
        ),
        (
            "packs/dock.npcs/server/npcs/bell.npc.toml".into(),
            BELL.into(),
        ),
        // a second pack, for an arena that changes to it
        (
            "packs/quay.npcs/server/npcs/drone.npc.toml".into(),
            DRONE.into(),
        ),
    ];
    // an arena reads the config of its base name
    for a in arenas {
        let base = a.trim_end_matches(|c: char| c.is_ascii_digit());
        files.push((format!("arenas/{base}/arena.conf"), arena.clone()));
    }
    if let Some(f) = feature {
        files.push(("packs/dock.npcs/feature.toml".into(), f.into()));
    }
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

/// An arena's config, running the pack in `pack`, with the ledger.
fn arena_conf(pack: &str) -> String {
    let spawns = if pack.ends_with("dock.npcs") {
        SPAWNS
    } else {
        "Spawn1 = drone 8192 8192\n"
    };
    format!(
        "[General]\nMap = rpg.lvl\n[Modules]\nAttachModules = items\n[Npc]\nPacks = {pack}\n{spawns}"
    )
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
    Chat(u8, String),
    Progress(Progress),
    Loot(Loot),
}

impl H {
    fn new(arenas: &[&str], feature: Option<&str>) -> Self {
        Self::open(zone(arenas, feature))
    }

    /// Runs a zone in `dir`, as after a restart.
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

    /// Stops this zone and runs another in its directory.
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

    /// Logs in (with the HUD pack when `window`) and enters `arena` in a
    /// ship, near the keeper; what was sent so far is left to [`H::got`].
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
        if window {
            assert!(
                hud::npc_pack(&self.zone, p).is_some(),
                "{name} holds the HUD"
            );
        }
        p
    }

    /// Sends `p` to `arena` in a ship, near the keeper.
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
        assert!(
            npc::has_world(&self.zone, a),
            "{arena}: {:?}",
            world::build(&self.zone, a).err()
        );
        let mut buf = Vec::new();
        C2SPosition {
            x: NEAR.0,
            y: NEAR.1,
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

    fn prog(&self) -> std::sync::Arc<dyn Progression> {
        self.zone
            .iface::<dyn Progression>()
            .expect("the rpg module provides it")
    }

    fn level(&self, p: PlayerId) -> i64 {
        self.prog().level(&self.zone, p)
    }

    fn give(&mut self, p: PlayerId, amount: i64) {
        let prog = self.prog();
        prog.give_xp(&mut self.zone, p, amount, "dialogue");
        self.lo.collect(&mut self.zone);
    }

    /// The living NPCs of `id` in `p`'s arena, by number.
    fn npcs(&self, p: PlayerId, id: &str) -> Vec<usize> {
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
                    .filter_map(|x| x["npc"].as_u64())
                    .map(|n| n as usize)
                    .collect()
            })
        })
        .flatten()
        .unwrap_or_default()
    }

    /// `p`'s shot hitting NPC `n` for `damage`, as the weapon tap reports
    /// it; the next tick sees it.
    fn hit(&mut self, p: PlayerId, n: usize, damage: i64) {
        let a = self.arena_of(p);
        npc::with(&self.zone, |w| {
            w.arenas
                .get_mut(&a)
                .expect("a world")
                .world
                .run(|eng| eng.hit(n, i64::from(p.0), None, "bullet", damage))
        })
        .expect("loaded");
    }

    /// `p` alone kills the first living `id`.
    fn kill(&mut self, p: PlayerId, id: &str) {
        let n = self.npcs(p, id)[0];
        self.hit(p, n, 1000);
        self.tick(3);
        assert!(!self.npcs(p, id).contains(&n), "{id} #{n} died");
    }

    /// Picks option `n` of the NPC named `name` in private messages.
    fn talk(&mut self, p: PlayerId, name: &str, said: &str) -> Vec<String> {
        let to = self.body_near(p, name);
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
        self.got(p)
            .into_iter()
            .filter_map(|g| match g {
                Got::Chat(chat_type::PRIVATE, t) => Some(t),
                _ => None,
            })
            .collect()
    }

    fn body(&self, name: &str) -> PlayerId {
        self.zone
            .players
            .iter()
            .find(|p| p.kind == ClientKind::Fake && p.name == name)
            .map(|p| p.id)
            .expect("the NPC's body")
    }

    /// The body of the NPC named `name` in `p`'s arena.
    fn body_near(&self, p: PlayerId, name: &str) -> PlayerId {
        let a = self.arena_of(p);
        self.zone
            .players
            .iter()
            .find(|x| x.kind == ClientKind::Fake && x.name == name && x.arena == Some(a))
            .map(|x| x.id)
            .expect("the NPC's body in the arena")
    }

    /// What `p` was sent since the last call.
    fn got(&mut self, p: PlayerId) -> Vec<Got> {
        self.lo
            .take(p)
            .into_iter()
            .filter_map(|(d, _)| match d.first() {
                Some(&s2c::kind::CHAT) => {
                    let c = S2CChat::decode(&d).expect("chat").0;
                    Some(Got::Chat(
                        c.kind,
                        String::from_utf8_lossy(&c.text).into_owned(),
                    ))
                }
                Some(&ext::TYPE) => match Frame::decode(&d, Via::DATAGRAM).ok()?.message {
                    ExtMessage::Data(b) => match hud::decode(&b) {
                        Ok(Message::Progress(pr)) => Some(Got::Progress(pr)),
                        Ok(Message::Loot(l)) => Some(Got::Loot(l)),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    fn progress(&mut self, p: PlayerId) -> Vec<Progress> {
        self.got(p)
            .into_iter()
            .filter_map(|g| match g {
                Got::Progress(pr) => Some(pr),
                _ => None,
            })
            .collect()
    }

    fn loot(&mut self, p: PlayerId) -> Vec<Loot> {
        self.got(p)
            .into_iter()
            .filter_map(|g| match g {
                Got::Loot(l) => Some(l),
                _ => None,
            })
            .collect()
    }

    fn chats(&mut self, p: PlayerId) -> Vec<String> {
        self.got(p)
            .into_iter()
            .filter_map(|g| match g {
                Got::Chat(_, t) => Some(t),
                _ => None,
            })
            .collect()
    }

    /// `p` types `?npc <args>`; returns what they were told.
    fn npc_cmd(&mut self, p: PlayerId, args: &str) -> Vec<String> {
        self.got(p);
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: -1,
            text: format!("?npc {args}").into_bytes(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(2);
        self.chats(p)
    }

    /// How many records the store holds.
    fn records(&self) -> i64 {
        persist::with_db(&self.zone, |db| {
            db.query_row("SELECT COUNT(*) FROM npc_progress", [], |r| r.get(0))
        })
        .expect("persist")
        .expect("counted")
    }

    fn points(&self, p: PlayerId) -> i32 {
        self.zone
            .iface::<dyn Stats>()
            .expect("stats")
            .get(&self.zone, p, stat::FLAG_POINTS)
    }

    fn money(&self, p: PlayerId) -> u32 {
        items::money(&self.zone, p).expect("a wallet")
    }

    /// `p`'s `key` in the ledger, over every hull.
    fn held(&self, p: PlayerId, key: &str) -> u16 {
        items::accounts(&self.zone)
            .and_then(|a| a.borrow().purse(p.0))
            .map_or(0, |purse| {
                purse.hulls.iter().filter_map(|h| h.get(key)).sum()
            })
    }
}

fn shown(level: u8, xp: u32, xp_next: u32, gain: u32, reason: Reason, level_up: bool) -> Progress {
    Progress {
        track: b"dock.npcs".to_vec(),
        level,
        xp,
        xp_next,
        gain,
        reason,
        level_up,
    }
}

#[test]
fn kills_show_on_the_hud_and_level_up_at_the_curve_boundary() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", true, "rpg1");
    // entering shows the track with nothing gained
    assert_eq!(
        h.progress(p),
        vec![shown(1, 0, 100, 0, Reason::None, false)]
    );
    h.kill(p, "drone");
    assert_eq!(
        h.progress(p),
        vec![shown(1, 60, 100, 60, Reason::Kill, false)]
    );
    assert_eq!(h.level(p), 1);
    // 120 passes level 2's start at 100; level 2 to 3 takes 120
    h.kill(p, "drone");
    assert_eq!(
        h.progress(p),
        vec![shown(2, 20, 120, 60, Reason::Kill, true)]
    );
    assert_eq!(h.level(p), 2);
    // one short of level 3's start at 220, then on it
    h.give(p, 99);
    assert_eq!(
        h.progress(p),
        vec![shown(2, 119, 120, 99, Reason::Dialogue, false)]
    );
    h.give(p, 1);
    assert_eq!(
        h.progress(p),
        vec![shown(3, 0, 144, 1, Reason::Dialogue, true)]
    );
}

#[test]
fn contributors_share_a_kill_with_the_group_bonus() {
    let mut h = H::new(&["rpg1"], None);
    let a = h.join("lamp-pilot", true, "rpg1");
    let b = h.join("dock-pilot", true, "rpg1");
    h.got(a);
    h.got(b);
    let n = h.npcs(a, "drone")[0];
    h.hit(a, n, 50);
    h.hit(b, n, 50);
    h.tick(3);
    // 60 × a half share × 1.1 for one other contributor
    for p in [a, b] {
        assert_eq!(
            h.progress(p),
            vec![shown(1, 33, 100, 33, Reason::Kill, false)]
        );
    }
}

#[test]
fn a_contributor_who_went_into_spectator_mode_gets_no_share() {
    let mut h = H::new(&["rpg1"], None);
    let a = h.join("lamp-pilot", true, "rpg1");
    let b = h.join("dock-pilot", true, "rpg1");
    h.got(a);
    h.got(b);
    let n = h.npcs(a, "drone")[0];
    // a drone has 100 hp: neither hit kills it
    h.hit(a, n, 20);
    h.hit(b, n, 20);
    h.tick(1);
    h.zone.players.get_mut(b).expect("b").ship = Ship(8);
    h.tick(1);
    h.hit(a, n, 1000);
    h.tick(3);
    assert!(!h.npcs(a, "drone").contains(&n), "died");
    assert_eq!(h.progress(b), vec![], "the spectator gets no share");
    assert!(
        h.progress(a).iter().any(|p| p.reason == Reason::Kill),
        "the player on a ship is paid"
    );
}

#[test]
fn a_spectator_back_in_the_fight_gets_their_share_again() {
    let mut h = H::new(&["rpg1"], None);
    let a = h.join("lamp-pilot", true, "rpg1");
    let b = h.join("dock-pilot", true, "rpg1");
    h.got(a);
    h.got(b);
    let n = h.npcs(a, "drone")[0];
    // a drone has 100 hp: neither hit kills it
    h.hit(a, n, 20);
    h.hit(b, n, 20);
    h.tick(1);
    h.zone.players.get_mut(b).expect("b").ship = Ship(8);
    h.tick(1);
    h.zone.players.get_mut(b).expect("b").ship = Ship(0);
    h.tick(1);
    h.hit(b, n, 10);
    h.tick(1);
    h.hit(a, n, 1000);
    h.tick(3);
    assert!(!h.npcs(a, "drone").contains(&n), "died");
    for p in [a, b] {
        assert!(
            h.progress(p).iter().any(|pr| pr.reason == Reason::Kill),
            "both paid"
        );
    }
}

/// A contributor who leaves the arena and comes back forfeits their share
/// of an NPC they hit before, unless they hit it again; then their loot
/// window shows the share of all their damage, which is what the engine
/// pays on.
fn a_leaver_back(hits_again: bool) {
    let mut h = H::new(&["rpg1", "dock1"], None);
    let a = h.join("lamp-pilot", true, "rpg1");
    let b = h.join("dock-pilot", true, "rpg1");
    let n = h.npcs(a, "cache")[0];
    // a cache has 100 hp: neither hit kills it
    h.hit(a, n, 20);
    h.hit(b, n, 20);
    h.tick(1);
    h.go(b, "dock1");
    h.go(b, "rpg1");
    h.got(a);
    h.got(b);
    if hits_again {
        h.hit(b, n, 10);
        h.tick(1);
    }
    h.hit(a, n, 1000);
    h.tick(3);
    assert!(!h.npcs(a, "cache").contains(&n), "died");
    let lb = h.loot(b);
    if hits_again {
        assert_eq!(lb.len(), 1, "{lb:?}");
        // the tally counts each hit as reported: b's 20 before leaving and
        // 10 after, of the 1050 dealt (without the 20, 10 of 1030: 97)
        assert_eq!(lb[0].share, 285, "all of b's damage counts");
    } else {
        assert_eq!(lb, vec![], "no share without hitting it again");
    }
    assert_eq!(h.loot(a).len(), 1, "a is paid");
}

/// A player who went away without hurting the cache marks nothing: a
/// player given their id (here, the same slot under another name) hits,
/// kills and is paid.
fn the_next_on_an_id_is_paid(spectate: bool) {
    let mut h = H::new(&["rpg1", "dock1"], None);
    let a = h.join("lamp-pilot", true, "rpg1");
    let b = h.join("dock-pilot", true, "rpg1");
    let n = h.npcs(a, "cache")[0];
    h.hit(a, n, 20);
    h.tick(1);
    if spectate {
        h.zone.players.get_mut(b).expect("b").ship = Ship(8);
        h.tick(1);
        h.zone.players.get_mut(b).expect("b").ship = Ship(0);
        h.tick(1);
    } else {
        h.go(b, "dock1");
        h.go(b, "rpg1");
    }
    // another player now holds b's id
    h.zone.players.get_mut(b).expect("b").name = "quay-pilot".into();
    h.got(b);
    h.hit(b, n, 1000);
    h.tick(3);
    assert!(!h.npcs(a, "cache").contains(&n), "died");
    assert_eq!(h.loot(b).len(), 1, "the next on the id is paid");
}

#[test]
fn the_next_on_the_id_of_a_passer_by_is_paid() {
    the_next_on_an_id_is_paid(false);
}

#[test]
fn the_next_on_the_id_of_a_watcher_is_paid() {
    the_next_on_an_id_is_paid(true);
}

#[test]
fn a_leaver_back_without_hitting_gets_no_share() {
    a_leaver_back(false);
}

#[test]
fn a_leaver_back_in_the_fight_gets_the_share_of_all_their_damage() {
    a_leaver_back(true);
}

#[test]
fn the_kill_falloff_reads_the_stored_level() {
    let mut h = H::new(&["rpg1"], None);
    let low = h.join("lamp-pilot", true, "rpg1");
    let high = h.join("dock-pilot", true, "rpg1");
    // level 4 starts at 100 + 120 + 144
    h.give(high, 364);
    assert_eq!(h.level(high), 4);
    h.tick(2);
    h.got(low);
    h.got(high);
    h.kill(low, "hulk");
    // 10 × the hulk's level 2
    assert_eq!(h.progress(low)[0].gain, 20);
    h.kill(high, "hulk");
    // two levels above it: 20 × (1 − 0.18), in whole experience
    assert_eq!(h.progress(high)[0].gain, 16);
}

#[test]
fn a_classic_player_hears_of_a_level_up_in_a_chat_message() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", false, "rpg1");
    let other = h.join("dock-pilot", false, "rpg1");
    h.got(p);
    h.got(other);
    h.give(p, 99);
    assert!(h.got(p).is_empty(), "no word below the boundary");
    h.give(p, 1);
    assert_eq!(
        h.got(p),
        vec![Got::Chat(
            chat_type::ARENA,
            "You reached level 2 in dock.npcs.".into()
        )]
    );
    assert!(h.got(other).is_empty(), "to that player alone");
}

#[test]
fn experience_flags_and_standing_last_across_a_restart() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", false, "rpg1");
    h.got(p);
    assert!(
        h.talk(p, "Keeper", "hi")
            .iter()
            .any(|l| l.contains("[Dark]"))
    );
    h.talk(p, "Keeper", "1");
    // the dialogue's own experience
    h.talk(p, "Keeper", "3");
    h.talk(p, "Keeper", "bye");
    assert!(
        h.talk(p, "Envoy", "hi")
            .iter()
            .any(|l| l.contains("[Friend]"))
    );
    h.talk(p, "Envoy", "1");
    h.talk(p, "Envoy", "bye");
    h.give(p, 70);
    assert_eq!(h.level(p), 2);
    let mut h = h.restart();
    // the name is the same player in any case
    // (as a classic client, to talk in private messages; the HUD's refresh
    // after a restart is the arena test's)
    let p = h.join("Lamp-Pilot", false, "rpg1");
    assert_eq!(h.level(p), 2);
    h.got(p);
    h.give(p, 110);
    // 110 + 10 into level 2 passes its 120
    assert_eq!(h.level(p), 3);
    let keeper = h.talk(p, "Keeper", "hi");
    assert!(
        keeper.iter().any(|l| l.starts_with("2. The lamp")),
        "{keeper:?}"
    );
    assert!(!keeper.iter().any(|l| l.contains("[Dark]")), "{keeper:?}");
    h.talk(p, "Keeper", "bye");
    let envoy = h.talk(p, "Envoy", "hi");
    assert!(
        envoy.iter().any(|l| l.starts_with("2. Friend")),
        "{envoy:?}"
    );
    assert!(!envoy.iter().any(|l| l.contains("[Friend]")), "{envoy:?}");
}

#[test]
fn a_zone_pack_shares_progress_between_arena_groups() {
    for feature in [
        None,
        Some("progress = \"zone\"\n"),
        Some("progress = \"season\"\n"),
    ] {
        let mut h = H::new(&["turf1", "dock1"], feature);
        let p = h.join("lamp-pilot", true, "turf1");
        h.give(p, 150);
        h.go(p, "dock1");
        assert_eq!(h.level(p), 2, "{feature:?}");
    }
}

#[test]
fn an_arena_pack_keeps_flags_per_arena_group_and_experience_zone_wide() {
    let mut h = H::new(&["turf1", "turf2", "dock1"], Some("progress = \"arena\"\n"));
    let p = h.join("lamp-pilot", true, "turf1");
    let prog = h.prog();
    h.give(p, 150);
    prog.set_flag(&mut h.zone, p, "dock.npcs", "lamp", true);
    assert_eq!(h.level(p), 2);
    // turf2 is turf1's group
    h.go(p, "turf2");
    assert_eq!(h.level(p), 2);
    assert!(prog.flags(&h.zone, p, "dock.npcs").contains("lamp"));
    assert_eq!(
        h.progress(p).last(),
        Some(&shown(2, 50, 120, 0, Reason::None, false))
    );
    // dock1 is a group of its own: its flags are its own, the experience
    // is the same total
    h.go(p, "dock1");
    assert!(prog.flags(&h.zone, p, "dock.npcs").is_empty());
    assert_eq!(h.level(p), 2);
    assert_eq!(
        h.progress(p).last(),
        Some(&shown(2, 50, 120, 0, Reason::None, false))
    );
    h.give(p, 30);
    h.go(p, "turf1");
    assert_eq!(
        h.progress(p).last(),
        Some(&shown(2, 80, 120, 0, Reason::None, false))
    );
    // and so across a restart
    let mut h = h.restart();
    let p = h.join("lamp-pilot", true, "dock1");
    assert_eq!(
        h.progress(p),
        vec![shown(2, 80, 120, 0, Reason::None, false)]
    );
}

#[test]
fn two_packs_add_to_one_total() {
    let mut h = H::new(&["rpg1"], None);
    std::fs::create_dir_all(h.dir.0.join("arenas/pier")).expect("mkdir");
    std::fs::write(
        h.dir.0.join("arenas/pier/arena.conf"),
        arena_conf("packs/quay.npcs"),
    )
    .expect("write");
    let p = h.join("lamp-pilot", true, "rpg1");
    h.give(p, 70);
    assert_eq!(h.level(p), 1);
    h.go(p, "pier1");
    h.got(p);
    h.give(p, 50);
    // 70 from dock.npcs and 50 from quay.npcs pass level 2's 100, on the
    // track of the arena's pack
    assert_eq!(h.level(p), 2);
    assert_eq!(
        h.progress(p),
        vec![Progress {
            track: b"quay.npcs".to_vec(),
            ..shown(2, 20, 120, 50, Reason::Dialogue, true)
        }]
    );
    h.go(p, "rpg1");
    assert_eq!(h.level(p), 2);
    // one row in the zone's table, none per pack
    let (xp, records): (i64, i64) = persist::with_db(&h.zone, |db| {
        Ok::<_, rusqlite::Error>((
            db.query_row("SELECT xp FROM npc_xp", [], |r| r.get(0))?,
            db.query_row("SELECT COUNT(*) FROM npc_progress", [], |r| r.get(0))?,
        ))
    })
    .expect("persist")
    .expect("read");
    assert_eq!((xp, records), (120, 0));
}

#[test]
fn per_pack_experience_kept_before_is_added_once() {
    let h = H::new(&["rpg1"], None);
    // as a zone that kept experience per pack left it: two packs' records,
    // and the store not yet told the experience was added
    persist::with_db(&h.zone, |db| {
        db.execute_batch(
            "INSERT INTO npc_progress VALUES ('lamp-pilot', 'dock.npcs', 'zone', '{\"xp\":70,\"flags\":[\"lamp\"]}');
             INSERT INTO npc_progress VALUES ('lamp-pilot', 'quay.npcs', 'arena:pier', '{\"xp\":50}');
             DELETE FROM npc_store;",
        )
    })
    .expect("persist")
    .expect("written");
    let mut h = h.restart();
    let p = h.join("lamp-pilot", true, "rpg1");
    assert_eq!(
        h.progress(p),
        vec![shown(2, 20, 120, 0, Reason::None, false)]
    );
    assert!(h.prog().flags(&h.zone, p, "dock.npcs").contains("lamp"));
    // opening it again adds nothing
    let mut h = h.restart();
    let p = h.join("lamp-pilot", true, "rpg1");
    assert_eq!(
        h.progress(p),
        vec![shown(2, 20, 120, 0, Reason::None, false)]
    );
}

#[test]
fn fake_players_earn_nothing() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", true, "rpg1");
    let keeper = h.body("Keeper");
    h.give(keeper, 500);
    assert_eq!(h.level(keeper), 1);
    let prog = h.prog();
    prog.set_flag(&mut h.zone, keeper, "dock.npcs", "lamp", true);
    assert!(prog.flags(&h.zone, keeper, "dock.npcs").is_empty());
    // nothing was stored for the name either
    let rows: i64 = oss_server::modules::persist::with_db(&h.zone, |db| {
        db.query_row(
            "SELECT (SELECT COUNT(*) FROM npc_progress) + (SELECT COUNT(*) FROM npc_xp)",
            [],
            |r| r.get(0),
        )
    })
    .expect("persist")
    .expect("counted");
    assert_eq!(rows, 0);
    assert_eq!(h.level(p), 1);
}

#[test]
fn a_record_stops_at_four_kibibytes() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", true, "rpg1");
    let prog = h.prog();
    for i in 0..100 {
        let flag = format!("{i:03}-{}", "f".repeat(60));
        prog.set_flag(&mut h.zone, p, "dock.npcs", &flag, true);
    }
    let kept = prog.flags(&h.zone, p, "dock.npcs");
    assert!(kept.len() > 50 && kept.len() < 100, "{}", kept.len());
    // the first ones, in order; the record that would pass the limit was refused
    let first: Vec<String> = (0..kept.len())
        .map(|i| format!("{i:03}-{}", "f".repeat(60)))
        .collect();
    assert_eq!(kept.iter().cloned().collect::<Vec<_>>(), first);
    // one-letter flags fill it to within a flag's 4 bytes
    for c in 'a'..='z' {
        prog.set_flag(&mut h.zone, p, "dock.npcs", &c.to_string(), true);
    }
    let kept = prog.flags(&h.zone, p, "dock.npcs");
    assert!(kept.contains("a") && !kept.contains("z"), "{kept:?}");
    let len = |h: &H| -> usize {
        oss_server::modules::persist::with_db(&h.zone, |db| {
            db.query_row("SELECT LENGTH(data) FROM npc_progress", [], |r| {
                r.get::<_, i64>(0)
            })
        })
        .expect("persist")
        .map_or(0, |n| n as usize)
    };
    let full = len(&h);
    // room is kept for the most experience, 13 digits where 0 takes 1
    assert!(
        full + 12 <= MAX_RECORD && full + 12 > MAX_RECORD - 4,
        "{full}"
    );
    // experience is kept apart from the record, so it counts on a full one
    // and leaves the record as it was
    h.give(p, 10_000_000);
    assert_eq!(h.level(p), 10);
    assert_eq!(len(&h), full);
    let mut h = h.restart();
    let p = h.join("lamp-pilot", true, "rpg1");
    assert_eq!(h.prog().flags(&h.zone, p, "dock.npcs"), kept);
}

#[test]
fn the_module_needs_persist() {
    let dir = zone(&["rpg1"], None);
    let modules: Vec<&str> = modules().into_iter().filter(|m| *m != "persist").collect();
    let err = ServerBuilder::new(&dir.0)
        .modules(modules)
        .build_zone()
        .err()
        .expect("refused");
    assert!(format!("{err}").contains("persist"), "{err}");
}

#[test]
fn the_top_level_has_no_next_and_gains_stop_at_the_most_experience() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", true, "rpg1");
    h.got(p);
    // level 10, the top here, starts at 2489
    h.give(p, 2489);
    assert_eq!(
        h.progress(p),
        vec![shown(10, 0, 0, 2489, Reason::Dialogue, true)]
    );
    h.give(p, MAX_XP as i64);
    assert_eq!(
        h.progress(p),
        vec![shown(
            10,
            0,
            0,
            (MAX_XP - 2489).min(u64::from(u32::MAX)) as u32,
            Reason::Dialogue,
            false
        )]
    );
    // at the most experience nothing is added, and nothing is shown
    h.give(p, 5);
    assert_eq!(h.progress(p), vec![]);
}

#[test]
fn a_new_curve_is_shown_at_once() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", true, "rpg1");
    h.give(p, 150);
    h.got(p);
    let global = h.dir.0.join("conf/global.conf");
    let text = std::fs::read_to_string(&global).expect("global.conf");
    std::fs::write(&global, text.replace("XpFirst = 100", "XpFirst = 200")).expect("written");
    arenaman::reload_config(&mut h.zone);
    h.tick(1);
    // 150 is now short of level 2's 200
    assert_eq!(h.level(p), 1);
    assert_eq!(
        h.progress(p),
        vec![shown(1, 150, 200, 0, Reason::None, false)]
    );
}

#[test]
fn a_bot_earns_nothing() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", true, "rpg1");
    h.zone
        .players
        .get_mut(p)
        .expect("there")
        .ext
        .insert(BotMark);
    h.got(p);
    h.give(p, 500);
    assert_eq!(h.level(p), 1);
    assert_eq!(h.progress(p), vec![]);
    let rows: i64 = persist::with_db(&h.zone, |db| {
        db.query_row(
            "SELECT (SELECT COUNT(*) FROM npc_progress) + (SELECT COUNT(*) FROM npc_xp)",
            [],
            |r| r.get(0),
        )
    })
    .expect("persist")
    .expect("counted");
    assert_eq!(rows, 0);
}

#[test]
fn standing_is_the_zone_s_under_an_arena_pack() {
    let mut h = H::new(&["turf1", "dock1"], Some("progress = \"arena\"\n"));
    let p = h.join("lamp-pilot", false, "turf1");
    h.got(p);
    h.talk(p, "Envoy", "hi");
    h.talk(p, "Envoy", "1");
    h.talk(p, "Envoy", "bye");
    h.go(p, "dock1");
    h.got(p);
    let envoy = h.talk(p, "Envoy", "hi");
    assert!(
        envoy.iter().any(|l| l.starts_with("2. Friend")),
        "{envoy:?}"
    );
    assert!(!envoy.iter().any(|l| l.contains("[Friend]")), "{envoy:?}");
}

#[test]
fn a_failed_read_is_remembered_and_tried_again_on_entering() {
    let mut h = H::new(&["rpg1", "dock1"], None);
    persist::with_db(&h.zone, |db| db.execute_batch("DROP TABLE npc_progress"))
        .expect("persist")
        .expect("dropped");
    let p = h.join("lamp-pilot", true, "rpg1");
    assert_eq!(h.progress(p), vec![], "nothing known to show");
    h.give(p, 150);
    assert_eq!(h.level(p), 1);
    // the table is back, but the failure stands until they enter again
    persist::with_db(&h.zone, store::init)
        .expect("persist")
        .expect("made");
    h.give(p, 150);
    assert_eq!(h.level(p), 1);
    h.go(p, "dock1");
    assert_eq!(
        h.progress(p),
        vec![shown(1, 0, 100, 0, Reason::None, false)]
    );
    h.give(p, 150);
    assert_eq!(h.level(p), 2);
}

#[test]
fn a_stored_record_that_does_not_read_is_left_as_it_is() {
    let dir = zone(&["rpg1"], None);
    let mut h = H::open(dir);
    persist::with_db(&h.zone, |db| {
        db.execute(
            "INSERT INTO npc_progress VALUES ('lamp-pilot', 'dock.npcs', 'zone', '{\"xp\": -4}')",
            [],
        )
    })
    .expect("persist")
    .expect("inserted");
    let p = h.join("lamp-pilot", true, "rpg1");
    h.got(p);
    h.give(p, 150);
    let prog = h.prog();
    prog.set_flag(&mut h.zone, p, "dock.npcs", "lamp", true);
    // the experience is kept apart, so it still counts
    assert_eq!(h.level(p), 2);
    assert!(prog.flags(&h.zone, p, "dock.npcs").is_empty());
    let data: String = persist::with_db(&h.zone, |db| {
        db.query_row("SELECT data FROM npc_progress", [], |r| r.get(0))
    })
    .expect("persist")
    .expect("the one row");
    assert_eq!(data, "{\"xp\": -4}");
}

#[test]
fn stored_experience_that_does_not_read_is_left_as_it_is() {
    let dir = zone(&["rpg1"], None);
    let mut h = H::open(dir);
    persist::with_db(&h.zone, |db| {
        db.execute("INSERT INTO npc_xp VALUES ('lamp-pilot', 'lots')", [])
    })
    .expect("persist")
    .expect("inserted");
    let p = h.join("lamp-pilot", true, "rpg1");
    h.got(p);
    h.give(p, 150);
    assert_eq!(h.level(p), 1);
    assert_eq!(h.progress(p), vec![]);
    // flags are kept as usual
    let prog = h.prog();
    prog.set_flag(&mut h.zone, p, "dock.npcs", "lamp", true);
    assert!(prog.flags(&h.zone, p, "dock.npcs").contains("lamp"));
    let xp: String = persist::with_db(&h.zone, |db| {
        db.query_row("SELECT xp FROM npc_xp", [], |r| r.get(0))
    })
    .expect("persist")
    .expect("the one row");
    assert_eq!(xp, "lots");
}

fn row(kind: LootKind, amount: u32, item: Option<&str>) -> LootRow {
    LootRow {
        kind,
        amount,
        item: item.map(|i| i.as_bytes().to_vec()),
        roll: None,
        won: true,
    }
}

/// Checks the rolled row a cache always drops and never pays, and returns
/// the others.
fn sure_rows(l: &Loot) -> Vec<LootRow> {
    let (rolled, sure): (Vec<_>, Vec<_>) = l.rows.iter().cloned().partition(|r| r.roll.is_some());
    assert_eq!(rolled.len(), 1, "{l:?}");
    let r = &rolled[0];
    assert_eq!(r.item.as_deref(), Some(&b"brass_key"[..]));
    assert!(matches!(r.roll, Some((1..=100, 0))) && !r.won, "{r:?}");
    sure
}

#[test]
fn a_kill_pays_its_loot_through_the_ledger_and_shows_it() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", true, "rpg1");
    let (money, points) = (h.money(p), h.points(p));
    let n = h.npcs(p, "cache")[0];
    h.got(p);
    h.kill(p, "cache");
    assert_eq!(h.money(p), money + 25);
    assert_eq!(h.points(p), points + 30);
    assert_eq!(h.held(p, "lamp_oil"), 2);
    assert_eq!(h.held(p, "brass_key"), 0);
    let loot = h.loot(p);
    assert_eq!(loot.len(), 1, "{loot:?}");
    let l = &loot[0];
    assert_eq!(l.unit, npc::dialogue::unit_of(n));
    assert_eq!((l.share, l.name.as_slice()), (10_000, &b"Cache"[..]));
    assert_eq!(
        sure_rows(l),
        vec![
            row(LootKind::Points, 30, None),
            row(LootKind::Credits, 25, None),
            row(LootKind::Item, 2, Some("lamp_oil")),
            row(LootKind::Xp, 10, None),
        ]
    );
    // the experience row is last
    assert_eq!(l.rows.last().map(|r| r.kind), Some(LootKind::Xp));
}

#[test]
fn a_classic_player_reads_what_they_won_in_chat() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("dock-pilot", false, "rpg1");
    h.got(p);
    h.kill(p, "cache");
    let said = h.chats(p);
    assert!(
        said.contains(&"Cache: 30 points, 25 credits, 2 lamp_oil, 10 experience.".to_owned()),
        "{said:?}"
    );
    // experience alone is no news
    h.kill(p, "drone");
    assert_eq!(h.chats(p), Vec::<String>::new());
}

#[test]
fn each_contributor_sees_their_share() {
    let mut h = H::new(&["rpg1"], None);
    let a = h.join("lamp-pilot", true, "rpg1");
    let b = h.join("dock-pilot", true, "rpg1");
    let n = h.npcs(a, "cache")[0];
    h.got(a);
    h.got(b);
    h.hit(a, n, 25);
    h.hit(b, n, 75);
    h.tick(3);
    let (la, lb) = (h.loot(a), h.loot(b));
    assert_eq!((la.len(), lb.len()), (1, 1), "{la:?} {lb:?}");
    assert_eq!((la[0].share, lb[0].share), (2_500, 7_500));
    // drops that aren't split go whole to each
    for l in [&la[0], &lb[0]] {
        assert!(
            sure_rows(l).contains(&row(LootKind::Points, 30, None)),
            "{l:?}"
        );
    }
}

#[test]
fn an_item_shows_what_fit_and_is_left_out_when_nothing_does() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", true, "rpg1");
    let oil = |l: &Loot| -> Option<u32> {
        l.rows
            .iter()
            .find(|r| r.item.as_deref() == Some(&b"lamp_oil"[..]))
            .map(|r| r.amount)
    };
    let mut shown = Vec::new();
    for _ in 0..4 {
        h.got(p);
        h.kill(p, "cache");
        let loot = h.loot(p);
        assert_eq!(loot.len(), 1, "{loot:?}");
        shown.push(oil(&loot[0]));
    }
    // at most 5 are held
    assert_eq!(shown, vec![Some(2), Some(2), Some(1), None]);
    assert_eq!(h.held(p, "lamp_oil"), 5);
}

#[test]
fn a_bot_gets_no_loot() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", true, "rpg1");
    h.zone
        .players
        .get_mut(p)
        .expect("there")
        .ext
        .insert(BotMark);
    let (money, points) = (h.money(p), h.points(p));
    h.got(p);
    h.kill(p, "cache");
    assert_eq!(h.money(p), money);
    assert_eq!(h.points(p), points);
    assert_eq!(h.held(p, "lamp_oil"), 0);
    assert_eq!(h.loot(p), vec![]);
}

#[test]
fn standing_the_store_refuses_is_kept_for_the_session() {
    let mut h = H::new(&["rpg1", "dock1"], None);
    let p = h.join("lamp-pilot", false, "rpg1");
    let prog = h.prog();
    // a full record
    for i in 0..200 {
        prog.set_flag(
            &mut h.zone,
            p,
            "dock.npcs",
            &format!("{i:03}-{}", "f".repeat(60)),
            true,
        );
    }
    for c in 'a'..='z' {
        prog.set_flag(&mut h.zone, p, "dock.npcs", &c.to_string(), true);
    }
    assert!(!prog.add_standing(&mut h.zone, p, "dock.npcs", "dock", 1));
    h.got(p);
    h.talk(p, "Envoy", "hi");
    h.talk(p, "Envoy", "1");
    h.talk(p, "Envoy", "bye");
    // another arena's world, which knows only what the zone tells it
    h.go(p, "dock1");
    h.got(p);
    let envoy = h.talk(p, "Envoy", "hi");
    assert!(
        envoy.iter().any(|l| l.starts_with("2. Friend")),
        "{envoy:?}"
    );
    assert!(!envoy.iter().any(|l| l.contains("[Friend]")), "{envoy:?}");
    // with room again, the next change goes into the store with the
    // session's
    for c in 'a'..='z' {
        prog.set_flag(&mut h.zone, p, "dock.npcs", &c.to_string(), false);
    }
    h.talk(p, "Envoy", "1");
    let kept = prog.standing(&h.zone, p).expect("the layer keeps standing");
    assert_eq!(kept.get("dock.npcs/dock"), Some(&40), "{kept:?}");
    // and the session holds no more of it: a change made in the store
    // alone counts from then on
    assert!(prog.add_standing(&mut h.zone, p, "dock.npcs", "dock", -100));
    h.talk(p, "Envoy", "1");
    let kept = prog.standing(&h.zone, p).expect("the layer keeps standing");
    assert_eq!(kept.get("dock.npcs/dock"), Some(&-40), "{kept:?}");
}

#[test]
fn flags_for_an_arena_pack_stay_per_arena_group_outside_its_arenas() {
    let mut h = H::new(&["rpg1"], Some("progress = \"arena\"\n"));
    let p = h.join("lamp-pilot", true, "rpg1");
    // an arena that runs no pack
    let mut buf = Vec::new();
    GoArena {
        ship: 0,
        x_res: 1024,
        y_res: 768,
        arena_type: -3,
        arena: FixedStr::new(b"plain1"),
        ..Default::default()
    }
    .encode(&mut buf);
    h.send(p, &buf);
    h.tick(20);
    let prog = h.prog();
    prog.set_flag(&mut h.zone, p, "dock.npcs", "lamp", true);
    assert!(prog.flags(&h.zone, p, "dock.npcs").contains("lamp"));
    let scopes: Vec<String> = persist::with_db(&h.zone, |db| {
        let mut q = db.prepare("SELECT scope FROM npc_progress")?;
        q.query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<String>>>()
    })
    .expect("persist")
    .expect("read");
    assert_eq!(scopes, vec!["arena:plain".to_owned()]);
}

#[test]
fn players_see_the_new_track_when_their_arena_changes_pack() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", true, "rpg1");
    h.give(p, 150);
    h.got(p);
    std::fs::write(
        h.dir.0.join("arenas/rpg/arena.conf"),
        arena_conf("packs/quay.npcs"),
    )
    .expect("write");
    arenaman::reload_config(&mut h.zone);
    h.tick(1);
    // the new pack's track, with the same total
    let shown = h.progress(p);
    assert_eq!(
        shown,
        vec![Progress {
            track: b"quay.npcs".to_vec(),
            ..shown_at(2, 50, 120)
        }]
    );
    // the same pack again is not news
    arenaman::reload_config(&mut h.zone);
    h.tick(1);
    assert_eq!(h.progress(p), vec![]);
}

fn shown_at(level: u8, xp: u32, xp_next: u32) -> Progress {
    shown(level, xp, xp_next, 0, Reason::None, false)
}

#[test]
fn loot_shows_at_most_eight_rows_with_the_experience_last() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", true, "rpg1");
    let points = h.points(p);
    h.got(p);
    h.kill(p, "hoard");
    // all nine are paid; seven show, and the experience
    assert_eq!(h.points(p), points + 45);
    let loot = h.loot(p);
    assert_eq!(loot.len(), 1, "{loot:?}");
    let amounts: Vec<(LootKind, u32)> = loot[0].rows.iter().map(|r| (r.kind, r.amount)).collect();
    let mut want: Vec<(LootKind, u32)> = (1..=7).map(|n| (LootKind::Points, n)).collect();
    want.push((LootKind::Xp, 5));
    assert_eq!(amounts, want);
}

#[test]
fn experience_the_store_refuses_is_not_shown_as_loot() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("dock-pilot", false, "rpg1");
    h.give(p, 1);
    // the stored experience is made unreadable, so nothing is kept for it
    persist::with_db(&h.zone, |db| {
        db.execute_batch("UPDATE npc_xp SET xp = 'lots'")
    })
    .expect("persist")
    .expect("updated");
    let mut h = h.restart();
    let p = h.join("dock-pilot", false, "rpg1");
    h.got(p);
    h.kill(p, "cache");
    let said = h.chats(p);
    assert!(
        said.contains(&"Cache: 30 points, 25 credits, 2 lamp_oil.".to_owned()),
        "{said:?}"
    );
}

/// Counts the kill experience it is given.
#[derive(Default)]
struct Counting(std::sync::Mutex<Vec<i64>>);

impl Progression for Counting {
    fn level(&self, _zone: &Zone, _player: PlayerId) -> i64 {
        1
    }
    fn give_xp(&self, _zone: &mut Zone, _player: PlayerId, amount: i64, _reason: &str) {
        self.0.lock().expect("lock").push(amount);
    }
    fn flags(
        &self,
        _zone: &Zone,
        _player: PlayerId,
        _pack: &str,
    ) -> std::collections::BTreeSet<String> {
        Default::default()
    }
    fn set_flag(&self, _zone: &mut Zone, _player: PlayerId, _pack: &str, _flag: &str, _on: bool) {}
}

#[test]
fn a_progression_provided_after_the_layer_gets_the_kill_experience() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", true, "rpg1");
    let other = std::sync::Arc::new(Counting::default());
    h.zone.reg.provide::<dyn Progression>(
        oss_server::registry::Owner(977),
        oss_server::registry::Scope::Global,
        other.clone() as std::sync::Arc<dyn Progression>,
    );
    h.got(p);
    h.kill(p, "drone");
    assert_eq!(*other.0.lock().expect("lock"), vec![60]);
    // the layer kept none of it
    let rows: i64 = persist::with_db(&h.zone, |db| {
        db.query_row(
            "SELECT (SELECT COUNT(*) FROM npc_progress) + (SELECT COUNT(*) FROM npc_xp)",
            [],
            |r| r.get(0),
        )
    })
    .expect("persist")
    .expect("counted");
    assert_eq!(rows, 0);
    assert_eq!(h.progress(p), vec![]);
}

#[test]
fn staff_reset_a_pack_s_flags_after_a_confirm_and_experience_stays() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", true, "rpg1");
    let staff = h.join("harbour-master", false, "rpg1");
    h.kill(p, "drone");
    h.prog().set_flag(&mut h.zone, p, "dock.npcs", "lamp", true);
    assert_eq!(h.records(), 1);
    // without confirm, it says what it would clear
    let said = h.npc_cmd(staff, "resetprogress dock.npcs");
    assert_eq!(
        said,
        vec![
            "This clears 1 player's progress in dock.npcs zone-wide. \
             To go ahead: ?npc resetprogress dock.npcs zone confirm"
                .to_owned()
        ]
    );
    assert_eq!(h.records(), 1);
    h.got(p);
    let said = h.npc_cmd(staff, "resetprogress dock.npcs zone confirm");
    assert_eq!(
        said,
        vec!["Cleared 1 player's progress in dock.npcs zone-wide.".to_owned()]
    );
    assert_eq!(h.records(), 0);
    assert!(h.prog().flags(&h.zone, p, "dock.npcs").is_empty());
    // the player is shown where they now stand: the experience is the
    // zone's, not the pack's, so it stays
    assert_eq!(h.progress(p), vec![shown_at(1, 60, 100)]);
    h.kill(p, "drone");
    assert_eq!(
        h.progress(p),
        vec![shown(2, 20, 120, 60, Reason::Kill, true)]
    );
    // and it lasts
    let mut h = h.restart();
    let p = h.join("lamp-pilot", true, "rpg1");
    assert_eq!(h.progress(p), vec![shown_at(2, 20, 120)]);
}

#[test]
fn only_staff_may_reset_progress() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", true, "rpg1");
    h.prog().set_flag(&mut h.zone, p, "dock.npcs", "lamp", true);
    let said = h.npc_cmd(p, "resetprogress dock.npcs zone confirm");
    assert!(said.iter().any(|l| l.contains("managenpcs")), "{said:?}");
    assert_eq!(h.records(), 1);
}

#[test]
fn an_arena_reset_clears_only_that_arena_group() {
    let mut h = H::new(&["turf1", "dock1"], Some("progress = \"arena\"\n"));
    let a = h.join("lamp-pilot", false, "turf1");
    let b = h.join("dock-pilot", false, "dock1");
    let staff = h.join("harbour-master", false, "turf1");
    h.give(a, 150);
    h.give(b, 150);
    let prog = h.prog();
    prog.set_flag(&mut h.zone, a, "dock.npcs", "lamp", true);
    prog.set_flag(&mut h.zone, b, "dock.npcs", "lamp", true);
    assert_eq!(h.records(), 2);
    let said = h.npc_cmd(staff, "resetprogress dock.npcs");
    assert_eq!(
        said,
        vec![
            "This clears 1 player's progress in dock.npcs for arena:turf. \
             To go ahead: ?npc resetprogress dock.npcs arena confirm"
                .to_owned()
        ]
    );
    h.npc_cmd(staff, "resetprogress dock.npcs arena confirm");
    assert!(prog.flags(&h.zone, a, "dock.npcs").is_empty());
    assert!(prog.flags(&h.zone, b, "dock.npcs").contains("lamp"));
    // experience is nobody's pack's: both keep it
    assert_eq!((h.level(a), h.level(b)), (2, 2));
    assert_eq!(h.records(), 1);
}

#[test]
fn a_zone_reset_drops_the_standing_and_quests_held_for_the_session() {
    let mut h = H::new(&["rpg1", "dock1"], None);
    let p = h.join("lamp-pilot", false, "rpg1");
    let staff = h.join("harbour-master", false, "rpg1");
    let prog = h.prog();
    // a full record: the standing is held for the session
    for i in 0..200 {
        prog.set_flag(
            &mut h.zone,
            p,
            "dock.npcs",
            &format!("{i:03}-{}", "f".repeat(60)),
            true,
        );
    }
    for c in 'a'..='z' {
        prog.set_flag(&mut h.zone, p, "dock.npcs", &c.to_string(), true);
    }
    h.got(p);
    h.talk(p, "Envoy", "hi");
    h.talk(p, "Envoy", "1");
    h.talk(p, "Envoy", "3");
    h.talk(p, "Envoy", "bye");
    // held for the session: another arena sees both
    h.go(p, "dock1");
    h.got(p);
    let envoy = h.talk(p, "Envoy", "hi");
    h.talk(p, "Envoy", "bye");
    assert!(!envoy.iter().any(|l| l.contains("[Friend]")), "{envoy:?}");
    assert!(!envoy.iter().any(|l| l.contains("[Errand]")), "{envoy:?}");
    h.npc_cmd(staff, "resetprogress dock.npcs zone confirm");
    h.go(p, "rpg1");
    h.got(p);
    let envoy = h.talk(p, "Envoy", "hi");
    assert!(envoy.iter().any(|l| l.contains("[Friend]")), "{envoy:?}");
    assert!(envoy.iter().any(|l| l.contains("[Errand]")), "{envoy:?}");
}

/// A zone whose arena `bell1` has the bell alone and the pack settings
/// `settings`.
fn bell_zone(settings: &str) -> H {
    let dir = zone(&[], None);
    std::fs::create_dir_all(dir.0.join("arenas/bell")).expect("mkdir");
    std::fs::write(
        dir.0.join("arenas/bell/arena.conf"),
        format!(
            "[General]\nMap = rpg.lvl\n[Modules]\nAttachModules = items\n[Npc]\nPacks = packs/dock.npcs\n\
             Spawn1 = bell 8140 8130\nSpawn2 = cache 8400 8400\n[dock.npcs]\n{settings}"
        ),
    )
    .expect("write");
    H::open(dir)
}

/// The ticks between the bell's rings for `p` over ten seconds, and its
/// health.
fn bell(settings: &str) -> (Vec<u64>, i64) {
    let mut h = bell_zone(settings);
    let p = h.join("lamp-pilot", false, "bell1");
    h.tick(200);
    h.got(p);
    let mut at = Vec::new();
    for t in 0..1000 {
        h.tick(1);
        at.extend(
            h.chats(p)
                .iter()
                .filter(|l| l.ends_with("Ring!"))
                .map(|_| t),
        );
    }
    let gaps = at.windows(2).map(|w| w[1] - w[0]).collect();
    let n = h.npcs(p, "bell")[0];
    let a = h.arena_of(p);
    let hp = npc::with(&h.zone, |w| {
        w.arenas.get(&a).and_then(|st| {
            st.world
                .run(|eng| eng.summary())
                .expect("the world is free")
                .as_array()
                .and_then(|s| s.iter().find(|x| x["npc"].as_u64() == Some(n as u64)))
                .and_then(|x| x["hp_max"].as_i64())
        })
    })
    .flatten()
    .expect("the bell's health");
    (gaps, hp)
}

#[test]
fn the_standard_settings_change_health_and_rate_as_the_table_says() {
    // Difficulty: health x0.6, 1, 1.4 or 2, and rate x0.8, 1, 1.15 or 1.3:
    // the 1-second cooldown divided by the rate, in whole ticks
    for (settings, hp, gap) in [
        ("", 100, 100),
        ("Difficulty = story\n", 60, 125),
        ("Difficulty = hard\n", 140, 86),
        ("Difficulty = heroic\n", 200, 76),
    ] {
        let (gaps, max) = bell(settings);
        assert_eq!(max, hp, "{settings}");
        assert!(gaps.len() >= 7, "{settings}: {gaps:?}");
        assert!(gaps.iter().all(|g| *g == gap), "{settings}: {gaps:?}");
    }
    // HpScale multiplies on top
    assert_eq!(bell("Difficulty = hard\nHpScale = 2.5\n").1, 350);
}

#[test]
fn loot_table_off_gives_no_drops() {
    let mut h = bell_zone("LootTable = off\n");
    let p = h.join("lamp-pilot", true, "bell1");
    let (money, points) = (h.money(p), h.points(p));
    h.got(p);
    h.kill(p, "cache");
    assert_eq!(
        (h.money(p), h.points(p), h.held(p, "lamp_oil")),
        (money, points, 0)
    );
    // the experience is still given
    let loot = h.loot(p);
    assert_eq!(loot.len(), 1, "{loot:?}");
    assert_eq!(loot[0].rows, vec![row(LootKind::Xp, 10, None)]);
}

#[test]
fn personal_rolls_are_the_same_for_the_same_seed() {
    let rolls = || {
        let mut h = H::new(&["rpg1"], None);
        let a = h.join("lamp-pilot", true, "rpg1");
        let b = h.join("dock-pilot", true, "rpg1");
        let mut out = Vec::new();
        for _ in 0..3 {
            let n = h.npcs(a, "cache")[0];
            h.got(a);
            h.got(b);
            h.hit(a, n, 50);
            h.hit(b, n, 50);
            h.tick(3);
            for p in [a, b] {
                let loot = h.loot(p);
                out.push(
                    loot.iter()
                        .flat_map(|l| l.rows.iter().filter_map(|r| r.roll))
                        .collect::<Vec<_>>(),
                );
            }
        }
        out
    };
    let first = rolls();
    assert!(first.iter().all(|r| r.len() == 1), "{first:?}");
    // each player rolls for themselves
    assert!(first.chunks(2).any(|c| c[0] != c[1]), "{first:?}");
    assert_eq!(rolls(), first);
}

#[test]
fn a_reset_confirms_only_with_its_scope_named() {
    let mut h = H::new(&["rpg1"], None);
    let p = h.join("lamp-pilot", true, "rpg1");
    let staff = h.join("harbour-master", false, "rpg1");
    h.prog().set_flag(&mut h.zone, p, "dock.npcs", "lamp", true);
    for args in [
        "resetprogress dock.npcs confirm",
        "resetprogress dock.npcs zone confirm now",
        "resetprogress",
    ] {
        let said = h.npc_cmd(staff, args);
        assert_eq!(
            said,
            vec!["Usage: ?npc resetprogress <pack> [zone|arena] [confirm]".to_owned()],
            "{args}"
        );
    }
    assert_eq!(h.records(), 1);
}

#[test]
fn an_unknown_pack_is_refused_and_a_removed_one_stays_clearable() {
    let mut h = H::new(&["rpg1"], None);
    let staff = h.join("harbour-master", false, "rpg1");
    let said = h.npc_cmd(staff, "resetprogress nowhere.npcs zone");
    assert_eq!(said, vec!["No such pack: nowhere.npcs.".to_owned()]);
    // a pack no arena runs any more, with records left
    persist::with_db(&h.zone, |db| {
        db.execute(
            "INSERT INTO npc_progress (player, pack, scope, data) VALUES ('lamp-pilot', 'gone.npcs', 'zone', '{}')",
            [],
        )
    })
    .expect("persist")
    .expect("inserted");
    let said = h.npc_cmd(staff, "resetprogress gone.npcs");
    assert_eq!(
        said,
        vec!["This arena doesn't run gone.npcs: name zone or arena.".to_owned()]
    );
    let said = h.npc_cmd(staff, "resetprogress gone.npcs zone confirm");
    assert_eq!(
        said,
        vec!["Cleared 1 player's progress in gone.npcs zone-wide.".to_owned()]
    );
    assert_eq!(h.records(), 0);
}

#[test]
fn the_default_scope_needs_the_sender_s_arena_to_run_the_pack() {
    let mut h = H::new(&["turf1"], Some("progress = \"arena\"\n"));
    let a = h.join("lamp-pilot", false, "turf1");
    h.give(a, 150);
    // an arena running another pack
    std::fs::create_dir_all(h.dir.0.join("arenas/pier")).expect("mkdir");
    std::fs::write(
        h.dir.0.join("arenas/pier/arena.conf"),
        arena_conf("packs/quay.npcs"),
    )
    .expect("write");
    let staff = h.join("harbour-master", false, "pier1");
    let said = h.npc_cmd(staff, "resetprogress dock.npcs");
    assert_eq!(
        said,
        vec!["This arena doesn't run dock.npcs: name zone or arena.".to_owned()]
    );
    let said = h.npc_cmd(staff, "resetprogress dock.npcs arena confirm");
    assert_eq!(
        said,
        vec!["Cleared 0 players' progress in dock.npcs for arena:pier.".to_owned()]
    );
    assert_eq!(h.level(a), 2);
}
