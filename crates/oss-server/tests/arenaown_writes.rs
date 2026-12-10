//! Owner writes in a real zone (module `arenaown`, zone-link 0.4.0): the
//! owner's settings, map, level files and pack laid over their arena's
//! configuration and never over `global.conf`; a new map waiting while
//! players are in the arena; the per-minute limit counting every write
//! begun, refused ones too; refusals leaving nothing behind; and staff
//! writes.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown;
use oss_server::modules::core as core_mod;
use oss_server::modules::pack_archive;
use oss_server::modules::zonelink::arenas::Event;
use oss_server::modules::zonelink::proto::ErrorObj;
use oss_server::modules::zonelink::writes::{self, Begun};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

const GLOBAL: &str = "[Directory]\nName = Invented Zone\n[Arenas]\nOwnerWrites = settings, map, files, pack\nOwnerSettings = Misc:GreetMessage text 40, Ship1:InitialSpeed int 0 5000\nSources = https://files.example\n";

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

/// A level file of one section holding `text`.
fn lvz(name: &str, text: &[u8]) -> Vec<u8> {
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut z, text).expect("write");
    let packed = z.finish().expect("finish");
    let mut f = b"CONT".to_vec();
    f.extend(1u32.to_le_bytes());
    f.extend(b"CONT");
    f.extend((text.len() as u32).to_le_bytes());
    f.extend(0u32.to_le_bytes());
    f.extend((packed.len() as u32).to_le_bytes());
    f.extend(name.as_bytes());
    f.push(0);
    f.extend(packed);
    f
}

/// A map of one tile.
const MAP: &[u8] = &[0x0a, 0x40, 0x01, 0x01];

fn sha(data: &[u8]) -> String {
    pack_archive::hex(&pack_archive::sha256(data))
}

impl T {
    fn new(arenas: &str) -> T {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("arenaown-writes-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = |p: &str, data: &[u8]| write(&dir, p, data);
        w("conf/global.conf", format!("{GLOBAL}{arenas}\n").as_bytes());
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
            b"; the default template\n[Misc]\nGreetMessage = Hello.\nLevelFiles = base.lvz\n[Lua]\nModules =\n",
        );
        w("arena-templates/default/base.lvz", &lvz("a.bm2", b"base"));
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
            lo: Loopback::default(),
            t: 0,
            bindings,
            n: 0,
        };
        let scopes = ["read".to_owned(), "arenas".to_owned()];
        let args: Map<String, Value> =
            serde_json::from_value(json!({"name": "duel", "pitch": "a place to duel"}))
                .expect("args");
        let (res, _) = arenaown::answer(
            &mut t.zone,
            &t.bindings,
            &scopes,
            0,
            "r0",
            "request_arena",
            "b_alice",
            &args,
        );
        let res = serde_json::to_value(res).expect("res");
        assert!(res["error"].is_null(), "{res}");
        t
    }

    /// An owner write as the link runs it, with `served` as what the fetch
    /// gives: the `res` and its events.
    fn write(
        &mut self,
        binding: &str,
        op: &str,
        args: Value,
        served: Option<&[u8]>,
    ) -> (Value, Vec<Event>) {
        self.n += 1;
        let args: Map<String, Value> = serde_json::from_value(args).expect("args");
        let scopes = ["read".to_owned(), "arenas".to_owned()];
        let id = format!("w{}", self.n);
        let (begun, dir) = arenaown::begin_write(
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
        let (fetched, staged) = match &plan.fetch {
            None => (Ok(None), None),
            Some((need, check)) => {
                let got = served
                    .map(<[u8]>::to_vec)
                    .ok_or_else(|| ErrorObj::new("fetch_failed", "not served"));
                let fetched = writes::fetch_and_check(
                    need,
                    *check,
                    |_| got,
                    pack_archive::ANY,
                    pack_archive::ANY,
                );
                let staged = match (&fetched, &dir) {
                    (Ok(Some(c)), Some(d)) => {
                        Some(arenaown::owner::stage(d, &c.data).expect("staged"))
                    }
                    _ => None,
                };
                (fetched, staged)
            }
        };
        let (res, events) =
            arenaown::finish_write(&mut self.zone, &self.bindings, &plan, fetched, staged);
        arenaown::publish(&mut self.zone, &events);
        (serde_json::to_value(res).expect("res"), events)
    }

    fn ok(&mut self, binding: &str, op: &str, args: Value, served: Option<&[u8]>) -> Value {
        let (res, events) = self.write(binding, op, args, served);
        assert!(res["error"].is_null(), "{op}: {res}");
        if op != "arena_content" {
            assert_eq!(events.len(), 1, "one changed event");
        }
        res["ok"].clone()
    }

    fn err(&mut self, binding: &str, op: &str, args: Value, served: Option<&[u8]>) -> String {
        let (res, events) = self.write(binding, op, args, served);
        assert!(events.is_empty(), "a refusal appends nothing");
        res["error"]["code"].as_str().expect("code").to_owned()
    }

    fn setting(&mut self, section: &str, key: &str) -> Option<String> {
        let cfg = self.zone.cfg.open_arena("duel").expect("cfg");
        cfg.get(section, key).map(str::to_owned)
    }

    fn file(&self, p: &str) -> Option<Vec<u8>> {
        std::fs::read(self.dir.join(p)).ok()
    }

    fn staged_left(&self) -> Vec<String> {
        std::fs::read_dir(self.dir.join("arenas/duel/owner"))
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with(".staged"))
                    .collect()
            })
            .unwrap_or_default()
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
        self.go(p, arena);
        p
    }

    fn go(&mut self, p: PlayerId, arena: &str) {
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
    }
}

fn map_args(file: &str, data: &[u8]) -> Value {
    json!({"name": "duel", "file": file, "url": format!("https://files.example/{file}"),
           "sha256": sha(data), "size": data.len()})
}

#[test]
fn owner_writes_go_over_the_arena_and_never_global_conf() {
    let mut t = T::new("");
    let global = t.file("conf/global.conf").expect("global");
    assert_eq!(t.setting("Misc", "GreetMessage").as_deref(), Some("Hello."));
    // settings: the owner's value wins over the template's
    let ok = t.ok(
        "b_alice",
        "set_arena_settings",
        json!({"name": "duel", "changes": [
            {"section": "misc", "key": "greetmessage", "value": "Welcome = home"},
            {"section": "Ship1", "key": "InitialSpeed", "value": "4500"}]}),
        None,
    );
    assert_eq!(
        ok["settings"][0]["section"], "Misc",
        "as OwnerSettings writes it"
    );
    assert_eq!(
        t.setting("Misc", "GreetMessage").as_deref(),
        Some("Welcome = home")
    );
    assert_eq!(t.setting("Ship1", "InitialSpeed").as_deref(), Some("4500"));
    // a map, with nobody in the arena: in place now
    let map = t.ok(
        "b_alice",
        "set_arena_map",
        map_args("mine.lvl", MAP),
        Some(MAP),
    );
    assert_eq!(map["pending"], false);
    assert_eq!(
        t.setting("General", "Map").as_deref(),
        Some("owner/mine.lvl")
    );
    assert_eq!(t.file("arenas/duel/owner/mine.lvl").as_deref(), Some(MAP));
    // a level file, after the arena's own
    let f = lvz("b.bm2", b"banner");
    t.ok(
        "b_alice",
        "add_arena_file",
        json!({"name": "duel", "file": "Banner.LVZ", "url": "https://files.example/b.lvz",
               "sha256": sha(&f), "size": f.len()}),
        Some(&f),
    );
    assert_eq!(
        t.setting("Misc", "LevelFiles").as_deref(),
        Some("base.lvz,owner/banner.lvz")
    );
    // what arena_content shows
    let c = t.ok("b_alice", "arena_content", json!({"name": "duel"}), None);
    assert_eq!(c["map"]["name"], "mine.lvl");
    assert_eq!(c["files"][0]["name"], "banner.lvz");
    assert_eq!(c["files"][0]["sha256"], sha(&f));
    assert_eq!(c["settings"][1]["value"], "4500");
    // null takes the owner's value away: the template's is back
    t.ok(
        "b_alice",
        "set_arena_settings",
        json!({"name": "duel", "changes": [{"section": "Misc", "key": "GreetMessage", "value": null}]}),
        None,
    );
    assert_eq!(t.setting("Misc", "GreetMessage").as_deref(), Some("Hello."));
    // removing the file takes it off the list and off the disk
    t.ok(
        "b_alice",
        "remove_arena_file",
        json!({"name": "duel", "file": "banner.lvz"}),
        None,
    );
    assert_eq!(t.setting("Misc", "LevelFiles").as_deref(), Some("base.lvz"));
    assert!(t.file("arenas/duel/owner/banner.lvz").is_none());
    assert_eq!(
        t.file("conf/global.conf"),
        Some(global),
        "global.conf untouched"
    );
    let conf = String::from_utf8(t.file("arenas/duel/arena.conf").expect("conf")).expect("utf8");
    assert_eq!(conf.matches("#include owner.conf").count(), 1, "{conf}");
    assert!(t.staged_left().is_empty());
}

#[test]
fn refusals_leave_nothing_behind() {
    let mut t = T::new("");
    let before = t.file("arenas/duel/arena.conf");
    // not theirs
    assert_eq!(
        t.err("b_bob", "set_arena_map", map_args("a.lvl", MAP), Some(MAP)),
        "forbidden"
    );
    // a setting that isn't an owner setting, a value that doesn't fit
    assert_eq!(
        t.err(
            "b_alice",
            "set_arena_settings",
            json!({"name": "duel", "changes": [{"section": "Team", "key": "MaxPerTeam", "value": "9"}]}),
            None
        ),
        "forbidden"
    );
    assert_eq!(
        t.err(
            "b_alice",
            "set_arena_settings",
            json!({"name": "duel", "changes": [{"section": "Ship1", "key": "InitialSpeed", "value": "5001"}]}),
            None
        ),
        "bad_value"
    );
    // a file whose bytes aren't the ones named, one that isn't a map, a
    // url off the sources, one too large
    assert_eq!(
        t.err(
            "b_alice",
            "set_arena_map",
            map_args("a.lvl", MAP),
            Some(&[0x0a, 0x40, 0x01, 0x02])
        ),
        "hash_mismatch"
    );
    let bad = [0u8, 0, 0, 0];
    assert_eq!(
        t.err(
            "b_alice",
            "set_arena_map",
            map_args("a.lvl", &bad),
            Some(&bad)
        ),
        "invalid_file"
    );
    let mut off = map_args("a.lvl", MAP);
    off["url"] = json!("https://elsewhere.example/a.lvl");
    assert_eq!(
        t.err("b_alice", "set_arena_map", off, Some(MAP)),
        "source_denied"
    );
    let mut big = map_args("a.lvl", MAP);
    big["size"] = json!(2_097_153);
    assert_eq!(
        t.err("b_alice", "set_arena_map", big, Some(MAP)),
        "too_large"
    );
    // an unreachable url
    assert_eq!(
        t.err("b_alice", "set_arena_map", map_args("a.lvl", MAP), None),
        "fetch_failed"
    );
    // a file naming the arena's own level file
    let f = lvz("b.bm2", b"x");
    assert_eq!(
        t.err(
            "b_alice",
            "add_arena_file",
            json!({"name": "duel", "file": "base.lvz", "url": "https://files.example/b.lvz",
                   "sha256": sha(&f), "size": f.len()}),
            Some(&f)
        ),
        "name_taken"
    );
    assert_eq!(
        t.err(
            "b_alice",
            "remove_arena_file",
            json!({"name": "duel", "file": "base.lvz"}),
            None
        ),
        "no_such_file"
    );
    assert_eq!(t.file("arenas/duel/arena.conf"), before, "nothing written");
    assert!(t.file("arenas/duel/owner.conf").is_none());
    assert!(t.staged_left().is_empty());
}

#[test]
fn staff_write_and_a_kind_off_is_off_for_everyone() {
    let mut t = T::new("");
    t.ok(
        "b_op",
        "set_arena_map",
        map_args("staff.lvl", MAP),
        Some(MAP),
    );
    let mut t = T::new("OwnerWrites = settings");
    assert_eq!(
        t.err("b_op", "set_arena_map", map_args("a.lvl", MAP), Some(MAP)),
        "forbidden"
    );
    assert_eq!(
        t.err(
            "b_alice",
            "set_arena_map",
            map_args("a.lvl", MAP),
            Some(MAP)
        ),
        "forbidden"
    );
}

#[test]
fn every_write_begun_counts_against_the_minute() {
    let mut t = T::new("WritesPerMinute = 3");
    let bad = json!({"name": "duel", "changes": [{"section": "Ship1", "key": "InitialSpeed", "value": "-1"}]});
    let good = json!({"name": "duel", "changes": [{"section": "Ship1", "key": "InitialSpeed", "value": "1"}]});
    // refused before the limit's step: not begun, not counted
    for _ in 0..5 {
        assert_eq!(
            t.err("b_bob", "set_arena_settings", good.clone(), None),
            "forbidden"
        );
    }
    // refused after it: begun, so counted
    for _ in 0..2 {
        assert_eq!(
            t.err("b_alice", "set_arena_settings", bad.clone(), None),
            "bad_value"
        );
    }
    t.ok("b_alice", "set_arena_settings", good.clone(), None);
    let (res, events) = t.write("b_alice", "set_arena_settings", good.clone(), None);
    assert_eq!(res["error"]["code"], "limit_reached", "{res}");
    assert_eq!(res["error"]["limit"], "per_minute");
    assert!(events.is_empty());
    // staff writes count too; arena_content doesn't
    assert_eq!(
        t.err("b_op", "set_arena_settings", good.clone(), None),
        "limit_reached"
    );
    t.ok("b_alice", "arena_content", json!({"name": "duel"}), None);
}

#[test]
fn a_new_map_waits_until_the_arena_is_empty() {
    let mut t = T::new("");
    let p = t.join("Alice", "duel");
    let first = t.ok(
        "b_alice",
        "set_arena_map",
        map_args("first.lvl", MAP),
        Some(MAP),
    );
    assert_eq!(first["pending"], true);
    let two: &[u8] = &[0x0b, 0x40, 0x01, 0x01];
    let second = t.ok(
        "b_alice",
        "set_arena_map",
        map_args("second.lvl", two),
        Some(two),
    );
    assert_eq!(second["pending"], true, "it replaces the first");
    assert!(t.file("arenas/duel/owner/pending/first.lvl").is_none());
    let c = t.ok("b_alice", "arena_content", json!({"name": "duel"}), None);
    assert_eq!(c["pending_map"]["name"], "second.lvl");
    assert_eq!(t.setting("General", "Map"), None, "not yet");
    for _ in 0..200 {
        t.tick();
    }
    assert_eq!(t.setting("General", "Map"), None, "still occupied");
    t.go(p, "0");
    for _ in 0..200 {
        t.tick();
    }
    assert_eq!(
        t.setting("General", "Map").as_deref(),
        Some("owner/second.lvl")
    );
    let c = t.ok("b_alice", "arena_content", json!({"name": "duel"}), None);
    assert_eq!(c["map"]["name"], "second.lvl");
    assert!(c["pending_map"].is_null());
    assert_eq!(t.file("arenas/duel/owner/second.lvl").as_deref(), Some(two));
}

fn owner_skin() -> Vec<u8> {
    std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/vectors/extensions/fixtures/zone-link/example.owner-skin-1.0.0.zip"),
    )
    .expect("fixture")
}

#[test]
fn an_owner_pack_is_listed_in_its_arena_only() {
    // zone-link 0.5.0: offered as an arena-only pack, never in global.conf
    let mut t = T::new("");
    let zip = owner_skin();
    let ok = t.ok(
        "b_alice",
        "set_arena_pack",
        json!({"name": "duel", "url": "https://files.example/skin.zip", "sha256": sha(&zip)}),
        Some(&zip),
    );
    assert_eq!(ok["pack"]["id"], "example.owner-skin");
    assert_eq!(
        t.setting("Packs", "Optional").as_deref(),
        Some("example.owner-skin 1.0.0")
    );
    assert_eq!(
        t.file("packs/example.owner-skin-1.0.0.zip").as_deref(),
        Some(&zip[..])
    );
    let global = String::from_utf8(t.file("conf/global.conf").expect("global")).expect("utf-8");
    assert!(!global.contains("owner-skin"), "{global}");
    let (policy, warn) = arenaown::owner_policy(&t.zone);
    assert!(policy.writes.contains(&"pack"));
    assert!(warn.is_empty(), "{warn:?}");
}

#[test]
fn an_owner_pack_never_takes_a_pack_id_the_zone_names() {
    // a module's configuration names the id: pack_conflict, nothing written
    let mut t = T::new("[Lua]\nModules = skins:example.owner-skin");
    let zip = owner_skin();
    assert_eq!(
        t.err(
            "b_alice",
            "set_arena_pack",
            json!({"name": "duel", "url": "https://files.example/skin.zip", "sha256": sha(&zip)}),
            Some(&zip),
        ),
        "pack_conflict"
    );
    assert_eq!(t.setting("Packs", "Optional"), None);
    assert!(t.file("packs/example.owner-skin-1.0.0.zip").is_none());
    assert!(t.staged_left().is_empty());
}

#[test]
fn an_owner_pack_never_takes_an_installed_features_pack_id() {
    // a feature (in no arena's config at all) holds the pack id
    let mut t = T::new("");
    write(
        &t.dir,
        "data/features/installed.json",
        br#"{"example.skins": {"id": "example.skins", "version": "1.0.0", "sha256": "00", "name": "Skins", "module": null,
            "pack": {"id": "example.owner-skin", "version": "1.0.0", "sha256": "00", "required": false},
            "scope": "arena", "arenas": [], "requires_features": [],
            "uses": {"ledger": null, "store": "none", "scope": []}, "settings": {}}}"#,
    );
    let zip = owner_skin();
    assert_eq!(
        t.err(
            "b_alice",
            "set_arena_pack",
            json!({"name": "duel", "url": "https://files.example/skin.zip", "sha256": sha(&zip)}),
            Some(&zip),
        ),
        "pack_conflict"
    );
    assert_eq!(t.setting("Packs", "Optional"), None);
}

#[test]
fn writes_that_fetched_together_are_checked_again_in_their_turn() {
    let mut t = T::new("FilesMax = 1");
    let scopes = ["read".to_owned(), "arenas".to_owned()];
    let files: Vec<Vec<u8>> = ["a", "b"]
        .iter()
        .map(|n| lvz("x.bm2", n.as_bytes()))
        .collect();
    // both begin (and fetch) while the arena has no owner files
    let plans: Vec<_> = ["one", "two"]
        .iter()
        .zip(&files)
        .map(|(name, f)| {
            let args: Map<String, Value> = serde_json::from_value(json!({
                "name": "duel", "file": format!("{name}.lvz"),
                "url": format!("https://files.example/{name}.lvz"),
                "sha256": sha(f), "size": f.len()}))
            .expect("args");
            let (begun, dir) = arenaown::begin_write(
                &mut t.zone,
                &t.bindings,
                &scopes,
                0,
                name,
                "add_arena_file",
                "b_alice",
                &args,
            );
            let Begun::Go(plan) = begun else {
                panic!("refused at once");
            };
            let (need, check) = plan.fetch.clone().expect("a fetch");
            let fetched = writes::fetch_and_check(
                &need,
                check,
                |_| Ok(f.clone()),
                pack_archive::ANY,
                pack_archive::ANY,
            );
            let staged = match &fetched {
                Ok(Some(c)) => Some(
                    arenaown::owner::stage(&dir.clone().expect("dir"), &c.data).expect("staged"),
                ),
                _ => None,
            };
            (plan, fetched, staged)
        })
        .collect();
    let mut codes = Vec::new();
    for (plan, fetched, staged) in plans {
        let (res, _) = arenaown::finish_write(&mut t.zone, &t.bindings, &plan, fetched, staged);
        let res = serde_json::to_value(res).expect("res");
        codes.push(res["error"]["code"].as_str().unwrap_or("ok").to_owned());
    }
    assert_eq!(codes, ["ok", "limit_reached"]);
    assert!(t.file("arenas/duel/owner/two.lvz").is_none());
    assert!(
        t.staged_left().is_empty(),
        "the refused write's file is gone"
    );
}

#[test]
fn a_write_fetched_before_a_transfer_is_refused_in_its_turn() {
    let mut t = T::new("");
    let scopes = ["read".to_owned(), "arenas".to_owned()];
    let f = lvz("x.bm2", b"mine");
    let args: Map<String, Value> = serde_json::from_value(json!({
        "name": "duel", "file": "late.lvz", "url": "https://files.example/late.lvz",
        "sha256": sha(&f), "size": f.len()}))
    .expect("args");
    let (begun, dir) = arenaown::begin_write(
        &mut t.zone,
        &t.bindings,
        &scopes,
        0,
        "w1",
        "add_arena_file",
        "b_alice",
        &args,
    );
    let Begun::Go(plan) = begun else {
        panic!("refused at once");
    };
    let (need, check) = plan.fetch.clone().expect("a fetch");
    let fetched = writes::fetch_and_check(
        &need,
        check,
        |_| Ok(f.clone()),
        pack_archive::ANY,
        pack_archive::ANY,
    );
    let staged = match &fetched {
        Ok(Some(c)) => Some(arenaown::owner::stage(&dir.expect("dir"), &c.data).expect("staged")),
        _ => None,
    };
    // staff move the arena to Bob while Alice's file is fetched
    let to: Map<String, Value> =
        serde_json::from_value(json!({"name": "duel", "to": "Bob"})).expect("args");
    let (res, events) = arenaown::answer(
        &mut t.zone,
        &t.bindings,
        &scopes,
        0,
        "t1",
        "transfer_arena",
        "b_op",
        &to,
    );
    assert!(serde_json::to_value(res).expect("res")["error"].is_null());
    arenaown::publish(&mut t.zone, &events);
    let (res, events) = arenaown::finish_write(&mut t.zone, &t.bindings, &plan, fetched, staged);
    assert_eq!(
        serde_json::to_value(res).expect("res")["error"]["code"],
        "forbidden"
    );
    assert!(events.is_empty());
    assert!(t.file("arenas/duel/owner/late.lvz").is_none());
}
