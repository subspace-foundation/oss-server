//! NPC dialogue (`oss_server::modules::npc::dialogue`): a window client
//! walks a quartermaster's tree in `HUD_DIALOG`s and a classic client walks
//! it in private messages, to the offer and the turn-in; a failed condition
//! shows a disabled option (for classic, its `else_text`); stale and forged
//! picks do nothing; long text is split into private messages of 200 bytes;
//! barks keep to their limits; and no one talks in a fight. Every name,
//! pack and map here is invented for the test.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message as ExtMessage, PackEntry, Via};
use oss_proto::position::C2SPosition;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::lua::hud::{self, Choice, Dialog, DialogOption, Message, Pick};
use oss_server::lua::ledger::{Change, Commit, Store};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::npc::dialogue::{CLASSIC_HINT, MAX_CLASSIC_MESSAGE, Progression};
use oss_server::modules::npc::{self, world};
use oss_server::modules::{items, pack_archive};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::registry::{Owner, Scope};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

/// A quartermaster: a lantern run for pilots of level 5 or more, a shop,
/// and a shard turn-in for credits and experience.
const QM: &str = r#"format = 1
id = "qm"
name = "Quartermaster Ves"
level = 15
attitude = "friendly"
[stats]
hp = 20000
ship = 3
invulnerable = true
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
[dialogue]
talk_range = 180
greeting = "Pilot. The barge won't sail alone."
start = "root"
[[dialogue.node]]
id = "root"
text = "$greeting"
options = [
  { text = "What's out there?", go = "rift" },
  { text = "I'll run the lantern.", go = "offer", if = "level >= 5 and not flag:sworn", else_text = "[Lv 5+]" },
  { text = "Show me your wares.", do = "shop" },
  { text = "I have a shard.", go = "turnin", if = "items:rift_shard >= 1", else_text = "[Shard]" },
  { text = "Goodbye.", do = "end" },
]
[[dialogue.node]]
id = "rift"
text = "A warden, old and angry. Bring friends."
options = [ { text = "Back.", go = "root" } ]
[[dialogue.node]]
id = "offer"
text = "My barge needs an escort to the beacon. Raiders love it."
options = [
  { text = "Cast off.", do = "set_flag", arg = "sworn", go = "thanks" },
  { text = "Not now.", do = "end" },
]
[[dialogue.node]]
id = "thanks"
text = "She leaves the south slip now."
options = [ { text = "On it.", do = "end" } ]
[[dialogue.node]]
id = "turnin"
text = "A shard! Hand it over and you'll be paid."
options = [ { text = "Here.", do = "take_item", arg = "rift_shard", go = "paid" } ]
[[dialogue.node]]
id = "paid"
text = "Fair pay for fair work."
options = [ { text = "Thanks.", do = "give_credits", amount = 250, go = "bonus" } ]
[[dialogue.node]]
id = "bonus"
text = "And something for your trouble."
options = [ { text = "Much obliged.", do = "give_xp", amount = 40 } ]
"#;

/// A talker with a long speech, for the 200-byte split.
const SAGE: &str = r#"format = 1
id = "sage"
name = "Sage"
attitude = "neutral"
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
text = "LONG"
options = [ { text = "Bye.", do = "end" } ]
"#;

/// A keeper whose lamp is a flag.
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
]
"#;

/// An envoy whose favour is a standing with the dock.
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
]
"#;

/// A hostile NPC with a tree: it talks only through barks.
const RAIDER: &str = r#"format = 1
id = "raider"
name = "Raider"
attitude = "hostile"
[stats]
hp = 500
ship = 1
[behaviour]
initial = "i"
aggro_radius = 0
states = [ { id = "i", kind = "idle" } ]
[dialogue]
start = "s"
[[dialogue.node]]
id = "s"
text = "Get lost."
options = [ { text = "Bye.", do = "end" } ]
"#;

/// A crier: barks when a player comes near.
const CRIER: &str = r#"format = 1
id = "crier"
name = "Crier"
attitude = "neutral"
[stats]
hp = 500
ship = 4
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
[dialogue]
barks = [ { when = "player_near 400", lines = ["Fresh news!"], every_s = 20 } ]
"#;

const HUD_PACK: &str = "example.npc-hud";

static HUD_ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(HUD_PACK, "1.0.0", "game_hud = \"0.3.0\"", &[]));

/// The sage's speech: 55 words, 384 bytes.
fn speech() -> String {
    (0..55)
        .map(|i| format!("word{i:02}"))
        .collect::<Vec<_>>()
        .join(" ")
}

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

/// The default group exactly as the shipped zone defines it.
const SHIPPED_DEFAULT_GROUP: &[u8] = include_bytes!("../../../zone/conf/groupdef.dir/default");

/// A zone whose public arena has the NPC pack and the spawn lines `spawns`.
fn zone(spawns: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-npc-talk-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let global = format!(
        "[Chat]\nMessageReliable = 1\nFloodLimit = 0\n[Packs]\nOptional = {HUD_PACK} 1.0.0\n\
         [Items]\nStartMoney = 100\nCategory1 = Salvage\n\
         [Item1]\nName = Rift Shard\nKey = rift_shard\nCategory = 1\nBuy = 50\nSell = 10\nShips = all\nMax = 5\n"
    );
    let arena = format!(
        "[General]\nMap = talk.lvl\n[Modules]\nAttachModules = items\n[Npc]\nPacks = packs/dock.npcs\n{spawns}"
    );
    let files: Vec<(String, Vec<u8>)> = vec![
        ("conf/global.conf".into(), global.into_bytes()),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        // the shipped zone's own default group, so an ordinary player here has exactly
        // the commands one has in the default zone
        (
            "conf/groupdef.conf".into(),
            b"[default]\n#include groupdef.dir/default\n".to_vec(),
        ),
        (
            "conf/groupdef.dir/default".into(),
            SHIPPED_DEFAULT_GROUP.to_vec(),
        ),
        ("conf/staff.conf".into(), Vec::new()),
        ("arenas/(default)/arena.conf".into(), arena.into_bytes()),
        (
            "maps/talk.lvl".into(),
            oss_formats::Level::default().to_bytes(),
        ),
        (format!("packs/{HUD_PACK}-1.0.0.zip"), HUD_ARCHIVE.clone()),
        (
            "packs/dock.npcs/server/npcs/qm.npc.toml".into(),
            QM.as_bytes().to_vec(),
        ),
        (
            "packs/dock.npcs/server/npcs/sage.npc.toml".into(),
            SAGE.replace("LONG", &speech()).into_bytes(),
        ),
        (
            "packs/dock.npcs/server/npcs/raider.npc.toml".into(),
            RAIDER.as_bytes().to_vec(),
        ),
        (
            "packs/dock.npcs/server/npcs/crier.npc.toml".into(),
            CRIER.as_bytes().to_vec(),
        ),
        (
            "packs/dock.npcs/server/npcs/keeper.npc.toml".into(),
            KEEPER.as_bytes().to_vec(),
        ),
        (
            "packs/dock.npcs/server/npcs/envoy.npc.toml".into(),
            ENVOY.as_bytes().to_vec(),
        ),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

/// A stand-in for the RPG layer: levels set by name, experience and flags
/// recorded.
#[derive(Default)]
struct TestProgression {
    levels: Mutex<HashMap<String, i64>>,
    xp: Mutex<Vec<(String, i64, String)>>,
    flags: Mutex<HashMap<(String, String), BTreeSet<String>>>,
}

fn name_of(zone: &Zone, p: PlayerId) -> String {
    zone.players
        .get(p)
        .map(|x| x.name.clone())
        .unwrap_or_default()
}

impl Progression for TestProgression {
    fn level(&self, zone: &Zone, player: PlayerId) -> i64 {
        let name = name_of(zone, player);
        *self.levels.lock().expect("lock").get(&name).unwrap_or(&1)
    }

    fn give_xp(&self, zone: &mut Zone, player: PlayerId, amount: i64, reason: &str) {
        let name = name_of(zone, player);
        self.xp
            .lock()
            .expect("lock")
            .push((name, amount, reason.to_owned()));
    }

    fn flags(&self, zone: &Zone, player: PlayerId, pack: &str) -> BTreeSet<String> {
        let key = (name_of(zone, player), pack.to_owned());
        self.flags
            .lock()
            .expect("lock")
            .get(&key)
            .cloned()
            .unwrap_or_default()
    }

    fn set_flag(&self, zone: &mut Zone, player: PlayerId, pack: &str, flag: &str, on: bool) {
        let key = (name_of(zone, player), pack.to_owned());
        let mut f = self.flags.lock().expect("lock");
        let set = f.entry(key).or_default();
        if on {
            set.insert(flag.to_owned());
        } else {
            set.remove(flag);
        }
    }
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    prog: Arc<TestProgression>,
    _dir: TempDir,
}

/// What a player was sent: dialogue windows, and chat as (kind, from, text).
#[derive(Debug, Clone, PartialEq)]
enum Got {
    Window(u16, Option<Dialog>),
    Chat(u8, i16, String),
}

impl H {
    fn new(spawns: &str) -> Self {
        Self::with_progression(spawns, true)
    }

    fn with_progression(spawns: &str, progression: bool) -> Self {
        let dir = zone(spawns);
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "lua", "items", "shipvisual", "fake", "npc"]);
        let mut zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        let prog = Arc::new(TestProgression::default());
        if progression {
            zone.reg.provide::<dyn Progression>(
                Owner(977),
                Scope::Global,
                prog.clone() as Arc<dyn Progression>,
            );
        }
        let mut h = Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            prog,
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

    /// Logs in (with the HUD pack when `window`), enters the public arena
    /// in a ship and flies to (`x`, `y`).
    fn join(&mut self, name: &str, window: bool, at: (i16, i16)) -> PlayerId {
        self.join_in(name, window, at, -1)
    }

    /// As [`H::join`], into public arena `arena_type` (-1 for any).
    fn join_in(
        &mut self,
        name: &str,
        window: bool,
        (x, y): (i16, i16),
        arena_type: i16,
    ) -> PlayerId {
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
        self.enter(p, arena_type);
        let a = self
            .zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("in an arena");
        assert!(
            npc::has_world(&self.zone, a),
            "{:?}",
            world::build(&self.zone, a).err()
        );
        self.move_to(p, x, y);
        self.tick(5);
        self.lo.take(p);
        if window {
            assert!(
                hud::npc_pack(&self.zone, p).is_some(),
                "{name} holds the HUD"
            );
        }
        p
    }

    /// Sends `p` into public arena `arena_type` (-1 for any), in a ship.
    fn enter(&mut self, p: PlayerId, arena_type: i16) {
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type,
            arena: FixedStr::new(b""),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(20);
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

    fn chat(&mut self, p: PlayerId, kind: u8, to: u16, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind,
            sound: 0,
            pid: to as i16,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(3);
    }

    /// A private message from `p` to `to`.
    fn pm(&mut self, p: PlayerId, to: PlayerId, text: &str) {
        self.chat(p, chat_type::PRIVATE, to.0, text);
        // a classic client is answered at most 5 times a second: these go
        // at 4, so none is dropped for its rate
        self.tick(22);
    }

    fn pick(&mut self, p: PlayerId, unit: u16, node: Option<u16>, choice: Choice) {
        let b = Message::Pick(Pick { unit, node, choice })
            .encode()
            .expect("valid pick");
        let f = Frame::data(0, b);
        self.send(p, &f.encode(Via::DATAGRAM).expect("encode"));
        // at most 5 picks a second are taken: these go at 4, so none is
        // dropped for its rate
        self.tick(25);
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
                        c.pid,
                        String::from_utf8_lossy(&c.text).into_owned(),
                    ))
                }
                Some(&ext::TYPE) => {
                    let f = Frame::decode(&d, Via::DATAGRAM).ok()?;
                    match f.message {
                        ExtMessage::Data(b) => match hud::decode(&b) {
                            Ok(Message::Dialog { unit, dialog }) => Some(Got::Window(unit, dialog)),
                            _ => None,
                        },
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect()
    }

    /// The dialogue windows `p` was sent.
    fn windows(&mut self, p: PlayerId) -> Vec<(u16, Option<Dialog>)> {
        self.got(p)
            .into_iter()
            .filter_map(|g| match g {
                Got::Window(u, d) => Some((u, d)),
                Got::Chat(..) => None,
            })
            .collect()
    }

    /// The private messages `p` was sent from `from`.
    fn pms_from(&mut self, p: PlayerId, from: PlayerId) -> Vec<String> {
        self.got(p)
            .into_iter()
            .filter_map(|g| match g {
                Got::Chat(chat_type::PRIVATE, f, t) if f == from.0 as i16 => Some(t),
                _ => None,
            })
            .collect()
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

    /// Sets a player's level, and ticks so the world has it.
    fn set_level(&mut self, name: &str, level: i64) {
        self.prog
            .levels
            .lock()
            .expect("lock")
            .insert(name.into(), level);
        self.tick(1);
    }

    /// The player's rift shards in the ledger, summed over their hulls.
    fn shards(&self, p: PlayerId) -> u16 {
        items::accounts(&self.zone)
            .and_then(|a| a.borrow().purse(p.0))
            .map_or(0, |purse| {
                purse.hulls.iter().filter_map(|h| h.get("rift_shard")).sum()
            })
    }

    /// Puts one rift shard in the player's first hull, through the ledger.
    fn grant_shard(&mut self, p: PlayerId) {
        let acc = items::accounts(&self.zone).expect("items is loaded");
        let mut a = acc.borrow_mut();
        let at = a.now(0);
        a.commit(&Commit {
            pid: p.0,
            module: "test".into(),
            reason: "test grant".into(),
            at,
            change: Change::Item {
                key: "rift_shard".into(),
                ship: 0,
                delta: 1,
                count: 1,
            },
        })
        .expect("stored");
    }
}

fn texts(d: &Dialog) -> (String, Vec<(String, bool, Option<String>)>) {
    (
        String::from_utf8_lossy(&d.text).into_owned(),
        d.options
            .iter()
            .map(|o| {
                (
                    String::from_utf8_lossy(&o.text).into_owned(),
                    o.enabled,
                    o.reason
                        .as_ref()
                        .map(|r| String::from_utf8_lossy(r).into_owned()),
                )
            })
            .collect(),
    )
}

/// The one window in `w`, for unit `unit`.
fn one(w: &[(u16, Option<Dialog>)], unit: u16) -> Dialog {
    assert_eq!(w.len(), 1, "one window: {w:?}");
    assert_eq!(w[0].0, unit);
    w[0].1.clone().expect("a node, not a close")
}

const NEAR_QM: (i16, i16) = (8250, 8200);

#[test]
fn a_window_client_walks_the_tree_to_the_offer_and_the_turn_in() {
    let mut h = H::new("Spawn1 = qm 8192 8192\n");
    let p = h.join("lantern-pilot", true, NEAR_QM);
    h.set_level("lantern-pilot", 7);
    let money = items::money(&h.zone, p).expect("a wallet");

    // open: the root, the offer enabled at level 7, the turn-in not
    h.pick(p, 0, None, Choice::Open);
    let root = one(&h.windows(p), 0);
    let (text, opts) = texts(&root);
    assert_eq!(text, "Pilot. The barge won't sail alone.");
    assert_eq!(opts.len(), 5);
    assert_eq!(opts[1], ("I'll run the lantern.".into(), true, None));
    assert_eq!(
        opts[3],
        ("I have a shard.".into(), false, Some("[Shard]".into()))
    );

    // to the offer, and cast off: the flag is set and the thanks shown
    h.pick(p, 0, Some(root.node), Choice::Option(1));
    let offer = one(&h.windows(p), 0);
    assert!(texts(&offer).0.starts_with("My barge needs an escort"));
    h.pick(p, 0, Some(offer.node), Choice::Option(0));
    let thanks = one(&h.windows(p), 0);
    assert_eq!(texts(&thanks).0, "She leaves the south slip now.");
    let flags = h
        .prog
        .flags
        .lock()
        .expect("lock")
        .get(&("lantern-pilot".to_owned(), "dock.npcs".to_owned()))
        .cloned()
        .unwrap_or_default();
    assert!(flags.contains("sworn"), "{flags:?}");
    // "On it." ends it: the window closes
    h.pick(p, 0, Some(thanks.node), Choice::Option(0));
    assert_eq!(h.windows(p), vec![(0, None)]);

    // the turn-in: a shard in the ledger enables it; sworn, the offer is not
    h.grant_shard(p);
    h.pick(p, 0, None, Choice::Open);
    let root = one(&h.windows(p), 0);
    let opts = texts(&root).1;
    assert!(!opts[1].1, "the offer is gone once sworn");
    assert_eq!(opts[3], ("I have a shard.".into(), true, None));
    h.pick(p, 0, Some(root.node), Choice::Option(3));
    let turnin = one(&h.windows(p), 0);
    h.pick(p, 0, Some(turnin.node), Choice::Option(0));
    assert_eq!(h.shards(p), 0, "the shard is taken");
    let paid = one(&h.windows(p), 0);
    h.pick(p, 0, Some(paid.node), Choice::Option(0));
    assert_eq!(items::money(&h.zone, p), Some(money + 250));
    let bonus = one(&h.windows(p), 0);
    h.pick(p, 0, Some(bonus.node), Choice::Option(0));
    assert_eq!(h.windows(p), vec![(0, None)]);
    assert_eq!(
        *h.prog.xp.lock().expect("lock"),
        vec![("lantern-pilot".to_owned(), 40, "dialogue".to_owned())]
    );
}

#[test]
fn a_classic_client_walks_the_tree_in_private_messages() {
    let mut h = H::new("Spawn1 = qm 8192 8192\n");
    let p = h.join("dockside-ace", false, NEAR_QM);
    let qm = h.body("Quartermaster Ves");
    h.set_level("dockside-ace", 5);

    h.pm(p, qm, "hello");
    assert_eq!(
        h.pms_from(p, qm),
        vec![
            "Pilot. The barge won't sail alone.",
            "1. What's out there?",
            "2. I'll run the lantern.",
            "3. Show me your wares.",
            "4. I have a shard. [Shard]",
            "5. Goodbye.",
            CLASSIC_HINT,
        ]
    );
    // a side trip and back
    h.pm(p, qm, "1");
    assert_eq!(
        h.pms_from(p, qm),
        vec![
            "A warden, old and angry. Bring friends.",
            "1. Back.",
            CLASSIC_HINT
        ]
    );
    h.pm(p, qm, "1");
    assert_eq!(h.pms_from(p, qm)[0], "Pilot. The barge won't sail alone.");
    // the offer, cast off
    h.pm(p, qm, "2");
    let offer = h.pms_from(p, qm);
    assert!(
        offer[0].starts_with("My barge needs an escort"),
        "{offer:?}"
    );
    h.pm(p, qm, "1");
    assert_eq!(h.pms_from(p, qm)[0], "She leaves the south slip now.");
    h.pm(p, qm, "1");
    assert!(h.pms_from(p, qm).is_empty(), "the end sends nothing");

    // the turn-in
    h.grant_shard(p);
    let money = items::money(&h.zone, p).expect("a wallet");
    h.pm(p, qm, "hi");
    let root = h.pms_from(p, qm);
    assert_eq!(
        root[2], "2. I'll run the lantern. [Lv 5+]",
        "sworn: disabled"
    );
    assert_eq!(root[4], "4. I have a shard.");
    h.pm(p, qm, "4");
    assert!(h.pms_from(p, qm)[0].starts_with("A shard!"));
    h.pm(p, qm, "1");
    assert_eq!(h.shards(p), 0);
    assert_eq!(h.pms_from(p, qm)[0], "Fair pay for fair work.");
    h.pm(p, qm, "1");
    assert_eq!(items::money(&h.zone, p), Some(money + 250));
    h.pm(p, qm, "1");
    assert_eq!(h.prog.xp.lock().expect("lock").len(), 1);

    // the shop, as ?shop shows it
    h.pm(p, qm, "hi");
    h.got(p);
    h.pm(p, qm, "3");
    let shop: Vec<String> = h
        .got(p)
        .into_iter()
        .filter_map(|g| match g {
            Got::Chat(_, _, t) => Some(t),
            Got::Window(..) => None,
        })
        .collect();
    assert!(shop.iter().any(|l| l == "Salvage:"), "{shop:?}");
    assert!(shop.iter().any(|l| l.contains("Rift Shard")), "{shop:?}");
}

#[test]
fn a_failed_condition_shows_the_disabled_option() {
    // no progression module: every player is level 1
    let mut h = H::with_progression("Spawn1 = qm 8192 8192\n", false);
    let w = h.join("window-cadet", true, NEAR_QM);
    let c = h.join("classic-cadet", false, (8150, 8180));
    let qm = h.body("Quartermaster Ves");
    h.pick(w, 0, None, Choice::Open);
    let root = one(&h.windows(w), 0);
    assert_eq!(
        texts(&root).1[1],
        (
            "I'll run the lantern.".into(),
            false,
            Some("[Lv 5+]".into())
        )
    );
    h.pm(c, qm, "talk");
    assert_eq!(h.pms_from(c, qm)[2], "2. I'll run the lantern. [Lv 5+]");
    // and it can't be picked
    h.pm(c, qm, "2");
    assert!(h.pms_from(c, qm).is_empty());
    h.pick(w, 0, Some(root.node), Choice::Option(1));
    assert!(h.windows(w).is_empty());
}

#[test]
fn stale_and_forged_picks_are_ignored() {
    let mut h = H::new("Spawn1 = qm 8192 8192\nSpawn2 = sage 8300 8192\n");
    let p = h.join("forger", true, NEAR_QM);
    h.set_level("forger", 1);
    // no node held: an option does nothing
    h.pick(p, 0, Some(0), Choice::Option(0));
    assert!(h.windows(p).is_empty());
    h.pick(p, 0, None, Choice::Open);
    let root = one(&h.windows(p), 0);
    // a node not sent, a disabled option, an option past the end, the
    // wrong unit: nothing
    h.pick(p, 0, Some(root.node + 1), Choice::Option(0));
    h.pick(p, 0, Some(root.node), Choice::Option(1));
    h.pick(p, 0, Some(root.node), Choice::Option(5));
    h.pick(p, 1, Some(root.node), Choice::Option(0));
    assert!(h.windows(p).is_empty());
    // an answer counts once: replaying it after the next node does nothing
    h.pick(p, 0, Some(root.node), Choice::Option(0));
    let rift = one(&h.windows(p), 0);
    assert_ne!(rift.node, root.node);
    h.pick(p, 0, Some(root.node), Choice::Option(0));
    assert!(h.windows(p).is_empty());

    // classic: numbers outside the options, and a disabled one, do nothing
    let c = h.join("classic-forger", false, NEAR_QM);
    let qm = h.body("Quartermaster Ves");
    h.pm(c, qm, "hi");
    h.got(c);
    h.pm(c, qm, "9");
    h.pm(c, qm, "-1");
    h.pm(c, qm, "2");
    assert!(h.pms_from(c, qm).is_empty());
    // after bye, a number answers nothing: it starts over at the root
    h.pm(c, qm, "bye");
    assert!(h.pms_from(c, qm).is_empty());
    h.pm(c, qm, "1");
    assert_eq!(h.pms_from(c, qm)[0], "Pilot. The barge won't sail alone.");
}

#[test]
fn long_text_reaches_classic_clients_in_messages_of_200_bytes() {
    let mut h = H::new("Spawn1 = sage 8192 8192\n");
    let c = h.join("reader", false, NEAR_QM);
    let sage = h.body("Sage");
    h.pm(c, sage, "hi");
    let got = h.pms_from(c, sage);
    assert_eq!(speech().len(), 384);
    assert_eq!(
        got.len(),
        4,
        "two messages of text, an option, the hint: {got:?}"
    );
    let text: Vec<&String> = got[..2].iter().collect();
    assert!(text.iter().all(|m| m.len() <= MAX_CLASSIC_MESSAGE));
    assert!(
        text.iter()
            .all(|m| !m.starts_with(' ') && !m.ends_with(' '))
    );
    assert_eq!(
        text.iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(" "),
        speech()
    );
    assert_eq!(got[2], "1. Bye.");
    assert_eq!(got[3], CLASSIC_HINT);
    // the window gets the whole text in one node
    let w = h.join("window-reader", true, NEAR_QM);
    h.pick(w, 0, None, Choice::Open);
    let node = one(&h.windows(w), 0);
    assert_eq!(texts(&node).0, speech());
    assert_eq!(
        node.options,
        vec![DialogOption {
            text: b"Bye.".to_vec(),
            enabled: true,
            reason: None
        }]
    );
}

#[test]
fn talk_finds_the_nearest_npc_in_range() {
    // two NPCs 108 apart, both talk range 180
    let mut h = H::new("Spawn1 = qm 8192 8192\nSpawn2 = sage 8300 8192\n");
    // 50 from the sage, 58 from the quartermaster
    let near_sage = h.join("wanderer", false, (8250, 8192));
    let sage = h.body("Sage");
    let qm = h.body("Quartermaster Ves");
    h.chat(near_sage, chat_type::PUBLIC, 0, "?talk");
    let got = h.got(near_sage);
    let from = |who: PlayerId| {
        got.iter()
            .filter(|g| matches!(g, Got::Chat(chat_type::PRIVATE, f, _) if *f == who.0 as i16))
            .count()
    };
    assert!(from(sage) > 0 && from(qm) == 0, "{got:?}");
    // 50 from the quartermaster, 58 from the sage
    let near_qm = h.join("drifter", false, (8242, 8192));
    h.chat(near_qm, chat_type::PUBLIC, 0, "?talk");
    let got = h.got(near_qm);
    let from = |who: PlayerId| {
        got.iter()
            .filter(|g| matches!(g, Got::Chat(chat_type::PRIVATE, f, _) if *f == who.0 as i16))
            .count()
    };
    assert!(from(qm) > 0 && from(sage) == 0, "{got:?}");
    // out of every NPC's talk range
    let far = h.join("far-flyer", false, (2000, 2000));
    h.chat(far, chat_type::PUBLIC, 0, "?talk");
    let got = h.got(far);
    assert!(
        got.iter()
            .any(|g| matches!(g, Got::Chat(_, _, t) if t == "No one near enough to talk to.")),
        "{got:?}"
    );
    // a private message from beyond talk_range is answered with nothing
    h.pm(far, qm, "hi");
    assert!(h.pms_from(far, qm).is_empty());
}

#[test]
fn no_talk_in_a_fight_and_none_with_a_hostile() {
    let mut h = H::new("Spawn1 = sage 8192 8192\nSpawn2 = raider 8250 8250\n");
    let p = h.join("brawler", true, NEAR_QM);
    let c = h.join("classic-brawler", false, NEAR_QM);
    let raider = h.body("Raider");
    let sage = h.body("Sage");
    let a = h.arena();
    // the hostile has nodes, but doesn't talk
    h.pick(p, 1, None, Choice::Open);
    assert!(h.windows(p).is_empty());
    h.pm(c, raider, "hi");
    assert!(h.pms_from(c, raider).is_empty());
    // both can talk to the sage before the fight
    h.pick(p, 0, None, Choice::Open);
    one(&h.windows(p), 0);
    h.pick(p, 0, Some(0), Choice::Close);
    h.pm(c, sage, "hi");
    assert!(!h.pms_from(c, sage).is_empty());
    h.pm(c, sage, "bye");
    // both pilots shoot the sage: it has them in its threat table
    for who in [p, c] {
        npc::with(&h.zone, |n| {
            n.arenas
                .get_mut(&a)
                .expect("a world")
                .world
                .run(|eng| eng.hit(0, i64::from(who.0), None, "bullet", 10));
        });
    }
    h.tick(2);
    h.pick(p, 0, None, Choice::Open);
    assert!(h.windows(p).is_empty());
    h.pm(c, sage, "hi");
    assert!(h.pms_from(c, sage).is_empty());
    h.chat(c, chat_type::PUBLIC, 0, "?talk");
    assert!(h.pms_from(c, sage).is_empty());
}

#[test]
fn barks_keep_to_three_a_second_per_arena_and_one_per_20_s_per_npc() {
    // five criers by the west dock, two by the east
    let spawns: String = (1..=5)
        .map(|i| format!("Spawn{i} = crier {} 8192\n", 8100 + i * 20))
        .chain((6..=7).map(|i| format!("Spawn{i} = crier {} 8192\n", 8900 + i)))
        .collect();
    let mut h = H::new(&spawns);
    let p = h.join("listener", false, (2000, 2000));
    let barks = |h: &mut H| {
        h.got(p)
            .into_iter()
            .filter(|g| matches!(g, Got::Chat(_, _, t) if t == "Crier: Fresh news!"))
            .count()
    };
    // all five see the player come near on the same tick
    h.move_to(p, 8160, 8192);
    h.tick(150);
    assert_eq!(barks(&mut h), 3, "three a second per arena");
    // the east criers, a second later: both bark, as a new second has begun
    h.move_to(p, 8650, 8192);
    h.tick(150);
    assert_eq!(barks(&mut h), 2, "the limit is per second");
    // back and forth within 20 s: no bark again from any of them
    h.move_to(p, 2000, 2000);
    h.tick(100);
    h.move_to(p, 8160, 8192);
    h.tick(100);
    assert_eq!(barks(&mut h), 0, "one per 20 s per NPC");
    // 20 s on: they bark again, still three a second
    h.move_to(p, 2000, 2000);
    h.tick(1900);
    h.got(p);
    h.move_to(p, 8160, 8192);
    h.tick(150);
    assert_eq!(barks(&mut h), 3);
}

#[test]
fn a_window_closes_when_its_npc_dies() {
    let mut h = H::new("Spawn1 = sage 8192 8192\n");
    let p = h.join("witness", true, NEAR_QM);
    h.pick(p, 0, None, Choice::Open);
    one(&h.windows(p), 0);
    let a = h.arena();
    npc::with(&h.zone, |n| {
        n.arenas
            .get_mut(&a)
            .expect("a world")
            .world
            .run(|eng| eng.kill(0, None, oss_npc::engine::KillMode::NoRewards));
    });
    h.tick(3);
    assert_eq!(h.windows(p), vec![(0, None)]);
}

#[test]
fn a_standing_given_in_dialogue_holds_across_picks_and_talks() {
    let mut h = H::new("Spawn1 = envoy 8192 8192\n");
    let p = h.join("dock-friend", true, NEAR_QM);
    h.pick(p, 0, None, Choice::Open);
    let s = one(&h.windows(p), 0);
    assert_eq!(
        texts(&s).1[1],
        ("Friend of the dock.".into(), false, Some("[Friend]".into()))
    );
    h.pick(p, 0, Some(s.node), Choice::Option(0));
    let s = one(&h.windows(p), 0);
    assert!(texts(&s).1[1].1, "enabled once the standing is given");
    // a later pick, and a later talk, still read it
    h.pick(p, 0, Some(s.node), Choice::Close);
    h.pick(p, 0, None, Choice::Open);
    let s = one(&h.windows(p), 0);
    assert!(texts(&s).1[1].1, "the standing lasts into the next talk");
    h.pick(p, 0, Some(s.node), Choice::Option(1));
    assert_eq!(
        texts(&one(&h.windows(p), 0)).0,
        "The dock remembers its friends."
    );
}

#[test]
fn a_window_closes_when_its_npc_is_removed_or_its_world_dropped() {
    let mut h = H::new("Spawn1 = sage 8192 8192\n");
    let p = h.join("onlooker", true, NEAR_QM);
    let a = h.arena();
    h.pick(p, 0, None, Choice::Open);
    one(&h.windows(p), 0);
    let mut npcs = npc::take(&h.zone).expect("loaded");
    world::despawn(&mut h.zone, a, npcs.arenas.get_mut(&a).expect("a world"), 0);
    npc::put(&mut h.zone, npcs);
    h.tick(1);
    assert_eq!(h.windows(p), vec![(0, None)]);

    let mut h = H::new("Spawn1 = sage 8192 8192\n");
    let p = h.join("onlooker", true, NEAR_QM);
    let a = h.arena();
    h.pick(p, 0, None, Choice::Open);
    one(&h.windows(p), 0);
    npc::drop_world(&mut h.zone, a);
    h.tick(1);
    assert_eq!(h.windows(p), vec![(0, None)]);
}

#[test]
fn unloading_the_module_closes_open_windows() {
    let mut h = H::new("Spawn1 = sage 8192 8192\n");
    let p = h.join("last-guest", true, NEAR_QM);
    h.pick(p, 0, None, Choice::Open);
    let s = one(&h.windows(p), 0);
    oss_server::module::unload(&mut h.zone, "npc").expect("unload");
    h.tick(1);
    assert_eq!(h.windows(p), vec![(0, None)]);
    // a pick after the unload does nothing
    h.pick(p, 0, Some(s.node), Choice::Option(0));
    assert!(h.windows(p).is_empty());
}

#[test]
fn bye_from_a_window_client_closes_its_window_and_other_text_starts_over() {
    let mut h = H::new("Spawn1 = qm 8192 8192\n");
    let p = h.join("typist", true, NEAR_QM);
    let qm = h.body("Quartermaster Ves");
    h.pick(p, 0, None, Choice::Open);
    let root = one(&h.windows(p), 0);
    h.pick(p, 0, Some(root.node), Choice::Option(0));
    let rift = one(&h.windows(p), 0);
    assert_ne!(rift.node, root.node);
    // text that is not a number starts over at the root
    h.pm(p, qm, "hello again");
    assert_eq!(one(&h.windows(p), 0).node, root.node);
    h.pm(p, qm, "bye");
    assert_eq!(h.windows(p), vec![(0, None)]);
    // and a classic player mid-talk who types text starts over too
    let c = h.join("rambler", false, NEAR_QM);
    h.pm(c, qm, "hi");
    assert!(h.pms_from(c, qm)[0].starts_with("Pilot."));
    h.pm(c, qm, "1");
    assert!(h.pms_from(c, qm)[0].starts_with("A warden"));
    h.pm(c, qm, "what now");
    assert!(h.pms_from(c, qm)[0].starts_with("Pilot."));
}

#[test]
fn an_ordinary_player_in_the_shipped_default_group_may_talk() {
    // the fixture's groupdef is the shipped zone's default group, unchanged
    let mut h = H::new("Spawn1 = qm 8192 8192\n");
    let c = h.join("plain-pilot", false, NEAR_QM);
    let qm = h.body("Quartermaster Ves");
    h.chat(c, chat_type::PUBLIC, 0, "?talk");
    let lines = h.pms_from(c, qm);
    assert!(lines[0].starts_with("Pilot."), "{lines:?}");
}

#[test]
fn flags_and_standings_without_progression_last_until_the_player_leaves_the_zone() {
    let mut h = H::with_progression(
        "Spawn1 = keeper 8192 8192\nSpawn2 = envoy 8300 8192\n",
        false,
    );
    let c = h.join("lamp-pilot", false, NEAR_QM);
    let keeper = h.body("Keeper");
    let envoy = h.body("Envoy");
    let dark = |h: &mut H, c, keeper| {
        h.pm(c, keeper, "hi");
        let lines = h.pms_from(c, keeper);
        assert!(
            lines.iter().any(|l| l.starts_with("2. The lamp")),
            "{lines:?}"
        );
        lines.iter().any(|l| l.contains("[Dark]"))
    };
    let stranger = |h: &mut H, c, envoy| {
        h.pm(c, envoy, "hi");
        let lines = h.pms_from(c, envoy);
        assert!(
            lines.iter().any(|l| l.starts_with("2. Friend")),
            "{lines:?}"
        );
        lines.iter().any(|l| l.contains("[Friend]"))
    };
    assert!(dark(&mut h, c, keeper));
    // with no progression the flag is kept here, and holds across talks
    h.pm(c, keeper, "1");
    h.pm(c, keeper, "bye");
    assert!(!dark(&mut h, c, keeper));
    h.pm(c, keeper, "bye");
    assert!(stranger(&mut h, c, envoy));
    h.pm(c, envoy, "1");
    h.pm(c, envoy, "bye");
    assert!(!stranger(&mut h, c, envoy));
    h.pm(c, envoy, "bye");
    // leaving the zone forgets both; the next pilot of that name starts afresh
    core_mod::kick(&mut h.zone, c);
    h.tick(20);
    let c = h.join("lamp-pilot", false, NEAR_QM);
    assert!(dark(&mut h, c, keeper));
    h.pm(c, keeper, "bye");
    assert!(stranger(&mut h, c, envoy));
}

#[test]
fn a_classic_client_is_answered_at_most_five_times_a_second() {
    let mut h = H::new("Spawn1 = sage 8192 8192\n");
    let c = h.join("chatty-pilot", false, NEAR_QM);
    let sage = h.body("Sage");
    let opens = |h: &mut H| {
        h.pms_from(c, sage)
            .iter()
            .filter(|l| l.as_str() == CLASSIC_HINT)
            .count()
    };
    // eight messages inside one whole second
    h.tick(100 - h.t % 100);
    for _ in 0..8 {
        h.chat(c, chat_type::PRIVATE, sage.0, "hi");
    }
    assert!(h.t % 100 > 20, "all eight in one second");
    assert_eq!(opens(&mut h), 5);
    // the next second takes more
    h.tick(100);
    h.chat(c, chat_type::PRIVATE, sage.0, "hi");
    assert_eq!(opens(&mut h), 1);
}

#[test]
fn talk_says_so_while_the_player_is_dead() {
    let mut h = H::new("Spawn1 = sage 8192 8192\n");
    let p = h.join("fallen-pilot", false, NEAR_QM);
    let other = h.join("victor-pilot", false, (2000, 2000));
    let sage = h.body("Sage");
    let arena = h.arena();
    h.zone.fire(&oss_server::modules::game::Kill {
        arena,
        killer: other,
        killed: p,
        bounty: 0,
        flags: 0,
        points: std::cell::Cell::new(0),
        green: std::cell::Cell::new(0),
    });
    h.tick(1);
    h.chat(p, chat_type::PUBLIC, 0, "?talk");
    let got = h.got(p);
    assert!(
        got.iter()
            .any(|g| matches!(g, Got::Chat(_, _, t) if t == "You can't talk until you're back.")),
        "{got:?}"
    );
    assert!(h.pms_from(p, sage).is_empty());
}

#[test]
fn the_bark_limit_is_counted_per_arena() {
    // four criers in each public arena, as both read the same arena.conf
    let spawns: String = (1..=4)
        .map(|i| format!("Spawn{i} = crier {} 8192\n", 8100 + i * 20))
        .collect();
    let mut h = H::new(&spawns);
    let a = h.join_in("listener-west", false, (2000, 2000), 0);
    let b = h.join_in("listener-east", false, (2000, 2000), 1);
    let arena = |h: &H, p: PlayerId| h.zone.players.get(p).and_then(|x| x.arena);
    assert_ne!(arena(&h, a), arena(&h, b), "two arenas");
    let barks = |h: &mut H, p| {
        h.got(p)
            .into_iter()
            .filter(|g| matches!(g, Got::Chat(_, _, t) if t == "Crier: Fresh news!"))
            .count()
    };
    // all eight criers see a player come near on the same tick
    h.move_to(a, 8160, 8192);
    h.move_to(b, 8160, 8192);
    h.tick(150);
    assert_eq!(barks(&mut h, a), 3, "three in the first arena");
    assert_eq!(barks(&mut h, b), 3, "and three in the second");
}

#[test]
fn leaving_the_arena_ends_the_talk_without_a_message() {
    let mut h = H::new("Spawn1 = qm 8192 8192\n");
    let p = h.join("roaming-pilot", true, NEAR_QM);
    h.pick(p, 0, None, Choice::Open);
    let root = one(&h.windows(p), 0);
    oss_server::modules::arenaman::leave_arena(&mut h.zone, p);
    h.tick(5);
    // nothing is sent: the client drops the dialogue itself on leaving
    assert!(h.windows(p).is_empty());
    // back in the arena: the HUD no longer holds the old node, and a new
    // talk starts at the root
    h.enter(p, -1);
    h.move_to(p, NEAR_QM.0, NEAR_QM.1);
    h.tick(5);
    h.got(p);
    h.pick(p, 0, Some(root.node), Choice::Option(0));
    assert!(
        h.windows(p).is_empty(),
        "a pick on the old node does nothing"
    );
    h.pick(p, 0, None, Choice::Open);
    assert_eq!(one(&h.windows(p), 0).node, root.node);
}
