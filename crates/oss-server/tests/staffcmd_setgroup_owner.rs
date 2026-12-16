//! `?setgroup` and the owner groups (oss-server#335): where the zone runs owned arenas, the groups
//! `arenaowner` and `arenacomod` come from the ownership book, so `?setgroup` refuses them and
//! points to `?arenaowner`, and the staff list doesn't change. Other groups are set as before, and a
//! zone without owned arenas sets them like any group.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::wire::FixedStr;
use oss_server::commands::Target;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::capman::Groups;
use oss_server::modules::cmdman;
use oss_server::modules::core as core_mod;
use oss_server::modules::staffcmd;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A sysop who may hand out every group here, by caps alone.
const GROUPS: &[u8] = b"[default]\ncmd_go\n[arenaowner]\ncmd_go\n[arenacomod]\ncmd_go\n[mod]\ncmd_go\n\
[sysop]\ncmd_go\nprivcmd_setgroup\nhigher_than_default\nhigher_than_mod\nhigher_than_arenaowner\nhigher_than_arenacomod\n";

const STAFF: &[u8] = b"[(global)]\nzone op = sysop\n";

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
    fn new(owned_arenas: bool) -> T {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("setgroup-owner-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write(
            &dir,
            "conf/global.conf",
            b"[Directory]\nName = Invented Zone\n",
        );
        write(&dir, "conf/groupdef.conf", GROUPS);
        write(&dir, "conf/staff.conf", STAFF);
        write(
            &dir,
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        );
        write(&dir, "arenas/(default)/arena.conf", b"[Lua]\nModules =\n");
        write(&dir, "arenas/base/arena.conf", b"[Lua]\nModules =\n");
        let extra: &[&str] = if owned_arenas { &["arenaown"] } else { &[] };
        let zone = ServerBuilder::new(&dir)
            .modules(DEFAULT_MODULES.iter().copied().chain(extra.iter().copied()))
            .build_zone()
            .expect("zone");
        T {
            zone,
            dir,
            lo: Loopback::default(),
            t: 0,
        }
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
        if let Some(pl) = self.zone.players.get_mut(p) {
            pl.authenticated = true;
        }
        oss_server::modules::capman::regroup(&mut self.zone, p);
        p
    }

    /// `?setgroup` sent privately from `by` to `to`.
    fn setgroup(&mut self, by: PlayerId, to: PlayerId, params: &str) {
        cmdman::command(
            &mut self.zone,
            by,
            &format!("setgroup {params}"),
            Target::Player(to),
        );
        self.tick();
    }

    fn group(&self, p: PlayerId) -> String {
        let g = self.zone.iface::<dyn Groups>().expect("groups");
        g.group(&self.zone, p)
    }

    fn staff_list(&self) -> String {
        std::fs::read_to_string(self.dir.join("conf/staff.conf")).unwrap_or_default()
    }
}

#[test]
fn the_refusal_names_the_way_to_give_each_group() {
    let t = T::new(true);
    let owner = staffcmd::owner_group_refusal(&t.zone, "ArenaOwner").expect("refused");
    assert!(owner.contains("?arenaowner <arena> <player>"), "{owner}");
    let comod = staffcmd::owner_group_refusal(&t.zone, "arenacomod").expect("refused");
    assert!(comod.contains("names its co-moderators"), "{comod}");
    assert_eq!(staffcmd::owner_group_refusal(&t.zone, "mod"), None);
    let plain = T::new(false);
    assert_eq!(
        staffcmd::owner_group_refusal(&plain.zone, "arenaowner"),
        None,
        "without owned arenas the groups are ordinary"
    );
}

#[test]
fn setgroup_refuses_the_owner_groups_where_arenas_are_owned() {
    let mut t = T::new(true);
    let op = t.join("Zone Op", "base");
    let kite = t.join("Kite", "base");
    assert_eq!(t.group(op), "sysop");
    assert_eq!(t.group(kite), "default");
    let before = t.staff_list();
    for params in ["arenaowner", "arenacomod", "-t arenaowner", "-a arenacomod"] {
        t.setgroup(op, kite, params);
        assert_eq!(t.group(kite), "default", "{params}: refused");
    }
    assert_eq!(t.staff_list(), before, "nothing written to the staff list");
    // other groups are set as before
    t.setgroup(op, kite, "mod");
    assert_eq!(t.group(kite), "mod");
    assert_ne!(t.staff_list(), before, "a permanent group is written");
}

#[test]
fn setgroup_gives_them_like_any_group_without_owned_arenas() {
    let mut t = T::new(false);
    let op = t.join("Zone Op", "base");
    let kite = t.join("Kite", "base");
    t.setgroup(op, kite, "-t arenaowner");
    assert_eq!(t.group(kite), "arenaowner");
}
