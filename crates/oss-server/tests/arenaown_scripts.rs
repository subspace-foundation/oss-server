//! Owner scripts in a real zone (module `arenaown`, zone-link 0.27.0): the
//! script ops keep an arena's scripts in `scripts.json` in its folder and
//! never touch its configuration; `transfer_arena` disables them; the
//! switch binds staff too. This zone doesn't load `lua`, so it keeps the
//! scripts and runs none: no script is ever `running`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown;
use oss_server::modules::zonelink::arenas::Event;
use oss_server::modules::zonelink::writes::{self, Begun};
use oss_server::runtime::ServerBuilder;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct T {
    zone: Zone,
    dir: PathBuf,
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

const SCOPES: [&str; 2] = ["read", "arenas"];

fn scopes() -> Vec<String> {
    SCOPES.iter().map(|s| (*s).to_owned()).collect()
}

fn args(v: Value) -> Map<String, Value> {
    serde_json::from_value(v).expect("args")
}

impl T {
    /// A zone whose `[Arenas]` section holds `arenas`, with Alice's active
    /// arena `duel`.
    fn new(arenas: &str) -> T {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("arenaown-scripts-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = |p: &str, data: &[u8]| write(&dir, p, data);
        w(
            "conf/global.conf",
            format!("[Directory]\nName = Invented Zone\n[Arenas]\n{arenas}\n").as_bytes(),
        );
        w(
            "conf/groupdef.conf",
            b"[default]\ncmd_go\n[sysop]\ncmd_go\nzonelink_arenas\n",
        );
        w("conf/staff.conf", b"[(global)]\nzone op = sysop\n");
        w(
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        );
        w("arenas/(default)/arena.conf", b"[Lua]\nModules =\n");
        w(
            "arena-templates/default/arena.conf",
            b"; the default template\n[Misc]\nGreetMessage = Hello.\n[Lua]\nModules =\n",
        );
        let zone = ServerBuilder::new(&dir)
            .modules(DEFAULT_MODULES.iter().copied().chain(["arenaown"]))
            .build_zone()
            .expect("zone");
        let bindings = [("b_op", "Zone Op"), ("b_alice", "Alice"), ("b_bob", "Bob")]
            .into_iter()
            .map(|(b, n)| (b.to_owned(), n.to_owned()))
            .collect();
        let mut t = T {
            zone,
            dir,
            bindings,
            n: 0,
        };
        let res = t.arena_op(
            "b_alice",
            "request_arena",
            json!({"name": "duel", "pitch": "a place to duel"}),
        );
        assert!(res["error"].is_null(), "{res}");
        t
    }

    fn arena_op(&mut self, binding: &str, op: &str, a: Value) -> Value {
        self.n += 1;
        let (res, events) = arenaown::answer(
            &mut self.zone,
            &self.bindings,
            &scopes(),
            0,
            &format!("a{}", self.n),
            op,
            binding,
            &args(a),
        );
        arenaown::publish(&mut self.zone, &events);
        serde_json::to_value(res).expect("res")
    }

    /// A script op as the link runs it: the `res` and its events.
    fn op(&mut self, binding: &str, op: &str, a: Value) -> (Value, Vec<Event>) {
        self.n += 1;
        let id = format!("w{}", self.n);
        let (begun, _) = arenaown::begin_write(
            &mut self.zone,
            &self.bindings,
            &scopes(),
            0,
            &id,
            op,
            binding,
            &args(a),
        );
        let plan = match begun {
            Begun::Done(res) => return (serde_json::to_value(res).expect("res"), Vec::new()),
            Begun::Go(plan) => plan,
        };
        assert!(plan.fetch.is_none(), "a script op fetches nothing");
        let (res, events) =
            arenaown::finish_write(&mut self.zone, &self.bindings, &plan, Ok(None), None);
        arenaown::publish(&mut self.zone, &events);
        (serde_json::to_value(res).expect("res"), events)
    }

    fn ok(&mut self, binding: &str, op: &str, a: Value) -> Value {
        let (res, _) = self.op(binding, op, a);
        assert!(res["error"].is_null(), "{op}: {res}");
        res["ok"].clone()
    }

    fn err(&mut self, binding: &str, op: &str, a: Value) -> Value {
        let (res, events) = self.op(binding, op, a);
        assert!(events.is_empty(), "a refusal appends nothing");
        res["error"].clone()
    }

    fn file(&self, p: &str) -> Option<Vec<u8>> {
        std::fs::read(self.dir.join(p)).ok()
    }

    fn kept(&self) -> Value {
        serde_json::from_slice(&self.file("arenas/duel/scripts.json").expect("scripts.json"))
            .expect("json")
    }
}

const ON: &str = "OwnerWrites = settings, scripts\nOwnerScripts = On\nScriptStoreMaxBytes = 4096";
const GREET: &str = "on(\"player.enter\", function(p)\n  server.message(p.pid, \"Hi.\")\nend)\n";

#[test]
fn scripts_are_kept_in_the_arena_folder_and_never_in_its_configuration() {
    let mut t = T::new(ON);
    let global = t.file("conf/global.conf");
    let conf = t.file("arenas/duel/arena.conf");
    let (res, events) = t.op(
        "b_alice",
        "set_arena_script",
        json!({"name": "duel", "script": "Game", "source": GREET}),
    );
    assert!(res["error"].is_null(), "{res}");
    let entry = &res["ok"]["script"];
    assert_eq!(entry["script"], "game");
    assert_eq!(entry["size"], GREET.len());
    assert_eq!(entry["enabled"], true);
    // this server keeps scripts and runs none
    assert_eq!(entry["state"], "stopped");
    assert_eq!(events.len(), 1);
    let change = events[0].change.clone().expect("change");
    assert_eq!(change["what"], "script");
    assert_eq!(change["sha256"], entry["sha256"]);
    assert!(
        change.get("source").is_none(),
        "the event never holds the source"
    );
    assert_eq!(t.kept()["scripts"][0]["source"], GREET);
    assert_eq!(t.file("conf/global.conf"), global);
    assert_eq!(t.file("arenas/duel/arena.conf"), conf);
    assert!(t.file("arenas/duel/owner.conf").is_none());

    let list = t.ok("b_alice", "list_arena_scripts", json!({"name": "duel"}));
    assert_eq!(list["store_max"], 4096);
    assert_eq!(list["scripts"].as_array().map(Vec::len), Some(1));
    let got = t.ok(
        "b_alice",
        "get_arena_script",
        json!({"name": "duel", "script": "game"}),
    );
    assert_eq!(got["source"], GREET);

    let e = t.err(
        "b_alice",
        "set_arena_script",
        json!({"name": "duel", "script": "game", "source": "local x =\nend\n"}),
    );
    assert_eq!(e["code"], "compile_failed");
    assert_eq!(e["errors"][0]["line"], 2);
    assert_eq!(
        t.kept()["scripts"][0]["source"],
        GREET,
        "a refused source is not kept"
    );

    let off = t.ok(
        "b_alice",
        "set_arena_script_enabled",
        json!({"name": "duel", "script": "game", "enabled": false}),
    );
    assert_eq!(off["script"]["state"], "disabled");
    assert_eq!(t.kept()["scripts"][0]["enabled"], false);
}

#[test]
fn a_transfer_disables_every_script_and_keeps_the_data() {
    let mut t = T::new(ON);
    for s in ["game", "rounds"] {
        t.ok(
            "b_alice",
            "set_arena_script",
            json!({"name": "duel", "script": s, "source": GREET}),
        );
    }
    let mut kept = t.kept();
    kept["data"] = json!({"best": "Alice"});
    write(
        &t.dir,
        "arenas/duel/scripts.json",
        kept.to_string().as_bytes(),
    );
    let res = t.arena_op(
        "b_op",
        "transfer_arena",
        json!({"name": "duel", "to": "Bob"}),
    );
    assert!(res["error"].is_null(), "{res}");
    let kept = t.kept();
    assert!(
        kept["scripts"]
            .as_array()
            .expect("scripts")
            .iter()
            .all(|x| x["enabled"] == false)
    );
    assert_eq!(kept["data"]["best"], "Alice");
    let list = t.ok("b_bob", "list_arena_scripts", json!({"name": "duel"}));
    assert_eq!(list["store_bytes"], 9);
    assert_eq!(list["scripts"][0]["state"], "disabled");

    // the new owner wipes the data, then an empty wipe appends nothing
    let (res, events) = t.op(
        "b_bob",
        "wipe_arena_script_data",
        json!({"name": "duel", "confirm": "DUEL"}),
    );
    assert_eq!(res["ok"]["store_bytes"], 0, "{res}");
    assert_eq!(events.len(), 1);
    assert_eq!(t.kept()["data"], json!({}));
    let (res, events) = t.op(
        "b_bob",
        "wipe_arena_script_data",
        json!({"name": "duel", "confirm": "duel"}),
    );
    assert_eq!(res["ok"]["store_bytes"], 0, "{res}");
    assert!(events.is_empty());
}

#[test]
fn while_scripts_are_off_nothing_is_added_and_everything_can_be_cleared() {
    let mut t = T::new(ON);
    t.ok(
        "b_alice",
        "set_arena_script",
        json!({"name": "duel", "script": "game", "source": GREET}),
    );
    // the operator turns them off: OwnerScripts on alone is not enough
    let mut off = T::new("OwnerWrites = settings\nOwnerScripts = on");
    let kept = t.file("arenas/duel/scripts.json").expect("kept");
    write(&off.dir, "arenas/duel/scripts.json", &kept);
    for binding in ["b_alice", "b_op"] {
        let e = off.err(
            binding,
            "set_arena_script",
            json!({"name": "duel", "script": "game", "source": GREET}),
        );
        assert_eq!(e["code"], "forbidden");
        let e = off.err(
            binding,
            "set_arena_script_enabled",
            json!({"name": "duel", "script": "game", "enabled": true}),
        );
        assert_eq!(e["code"], "forbidden");
    }
    let list = off.ok("b_alice", "list_arena_scripts", json!({"name": "duel"}));
    assert_eq!(list["scripts"][0]["state"], "off");
    off.ok(
        "b_alice",
        "set_arena_script_enabled",
        json!({"name": "duel", "script": "game", "enabled": false}),
    );
    let left = off.ok(
        "b_alice",
        "remove_arena_script",
        json!({"name": "duel", "script": "game"}),
    );
    assert_eq!(left["scripts"], json!([]));
    assert_eq!(off.kept()["scripts"], json!([]));
}

#[test]
fn a_ninth_script_is_refused_before_its_source_is_compiled() {
    let mut t = T::new(ON);
    for n in 0..8 {
        t.ok(
            "b_alice",
            "set_arena_script",
            json!({"name": "duel", "script": format!("s{n}"), "source": GREET}),
        );
    }
    let e = t.err(
        "b_alice",
        "set_arena_script",
        json!({"name": "duel", "script": "ninth", "source": "local x =\nend\n"}),
    );
    assert_eq!(e["code"], "limit_reached", "{e}");
    assert_eq!(e["limit"], "scripts");
    // replacing one of the eight adds no script
    t.ok(
        "b_alice",
        "set_arena_script",
        json!({"name": "duel", "script": "s7", "source": "print(7)"}),
    );
    let e = t.err(
        "b_alice",
        "remove_arena_script",
        json!({"name": "duel", "script": "ninth"}),
    );
    assert_eq!(e["code"], "no_such_script");
}

#[test]
fn scripts_that_cant_be_read_are_never_written_over_nor_transferred_enabled() {
    let mut t = T::new(ON);
    t.ok(
        "b_alice",
        "set_arena_script",
        json!({"name": "duel", "script": "game", "source": GREET}),
    );
    // scripts.json can't be read now (here a folder in its place): neither
    // a write nor a read treats that as no scripts
    let file = t.dir.join("arenas/duel/scripts.json");
    let kept = std::fs::read(&file).expect("kept");
    std::fs::remove_file(&file).expect("rm");
    std::fs::create_dir(&file).expect("mkdir");
    for (op, a) in [
        (
            "set_arena_script",
            json!({"name": "duel", "script": "other", "source": GREET}),
        ),
        (
            "wipe_arena_script_data",
            json!({"name": "duel", "confirm": "duel"}),
        ),
        ("list_arena_scripts", json!({"name": "duel"})),
    ] {
        let e = t.err("b_alice", op, a);
        assert_eq!(e["code"], "internal", "{op}: {e}");
    }
    assert!(file.is_dir(), "nothing written in its place");
    // and a transfer that can't disable them is refused
    let res = t.arena_op(
        "b_op",
        "transfer_arena",
        json!({"name": "duel", "to": "Bob"}),
    );
    assert_eq!(res["error"]["code"], "internal", "{res}");
    let status = t.arena_op("b_alice", "arena_status", json!({"name": "duel"}));
    assert_eq!(status["ok"]["arena"]["owner"], "alice", "{status}");
    // readable again: the scripts are as they were
    std::fs::remove_dir(&file).expect("rmdir");
    std::fs::write(&file, kept).expect("write");
    let list = t.ok("b_alice", "list_arena_scripts", json!({"name": "duel"}));
    assert_eq!(list["scripts"][0]["script"], "game");
}

// a read-only folder is a Unix permission
#[cfg(unix)]
#[test]
fn a_transfer_whose_scripts_cant_be_saved_disabled_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let mut t = T::new(ON);
    t.ok(
        "b_alice",
        "set_arena_script",
        json!({"name": "duel", "script": "game", "source": GREET}),
    );
    // the folder takes no new file, so the disabled scripts can't be saved
    let dir = t.dir.join("arenas/duel");
    let mode = std::fs::metadata(&dir).expect("meta").permissions();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).expect("chmod");
    let res = t.arena_op(
        "b_op",
        "transfer_arena",
        json!({"name": "duel", "to": "Bob"}),
    );
    std::fs::set_permissions(&dir, mode).expect("chmod back");
    assert_eq!(res["error"]["code"], "internal", "{res}");
    assert_eq!(t.kept()["scripts"][0]["enabled"], true);
    let status = t.arena_op("b_alice", "arena_status", json!({"name": "duel"}));
    assert_eq!(status["ok"]["arena"]["owner"], "alice", "{status}");
}

#[test]
fn an_arena_with_no_folder_has_no_scripts_and_transfers() {
    let mut t = T::new(ON);
    std::fs::remove_dir_all(t.dir.join("arenas/duel")).expect("rm");
    let res = t.arena_op(
        "b_op",
        "transfer_arena",
        json!({"name": "duel", "to": "Bob"}),
    );
    assert!(res["error"].is_null(), "{res}");
}

#[test]
fn a_damaged_scripts_file_reads_as_none_and_is_moved_aside_before_the_next_write() {
    let mut t = T::new(ON);
    write(&t.dir, "arenas/duel/scripts.json", b"{ not json");
    let list = t.ok("b_alice", "list_arena_scripts", json!({"name": "duel"}));
    assert_eq!(list["scripts"], json!([]));
    t.ok(
        "b_alice",
        "set_arena_script",
        json!({"name": "duel", "script": "game", "source": GREET}),
    );
    assert_eq!(t.kept()["scripts"][0]["script"], "game");
    // oss-server#526: the old bytes are kept next to the new file
    assert_eq!(
        t.file("arenas/duel/scripts.json.damaged").as_deref(),
        Some(&b"{ not json"[..])
    );

    // a sound file is replaced as before, with nothing moved aside
    t.ok(
        "b_alice",
        "set_arena_script",
        json!({"name": "duel", "script": "rounds", "source": GREET}),
    );
    assert_eq!(t.kept()["scripts"].as_array().map(Vec::len), Some(2));
    assert!(t.file("arenas/duel/scripts.json.damaged.2").is_none());

    // damaged again: an earlier damaged file is kept, and this one numbered
    write(&t.dir, "arenas/duel/scripts.json", b"[ also not json");
    t.ok(
        "b_alice",
        "set_arena_script",
        json!({"name": "duel", "script": "game", "source": GREET}),
    );
    assert_eq!(
        t.file("arenas/duel/scripts.json.damaged").as_deref(),
        Some(&b"{ not json"[..])
    );
    assert_eq!(
        t.file("arenas/duel/scripts.json.damaged.2").as_deref(),
        Some(&b"[ also not json"[..])
    );
    assert_eq!(t.kept()["scripts"].as_array().map(Vec::len), Some(1));
}

// a read-only folder is a Unix permission
#[cfg(unix)]
#[test]
fn a_damaged_scripts_file_that_cant_be_moved_aside_refuses_the_write() {
    use std::os::unix::fs::PermissionsExt;
    let mut t = T::new(ON);
    write(&t.dir, "arenas/duel/scripts.json", b"{ not json");
    // the folder takes no new name, so the damaged file can't be moved
    let dir = t.dir.join("arenas/duel");
    let mode = std::fs::metadata(&dir).expect("meta").permissions();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).expect("chmod");
    let e = t.err(
        "b_alice",
        "set_arena_script",
        json!({"name": "duel", "script": "game", "source": GREET}),
    );
    std::fs::set_permissions(&dir, mode).expect("chmod back");
    assert_eq!(e["code"], "internal", "{e}");
    assert!(
        e["message"]
            .as_str()
            .is_some_and(|m| m.contains("couldn't be moved aside")),
        "refused for the move, not a later write: {e}"
    );
    assert_eq!(
        t.file("arenas/duel/scripts.json").as_deref(),
        Some(&b"{ not json"[..]),
        "the damaged file is left as it was"
    );
    assert!(t.file("arenas/duel/scripts.json.damaged").is_none());
}

#[test]
fn an_empty_object_is_sound_and_replaced_with_nothing_moved_aside() {
    let mut t = T::new(ON);
    // `{}`, or only unknown fields, reads as no scripts: sound, not damaged
    write(&t.dir, "arenas/duel/scripts.json", b"{\"later\": 1}");
    t.ok(
        "b_alice",
        "set_arena_script",
        json!({"name": "duel", "script": "game", "source": GREET}),
    );
    assert_eq!(t.kept()["scripts"][0]["script"], "game");
    assert!(t.file("arenas/duel/scripts.json.damaged").is_none());
}

#[test]
fn the_policy_reads_owner_scripts_and_its_store_limit() {
    let get = |text: &'static str| {
        move |k: &str| match k {
            "OwnerWrites" => Some("scripts".to_owned()),
            "OwnerScripts" => Some(text.to_owned()),
            "ScriptStoreMaxBytes" => Some("2000000".to_owned()),
            _ => None,
        }
    };
    let (p, warn) = writes::OwnerPolicy::from_settings(get("  ON "));
    assert!(p.scripts_on());
    assert_eq!(p.script_store_max_bytes, 65536, "out of range: the default");
    assert_eq!(warn.len(), 1, "{warn:?}");
    let (p, warn) = writes::OwnerPolicy::from_settings(get("yes"));
    assert!(!p.scripts_on());
    assert_eq!(warn.len(), 2, "{warn:?}");
    let mut info = json!({});
    p.report(&mut info);
    assert_eq!(info["owner_scripts"], "off");
    assert_eq!(info["script_store_max_bytes"], 65536);
}
