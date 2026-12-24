//! Zone arenas in a real zone (zone-link 0.25.0): staff (`zonelink_arenas`
//! in the global group) use the owner writes and `arena_content` on an
//! arena that exists and has no record, public arena `0` and an arena from
//! the zone's own configuration. The writes land in the configuration the
//! arena loads and append no event; anyone else is `forbidden`; an arena
//! that neither exists nor has a record is `not_found`; owners are as
//! before.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown;
use oss_server::modules::core as core_mod;
use oss_server::modules::zonelink::arenas::Event;
use oss_server::modules::zonelink::writes::Begun;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

const GLOBAL: &str = "[Directory]\nName = Invented Zone\n[Arenas]\nOwnerWrites = settings, map, files, pack\nOwnerSettings = Misc:GreetMessage text 40, Ship1:InitialSpeed int 0 5000\nOwnerControls = privacy, restart, messages\nSources = https://files.example\n";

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

impl T {
    /// A zone with the arena `base` from its own configuration, nobody's,
    /// and `duel`, Alice's; `public` gives the public arenas a folder of
    /// their own, as `arenas/(public)/arena.conf`.
    fn new(public: Option<&str>) -> T {
        T::with_global(public, GLOBAL)
    }

    /// [`T::new`] with `global` as `conf/global.conf`.
    fn with_global(public: Option<&str>, global: &str) -> T {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("zone-arenas-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = |p: &str, data: &[u8]| write(&dir, p, data);
        w("conf/global.conf", global.as_bytes());
        w(
            "conf/groupdef.conf",
            b"[default]\ncmd_go\n[arenaowner]\ncmd_go\n[sysop]\ncmd_go\nzonelink_arenas\n[helper]\ncmd_go\nzonelink_zone\nzonelink_features\n",
        );
        w(
            "conf/staff.conf",
            b"[(global)]\nzone op = sysop\nzone mod = sysop\nzone help = helper\n",
        );
        w(
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        );
        w(
            "arenas/(default)/arena.conf",
            b"[Misc]\nGreetMessage = Default hello.\n[Lua]\nModules =\n",
        );
        if let Some(text) = public {
            w("arenas/(public)/arena.conf", text.as_bytes());
        } else {
            w("arenas/(public)/README.public", b"public arenas\n");
        }
        w(
            "arenas/base/arena.conf",
            b"[Misc]\nGreetMessage = Base hello.\n[Lua]\nModules =\n",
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
            ("b_mod", "Zone Mod"),
            ("b_help", "Zone Help"),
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
        // Alice's own arena, duel, active at once (the zone's mode is auto)
        let (res, _) = t.arena_op(
            "b_alice",
            "request_arena",
            json!({"name": "duel", "pitch": "a place to duel"}),
        );
        assert!(res["error"].is_null(), "{res}");
        t
    }

    fn arena_op(&mut self, binding: &str, op: &str, args: Value) -> (Value, Vec<Event>) {
        let args: Map<String, Value> = serde_json::from_value(args).expect("args");
        let scopes = ["read".to_owned(), "arenas".to_owned()];
        let (res, events) = arenaown::answer(
            &mut self.zone,
            &self.bindings,
            &scopes,
            0,
            "a",
            op,
            binding,
            &args,
        );
        (serde_json::to_value(res).expect("res"), events)
    }

    /// An owner write or `arena_content` as the link runs it (none of
    /// these fetch): the `res` and its events.
    fn write(&mut self, binding: &str, op: &str, args: Value) -> (Value, Vec<Event>) {
        self.n += 1;
        let args: Map<String, Value> = serde_json::from_value(args).expect("args");
        let scopes = ["read".to_owned(), "arenas".to_owned()];
        let id = format!("w{}", self.n);
        let (begun, _dir) = arenaown::begin_write(
            &mut self.zone,
            &self.bindings,
            &scopes,
            0,
            &id,
            op,
            binding,
            &args,
        );
        let plan = match begun {
            Begun::Done(res) => return (serde_json::to_value(res).expect("res"), Vec::new()),
            Begun::Go(plan) => plan,
        };
        assert!(plan.fetch.is_none(), "these tests fetch nothing");
        let (res, events) =
            arenaown::finish_write(&mut self.zone, &self.bindings, &plan, Ok(None), None);
        arenaown::publish(&mut self.zone, &events);
        (serde_json::to_value(res).expect("res"), events)
    }

    fn greet(&mut self, binding: &str, arena: &str, value: &str) -> (Value, Vec<Event>) {
        self.write(
            binding,
            "set_arena_settings",
            json!({"name": arena, "changes": [{"section": "misc", "key": "greetmessage", "value": value}]}),
        )
    }

    fn log_len(&self) -> usize {
        arenaown::book(&self.zone).expect("book").log.len()
    }

    /// `Misc:GreetMessage` as the zone opens the configuration of the
    /// arena of base name `base` now.
    fn greeting(&mut self, base: &str) -> Option<String> {
        let cfg = self.zone.cfg.open_arena(base).expect("cfg");
        cfg.get("Misc", "GreetMessage").map(str::to_owned)
    }

    /// `Misc:GreetMessage` in the configuration of the running arena `name`.
    fn running_greeting(&self, name: &str) -> Option<String> {
        let a = self
            .zone
            .arenas
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(name))
            .expect("running");
        a.cfg.get("Misc", "GreetMessage").map(str::to_owned)
    }

    fn file(&self, p: &str) -> Option<Vec<u8>> {
        std::fs::read(self.dir.join(p)).ok()
    }

    fn tick(&mut self) {
        self.t += 1;
        self.zone.set_now(Ticks(self.t));
        oss_server::timers::run_due(&mut self.zone);
        self.lo.collect(&mut self.zone);
    }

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
        p
    }
}

fn ok(res: &Value) -> &Value {
    assert!(res["error"].is_null(), "{res}");
    &res["ok"]
}

fn code(res: &Value) -> &str {
    res["error"]["code"].as_str().unwrap_or("(none)")
}

#[test]
fn staff_write_public_arena_0_into_its_own_folder() {
    let mut t = T::new(Some(
        "[Misc]\nGreetMessage = Public hello.\n[Lua]\nModules =\n",
    ));
    t.join("Carol", "0");
    assert_eq!(t.running_greeting("0").as_deref(), Some("Public hello."));
    let global = t.file("conf/global.conf").expect("global");
    let before = t.log_len();
    let (res, events) = t.greet("b_op", "0", "Be kind.");
    assert_eq!(
        ok(&res)["settings"],
        json!([{"section": "Misc", "key": "GreetMessage", "value": "Be kind."}])
    );
    assert!(events.is_empty(), "a zone arena has no record: no event");
    assert_eq!(t.log_len(), before, "nothing appended to the arena log");
    // where the zone loads public arenas from, running ones included
    assert_eq!(t.greeting("(public)").as_deref(), Some("Be kind."));
    assert_eq!(t.running_greeting("0").as_deref(), Some("Be kind."));
    let conf =
        String::from_utf8(t.file("arenas/(public)/arena.conf").expect("conf")).expect("utf8");
    assert_eq!(conf.matches("#include owner.conf").count(), 1, "{conf}");
    // nowhere else
    assert_eq!(t.greeting("(default)").as_deref(), Some("Default hello."));
    assert_eq!(t.file("conf/global.conf"), Some(global));
    // arena_content shows it
    let (res, _) = t.write("b_op", "arena_content", json!({"name": "0"}));
    assert_eq!(ok(&res)["arena"], "0");
    assert_eq!(ok(&res)["settings"][0]["value"], "Be kind.");
}

#[test]
fn staff_write_public_arena_0_without_a_folder_of_its_own() {
    // public arenas load the default arena's configuration until then
    let mut t = T::new(None);
    let (res, events) = t.greet("b_op", "0", "Be kind.");
    ok(&res);
    assert!(events.is_empty());
    assert!(
        t.file("arenas/(public)/arena.conf").is_some(),
        "the public arenas' own folder gets a configuration"
    );
    // a public arena made now reads it; the default arena's is unchanged
    t.join("Carol", "0");
    assert_eq!(t.running_greeting("0").as_deref(), Some("Be kind."));
    assert_eq!(t.greeting("(default)").as_deref(), Some("Default hello."));
}

#[test]
fn staff_write_a_configured_arena_with_no_record() {
    let mut t = T::new(None);
    assert_eq!(t.greeting("base").as_deref(), Some("Base hello."));
    let before = t.log_len();
    let (res, events) = t.greet("b_op", "base", "Welcome to base.");
    ok(&res);
    assert!(events.is_empty());
    assert_eq!(t.log_len(), before);
    assert_eq!(t.greeting("base").as_deref(), Some("Welcome to base."));
    assert!(t.file("arenas/base/owner.conf").is_some());
    // arena_content answers with the arena's own values
    let (res, _) = t.write("b_op", "arena_content", json!({"name": "base"}));
    assert_eq!(ok(&res)["settings"][0]["value"], "Welcome to base.");
    // still nobody's: the write made no record
    assert!(
        !arenaown::book(&t.zone)
            .expect("book")
            .records
            .contains_key("base")
    );
}

#[test]
fn others_are_forbidden_and_unknown_arenas_not_found() {
    let mut t = T::new(Some("[Lua]\nModules =\n"));
    t.join("Carol", "0");
    // Alice owns duel, but neither 0 nor base
    for arena in ["0", "base"] {
        let (res, events) = t.greet("b_alice", arena, "Mine now.");
        assert_eq!(code(&res), "forbidden", "{arena}: {res}");
        assert!(events.is_empty());
        let (res, _) = t.write("b_bob", "arena_content", json!({"name": arena}));
        assert_eq!(code(&res), "forbidden", "{arena}: {res}");
        // zonelink_zone and zonelink_features are not zonelink_arenas
        let (res, _) = t.greet("b_help", arena, "Hi.");
        assert_eq!(code(&res), "forbidden", "{arena}: {res}");
    }
    assert_eq!(t.greeting("base").as_deref(), Some("Base hello."));
    assert!(t.file("arenas/base/owner.conf").is_none());
    // an arena that neither exists nor has a record: not_found, first
    for b in ["b_op", "b_alice"] {
        let (res, _) = t.greet(b, "nowhere", "Hi.");
        assert_eq!(code(&res), "not_found", "{b}: {res}");
    }
}

#[test]
fn owners_and_staff_on_an_owned_arena_are_as_before() {
    let mut t = T::new(None);
    let before = t.log_len();
    let (res, events) = t.greet("b_alice", "duel", "My duel.");
    ok(&res);
    assert_eq!(events.len(), 1, "an owned arena's write appends its event");
    assert_eq!(t.log_len(), before + 1);
    assert_eq!(t.greeting("duel").as_deref(), Some("My duel."));
    let (res, events) = t.greet("b_op", "duel", "Staff were here.");
    ok(&res);
    assert_eq!(events.len(), 1);
    // Bob is nobody here
    let (res, _) = t.greet("b_bob", "duel", "Mine.");
    assert_eq!(code(&res), "forbidden");
}

#[test]
fn owner_writes_still_bind_staff_on_a_zone_arena() {
    let mut t = T::new(Some("[Lua]\nModules =\n"));
    // not an owner setting
    let (res, _) = t.write(
        "b_op",
        "set_arena_settings",
        json!({"name": "base", "changes": [{"section": "Team", "key": "MaxPerTeam", "value": "3"}]}),
    );
    assert_eq!(code(&res), "forbidden");
    // a value that doesn't fit
    let (res, _) = t.write(
        "b_op",
        "set_arena_settings",
        json!({"name": "base", "changes": [{"section": "Ship1", "key": "InitialSpeed", "value": "9999"}]}),
    );
    assert_eq!(code(&res), "bad_value");
    assert!(t.file("arenas/base/owner.conf").is_none());
}

#[test]
fn a_public_arena_opened_before_the_first_staff_write_reads_it() {
    // the public arenas' folder has no arena.conf: arena 0 runs on the
    // default arena's configuration, and the zone has looked it up
    let mut t = T::new(None);
    t.join("Carol", "0");
    assert_eq!(t.running_greeting("0").as_deref(), Some("Default hello."));
    let (res, _) = t.greet("b_op", "0", "Be kind.");
    ok(&res);
    // the running arena reads the public arenas' own configuration now,
    // and so does a lookup made later
    assert_eq!(t.running_greeting("0").as_deref(), Some("Be kind."));
    assert_eq!(t.greeting("(public)").as_deref(), Some("Be kind."));
    // the default arena's is unchanged, for the arenas that use it
    assert_eq!(t.greeting("(default)").as_deref(), Some("Default hello."));
    // a second write goes to the same place
    let (res, _) = t.greet("b_op", "0", "Be kinder.");
    ok(&res);
    assert_eq!(t.running_greeting("0").as_deref(), Some("Be kinder."));
}

#[test]
fn ops_on_a_zone_arena_are_audited_done_or_refused() {
    let mut t = T::new(Some("[Lua]\nModules =\n"));
    t.join("Carol", "0");
    let (res, _) = t.greet("b_op", "0", "Be kind.");
    ok(&res);
    let (res, _) = t.greet("b_alice", "0", "Mine now.");
    assert_eq!(code(&res), "forbidden");
    // not audited: an owned arena (it has its public log), and an arena
    // that neither exists nor has a record (refused before the check)
    ok(&t.greet("b_alice", "duel", "My duel.").0);
    assert_eq!(code(&t.greet("b_op", "nowhere", "Hi.").0), "not_found");
    let log = arenaown::read_zone_audit(&t.zone);
    let lines: Vec<(&str, Option<&str>, &str, &str, &str)> = log
        .iter()
        .map(|l| {
            (
                l.binding.as_str(),
                l.player.as_deref(),
                l.op.as_str(),
                l.arena.as_str(),
                l.result.as_str(),
            )
        })
        .collect();
    assert_eq!(
        lines,
        [
            ("b_op", Some("Zone Op"), "set_arena_settings", "0", "done"),
            (
                "b_alice",
                Some("Alice"),
                "set_arena_settings",
                "0",
                "forbidden"
            ),
        ]
    );
    assert!(log.iter().all(|l| l.time > 0));
    assert!(t.file(arenaown::ZONE_ARENA_LOG).is_some());
}

/// No dry run goes in the zone-arena audit log, answered or refused
/// (`forbidden` included); the write after them still does.
#[test]
fn a_set_arena_settings_dry_run_on_a_zone_arena_is_not_audited() {
    let mut t = T::new(Some("[Lua]\nModules =\n"));
    t.join("Carol", "0");
    let dry = |value: &str| {
        json!({
            "name": "0",
            "dry_run": true,
            "changes": [{"section": "misc", "key": "greetmessage", "value": value}],
        })
    };
    let (res, _) = t.write("b_op", "set_arena_settings", dry("Be kind."));
    assert_eq!(ok(&res)["dry_run"], true, "{res}");
    let (res, _) = t.write("b_alice", "set_arena_settings", dry("Mine now."));
    assert_eq!(code(&res), "forbidden", "{res}");
    assert!(arenaown::read_zone_audit(&t.zone).is_empty());

    ok(&t.greet("b_op", "0", "Be kind.").0);
    let ops: Vec<(String, String)> = arenaown::read_zone_audit(&t.zone)
        .into_iter()
        .map(|l| (l.op, l.result))
        .collect();
    assert_eq!(ops, [("set_arena_settings".to_owned(), "done".to_owned())]);
}

/// zone-link 0.41.0, `zone-arenas-audit.json`: each case's request on a
/// live zone with the case's owner policy, its `res` as the case's, and
/// the zone's audit log afterwards as its `after.zone_audit` (the model
/// runner in `zonelink_vectors.rs` checks the rest of `after`).
#[test]
fn the_zone_arena_audit_vectors_on_a_live_zone() {
    let text = include_str!("vectors/extensions/zone-link/zone-arenas-audit.json");
    let v: Value = serde_json::from_str(text).expect("json");
    assert_eq!(v["spec_version"], "0.41.0");
    let cases = v["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 4);
    for c in cases {
        let id = c["id"].as_str().expect("id");
        let i = &c["input"];
        assert_eq!(i["zone_audit"], true, "{id}");
        let policy = &i["policy"];
        let global = format!(
            "[Directory]\nName = Invented Zone\n[Arenas]\nOwnerWrites = {}\nOwnerSettings = {}\n",
            policy["owner_writes"].as_str().expect("owner_writes"),
            policy["owner_settings"].as_str().expect("owner_settings"),
        );
        let mut t = T::with_global(Some("[Lua]\nModules =\n"), &global);
        t.join("Carol", "0");
        let r = &i["request"];
        let binding = r["binding"].as_str().expect("binding");
        assert_eq!(
            t.bindings.get(binding).map(|n| n.to_ascii_lowercase()),
            i["bindings"][binding].as_str().map(str::to_ascii_lowercase),
            "{id}: the binding's player"
        );
        let (mut res, events) = t.write(binding, r["op"].as_str().expect("op"), r["args"].clone());
        assert!(events.is_empty(), "{id}");
        let want = &c["expect"]["ok"];
        let mut want_res = want["frames"][0].clone();
        want_res["id"] = Value::Null;
        res["id"] = Value::Null;
        // the vectors leave messages blank
        if let Some(e) = res.get_mut("error").and_then(Value::as_object_mut) {
            e.insert("message".to_owned(), json!(""));
        }
        assert_eq!(res, want_res, "{id}: res");
        let got: Vec<Value> = arenaown::read_zone_audit(&t.zone)
            .into_iter()
            .map(|l| {
                assert!(l.time > 0, "{id}");
                json!({
                    "binding": l.binding,
                    "name": l.player.map(|p| p.to_ascii_lowercase()),
                    "op": l.op,
                    "arena": l.arena,
                    "result": l.result,
                })
            })
            .collect();
        assert_eq!(
            Value::Array(got),
            want["after"]["zone_audit"],
            "{id}: zone_audit"
        );
    }
}

#[test]
fn a_refused_write_on_public_arena_0_leaves_no_configuration_behind() {
    // the public arenas' folder has no arena.conf of its own
    let mut t = T::new(None);
    // refused before it begins
    let (res, _) = t.greet("b_alice", "0", "Mine now.");
    assert_eq!(code(&res), "forbidden");
    // begun, then refused when it ends: its fetch failed
    let args: Map<String, Value> = serde_json::from_value(json!({
        "name": "0", "file": "zero.lvl", "url": "https://files.example/zero.lvl",
        "sha256": "00".repeat(32), "size": 100
    }))
    .expect("args");
    let scopes = ["read".to_owned(), "arenas".to_owned()];
    let (begun, dir) = arenaown::begin_write(
        &mut t.zone,
        &t.bindings,
        &scopes,
        0,
        "m1",
        "set_arena_map",
        "b_op",
        &args,
    );
    let Begun::Go(plan) = begun else {
        panic!("the map write begins");
    };
    assert!(plan.fetch.is_some());
    assert!(dir.is_some(), "a fetching write has a folder to stage in");
    let failed = Err(oss_server::modules::zonelink::proto::ErrorObj::new(
        "fetch_failed",
        "404",
    ));
    let (res, events) = arenaown::finish_write(&mut t.zone, &t.bindings, &plan, failed, None);
    let res = serde_json::to_value(res).expect("res");
    assert_eq!(code(&res), "fetch_failed");
    assert!(events.is_empty());
    assert!(
        t.file("arenas/(public)/arena.conf").is_none(),
        "a refused write makes no configuration for the public arenas"
    );
    // public arenas still load the default arena's configuration
    t.join("Carol", "0");
    assert_eq!(t.running_greeting("0").as_deref(), Some("Default hello."));
    // and a write that is done still makes it
    ok(&t.greet("b_op", "0", "Be kind.").0);
    assert!(t.file("arenas/(public)/arena.conf").is_some());
    assert_eq!(t.running_greeting("0").as_deref(), Some("Be kind."));
}

#[test]
fn staff_hide_public_arena_0_and_the_zone_hides_it() {
    let mut t = T::new(Some("[Lua]\nModules =\n"));
    let carol = t.join("Carol", "0");
    // Alice may not; staff may, and no event is appended
    let (res, _) = t.arena_op(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "0", "privacy": "hidden"}),
    );
    assert_eq!(code(&res), "forbidden", "{res}");
    let before = t.log_len();
    let (res, events) = t.arena_op(
        "b_op",
        "set_arena_privacy",
        json!({"name": "0", "privacy": "hidden"}),
    );
    assert_eq!(ok(&res)["arena"], "0");
    assert_eq!(ok(&res)["privacy"], "hidden");
    assert!(events.is_empty(), "a zone arena has no record: no event");
    assert_eq!(t.log_len(), before);
    // arena_controls reads it back
    let (res, _) = t.arena_op("b_op", "arena_controls", json!({"name": "0"}));
    assert_eq!(ok(&res)["privacy"], "hidden");
    // the zone's arena list and the link's list_arenas leave it out for
    // players
    assert!(!arenaown::controls::listed(&mut t.zone, carol, "(public)"));
    assert!(!arenaown::controls::listed_by_name(&t.zone, "carol", "0"));
    // each control op is in the audit log
    let results: Vec<(String, String)> = arenaown::read_zone_audit(&t.zone)
        .into_iter()
        .map(|l| (l.op, l.result))
        .collect();
    assert_eq!(
        results,
        [
            ("set_arena_privacy".to_owned(), "forbidden".to_owned()),
            ("set_arena_privacy".to_owned(), "done".to_owned()),
            ("arena_controls".to_owned(), "done".to_owned()),
        ]
    );
}
