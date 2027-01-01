//! Owner scripts running in a real zone (modules `arenaown` and `lua`,
//! zone-link's owner scripts, oss-server#312): an enabled script runs in
//! its arena while the arena is live and follows every script write; an
//! arena's scripts share one store, kept in `scripts.json`, and one budget
//! a second; prints and failures go to the script log; a script that runs
//! away, holds too much memory or keeps its thread too long fails alone; a
//! suspended arena, owner scripts turned off, or a zone that can't keep up
//! stops them. Scripts read no locked setting, get events
//! after the arena's modules with `game` first, and at most eight run. The
//! operator's `?ownerscripts` stops them for the zone or one arena until
//! `on`, never runs one that anything else keeps off, and lists them, as
//! `?luastatus` lists an arena's.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::lua::owner::SHED_TICKS;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown;
use oss_server::modules::core as core_mod;
use oss_server::modules::zonelink::writes::Begun;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

const ON: &str = "OwnerScripts = on";
const OFF: &str = "OwnerScripts = off";

fn global(scripts: &str) -> String {
    global_with(scripts, 64)
}

fn global_with(scripts: &str, store_max: u64) -> String {
    format!(
        "[Directory]\nName = Invented Zone\n[Chat]\nMessageReliable = 1\nFloodLimit = 1000\n[Arenas]\nOwnerWrites = settings, scripts\n{scripts}\nScriptStoreMaxBytes = {store_max}\n"
    )
}

/// Greets each player entering the arena.
const GREET: &str = "on('player.enter', function(p) server.arena_message('hi ' .. p.name) end)\n";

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

fn args(v: Value) -> Map<String, Value> {
    serde_json::from_value(v).expect("args")
}

impl T {
    /// A zone running `lua` and `arenaown`, owner scripts on, with
    /// Alice's active arena `duel`.
    fn new() -> T {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("owner-scripts-run-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = |p: &str, data: &[u8]| write(&dir, p, data);
        w("conf/global.conf", global(ON).as_bytes());
        w(
            "conf/groupdef.conf",
            b"[default]\ncmd_go\ncmd_dance\n[sysop]\ncmd_go\nzonelink_arenas\ncmd_ownerscripts\ncmd_luastatus\n[smod]\ncmd_ownerscripts\nprivcmd_ownerscripts\n[privop]\ncmd_go\nprivcmd_ownerscripts\n",
        );
        // Duel Mod is staff of duel alone, with the command
        w(
            "conf/staff.conf",
            b"[(global)]\nzone op = sysop\npriv op = privop\n[duel]\nduel mod = smod\n",
        );
        // the staff sign in with a password, so the zone gives them their
        // groups
        w(
            "conf/passwd.conf",
            format!(
                "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[users]\nZone Op = {}\nDuel Mod = {}\nPriv Op = {}\n",
                oss_server::modules::auth_file::hash_password("Zone Op", "x"),
                oss_server::modules::auth_file::hash_password("Duel Mod", "x"),
                oss_server::modules::auth_file::hash_password("Priv Op", "x")
            )
            .as_bytes(),
        );
        w("arenas/(default)/arena.conf", b"[Lua]\nModules =\n");
        w(
            "arena-templates/default/arena.conf",
            b"; the default template\n[Lua]\nModules =\n[Misc]\nGreeting = hello\nRoomPassword = invented\n",
        );
        let zone = ServerBuilder::new(&dir)
            .modules(
                DEFAULT_MODULES
                    .iter()
                    .copied()
                    .chain(["extension", "lua", "arenaown"]),
            )
            .build_zone()
            .expect("zone");
        let bindings = [("b_op", "Zone Op"), ("b_alice", "Alice")]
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
        let res = t.answer(
            "b_alice",
            "request_arena",
            json!({"name": "duel", "pitch": "a place to duel"}),
        );
        assert!(res["error"].is_null(), "{res}");
        t
    }

    fn answer(&mut self, binding: &str, op: &str, a: Value) -> Value {
        self.n += 1;
        let scopes = ["read".to_owned(), "arenas".to_owned()];
        let (res, events) = arenaown::answer(
            &mut self.zone,
            &self.bindings,
            &scopes,
            0,
            &format!("a{}", self.n),
            op,
            binding,
            &args(a),
        );
        arenaown::publish(&mut self.zone, &events);
        serde_json::to_value(res).expect("res")
    }

    /// An owner write (a script op) as the link runs it: its `ok`.
    fn ok(&mut self, binding: &str, op: &str, a: Value) -> Value {
        let res = self.write_op(binding, op, a);
        assert!(res["error"].is_null(), "{op}: {res}");
        res["ok"].clone()
    }

    /// An owner write (a script op) as the link runs it: its answer.
    fn write_op(&mut self, binding: &str, op: &str, a: Value) -> Value {
        self.n += 1;
        let scopes = ["read".to_owned(), "arenas".to_owned()];
        let id = format!("w{}", self.n);
        let (begun, _) = arenaown::begin_write(
            &mut self.zone,
            &self.bindings,
            &scopes,
            0,
            &id,
            op,
            binding,
            &args(a),
        );
        match begun {
            Begun::Done(res) => serde_json::to_value(res).expect("res"),
            Begun::Go(plan) => {
                let (res, events) =
                    arenaown::finish_write(&mut self.zone, &self.bindings, &plan, Ok(None), None);
                arenaown::publish(&mut self.zone, &events);
                serde_json::to_value(res).expect("res")
            }
        }
    }

    fn set(&mut self, script: &str, source: &str) {
        self.ok(
            "b_alice",
            "set_arena_script",
            json!({"name": "duel", "script": script, "source": source}),
        );
    }

    fn enable(&mut self, script: &str, on: bool) {
        self.ok(
            "b_alice",
            "set_arena_script_enabled",
            json!({"name": "duel", "script": script, "enabled": on}),
        );
    }

    /// Each script's state, as `list_arena_scripts` gives it.
    fn states(&mut self) -> Vec<(String, String)> {
        let list = self.ok("b_alice", "list_arena_scripts", json!({"name": "duel"}));
        list["scripts"]
            .as_array()
            .expect("scripts")
            .iter()
            .map(|e| {
                (
                    e["script"].as_str().unwrap_or("").to_owned(),
                    e["state"].as_str().unwrap_or("").to_owned(),
                )
            })
            .collect()
    }

    /// Whether the zone runs `script` in `duel` now, as the host has it.
    fn runs(&self, script: &str) -> bool {
        let Some(arena) = self
            .zone
            .arenas
            .iter()
            .find(|a| a.name == "duel")
            .map(|a| a.id)
        else {
            return false;
        };
        oss_server::lua::host::module_state(&self.zone, arena, &format!("@{script}"))
            .is_some_and(|m| m.running)
    }

    fn state(&mut self, script: &str) -> String {
        self.states()
            .into_iter()
            .find(|(s, _)| s == script)
            .map(|(_, st)| st)
            .expect("the script is listed")
    }

    /// The arena's script log, as `script: line`.
    fn log(&mut self) -> Vec<String> {
        let log = self.ok("b_alice", "arena_script_log", json!({"name": "duel"}));
        log["lines"]
            .as_array()
            .expect("lines")
            .iter()
            .map(|l| {
                format!(
                    "{}: {}",
                    l["script"].as_str().unwrap_or(""),
                    l["line"].as_str().unwrap_or("")
                )
            })
            .collect()
    }

    fn kept(&self) -> Value {
        // the zone writes it off the game thread
        oss_server::lua::owner::settle();
        let b = std::fs::read(self.dir.join("arenas/duel/scripts.json")).expect("scripts.json");
        serde_json::from_slice(&b).expect("json")
    }

    /// Moves the zone `step` ticks on, `n` times.
    fn ticks_by(&mut self, n: u64, step: u64) {
        for _ in 0..n {
            self.t += step;
            self.zone.set_now(Ticks(self.t));
            oss_server::timers::run_due(&mut self.zone);
            self.lo.collect(&mut self.zone);
        }
    }

    fn ticks(&mut self, n: u64) {
        self.ticks_by(n, 1);
    }

    /// Ticks to the start of the next second of zone time.
    fn next_second(&mut self) {
        let left = 100 - self.t % 100;
        self.ticks(left);
    }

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
        self.zone.handle_packet(p, &buf);
        self.ticks(10);
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: c2s::arena_type::NAMED,
            arena: FixedStr::new(b"duel"),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.ticks(20);
        let here = self
            .zone
            .players
            .get(p)
            .is_some_and(|pl| pl.status == oss_server::player::PlayerStatus::Playing);
        assert!(here, "{name} is in duel");
        p
    }

    fn chat(&mut self, p: PlayerId, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.ticks(2);
    }

    /// `p` sends `text` privately to `to`.
    fn chat_private(&mut self, p: PlayerId, to: PlayerId, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PRIVATE,
            sound: 0,
            pid: to.0 as i16,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.ticks(2);
    }

    /// The chat lines `p` was sent since the last call.
    fn texts(&mut self, p: PlayerId) -> Vec<String> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
            .map(|(d, _)| {
                let c = S2CChat::decode(&d).expect("chat").0;
                String::from_utf8_lossy(&c.text).into_owned()
            })
            .collect()
    }

    fn set_owner_scripts(&mut self, scripts: &str) {
        self.set_global(&global(scripts));
    }

    fn set_global(&mut self, text: &str) {
        write(&self.dir, "conf/global.conf", text.as_bytes());
        assert!(
            !self.zone.cfg.reload_changed().is_empty(),
            "the change is seen"
        );
    }
}

#[test]
fn an_enabled_script_runs_in_its_live_arena_and_follows_every_write() {
    let mut t = T::new();
    t.set("game", GREET);
    // nobody has started the arena yet
    assert_eq!(t.state("game"), "stopped");
    let alice = t.join("Alice");
    assert!(t.texts(alice).iter().any(|l| l == "hi Alice"), "it runs");
    assert_eq!(t.state("game"), "running");

    // a new source replaces the running one at once
    t.set(
        "game",
        "on('player.enter', function(p) server.arena_message('hello ' .. p.name) end)\n",
    );
    t.texts(alice);
    t.join("Bob");
    let heard = t.texts(alice);
    assert!(heard.iter().any(|l| l == "hello Bob"), "{heard:?}");
    assert!(!heard.iter().any(|l| l == "hi Bob"), "{heard:?}");

    // disabled, it stops
    t.enable("game", false);
    assert_eq!(t.state("game"), "disabled");
    t.join("Carol");
    let heard = t.texts(alice);
    assert!(!heard.iter().any(|l| l.contains("Carol")), "{heard:?}");

    // removed, it never runs again
    t.enable("game", true);
    t.ok(
        "b_alice",
        "remove_arena_script",
        json!({"name": "duel", "script": "game"}),
    );
    t.join("Dave");
    let heard = t.texts(alice);
    assert!(!heard.iter().any(|l| l.contains("Dave")), "{heard:?}");
}

#[test]
fn an_arenas_scripts_share_one_store_kept_in_its_scripts_file() {
    let mut t = T::new();
    t.set(
        "game",
        "on('player.enter', function(p) store.set('last', p.name) end)\n",
    );
    // named `a`, before `game` by name: `game` still gets each event first
    t.set(
        "a",
        "on('player.enter', function(p) server.arena_message('last ' .. tostring(store.get('last'))) end)\n",
    );
    let alice = t.join("Alice");
    // `game` runs first, and `a` reads what it set
    assert!(
        t.texts(alice).iter().any(|l| l == "last Alice"),
        "the store is shared"
    );
    // kept at the next second, not at every write
    t.next_second();
    assert_eq!(t.kept()["data"]["last"], "Alice");

    // a set over ScriptStoreMaxBytes (64) is a limit error and changes
    // nothing
    t.set(
        "big",
        &format!(
            "on('player.enter', function(p) store.set('big', '{}') end)\n",
            "x".repeat(80)
        ),
    );
    t.join("Bob");
    t.next_second();
    assert_eq!(t.kept()["data"]["last"], "Bob");
    assert!(t.kept()["data"].get("big").is_none());
    assert!(
        t.log()
            .iter()
            .any(|l| l.starts_with("big: ") && l.contains("limit")),
        "{:?}",
        t.log()
    );

    // a wipe empties the data the running scripts see
    t.ok(
        "b_alice",
        "wipe_arena_script_data",
        json!({"name": "duel", "confirm": "duel"}),
    );
    t.ok(
        "b_alice",
        "remove_arena_script",
        json!({"name": "duel", "script": "game"}),
    );
    t.texts(alice);
    t.join("Carol");
    assert!(
        t.texts(alice).iter().any(|l| l == "last nil"),
        "the running scripts see the wipe"
    );
}

#[test]
fn prints_and_a_failed_load_go_to_the_script_log() {
    let mut t = T::new();
    let alice = t.join("Alice");
    t.set("game", "print('starting')\nerror('nope')\n");
    assert_eq!(t.state("game"), "failed");
    let log = t.log();
    assert!(log.iter().any(|l| l == "game: starting"), "{log:?}");
    assert!(
        log.iter()
            .any(|l| l.starts_with("game: ") && l.contains("nope")),
        "{log:?}"
    );
    assert!(
        log.iter().any(|l| l == "game: stopped: it failed to load"),
        "{log:?}"
    );
    // kept in the file too, by the next second
    t.next_second();
    assert_eq!(t.kept()["scripts"][0]["failed"], true);

    // enabling it again tries it again
    let before = t.log().len();
    t.enable("game", true);
    assert_eq!(t.state("game"), "failed");
    assert!(t.log().len() > before, "it was tried again");

    // a source that loads runs
    t.set("game", GREET);
    assert_eq!(t.state("game"), "running");
    t.texts(alice);
    t.join("Bob");
    assert!(t.texts(alice).iter().any(|l| l == "hi Bob"));
}

/// Each of `src`'s three runaway calls is an overrun: the script fails,
/// and `game` beside it keeps running.
fn fails_alone(src: &str, why: &str) {
    let mut t = T::new();
    let alice = t.join("Alice");
    t.set("game", GREET);
    t.set("wild", src);
    assert_eq!(t.state("wild"), "running");
    for name in ["Bob", "Carol", "Dave"] {
        t.join(name);
    }
    assert_eq!(t.state("wild"), "failed");
    assert_eq!(t.state("game"), "running");
    let log = t.log();
    let stopped = format!("wild: stopped: {why}: ");
    assert!(log.iter().any(|l| l.starts_with(&stopped)), "{log:?}");
    t.texts(alice);
    t.join("Erin");
    assert!(
        t.texts(alice).iter().any(|l| l == "hi Erin"),
        "game runs on"
    );
}

#[test]
fn a_runaway_script_fails_alone() {
    fails_alone(
        "on('player.enter', function() while true do end end)\n",
        "budget",
    );
}

#[test]
fn a_script_holding_too_much_memory_fails_alone() {
    // about 3.5 MiB kept: more than an owner script's 2 MiB, well under a
    // module's 8 MiB
    fails_alone(
        "local kept = {}\non('player.enter', function() for i = 1, 56 do kept[#kept + 1] = string.rep('x', 65536) .. #kept end end)\n",
        "memory",
    );
}

#[test]
fn a_script_holding_its_thread_too_long_fails_alone() {
    // every call is past the backstop
    let was = oss_server::lua::engine::hold_calls_to(Some(std::time::Duration::ZERO));
    struct Restore(Option<std::time::Duration>);
    impl Drop for Restore {
        fn drop(&mut self) {
            oss_server::lua::engine::hold_calls_to(self.0);
        }
    }
    let _restore = Restore(was);
    let mut t = T::new();
    t.join("Alice");
    // a light handler, which the backstop checks as it loops (every 256
    // instructions)
    t.set(
        "wild",
        "on('player.enter', function() for i = 1, 1000 do end end)\n",
    );
    for name in ["Bob", "Carol", "Dave"] {
        t.join(name);
    }
    assert_eq!(t.state("wild"), "failed");
    assert!(
        t.log()
            .iter()
            .any(|l| l.starts_with("wild: stopped: budget: ")),
        "{:?}",
        t.log()
    );
}

#[test]
fn an_arenas_scripts_share_one_budget_a_second() {
    let mut t = T::new();
    let alice = t.join("Alice");
    // each is well under one script's second alone, not together
    let busy = "on('chat.message', function() for i = 1, 60000 do end end)\n";
    t.set("a", busy);
    t.set("b", busy);
    for _ in 0..3 {
        t.next_second();
        for _ in 0..10 {
            t.chat(alice, "busy");
        }
    }
    assert_eq!(t.state("a"), "failed");
    assert_eq!(t.state("b"), "failed");
    assert!(
        t.log()
            .iter()
            .any(|l| l == "a: stopped: the arena's scripts went over their budget too often"),
        "{:?}",
        t.log()
    );
}

#[test]
fn a_call_s_overruns_and_over_budget_seconds_count_together() {
    let mut t = T::new();
    let alice = t.join("Alice");
    let busy = "on('chat.message', function() for i = 1, 60000 do end end)\n";
    // a handler that overruns its memory, cheaply, and keeps nothing after
    t.set(
        "a",
        &format!(
            "on('player.enter', function() local t = {{}} for i = 1, 56 do t[i] = string.rep('x', 65536) .. i end end)\n{busy}"
        ),
    );
    t.set("b", busy);
    // a call over its memory: one overrun of a's, the call going on
    t.join("Bob");
    t.next_second();
    // a second over the arena's budget: a's second, b's first
    for _ in 0..10 {
        t.chat(alice, "busy");
    }
    t.next_second();
    assert_eq!(t.state("a"), "running");
    // a's third, of either kind, fails it; b, with one, runs on
    t.join("Carol");
    assert_eq!(t.state("a"), "failed");
    assert_eq!(t.state("b"), "running");
}

#[test]
fn one_script_alone_has_the_whole_budget() {
    let mut t = T::new();
    let alice = t.join("Alice");
    t.set(
        "a",
        "on('chat.message', function() for i = 1, 60000 do end end)\n",
    );
    for _ in 0..3 {
        t.next_second();
        for _ in 0..10 {
            t.chat(alice, "busy");
        }
    }
    assert_eq!(t.state("a"), "running");
}

#[test]
fn suspending_the_arena_stops_its_scripts_and_reviving_it_starts_them() {
    let mut t = T::new();
    let alice = t.join("Alice");
    t.set("game", GREET);
    assert_eq!(t.state("game"), "running");
    let r = t.answer(
        "b_op",
        "suspend_arena",
        json!({"name": "duel", "reason": "a rude map"}),
    );
    assert!(r["error"].is_null(), "{r}");
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    assert_eq!(t.state("game"), "stopped");
    // Alice is still in the arena, and its script no longer runs
    assert!(!t.runs("game"), "it stopped");
    t.texts(alice);

    let r = t.answer("b_op", "revive_arena", json!({"name": "duel"}));
    assert!(r["error"].is_null(), "{r}");
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    assert_eq!(t.state("game"), "running");
    assert!(t.runs("game"));
    let carol = t.join("Carol");
    assert!(
        t.texts(carol).iter().any(|l| l == "hi Carol"),
        "it runs again"
    );
}

#[test]
fn a_script_the_host_stops_gets_no_unload_and_one_stopped_in_order_does() {
    let mut t = T::new();
    t.join("Alice");
    // each prints to the script log as it unloads
    let bye = |_: &str| "on('module.unload', function() print('bye') end)\n".to_owned();
    let unloads = |t: &mut T, key: &str| {
        let line = format!("{key}: bye");
        t.log().iter().filter(|l| **l == line).count()
    };
    t.set(
        "game",
        &format!("command.add('dance', '', function(p) end)\n{}", bye("game")),
    );
    // owner scripts turned off: its command goes with it all the same
    let arena = t
        .zone
        .arenas
        .iter()
        .find(|a| a.name == "duel")
        .map(|a| a.id)
        .expect("duel");
    assert_eq!(t.zone.commands.lookup("dance", Some(arena)).len(), 1);
    t.set_owner_scripts(OFF);
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    assert!(!t.runs("game"));
    assert!(
        t.zone.commands.lookup("dance", Some(arena)).is_empty(),
        "its command went"
    );
    assert_eq!(unloads(&mut t, "game"), 0, "turned off: no unload");
    t.set_owner_scripts(ON);
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    assert!(t.runs("game"));
    // failed by the host: three seconds over the budget they share, each
    // call well within its own
    let busy = "on('chat.message', function() for i = 1, 60000 do end end)\n";
    t.set("wild", &format!("{busy}{}", bye("wild")));
    t.set("other", busy);
    let alice = t.join("Erin");
    for _ in 0..3 {
        t.next_second();
        for _ in 0..10 {
            t.chat(alice, "busy");
        }
    }
    assert_eq!(t.state("wild"), "failed");
    assert_eq!(unloads(&mut t, "wild"), 0, "failed: no unload");
    // disabled by the owner: an orderly stop, which runs it
    t.enable("game", false);
    assert_eq!(unloads(&mut t, "game"), 1, "disabled: its unload runs");
    t.enable("game", true);
    assert!(t.runs("game"));
    // its arena suspended
    let r = t.answer(
        "b_op",
        "suspend_arena",
        json!({"name": "duel", "reason": "a rude map"}),
    );
    assert!(r["error"].is_null(), "{r}");
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    assert!(!t.runs("game"));
    assert_eq!(unloads(&mut t, "game"), 1, "suspended: no unload");
}

#[test]
fn turning_owner_scripts_off_stops_every_one_without_a_restart() {
    let mut t = T::new();
    let alice = t.join("Alice");
    t.set("game", GREET);
    assert!(t.runs("game"));
    t.set_owner_scripts(OFF);
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    assert_eq!(t.state("game"), "off");
    assert!(!t.runs("game"));
    t.texts(alice);
    t.join("Bob");
    assert!(!t.texts(alice).iter().any(|l| l == "hi Bob"), "off");
    // kept, and on again they start
    assert_eq!(t.kept()["scripts"][0]["enabled"], true);
    t.set_owner_scripts(ON);
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    assert_eq!(t.state("game"), "running");
    t.join("Carol");
    assert!(t.texts(alice).iter().any(|l| l == "hi Carol"), "on again");
}

#[test]
fn a_zone_that_cant_keep_up_stops_owner_scripts_first() {
    let mut t = T::new();
    let alice = t.join("Alice");
    t.set("game", GREET);
    // a stall with scripts that cost next to nothing fails none
    t.next_second();
    t.ticks_by(SHED_TICKS, 2);
    assert_eq!(t.state("game"), "running", "idle: not shed");
    t.set(
        "game",
        "on('chat.message', function() for i = 1, 60000 do end end)\n",
    );
    t.next_second();
    // a tick short of shedding in a second, then a second on time forgets it
    t.chat(alice, "busy");
    t.chat(alice, "busy");
    t.ticks_by(SHED_TICKS - 1, 2);
    t.ticks(oss_server::lua::owner::PACE_WINDOW);
    assert_eq!(t.state("game"), "running");
    // a slow tick then one on time, over and over: never two slow in a row,
    // and a tenth of a second lost within one second, by scripts that
    // cost a tenth of their budget
    t.chat(alice, "busy");
    t.chat(alice, "busy");
    for _ in 0..SHED_TICKS {
        t.ticks_by(1, 2);
        t.ticks(1);
    }
    assert_eq!(t.state("game"), "failed");
    let log = t.log();
    assert_eq!(
        log.iter()
            .filter(|l| *l == "game: stopped: the zone could not keep up")
            .count(),
        1,
        "{log:?}"
    );
}

#[test]
fn an_arena_another_names_as_its_score_group_shares_its_points() {
    let mut t = T::new();
    t.set(
        "game",
        "on('chat.message', function(p, kind, text) \
         server.arena_message('added ' .. tostring(score.add(p.pid, 1))) end)\n",
    );
    let alice = t.join("Alice");
    let added = |t: &mut T| {
        t.texts(alice);
        t.chat(alice, "score");
        let heard = t.texts(alice);
        heard
            .iter()
            .find_map(|l| l.strip_prefix("added ").map(|v| v == "true"))
            .unwrap_or_else(|| panic!("{heard:?}"))
    };
    assert!(added(&mut t), "its own points");
    // another arena, running or not, keeps its points under duel's group
    let other = t.dir.join("arenas/other");
    write(
        &t.dir,
        "arenas/other/arena.conf",
        b"[General]\nScoreGroup = duel\n",
    );
    t.next_second();
    assert!(!added(&mut t), "shared within a second");
    std::fs::remove_dir_all(&other).expect("remove");
    t.next_second();
    assert!(added(&mut t), "its own again");
    // a folder named for a numbered arena is no arena's: duel2 reads duel's
    write(
        &t.dir,
        "arenas/duel2/arena.conf",
        b"[General]\nScoreGroup = duel\n",
    );
    write(
        &t.dir,
        "arenas/other/arena.conf",
        b"[General]\nScoreGroup = league\n",
    );
    t.next_second();
    assert!(added(&mut t), "another group, and a numbered folder");
    // a private arena's folder counts as any other
    let private = t.dir.join("arenas/#priv");
    write(
        &t.dir,
        "arenas/#priv/arena.conf",
        b"[General]\nScoreGroup = duel\n",
    );
    t.next_second();
    assert!(!added(&mut t), "a private arena's folder");
    std::fs::remove_dir_all(&private).expect("remove");
    t.next_second();
    assert!(added(&mut t), "its own once more");
    // the other arena's file changes to duel's group, keeping its time (a
    // rewrite within the file system's time resolution); a script that
    // starts knows at once, with no second gone by
    let conf = t.dir.join("arenas/other/arena.conf");
    let then = std::fs::metadata(&conf)
        .and_then(|m| m.modified())
        .expect("time");
    write(
        &t.dir,
        "arenas/other/arena.conf",
        b"[General]\nScoreGroup = duel\n",
    );
    std::fs::File::options()
        .write(true)
        .open(&conf)
        .and_then(|f| f.set_modified(then))
        .expect("keep the time");
    t.set(
        "game",
        "on('chat.message', function(p, kind, text) \
         server.arena_message('added ' .. tostring(score.add(p.pid, 1))) end)\n-- again\n",
    );
    assert!(!added(&mut t), "shared from its start");
}

/// The score groups follow the zone's own search path, includes and
/// fallbacks with it, read afresh; and something that can't be read, other
/// than a file that isn't there, counts every arena's points as shared
/// until it can.
#[test]
fn score_groups_follow_the_search_path_and_fail_closed() {
    let mut t = T::new();
    t.set(
        "game",
        "on('chat.message', function(p, kind, text) \
         server.arena_message('added ' .. tostring(score.add(p.pid, 1))) end)\n",
    );
    let alice = t.join("Alice");
    let added = |t: &mut T| {
        t.texts(alice);
        t.chat(alice, "score");
        let heard = t.texts(alice);
        heard
            .iter()
            .find_map(|l| l.strip_prefix("added ").map(|v| v == "true"))
            .unwrap_or_else(|| panic!("{heard:?}"))
    };
    let duel = b"[General]\nScoreGroup = duel\n";
    let rm = |t: &T, p: &str| std::fs::remove_dir_all(t.dir.join(p)).expect("remove");
    let rm_file = |t: &T, p: &str| std::fs::remove_file(t.dir.join(p)).expect("remove");
    let mkdir = |t: &T, p: &str| std::fs::create_dir_all(t.dir.join(p)).expect("mkdir");
    assert!(added(&mut t), "its own points");

    // an arena.conf that can't be read
    mkdir(&t, "arenas/other/arena.conf");
    t.next_second();
    assert!(!added(&mut t), "an unreadable arena.conf");
    rm(&t, "arenas/other");
    t.next_second();
    assert!(added(&mut t), "read again");

    // an arena.conf that is a link to itself: looking at it is an error
    // other than not-found
    #[cfg(unix)]
    {
        mkdir(&t, "arenas/other");
        std::os::unix::fs::symlink("arena.conf", t.dir.join("arenas/other/arena.conf"))
            .expect("link");
        t.next_second();
        assert!(!added(&mut t), "an arena.conf that links to itself");
        rm(&t, "arenas/other");
        t.next_second();
        assert!(added(&mut t), "read again");
    }

    // an arena.conf that can't be opened (unix: no permissions), unless
    // this runs as a user that reads it anyway
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        write(&t.dir, "arenas/other/arena.conf", duel);
        let conf = t.dir.join("arenas/other/arena.conf");
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        if std::fs::read(&conf).is_err() {
            t.next_second();
            assert!(!added(&mut t), "an arena.conf that can't be opened");
        }
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        rm(&t, "arenas/other");
        t.next_second();
        assert!(added(&mut t), "read again");
    }

    // an arena.conf too large to read
    let mut big = b"[General]\n".to_vec();
    big.resize((1 << 20) + 1, b';');
    write(&t.dir, "arenas/other/arena.conf", &big);
    t.next_second();
    assert!(!added(&mut t), "an arena.conf over 1 MiB");
    rm(&t, "arenas/other");
    t.next_second();
    assert!(added(&mut t), "read again");

    // an include named with a trailing slash is another path than the file
    // it names without one: looking at it first does not hide the file
    write(
        &t.dir,
        "arenas/other/arena.conf",
        b"#include x.conf/\n#include x.conf\n",
    );
    write(&t.dir, "arenas/other/x.conf", duel);
    t.next_second();
    assert!(!added(&mut t), "x.conf after x.conf/");
    rm(&t, "arenas/other");
    t.next_second();
    assert!(added(&mut t), "its own again");

    // an include that can't be read, then isn't there
    write(&t.dir, "arenas/other/arena.conf", b"#include inc.conf\n");
    mkdir(&t, "arenas/other/inc.conf");
    t.next_second();
    assert!(!added(&mut t), "an unreadable include");
    rm(&t, "arenas/other/inc.conf");
    t.next_second();
    assert!(added(&mut t), "a missing include is no error");

    // an include that appears later
    write(&t.dir, "arenas/other/inc.conf", duel);
    t.next_second();
    assert!(!added(&mut t), "an include made later");
    rm(&t, "arenas/other");
    t.next_second();
    assert!(added(&mut t), "its own once more");

    // a file made later that comes first on the search path
    write(&t.dir, "arenas/other/arena.conf", b"#include mid.conf\n");
    write(&t.dir, "conf/mid.conf", b"[General]\nScoreGroup = league\n");
    t.next_second();
    assert!(added(&mut t), "the shared include names another group");
    write(&t.dir, "arenas/other/mid.conf", duel);
    t.next_second();
    assert!(!added(&mut t), "the folder's own include comes first");
    rm(&t, "arenas/other");
    rm_file(&t, "conf/mid.conf");
    t.next_second();
    assert!(added(&mut t), "and once it goes");

    // the settings arenas with no folder of their own fall back to
    write(&t.dir, "conf/arena.conf", duel);
    t.next_second();
    assert!(!added(&mut t), "conf/arena.conf");
    rm_file(&t, "conf/arena.conf");
    t.next_second();
    assert!(added(&mut t), "without it");
    write(&t.dir, "arena.conf", duel);
    t.next_second();
    assert!(!added(&mut t), "./arena.conf");
    rm_file(&t, "arena.conf");
    t.next_second();
    assert!(added(&mut t), "without it");

    // the public arena's folder, and the default one
    write(&t.dir, "arenas/(public)/arena.conf", duel);
    t.next_second();
    assert!(!added(&mut t), "(public)");
    rm(&t, "arenas/(public)");
    t.next_second();
    assert!(added(&mut t), "without it");
    let default = std::fs::read(t.dir.join("arenas/(default)/arena.conf")).expect("read");
    let mut with_group = default.clone();
    with_group.extend_from_slice(duel);
    write(&t.dir, "arenas/(default)/arena.conf", &with_group);
    t.next_second();
    assert!(!added(&mut t), "(default)");
    write(&t.dir, "arenas/(default)/arena.conf", &default);
    t.next_second();
    assert!(added(&mut t), "as it was");
}

#[test]
fn an_owner_script_reads_no_locked_setting() {
    let mut t = T::new();
    // a module the arena names with its pack, which doesn't run (there is
    // no such module): its section is locked all the same
    let conf = t.dir.join("arenas/duel/arena.conf");
    let text = std::fs::read_to_string(&conf).expect("arena.conf");
    std::fs::write(
        &conf,
        text.replace("Modules =", "Modules = ghost:nopack") + "[Ghost]\nLevel = 3\n",
    )
    .expect("write");
    t.zone.cfg.reload_changed();
    t.set(
        "game",
        "on('player.enter', function(p) server.arena_message(tostring(config.get('Misc', 'Greeting')) \
         .. ' ' .. tostring(config.get('Misc', 'RoomPassword')) \
         .. ' ' .. tostring(config.get('Lua', 'Modules')) \
         .. ' ' .. tostring(config.get('General', 'Map')) \
         .. ' ' .. tostring(config.get('Ghost', 'Level'))) end)\n",
    );
    let alice = t.join("Alice");
    let heard = t.texts(alice);
    assert!(
        heard.iter().any(|l| l == "hello nil nil nil nil"),
        "{heard:?}"
    );
}

#[test]
fn a_write_that_failed_is_made_again() {
    let mut t = T::new();
    t.set(
        "game",
        "on('player.enter', function(p) store.set('last', p.name) end)\n",
    );
    t.join("Alice");
    t.next_second();
    assert_eq!(t.kept()["data"]["last"], "Alice");
    // a folder in the file's place: the next write fails
    let file = t.dir.join("arenas/duel/scripts.json");
    let good = std::fs::read(&file).expect("read");
    std::fs::remove_file(&file).expect("remove");
    std::fs::create_dir_all(file.join("in-the-way")).expect("dir");
    t.join("Bob");
    t.next_second();
    oss_server::lua::owner::settle();
    // put right, with the file as it was: the failure is seen at the next
    // second, and a second after that Bob is written again
    std::fs::remove_dir_all(&file).expect("remove dir");
    std::fs::write(&file, &good).expect("write");
    t.next_second();
    t.next_second();
    assert_eq!(t.kept()["data"]["last"], "Bob");
}

#[test]
fn a_folder_that_stays_unwritable_is_retried_less_and_less_often() {
    let mut t = T::new();
    t.set(
        "game",
        "on('player.enter', function(p) store.set('last', p.name) end)\n",
    );
    t.join("Alice");
    t.next_second();
    assert_eq!(t.kept()["data"]["last"], "Alice");
    let file = t.dir.join("arenas/duel/scripts.json");
    let good = std::fs::read(&file).expect("read");
    std::fs::remove_file(&file).expect("remove");
    std::fs::create_dir_all(file.join("in-the-way")).expect("dir");
    t.join("Bob");
    // tried at once, then a second later, then two, then four: eight
    // seconds on, the next try is three more seconds away
    for _ in 0..8 {
        t.next_second();
        oss_server::lua::owner::settle();
    }
    std::fs::remove_dir_all(&file).expect("remove dir");
    std::fs::write(&file, &good).expect("write");
    t.next_second();
    assert_eq!(t.kept()["data"]["last"], "Alice", "not tried yet");
    for _ in 0..3 {
        t.next_second();
    }
    assert_eq!(t.kept()["data"]["last"], "Bob", "tried again, and kept");
}

#[test]
fn an_op_fails_rather_than_read_past_a_failed_write() {
    let mut t = T::new();
    t.set(
        "game",
        "on('player.enter', function(p) store.set('last', p.name) end)\n",
    );
    t.join("Alice");
    t.next_second();
    assert_eq!(t.kept()["data"]["last"], "Alice");
    let file = t.dir.join("arenas/duel/scripts.json");
    let good = std::fs::read(&file).expect("read");
    std::fs::remove_file(&file).expect("remove");
    std::fs::create_dir_all(file.join("in-the-way")).expect("dir");
    t.join("Bob");
    // the second's write is waiting or has failed already: a write op now
    // fails either way, and never reads a file without Bob
    t.next_second();
    let r = t.write_op(
        "b_alice",
        "set_arena_script",
        json!({"name": "duel", "script": "other", "source": GREET}),
    );
    assert!(!r["error"].is_null(), "{r}");
    // an op that only reads answers from what the zone holds: Bob, with
    // nothing written
    let r = t.ok("b_alice", "list_arena_scripts", json!({"name": "duel"}));
    assert_eq!(r["arena"], "duel", "{r}");
    let r = t.ok("b_alice", "arena_script_log", json!({"name": "duel"}));
    assert!(r["lines"].is_array(), "{r}");
    assert!(file.is_dir(), "nothing was written");
    std::fs::remove_dir_all(&file).expect("remove dir");
    std::fs::write(&file, &good).expect("write");
    // put right, the next op writes Bob first and reads him
    t.ok(
        "b_alice",
        "set_arena_script",
        json!({"name": "duel", "script": "other", "source": GREET}),
    );
    assert_eq!(t.kept()["data"]["last"], "Bob");
}

#[test]
fn a_zone_module_s_command_replaces_an_owner_script_s() {
    let mut t = T::new();
    // a zone module of the arena that adds ?dance only when asked
    write(
        &t.dir,
        "lua/dancer/main.lua",
        b"on('chat.message', function(p, kind, text)\n\
          if text == 'take' then\n\
            local ok = pcall(command.add, 'dance', '', function(q) server.message(q.pid, 'module dance') end)\n\
            server.arena_message('took dance: ' .. tostring(ok))\n\
          end\n\
        end)\n",
    );
    let conf = t.dir.join("arenas/duel/arena.conf");
    let text = std::fs::read_to_string(&conf).expect("arena.conf");
    std::fs::write(&conf, text.replace("Modules =", "Modules = dancer")).expect("write");
    t.zone.cfg.reload_changed();
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    t.set(
        "game",
        "command.add('dance', '', function(p) server.message(p.pid, 'script dance') end)\n",
    );
    let alice = t.join("Alice");
    t.texts(alice);
    t.chat(alice, "?dance");
    let heard = t.texts(alice);
    assert!(heard.iter().any(|l| l == "script dance"), "{heard:?}");
    // the module adds the name the script holds: it may, and its command
    // is the one that runs
    t.chat(alice, "take");
    let heard = t.texts(alice);
    assert!(heard.iter().any(|l| l == "took dance: true"), "{heard:?}");
    t.chat(alice, "?dance");
    let heard = t.texts(alice);
    assert!(heard.iter().any(|l| l == "module dance"), "{heard:?}");
    assert!(!heard.iter().any(|l| l == "script dance"), "{heard:?}");
}

#[test]
fn an_op_right_after_the_scripts_wrote_keeps_what_they_wrote() {
    let mut t = T::new();
    t.set(
        "game",
        "on('player.enter', function(p) store.set('last', p.name) end)\n",
    );
    t.join("Alice");
    t.next_second();
    t.join("Bob");
    // before the zone's once-a-second write: the op writes the file whole
    t.set("other", GREET);
    t.next_second();
    assert_eq!(t.kept()["data"]["last"], "Bob");
}

#[test]
fn scripts_may_shrink_a_store_over_a_lowered_max() {
    let mut t = T::new();
    t.set(
        "game",
        "on('player.enter', function(p) store.set(p.name, string.rep('x', 20)) end)\n\
         on('player.leave', function(p) store.set(p.name, nil) end)\n",
    );
    let alice = t.join("Alice");
    t.join("Bob");
    t.next_second();
    assert_eq!(t.kept()["data"]["Bob"], "x".repeat(20));
    // lowered under what the store holds (about 50 bytes)
    let text = global_with(ON, 16);
    t.set_global(&text);
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    t.join("Carol");
    let log = t.log();
    assert!(
        log.iter()
            .any(|l| l.starts_with("game: ") && l.contains("limit")),
        "a set that grows it is refused: {log:?}"
    );
    // Alice leaving deletes her key, which a store over its max allows
    let before = t.log().len();
    core_mod::kick(&mut t.zone, alice);
    t.ticks(5);
    t.next_second();
    assert!(t.kept()["data"].get("Alice").is_none(), "{}", t.kept());
    assert_eq!(t.log().len(), before, "no error: {:?}", t.log());
}

#[test]
fn at_most_eight_scripts_run_in_an_arena() {
    let mut t = T::new();
    // a file edited by hand, with nine enabled: the ops refuse a ninth
    let names = ["game", "a", "b", "c", "d", "e", "f", "g", "h"];
    let scripts: Vec<Value> = names
        .iter()
        .map(|n| {
            json!({
                "script": n,
                "source": format!("on('player.enter', function(p) server.arena_message('{n}') end)\n"),
                "enabled": true,
                "failed": false,
            })
        })
        .collect();
    write(
        &t.dir,
        "arenas/duel/scripts.json",
        serde_json::to_vec(&json!({"scripts": scripts}))
            .expect("json")
            .as_slice(),
    );
    t.join("Alice");
    for n in &names[..8] {
        assert!(t.runs(n), "{n}");
    }
    assert!(!t.runs("h"), "the ninth, last by name, doesn't run");
}

#[test]
fn an_owner_script_s_load_is_held_to_a_call_s_time() {
    // every call is past the backstop; a module's load would have its own,
    // longer one
    let was = oss_server::lua::engine::hold_calls_to(Some(std::time::Duration::ZERO));
    struct Restore(Option<std::time::Duration>);
    impl Drop for Restore {
        fn drop(&mut self) {
            oss_server::lua::engine::hold_calls_to(self.0);
        }
    }
    let _restore = Restore(was);
    let mut t = T::new();
    t.join("Alice");
    t.set("game", "for i = 1, 1000 do end\n");
    assert_eq!(t.state("game"), "failed");
}

/// `p` says `text` and gets back the lines it was sent.
fn says(t: &mut T, p: PlayerId, text: &str) -> Vec<String> {
    t.texts(p);
    t.chat(p, text);
    t.texts(p)
}

#[test]
fn the_operator_switch_stops_every_owner_script_until_on() {
    let mut t = T::new();
    let alice = t.join("Alice");
    let op = t.join("Zone Op");
    t.set("game", GREET);
    assert!(t.runs("game"));

    let r = says(&mut t, op, "?ownerscripts off");
    assert!(
        r.iter().any(|l| l.contains("stopped in every arena")),
        "{r:?}"
    );
    assert!(!t.runs("game"), "stopped at once");
    assert_eq!(t.state("game"), "off", "zone-link says off");
    t.texts(alice);
    t.join("Bob");
    assert!(!t.texts(alice).iter().any(|l| l == "hi Bob"), "off");
    // a write is still taken, and kept, while they are stopped, and its
    // result and get_arena_script say off
    let ok = t.ok(
        "b_alice",
        "set_arena_script",
        json!({"name": "duel", "script": "tools", "source": GREET}),
    );
    assert_eq!(ok["script"]["state"], "off", "{ok}");
    let got = t.ok(
        "b_alice",
        "get_arena_script",
        json!({"name": "duel", "script": "game"}),
    );
    assert_eq!(got["script"]["state"], "off", "{got}");
    assert!(!t.runs("tools"));
    assert_eq!(t.kept()["scripts"][0]["enabled"], true, "kept as it was");
    let r = says(&mut t, op, "?ownerscripts off");
    assert!(r.iter().any(|l| l.contains("already stopped")), "{r:?}");
    // the next check keeps them stopped
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    assert!(!t.runs("game"));

    let r = says(&mut t, op, "?ownerscripts on");
    assert!(r.iter().any(|l| l.contains("may run again")), "{r:?}");
    assert!(t.runs("game") && t.runs("tools"));
    assert_eq!(t.state("game"), "running");
    t.texts(alice);
    t.join("Carol");
    assert!(t.texts(alice).iter().any(|l| l == "hi Carol"), "on again");
}

#[test]
fn the_operator_switch_for_one_arena_stops_only_that_arena() {
    let mut t = T::new();
    let op = t.join("Zone Op");
    t.set("game", GREET);
    // another arena's switch leaves duel's scripts alone
    let r = says(&mut t, op, "?ownerscripts off meadow");
    assert!(r.iter().any(|l| l.contains("stopped in meadow")), "{r:?}");
    assert!(t.runs("game"));

    let r = says(&mut t, op, "?ownerscripts off DUEL");
    assert!(r.iter().any(|l| l.contains("stopped in duel")), "{r:?}");
    assert!(!t.runs("game"));
    assert_eq!(t.state("game"), "off");
    // the zone's switch does not lift an arena's
    says(&mut t, op, "?ownerscripts off");
    let r = says(&mut t, op, "?ownerscripts on");
    assert!(r.iter().any(|l| l.contains("duel, meadow")), "{r:?}");
    assert!(!t.runs("game"), "still stopped one by one");

    let r = says(&mut t, op, "?ownerscripts on duel");
    assert!(
        r.iter().any(|l| l.contains("may run again in duel")),
        "{r:?}"
    );
    assert!(t.runs("game"));
    let r = says(&mut t, op, "?ownerscripts on duel");
    assert!(r.iter().any(|l| l.contains("had not stopped")), "{r:?}");

    for bad in [
        "?ownerscripts off a/b",
        "?ownerscripts maybe",
        "?ownerscripts off duel now",
    ] {
        let r = says(&mut t, op, bad);
        assert!(
            r.iter()
                .any(|l| l.contains("not an arena name") || l.starts_with("Use ?ownerscripts")),
            "{bad}: {r:?}"
        );
    }
    assert!(t.runs("game"));
}

#[test]
fn the_operator_switch_never_starts_what_else_keeps_off() {
    let mut t = T::new();
    let op = t.join("Zone Op");
    t.set("game", GREET);
    // off in the configuration: on from the command starts nothing
    t.set_owner_scripts(OFF);
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    assert!(!t.runs("game"));
    let r = says(&mut t, op, "?ownerscripts on");
    assert!(r.iter().any(|l| l.contains("had not stopped")), "{r:?}");
    says(&mut t, op, "?ownerscripts off duel");
    says(&mut t, op, "?ownerscripts on duel");
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    assert!(!t.runs("game"), "the configuration keeps them off");
    assert_eq!(t.state("game"), "off");
    t.set_owner_scripts(ON);
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    assert!(t.runs("game"));

    // a suspended arena
    let r = t.answer(
        "b_op",
        "suspend_arena",
        json!({"name": "duel", "reason": "a rude map"}),
    );
    assert!(r["error"].is_null(), "{r}");
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    says(&mut t, op, "?ownerscripts off");
    says(&mut t, op, "?ownerscripts on");
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    assert!(!t.runs("game"), "the record keeps them stopped");
    assert_eq!(t.state("game"), "stopped");

    // a disabled script
    let r = t.answer("b_op", "revive_arena", json!({"name": "duel"}));
    assert!(r["error"].is_null(), "{r}");
    t.enable("game", false);
    says(&mut t, op, "?ownerscripts off duel");
    says(&mut t, op, "?ownerscripts on duel");
    assert!(!t.runs("game"), "still disabled");
    assert_eq!(t.state("game"), "disabled");
}

#[test]
fn only_staff_may_use_the_operator_switch() {
    let mut t = T::new();
    let alice = t.join("Alice");
    t.set("game", GREET);
    says(&mut t, alice, "?ownerscripts off");
    says(&mut t, alice, "?ownerscripts off duel");
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    assert!(t.runs("game"), "Alice owns the arena and is not staff");
    assert_eq!(t.state("game"), "running");
}

/// A group given for one arena covers only that arena: its staff stop and
/// restart the scripts of the arena they are in, and nothing zone-wide.
#[test]
fn an_arenas_own_staff_switch_only_their_arena() {
    let mut t = T::new();
    let op = t.join("Zone Op");
    let m = t.join("Duel Mod");
    t.set("game", GREET);
    let refused = |r: &[String]| {
        r.iter()
            .any(|l| l.starts_with("That needs ?ownerscripts in your zone-wide group"))
    };

    // their own arena: off and on
    let r = says(&mut t, m, "?ownerscripts off duel");
    assert!(r.iter().any(|l| l.contains("stopped in duel")), "{r:?}");
    assert!(!t.runs("game"));
    let r = says(&mut t, m, "?ownerscripts on duel");
    assert!(
        r.iter().any(|l| l.contains("may run again in duel")),
        "{r:?}"
    );
    assert!(t.runs("game"));

    // the zone-wide forms, another arena and the listing
    for c in [
        "?ownerscripts off",
        "?ownerscripts on",
        "?ownerscripts off meadow",
        "?ownerscripts on meadow",
        "?ownerscripts",
    ] {
        let r = says(&mut t, m, c);
        assert!(refused(&r), "{c}: {r:?}");
        assert!(!r.iter().any(|l| l.contains("duel game")), "{c}: {r:?}");
    }
    assert!(t.runs("game"), "nothing changed");
    let r = says(&mut t, op, "?ownerscripts");
    assert!(
        r.iter().any(|l| l == "?ownerscripts has stopped none."),
        "{r:?}"
    );

    // a zone-wide stop: they can't lift it, not even for their arena
    says(&mut t, op, "?ownerscripts off meadow");
    says(&mut t, op, "?ownerscripts off");
    let r = says(&mut t, m, "?ownerscripts on");
    assert!(refused(&r), "{r:?}");
    let r = says(&mut t, m, "?ownerscripts on meadow");
    assert!(refused(&r), "{r:?}");
    let r = says(&mut t, m, "?ownerscripts on duel");
    assert!(
        r.iter()
            .any(|l| l.ends_with("the zone-wide stop still holds.")),
        "{r:?}"
    );
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    assert!(!t.runs("game"), "the zone-wide stop holds");
    assert_eq!(t.state("game"), "off");
    // their own stop of duel, lifted under the zone-wide stop
    says(&mut t, m, "?ownerscripts off duel");
    let r = says(&mut t, m, "?ownerscripts on duel");
    assert!(
        r.iter().any(|l| l
            == "?ownerscripts no longer stops duel on its own, but the zone-wide stop still holds."),
        "{r:?}"
    );
    assert!(!t.runs("game"));
    let r = says(&mut t, op, "?ownerscripts");
    assert!(
        r.iter()
            .any(|l| l == "?ownerscripts has stopped them in every arena."),
        "{r:?}"
    );
    // duel has no stop of its own; meadow's is the zone staff's
    let r = says(&mut t, op, "?ownerscripts on");
    assert!(
        r.iter()
            .any(|l| l.ends_with("Still stopped one by one: meadow.")),
        "{r:?}"
    );
    assert!(t.runs("game"));

    // sent privately, the same rules hold
    t.texts(m);
    t.chat_private(m, m, "?ownerscripts");
    let r = t.texts(m);
    assert!(refused(&r), "{r:?}");

    // a stop zone-wide staff put on duel is theirs to lift
    says(&mut t, op, "?ownerscripts off duel");
    let r = says(&mut t, m, "?ownerscripts on duel");
    assert!(
        r.iter().any(|l| l.contains("only they may restart them")),
        "{r:?}"
    );
    t.ticks(oss_server::lua::host::OWNER_CHECK);
    assert!(!t.runs("game"));
    // even one the arena's staff began, once zone-wide staff repeat it
    says(&mut t, op, "?ownerscripts on duel");
    assert!(t.runs("game"));
    says(&mut t, m, "?ownerscripts off duel");
    let r = says(&mut t, op, "?ownerscripts off duel");
    assert!(
        r.iter()
            .any(|l| l.ends_with("now only zone-wide staff may restart them.")),
        "{r:?}"
    );
    let r = says(&mut t, m, "?ownerscripts on duel");
    assert!(
        r.iter().any(|l| l.contains("only they may restart them")),
        "{r:?}"
    );
    // and zone-wide staff lift one the arena's staff set
    says(&mut t, op, "?ownerscripts on duel");
    says(&mut t, m, "?ownerscripts off duel");
    let r = says(&mut t, op, "?ownerscripts on duel");
    assert!(
        r.iter().any(|l| l.contains("may run again in duel")),
        "{r:?}"
    );
    assert!(t.runs("game"));
}

/// The capability is the one for how the command was sent: a zone-wide
/// group holding only `privcmd_ownerscripts` lists them when sent privately,
/// and is refused the listing and the switch when sent in public.
#[test]
fn the_switch_checks_the_capability_for_how_it_was_sent() {
    let mut t = T::new();
    let p = t.join("Priv Op");
    t.set("game", GREET);
    t.texts(p);
    t.chat(p, "?ownerscripts");
    let r = t.texts(p);
    assert!(!r.iter().any(|l| l.contains("game")), "{r:?}");
    t.chat(p, "?ownerscripts off");
    t.texts(p);
    assert!(t.runs("game"), "a public send is refused");
    t.chat_private(p, p, "?ownerscripts");
    let r = t.texts(p);
    assert!(r.iter().any(|l| l == "duel game: running"), "{r:?}");
}

#[test]
fn ownerscripts_and_luastatus_list_owner_scripts_with_their_state() {
    let mut t = T::new();
    let op = t.join("Zone Op");
    let r = says(&mut t, op, "?ownerscripts");
    assert_eq!(
        r,
        [
            "Owner scripts are on in the configuration.",
            "?ownerscripts has stopped none.",
            "No running arena has owner scripts.",
        ],
        "{r:?}"
    );
    t.set("game", GREET);
    t.set("tools", "error('broken')\n");
    t.set("quiet", GREET);
    t.enable("quiet", false);
    let r = says(&mut t, op, "?ownerscripts");
    assert!(r.contains(&"duel game: running".to_owned()), "{r:?}");
    assert!(r.contains(&"duel quiet: disabled".to_owned()), "{r:?}");
    let at = r.iter().position(|l| l == "duel tools: failed");
    let reason = at.and_then(|i| r.get(i + 1));
    assert!(
        reason.is_some_and(|l| l.starts_with("  last error: ") && l.contains("broken")),
        "a failed script says why: {r:?}"
    );
    let r = says(&mut t, op, "?luastatus");
    assert!(
        r.contains(&"owner script game: running".to_owned()),
        "{r:?}"
    );
    assert!(
        r.contains(&"owner script quiet: disabled".to_owned()),
        "{r:?}"
    );
    assert!(
        !r.iter().any(|l| l.starts_with("@game")),
        "listed once: {r:?}"
    );

    says(&mut t, op, "?ownerscripts off duel");
    let r = says(&mut t, op, "?ownerscripts");
    assert!(
        r.contains(&"?ownerscripts has stopped them in: duel.".to_owned()),
        "{r:?}"
    );
    assert!(r.contains(&"duel game: off".to_owned()), "{r:?}");
    says(&mut t, op, "?ownerscripts off");
    let r = says(&mut t, op, "?ownerscripts");
    assert!(
        r.contains(&"?ownerscripts has stopped them in every arena.".to_owned()),
        "{r:?}"
    );
    let r = says(&mut t, op, "?luastatus");
    assert!(r.contains(&"owner script game: off".to_owned()), "{r:?}");
}
