//! zone-link 0.28.0 staff levels in a real zone with the example zone's
//! `groupdef.conf`: the owner ops check an arena capability in the arena's
//! scope through capman (every group that counts there), staff use them at
//! their level, and the levels `my_rights` reports come from the groups.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown;
use oss_server::modules::capman::{self, Capabilities};
use oss_server::modules::zonelink::live::LiveZone;
use oss_server::modules::zonelink::ops;
use oss_server::modules::zonelink::proto::Software;
use oss_server::modules::zonelink::rights::{self, Level, Rights};
use oss_server::runtime::ServerBuilder;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// Zone staff, and players the staff list names for one arena: `Duel Smod`
/// is an smod in `duel` only, `Duel Ref` a `referee` (a group of the zone's
/// own, mod level) there.
const STAFF: &str = "[(global)]\nsmoddy = smod\nmoddy = mod\n\
[duel]\nduel smod = smod\nduel ref = referee\n";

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

fn write(dir: &Path, p: &str, data: &[u8]) {
    let path = dir.join(p);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, data).expect("write");
}

impl T {
    /// A zone with owned arenas and the example zone's groups, plus
    /// `referee`, which ranks one level above `default`.
    fn new() -> T {
        T::with("")
    }

    /// [`T::new`], with `extra` added to the staff list.
    fn with(extra: &str) -> T {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("zl-staff-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = |p: &str, data: &[u8]| write(&dir, p, data);
        w(
            "conf/global.conf",
            b"[Directory]\nName = Invented Zone\n[Arenas]\nPerPlayer = 2\n",
        );
        let conf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../zone/conf");
        let mut groupdef = std::fs::read(conf.join("groupdef.conf")).expect("groupdef.conf");
        groupdef.extend_from_slice(b"\n[referee]\ncmd_go\nhigher_than_default\n");
        w("conf/groupdef.conf", &groupdef);
        for e in std::fs::read_dir(conf.join("groupdef.dir")).expect("groupdef.dir") {
            let e = e.expect("entry");
            let name = e.file_name().to_string_lossy().into_owned();
            w(
                &format!("conf/groupdef.dir/{name}"),
                &std::fs::read(e.path()).expect("group"),
            );
        }
        w("conf/staff.conf", format!("{STAFF}{extra}").as_bytes());
        w(
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        );
        w("arenas/(default)/arena.conf", b"[Lua]\nModules =\n");
        w(
            "arena-templates/default/arena.conf",
            b"; the default template\n[Lua]\nModules =\n",
        );
        let modules: Vec<&str> = DEFAULT_MODULES
            .iter()
            .copied()
            .chain(["arenaown"])
            .collect();
        let zone = ServerBuilder::new(&dir)
            .modules(modules)
            .build_zone()
            .expect("zone");
        let bindings = [
            ("b_smod", "Smoddy"),
            ("b_mod", "Moddy"),
            ("b_alice", "Alice"),
            ("b_bob", "Bob"),
            ("b_duelsmod", "Duel Smod"),
            ("b_ref", "Duel Ref"),
        ]
        .into_iter()
        .map(|(b, n)| (b.to_owned(), n.to_owned()))
        .collect();
        T {
            zone,
            dir,
            bindings,
            n: 0,
        }
    }

    /// An arena op from a binding: its result, or its error code.
    fn op(&mut self, binding: &str, op: &str, args: Value) -> Result<Value, String> {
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
        let res = serde_json::to_value(res).expect("res");
        match res["error"]["code"].as_str() {
            Some(code) => Err(code.to_owned()),
            None => Ok(res["ok"].clone()),
        }
    }

    fn comod(&mut self, binding: &str, arena: &str, player: &str) -> Result<Value, String> {
        self.op(
            binding,
            "add_arena_comod",
            json!({"name": arena, "player": player}),
        )
    }
}

/// Two active owned arenas, `duel` and `skyhall`, both Alice's.
fn two_arenas() -> T {
    let mut t = T::new();
    for name in ["duel", "skyhall"] {
        t.op(
            "b_alice",
            "request_arena",
            json!({"name": name, "pitch": "a place to fly"}),
        )
        .expect("request");
    }
    t
}

#[test]
fn the_owner_still_names_co_moderators() {
    let mut t = two_arenas();
    assert!(t.comod("b_alice", "duel", "Bob").is_ok());
}

#[test]
fn a_zone_smod_names_co_moderators_in_any_arena_and_a_zone_mod_in_none() {
    // arena_comods is an smod capability in the shipped groups
    let mut t = two_arenas();
    assert!(t.comod("b_smod", "duel", "Bob").is_ok());
    assert!(t.comod("b_smod", "skyhall", "Bob").is_ok());
    assert_eq!(
        t.comod("b_mod", "duel", "Smoddy").err().as_deref(),
        Some("forbidden")
    );
}

#[test]
fn staff_the_staff_list_names_for_one_arena_act_there_only() {
    let mut t = two_arenas();
    assert!(t.comod("b_duelsmod", "duel", "Bob").is_ok());
    assert_eq!(
        t.comod("b_duelsmod", "skyhall", "Bob").err().as_deref(),
        Some("forbidden")
    );
    // a mod-level group of the zone's own has no arena_comods
    assert_eq!(
        t.comod("b_ref", "duel", "Smoddy").err().as_deref(),
        Some("forbidden")
    );
}

#[test]
fn a_co_moderator_names_nobody() {
    // a co-mod has the mod arena capabilities, and arena_comods is smod
    let mut t = two_arenas();
    t.comod("b_alice", "duel", "Bob").expect("comod");
    assert_eq!(
        t.comod("b_bob", "duel", "Moddy").err().as_deref(),
        Some("forbidden")
    );
    // they may still step down
    assert!(
        t.op(
            "b_bob",
            "remove_arena_comod",
            json!({"name": "duel", "player": "Bob"})
        )
        .is_ok()
    );
}

#[test]
fn the_shipped_groups_have_the_arena_capabilities_at_their_level() {
    let mut t = T::new();
    let z = &mut t.zone;
    for cap in rights::MOD_CAPS {
        for g in ["mod", "smod", "sysop", "arenacomod", "arenaowner"] {
            assert!(capman::group_has_cap(z, g, cap), "{g} {cap}");
        }
        assert!(!capman::group_has_cap(z, "default", cap), "default {cap}");
    }
    for cap in rights::SMOD_CAPS
        .into_iter()
        .filter(|c| !rights::MOD_CAPS.contains(c))
    {
        for g in ["smod", "sysop", "arenaowner"] {
            assert!(capman::group_has_cap(z, g, cap), "{g} {cap}");
        }
        for g in ["default", "mod", "arenacomod"] {
            assert!(!capman::group_has_cap(z, g, cap), "{g} {cap}");
        }
    }
    // the zone-wide-only ones stay with sysop
    for g in ["default", "mod", "smod", "arenacomod", "arenaowner"] {
        assert!(!capman::group_has_cap(z, g, rights::CAP_ARENAS), "{g}");
    }
    assert!(capman::group_has_cap(z, "sysop", rights::CAP_ARENAS));
}

#[test]
fn levels_come_from_the_groups() {
    let mut t = T::new();
    let z = &mut t.zone;
    assert_eq!(capman::level_of(z, "default"), Level::Default);
    assert_eq!(capman::level_of(z, "mod"), Level::Mod);
    assert_eq!(capman::level_of(z, "smod"), Level::Smod);
    assert_eq!(capman::level_of(z, "sysop"), Level::Sysop);
    // god has higher_than_sysop
    assert_eq!(capman::level_of(z, "god"), Level::Sysop);
    assert_eq!(capman::level_of(z, "arenaowner"), Level::Smod);
    assert_eq!(capman::level_of(z, "arenacomod"), Level::Mod);
    // a group of the zone's own, one level above default
    assert_eq!(capman::level_of(z, "referee"), Level::Mod);
    // a group with no higher_than line
    assert_eq!(capman::level_of(z, "alias"), Level::Default);
}

/// The live zone's groups, as `my_rights` reads them.
struct Live<'a>(&'a mut Zone);

impl Rights for Live<'_> {
    fn zone_group(&mut self, player: &str) -> String {
        capman::zone_group_of(self.0, player)
    }
    fn staff_group(&mut self, player: &str, arena: &str) -> Option<String> {
        capman::staff_group_of(self.0, player, &oss_server::arena::basename(arena))
    }
    fn staff_arenas(&mut self, player: &str) -> Vec<String> {
        capman::staff_arenas_of(self.0, player)
    }
    fn group_has(&mut self, group: &str, cap: &str) -> bool {
        capman::group_has_cap(self.0, group, cap)
    }
    fn level(&mut self, group: &str) -> Level {
        capman::level_of(self.0, group)
    }
}

#[test]
fn my_rights_reports_an_arena_smod_and_an_owner() {
    let mut t = two_arenas();
    let book = arenaown::book(&t.zone).cloned().expect("book");
    let duel = rights::rights(&mut Live(&mut t.zone), &book, "duel smod");
    assert_eq!(duel["zone"]["group"], "default");
    assert_eq!(duel["arenas"][0]["arena"], "duel");
    assert_eq!(duel["arenas"][0]["group"], "smod");
    assert_eq!(duel["arenas"][0]["from"], "staff");
    assert_eq!(duel["arenas"][0]["level"], "smod");
    let caps = duel["arenas"][0]["capabilities"].as_array().expect("caps");
    assert!(caps.contains(&json!("arena_comods")));
    // zonelink_* never from an arena group
    assert!(
        !caps
            .iter()
            .any(|c| c.as_str().is_some_and(|c| c.starts_with("zonelink_")))
    );
    let alice = rights::rights(&mut Live(&mut t.zone), &book, "alice");
    let arenas: Vec<&str> = alice["arenas"]
        .as_array()
        .expect("arenas")
        .iter()
        .map(|a| a["arena"].as_str().expect("arena"))
        .collect();
    assert_eq!(arenas, ["duel", "skyhall"]);
    assert_eq!(alice["arenas"][0]["from"], "owner");
    assert_eq!(alice["arenas"][0]["level"], "smod");
}

/// A read op or `my_rights` through the live zone's link view.
fn read(t: &mut T, binding: &str, op: &str, args: Value) -> Value {
    let software: Software =
        serde_json::from_value(json!({"name": "site", "version": "1.0.0"})).expect("software");
    let args: Map<String, Value> = serde_json::from_value(args).expect("args");
    let scopes = ["read".to_owned(), "arenas".to_owned()];
    let res = ops::answer(
        &mut LiveZone {
            zone: &mut t.zone,
            bindings: &t.bindings,
        },
        &software,
        &scopes,
        0,
        "q",
        op,
        binding,
        &args,
    );
    serde_json::to_value(res).expect("res")
}

#[test]
fn my_rights_over_the_live_link() {
    let mut t = two_arenas();
    let res = read(&mut t, "b_duelsmod", "my_rights", json!({}));
    assert!(res["error"].is_null(), "{res}");
    let ok = &res["ok"];
    assert_eq!(ok["zone"]["group"], "default");
    assert_eq!(ok["arenas"].as_array().map(Vec::len), Some(1), "{ok}");
    assert_eq!(ok["arenas"][0]["arena"], "duel");
    assert_eq!(ok["arenas"][0]["from"], "staff");
    assert_eq!(ok["arenas"][0]["level"], "smod");
    let alice = read(&mut t, "b_alice", "my_rights", json!({}));
    assert_eq!(alice["ok"]["arenas"][1]["arena"], "skyhall", "{alice}");
    assert_eq!(alice["ok"]["arenas"][1]["record"], "active");
}

#[test]
fn group_passwords_are_no_staff_list_arena() {
    // a player named like a group that has a password
    let mut t = T::with("[GroupPasswords]\nreferee = hunter2\n");
    assert!(capman::staff_arenas_of(&mut t.zone, "referee").is_empty());
    t.bindings.insert("b_named".into(), "Referee".into());
    let res = read(&mut t, "b_named", "my_rights", json!({}));
    assert_eq!(res["ok"]["arenas"], json!([]), "{res}");
}

#[test]
fn an_owner_has_no_record_rights_in_numbered_copies_over_the_link() {
    let mut t = two_arenas();
    write(&t.dir, "arenas/duel2/arena.conf", b"[Lua]\nModules =\n");
    // over the link the record gives its group in its own arena only
    let z = &mut t.zone;
    assert!(capman::has_link_capability(
        z,
        "alice",
        "duel",
        "duel",
        "arena_bots"
    ));
    assert!(!capman::has_link_capability(
        z,
        "alice",
        "duel",
        "duel2",
        "arena_bots"
    ));
    // a co-mod likewise
    t.comod("b_alice", "duel", "Bob").expect("comod");
    let z = &mut t.zone;
    assert!(capman::has_link_capability(
        z,
        "bob",
        "duel",
        "duel",
        "arena_settings"
    ));
    assert!(!capman::has_link_capability(
        z,
        "bob",
        "duel",
        "duel2",
        "arena_settings"
    ));
    // in the game numbered copies still share the base name's record
    let cm = z.iface::<dyn Capabilities>().expect("capman");
    assert!(cm.has_capability_by_name_in_arena(z, "alice", "duel", "cmd_ownerset"));
    // and the live read check follows the link rule
    let own = read(&mut t, "b_alice", "get_settings", json!({"arena": "duel"}));
    assert!(own["error"].is_null(), "{own}");
    let copy = read(&mut t, "b_alice", "get_settings", json!({"arena": "duel2"}));
    assert_eq!(copy["error"]["code"], "forbidden", "{copy}");
}

#[test]
fn an_owner_may_not_run_a_numbered_copy_of_their_arena_over_the_link() {
    let mut t = two_arenas();
    write(&t.dir, "arenas/duel2/arena.conf", b"[Lua]\nModules =\n");
    // their own arena: allowed
    assert!(
        t.op("b_alice", "arena_controls", json!({"name": "duel"}))
            .is_ok()
    );
    // its numbered copy: the record's group does not reach it over the link
    // (the arena ops decide with the book taken out, so the record counts
    // only as its grant, which is for its own arena; the capability manager
    // agrees, through the trait the link asks)
    let z = &mut t.zone;
    let cm = z.iface::<dyn Capabilities>().expect("capman");
    assert!(cm.has_link_capability(z, "alice", "duel", "duel", "arena_controls"));
    assert!(!cm.has_link_capability(z, "alice", "duel", "duel2", "arena_controls"));
    assert_eq!(
        t.op("b_alice", "arena_controls", json!({"name": "duel2"})),
        Err("forbidden".into())
    );
}

/// zone-link 0.28.1: over the link the staff list's entry is the one for the
/// arena's base name, whether or not the arena runs or has a folder of its
/// own: `[duel]` covers `duel2` and `[duel2]` never counts; a public arena
/// takes `[(public)]` and `[0]` never counts. `my_rights` lists only entries
/// under their own base name.
#[test]
fn over_the_link_staff_entries_go_by_base_name() {
    let mut t =
        T::with("[duel2]\ncopy keeper = sysop\n[(public)]\npub mod = mod\n[0]\nzero = smod\n");
    write(&t.dir, "arenas/duel2/arena.conf", b"[Lua]\nModules =\n");
    let bindings = BTreeMap::new();
    let mut live = LiveZone {
        zone: &mut t.zone,
        bindings: &bindings,
    };
    use oss_server::modules::zonelink::ops::ZoneView;
    // duel2 has its own folder and does not run
    assert!(live.has_cap("duel smod", Some("duel2"), "arena_comods"));
    assert!(!live.has_cap("copy keeper", Some("duel2"), "arena_settings"));
    assert!(live.has_cap("pub mod", Some("1"), "arena_settings"));
    assert!(live.has_cap("pub mod", Some("0"), "arena_settings"));
    assert!(!live.has_cap("zero", Some("0"), "arena_settings"));

    let book = arenaown::book(&t.zone).cloned().unwrap_or_default();
    let names = |r: &Value| -> Vec<String> {
        r["arenas"]
            .as_array()
            .expect("arenas")
            .iter()
            .map(|a| a["arena"].as_str().expect("name").to_owned())
            .collect()
    };
    let keeper = rights::rights(&mut Live(&mut t.zone), &book, "copy keeper");
    assert!(names(&keeper).is_empty(), "{keeper}");
    let public = rights::rights(&mut Live(&mut t.zone), &book, "pub mod");
    assert_eq!(names(&public), ["(public)"], "{public}");
    assert_eq!(public["arenas"][0]["level"], "mod", "{public}");
    let zero = rights::rights(&mut Live(&mut t.zone), &book, "zero");
    assert!(names(&zero).is_empty(), "{zero}");
    assert_eq!(capman::staff_arenas_of(&mut t.zone, "duel smod"), ["duel"]);
}

/// zone-link 0.34.0 over the live link: each `my_rights` entry gives the
/// player's staff list line for it on its own. In a numbered copy with no
/// entry of its own (`duel2` of `duel`, public arena `1`) the capabilities
/// that hold are exactly `zone`'s together with that line's; the line holds
/// no zone-wide-only capability, a sysop line's included; an owner's line
/// shows under an entry whose group is the record's; an arena with no line
/// has `staff` `null`.
#[test]
fn my_rights_gives_each_arena_s_staff_line_over_the_live_link() {
    let mut t =
        T::with("[(public)]\npub mod = mod\n[skyhall]\nalice = mod\n[duel]\nduel sysop = sysop\n");
    for name in ["duel", "skyhall"] {
        t.op(
            "b_alice",
            "request_arena",
            json!({"name": name, "pitch": "a place to fly"}),
        )
        .expect("request");
    }
    t.bindings.insert("b_pub".into(), "Pub Mod".into());
    t.bindings.insert("b_dsys".into(), "Duel Sysop".into());

    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .expect("list")
            .iter()
            .map(|c| c.as_str().expect("text").to_owned())
            .collect()
    };
    for (binding, player, arena, copy, group) in [
        ("b_duelsmod", "duel smod", "duel", "duel2", "smod"),
        // sysop holds zonelink_link, _zone and _arenas, which staff leaves out
        ("b_dsys", "duel sysop", "duel", "duel2", "sysop"),
        ("b_pub", "pub mod", "(public)", "1", "mod"),
    ] {
        let res = read(&mut t, binding, "my_rights", json!({}));
        let ok = &res["ok"];
        assert_eq!(ok["arenas"][0]["arena"], arena, "{res}");
        let staff = &ok["arenas"][0]["staff"];
        assert_eq!(staff["group"], group, "{res}");
        assert_eq!(staff["level"], group, "{res}");
        let caps = strings(&staff["capabilities"]);
        assert!(!caps.is_empty(), "{res}");
        assert!(
            caps.iter()
                .all(|c| !rights::ZONE_ONLY.contains(&c.as_str())),
            "{res}"
        );
        let zone = strings(&ok["zone"]["capabilities"]);
        let bindings = BTreeMap::new();
        let mut live = LiveZone {
            zone: &mut t.zone,
            bindings: &bindings,
        };
        use oss_server::modules::zonelink::ops::ZoneView;
        for cap in rights::PAGE_CAPS {
            if rights::ZONE_ONLY.contains(&cap) {
                continue;
            }
            let said = zone.iter().chain(&caps).any(|c| c == cap);
            assert_eq!(
                live.has_cap(player, Some(copy), cap),
                said,
                "{player} in {copy}: {cap}"
            );
        }
    }

    // the record outranks Alice's mod line in skyhall, which still shows;
    // duel has no line for her
    let alice = read(&mut t, "b_alice", "my_rights", json!({}));
    let ok = &alice["ok"];
    assert_eq!(ok["arenas"][0]["arena"], "duel", "{alice}");
    assert!(ok["arenas"][0]["staff"].is_null(), "{alice}");
    assert_eq!(ok["arenas"][1]["arena"], "skyhall", "{alice}");
    assert_eq!(ok["arenas"][1]["from"], "owner", "{alice}");
    assert_eq!(ok["arenas"][1]["staff"]["group"], "mod", "{alice}");
    assert_eq!(ok["arenas"][1]["staff"]["level"], "mod", "{alice}");
}
