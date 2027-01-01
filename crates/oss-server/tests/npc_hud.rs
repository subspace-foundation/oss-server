//! NPCs on the game HUD (`oss_server::modules::npc::hud`): a boss's unit
//! follows its health, phase and enrage clock; its phase banners show; hits
//! go to the shooter and telegraphs to the players near; the unit goes when
//! the NPC dies, is despawned, or its world is dropped; a blocked hit engages
//! no one; `?npc status` shows the encounter's state; and a classic client
//! is sent none of it. Every name, pack and map here is invented for the
//! test.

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
use oss_server::lua::hud::{
    self, Attitude, Hit, HitKind, Message, Shape, Style, Telegraph, Unit, UnitMarker, unit_flags,
};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::npc::{self, world};
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

/// A boss with an encounter on the yard, two phases split at half health,
/// a weak point, an enrage clock, and a slam it telegraphs and calls out.
const COLOSSUS: &str = r#"format = 1
id = "colossus"
name = "Iron Colossus"
title = "Breaker of Hulls"
level = 30
attitude = "hostile"
prominence = 4
elite = true
[stats]
hp = 10000
ship = 4
radius = 30
[behaviour]
initial = "i"
aggro_radius = 0
states = [ { id = "i", kind = "idle" } ]
[encounter]
trigger = "yard"
reset_after = 2
[enrage]
soft_at = 60
hard_at = 120
[[part]]
id = "core"
offset = [0, -40]
radius = 8
mult = 2.0
[[phase]]
id = "one"
banner = "The colossus stirs"
until_hp = 0.5
skills = ["slam"]
[[phase]]
id = "two"
banner = "The colossus breaks loose"
until_hp = 0.1
skills = ["slam"]
[[skill]]
id = "slam"
cooldown_ms = 3000
steps = [
  { at_ms = 0, do = "telegraph", shape = "circle", size = 200, ms = 500 },
  { at_ms = 0, do = "say", text = "Brace!", to = "banner" },
]
"#;

/// A brute with no encounter: it engages on aggro, shields itself as it
/// marks a line at its target, and enrages fast.
const BRUTE: &str = r#"format = 1
id = "brute"
name = "Scrap Brute"
level = 8
attitude = "hostile"
prominence = 3
[stats]
hp = 2000
ship = 3
[behaviour]
initial = "i"
aggro_radius = 400
states = [ { id = "i", kind = "idle" } ]
[enrage]
soft_at = 1
hard_at = 2
[[skill]]
id = "guard"
cooldown_ms = 60000
steps = [
  { at_ms = 0, do = "shield", ms = 3000 },
  { at_ms = 0, do = "telegraph", shape = "line", target = "top_threat", size = 400, ms = 300 },
]
"#;

/// A skittish sentry: the moment it takes a target it turns for home, a
/// `return` state, which drops its threat and target without an event.
const SKITTER: &str = r#"format = 1
id = "skitter"
name = "Skitter"
attitude = "hostile"
prominence = 3
[stats]
hp = 300
ship = 6
[behaviour]
initial = "i"
aggro_radius = 400
states = [
  { id = "i", kind = "idle" },
  { id = "home", kind = "return" },
]
on = [ { from = "i", when = "aggro", to = "home" } ]
"#;

/// A lancer: in each phase it marks a long lane at its target from its
/// running skill and a long circle from a background skill. Leaving phase
/// one marks a long ring from its sequence, and destroying its plate a
/// line. It hard enrages 3 seconds after its aggro, and turns for home, a
/// `return` state, below a fifth of its health.
const LANCER: &str = r#"format = 1
id = "lancer"
name = "Lancer"
attitude = "hostile"
prominence = 3
[stats]
hp = 1000
ship = 5
[behaviour]
initial = "i"
aggro_radius = 400
states = [
  { id = "i", kind = "idle" },
  { id = "home", kind = "return" },
]
on = [ { from = "i", when = "hp < 0.2", to = "home" } ]
[enrage]
hard_at = 3
[[part]]
id = "plate"
offset = [0, 40]
radius = 8
hp = 100
on_destroy = [ { do = "telegraph", shape = "line", size = 300, ms = 5000 } ]
[[phase]]
id = "one"
until_hp = 0.5
skills = ["lance"]
background = ["glow"]
on_exit = [ { do = "telegraph", shape = "ring", size = 300, ms = 5000 } ]
[[phase]]
id = "two"
skills = ["lance"]
background = ["glow"]
[[skill]]
id = "lance"
cooldown_ms = 60000
steps = [ { at_ms = 0, do = "telegraph", shape = "lane", target = "top_threat", size = 600, ms = 5000 } ]
[[skill]]
id = "glow"
cooldown_ms = 60000
steps = [ { at_ms = 0, do = "telegraph", shape = "circle", size = 150, ms = 5000 } ]
"#;

/// A spinner: on its aggro it marks two fans of 8 lines, all of an
/// arena's telegraph ids.
const SPINNER: &str = r#"format = 1
id = "spinner"
name = "Spinner"
attitude = "hostile"
[stats]
hp = 1000
ship = 4
[behaviour]
initial = "i"
aggro_radius = 400
states = [ { id = "i", kind = "idle" } ]
[[phase]]
id = "one"
skills = ["spin"]
[[skill]]
id = "spin"
cooldown_ms = 60000
steps = [
  { at_ms = 0, do = "telegraph", shape = "line", size = 300, ms = 5000, arms = 8 },
  { at_ms = 0, do = "telegraph", shape = "line", size = 600, ms = 5000, arms = 8 },
]
"#;

/// A pulser of five phases. A pulse runs in the background of the first
/// only, its second circle 1.5 seconds in. Leaving the second phase marks a
/// ring for a second (a sequence, which runs before any skill), entering
/// the fifth a line. A jab, a long lane, runs in the third and in the
/// background of the fourth. It hard enrages at 3 seconds.
const PULSER: &str = r#"format = 1
id = "pulser"
name = "Pulser"
attitude = "hostile"
[stats]
hp = 1000
ship = 3
[behaviour]
initial = "i"
aggro_radius = 400
states = [ { id = "i", kind = "idle" } ]
[enrage]
hard_at = 3
[[phase]]
id = "one"
until_hp = 0.8
background = ["pulse"]
[[phase]]
id = "two"
until_hp = 0.6
on_exit = [ { do = "telegraph", shape = "ring", size = 300, ms = 1000 } ]
[[phase]]
id = "three"
until_hp = 0.4
skills = ["jab"]
[[phase]]
id = "four"
until_hp = 0.2
background = ["jab"]
[[phase]]
id = "five"
on_enter = [ { do = "telegraph", shape = "line", size = 300, ms = 8000 } ]
[[skill]]
id = "jab"
cooldown_ms = 60000
steps = [ { at_ms = 0, do = "telegraph", shape = "lane", target = "top_threat", size = 600, ms = 8000 } ]
[[skill]]
id = "pulse"
cooldown_ms = 60000
steps = [
  { at_ms = 0, do = "telegraph", shape = "circle", size = 150, ms = 5000 },
  { at_ms = 1500, do = "telegraph", shape = "circle", size = 250, ms = 5000 },
]
"#;

/// A sweeper: a sweep, three circles a second apart over 5 seconds, runs in
/// the background of its first phase and as its second's skill, which can
/// start again half a second after the last start, beside the first.
const SWEEPER: &str = r#"format = 1
id = "sweeper"
name = "Sweeper"
attitude = "hostile"
[stats]
hp = 1000
ship = 6
[behaviour]
initial = "i"
aggro_radius = 400
states = [ { id = "i", kind = "idle" } ]
[[phase]]
id = "one"
until_hp = 0.8
background = ["sweep"]
[[phase]]
id = "two"
until_hp = 0.5
skills = ["sweep"]
[[phase]]
id = "three"
[[skill]]
id = "sweep"
cooldown_ms = 500
steps = [
  { at_ms = 0, do = "telegraph", shape = "circle", size = 100, ms = 3000 },
  { at_ms = 1000, do = "telegraph", shape = "circle", size = 200, ms = 3000 },
  { at_ms = 2000, do = "telegraph", shape = "circle", size = 300, ms = 3000 },
]
"#;

/// The lancer with an encounter on the yard, which resets a second after
/// the last player leaves it.
fn warlancer() -> String {
    LANCER
        .replace("\"lancer\"", "\"warlancer\"")
        .replace("\"Lancer\"", "\"War Lancer\"")
        + "[encounter]\ntrigger = \"yard\"\nreset_after = 1\n"
}

/// A quiet trader: no fight, no phases, a shop marker.
const TRADER: &str = r#"format = 1
id = "trader"
name = "Trader Oll"
level = 3
attitude = "friendly"
prominence = 2
marker = "shop"
[stats]
hp = 400
ship = 2
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
"#;

const PLACES: &str = "[circle]\nyard = { x = 8192, y = 8192, r = 500 }\n";

const GROUPS: &str = "[default]\ncmd_npc = 1\nmanagenpcs\n";

const HUD_PACK: &str = "example.npc-hud";

static HUD_ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(HUD_PACK, "1.0.0", "game_hud = \"0.3.0\"", &[]));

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

/// An ogre whose health, phase break and hard enrage are the pack's
/// settings, prominence 1. Its soft enrage names a standard setting, which a
/// reference cannot: its default stands.
const OGRE: &str = r#"format = 1
id = "ogre"
name = "Ogre"
attitude = "hostile"
prominence = 1
[stats]
hp = { setting = "OgreHp", default = 1000 }
ship = 7
[behaviour]
initial = "i"
aggro_radius = 400
states = [ { id = "i", kind = "idle" } ]
[enrage]
soft_at = { setting = "XpScale", default = 30 }
hard_at = { setting = "OgreRage", default = 60 }
[[phase]]
id = "one"
until_hp = { setting = "OgreBreak", default = 0.5 }
[[phase]]
id = "two"
"#;

/// The pack's module manifest: its settings.
const MANIFEST: &str = r#"id = "yard"
name = "Yard"
version = "1.0.0"
api = "0.4.0"

[[setting]]
key = "OgreHp"
type = "int"
label = "Ogre health"
default = 1000
min = 100
max = 100000

[[setting]]
key = "OgreBreak"
type = "number"
label = "Ogre phase break"
default = 0.5
min = 0.1
max = 5

[[setting]]
key = "OgreRage"
type = "int"
label = "Ogre hard enrage"
default = 60
min = 10
max = 600
"#;

/// A zone whose public arena has the NPC pack and the spawn lines `spawns`.
fn zone(spawns: &str) -> TempDir {
    zone_with(spawns, "")
}

/// The same, with the pack's module manifest and `settings` in the arena's
/// section for the pack.
fn zone_with(spawns: &str, settings: &str) -> TempDir {
    zone_manifest(spawns, settings, MANIFEST)
}

/// The same, with the module manifest `manifest`.
fn zone_manifest(spawns: &str, settings: &str, manifest: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-npc-hud-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let global = format!(
        "[Chat]\nMessageReliable = 1\nFloodLimit = 0\n[Packs]\nOptional = {HUD_PACK} 1.0.0\n"
    );
    let mut arena = format!("[General]\nMap = yard.lvl\n[Npc]\nPacks = packs/yard.npcs\n{spawns}");
    if !settings.is_empty() {
        arena.push_str(&format!("\n[yard.npcs]\n{settings}"));
    }
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("conf/global.conf".into(), global.into_bytes()),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        ("conf/groupdef.conf".into(), GROUPS.as_bytes().to_vec()),
        ("conf/staff.conf".into(), Vec::new()),
        ("arenas/(default)/arena.conf".into(), arena.into_bytes()),
        (
            "maps/yard.lvl".into(),
            oss_formats::Level::default().to_bytes(),
        ),
        (format!("packs/{HUD_PACK}-1.0.0.zip"), HUD_ARCHIVE.clone()),
        (
            "packs/yard.npcs/server/places.toml".into(),
            PLACES.as_bytes().to_vec(),
        ),
        (
            "packs/yard.npcs/server/npcs/colossus.npc.toml".into(),
            COLOSSUS.as_bytes().to_vec(),
        ),
        (
            "packs/yard.npcs/server/npcs/brute.npc.toml".into(),
            BRUTE.as_bytes().to_vec(),
        ),
        (
            "packs/yard.npcs/server/npcs/skitter.npc.toml".into(),
            SKITTER.as_bytes().to_vec(),
        ),
        (
            "packs/yard.npcs/server/npcs/lancer.npc.toml".into(),
            LANCER.as_bytes().to_vec(),
        ),
        (
            "packs/yard.npcs/server/npcs/warlancer.npc.toml".into(),
            warlancer().into_bytes(),
        ),
        (
            "packs/yard.npcs/server/npcs/spinner.npc.toml".into(),
            SPINNER.as_bytes().to_vec(),
        ),
        (
            "packs/yard.npcs/server/npcs/pulser.npc.toml".into(),
            PULSER.as_bytes().to_vec(),
        ),
        (
            "packs/yard.npcs/server/npcs/sweeper.npc.toml".into(),
            SWEEPER.as_bytes().to_vec(),
        ),
        (
            "packs/yard.npcs/server/npcs/trader.npc.toml".into(),
            TRADER.as_bytes().to_vec(),
        ),
    ];
    if !settings.is_empty() {
        files.push((
            "packs/yard.npcs/server/module.toml".into(),
            manifest.as_bytes().to_vec(),
        ));
        files.push((
            "packs/yard.npcs/server/npcs/ogre.npc.toml".into(),
            OGRE.as_bytes().to_vec(),
        ));
    }
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

/// What a player was sent of the HUD's NPC messages, and their chat.
#[derive(Debug, Default)]
struct Seen {
    units: Vec<(u16, Option<Unit>)>,
    hits: Vec<Hit>,
    telegraphs: Vec<(u8, Option<Telegraph>)>,
    banners: Vec<(Style, String)>,
    chat: Vec<String>,
}

impl Seen {
    /// The last state of unit `id` sent, `None` if it was removed.
    fn unit(&self, id: u16) -> Option<&Unit> {
        self.units
            .iter()
            .rev()
            .find(|(u, _)| *u == id)
            .and_then(|(_, x)| x.as_ref())
    }

    fn removed(&self, id: u16) -> bool {
        self.units.iter().any(|(u, x)| *u == id && x.is_none())
    }

    fn banner(&self, text: &str) -> Option<Style> {
        self.banners
            .iter()
            .find(|(_, t)| t == text)
            .map(|(s, _)| *s)
    }

    /// True when nothing of the 0.3.0 HUD came.
    fn no_hud(&self) -> bool {
        self.units.is_empty()
            && self.hits.is_empty()
            && self.telegraphs.is_empty()
            && self.banners.is_empty()
    }
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    _dir: TempDir,
}

impl H {
    fn new(spawns: &str) -> Self {
        Self::built(zone(spawns))
    }

    /// With the pack's module manifest, its ogre, and `settings` in the
    /// arena's section for the pack.
    fn with(spawns: &str, settings: &str) -> Self {
        Self::built(zone_with(spawns, settings))
    }

    fn built(dir: TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "lua", "shipvisual", "fake", "npc"]);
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

    fn arena(&self) -> ArenaId {
        self.zone.arenas.ids().into_iter().next().expect("an arena")
    }

    /// Logs in (with the HUD pack when `granted`), enters the public arena
    /// in a ship and flies to (`x`, `y`).
    fn join(&mut self, name: &str, granted: bool, (x, y): (i16, i16)) -> PlayerId {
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
        if granted {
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
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            arena: FixedStr::new(b""),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(20);
        self.move_to(p, x, y);
        self.tick(2);
        if granted {
            assert!(
                hud::npc_pack(&self.zone, p).is_some(),
                "{name} holds the HUD"
            );
        }
        p
    }

    fn move_to(&mut self, p: PlayerId, x: i16, y: i16) {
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
    }

    /// Ticks `n` times with each of `held` kept where it is, so the world
    /// keeps them alive and present.
    fn run(&mut self, held: &[(PlayerId, (i16, i16))], n: u64) {
        for i in 0..n {
            if i % 10 == 0 {
                for &(p, (x, y)) in held {
                    self.move_to(p, x, y);
                }
            }
            self.tick(1);
        }
    }

    /// What `p` was sent since the last call.
    fn seen(&mut self, p: PlayerId) -> Seen {
        let mut s = Seen::default();
        for (d, _) in self.lo.take(p) {
            match d.first() {
                Some(&s2c::kind::CHAT) => {
                    let c = S2CChat::decode(&d).expect("chat").0;
                    s.chat.push(String::from_utf8_lossy(&c.text).into_owned());
                }
                Some(&ext::TYPE) => {
                    let Ok(f) = Frame::decode(&d, Via::DATAGRAM) else {
                        continue;
                    };
                    let ExtMessage::Data(b) = f.message else {
                        continue;
                    };
                    match hud::decode(&b) {
                        Ok(Message::Unit { id, unit }) => s.units.push((id, unit)),
                        Ok(Message::Hit(h)) => s.hits.push(h),
                        Ok(Message::Telegraph { id, telegraph }) => {
                            s.telegraphs.push((id, telegraph));
                        }
                        Ok(Message::Banner { style, text, .. }) => {
                            s.banners
                                .push((style, String::from_utf8_lossy(&text).into_owned()));
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        s
    }

    /// A shot of `p`'s landing on NPC `n` (on `part`), as the weapon tap
    /// reports it.
    fn hit(&mut self, n: usize, p: PlayerId, part: Option<&str>, damage: i64) {
        let a = self.arena();
        npc::with(&self.zone, |w| {
            w.arenas
                .get_mut(&a)
                .expect("a world")
                .world
                .run(|eng| eng.hit(n, i64::from(p.0), part, "bullet", damage))
        })
        .expect("loaded");
    }

    fn command(&mut self, p: PlayerId, text: &str) -> Vec<String> {
        self.command_seen(p, text).chat
    }

    /// Everything `p` was sent while running command `text`.
    fn command_seen(&mut self, p: PlayerId, text: &str) -> Seen {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(2);
        self.seen(p)
    }

    /// The fake player that is the body of the NPC named `name`.
    fn body(&self, name: &str) -> PlayerId {
        let f: Vec<PlayerId> = self
            .zone
            .players
            .iter()
            .filter(|p| p.kind == ClientKind::Fake && p.name == name)
            .map(|p| p.id)
            .collect();
        assert_eq!(f.len(), 1, "one fake named {name}");
        f[0]
    }
}

const IN_YARD: (i16, i16) = (8192, 8400);
const FAR: (i16, i16) = (12000, 12000);
const BETWEEN: (i16, i16) = (8600, 8600);

/// A notch at `fraction` of the health bar.
fn notch(fraction: f64) -> u16 {
    (fraction * 65535.0).round() as u16
}

#[test]
fn a_boss_unit_follows_its_engage_and_phases_with_banners() {
    let mut h = H::new("Spawn1 = colossus 8192 8192\n");
    let ann = h.join("Ann", true, FAR);
    h.run(&[(ann, FAR)], 30);
    let body = h.body("Iron Colossus");
    let s = h.seen(ann);
    let u = s.unit(0).expect("the colossus's unit, before the fight");
    assert_eq!(u.pid, Some(body.0), "it rides the body");
    assert_eq!(u.name, b"Iron Colossus");
    assert_eq!(u.title, b"Breaker of Hulls");
    assert_eq!(
        (u.level, u.prominence, u.attitude, u.marker),
        (30, 4, Attitude::Hostile, UnitMarker::None)
    );
    assert_eq!(u.flags & unit_flags::ELITE, unit_flags::ELITE);
    assert_eq!(u.flags & unit_flags::ENGAGED, 0);
    assert_eq!((u.hp, u.hp_max), (10000, 10000));
    assert_eq!(u.notches, vec![notch(0.5)]);
    assert_eq!((u.phase, u.phases), (0, 0), "no phase before the engage");
    assert_eq!(u.enrage_s, None);

    // flying into the yard engages it
    h.move_to(ann, IN_YARD.0, IN_YARD.1);
    h.run(&[(ann, IN_YARD)], 50);
    let s = h.seen(ann);
    assert_eq!(
        s.banner("Iron Colossus"),
        Some(Style::Boss),
        "{:?}",
        s.banners
    );
    assert_eq!(s.banner("The colossus stirs"), Some(Style::Boss));
    let u = s.unit(0).expect("unit");
    assert_eq!((u.phase, u.phases), (1, 2));
    assert_eq!(u.flags & unit_flags::ENGAGED, unit_flags::ENGAGED);
    assert_eq!(
        u.flags & unit_flags::YOU_ARE_TARGET,
        unit_flags::YOU_ARE_TARGET
    );
    let clock = u.enrage_s.expect("the enrage clock runs");
    assert!((59..=60).contains(&clock), "{clock}");
    let said = h.command(ann, "?npc status 0");
    assert_eq!(
        said.last().map(String::as_str),
        Some(format!("target {}, phase 1, encounter engaged", ann.0).as_str()),
        "{said:?}"
    );

    // the clock counts down
    h.run(&[(ann, IN_YARD)], 300);
    let u = h.seen(ann).unit(0).cloned().expect("unit");
    let later = u.enrage_s.expect("still running");
    assert!(later + 2 <= clock, "{later} after {clock}");

    // past half health: phase two
    h.hit(0, ann, None, 6000);
    h.run(&[(ann, IN_YARD)], 20);
    let s = h.seen(ann);
    assert_eq!(s.banner("The colossus breaks loose"), Some(Style::Boss));
    let u = s.unit(0).expect("unit");
    assert_eq!((u.phase, u.phases), (2, 2));
    assert_eq!(u.hp, 4000);
}

/// Joins Ann (granted) and flies her into the yard, so the colossus engages.
fn engaged(h: &mut H) -> PlayerId {
    let ann = h.join("Ann", true, IN_YARD);
    h.run(&[(ann, IN_YARD)], 50);
    h.seen(ann);
    ann
}

#[test]
fn hits_go_to_the_shooter_alone_with_their_part_and_kind() {
    let mut h = H::new("Spawn1 = colossus 8192 8192\n");
    let ann = engaged(&mut h);
    let cy = h.join("Cy", true, IN_YARD);
    h.run(&[(ann, IN_YARD), (cy, IN_YARD)], 20);
    h.seen(ann);
    h.seen(cy);

    h.hit(0, ann, None, 100);
    h.run(&[(ann, IN_YARD), (cy, IN_YARD)], 5);
    h.hit(0, ann, Some("core"), 100);
    h.run(&[(ann, IN_YARD), (cy, IN_YARD)], 5);
    let s = h.seen(ann);
    let at = |h: &Hit| (h.unit, h.part, h.kind, h.amount);
    assert_eq!(
        s.hits.iter().map(at).collect::<Vec<_>>(),
        vec![(0, 0, HitKind::Hit, 100), (0, 1, HitKind::WeakPoint, 200)],
    );
    assert_eq!((s.hits[0].x, s.hits[0].y), (8192, 8192), "at the NPC");
    assert!(h.seen(cy).hits.is_empty(), "Cy shot nothing");
}

#[test]
fn telegraphs_reach_the_players_near_and_say_banners_everyone() {
    let mut h = H::new("Spawn1 = colossus 8192 8192\n");
    let dee = h.join("Dee", true, FAR);
    let ann = h.join("Ann", true, IN_YARD);
    // the first slam comes once phase one starts
    h.run(&[(ann, IN_YARD), (dee, FAR)], 60);
    let near = h.seen(ann);
    let far = h.seen(dee);
    let (id, t) = near
        .telegraphs
        .iter()
        .find_map(|(id, t)| t.map(|t| (*id, t)))
        .expect("a telegraph near the colossus");
    assert_eq!(id, 0, "the arena's first telegraph id");
    assert_eq!(
        (t.shape, t.unit, t.x, t.y, t.size, t.ms),
        (Shape::Circle, Some(0), 8192, 8192, 200, 500)
    );
    assert!(
        far.telegraphs.iter().all(|(_, t)| t.is_none()),
        "Dee is out of range: {:?}",
        far.telegraphs
    );
    assert_eq!(near.banner("Brace!"), Some(Style::Info));
    assert_eq!(
        far.banner("Brace!"),
        Some(Style::Info),
        "a banner is arena-wide"
    );

    // the next slam takes the next id
    h.run(&[(ann, IN_YARD), (dee, FAR)], 320);
    let ids: Vec<u8> = h
        .seen(ann)
        .telegraphs
        .iter()
        .filter(|(_, t)| t.is_some())
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(ids.first(), Some(&1), "{ids:?}");
}

#[test]
fn a_classic_client_is_sent_none_of_it() {
    let mut h = H::new("Spawn1 = colossus 8192 8192\n");
    let bo = h.join("Bo", false, IN_YARD);
    let ann = h.join("Ann", true, IN_YARD);
    h.run(&[(ann, IN_YARD), (bo, IN_YARD)], 60);
    h.hit(0, bo, None, 6000);
    h.run(&[(ann, IN_YARD), (bo, IN_YARD)], 20);
    let classic = h.seen(bo);
    assert!(classic.no_hud(), "{classic:?}");
    let granted = h.seen(ann);
    assert!(granted.unit(0).is_some() && !granted.banners.is_empty());
}

#[test]
fn a_dead_npc_shows_defeated_and_is_removed_three_seconds_later() {
    let mut h = H::new("Spawn1 = colossus 8192 8192\n");
    let ann = engaged(&mut h);
    h.hit(0, ann, None, 20000);
    // set within 100 ms, and sent at the host's next send
    h.run(&[(ann, IN_YARD)], 20);
    let s = h.seen(ann);
    assert_eq!(s.hits.last().map(|x| x.kind), Some(HitKind::Kill));
    let u = s.unit(0).expect("the defeated unit");
    assert_eq!(u.flags & unit_flags::DEFEATED, unit_flags::DEFEATED);
    assert_eq!(
        (u.hp, u.hp_max, u.pid, u.x, u.y),
        (0, 10000, None, 8192, 8192),
        "where it died"
    );
    // still shown 2.5 seconds after it died
    h.run(&[(ann, IN_YARD)], 230);
    assert!(!h.seen(ann).removed(0), "too soon");
    h.run(&[(ann, IN_YARD)], 80);
    assert!(h.seen(ann).removed(0), "gone 3 seconds after");
    // its encounter stays defeated until it respawns (the target and phase
    // are the engine's, kept on the dead NPC)
    let said = h.command(ann, "?npc status 0");
    assert_eq!(
        said.last().map(String::as_str),
        Some(format!("target {}, phase 1, encounter defeated", ann.0).as_str()),
        "{said:?}"
    );
}

#[test]
fn a_despawn_or_a_dropped_world_removes_the_unit_without_waiting() {
    let mut h = H::new("Spawn1 = colossus 8192 8192\nSpawn2 = colossus 9000 9000\n");
    // near both, outside the yard; a boss is sent arena-wide, so only the
    // removal takes its unit away
    let ann = h.join("Ann", true, BETWEEN);
    h.run(&[(ann, BETWEEN)], 20);
    let s = h.seen(ann);
    assert!(s.unit(0).is_some() && s.unit(1).is_some(), "{:?}", s.units);

    let mut s = h.command_seen(ann, "?npc despawn 1");
    // the host sends units every 100 ms
    h.tick(10);
    s.units.extend(h.seen(ann).units);
    assert!(s.removed(1), "{:?}", s.units);
    assert!(!s.removed(0));

    let a = h.arena();
    let mut npcs = npc::take(&h.zone).expect("loaded");
    let mut st = npcs.arenas.remove(&a).expect("a world");
    world::end_all(&mut h.zone, &mut st);
    npc::put(&mut h.zone, npcs);
    h.tick(10);
    assert!(h.seen(ann).removed(0));
}

#[test]
fn an_npc_without_an_encounter_shows_its_file_and_no_encounter_state() {
    let mut h = H::new("Spawn1 = trader 8192 8192\n");
    let ann = h.join("Ann", true, IN_YARD);
    h.run(&[(ann, IN_YARD)], 20);
    let s = h.seen(ann);
    let u = s.unit(0).expect("the trader's unit");
    assert_eq!(u.name, b"Trader Oll");
    assert!(u.title.is_empty());
    assert_eq!(
        (u.level, u.prominence, u.attitude, u.marker),
        (3, 2, Attitude::Friendly, UnitMarker::Shop)
    );
    assert_eq!((u.phases, u.enrage_s, u.flags), (0, None, 0));
    assert!(u.notches.is_empty());
    let said = h.command(ann, "?npc status 0");
    assert_eq!(
        said.last().map(String::as_str),
        Some("target null, phase 0")
    );
}

#[test]
fn a_reset_encounter_clears_the_phase_engage_and_enrage_clock() {
    let mut h = H::new("Spawn1 = colossus 8192 8192\n");
    let ann = engaged(&mut h);
    // out of the yard for its 2 s reset_after
    h.move_to(ann, FAR.0, FAR.1);
    h.run(&[(ann, FAR)], 300);
    let s = h.seen(ann);
    let u = s.unit(0).expect("unit");
    assert_eq!((u.phase, u.phases, u.enrage_s), (0, 0, None), "{u:?}");
    assert_eq!(
        u.flags & (unit_flags::ENGAGED | unit_flags::YOU_ARE_TARGET),
        0
    );
    let said = h.command(ann, "?npc status 0");
    assert_eq!(
        said.last().map(String::as_str),
        Some("target null, phase 0, encounter idle")
    );
}

#[test]
fn an_aggro_engages_shield_and_enrage_show_and_a_blocked_hit_engages_no_one() {
    const NEAR: (i16, i16) = (8192, 8392);
    let mut h = H::new("Spawn1 = brute 8192 8192\n");
    let ann = h.join("Ann", true, NEAR);
    let cy = h.join("Cy", true, FAR);
    h.run(&[(ann, NEAR), (cy, FAR)], 30);
    let s = h.seen(ann);
    let u = s.unit(0).expect("unit");
    assert_eq!(
        u.flags & (unit_flags::ENGAGED | unit_flags::YOU_ARE_TARGET | unit_flags::SHIELDED),
        unit_flags::ENGAGED | unit_flags::YOU_ARE_TARGET | unit_flags::SHIELDED,
        "{u:?}"
    );
    assert_eq!(u.enrage_s, Some(1), "soft enrage 1 s after the aggro");
    let (_, t) = s
        .telegraphs
        .iter()
        .find_map(|(id, t)| t.map(|t| (*id, t)))
        .expect("the guard's line");
    assert_eq!(
        (t.shape, t.size, t.size2),
        (Shape::Line, 400, 16),
        "a line's width defaults to 16"
    );

    // Cy, out of range of the brute, shoots it through its shield
    h.hit(0, cy, None, 100);
    h.run(&[(ann, NEAR), (cy, FAR)], 20);
    let seen = h.seen(cy);
    assert_eq!(
        seen.hits
            .iter()
            .map(|x| (x.kind, x.amount))
            .collect::<Vec<_>>(),
        vec![(HitKind::Blocked, 0)]
    );
    // a boss bar, sent arena-wide: Cy sees it, not engaged
    let u = seen.unit(0).expect("Cy's view of the brute");
    assert_eq!(
        u.flags & unit_flags::ENGAGED,
        0,
        "a blocked hit does not engage"
    );

    // soft, then hard: the clock stops
    h.run(&[(ann, NEAR), (cy, FAR)], 220);
    let u = h.seen(ann).unit(0).cloned().expect("unit");
    assert_eq!(u.flags & unit_flags::ENRAGED, unit_flags::ENRAGED);
    assert_eq!(u.enrage_s, None, "{u:?}");

    // with no respawn, the engine lets it go at once: its unit keeps its
    // full health
    h.hit(0, ann, None, 50000);
    h.run(&[(ann, NEAR), (cy, FAR)], 20);
    let u = h.seen(ann).unit(0).cloned().expect("the defeated unit");
    assert_eq!(
        (u.flags & unit_flags::DEFEATED, u.hp, u.hp_max),
        (unit_flags::DEFEATED, 0, 2000)
    );
}

#[test]
fn a_return_state_drops_its_target_and_threat() {
    const NEAR: (i16, i16) = (8192, 8392);
    let mut h = H::new("Spawn1 = skitter 8192 8192\n");
    let ann = h.join("Ann", true, NEAR);
    h.run(&[(ann, NEAR)], 40);
    // it took Ann as its target: only its aggro leads home
    let a = h.arena();
    let state = npc::with(&h.zone, |w| {
        w.arenas
            .get(&a)
            .expect("a world")
            .world
            .run(|eng| eng.summary())
            .expect("the world is free")[0]["state"]
            .clone()
    })
    .expect("loaded");
    assert_eq!(state, "home");
    let s = h.seen(ann);
    let u = s.unit(0).expect("unit");
    assert_eq!(
        u.flags & (unit_flags::ENGAGED | unit_flags::YOU_ARE_TARGET),
        0,
        "{:?}",
        s.units
    );
}

#[test]
fn an_npc_killed_before_its_unit_is_first_set_keeps_its_full_health() {
    let mut h = H::new("");
    let ann = h.join("Ann", true, FAR);
    // spawned and killed in the same tick, before any refresh
    let mut buf = Vec::new();
    c2s::C2SChat(ChatBody {
        kind: chat_type::PUBLIC,
        sound: 0,
        pid: 0,
        text: b"?npc spawn brute 12100 12000".to_vec(),
    })
    .encode(&mut buf);
    h.send(ann, &buf);
    h.hit(0, ann, None, 50000);
    h.run(&[(ann, FAR)], 20);
    let s = h.seen(ann);
    let u = s.unit(0).expect("the defeated unit");
    assert_eq!(
        (u.flags & unit_flags::DEFEATED, u.hp, u.hp_max),
        (unit_flags::DEFEATED, 0, 2000),
        "{:?}",
        s.units
    );
}

const BY_LANCER: (i16, i16) = (8192, 8392);

/// Joins Ann beside a lancer at (8192, 8192), which aggroes and marks its
/// lane and glow. Returns Ann, and the ids of the lane and the glow.
fn marked(h: &mut H) -> (PlayerId, u8, u8) {
    let ann = h.join("Ann", true, BY_LANCER);
    h.run(&[(ann, BY_LANCER)], 30);
    let s = h.seen(ann);
    let id = |shape| {
        s.telegraphs
            .iter()
            .find_map(|(id, t)| t.filter(|t| t.shape == shape).map(|_| *id))
            .unwrap_or_else(|| panic!("a {shape:?}: {:?}", s.telegraphs))
    };
    (ann, id(Shape::Lane), id(Shape::Circle))
}

/// The ids `p` was sent cancels of since the last look.
fn cancels(h: &mut H, p: PlayerId) -> Vec<u8> {
    h.seen(p)
        .telegraphs
        .iter()
        .filter(|(_, t)| t.is_none())
        .map(|(id, _)| *id)
        .collect()
}

#[test]
fn a_dead_npc_s_telegraphs_are_cancelled_while_they_show() {
    let mut h = H::new("Spawn1 = lancer 8192 8192\n");
    let (ann, lane, glow) = marked(&mut h);
    h.hit(0, ann, None, 5000);
    h.run(&[(ann, BY_LANCER)], 5);
    let mut got = cancels(&mut h, ann);
    got.sort_unstable();
    let mut want = vec![lane, glow];
    want.sort_unstable();
    assert_eq!(got, want);
}

#[test]
fn a_telegraph_that_has_run_out_is_not_cancelled() {
    let mut h = H::new("Spawn1 = colossus 8192 8192\n");
    let ann = h.join("Ann", true, IN_YARD);
    h.run(&[(ann, IN_YARD)], 60);
    assert!(h.seen(ann).telegraphs.iter().any(|(_, t)| t.is_some()));
    // the slam's 500 ms are over, and its next is 3 s off
    h.run(&[(ann, IN_YARD)], 100);
    h.seen(ann);
    h.hit(0, ann, None, 20000);
    h.run(&[(ann, IN_YARD)], 5);
    assert_eq!(cancels(&mut h, ann), Vec::<u8>::new());
}

#[test]
fn a_despawn_a_dropped_world_or_a_reset_cancels_them() {
    let mut h = H::new("Spawn1 = lancer 8192 8192\n");
    let (ann, lane, glow) = marked(&mut h);
    let mut got: Vec<u8> = h
        .command_seen(ann, "?npc despawn 0")
        .telegraphs
        .iter()
        .filter(|(_, t)| t.is_none())
        .map(|(id, _)| *id)
        .collect();
    got.sort_unstable();
    assert_eq!(
        got,
        {
            let mut w = vec![lane, glow];
            w.sort_unstable();
            w
        },
        "despawned"
    );

    let mut h = H::new("Spawn1 = lancer 8192 8192\n");
    let (ann, lane, glow) = marked(&mut h);
    let a = h.arena();
    let mut npcs = npc::take(&h.zone).expect("loaded");
    let mut st = npcs.arenas.remove(&a).expect("a world");
    world::end_all(&mut h.zone, &mut st);
    npc::put(&mut h.zone, npcs);
    h.tick(1);
    let mut got = cancels(&mut h, ann);
    got.sort_unstable();
    assert_eq!(
        got,
        {
            let mut w = vec![lane, glow];
            w.sort_unstable();
            w
        },
        "dropped"
    );

    let mut h = H::new("Spawn1 = lancer 8192 8192\n");
    let (ann, lane, glow) = marked(&mut h);
    let mut got: Vec<u8> = h
        .command_seen(ann, "?npc reset 0")
        .telegraphs
        .iter()
        .filter(|(_, t)| t.is_none())
        .map(|(id, _)| *id)
        .collect();
    got.extend(cancels(&mut h, ann));
    got.sort_unstable();
    assert_eq!(
        got,
        {
            let mut w = vec![lane, glow];
            w.sort_unstable();
            w
        },
        "reset"
    );
}

#[test]
fn a_phase_change_or_hard_enrage_cancels_only_the_running_skill_s() {
    let mut h = H::new("Spawn1 = lancer 8192 8192\n");
    let (ann, lane, _glow) = marked(&mut h);
    h.hit(0, ann, None, 600);
    h.run(&[(ann, BY_LANCER)], 5);
    assert_eq!(
        cancels(&mut h, ann),
        vec![lane],
        "phase two: the glow goes on"
    );

    let mut h = H::new("Spawn1 = lancer 8192 8192\n");
    let (ann, lane, _glow) = marked(&mut h);
    // hard enrage 3 s after the aggro
    h.run(&[(ann, BY_LANCER)], 300);
    assert_eq!(
        cancels(&mut h, ann),
        vec![lane],
        "hard enrage: the glow goes on"
    );
}

#[test]
fn a_return_state_or_an_encounter_reset_cancels_them_all() {
    let mut h = H::new("Spawn1 = lancer 8192 8192\n");
    let (ann, lane, glow) = marked(&mut h);
    // into phase two: the lane goes, and leaving phase one marks the ring
    h.hit(0, ann, None, 600);
    h.run(&[(ann, BY_LANCER)], 5);
    let s = h.seen(ann);
    let ring = s
        .telegraphs
        .iter()
        .find_map(|(id, t)| t.filter(|t| t.shape == Shape::Ring).map(|_| *id))
        .expect("the ring");
    assert!(s.telegraphs.contains(&(lane, None)), "{:?}", s.telegraphs);
    // below a fifth: the return stops the glow, a skill, and keeps the
    // ring, its sequence
    h.hit(0, ann, None, 250);
    h.run(&[(ann, BY_LANCER)], 5);
    assert_eq!(
        cancels(&mut h, ann),
        vec![glow],
        "return; the ring is {ring}"
    );

    let mut h = H::new("Spawn1 = warlancer 8192 8192\n");
    let (ann, lane, glow) = marked(&mut h);
    h.move_to(ann, FAR.0, FAR.1);
    // out of the yard for its 1 s reset_after, well inside the 5 s marks;
    // Ann is far, but the marks went to her
    h.run(&[(ann, FAR)], 150);
    let mut got = cancels(&mut h, ann);
    got.sort_unstable();
    let mut want = vec![lane, glow];
    want.sort_unstable();
    assert_eq!(got, want, "encounter reset");
}

#[test]
fn one_npc_s_cancels_leave_another_s_telegraphs() {
    // two lancers, both within aggro range of Ann
    let mut h = H::new("Spawn1 = lancer 8192 8192\nSpawn2 = lancer 8192 8592\n");
    let ann = h.join("Ann", true, BY_LANCER);
    h.run(&[(ann, BY_LANCER)], 30);
    let s = h.seen(ann);
    let of = |unit| {
        let mut ids: Vec<u8> = s
            .telegraphs
            .iter()
            .filter(|(_, t)| t.is_some_and(|t| t.unit == Some(unit)))
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids
    };
    let (first, second) = (of(0), of(1));
    assert_eq!((first.len(), second.len()), (2, 2), "{:?}", s.telegraphs);
    h.hit(0, ann, None, 5000);
    h.run(&[(ann, BY_LANCER)], 5);
    let mut got = cancels(&mut h, ann);
    got.sort_unstable();
    assert_eq!(got, first, "only the dead lancer's");
}

#[test]
fn a_new_sequence_cancels_the_last_s_telegraphs_only() {
    let mut h = H::new("Spawn1 = lancer 8192 8192\n");
    let (ann, _lane, _glow) = marked(&mut h);
    // into phase two: the lane goes, leaving phase one marks the ring
    h.hit(0, ann, None, 600);
    h.run(&[(ann, BY_LANCER)], 5);
    let s = h.seen(ann);
    let ring = s
        .telegraphs
        .iter()
        .find_map(|(id, t)| t.filter(|t| t.shape == Shape::Ring).map(|_| *id))
        .expect("the ring");
    // the plate's on_destroy replaces that sequence
    h.hit(0, ann, Some("plate"), 200);
    h.run(&[(ann, BY_LANCER)], 5);
    let s = h.seen(ann);
    assert!(
        s.telegraphs
            .iter()
            .any(|(_, t)| t.is_some_and(|t| t.shape == Shape::Line)),
        "the plate's line: {:?}",
        s.telegraphs
    );
    let got: Vec<u8> = s
        .telegraphs
        .iter()
        .filter(|(_, t)| t.is_none())
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(got, vec![ring]);
}

#[test]
fn a_cancel_goes_only_to_the_players_still_showing_it() {
    // a spinner 4000 pixels east, beyond a telegraph's range of Ann
    let mut h = H::new("Spawn1 = lancer 8192 8192\nSpawn2 = spinner 12192 8192\n");
    let (ann, lane, glow) = marked(&mut h);
    // Bob, by the spinner: its 16 lines take every id, the lancer's too,
    // but only for Bob
    let by_spinner = (12192, 8392);
    let bob = h.join("Bob", true, by_spinner);
    h.run(&[(ann, BY_LANCER), (bob, by_spinner)], 30);
    let lines = h
        .seen(bob)
        .telegraphs
        .iter()
        .filter(|(_, t)| t.is_some())
        .count();
    assert_eq!(lines, 16);
    assert_eq!(h.seen(ann).telegraphs, vec![]);
    // the spinner dies: Bob's lines are cancelled, Ann keeps the lancer's
    h.hit(1, bob, None, 5000);
    h.run(&[(ann, BY_LANCER), (bob, by_spinner)], 5);
    assert_eq!(cancels(&mut h, bob).len(), 16);
    assert_eq!(
        cancels(&mut h, ann),
        Vec::<u8>::new(),
        "Ann still shows the lancer's"
    );
    // the lancer dies: Ann's are cancelled, and Bob shows none of them
    h.hit(0, ann, None, 5000);
    h.run(&[(ann, BY_LANCER), (bob, by_spinner)], 5);
    let mut got = cancels(&mut h, ann);
    got.sort_unstable();
    let mut want = vec![lane, glow];
    want.sort_unstable();
    assert_eq!(got, want);
    assert_eq!(cancels(&mut h, bob), Vec::<u8>::new());
}

/// The ids of the telegraphs of `shape` in `s`.
fn ids_of(s: &Seen, shape: Shape) -> Vec<u8> {
    s.telegraphs
        .iter()
        .filter(|(_, t)| t.is_some_and(|t| t.shape == shape))
        .map(|(id, _)| *id)
        .collect()
}

#[test]
fn a_background_run_stays_background_after_its_phase() {
    let mut h = H::new("Spawn1 = pulser 8192 8192\n");
    let ann = h.join("Ann", true, BY_LANCER);
    h.run(&[(ann, BY_LANCER)], 30);
    assert_eq!(
        ids_of(&h.seen(ann), Shape::Circle).len(),
        1,
        "the first pulse"
    );
    // into phase two, which has no background: the pulse runs on
    h.hit(0, ann, None, 300);
    h.run(&[(ann, BY_LANCER)], 150);
    let s = h.seen(ann);
    assert_eq!(
        ids_of(&s, Shape::Circle).len(),
        1,
        "the second pulse: {:?}",
        s.telegraphs
    );
    assert!(
        s.telegraphs.iter().all(|(_, t)| t.is_some()),
        "{:?}",
        s.telegraphs
    );
    // the hard enrage stops the running skill, not the pulse
    h.run(&[(ann, BY_LANCER)], 150);
    let s = h.seen(ann);
    let u = s
        .units
        .iter()
        .rev()
        .find_map(|(id, u)| u.as_ref().filter(|_| *id == 0))
        .expect("the pulser");
    assert_eq!(u.flags & unit_flags::ENRAGED, unit_flags::ENRAGED);
    assert_eq!(u.enrage_s, None, "hard");
    assert!(
        s.telegraphs.iter().all(|(_, t)| t.is_some()),
        "{:?}",
        s.telegraphs
    );
}

#[test]
fn a_phase_with_no_steps_keeps_the_sequence_and_one_with_steps_ends_it() {
    let mut h = H::new("Spawn1 = pulser 8192 8192\n");
    let ann = h.join("Ann", true, BY_LANCER);
    h.run(&[(ann, BY_LANCER)], 30);
    h.hit(0, ann, None, 300);
    h.run(&[(ann, BY_LANCER)], 5);
    // leaving phase two marks the ring
    h.hit(0, ann, None, 150);
    h.run(&[(ann, BY_LANCER)], 5);
    let ring = ids_of(&h.seen(ann), Shape::Ring);
    assert_eq!(ring.len(), 1);
    // three to four: neither has steps, so the ring's sequence goes on
    h.hit(0, ann, None, 200);
    h.run(&[(ann, BY_LANCER)], 5);
    let got = cancels(&mut h, ann);
    assert!(!got.contains(&ring[0]), "{got:?}");
    // four to five: five's on_enter starts a new sequence
    h.hit(0, ann, None, 200);
    h.run(&[(ann, BY_LANCER)], 5);
    let s = h.seen(ann);
    assert_eq!(ids_of(&s, Shape::Line).len(), 1);
    let got: Vec<u8> = s
        .telegraphs
        .iter()
        .filter(|(_, t)| t.is_none())
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(got, ring);
}

#[test]
fn a_skill_running_in_its_phase_stops_though_another_phase_runs_it_behind() {
    let mut h = H::new("Spawn1 = pulser 8192 8192\n");
    let ann = h.join("Ann", true, BY_LANCER);
    h.run(&[(ann, BY_LANCER)], 30);
    // into phase three, which runs the jab
    h.hit(0, ann, None, 300);
    h.run(&[(ann, BY_LANCER)], 5);
    h.hit(0, ann, None, 150);
    // the ring's second, then the jab
    h.run(&[(ann, BY_LANCER)], 120);
    let jab = ids_of(&h.seen(ann), Shape::Lane);
    assert_eq!(jab.len(), 1);
    // the hard enrage stops it: phase four lists it as background, but
    // this run is phase three's
    h.run(&[(ann, BY_LANCER)], 300);
    assert_eq!(cancels(&mut h, ann), jab);
}

#[test]
fn a_background_run_s_telegraphs_stay_beside_a_running_one_of_its_skill() {
    let mut h = H::new("Spawn1 = sweeper 8192 8192\n");
    let ann = h.join("Ann", true, BY_LANCER);
    h.run(&[(ann, BY_LANCER)], 30);
    let first = h.seen(ann).telegraphs.len();
    // into phase two: its sweep starts beside the background one
    h.hit(0, ann, None, 300);
    h.run(&[(ann, BY_LANCER)], 90);
    let s = h.seen(ann);
    let sizes: Vec<u16> = s
        .telegraphs
        .iter()
        .filter_map(|(_, t)| t.map(|t| t.size))
        .collect();
    assert_eq!(
        (first, sizes.len()),
        (1, 2),
        "the running sweep's first and the background's second: {sizes:?}"
    );
    assert!(sizes.contains(&100) && sizes.contains(&200), "{sizes:?}");
    // phase three stops the running sweep, but which telegraph is whose
    // cannot be told, so none is cancelled
    h.hit(0, ann, None, 300);
    h.run(&[(ann, BY_LANCER)], 5);
    assert_eq!(cancels(&mut h, ann), Vec::<u8>::new());
}

#[test]
fn a_reset_forgets_which_skills_ran_in_the_background() {
    let mut h = H::new("Spawn1 = pulser 8192 8192\n");
    let ann = h.join("Ann", true, BY_LANCER);
    h.run(&[(ann, BY_LANCER)], 30);
    // through to phase four, where the jab runs in the background
    for d in [300, 150, 200] {
        h.hit(0, ann, None, d);
        h.run(&[(ann, BY_LANCER)], 5);
    }
    h.run(&[(ann, BY_LANCER)], 120);
    assert_eq!(
        ids_of(&h.seen(ann), Shape::Lane).len(),
        1,
        "the background jab"
    );
    h.command_seen(ann, "?npc reset 0");
    // engaged again, into phase three, which runs the jab
    h.run(&[(ann, BY_LANCER)], 5);
    for d in [300, 150] {
        h.hit(0, ann, None, d);
        h.run(&[(ann, BY_LANCER)], 5);
    }
    h.run(&[(ann, BY_LANCER)], 120);
    let jab = ids_of(&h.seen(ann), Shape::Lane);
    assert_eq!(jab.len(), 1, "the running jab");
    // the hard enrage stops it
    h.run(&[(ann, BY_LANCER)], 300);
    assert!(cancels(&mut h, ann).contains(&jab[0]));
}

/// The last unit `id` `s` shows.
fn unit(s: &Seen, id: u16) -> Unit {
    s.units
        .iter()
        .rev()
        .find_map(|(i, u)| u.clone().filter(|_| *i == id))
        .unwrap_or_else(|| panic!("unit {id}: {:?}", s.units))
}

#[test]
fn an_arena_s_pack_settings_reach_the_world_and_the_hud() {
    let mut h = H::with(
        "Spawn1 = ogre 8192 8192\n",
        "HpScale = 2\nXpScale = 2\nProminence.ogre = 3\nOgreHp = 3000\nogrebreak = 0.25\nOgreRage = 120\n",
    );
    let ann = h.join("Ann", true, BY_LANCER);
    h.run(&[(ann, BY_LANCER)], 30);
    let u = unit(&h.seen(ann), 0);
    // its pack setting, then the standard HpScale
    assert_eq!((u.hp, u.hp_max), (6000, 6000));
    assert_eq!(u.prominence, 3);
    assert_eq!(u.notches, vec![notch(0.25)]);
    // the soft enrage's default, though the arena sets XpScale
    let clock = u.enrage_s.expect("the enrage clock runs");
    assert!((28..=30).contains(&clock), "{clock}");
    // then the arena's hard enrage
    h.run(&[(ann, BY_LANCER)], 3100);
    let clock = unit(&h.seen(ann), 0)
        .enrage_s
        .expect("the enrage clock runs");
    assert!((88..=90).contains(&clock), "{clock}");
    // the engine breaks the phase at the arena's quarter, not the default half
    h.hit(0, ann, None, 3000);
    h.run(&[(ann, BY_LANCER)], 20);
    assert_eq!(unit(&h.seen(ann), 0).phase, 1);
    h.hit(0, ann, None, 1600);
    h.run(&[(ann, BY_LANCER)], 20);
    assert_eq!(unit(&h.seen(ann), 0).phase, 2);
}

#[test]
fn a_value_that_is_not_valid_keeps_the_default() {
    let mut h = H::with(
        "Spawn1 = ogre 8192 8192\n",
        "HpScale = 50\nProminence.ogre = 9\nOgreHp = lots\nOgreBreak = 2\nOgreRage = 5\nNoSuchKey = 1\n",
    );
    let ann = h.join("Ann", true, BY_LANCER);
    h.run(&[(ann, BY_LANCER)], 30);
    let u = unit(&h.seen(ann), 0);
    // OgreBreak = 2 suits the setting (0.1–5) but not a fraction
    assert_eq!((u.hp_max, u.prominence), (1000, 1));
    assert_eq!(u.notches, vec![notch(0.5)]);
    let clock = u.enrage_s.expect("the enrage clock runs");
    assert!((28..=30).contains(&clock), "{clock}");
    // OgreRage = 5 is below the setting's 10: the hard enrage keeps its 60
    h.run(&[(ann, BY_LANCER)], 3100);
    let clock = unit(&h.seen(ann), 0)
        .enrage_s
        .expect("the enrage clock runs");
    assert!((28..=30).contains(&clock), "{clock}");
}

#[test]
fn without_values_every_setting_keeps_its_default() {
    // the manifest, and an empty section
    let mut h = H::with("Spawn1 = ogre 8192 8192\n", "; none\n");
    let ann = h.join("Ann", true, BY_LANCER);
    h.run(&[(ann, BY_LANCER)], 30);
    let u = unit(&h.seen(ann), 0);
    assert_eq!((u.hp_max, u.prominence), (1000, 1));
    assert_eq!(u.notches, vec![notch(0.5)]);
}

#[test]
fn a_change_to_the_pack_s_settings_rebuilds_the_world() {
    let mut h = H::with("Spawn1 = ogre 8192 8192\n", "OgreHp = 2000\n");
    let ann = h.join("Ann", true, BY_LANCER);
    h.run(&[(ann, BY_LANCER)], 30);
    assert_eq!(unit(&h.seen(ann), 0).hp_max, 2000);
    let arena = h.arena();
    let a = h.zone.arenas.get_mut(arena).expect("arena");
    let mut cfg = (*a.cfg).clone();
    cfg.set("yard.npcs", "OgreHp", "4000");
    a.cfg = std::sync::Arc::new(cfg);
    h.zone.fire(&oss_server::modules::arenaman::ArenaAction {
        arena,
        action: oss_server::modules::arenaman::ArenaActionKind::ConfChanged,
    });
    h.run(&[(ann, BY_LANCER)], 30);
    assert_eq!(unit(&h.seen(ann), 0).hp_max, 4000);
}

#[test]
fn an_npc_the_arena_disables_is_left_out() {
    // a brute beside it shows the world runs
    let mut h = H::with(
        "Spawn1 = ogre 8192 8192\nSpawn2 = brute 8192 8292\n",
        "enabled.OGRE = no\n",
    );
    let ann = h.join("Ann", true, BY_LANCER);
    h.run(&[(ann, BY_LANCER)], 30);
    let names: std::collections::BTreeSet<String> = h
        .seen(ann)
        .units
        .iter()
        .filter_map(|(_, u)| {
            u.as_ref()
                .map(|u| String::from_utf8_lossy(&u.name).into_owned())
        })
        .collect();
    assert_eq!(
        names,
        std::collections::BTreeSet::from(["Scrap Brute".to_string()])
    );
}

#[test]
fn a_pack_whose_module_manifest_is_broken_gets_no_world() {
    let mut h = H::built(zone_manifest(
        "Spawn1 = ogre 8192 8192\n",
        "OgreHp = 2000\n",
        "id = \"Not An Id\"\n",
    ));
    let ann = h.join("Ann", true, BY_LANCER);
    h.run(&[(ann, BY_LANCER)], 5);
    let Err(world::BuildError::Pack(why)) = world::build(&h.zone, h.arena()) else {
        panic!("built");
    };
    assert!(
        why.iter().any(|w| w.starts_with("server/module.toml")),
        "{why:?}"
    );
    assert!(h.seen(ann).units.is_empty());
}

#[test]
fn fixing_a_value_that_failed_the_pack_builds_the_world() {
    // a hard enrage of 20 s is valid for its setting, but before the 30 s
    // soft enrage, so the pack fails its check and the arena has no world
    let mut h = H::with("Spawn1 = ogre 8192 8192\n", "OgreRage = 20\n");
    let ann = h.join("Ann", true, BY_LANCER);
    h.run(&[(ann, BY_LANCER)], 30);
    assert!(h.seen(ann).units.is_empty());
    assert!(!npc::has_world(&h.zone, h.arena()));
    let arena = h.arena();
    let a = h.zone.arenas.get_mut(arena).expect("arena");
    let mut cfg = (*a.cfg).clone();
    cfg.set("yard.npcs", "OgreRage", "120");
    a.cfg = std::sync::Arc::new(cfg);
    h.zone.fire(&oss_server::modules::arenaman::ArenaAction {
        arena,
        action: oss_server::modules::arenaman::ArenaActionKind::ConfChanged,
    });
    h.run(&[(ann, BY_LANCER)], 30);
    assert_eq!(unit(&h.seen(ann), 0).hp_max, 1000);
}
