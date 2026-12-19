//! `adopt_arena` and `?arenaowner` (oss-server#333, zone-link 0.20.0): an
//! arena from the zone's own configuration has no record, so a player who is
//! only staff there doesn't own it and its owner writes are `not_found`.
//! Staff give it an owner, from a site or in game, through one code path
//! with `transfer_arena`, and the owner then owns it on the site and writes
//! to it as an owner. Staff there who are not owners stay staff.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::wire::FixedStr;
use oss_server::commands::Target;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown;
use oss_server::modules::cmdman;
use oss_server::modules::core as core_mod;
use oss_server::modules::pack_archive;
use oss_server::modules::zonelink::arenas::{Kind, State};
use oss_server::modules::zonelink::proto::ErrorObj;
use oss_server::modules::zonelink::writes::{self, Begun};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

const GLOBAL: &str = "[Directory]\nName = Invented Zone\n[Arenas]\nOwnerWrites = settings, map, files, pack\nOwnerSettings = Misc:GreetMessage text 40\nSources = https://files.example\n";

/// The groups: arena staff (`mod`, `zonelink_arena` in one arena), zone
/// staff who may type the command (`sysop`), and zone staff who may decide
/// on arenas but not type it (`helper`).
const GROUPS: &[u8] = b"[default]\ncmd_go\n[arenaowner]\ncmd_go\n[mod]\ncmd_go\nzonelink_arena\n\
[sysop]\ncmd_go\nzonelink_arenas\ncmd_arenaowner\n[helper]\ncmd_go\nzonelink_arenas\n";

/// Alice and Bob are staff in `base`, an arena from the configuration.
const STAFF: &[u8] =
    b"[(global)]\nzone op = sysop\nzone helper = helper\n[base]\nalice = mod\nbob = mod\n";

const MAP: &[u8] = &[0x0a, 0x40, 0x01, 0x01];

struct T {
    zone: Zone,
    dir: PathBuf,
    lo: Loopback,
    t: u64,
    bindings: BTreeMap<String, String>,
    n: u32,
}

impl Drop for T {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn write(dir: &std::path::Path, p: &str, data: &[u8]) {
    let p = dir.join(p);
    std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    std::fs::write(p, data).expect("write");
}

fn sha(data: &[u8]) -> String {
    pack_archive::hex(&pack_archive::sha256(data))
}

fn map_args(arena: &str) -> Value {
    json!({"name": arena, "file": "mine.lvl", "url": "https://files.example/mine.lvl",
           "sha256": sha(MAP), "size": MAP.len()})
}

impl T {
    /// A zone where Alice owns `duel` (asked for through the zone) and is
    /// staff in `base`.
    fn new() -> T {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("arenaown-adopt-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = |p: &str, data: &[u8]| write(&dir, p, data);
        w("conf/global.conf", GLOBAL.as_bytes());
        w("conf/groupdef.conf", GROUPS);
        w("conf/staff.conf", STAFF);
        w(
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        );
        w("arenas/(default)/arena.conf", b"[Lua]\nModules =\n");
        w(
            "arenas/base/arena.conf",
            b"; from the zone's configuration\n[Misc]\nGreetMessage = Base.\n[Lua]\nModules =\n",
        );
        w(
            "arena-templates/default/arena.conf",
            b"[Misc]\nGreetMessage = Hello.\n[Lua]\nModules =\n",
        );
        let zone = ServerBuilder::new(&dir)
            .modules(DEFAULT_MODULES.iter().copied().chain(["arenaown"]))
            .build_zone()
            .expect("zone");
        let bindings = [
            ("b_op", "Zone Op"),
            ("b_helper", "Zone Helper"),
            ("b_alice", "Alice"),
            ("b_bob", "Bob"),
        ]
        .into_iter()
        .map(|(b, n)| (b.to_owned(), n.to_owned()))
        .collect();
        let mut t = T {
            zone,
            dir,
            lo: Loopback::default(),
            t: 0,
            bindings,
            n: 0,
        };
        let (res, _) = t.op(
            "b_alice",
            "request_arena",
            json!({"name": "duel", "pitch": "a place to duel"}),
        );
        assert!(res["error"].is_null(), "{res}");
        t
    }

    /// An arena op as the link runs it: the `res` and its events' kinds.
    fn op(&mut self, binding: &str, op: &str, args: Value) -> (Value, Vec<Kind>) {
        self.n += 1;
        let args: Map<String, Value> = serde_json::from_value(args).expect("args");
        let scopes = ["read".to_owned(), "arenas".to_owned()];
        let (res, events) = arenaown::answer(
            &mut self.zone,
            &self.bindings,
            &scopes,
            0,
            &format!("r{}", self.n),
            op,
            binding,
            &args,
        );
        arenaown::publish(&mut self.zone, &events);
        (
            serde_json::to_value(res).expect("res"),
            events.iter().map(|e| e.kind).collect(),
        )
    }

    /// The names `list_my_arenas` gives a binding.
    fn mine(&mut self, binding: &str) -> Vec<String> {
        let (res, _) = self.op(binding, "list_my_arenas", json!({}));
        res["ok"]["arenas"]
            .as_array()
            .expect("arenas")
            .iter()
            .map(|a| a["name"].as_str().expect("name").to_owned())
            .collect()
    }

    /// `set_arena_map` as the link runs it, the map served as sent: the
    /// error code, or "" when it went through.
    fn put_map(&mut self, binding: &str, arena: &str) -> String {
        self.n += 1;
        let args: Map<String, Value> = serde_json::from_value(map_args(arena)).expect("args");
        let scopes = ["read".to_owned(), "arenas".to_owned()];
        let (begun, dir) = arenaown::begin_write(
            &mut self.zone,
            &self.bindings,
            &scopes,
            0,
            &format!("w{}", self.n),
            "set_arena_map",
            binding,
            &args,
        );
        let plan = match begun {
            Begun::Done(res) => {
                let res = serde_json::to_value(res).expect("res");
                return res["error"]["code"].as_str().unwrap_or("").to_owned();
            }
            Begun::Go(plan) => plan,
        };
        let (need, check) = plan.fetch.clone().expect("a map is fetched");
        let fetched = writes::fetch_and_check(
            &need,
            check,
            |_| Ok::<_, ErrorObj>(MAP.to_vec()),
            pack_archive::ANY,
            pack_archive::ANY,
        );
        let staged = match (&fetched, &dir) {
            (Ok(Some(c)), Some(d)) => Some(arenaown::owner::stage(d, &c.data).expect("staged")),
            _ => None,
        };
        let (res, events) =
            arenaown::finish_write(&mut self.zone, &self.bindings, &plan, fetched, staged);
        arenaown::publish(&mut self.zone, &events);
        let res = serde_json::to_value(res).expect("res");
        res["error"]["code"].as_str().unwrap_or("").to_owned()
    }

    fn record(&mut self, name: &str) -> Option<(String, State, String)> {
        let book = arenaown::take_book(&mut self.zone);
        let r = book
            .records
            .get(name)
            .map(|r| (r.owner.clone(), r.state, r.template.clone()));
        arenaown::put_book(&mut self.zone, book);
        r
    }

    fn last_event(&mut self) -> (Kind, String, Option<String>) {
        let book = arenaown::take_book(&mut self.zone);
        let e = book.log.last().expect("an event");
        let out = (e.kind, e.owner.clone(), e.by.clone());
        arenaown::put_book(&mut self.zone, book);
        out
    }

    fn log_len(&mut self) -> usize {
        let book = arenaown::take_book(&mut self.zone);
        let n = book.log.len();
        arenaown::put_book(&mut self.zone, book);
        n
    }

    fn tick(&mut self) {
        self.t += 1;
        self.zone.set_now(Ticks(self.t));
        oss_server::timers::run_due(&mut self.zone);
        self.lo.collect(&mut self.zone);
    }

    /// A logged-in player in `arena`.
    fn join(&mut self, name: &str, arena: &str) -> PlayerId {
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
        self.zone.handle_packet(p, &buf);
        for _ in 0..10 {
            self.tick();
        }
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: c2s::arena_type::NAMED,
            arena: FixedStr::new(arena.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        for _ in 0..30 {
            self.tick();
        }
        // logged in, so the staff list's group applies, as after a real login
        if let Some(pl) = self.zone.players.get_mut(p) {
            pl.authenticated = true;
        }
        oss_server::modules::capman::regroup(&mut self.zone, p);
        p
    }

    /// A command line typed by `p`, through the command manager, so the
    /// command's own capability is checked as in play.
    fn say(&mut self, p: PlayerId, line: &str) {
        cmdman::command(&mut self.zone, p, line, Target::None);
        self.tick();
    }
}

#[test]
fn an_owner_of_one_arena_who_is_staff_in_another_owns_only_the_first_until_given_it() {
    let mut t = T::new();
    // Alice owns duel and is staff in base: only duel is hers. base has no
    // record, so it is a zone arena (zone-link 0.25.0): an arena group's
    // rights are not enough for its owner writes, the zone's staff may
    assert_eq!(t.mine("b_alice"), ["duel"]);
    assert_eq!(t.put_map("b_alice", "base"), "forbidden");
    assert_eq!(t.put_map("b_op", "base"), "");
    assert_eq!(t.record("base"), None, "a staff write makes no record");

    // staff give base to Alice over the link: no PerPlayer check, though she
    // owns duel already and the default PerPlayer is 1
    let before = t.log_len();
    let (res, kinds) = t.op(
        "b_op",
        "adopt_arena",
        json!({"name": "base", "to": "Alice"}),
    );
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(res["ok"]["arena"]["owner"], "alice");
    assert_eq!(res["ok"]["arena"]["state"], "active");
    assert_eq!(
        res["ok"]["arena"]["template"], "base",
        "its own name: not made from a template"
    );
    assert_eq!(res["ok"]["arena"]["pitch"], "base");
    assert_eq!(kinds, [Kind::Transferred], "one transferred event");
    assert_eq!(t.log_len(), before + 1);
    assert_eq!(
        t.last_event(),
        (
            Kind::Transferred,
            "alice".to_owned(),
            Some("zone op".to_owned())
        )
    );

    // now she owns both, and writes to base as its owner
    assert_eq!(t.mine("b_alice"), ["base", "duel"]);
    assert_eq!(t.put_map("b_alice", "base"), "");
    // Bob, staff in base and not its owner, is still not an owner there
    assert_eq!(t.mine("b_bob"), Vec::<String>::new());
    assert_eq!(t.put_map("b_bob", "base"), "forbidden");
}

#[test]
fn adopt_refuses_in_the_spec_order() {
    let mut t = T::new();
    let code = |t: &mut T, b: &str, args: Value| {
        let (res, kinds) = t.op(b, "adopt_arena", args);
        assert!(kinds.is_empty(), "a refusal appends nothing");
        res["error"]["code"].as_str().unwrap_or("").to_owned()
    };
    // an arena that doesn't exist, before forbidden
    assert_eq!(
        code(&mut t, "b_alice", json!({"name": "nowhere", "to": "Alice"})),
        "not_found"
    );
    // zonelink_arena in an arena group is not enough
    assert_eq!(
        code(&mut t, "b_alice", json!({"name": "base", "to": "Alice"})),
        "forbidden"
    );
    // an owned arena changes owner with transfer_arena
    assert_eq!(
        code(&mut t, "b_op", json!({"name": "duel", "to": "Bob"})),
        "wrong_state"
    );
    // a player the zone doesn't know
    assert_eq!(
        code(
            &mut t,
            "b_op",
            json!({"name": "base", "to": "Nobody Known"})
        ),
        "unknown_player"
    );
    assert_eq!(t.record("base"), None, "nothing made");
}

#[test]
fn an_adopted_record_survives_a_restart() {
    let mut t = T::new();
    let (res, _) = t.op(
        "b_op",
        "adopt_arena",
        json!({"name": "base", "to": "Alice"}),
    );
    assert!(res["error"].is_null(), "{res}");
    // the book on disk, read back as the module loads it: the adopted
    // record is a valid one
    let saved = std::fs::read_dir(&t.dir).expect("dir").flatten().count();
    assert!(saved > 0);
    let zone = ServerBuilder::new(&t.dir)
        .modules(DEFAULT_MODULES.iter().copied().chain(["arenaown"]))
        .build_zone()
        .expect("zone again");
    let old = std::mem::replace(&mut t.zone, zone);
    drop(old);
    assert_eq!(
        t.record("base"),
        Some(("alice".to_owned(), State::Active, "base".to_owned())),
        "the book loaded, not refused as damaged"
    );
    assert_eq!(t.mine("b_alice"), ["base", "duel"]);
}

#[test]
fn arenaowner_adopts_or_transfers_and_needs_its_own_capability() {
    let mut t = T::new();
    // the players given arenas have logged in to the zone, so it knows them
    let alice = t.join("Alice", "duel");
    t.join("Bob", "duel");
    let op = t.join("Zone Op", "duel");
    // an arena without a record: adopt_arena
    t.say(op, "arenaowner base Alice");
    assert_eq!(
        t.record("base"),
        Some(("alice".to_owned(), State::Active, "base".to_owned()))
    );
    assert_eq!(
        t.last_event(),
        (
            Kind::Transferred,
            "alice".to_owned(),
            Some("zone op".to_owned())
        )
    );
    // an arena with one: transfer_arena, through the same path
    t.say(op, "arenaowner duel Bob");
    assert_eq!(t.record("duel").map(|r| r.0), Some("bob".to_owned()));
    assert_eq!(
        t.last_event(),
        (
            Kind::Transferred,
            "bob".to_owned(),
            Some("zone op".to_owned())
        )
    );
    assert_eq!(t.mine("b_bob"), ["duel"]);

    // an unknown arena or player changes nothing
    let before = t.log_len();
    t.say(op, "arenaowner nowhere Alice");
    t.say(op, "arenaowner base Nobody Known");
    assert_eq!(t.log_len(), before);

    // zonelink_arenas without cmd_arenaowner: the command doesn't run
    let helper = t.join("Zone Helper", "duel");
    t.say(helper, "arenaowner base Bob");
    assert_eq!(t.record("base").map(|r| r.0), Some("alice".to_owned()));
    // an arena's staff may not type it either
    t.say(alice, "arenaowner duel Alice");
    assert_eq!(t.record("duel").map(|r| r.0), Some("bob".to_owned()));
    assert_eq!(t.log_len(), before);
}
