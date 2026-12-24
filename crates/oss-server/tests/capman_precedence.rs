//! Groups in an arena (oss-server#483, zone-link 0.28.0 "Staff levels"):
//! every group that counts there (zone-wide, the staff list's for the
//! arena, an owned arena's record) gives its capabilities, and the player
//! is reported in the highest of them. Zone staff who own or co-moderate an
//! arena keep their staff capabilities and get the record's; with the
//! shipped groupdef an owner ranks as an smod and a co-moderator as a mod,
//! so a mod can't take an owner's group away.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::s2c::{self, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::commands::Target;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown;
use oss_server::modules::capman::{Capabilities, Groups};
use oss_server::modules::cmdman;
use oss_server::modules::core as core_mod;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A small groupdef ranked as the spec ranks the built-in groups: sysop
/// above everything, an owner as an smod (no zone group here outranks it
/// but sysop), a co-moderator as a mod; `helper` is a zone group of the
/// zone's own that outranks nobody. `g`, `l` and the two actors are
/// unordered groups: `g` outranks an owner but not `l`, and `l` outranks
/// nobody; `ace` outranks `g` and an owner but not `l`, and `boss` all three.
const GROUPS: &[u8] = b"[default]\ncmd_go\n\
[g]\ncmd_go\nhigher_than_arenaowner\n\
[l]\ncmd_go\n\
[ace]\ncmd_go\nprivcmd_setgroup\nprivcmd_rmgroup\nhigher_than_default\nhigher_than_g\nhigher_than_arenaowner\n\
[boss]\ncmd_go\nprivcmd_setgroup\nprivcmd_rmgroup\nhigher_than_default\nhigher_than_g\nhigher_than_l\nhigher_than_arenaowner\n\
[arenaowner]\ncmd_go\ncmd_owner_thing\n\
[arenacomod]\ncmd_go\ncmd_comod_thing\n\
[helper]\ncmd_go\ncmd_helper_thing\n\
[mod]\ncmd_go\ncmd_mod_thing\nseemodchat\nhigher_than_default\nhigher_than_arenacomod\n\
[sysop]\ncmd_go\nprivcmd_setgroup\nprivcmd_rmgroup\nseemodchat\nsendmodchat\nzonelink_arenas\n\
higher_than_default\nhigher_than_mod\nhigher_than_helper\nhigher_than_arenaowner\nhigher_than_arenacomod\n";

const STAFF: &str = "[(global)]\nzone op = sysop\nsmoddy = smod\nmoddy = mod\nhandy = helper\n\
taryn = g\nace = ace\nboss = boss\n";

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

fn write(dir: &Path, p: &str, data: &[u8]) {
    let p = dir.join(p);
    std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    std::fs::write(p, data).expect("write");
}

/// The example zone's own `conf/` folder.
fn shipped_conf() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../zone/conf")
}

impl T {
    /// A zone with owned arenas; `shipped` takes the example zone's
    /// groupdef, else [`GROUPS`]; `staff` is added to [`STAFF`].
    fn new(shipped: bool, staff: &str) -> T {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("capman-prec-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = |p: &str, data: &[u8]| write(&dir, p, data);
        w(
            "conf/global.conf",
            b"[Directory]\nName = Invented Zone\n[Arenas]\n",
        );
        if shipped {
            let conf = shipped_conf();
            w(
                "conf/groupdef.conf",
                &std::fs::read(conf.join("groupdef.conf")).expect("groupdef.conf"),
            );
            for e in std::fs::read_dir(conf.join("groupdef.dir")).expect("groupdef.dir") {
                let e = e.expect("entry");
                let name = e.file_name().to_string_lossy().into_owned();
                w(
                    &format!("conf/groupdef.dir/{name}"),
                    &std::fs::read(e.path()).expect("group"),
                );
            }
        } else {
            w("conf/groupdef.conf", GROUPS);
        }
        w("conf/staff.conf", format!("{STAFF}{staff}").as_bytes());
        w(
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        );
        w("arenas/(default)/arena.conf", b"[Lua]\nModules =\n");
        w("arenas/elsewhere/arena.conf", b"[Lua]\nModules =\n");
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
            ("b_op", "Zone Op"),
            ("b_smod", "Smoddy"),
            ("b_mod", "Moddy"),
            ("b_alice", "Alice"),
            ("b_handy", "Handy"),
            ("b_taryn", "Taryn"),
        ]
        .into_iter()
        .map(|(b, n)| (b.to_owned(), n.to_owned()))
        .collect();
        T {
            zone,
            dir,
            lo: Loopback::default(),
            t: 0,
            bindings,
            n: 0,
        }
    }

    /// An arena op from a binding, which must succeed.
    fn ok(&mut self, binding: &str, op: &str, args: Value) -> Value {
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
        assert!(res["error"].is_null(), "{op}: {res}");
        res["ok"].clone()
    }

    /// `binding`'s player asks for (and, within the limits, gets) `name`.
    fn own(&mut self, binding: &str, name: &str) {
        self.ok(
            binding,
            "request_arena",
            json!({"name": name, "pitch": "a place to duel"}),
        );
    }

    /// `owner`'s binding names `player` a co-moderator of `name`.
    fn comod(&mut self, owner: &str, name: &str, player: &str) {
        self.ok(
            owner,
            "add_arena_comod",
            json!({"name": name, "player": player}),
        );
    }

    /// Whether `player` has `cap` in arenas named `arena`, with nobody on.
    fn may(&mut self, player: &str, arena: &str, cap: &str) -> bool {
        let cm = self.zone.iface::<dyn Capabilities>().expect("capman");
        cm.has_capability_by_name_in_arena(&mut self.zone, player, arena, cap)
    }

    fn tick(&mut self) {
        self.t += 1;
        self.zone.set_now(Ticks(self.t));
        oss_server::timers::run_due(&mut self.zone);
        self.lo.collect(&mut self.zone);
    }

    /// A logged-in, authenticated player in `arena`, their groups worked
    /// out there.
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
        if let Some(pl) = self.zone.players.get_mut(p) {
            pl.authenticated = true;
        }
        oss_server::modules::capman::regroup(&mut self.zone, p);
        p
    }

    fn group(&self, p: PlayerId) -> String {
        let g = self.zone.iface::<dyn Groups>().expect("groupman");
        g.group(&self.zone, p)
    }

    fn has(&mut self, p: PlayerId, cap: &str) -> bool {
        let cm = self.zone.iface::<dyn Capabilities>().expect("capman");
        cm.has_capability(&mut self.zone, p, cap)
    }

    fn has_in(&mut self, p: PlayerId, arena: &str, cap: &str) -> bool {
        let a = self.zone.arenas.find(arena).expect("arena");
        let cm = self.zone.iface::<dyn Capabilities>().expect("capman");
        cm.has_capability_in_arena(&mut self.zone, p, a, cap)
    }

    /// A command sent privately from `by` to `to`.
    fn command(&mut self, by: PlayerId, to: PlayerId, line: &str) {
        cmdman::command(&mut self.zone, by, line, Target::Player(to));
        self.tick();
    }

    /// The chat texts sent to `p` since last asked.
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

    fn staff_list(&self) -> String {
        std::fs::read_to_string(self.dir.join("conf/staff.conf")).unwrap_or_default()
    }
}

#[test]
fn a_zone_sysop_who_owns_an_arena_keeps_sysop_and_gets_the_owners_caps() {
    let mut t = T::new(false, "");
    t.own("b_op", "duel");
    assert!(t.may("Zone Op", "duel", "seemodchat"));
    assert!(t.may("Zone Op", "duel", "cmd_owner_thing"));
    let op = t.join("Zone Op", "duel");
    assert_eq!(t.group(op), "sysop");
    for cap in ["seemodchat", "sendmodchat", "cmd_owner_thing"] {
        assert!(t.has(op, cap), "{cap}");
        assert!(t.has_in(op, "duel", cap), "{cap} in the arena");
    }
}

#[test]
fn a_zone_sysop_who_co_moderates_an_arena_keeps_sysop_and_gets_the_comods_caps() {
    let mut t = T::new(false, "");
    t.own("b_alice", "duel");
    t.comod("b_alice", "duel", "Zone Op");
    assert!(t.may("Zone Op", "duel", "seemodchat"));
    assert!(t.may("Zone Op", "duel", "cmd_comod_thing"));
    let op = t.join("Zone Op", "duel");
    assert_eq!(t.group(op), "sysop");
    assert!(t.has(op, "seemodchat"));
    assert!(t.has(op, "cmd_comod_thing"));
}

#[test]
fn a_plain_owner_still_gets_the_owner_group() {
    let mut t = T::new(false, "");
    t.own("b_alice", "duel");
    assert!(t.may("Alice", "duel", "cmd_owner_thing"));
    assert!(!t.may("Alice", "duel", "seemodchat"));
    let alice = t.join("Alice", "duel");
    assert_eq!(t.group(alice), "arenaowner");
    assert!(t.has(alice, "cmd_owner_thing"));
    assert!(t.has_in(alice, "duel", "cmd_owner_thing"));
    // and nothing outside it
    assert!(!t.may("Alice", "elsewhere", "cmd_owner_thing"));
}

#[test]
fn a_zone_group_that_does_not_outrank_the_owner_group_adds_to_it() {
    let mut t = T::new(false, "");
    t.own("b_handy", "duel");
    // both groups' caps in the arena, reported as the owner
    assert!(t.may("Handy", "duel", "cmd_owner_thing"));
    assert!(t.may("Handy", "duel", "cmd_helper_thing"));
    let handy = t.join("Handy", "duel");
    assert_eq!(t.group(handy), "arenaowner");
    assert!(t.has(handy, "cmd_helper_thing"));
    // their zone-wide group alone everywhere else
    assert!(t.may("Handy", "elsewhere", "cmd_helper_thing"));
    assert!(!t.may("Handy", "elsewhere", "cmd_owner_thing"));
}

#[test]
fn a_staff_list_line_for_the_arena_no_longer_hides_the_record() {
    // the staff list makes the owner a mod there, and another line demotes
    // a zone sysop there: each only adds
    let mut t = T::new(false, "[duel]\nalice = mod\nzone op = default\n");
    t.own("b_alice", "duel");
    assert!(t.may("Alice", "duel", "cmd_owner_thing"), "the record's");
    assert!(t.may("Alice", "duel", "cmd_mod_thing"), "the line's");
    let alice = t.join("Alice", "duel");
    // a mod doesn't rank as high as an owner
    assert_eq!(t.group(alice), "arenaowner");
    let op = t.join("Zone Op", "duel");
    assert_eq!(t.group(op), "sysop");
    assert!(t.has(op, "seemodchat"), "a lower line takes nothing away");
}

#[test]
fn a_temporary_group_replaces_them_all() {
    let mut t = T::new(false, "");
    t.own("b_alice", "duel");
    let op = t.join("Zone Op", "duel");
    let alice = t.join("Alice", "duel");
    t.command(op, alice, "setgroup -t default");
    assert_eq!(t.group(alice), "default");
    assert!(!t.has(alice, "cmd_owner_thing"));
}

/// The groups the shipped groupdef gives each kind of zone staff in an
/// arena they own or co-moderate, and the capabilities they keep there.
#[test]
fn with_the_shipped_groupdef_zone_staff_keep_their_caps_where_they_own_or_co_moderate() {
    for (binding, name, owner_group, comod_group) in [
        ("b_mod", "Moddy", "arenaowner", "mod"),
        ("b_smod", "Smoddy", "smod", "smod"),
        ("b_op", "Zone Op", "sysop", "sysop"),
    ] {
        let mut t = T::new(true, "");
        t.own(binding, "duel");
        t.own("b_alice", "races");
        t.comod("b_alice", "races", name);
        for (arena, reported) in [("duel", owner_group), ("races", comod_group)] {
            for cap in ["seemodchat", "sendmodchat", "managebots", "cmd_ownerset"] {
                assert!(t.may(name, arena, cap), "{name} in {arena}: {cap}");
            }
            let p = t.join(name, arena);
            assert_eq!(t.group(p), reported, "{name} in {arena}");
            for cap in ["seemodchat", "managebots", "cmd_ownerset"] {
                assert!(t.has(p, cap), "{name} on in {arena}: {cap}");
            }
        }
    }
}

#[test]
fn with_the_shipped_groupdef_a_mod_cannot_take_an_owners_group() {
    let mut t = T::new(true, "");
    t.own("b_alice", "duel");
    let moddy = t.join("Moddy", "duel");
    let alice = t.join("Alice", "duel");
    assert_eq!(t.group(moddy), "mod");
    assert_eq!(t.group(alice), "arenaowner");
    // the commands themselves are open to every player: rank decides
    assert!(t.has(moddy, "privcmd_setgroup"));
    assert!(t.has(moddy, "privcmd_rmgroup"));
    let before = t.staff_list();
    t.command(moddy, alice, "setgroup default");
    t.command(moddy, alice, "rmgroup");
    assert_eq!(t.group(alice), "arenaowner");
    assert!(t.has(alice, "cmd_ownerset"));
    assert_eq!(t.staff_list(), before, "nothing written to the staff list");
    // an smod outranks an owner
    let smoddy = t.join("Smoddy", "duel");
    let cm = t.zone.iface::<dyn Capabilities>().expect("capman");
    assert!(cm.higher_than(&mut t.zone, smoddy, alice));
    let cm = t.zone.iface::<dyn Capabilities>().expect("capman");
    assert!(!cm.higher_than(&mut t.zone, moddy, alice));
}

#[test]
fn rmgroup_takes_only_the_reported_group_and_says_what_is_left() {
    // a zone helper whom the staff list makes a mod in one arena: reported
    // as the mod there, since a helper outranks nobody
    let mut t = T::new(false, "[elsewhere]\nhandy = mod\n");
    let op = t.join("Zone Op", "elsewhere");
    let handy = t.join("Handy", "elsewhere");
    assert_eq!(t.group(handy), "mod");
    t.texts(op);
    t.command(op, handy, "rmgroup");
    assert_eq!(t.group(handy), "helper");
    assert!(
        t.has(handy, "cmd_helper_thing"),
        "the zone-wide group stays"
    );
    assert!(!t.has(handy, "cmd_mod_thing"));
    let said = t.texts(op).join("\n");
    assert!(said.contains("Removed group mod from Handy"), "{said}");
    assert!(said.contains("still count: helper"), "{said}");
    let staff = t.staff_list();
    assert!(staff.contains("handy = helper"), "{staff}");
}

#[test]
fn rmgroup_removes_a_staff_list_owner_line_for_good_and_says_so() {
    // a legacy staff.conf line naming the record's group, with no record:
    // ?rmgroup writes it away, so the reply says "Removed", not "Dropped"
    let mut t = T::new(false, "[elsewhere]\nhandy = arenaowner\n");
    let op = t.join("Zone Op", "elsewhere");
    let handy = t.join("Handy", "elsewhere");
    assert_eq!(t.group(handy), "arenaowner");
    t.texts(op);
    t.command(op, handy, "rmgroup");
    let said = t.texts(op).join("\n");
    assert!(
        said.contains("Removed group arenaowner from Handy"),
        "{said}"
    );
    assert!(!said.contains("Dropped"), "{said}");
    let staff = t.staff_list();
    assert!(
        staff.contains("elsewhere:Handy = default"),
        "written: {staff}"
    );
    assert!(!t.has(handy, "cmd_owner_thing"));
}

#[test]
fn a_permanent_setgroup_replaces_only_the_group_from_its_own_source() {
    let mut t = T::new(false, "");
    let op = t.join("Zone Op", "elsewhere");
    let handy = t.join("Handy", "elsewhere");
    // for the arena: the zone-wide helper stays and counts
    t.texts(op);
    t.command(op, handy, "setgroup mod");
    assert_eq!(t.group(handy), "mod");
    assert!(t.has(handy, "cmd_mod_thing"));
    assert!(t.has(handy, "cmd_helper_thing"));
    let said = t.texts(op).join("\n");
    assert!(
        said.contains("Their other groups still count: helper"),
        "{said}"
    );
    // zone-wide: the helper goes, the arena's mod stays
    t.command(op, handy, "setgroup -a mod");
    assert_eq!(t.group(handy), "mod");
    assert!(!t.has(handy, "cmd_helper_thing"));
    assert!(t.has(handy, "cmd_mod_thing"));
}

#[test]
fn only_a_player_who_outranks_every_group_of_theirs_may_change_their_groups() {
    // Taryn's groups don't line up: their zone-wide g outranks the owner
    // group but not their staff-list l, and l outranks nothing, so they are
    // reported as the owner although g outranks it
    let mut t = T::new(false, "[duel]\ntaryn = l\n");
    t.own("b_taryn", "duel");
    let taryn = t.join("Taryn", "duel");
    assert_eq!(t.group(taryn), "arenaowner");
    let ace = t.join("Ace", "duel");
    let before = t.staff_list();
    let cm = t.zone.iface::<dyn Capabilities>().expect("capman");
    assert!(
        !cm.higher_than(&mut t.zone, ace, taryn),
        "ace outranks the reported group but not l"
    );
    t.command(ace, taryn, "rmgroup");
    t.command(ace, taryn, "setgroup default");
    assert_eq!(t.group(taryn), "arenaowner");
    assert!(t.has(taryn, "cmd_owner_thing"));
    assert_eq!(t.staff_list(), before, "nothing written");
    // one who outranks all three may
    let boss = t.join("Boss", "duel");
    let cm = t.zone.iface::<dyn Capabilities>().expect("capman");
    assert!(cm.higher_than(&mut t.zone, boss, taryn));
    t.texts(boss);
    t.command(boss, taryn, "rmgroup");
    let said = t.texts(boss).join("\n");
    assert!(
        said.contains(
            "Dropped group arenaowner for Taryn until they next enter the arena (the arena's record gives it)"
        ),
        "{said}"
    );
    assert!(said.contains("still count: g, l"), "{said}");
}

/// The in-game record grant (oss-server#502, #509): the owner of an
/// `active` record has every `arena_*` capability and a co-moderator the
/// three `mod` ones, though `arenaowner` and `arenacomod` here have none;
/// no one else has them, and they have none elsewhere. By name, for the
/// arenas of the record's base name; in the game, in a numbered copy too.
#[test]
fn the_record_grants_its_arena_capabilities_by_name_and_in_a_numbered_copy() {
    let mut t = T::new(false, "");
    t.own("b_alice", "duel");
    t.comod("b_alice", "duel", "Taryn");
    let grants = [
        ("Alice", "arena_scripts", true),
        ("Alice", "arena_controls", true),
        ("Taryn", "arena_controls", true),
        ("Taryn", "arena_scripts", false),
        ("Handy", "arena_controls", false),
        ("Handy", "arena_scripts", false),
    ];
    for (name, cap, want) in grants {
        assert_eq!(t.may(name, "duel", cap), want, "{name} {cap} by name");
        assert!(!t.may(name, "elsewhere", cap), "{name} {cap} elsewhere");
    }
    // the same players in duel2, a numbered copy of duel
    let on: Vec<(&str, PlayerId)> = ["Alice", "Taryn", "Handy"]
        .into_iter()
        .map(|n| (n, t.join(n, "duel2")))
        .collect();
    for (name, cap, want) in grants {
        let p = on.iter().find(|(n, _)| *n == name).expect("on").1;
        assert_eq!(t.has(p, cap), want, "{name} {cap} in duel2");
        assert_eq!(t.has_in(p, "duel2", cap), want, "{name} {cap} in duel2");
    }
}

/// `?rmgroup` on an owner takes the record's group, not the grant: it goes
/// with the player while the record makes them owner.
#[test]
fn rmgroup_on_an_owner_leaves_the_record_grant() {
    let mut t = T::new(false, "");
    t.own("b_alice", "duel");
    let op = t.join("Zone Op", "duel");
    let alice = t.join("Alice", "duel");
    assert_eq!(t.group(alice), "arenaowner");
    t.command(op, alice, "rmgroup");
    assert_eq!(t.group(alice), "default", "the record's group is gone");
    assert!(!t.has(alice, "cmd_owner_thing"));
    assert!(t.has(alice, "arena_scripts"), "the grant stays");
    assert!(t.has_in(alice, "duel", "arena_scripts"));
    assert!(t.may("Alice", "duel", "arena_scripts"));
}

/// The grant ends with the owner's place in the record: when it is
/// transferred to another owner, who has it then, and when it is
/// suspended, for the owner and the co-moderators alike.
#[test]
fn the_record_grant_ends_on_transfer_and_on_suspension() {
    let mut t = T::new(false, "");
    t.own("b_alice", "duel");
    t.comod("b_alice", "duel", "Taryn");
    let alice = t.join("Alice", "duel");
    assert!(t.has(alice, "arena_scripts"));
    t.ok(
        "b_op",
        "transfer_arena",
        json!({"name": "duel", "to": "Handy"}),
    );
    assert!(!t.has(alice, "arena_scripts"), "transferred away");
    assert!(!t.has_in(alice, "duel", "arena_controls"));
    assert!(!t.may("Alice", "duel", "arena_scripts"));
    assert!(t.may("Handy", "duel", "arena_scripts"), "the new owner's");
    let handy = t.join("Handy", "duel");
    assert!(t.has(handy, "arena_scripts"));
    // a transfer clears the co-moderators: the new owner names one again
    assert!(!t.may("Taryn", "duel", "arena_controls"), "cleared");
    t.comod("b_handy", "duel", "Taryn");
    assert!(t.may("Taryn", "duel", "arena_controls"), "named again");
    t.ok(
        "b_op",
        "suspend_arena",
        json!({"name": "duel", "reason": "a rude map"}),
    );
    assert!(!t.has(handy, "arena_scripts"), "suspended");
    assert!(!t.may("Handy", "duel", "arena_scripts"));
    assert!(
        !t.may("Taryn", "duel", "arena_controls"),
        "the co-mod's too"
    );
}
