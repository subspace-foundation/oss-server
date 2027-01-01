//! `?setgroup` and `?rmgroup` by the staff model (oss-server#707): a group
//! from one arena's section of the staff list covers that arena only. So
//! staff whose group comes from there may give and take away groups for
//! their own arena, as before, but a group that counts zone-wide (`-a`,
//! written to the zone-wide section) or for the session (`-t`) needs the
//! capability in a zone-wide group, as `?ownerscripts` does. With the
//! example zone's groupdef.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::s2c::{self, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::commands::Target;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::capman::{self, Capabilities, Groups};
use oss_server::modules::cmdman;
use oss_server::modules::core as core_mod;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// Zone-wide: an smod and a mod. In `duel` alone: an smod and a mod. Mira
/// is a mod zone-wide and an smod in `duel`. In `other` alone: a mod and an
/// smod.
const STAFF: &str = "[(global)]\nzed = smod\nmoddy = mod\nmira = mod\n\
[duel]\nartie = smod\narnie = mod\nmira = smod\n\
[other]\nolly = mod\notto = smod\n";

const ZONE_ONLY: &str = "An arena's staff give groups for their own arena only.";
const RM_ZONE_ONLY: &str = "An arena's staff remove their own arena's groups only.";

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
    fn new() -> T {
        T::with(false)
    }

    /// With `remote`, the mod group (and so smod) also has
    /// `rprivcmd_setgroup` and `rprivcmd_rmgroup`, which the shipped ones
    /// lack: a zone that lets its staff use them on players in other arenas.
    fn with(remote: bool) -> T {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("staff-scope-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = |p: &str, data: &[u8]| write(&dir, p, data);
        w(
            "conf/global.conf",
            b"[Directory]\nName = Invented Zone\n[Arenas]\n",
        );
        let conf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../zone/conf");
        w(
            "conf/groupdef.conf",
            &std::fs::read(conf.join("groupdef.conf")).expect("groupdef.conf"),
        );
        for e in std::fs::read_dir(conf.join("groupdef.dir")).expect("groupdef.dir") {
            let e = e.expect("entry");
            let name = e.file_name().to_string_lossy().into_owned();
            let mut data = std::fs::read(e.path()).expect("group");
            if remote && name == "mod" {
                data.extend_from_slice(b"\nrprivcmd_setgroup\nrprivcmd_rmgroup\n");
            }
            w(&format!("conf/groupdef.dir/{name}"), &data);
        }
        w("conf/staff.conf", STAFF.as_bytes());
        w(
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        );
        w("arenas/(default)/arena.conf", b"[Lua]\nModules =\n");
        w(
            "arena-templates/default/arena.conf",
            b"; the default template\n[Lua]\nModules =\n",
        );
        let zone = ServerBuilder::new(&dir)
            .modules(DEFAULT_MODULES.iter().copied())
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

    /// A logged-in, authenticated player in `duel`, their groups worked out
    /// there.
    fn join(&mut self, name: &str) -> PlayerId {
        self.join_in(name, Some("duel"))
    }

    /// A logged-in, authenticated player in `arena`, or in none yet, their
    /// groups worked out there.
    fn join_in(&mut self, name: &str, arena: Option<&str>) -> PlayerId {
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
        if let Some(arena) = arena {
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
        if let Some(pl) = self.zone.players.get_mut(p) {
            pl.authenticated = true;
        }
        oss_server::modules::capman::regroup(&mut self.zone, p);
        self.texts(p);
        p
    }

    fn group(&self, p: PlayerId) -> String {
        let g = self.zone.iface::<dyn Groups>().expect("groupman");
        g.group(&self.zone, p)
    }

    fn groups(&self, p: PlayerId) -> Vec<String> {
        let g = self.zone.iface::<dyn Groups>().expect("groupman");
        g.groups(&self.zone, p)
    }

    fn has(&mut self, p: PlayerId, cap: &str) -> bool {
        let cm = self.zone.iface::<dyn Capabilities>().expect("capman");
        cm.has_capability(&mut self.zone, p, cap)
    }

    /// A command sent privately from `by` to `to`; what `by` was told.
    fn command(&mut self, by: PlayerId, to: PlayerId, line: &str) -> String {
        self.texts(by);
        cmdman::command(&mut self.zone, by, line, Target::Player(to));
        self.tick();
        self.texts(by).join("\n")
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
fn an_arena_smod_has_the_rights_in_their_arena_but_not_zone_wide() {
    // the set-up the rest rely on: Artie's smod comes from duel's section
    let mut t = T::new();
    let artie = t.join("Artie");
    assert_eq!(t.group(artie), "smod");
    assert!(t.has(artie, "higher_than_mod"));
    assert!(t.has(artie, "privcmd_setgroup"));
    assert!(t.has(artie, "privcmd_rmgroup"));
}

#[test]
fn an_arena_smod_cannot_give_a_zone_wide_group() {
    let mut t = T::new();
    let artie = t.join("Artie");
    let alice = t.join("Alice");
    let before = t.staff_list();
    let said = t.command(artie, alice, "setgroup -a mod");
    assert!(said.contains(ZONE_ONLY), "{said}");
    assert_eq!(t.group(alice), "default");
    assert!(!t.has(alice, "higher_than_default"));
    assert_eq!(t.staff_list(), before, "nothing written");
}

#[test]
fn an_arena_smod_cannot_give_a_session_group() {
    let mut t = T::new();
    let artie = t.join("Artie");
    let alice = t.join("Alice");
    let said = t.command(artie, alice, "setgroup -t mod");
    assert!(said.contains(ZONE_ONLY), "{said}");
    assert_eq!(t.group(alice), "default");
    assert!(!t.has(alice, "higher_than_default"));
}

#[test]
fn an_arena_smod_cannot_remove_a_zone_wide_mods_group() {
    let mut t = T::new();
    let artie = t.join("Artie");
    let moddy = t.join("Moddy");
    assert_eq!(t.group(moddy), "mod");
    let before = t.staff_list();
    let said = t.command(artie, moddy, "rmgroup");
    assert!(said.contains(RM_ZONE_ONLY), "{said}");
    assert_eq!(t.group(moddy), "mod");
    assert!(t.has(moddy, "higher_than_default"));
    assert_eq!(t.staff_list(), before, "nothing written");
}

#[test]
fn an_arena_smod_cannot_touch_a_session_group() {
    // a permanent group replaces a session group whole, and taking the
    // session group away reaches past the arena too
    let mut t = T::new();
    let zed = t.join("Zed");
    let artie = t.join("Artie");
    let alice = t.join("Alice");
    let said = t.command(zed, alice, "setgroup -t mod");
    assert!(said.contains("Alice assigned to group mod"), "{said}");
    let said = t.command(artie, alice, "setgroup default");
    assert!(said.contains(ZONE_ONLY), "{said}");
    assert_eq!(t.group(alice), "mod");
    let said = t.command(artie, alice, "rmgroup");
    assert!(said.contains(RM_ZONE_ONLY), "{said}");
    assert_eq!(t.group(alice), "mod");
}

#[test]
fn a_zone_wide_group_must_outrank_the_groups_a_zone_wide_form_replaces() {
    // Mira's arena smod outranks Moddy's mod, and their zone-wide mod
    // outranks default, but nothing zone-wide of theirs outranks mod: they
    // may not put a zone-wide mod in default zone-wide or for the session
    let mut t = T::new();
    let mira = t.join("Mira");
    let moddy = t.join("Moddy");
    let cm = t.zone.iface::<dyn Capabilities>().expect("capman");
    assert!(cm.higher_than(&mut t.zone, mira, moddy));
    let before = t.staff_list();
    for line in ["setgroup -a default", "setgroup -t default"] {
        let said = t.command(mira, moddy, line);
        assert!(said.contains(ZONE_ONLY), "{line}: {said}");
        assert_eq!(t.group(moddy), "mod", "{line}");
    }
    assert_eq!(t.staff_list(), before, "nothing written");
    // a group for duel is theirs to give
    let said = t.command(mira, moddy, "setgroup default");
    assert!(said.contains("Moddy assigned to group default"), "{said}");
    assert_eq!(capman::zone_group_of(&mut t.zone, "Moddy"), "mod");
}

#[test]
fn an_arena_smod_still_gives_and_takes_away_their_arenas_groups() {
    let mut t = T::new();
    let artie = t.join("Artie");
    let alice = t.join("Alice");
    let said = t.command(artie, alice, "setgroup mod");
    assert!(said.contains("Alice assigned to group mod"), "{said}");
    assert_eq!(t.group(alice), "mod");
    assert_eq!(
        capman::staff_group_of(&mut t.zone, "Alice", "duel").as_deref(),
        Some("mod")
    );
    assert_eq!(capman::zone_group_of(&mut t.zone, "Alice"), "default");
    let said = t.command(artie, alice, "rmgroup");
    assert!(said.contains("Removed group mod from Alice"), "{said}");
    assert_eq!(t.group(alice), "default");
    // and an arena-only mod's group, which their own section gives
    let arnie = t.join("Arnie");
    assert_eq!(t.group(arnie), "mod");
    let said = t.command(artie, arnie, "rmgroup");
    assert!(said.contains("Removed group mod from Arnie"), "{said}");
    assert_eq!(t.group(arnie), "default");
}

#[test]
fn an_arena_smod_may_give_a_zone_wide_mod_an_arena_group() {
    // the zone-wide mod stays; the arena's section gets the new line
    let mut t = T::new();
    let artie = t.join("Artie");
    let moddy = t.join("Moddy");
    let said = t.command(artie, moddy, "setgroup default");
    assert!(said.contains("Moddy assigned to group default"), "{said}");
    assert!(t.groups(moddy).contains(&"mod".to_owned()));
    assert!(t.has(moddy, "higher_than_default"));
}

#[test]
fn a_zone_wide_smod_still_gives_and_takes_away_zone_wide_groups() {
    let mut t = T::new();
    let zed = t.join("Zed");
    let alice = t.join("Alice");
    let said = t.command(zed, alice, "setgroup -a mod");
    assert!(said.contains("Alice assigned to group mod"), "{said}");
    assert_eq!(t.group(alice), "mod");
    assert_eq!(capman::zone_group_of(&mut t.zone, "Alice"), "mod");
    let said = t.command(zed, alice, "rmgroup");
    assert!(said.contains("Removed group mod from Alice"), "{said}");
    assert_eq!(t.group(alice), "default");
    let said = t.command(zed, alice, "setgroup -t mod");
    assert!(said.contains("Alice assigned to group mod"), "{said}");
    assert_eq!(t.group(alice), "mod");
    let said = t.command(zed, alice, "rmgroup");
    assert!(said.contains("Removed group mod from Alice"), "{said}");
    assert_eq!(t.group(alice), "default");
    let moddy = t.join("Moddy");
    let said = t.command(zed, moddy, "rmgroup");
    assert!(said.contains("Removed group mod from Moddy"), "{said}");
    assert_eq!(t.group(moddy), "default");
}

#[test]
fn a_group_for_a_player_in_no_arena_is_a_session_group_and_needs_a_zone_wide_one() {
    // with no arena to write, ?setgroup sets a group for the session; the
    // zone lets smods use it on players elsewhere (rprivcmd_setgroup)
    let mut t = T::with(true);
    let artie = t.join("Artie");
    let zed = t.join("Zed");
    let nova = t.join_in("Nova", None);
    let before = t.staff_list();
    let said = t.command(artie, nova, "setgroup mod");
    assert!(said.contains(ZONE_ONLY), "{said}");
    assert_eq!(t.group(nova), "default");
    let said = t.command(zed, nova, "setgroup mod");
    assert!(said.contains("Nova assigned to group mod"), "{said}");
    assert_eq!(t.group(nova), "mod");
    assert_eq!(t.staff_list(), before, "a session group writes nothing");
}

#[test]
fn rights_over_a_player_in_another_arena_are_judged_there() {
    // the zone lets mods use ?setgroup and ?rmgroup on players in other
    // arenas (rprivcmd_*). Mira, in duel, is a mod zone-wide and an smod in
    // duel only: in other they have the command but don't outrank a mod.
    // Otto is an smod in other only
    let mut t = T::with(true);
    let mira = t.join("Mira");
    let otto = t.join("Otto");
    let alice = t.join_in("Alice", Some("other"));
    let olly = t.join_in("Olly", Some("other"));
    assert_eq!(t.group(olly), "mod");
    let before = t.staff_list();
    let said = t.command(mira, alice, "setgroup mod");
    assert!(
        said.contains("You don't have permission to give people that group."),
        "{said}"
    );
    assert_eq!(t.group(alice), "default");
    let said = t.command(mira, olly, "rmgroup");
    assert!(
        said.contains("You don't have permission to remove that player's group."),
        "{said}"
    );
    assert_eq!(t.group(olly), "mod");
    assert_eq!(t.staff_list(), before, "nothing written");
    // other's own smod may, from duel, where they have no group; the
    // smod there gives them the command too
    assert_eq!(t.group(otto), "default");
    let said = t.command(otto, alice, "setgroup mod");
    assert!(said.contains("Alice assigned to group mod"), "{said}");
    assert_eq!(
        capman::staff_group_of(&mut t.zone, "Alice", "other").as_deref(),
        Some("mod")
    );
    let said = t.command(otto, olly, "rmgroup");
    assert!(said.contains("Removed group mod from Olly"), "{said}");
}
