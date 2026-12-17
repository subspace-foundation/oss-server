//! Arena limits in a real zone (module `arenaown`, zone-link 0.21.0): staff
//! are not bound by `PerPlayer` or `PerDay`, `create_arena` makes an arena
//! for another player, a player's own limit replaces `PerPlayer` and
//! lowering it takes no arena away, and the limits survive a restart.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown::{self, ArenaOwn};
use oss_server::modules::zonelink::arenas::Event;
use oss_server::runtime::ServerBuilder;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A zone on disk with `arenas` (extra `[Arenas]` lines) and the module.
struct T {
    zone: Zone,
    dir: PathBuf,
    bindings: BTreeMap<String, String>,
    n: u32,
    /// Leave the folder when dropped (a restart).
    keep: bool,
}

impl Drop for T {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn write(dir: &std::path::Path, p: &str, data: &[u8]) {
    let p = dir.join(p);
    std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    std::fs::write(p, data).expect("write");
}

fn zone_dir(arenas: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("arenaown-limits-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let w = |p: &str, data: &[u8]| write(&dir, p, data);
    w(
        "conf/global.conf",
        format!("[Directory]\nName = Invented Zone\n[Arenas]\n{arenas}\n").as_bytes(),
    );
    w(
        "conf/groupdef.conf",
        b"[default]\ncmd_go\n[arenaowner]\ncmd_go\n[sysop]\ncmd_go\nzonelink_arenas\n",
    );
    w("conf/staff.conf", b"[(global)]\nzone op = sysop\n");
    w(
        "conf/passwd.conf",
        b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
    );
    w("arenas/(default)/arena.conf", b"[Lua]\nModules =\n");
    w(
        "arena-templates/default/arena.conf",
        b"; the default template\n[Lua]\nModules =\n",
    );
    dir
}

impl T {
    fn new(arenas: &str) -> T {
        Self::open(zone_dir(arenas))
    }

    fn open(dir: PathBuf) -> T {
        let modules: Vec<&str> = DEFAULT_MODULES
            .iter()
            .copied()
            .chain(["arenaown"])
            .collect();
        let zone = ServerBuilder::new(&dir)
            .modules(modules)
            .build_zone()
            .expect("zone");
        let bindings = [("b_op", "Zone Op"), ("b_alice", "Alice"), ("b_bob", "Bob")]
            .into_iter()
            .map(|(b, n)| (b.to_owned(), n.to_owned()))
            .collect();
        T {
            zone,
            dir,
            bindings,
            n: 0,
            keep: false,
        }
    }

    /// An arena op from a binding: the `res` as JSON, and its events.
    fn op(&mut self, binding: &str, op: &str, args: Value) -> (Value, Vec<Event>) {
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
        (serde_json::to_value(res).expect("res"), events)
    }

    fn ok(&mut self, binding: &str, op: &str, args: Value) -> Value {
        let (res, _) = self.op(binding, op, args);
        assert!(res["error"].is_null(), "{op}: {res}");
        res["ok"].clone()
    }

    /// The error code and `limit` of an op that must fail.
    fn err(&mut self, binding: &str, op: &str, args: Value) -> (String, Option<String>) {
        let (res, events) = self.op(binding, op, args);
        assert!(events.is_empty(), "a refusal appends nothing");
        let e = &res["error"];
        assert!(!e.is_null(), "{op}: {res}");
        (
            e["code"].as_str().expect("code").to_owned(),
            e["limit"].as_str().map(str::to_owned),
        )
    }

    fn request(&mut self, binding: &str, name: &str) -> Result<Value, (String, Option<String>)> {
        let (res, _) = self.op(
            binding,
            "request_arena",
            json!({"name": name, "pitch": "a place to duel"}),
        );
        if res["error"].is_null() {
            Ok(res["ok"].clone())
        } else {
            Err((
                res["error"]["code"].as_str().expect("code").to_owned(),
                res["error"]["limit"].as_str().map(str::to_owned),
            ))
        }
    }

    fn owner(&self, name: &str) -> Option<String> {
        let s = self.zone.res.get::<ArenaOwn>().expect("module");
        s.book().records.get(name).map(|r| r.owner.clone())
    }
}

fn per_player() -> Option<String> {
    Some("per_player".to_owned())
}

#[test]
fn staff_past_per_player_and_per_day_may_still_request() {
    let mut t = T::new("PerPlayer = 1\nPerDay = 1");
    t.request("b_op", "duel").expect("the first");
    // PerPlayer 1 and PerDay 1 are both reached, for anyone but staff
    t.request("b_op", "racing")
        .expect("staff are past PerPlayer");
    assert!(t.dir.join("arenas/racing/arena.conf").is_file());
    let mine = t.ok("b_op", "list_my_arenas", json!({}));
    assert_eq!(mine["arenas"].as_array().map(Vec::len), Some(2));
    assert_eq!(mine["per_player"], Value::Null, "staff have no limit");
    // staff requests don't count towards PerDay: a player may still ask
    t.request("b_alice", "alices")
        .expect("PerDay counts players only");
    assert_eq!(
        t.request("b_bob", "bobs").expect_err("PerDay"),
        ("limit_reached".to_owned(), Some("per_day".to_owned()))
    );
    assert_eq!(
        t.ok("b_alice", "list_my_arenas", json!({}))["per_player"],
        1
    );
}

#[test]
fn create_arena_makes_an_active_arena_for_another_player() {
    let mut t = T::new("Mode = approve\nPerPlayer = 1");
    t.request("b_alice", "first").expect("waits for staff");
    // Alice is at PerPlayer, and the zone's mode is approve
    let (res, events) = t.op(
        "b_op",
        "create_arena",
        json!({"name": "Second", "to": "alice", "pitch": "made by staff"}),
    );
    assert_eq!(
        res["ok"]["arena"],
        json!({"name": "second", "owner": "alice", "state": "active", "template": "default",
               "pitch": "made by staff", "reason": null})
    );
    let kinds: Vec<(String, Option<String>)> = events
        .iter()
        .map(|e| {
            (
                serde_json::to_value(e.kind)
                    .expect("kind")
                    .as_str()
                    .expect("s")
                    .to_owned(),
                e.by.clone(),
            )
        })
        .collect();
    assert_eq!(
        kinds,
        [
            ("requested".to_owned(), Some("zone op".to_owned())),
            ("approved".to_owned(), Some("zone op".to_owned())),
            ("created".to_owned(), None),
        ]
    );
    assert!(t.dir.join("arenas/second/arena.conf").is_file());
    assert_eq!(t.owner("second").as_deref(), Some("alice"));
    // for the staff player by default, with the name as the pitch
    let own = t.ok("b_op", "create_arena", json!({"name": "staffs"}));
    assert_eq!(own["arena"]["owner"], "zone op");
    assert_eq!(own["arena"]["pitch"], "staffs");
    // players may not
    assert_eq!(
        t.err("b_alice", "create_arena", json!({"name": "third"})).0,
        "forbidden"
    );
    assert_eq!(
        t.err(
            "b_op",
            "create_arena",
            json!({"name": "third", "to": "Nobody Known"})
        )
        .0,
        "unknown_player"
    );
}

#[test]
fn a_players_own_limit_replaces_per_player_and_lowering_it_takes_nothing_away() {
    let mut t = T::new("PerPlayer = 1");
    t.request("b_alice", "first").expect("the first");
    assert_eq!(
        t.request("b_alice", "second").expect_err("PerPlayer"),
        ("limit_reached".to_owned(), per_player())
    );
    // raised
    let set = t.ok(
        "b_op",
        "set_arena_limit",
        json!({"player": "Alice", "per_player": 3}),
    );
    assert_eq!(set, json!({"player": "alice", "per_player": 3}));
    t.request("b_alice", "second").expect("under her own limit");
    t.request("b_alice", "third").expect("under her own limit");
    assert_eq!(
        t.ok("b_alice", "list_my_arenas", json!({}))["per_player"],
        3
    );
    // another player still has PerPlayer
    t.request("b_bob", "bobs").expect("the first");
    assert_eq!(
        t.request("b_bob", "bobs-two").expect_err("PerPlayer"),
        ("limit_reached".to_owned(), per_player())
    );
    // lowered below what she owns: she keeps all three and may ask for no more
    t.ok(
        "b_op",
        "set_arena_limit",
        json!({"player": "alice", "per_player": 1}),
    );
    for name in ["first", "second", "third"] {
        assert_eq!(t.owner(name).as_deref(), Some("alice"), "{name}");
    }
    assert_eq!(
        t.request("b_alice", "fourth").expect_err("over"),
        ("limit_reached".to_owned(), per_player())
    );
    assert_eq!(
        t.ok("b_op", "list_arena_limits", json!({})),
        json!({"limits": [{"player": "alice", "per_player": 1}]})
    );
    // cleared: PerPlayer again
    t.ok(
        "b_op",
        "set_arena_limit",
        json!({"player": "alice", "per_player": null}),
    );
    assert_eq!(
        t.ok("b_op", "list_arena_limits", json!({})),
        json!({"limits": []})
    );
    assert_eq!(
        t.ok("b_alice", "list_my_arenas", json!({}))["per_player"],
        1
    );
    // and only staff set limits
    assert_eq!(
        t.err(
            "b_alice",
            "set_arena_limit",
            json!({"player": "alice", "per_player": 9})
        )
        .0,
        "forbidden"
    );
}

#[test]
fn a_transfer_checks_no_limit() {
    let mut t = T::new("PerPlayer = 1");
    t.request("b_alice", "alices").expect("hers");
    t.request("b_bob", "bobs").expect("his");
    t.ok(
        "b_op",
        "transfer_arena",
        json!({"name": "bobs", "to": "alice"}),
    );
    assert_eq!(t.owner("bobs").as_deref(), Some("alice"));
}

#[test]
fn limits_survive_a_restart() {
    let mut t = T::new("PerPlayer = 1");
    t.ok(
        "b_op",
        "set_arena_limit",
        json!({"player": "bob", "per_player": 4}),
    );
    t.ok(
        "b_op",
        "set_arena_limit",
        json!({"player": "alice", "per_player": 0}),
    );
    let dir = t.dir.clone();
    t.keep = true;
    drop(t);
    let saved: Value =
        serde_json::from_slice(&std::fs::read(dir.join("data/arenas.json")).expect("saved"))
            .expect("json");
    assert_eq!(saved["limits"], json!({"alice": 0, "bob": 4}));
    let mut again = T::open(dir);
    assert_eq!(
        again.ok("b_op", "list_arena_limits", json!({})),
        json!({"limits": [
            {"player": "alice", "per_player": 0},
            {"player": "bob", "per_player": 4}
        ]})
    );
    assert_eq!(
        again.request("b_alice", "none").expect_err("0"),
        ("limit_reached".to_owned(), per_player())
    );
    again.request("b_bob", "bobs").expect("his own limit");
    again.request("b_bob", "bobs-again").expect("his own limit");
}
