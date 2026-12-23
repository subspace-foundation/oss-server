//! A player's group in an arena is the higher of their zone-wide group and
//! their arena group (oss-server#483): a zone sysop who owns or co-moderates
//! an arena keeps sysop there, a plain owner still gets `arenaowner`, and a
//! zone-wide group that doesn't outrank the owner groups gives way to them.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown;
use oss_server::modules::capman::{Capabilities, Groups};
use oss_server::modules::core as core_mod;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// Sysops outrank the owner groups; the zone's helpers (`helper`) don't.
const GROUPS: &[u8] = b"[default]\ncmd_go\n\
[arenaowner]\ncmd_go\ncmd_owner_thing\n\
[arenacomod]\ncmd_go\ncmd_comod_thing\n\
[helper]\ncmd_go\ncmd_helper_thing\nhigher_than_default\n\
[sysop]\ncmd_go\nseemodchat\nsendmodchat\nzonelink_arenas\n\
higher_than_default\nhigher_than_helper\nhigher_than_arenaowner\nhigher_than_arenacomod\n";

const STAFF: &[u8] = b"[(global)]\nzone op = sysop\nhandy = helper\n";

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
    fn new() -> T {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("capman-prec-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = |p: &str, data: &[u8]| write(&dir, p, data);
        w(
            "conf/global.conf",
            b"[Directory]\nName = Invented Zone\n[Arenas]\n",
        );
        w("conf/groupdef.conf", GROUPS);
        w("conf/staff.conf", STAFF);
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
            ("b_alice", "Alice"),
            ("b_handy", "Handy"),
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

    /// A logged-in, authenticated player in `arena`, their group worked out
    /// there.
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
}

#[test]
fn a_zone_sysop_who_owns_an_arena_stays_sysop_there() {
    let mut t = T::new();
    t.own("b_op", "duel");
    assert!(t.may("Zone Op", "duel", "seemodchat"));
    assert!(t.may("Zone Op", "duel", "zonelink_arenas"));
    let op = t.join("Zone Op", "duel");
    assert_eq!(t.group(op), "sysop");
    assert!(t.has(op, "seemodchat"));
    assert!(t.has(op, "sendmodchat"));
    assert!(t.has_in(op, "duel", "seemodchat"));
}

#[test]
fn a_zone_sysop_who_co_moderates_an_arena_stays_sysop_there() {
    let mut t = T::new();
    t.own("b_alice", "duel");
    t.ok(
        "b_alice",
        "add_arena_comod",
        json!({"name": "duel", "player": "Zone Op"}),
    );
    assert!(t.may("Zone Op", "duel", "seemodchat"));
    let op = t.join("Zone Op", "duel");
    assert_eq!(t.group(op), "sysop");
    assert!(t.has(op, "seemodchat"));
}

#[test]
fn a_plain_owner_still_gets_the_owner_group() {
    let mut t = T::new();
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
fn a_zone_group_that_does_not_outrank_the_owner_group_gives_way_to_it() {
    let mut t = T::new();
    t.own("b_handy", "duel");
    assert!(t.may("Handy", "duel", "cmd_owner_thing"));
    assert!(!t.may("Handy", "duel", "cmd_helper_thing"));
    let handy = t.join("Handy", "duel");
    assert_eq!(t.group(handy), "arenaowner");
    // their zone-wide group everywhere else
    assert!(t.may("Handy", "elsewhere", "cmd_helper_thing"));
}

#[test]
fn the_shipped_groupdef_ranks_zone_staff_above_the_owner_groups() {
    let mod_caps = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../zone/conf/groupdef.dir/mod"),
    )
    .expect("groupdef.dir/mod");
    let lines: Vec<&str> = mod_caps.lines().map(str::trim).collect();
    assert!(lines.contains(&"higher_than_arenaowner"));
    assert!(lines.contains(&"higher_than_arenacomod"));
}
