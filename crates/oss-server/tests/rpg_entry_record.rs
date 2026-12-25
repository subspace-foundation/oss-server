//! `[Rpg] EntryFlag` and an owned arena's record (oss-server#509): the
//! owner and co-moderators of the `active` record covering an arena are
//! staff there, let in and told what its quests lack, and anyone else
//! without the flag is sent back. A session group (`?grplogin`) taken before
//! entering doesn't hide the record: entering works the groups out again.
//! One taken inside the arena stays until they leave, and the quest host
//! adds the players in an arena again when its world is rebuilt: the record
//! still makes them staff then.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::capman::Groups;
use oss_server::modules::core as core_mod;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

static NEXT: AtomicU64 = AtomicU64::new(0);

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
"#;

/// `guest` is a session group of no staff level, with a password.
/// A quest a hit fails: without watchdamage, staff are told it can't see
/// hits.
const CLEAN: &str = r#"format = 1
id = "clean"
name = "Clean Run"
repeat = "always"
start = { on = "signal", name = "clean" }
[[stage]]
id = "s"
rules = [ { on = "hit_taken", do = [ { do = "fail", text = "You were hit." } ] } ]
goals = [ { id = "go", on = "elapsed", seconds = 3 } ]
"#;

/// What staff entering the vault are told, watchdamage not loaded.
const UNWATCHED: &str = "Quest warning: the watchdamage module isn't loaded, so only NPCs' estimated hits reach these quests: Clean Run.";

const VAULT: &[u8] = b"[General]\nMap = rpg.lvl\n[Npc]\nPacks = packs/vault.npcs\n\
Spawn1 = drone 8192 8192\n[Rpg]\nEntryFlag = key\n";

const GROUPS: &[u8] = b"[default]\ncmd_go = 1\ncmd_grplogin = 1\n\
[guest]\ncmd_go = 1\ncmd_grplogin = 1\n\
[arenaowner]\ncmd_go = 1\ncmd_grplogin = 1\n\
[arenacomod]\ncmd_go = 1\ncmd_grplogin = 1\n";

struct T {
    zone: Zone,
    dir: PathBuf,
    lo: Loopback,
    t: u64,
}

impl Drop for T {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn write(dir: &Path, p: &str, data: &[u8]) {
    let p = dir.join(p);
    std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    std::fs::write(p, data).expect("write");
}

impl T {
    /// A zone whose owned arena `vault` (owner `owen`, co-moderator
    /// `cora`) runs a pack and admits only holders of its flag `key`.
    fn new() -> T {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rpg-entry-rec-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = |p: &str, data: &[u8]| write(&dir, p, data);
        w(
            "conf/global.conf",
            b"[Chat]\nMessageReliable = 1\nFloodLimit = 0\n",
        );
        w("conf/groupdef.conf", GROUPS);
        w("conf/staff.conf", b"[GroupPasswords]\nguest = welcome\n");
        let mut passwd = "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[users]\n".to_owned();
        for name in ["owen", "cora", "vic"] {
            let hash = oss_server::modules::auth_file::hash_password(name, "x");
            passwd.push_str(&format!("{name} = {hash}\n"));
        }
        w("conf/passwd.conf", passwd.as_bytes());
        w("maps/rpg.lvl", &oss_formats::Level::default().to_bytes());
        w(
            "packs/vault.npcs/server/npcs/drone.npc.toml",
            DRONE.as_bytes(),
        );
        w("arenas/(default)/arena.conf", b"[General]\nMap = rpg.lvl\n");
        w("arenas/vault/arena.conf", VAULT);
        w(
            "packs/vault.npcs/server/quests/clean.quest.toml",
            CLEAN.as_bytes(),
        );
        w(
            "arena-templates/default/arena.conf",
            b"; the record's template\n",
        );
        w(
            "data/arenas.json",
            serde_json::json!({
                "records": [{
                    "name": "vault", "owner": "owen", "state": "active",
                    "template": "default", "pitch": "A vault.", "reason": null,
                    "comods": ["cora"]
                }],
                "log": []
            })
            .to_string()
            .as_bytes(),
        );
        let modules: Vec<&str> = DEFAULT_MODULES
            .iter()
            .copied()
            .chain(["extension", "lua", "fake", "npc", "rpg", "arenaown"])
            .collect();
        let zone = ServerBuilder::new(&dir)
            .modules(modules)
            .build_zone()
            .expect("zone");
        T {
            zone,
            dir,
            lo: Loopback::default(),
            t: 0,
        }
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

    /// Logs in with password `x` and enters arena `0`.
    fn join(&mut self, name: &str) -> PlayerId {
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
        self.go(p, "0");
        p
    }

    fn go(&mut self, p: PlayerId, arena: &str) {
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: c2s::arena_type::NAMED,
            arena: FixedStr::new(arena.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(60);
    }

    fn chat(&mut self, p: PlayerId, line: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: line.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(5);
    }

    fn texts(&mut self, p: PlayerId) -> Vec<String> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d[0] == s2c::kind::CHAT)
            .map(|(d, _)| {
                String::from_utf8_lossy(&S2CChat::decode(&d).expect("chat").0.text).into_owned()
            })
            .collect()
    }

    fn arena(&self, p: PlayerId) -> String {
        let a = self
            .zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("in an arena");
        self.zone.arenas.get(a).expect("arena").name.clone()
    }

    fn group(&self, p: PlayerId) -> String {
        let g = self.zone.iface::<dyn Groups>().expect("groupman");
        g.group(&self.zone, p)
    }

    /// `p` asks for `vault`: whether they are let in, and what they were
    /// told.
    fn enter(&mut self, p: PlayerId) -> (bool, Vec<String>) {
        self.texts(p);
        self.go(p, "vault");
        (self.arena(p) == "vault", self.texts(p))
    }

    /// The vault's config read again with an engine limit changed: its
    /// world and quests are built again, and the players in it added again,
    /// with no entering.
    fn rebuild_vault(&mut self) {
        let mut conf = VAULT.to_vec();
        conf.extend_from_slice(b"[Npc]\nMaxPerArena = 20\n");
        write(&self.dir, "arenas/vault/arena.conf", &conf);
        oss_server::modules::arenaman::reload_config(&mut self.zone);
        self.tick(20);
    }

    /// `p` logs in to the session group `guest`.
    fn guest(&mut self, p: PlayerId) {
        self.chat(p, "?grplogin guest welcome");
        let said = self.texts(p);
        assert!(
            said.iter().any(|t| t == "You are now in group guest."),
            "{said:?}"
        );
        assert_eq!(self.group(p), "guest");
    }
}

#[test]
fn the_records_owner_and_co_moderator_are_let_in_and_told_as_staff() {
    let mut t = T::new();
    for name in ["owen", "cora"] {
        let p = t.join(name);
        // a session group before entering goes on entering
        t.guest(p);
        let (inside, said) = t.enter(p);
        assert!(inside, "{name} let in: {said:?}");
        assert!(
            !said.iter().any(|l| l == "You can't enter vault yet."),
            "{said:?}"
        );
        assert!(said.iter().any(|l| l == UNWATCHED), "{name}: {said:?}");
    }
}

#[test]
fn a_session_group_taken_inside_leaves_the_owner_staff_through_a_rebuild() {
    let mut t = T::new();
    let owen = t.join("owen");
    let (inside, said) = t.enter(owen);
    assert!(inside && said.iter().any(|l| l == UNWATCHED), "{said:?}");
    t.guest(owen);
    t.texts(owen);
    t.rebuild_vault();
    assert_eq!(t.arena(owen), "vault");
    assert_eq!(t.group(owen), "guest", "still under it");
    let said = t.texts(owen);
    assert!(said.iter().any(|l| l == UNWATCHED), "{said:?}");
}

#[test]
fn anyone_else_is_sent_back() {
    let mut t = T::new();
    let p = t.join("vic");
    let (inside, said) = t.enter(p);
    assert!(!inside, "sent back");
    assert!(
        said.iter().any(|l| l == "You can't enter vault yet."),
        "{said:?}"
    );
    assert!(!said.iter().any(|l| l == UNWATCHED), "{said:?}");
}
