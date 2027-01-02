//! Owned arenas in a real zone (module `arenaown`, zone-link 0.3.0 and
//! 0.3.1): requests within and past the limits, approve mode, the name
//! rules, the arena made from its template, the owner's group confined to
//! their arena, archive and revive (by staff, by the owner, and by the
//! zone after `ArchiveAfterDays`), suspend with players sent out and kept
//! out, transfer, the log and what is saved, and catching a site up;
//! co-moderators (0.10.0): their group, its limits and what is kept; and
//! arena controls (0.16.0): invite only and hidden arenas, restarts now and
//! later, the greeting and timed messages.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::s2c::{self, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown::{self, ArenaOwn};
use oss_server::modules::capman::Capabilities;
use oss_server::modules::core as core_mod;
use oss_server::modules::zonelink::arenas::{Event, MAX_CATCH_UP};
use oss_server::modules::zonelink::proto::Frame;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId, PlayerStatus};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A zone on disk with `arenas` (extra `[Arenas]` lines) and the module.
struct T {
    zone: Zone,
    dir: PathBuf,
    lo: Loopback,
    t: u64,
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

/// Whether `p` has been disconnected, or is on the way out of the zone.
fn gone(t: &T, p: PlayerId) -> bool {
    t.zone.players.get(p).is_none_or(|x| {
        matches!(
            x.status,
            PlayerStatus::LeavingZone | PlayerStatus::WaitGlobalSync2 | PlayerStatus::TimeWait
        )
    })
}

fn zone_dir(arenas: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("arenaown-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let w = |p: &str, data: &[u8]| write(&dir, p, data);
    w(
        "conf/global.conf",
        format!("[Directory]\nName = Invented Zone\n[Arenas]\n{arenas}\n").as_bytes(),
    );
    w(
        "conf/groupdef.conf",
        b"[default]\ncmd_go\n[arenaowner]\ncmd_go\ncmd_owner_thing\n[arenacomod]\ncmd_go\ncmd_comod_thing\n[sysop]\ncmd_go\nzonelink_arenas\n[mod]\ncmd_go\ncmd_mod_thing\n",
    );
    w(
        "conf/staff.conf",
        b"[(global)]\nzone op = sysop\n[helper]\nhelpful = mod\n",
    );
    // Alice signs in with a password, so the zone gives her her groups
    w(
        "conf/passwd.conf",
        format!(
            "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[users]\nAlice = {}\nCarol = {}\n",
            oss_server::modules::auth_file::hash_password("Alice", "x"),
            oss_server::modules::auth_file::hash_password("Carol", "x")
        )
        .as_bytes(),
    );
    w("arenas/(default)/arena.conf", b"[Lua]\nModules =\n");
    w("arenas/taken/arena.conf", b"[Lua]\nModules =\n");
    w(
        "arena-templates/default/arena.conf",
        b"; the default template\n[Lua]\nModules =\n",
    );
    w(
        "arena-templates/default/notes/readme.txt",
        b"kept as it is\n",
    );
    w(
        "arena-templates/race/arena.conf",
        b"; the race template\n[Lua]\nModules =\n",
    );
    dir
}

impl T {
    fn new(arenas: &str) -> T {
        Self::open(zone_dir(arenas))
    }

    fn open(dir: PathBuf) -> T {
        Self::open_after(dir, &[])
    }

    /// A zone with `first` loaded before `arenaown`.
    fn open_after(dir: PathBuf, first: &[&str]) -> T {
        let modules: Vec<&str> = DEFAULT_MODULES
            .iter()
            .copied()
            .chain(first.iter().copied())
            .chain(["arenaown"])
            .collect();
        let zone = ServerBuilder::new(&dir)
            .modules(modules)
            .build_zone()
            .expect("zone");
        let bindings = [
            ("b_op", "Zone Op"),
            ("b_alice", "Alice"),
            ("b_bob", "Bob"),
            ("b_carol", "Carol"),
            ("b_helpful", "Helpful"),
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
            keep: false,
        }
    }

    /// Loads `arenaperm` and makes the public arenas need `zonelink_arenas`,
    /// a capability only the zone's staff (Zone Op) have.
    fn public_needs_cap(&mut self) {
        self.public_cap_conf();
        oss_server::module::insert(&mut self.zone, "arenaperm").expect("load arenaperm");
    }

    /// Only the setting of [`T::public_needs_cap`]: it takes effect for
    /// public arenas made after it, where `arenaperm` runs.
    fn public_cap_conf(&mut self) {
        write(
            &self.dir,
            "arenas/(public)/arena.conf",
            b"[Lua]\nModules =\n[General]\nNeedCap = zonelink_arenas\n",
        );
    }

    /// Loads `extension` and makes the public arenas require a pack the
    /// zone doesn't have, so nobody can enter them (the arena's required
    /// packs can't be served).
    fn public_needs_packs(&mut self) {
        self.public_packs_conf();
        oss_server::module::insert(&mut self.zone, "extension").expect("load extension");
    }

    /// Only the setting of [`T::public_needs_packs`].
    fn public_packs_conf(&mut self) {
        write(
            &self.dir,
            "arenas/(public)/arena.conf",
            b"[Lua]\nModules =\n[Packs]\nRequired = example.missing-pack 1.0.0\n",
        );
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

    /// The `ok` of an op that must succeed.
    fn ok(&mut self, binding: &str, op: &str, args: Value) -> Value {
        let (res, _) = self.op(binding, op, args);
        assert!(res["error"].is_null(), "{op}: {res}");
        res["ok"].clone()
    }

    /// The error code of an op that must fail, and the error.
    fn err(&mut self, binding: &str, op: &str, args: Value) -> Value {
        let (res, events) = self.op(binding, op, args);
        assert!(events.is_empty(), "a refusal appends nothing");
        assert!(!res["error"].is_null(), "{op}: {res}");
        res["error"].clone()
    }

    fn request(&mut self, binding: &str, name: &str) -> Value {
        self.ok(
            binding,
            "request_arena",
            json!({"name": name, "pitch": "a place to duel"}),
        )
    }

    fn state(&self, name: &str) -> Option<String> {
        let s = self.zone.res.get::<ArenaOwn>().expect("module");
        s.book().records.get(name).map(|r| {
            serde_json::to_value(r.state)
                .expect("state")
                .as_str()
                .expect("s")
                .to_owned()
        })
    }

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

    /// Logs `name` in and sends them to `arena`.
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

    /// Sends `p` to `arena` and stops partway in: once the arena has run
    /// its pre-enter check on them, before they are playing there.
    fn enter_partway(&mut self, p: PlayerId, arena: &str) {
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
        for _ in 0..100 {
            self.tick();
            let entering = self.zone.players.get(p).is_some_and(|x| {
                matches!(
                    x.status,
                    PlayerStatus::WaitArenaSync1 | PlayerStatus::ArenaRespAndCbs
                )
            });
            if entering {
                assert_eq!(self.arena_of(p).as_deref(), Some(arena));
                return;
            }
        }
        panic!("{arena} was never entered");
    }

    /// Whether `p` is playing in an arena: done entering it.
    fn playing(&self, p: PlayerId) -> bool {
        self.zone
            .players
            .get(p)
            .is_some_and(|x| x.status == PlayerStatus::Playing)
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

    /// Sets the time the arena ops read, then runs a second of ticks.
    fn at(&mut self, secs: u64) {
        self.zone.res.insert(arenaown::FixedNow(secs));
        for _ in 0..100 {
            self.tick();
        }
    }

    /// The name of the arena `p` is in.
    fn arena_of(&self, p: PlayerId) -> Option<String> {
        let a = self.zone.players.get(p)?.arena?;
        self.zone.arenas.get(a).map(|a| a.name.clone())
    }
}

fn kinds(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .map(|e| {
            serde_json::to_value(e.kind)
                .expect("kind")
                .as_str()
                .expect("s")
                .to_owned()
        })
        .collect()
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("time")
        .as_secs()
}

#[test]
fn a_request_within_the_limits_is_approved_and_made_from_its_template() {
    let mut t = T::new("Templates = default, race");
    let (res, events) = t.op(
        "b_alice",
        "request_arena",
        json!({"name": "duel-x", "pitch": "a place to duel"}),
    );
    assert_eq!(
        res["ok"]["arena"],
        json!({"name": "duel-x", "owner": "alice", "state": "active", "template": "default",
               "pitch": "a place to duel", "reason": null})
    );
    assert_eq!(kinds(&events), ["requested", "approved", "created"]);
    assert_eq!(events[0].by.as_deref(), Some("alice"));
    assert_eq!(events[1].by, None, "the zone approved it");
    assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2, 3]);
    // the template's files, folders included
    let made = t.dir.join("arenas/duel-x");
    assert_eq!(
        std::fs::read_to_string(made.join("arena.conf")).expect("conf"),
        "; the default template\n[Lua]\nModules =\n"
    );
    assert!(made.join("notes/readme.txt").is_file());
    assert!(
        !t.dir.join("arenas/.duel-x.making").exists(),
        "nothing half-made is left"
    );
    // another template
    let race = t.ok(
        "b_bob",
        "request_arena",
        json!({"name": "racing", "pitch": "laps", "template": "race"}),
    );
    assert_eq!(race["arena"]["template"], "race");
    let conf = std::fs::read_to_string(t.dir.join("arenas/racing/arena.conf")).expect("conf");
    assert!(conf.starts_with("; the race template"), "{conf}");
}

#[test]
fn requests_past_the_limits_are_refused() {
    let mut t = T::new("PerDay = 2");
    t.request("b_alice", "duel");
    let e = t.err(
        "b_alice",
        "request_arena",
        json!({"name": "other", "pitch": "two"}),
    );
    assert_eq!(
        (e["code"].as_str(), e["limit"].as_str()),
        (Some("limit_reached"), Some("per_player"))
    );
    t.request("b_bob", "racing");
    let e = t.err(
        "b_carol",
        "request_arena",
        json!({"name": "third", "pitch": "three"}),
    );
    assert_eq!(
        (e["code"].as_str(), e["limit"].as_str()),
        (Some("limit_reached"), Some("per_day"))
    );
    assert!(!t.dir.join("arenas/third").exists());
}

#[test]
fn in_approve_mode_staff_decide() {
    let mut t = T::new("Mode = approve");
    let r = t.request("b_alice", "duel");
    assert_eq!(r["arena"]["state"], "requested");
    assert!(
        !t.dir.join("arenas/duel").exists(),
        "nothing is made before approval"
    );
    // only staff approve
    assert_eq!(
        t.err("b_alice", "approve_arena", json!({"name": "duel"}))["code"],
        "forbidden"
    );
    let (res, events) = t.op("b_op", "approve_arena", json!({"name": "duel"}));
    assert_eq!(res["ok"]["arena"]["state"], "active");
    assert_eq!(kinds(&events), ["approved", "created"]);
    assert_eq!(events[0].by.as_deref(), Some("zone op"));
    assert!(t.dir.join("arenas/duel/arena.conf").is_file());
    // a decline, then a new request replaces the declined record
    t.request("b_bob", "racing");
    let (res, events) = t.op(
        "b_op",
        "decline_arena",
        json!({"name": "racing", "reason": "too close to an event name"}),
    );
    assert_eq!(res["ok"]["arena"]["reason"], "too close to an event name");
    assert_eq!(
        events[0].reason.as_deref(),
        Some("too close to an event name")
    );
    let again = t.request("b_carol", "racing");
    assert_eq!(again["arena"]["owner"], "carol");
    assert_eq!(again["arena"]["state"], "requested");
    assert_eq!(again["arena"]["reason"], Value::Null);
}

#[test]
fn names_follow_the_rules() {
    let mut t = T::new("Reserved = events");
    for (name, code) in [
        ("duel7", "name_refused"),
        ("duel-", "name_refused"),
        ("du--el", "name_refused"),
        ("7duel", "name_refused"),
        ("adm1n", "name_refused"),
        ("p-ub", "name_refused"),
        ("event5", "name_refused"),
        ("taken", "name_taken"),
        ("t-aken", "name_taken"),
    ] {
        let e = t.err(
            "b_alice",
            "request_arena",
            json!({"name": name, "pitch": "x"}),
        );
        assert_eq!(e["code"], code, "{name}");
    }
    assert_eq!(
        t.err(
            "b_alice",
            "request_arena",
            json!({"name": "has space", "pitch": "x"})
        )["code"],
        "bad_request"
    );
    // upper case is lowered; a look-alike of an owned arena is taken
    assert_eq!(t.request("b_alice", "Duel")["arena"]["name"], "duel");
    assert_eq!(
        t.err(
            "b_bob",
            "request_arena",
            json!({"name": "du-el", "pitch": "x"})
        )["code"],
        "name_taken"
    );
}

#[test]
fn an_owner_has_their_group_in_their_arena_only() {
    let mut t = T::new("");
    t.request("b_alice", "duel");
    t.request("b_helpful", "helper");
    assert!(t.may("Alice", "duel", "cmd_owner_thing"));
    assert!(!t.may("Alice", "taken", "cmd_owner_thing"), "another arena");
    assert!(!t.may("Bob", "duel", "cmd_owner_thing"), "another player");
    assert!(
        !t.may("Alice", "duel", "zonelink_arenas"),
        "never the staff caps"
    );
    let cm = t.zone.iface::<dyn Capabilities>().expect("capman");
    assert!(!cm.has_capability_by_name(&mut t.zone, "Alice", "cmd_owner_thing"));
    // the staff list's group in that arena adds to the record's, and hides
    // nothing (zone-link 0.28.0, oss-server#483)
    assert!(t.may("Helpful", "helper", "cmd_mod_thing"));
    assert!(t.may("Helpful", "helper", "cmd_owner_thing"));
    // a suspended owner has no group there
    t.ok(
        "b_op",
        "suspend_arena",
        json!({"name": "duel", "reason": "a rude map"}),
    );
    assert!(!t.may("Alice", "duel", "cmd_owner_thing"));
    // the group when they are in the arena
    t.ok("b_op", "revive_arena", json!({"name": "duel"}));
    let alice = t.join("Alice", "duel");
    assert_eq!(t.arena_of(alice).as_deref(), Some("duel"));
    let cm = t.zone.iface::<dyn Capabilities>().expect("capman");
    assert!(cm.has_capability(&mut t.zone, alice, "cmd_owner_thing"));
    t.go(alice, "taken");
    let cm = t.zone.iface::<dyn Capabilities>().expect("capman");
    assert!(!cm.has_capability(&mut t.zone, alice, "cmd_owner_thing"));
}

#[test]
fn archive_and_revive() {
    let mut t = T::new("");
    t.request("b_alice", "duel");
    // the owner may not archive, staff may; an occupied arena is not archived
    assert_eq!(
        t.err("b_alice", "archive_arena", json!({"name": "duel"}))["code"],
        "forbidden"
    );
    let bob = t.join("Bob", "duel");
    assert_eq!(
        t.err("b_op", "archive_arena", json!({"name": "duel"}))["code"],
        "occupied"
    );
    t.go(bob, "taken");
    let (res, events) = t.op("b_op", "archive_arena", json!({"name": "duel"}));
    assert_eq!(res["ok"]["arena"]["state"], "archived");
    assert_eq!(kinds(&events), ["archived"]);
    assert!(
        t.dir.join("arenas/duel/arena.conf").is_file(),
        "files are kept"
    );
    // nobody enters an archived arena
    t.go(bob, "duel");
    assert_ne!(t.arena_of(bob).as_deref(), Some("duel"));
    // its owner revives it
    let (res, events) = t.op("b_alice", "revive_arena", json!({"name": "duel"}));
    assert_eq!(res["ok"]["arena"]["state"], "active");
    assert_eq!(events[0].by.as_deref(), Some("alice"));
    t.go(bob, "duel");
    assert_eq!(t.arena_of(bob).as_deref(), Some("duel"));
}

#[test]
fn the_zone_archives_an_arena_nobody_enters() {
    let mut t = T::new("ArchiveAfterDays = 2");
    t.request("b_alice", "duel");
    t.request("b_bob", "racing");
    let (tx, mut rx) = mpsc::unbounded_channel();
    arenaown::subscribe(&mut t.zone, tx, None, false).expect("sub");
    let day = 86_400;
    arenaown::sweep(&mut t.zone, now() + day);
    assert_eq!(t.state("duel").as_deref(), Some("active"), "not yet");
    // someone in racing keeps it open
    let p = t.join("Carol", "racing");
    assert_eq!(t.arena_of(p).as_deref(), Some("racing"));
    arenaown::sweep(&mut t.zone, now() + 3 * day);
    assert_eq!(t.state("duel").as_deref(), Some("archived"));
    assert_eq!(t.state("racing").as_deref(), Some("active"));
    let Ok(Frame::ArenaEvent { event, record }) = rx.try_recv() else {
        panic!("an arena_event");
    };
    assert_eq!(kinds(std::slice::from_ref(&event)), ["archived"]);
    assert_eq!(event.by, None, "the zone did it");
    assert_eq!(
        record.expect("record").state,
        oss_server::modules::zonelink::arenas::State::Archived
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_suspended_arena_sends_its_players_out_and_keeps_them_out() {
    let mut t = T::new("");
    t.request("b_alice", "duel");
    let bob = t.join("Bob", "duel");
    assert_eq!(t.arena_of(bob).as_deref(), Some("duel"));
    assert_eq!(
        t.err(
            "b_alice",
            "suspend_arena",
            json!({"name": "duel", "reason": "x"})
        )["code"],
        "forbidden"
    );
    let (res, events) = t.op(
        "b_op",
        "suspend_arena",
        json!({"name": "duel", "reason": "a rude map"}),
    );
    assert_eq!(res["ok"]["arena"]["reason"], "a rude map");
    assert_eq!(events[0].reason.as_deref(), Some("a rude map"));
    for _ in 0..30 {
        t.tick();
    }
    assert_eq!(
        t.arena_of(bob).as_deref(),
        Some("0"),
        "sent to the default arena"
    );
    t.go(bob, "duel");
    assert_ne!(t.arena_of(bob).as_deref(), Some("duel"), "kept out");
    // the owner may not revive a suspended arena; staff may
    assert_eq!(
        t.err("b_alice", "revive_arena", json!({"name": "duel"}))["code"],
        "forbidden"
    );
    let r = t.ok("b_op", "revive_arena", json!({"name": "duel"}));
    assert_eq!(r["arena"]["reason"], Value::Null);
    assert!(t.dir.join("arenas/duel/arena.conf").is_file());
}

/// zone-link 0.40.0: where `OwnerControls` has `discard`, the owner archives
/// their own arena; an occupied one only with `move_players`, which sends
/// its players to the default arena, told that it closed, and keeps them
/// out, as a suspended arena does.
#[test]
fn an_owner_discards_an_occupied_arena_with_move_players() {
    let mut t = T::new("OwnerControls = discard");
    t.request("b_alice", "duel");
    let bob = t.join("Bob", "duel");
    assert_eq!(t.arena_of(bob).as_deref(), Some("duel"));
    assert_eq!(
        t.err("b_alice", "archive_arena", json!({"name": "duel"}))["code"],
        "occupied",
        "without move_players an occupied arena stays open"
    );
    assert_eq!(t.state("duel").as_deref(), Some("active"));
    assert_eq!(
        t.err(
            "b_bob",
            "archive_arena",
            json!({"name": "duel", "move_players": true})
        )["code"],
        "forbidden",
        "only the owner"
    );
    let (res, events) = t.op(
        "b_alice",
        "archive_arena",
        json!({"name": "duel", "move_players": true}),
    );
    assert_eq!(res["ok"]["arena"]["state"], "archived");
    assert_eq!(events[0].by.as_deref(), Some("alice"), "by the owner");
    for _ in 0..30 {
        t.tick();
    }
    assert_eq!(
        t.arena_of(bob).as_deref(),
        Some("0"),
        "sent to the default arena"
    );
    assert!(
        t.texts(bob).iter().any(|s| s.contains("duel has closed")),
        "told it closed"
    );
    t.go(bob, "duel");
    assert_ne!(t.arena_of(bob).as_deref(), Some("duel"), "kept out");
    // nothing is deleted, and the owner reopens it
    assert!(t.dir.join("arenas/duel/arena.conf").is_file());
    let r = t.ok("b_alice", "revive_arena", json!({"name": "duel"}));
    assert_eq!(r["arena"]["state"], "active");
}

/// Without `discard` in `OwnerControls` the owner may not archive their
/// arena; staff may, whatever it holds.
#[test]
fn without_the_discard_switch_only_staff_archive() {
    let mut t = T::new("OwnerControls = privacy");
    t.request("b_alice", "duel");
    assert_eq!(
        t.err("b_alice", "archive_arena", json!({"name": "duel"}))["code"],
        "forbidden"
    );
    assert_eq!(
        t.ok("b_op", "archive_arena", json!({"name": "duel"}))["arena"]["state"],
        "archived"
    );
}

/// #706: a player partway into an arena, past its pre-enter check and not
/// yet playing, counts as in it: archiving it without `move_players` is
/// `occupied`. With `move_players` the arena is archived and they end up in
/// the default arena, told it closed, not in the archived arena.
#[test]
fn a_player_entering_an_archived_arena_is_counted_and_sent_out() {
    let mut t = T::new("");
    t.request("b_alice", "duel");
    let bob = t.join("Bob", "0");
    t.enter_partway(bob, "duel");
    assert_eq!(
        t.err("b_op", "archive_arena", json!({"name": "duel"}))["code"],
        "occupied",
        "entering counts"
    );
    t.ok(
        "b_op",
        "archive_arena",
        json!({"name": "duel", "move_players": true}),
    );
    for _ in 0..30 {
        t.tick();
    }
    assert_eq!(t.arena_of(bob).as_deref(), Some("0"), "not in duel");
    assert!(t.playing(bob), "in the default arena");
    assert!(
        t.texts(bob).iter().any(|s| s.contains("duel has closed")),
        "told it closed"
    );
}

/// #706: suspending an arena sends out a player partway into it too.
#[test]
fn a_player_entering_a_suspended_arena_is_sent_out() {
    let mut t = T::new("");
    t.request("b_alice", "duel");
    let bob = t.join("Bob", "0");
    t.enter_partway(bob, "duel");
    t.ok(
        "b_op",
        "suspend_arena",
        json!({"name": "duel", "reason": "a rude map"}),
    );
    for _ in 0..30 {
        t.tick();
    }
    assert_eq!(t.arena_of(bob).as_deref(), Some("0"), "not in duel");
    assert!(t.playing(bob), "in the default arena");
    assert!(
        t.texts(bob).iter().any(|s| s.contains("duel has closed")),
        "told it closed"
    );
}

/// #706: a player who finishes entering a suspended arena and disconnects
/// before the next tick, when they would be sent out, is simply gone: the
/// zone moves no one, and the arena is left empty.
#[test]
fn a_player_who_leaves_before_being_sent_out_is_left_alone() {
    let mut t = T::new("");
    t.request("b_alice", "duel");
    let bob = t.join("Bob", "0");
    t.enter_partway(bob, "duel");
    t.ok(
        "b_op",
        "suspend_arena",
        json!({"name": "duel", "reason": "a rude map"}),
    );
    for _ in 0..10 {
        if t.playing(bob) {
            break;
        }
        t.tick();
    }
    assert!(t.playing(bob), "in duel until the next tick");
    assert_eq!(t.arena_of(bob).as_deref(), Some("duel"));
    t.texts(bob);
    core_mod::kick(&mut t.zone, bob);
    for _ in 0..30 {
        t.tick();
    }
    assert!(!t.playing(bob), "gone, not sent anywhere");
    assert!(
        !t.texts(bob).iter().any(|s| s.contains("has closed")),
        "told nothing after leaving"
    );
    let duel: Vec<_> = t
        .zone
        .arenas
        .iter()
        .filter(|a| a.basename == "duel")
        .map(|a| a.id)
        .collect();
    assert!(
        duel.iter()
            .all(|&a| t.zone.players.in_arena(a).next().is_none()),
        "duel is empty"
    );
}

/// #706: a player who has asked for an arena and is on their way in counts
/// as in it, and is kept out once it is archived.
#[test]
fn a_player_on_the_way_in_counts_and_is_kept_out() {
    let mut t = T::new("");
    t.request("b_alice", "duel");
    let bob = t.join("Bob", "0");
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
    t.zone.handle_packet(bob, &buf);
    assert_eq!(
        t.err("b_op", "archive_arena", json!({"name": "duel"}))["code"],
        "occupied",
        "on the way in counts"
    );
    t.ok(
        "b_op",
        "archive_arena",
        json!({"name": "duel", "move_players": true}),
    );
    for _ in 0..30 {
        t.tick();
    }
    assert_ne!(t.arena_of(bob).as_deref(), Some("duel"), "kept out");
    assert!(t.playing(bob), "in another arena");
}

#[test]
fn transfer() {
    let mut t = T::new("");
    t.request("b_alice", "duel");
    t.request("b_bob", "racing");
    assert_eq!(
        t.err(
            "b_alice",
            "transfer_arena",
            json!({"name": "duel", "to": "Carol"})
        )["code"],
        "forbidden"
    );
    assert_eq!(
        t.err(
            "b_op",
            "transfer_arena",
            json!({"name": "duel", "to": "Nobody Known"})
        )["code"],
        "unknown_player"
    );
    assert_eq!(
        t.err(
            "b_op",
            "transfer_arena",
            json!({"name": "duel", "to": "alice"})
        )["code"],
        "wrong_state",
        "already theirs"
    );
    let (res, events) = t.op(
        "b_op",
        "transfer_arena",
        json!({"name": "duel", "to": "Carol"}),
    );
    assert_eq!(res["ok"]["arena"]["owner"], "carol");
    assert_eq!(events[0].owner, "carol", "the owner after the event");
    assert!(t.may("Carol", "duel", "cmd_owner_thing"));
    assert!(!t.may("Alice", "duel", "cmd_owner_thing"));
    // zone-link 0.21.0: no limit is checked, so Carol, at PerPlayer 1, may receive another
    let (res, _) = t.op(
        "b_op",
        "transfer_arena",
        json!({"name": "racing", "to": "Carol"}),
    );
    assert_eq!(res["ok"]["arena"]["owner"], "carol", "{res}");
}

#[test]
fn a_transfer_moves_the_group_of_owners_already_inside() {
    let mut t = T::new("");
    t.request("b_alice", "duel");
    let alice = t.join("Alice", "duel");
    let carol = t.join("Carol", "duel");
    let has = |t: &mut T, p: PlayerId| {
        let cm = t.zone.iface::<dyn Capabilities>().expect("capman");
        cm.has_capability(&mut t.zone, p, "cmd_owner_thing")
    };
    assert!(has(&mut t, alice));
    assert!(!has(&mut t, carol));
    t.ok(
        "b_op",
        "transfer_arena",
        json!({"name": "duel", "to": "Carol"}),
    );
    assert!(
        !has(&mut t, alice),
        "the old owner loses it where they stand"
    );
    assert!(has(&mut t, carol), "the new owner gets it where they stand");
}

#[test]
fn the_log_lists_and_is_kept() {
    let mut t = T::new("");
    t.request("b_alice", "duel");
    t.ok(
        "b_op",
        "suspend_arena",
        json!({"name": "duel", "reason": "a rude map"}),
    );
    t.request("b_bob", "racing");
    let all = t.ok("b_carol", "arena_log", json!({}));
    let seqs: Vec<u64> = all["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["seq"].as_u64().expect("seq"))
        .collect();
    assert_eq!(seqs, [1, 2, 3, 4, 5, 6, 7]);
    let duel = t.ok("b_carol", "arena_log", json!({"name": "duel", "after": 2}));
    let kinds: Vec<&str> = duel["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["kind"].as_str().expect("kind"))
        .collect();
    assert_eq!(kinds, ["created", "suspended"]);
    let mine = t.ok("b_alice", "list_my_arenas", json!({}));
    assert_eq!(mine["arenas"][0]["state"], "suspended");
    assert_eq!(
        t.ok("b_bob", "arena_status", json!({"name": "duel"}))["arena"]["reason"],
        "a rude map"
    );
    // the records and the log survive a restart
    let dir = t.dir.clone();
    let book = t.zone.res.get::<ArenaOwn>().expect("module").book().clone();
    t.keep = true;
    drop(t);
    let saved: Value =
        serde_json::from_slice(&std::fs::read(dir.join("data/arenas.json")).expect("saved"))
            .expect("json");
    assert_eq!(saved["log"].as_array().map(Vec::len), Some(7));
    let again = T::open(dir);
    assert_eq!(
        again.zone.res.get::<ArenaOwn>().expect("module").book(),
        &book
    );
}

#[test]
fn a_damaged_store_stops_the_zone_rather_than_losing_records() {
    let bad_event = json!({"records": [], "log": [{"seq": 1, "at": 1, "arena": "Not A Name",
        "kind": "requested", "owner": "alice", "by": "alice", "reason": null}]})
    .to_string();
    for damaged in ["{\"records\": [}", bad_event.as_str()] {
        let dir = zone_dir("");
        write(&dir, "data/arenas.json", damaged.as_bytes());
        let modules: Vec<&str> = DEFAULT_MODULES
            .iter()
            .copied()
            .chain(["arenaown"])
            .collect();
        let built = ServerBuilder::new(&dir).modules(modules).build_zone();
        assert!(
            built.is_err(),
            "the zone does not start without its records"
        );
        assert_eq!(
            std::fs::read(dir.join("data/arenas.json")).expect("kept"),
            damaged.as_bytes()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn what_the_zone_saw_of_players_is_kept_apart_and_a_damaged_copy_is_only_a_warning() {
    let mut t = T::new("");
    t.request("b_alice", "duel");
    t.join("Alice", "duel");
    arenaown::sweep(&mut t.zone, now());
    let dir = t.dir.clone();
    t.keep = true;
    drop(t);
    let seen: Value =
        serde_json::from_slice(&std::fs::read(dir.join("data/arenas-seen.json")).expect("seen"))
            .expect("json");
    assert!(seen["known"]["alice"].is_u64(), "{seen}");
    assert!(seen["entered"]["duel"].is_u64(), "{seen}");
    let records: Value =
        serde_json::from_slice(&std::fs::read(dir.join("data/arenas.json")).expect("records"))
            .expect("json");
    assert!(
        records.get("known").is_none(),
        "the records file holds decisions only"
    );
    write(&dir, "data/arenas-seen.json", b"not json");
    let again = T::open(dir);
    assert_eq!(again.state("duel").as_deref(), Some("active"));
}

// ---- catching up (0.3.1) --------------------------------------------------------

fn seqs(rx: &mut mpsc::UnboundedReceiver<Frame>) -> Vec<u64> {
    let mut out = Vec::new();
    while let Ok(f) = rx.try_recv() {
        let Frame::ArenaEvent { event, .. } = f else {
            panic!("only arena_event frames");
        };
        out.push(event.seq);
    }
    out
}

#[test]
fn a_reconnect_catches_up_exactly_the_missed_events() {
    let mut t = T::new("PerPlayer = 3");
    t.request("b_alice", "duel");
    t.request("b_bob", "racing");
    // a site that has 1..=3
    let (tx, mut rx) = mpsc::unbounded_channel();
    arenaown::subscribe(&mut t.zone, tx, Some(3), false).expect("sub");
    assert_eq!(seqs(&mut rx), [4, 5, 6]);
    // later events come once each, in order
    t.request("b_carol", "third");
    assert_eq!(seqs(&mut rx), [7, 8, 9]);
    // with no arena_after, no catch-up
    let (tx, mut rx) = mpsc::unbounded_channel();
    arenaown::subscribe(&mut t.zone, tx, None, false).expect("sub");
    assert_eq!(seqs(&mut rx), Vec::<u64>::new());
    t.ok(
        "b_op",
        "suspend_arena",
        json!({"name": "duel", "reason": "x"}),
    );
    assert_eq!(seqs(&mut rx), [10]);
    // after everything there is, nothing
    let (tx, mut rx) = mpsc::unbounded_channel();
    arenaown::subscribe(&mut t.zone, tx, Some(10), false).expect("sub");
    assert_eq!(seqs(&mut rx), Vec::<u64>::new());
    // a site ahead of the zone (its store restored from a backup) still
    // gets what comes next
    let (tx, mut rx) = mpsc::unbounded_channel();
    arenaown::subscribe(&mut t.zone, tx, Some(50), false).expect("sub");
    t.ok("b_op", "revive_arena", json!({"name": "duel"}));
    assert_eq!(seqs(&mut rx), [11]);
}

#[test]
fn catching_up_sends_at_most_2000_and_an_event_during_it_once_after_them() {
    let mut t = T::new("PerPlayer = 3");
    t.request("b_alice", "duel");
    // a long log: suspend and revive, again and again
    while t.zone.res.get::<ArenaOwn>().expect("m").book().log.len() < MAX_CATCH_UP + 100 {
        t.ok(
            "b_op",
            "suspend_arena",
            json!({"name": "duel", "reason": "x"}),
        );
        t.ok("b_op", "revive_arena", json!({"name": "duel"}));
    }
    let last = t.zone.res.get::<ArenaOwn>().expect("m").book().log.len() as u64;
    let (tx, mut rx) = mpsc::unbounded_channel();
    arenaown::subscribe(&mut t.zone, tx, Some(0), false).expect("sub");
    // an event appended while the site still reads the catch-up
    t.ok(
        "b_op",
        "suspend_arena",
        json!({"name": "duel", "reason": "y"}),
    );
    let got = seqs(&mut rx);
    assert_eq!(got.len(), MAX_CATCH_UP + 1);
    assert_eq!(
        got[..MAX_CATCH_UP],
        (1..=MAX_CATCH_UP as u64).collect::<Vec<_>>()[..]
    );
    assert_eq!(
        got[MAX_CATCH_UP],
        last + 1,
        "the new event, after the others"
    );
    // the site reads the rest with arena_log
    let rest = t.ok("b_op", "arena_log", json!({"after": MAX_CATCH_UP}));
    assert_eq!(
        rest["events"][0]["seq"].as_u64(),
        Some(MAX_CATCH_UP as u64 + 1)
    );
}

#[test]
fn an_event_carries_the_record_as_it_is_after_a_decline_and_a_new_request() {
    let mut t = T::new("Mode = approve");
    t.request("b_alice", "duel");
    t.ok(
        "b_op",
        "decline_arena",
        json!({"name": "duel", "reason": "no"}),
    );
    t.request("b_bob", "duel");
    let (tx, mut rx) = mpsc::unbounded_channel();
    arenaown::subscribe(&mut t.zone, tx, Some(0), false).expect("sub");
    let mut frames = Vec::new();
    while let Ok(f) = rx.try_recv() {
        frames.push(serde_json::to_value(f).expect("frame"));
    }
    assert_eq!(frames.len(), 3);
    // the declined request's events carry the record as it is now: Bob's
    assert_eq!(frames[0]["event"]["owner"], "alice");
    assert_eq!(frames[1]["event"]["kind"], "declined");
    for f in &frames {
        assert_eq!(f["type"], "arena_event");
        assert_eq!(
            f["record"],
            json!({"name": "duel", "owner": "bob", "state": "requested", "template": "default",
                   "pitch": "a place to duel", "reason": null})
        );
    }
}

// ---- co-moderators (zone-link 0.10.0) ------------------------------------------

#[test]
fn a_comod_has_their_group_in_that_arena_while_it_is_active() {
    let mut t = T::new("");
    t.request("b_alice", "duel");
    let (res, events) = t.op(
        "b_alice",
        "add_arena_comod",
        json!({"name": "duel", "player": "Carol"}),
    );
    assert_eq!(res["ok"]["arena"]["comods"], json!(["carol"]));
    assert_eq!(kinds(&events), ["changed"]);
    assert_eq!(events[0].by.as_deref(), Some("alice"));
    assert!(t.may("Carol", "duel", "cmd_comod_thing"));
    assert!(
        !t.may("Carol", "duel", "cmd_owner_thing"),
        "not the owner's"
    );
    assert!(!t.may("Carol", "taken", "cmd_comod_thing"), "another arena");
    assert!(
        !t.may("Carol", "duel", "zonelink_arenas"),
        "never staff caps"
    );
    assert!(
        t.may("Alice", "duel", "cmd_owner_thing"),
        "the owner keeps theirs"
    );
    // a co-mod names no one
    assert_eq!(
        t.err(
            "b_carol",
            "add_arena_comod",
            json!({"name": "duel", "player": "Bob"})
        )["code"],
        "forbidden"
    );
    // the group where they stand, while the record is active
    let carol = t.join("Carol", "duel");
    let has = |t: &mut T, p: PlayerId| {
        let cm = t.zone.iface::<dyn Capabilities>().expect("capman");
        cm.has_capability(&mut t.zone, p, "cmd_comod_thing")
    };
    assert!(has(&mut t, carol));
    t.ok(
        "b_op",
        "suspend_arena",
        json!({"name": "duel", "reason": "a rude map"}),
    );
    assert!(!t.may("Carol", "duel", "cmd_comod_thing"), "suspended");
    t.ok("b_op", "revive_arena", json!({"name": "duel"}));
    assert!(t.may("Carol", "duel", "cmd_comod_thing"));
    // stepping down takes it away where they stand
    let carol = t.join("Carol", "duel");
    assert!(has(&mut t, carol));
    let (res, events) = t.op(
        "b_carol",
        "remove_arena_comod",
        json!({"name": "duel", "player": "carol"}),
    );
    assert!(res["ok"]["arena"].get("comods").is_none(), "{res}");
    assert_eq!(
        events[0].change,
        Some(json!({"what": "comods", "removed": "carol"}))
    );
    assert!(!has(&mut t, carol));
}

#[test]
fn a_transfer_takes_the_comods_group_away() {
    let mut t = T::new("");
    t.request("b_alice", "duel");
    t.ok(
        "b_alice",
        "add_arena_comod",
        json!({"name": "duel", "player": "Carol"}),
    );
    let carol = t.join("Carol", "duel");
    t.ok(
        "b_op",
        "transfer_arena",
        json!({"name": "duel", "to": "Bob"}),
    );
    let cm = t.zone.iface::<dyn Capabilities>().expect("capman");
    assert!(!cm.has_capability(&mut t.zone, carol, "cmd_comod_thing"));
    let status = t.ok("b_bob", "arena_status", json!({"name": "duel"}));
    assert!(status["arena"].get("comods").is_none(), "{status}");
}

#[test]
fn comods_max_limits_and_comods_are_kept() {
    let mut t = T::new("CoModsMax = 1");
    t.request("b_alice", "duel");
    t.ok(
        "b_alice",
        "add_arena_comod",
        json!({"name": "duel", "player": "Bob"}),
    );
    let e = t.err(
        "b_alice",
        "add_arena_comod",
        json!({"name": "duel", "player": "Carol"}),
    );
    assert_eq!(
        (e["code"].as_str(), e["limit"].as_str()),
        (Some("limit_reached"), Some("comods"))
    );
    let helping = t.ok("b_bob", "list_my_arenas", json!({}));
    assert_eq!(helping["arenas"], json!([]));
    assert_eq!(helping["helping"][0]["name"], "duel");
    // the record keeps them over a restart
    let dir = t.dir.clone();
    t.keep = true;
    drop(t);
    let mut again = T::open(dir);
    assert!(again.may("Bob", "duel", "cmd_comod_thing"));
}

const CONTROLS: &str = "OwnerControls = privacy, restart, messages";

#[test]
fn an_invite_only_arena_sends_out_and_keeps_out_the_uninvited() {
    let mut t = T::new(CONTROLS);
    t.request("b_alice", "duel");
    let bob = t.join("Bob", "0");
    t.go(bob, "duel");
    let carol = t.join("Carol", "duel");
    let c = t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": ["Carol"]}),
    );
    assert_eq!(c["invited"], json!(["carol"]));
    for _ in 0..30 {
        t.tick();
    }
    assert_eq!(t.arena_of(bob).as_deref(), Some("0"), "sent out");
    assert_eq!(t.arena_of(carol).as_deref(), Some("duel"), "invited, stays");
    t.texts(bob);
    t.go(bob, "duel");
    assert_eq!(t.arena_of(bob).as_deref(), Some("0"), "kept where he was");
    assert!(t.texts(bob).iter().any(|m| m.contains("invite only")));
    // the owner and staff get in; the list shows it to them and the invited
    let alice = t.join("Alice", "duel");
    assert_eq!(t.arena_of(alice).as_deref(), Some("duel"));
    let op = t.join("Zone Op", "duel");
    assert_eq!(t.arena_of(op).as_deref(), Some("duel"));
    assert!(!arenaown::controls::listed(&mut t.zone, bob, "duel"));
    assert!(arenaown::controls::listed(&mut t.zone, carol, "duel"));
    assert!(arenaown::controls::listed(&mut t.zone, op, "duel"));
    // taken off the list while it is invite only: sent out too
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": []}),
    );
    for _ in 0..30 {
        t.tick();
    }
    assert_eq!(t.arena_of(carol).as_deref(), Some("0"));
}

/// #724: a player partway into an arena, past the check that keeps the
/// uninvited out, when it becomes invite only ends up in the default arena,
/// told it is invite only; the owner, entering the same way, stays.
#[test]
fn a_player_entering_as_the_arena_becomes_invite_only_is_sent_out() {
    let mut t = T::new(CONTROLS);
    t.request("b_alice", "duel");
    let bob = t.join("Bob", "0");
    t.enter_partway(bob, "duel");
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": []}),
    );
    for _ in 0..30 {
        t.tick();
    }
    assert_eq!(t.arena_of(bob).as_deref(), Some("0"), "not in duel");
    assert!(t.playing(bob), "in the default arena");
    assert!(
        t.texts(bob)
            .iter()
            .any(|m| m.contains("duel is now invite only")),
        "told why"
    );

    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "open", "invited": []}),
    );
    let alice = t.join("Alice", "0");
    t.enter_partway(alice, "duel");
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": []}),
    );
    for _ in 0..30 {
        t.tick();
    }
    assert_eq!(
        t.arena_of(alice).as_deref(),
        Some("duel"),
        "the owner stays"
    );
    assert!(t.playing(alice));
}

/// #724: the same for a player taken off the invite list while entering;
/// one still on it, entering as someone else is taken off, stays.
#[test]
fn a_player_entering_as_they_are_taken_off_the_invite_list_is_sent_out() {
    let mut t = T::new(CONTROLS);
    t.request("b_alice", "duel");
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": ["Bob", "Carol", "Helpful"]}),
    );
    let bob = t.join("Bob", "0");
    t.enter_partway(bob, "duel");
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": ["Carol", "Helpful"]}),
    );
    for _ in 0..30 {
        t.tick();
    }
    assert_eq!(t.arena_of(bob).as_deref(), Some("0"), "not in duel");
    assert!(t.playing(bob), "in the default arena");
    assert!(
        t.texts(bob)
            .iter()
            .any(|m| m.contains("duel is now invite only")),
        "told why"
    );

    let carol = t.join("Carol", "0");
    t.enter_partway(carol, "duel");
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": ["Carol"]}),
    );
    for _ in 0..30 {
        t.tick();
    }
    assert_eq!(t.arena_of(carol).as_deref(), Some("duel"), "still invited");
    assert!(t.playing(carol));
}

/// #724 review: with the public arenas invite only (staff set it on `1`;
/// every public arena shares it) and `1` running, an uninvited player
/// who asks for `0` has no arena they may be in: they are disconnected
/// once, not bounced between `0` and `1`.
#[test]
fn an_uninvited_player_with_nowhere_to_go_is_disconnected_not_bounced() {
    let mut t = T::new(CONTROLS);
    let op = t.join("Zone Op", "1");
    assert_eq!(t.arena_of(op).as_deref(), Some("1"), "keeps 1 running");
    t.ok(
        "b_op",
        "set_arena_privacy",
        json!({"name": "1", "privacy": "invite", "invited": []}),
    );
    let bob = t.join("Bob", "0");
    for _ in 0..100 {
        t.tick();
    }
    let gone = t.zone.players.get(bob).is_none_or(|p| {
        matches!(
            p.status,
            PlayerStatus::LeavingZone | PlayerStatus::WaitGlobalSync2 | PlayerStatus::TimeWait
        )
    });
    assert!(gone, "disconnected");
    let told = t
        .texts(bob)
        .iter()
        .filter(|m| m.contains("invite only"))
        .count();
    assert!(
        (1..=2).contains(&told),
        "told once or twice, not over and over: {told}"
    );
}

/// #724 review: the same, with an open arena running too: the uninvited
/// player settles there and stays.
#[test]
fn an_uninvited_player_settles_in_an_arena_they_may_be_in() {
    let mut t = T::new(CONTROLS);
    let op = t.join("Zone Op", "1");
    let carol = t.join("Carol", "taken");
    assert_eq!(t.arena_of(op).as_deref(), Some("1"));
    assert_eq!(
        t.arena_of(carol).as_deref(),
        Some("taken"),
        "keeps it running"
    );
    t.ok(
        "b_op",
        "set_arena_privacy",
        json!({"name": "1", "privacy": "invite", "invited": []}),
    );
    let bob = t.join("Bob", "0");
    for _ in 0..100 {
        t.tick();
    }
    assert_eq!(t.arena_of(bob).as_deref(), Some("taken"), "settled");
    assert!(t.playing(bob));
}

/// #724 review: a player sent out of an arena made invite only goes to `0`;
/// with the public arenas invite only to them too, they settle in an arena
/// they may be in instead of going round.
#[test]
fn a_player_sent_out_uninvited_settles_where_they_may_be() {
    let mut t = T::new(CONTROLS);
    let op = t.join("Zone Op", "1");
    let carol = t.join("Carol", "taken");
    assert_eq!(t.arena_of(op).as_deref(), Some("1"));
    assert_eq!(t.arena_of(carol).as_deref(), Some("taken"));
    t.ok(
        "b_op",
        "set_arena_privacy",
        json!({"name": "1", "privacy": "invite", "invited": []}),
    );
    t.request("b_alice", "duel");
    let bob = t.join("Bob", "duel");
    assert_eq!(t.arena_of(bob).as_deref(), Some("duel"));
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": []}),
    );
    for _ in 0..100 {
        t.tick();
    }
    assert_eq!(t.arena_of(bob).as_deref(), Some("taken"), "settled");
    assert!(t.playing(bob));
}

/// #729: `arenaperm` sends a player without the public arenas' capability
/// only to an arena `arenaown` lets them stay in: not to an invite-only
/// arena they are not invited to, which would send them back to `0`, and
/// round again.
#[test]
fn arenaperm_sends_a_player_only_where_arenaown_lets_them_stay() {
    let mut t = T::new(CONTROLS);
    t.public_needs_cap();
    t.request("b_alice", "duel");
    let alice = t.join("Alice", "duel");
    assert_eq!(t.arena_of(alice).as_deref(), Some("duel"));
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": []}),
    );
    let carol = t.join("Carol", "taken");
    assert_eq!(t.arena_of(carol).as_deref(), Some("taken"));
    let bob = t.join("Bob", "0");
    for _ in 0..100 {
        t.tick();
    }
    assert_eq!(t.arena_of(bob).as_deref(), Some("taken"), "settled");
    assert!(t.playing(bob));
    let told = t
        .texts(bob)
        .iter()
        .filter(|m| m.contains("invite only"))
        .count();
    assert_eq!(told, 0, "never sent into duel");
}

/// #729: a player kept out of an invite-only arena is not sent to a public
/// arena whose `General:NeedCap` they lack, where `arenaperm` runs: they go
/// to an arena both modules let them stay in.
#[test]
fn a_player_kept_out_is_not_sent_where_arenaperm_refuses_them() {
    let mut t = T::new(CONTROLS);
    t.public_needs_cap();
    let op = t.join("Zone Op", "0");
    assert_eq!(t.arena_of(op).as_deref(), Some("0"), "has the capability");
    t.request("b_alice", "duel");
    let alice = t.join("Alice", "duel");
    assert_eq!(t.arena_of(alice).as_deref(), Some("duel"));
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": []}),
    );
    let carol = t.join("Carol", "taken");
    assert_eq!(t.arena_of(carol).as_deref(), Some("taken"));
    let bob = t.join("Bob", "duel");
    for _ in 0..100 {
        t.tick();
    }
    assert_eq!(t.arena_of(bob).as_deref(), Some("taken"), "not 0");
    assert!(t.playing(bob));
}

/// #729: the way back, for a player kept out of an invite-only arena, is
/// not to their last arena when `arenaperm` no longer lets them in there
/// (here it was loaded after they entered it).
#[test]
fn the_way_back_is_not_to_an_arena_arenaperm_refuses_them() {
    let mut t = T::new(CONTROLS);
    t.public_cap_conf();
    let op = t.join("Zone Op", "0");
    let bob = t.join("Bob", "0");
    assert_eq!(t.arena_of(bob).as_deref(), Some("0"), "before arenaperm");
    oss_server::module::insert(&mut t.zone, "arenaperm").expect("load arenaperm");
    t.request("b_alice", "duel");
    let alice = t.join("Alice", "duel");
    assert_eq!(t.arena_of(alice).as_deref(), Some("duel"));
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": []}),
    );
    let carol = t.join("Carol", "taken");
    assert_eq!(t.arena_of(carol).as_deref(), Some("taken"));
    t.go(bob, "duel");
    for _ in 0..100 {
        t.tick();
    }
    assert_eq!(t.arena_of(op).as_deref(), Some("0"), "0 still running");
    assert_eq!(t.arena_of(bob).as_deref(), Some("taken"), "not back to 0");
    assert!(t.playing(bob));
}

/// #732: a player refused the public arenas for their required packs is
/// sent only to an arena they may stay in: not to an invite-only arena
/// they are not invited to, which would send them back to `0`, and round
/// again.
#[test]
fn the_packs_refusal_sends_a_player_only_where_they_may_stay() {
    let mut t = T::new(CONTROLS);
    t.public_needs_packs();
    t.request("b_alice", "duel");
    let alice = t.join("Alice", "duel");
    assert_eq!(t.arena_of(alice).as_deref(), Some("duel"));
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": []}),
    );
    let carol = t.join("Carol", "taken");
    assert_eq!(t.arena_of(carol).as_deref(), Some("taken"));
    let bob = t.join("Bob", "0");
    for _ in 0..100 {
        t.tick();
    }
    assert_eq!(t.arena_of(bob).as_deref(), Some("taken"), "settled");
    assert!(t.playing(bob));
    let told = t
        .texts(bob)
        .iter()
        .filter(|m| m.contains("invite only"))
        .count();
    assert_eq!(told, 0, "never sent into duel");
}

/// #732: the same with the invite-only arena the only other one running,
/// so the outcome doesn't depend on which running arena is looked at first:
/// the player is told there is no other arena and disconnected, once, not
/// sent into the invite-only arena and back.
#[test]
fn the_packs_refusal_with_nowhere_to_stay_disconnects_once() {
    let mut t = T::new(CONTROLS);
    t.public_needs_packs();
    t.request("b_alice", "duel");
    let alice = t.join("Alice", "duel");
    assert_eq!(t.arena_of(alice).as_deref(), Some("duel"));
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": []}),
    );
    let bob = t.join("Bob", "0");
    for _ in 0..100 {
        t.tick();
    }
    let gone = t.zone.players.get(bob).is_none_or(|p| {
        matches!(
            p.status,
            PlayerStatus::LeavingZone | PlayerStatus::WaitGlobalSync2 | PlayerStatus::TimeWait
        )
    });
    assert!(gone, "disconnected");
    let texts = t.texts(bob);
    assert!(
        !texts.iter().any(|m| m.contains("invite only")),
        "never sent into duel: {texts:?}"
    );
    assert_eq!(
        texts
            .iter()
            .filter(|m| m.contains("There is no other arena to join"))
            .count(),
        1,
        "told once: {texts:?}"
    );
}

/// #729, #732: the same for `arenaperm`: with the invite-only arena the only
/// other one running, a player without the public arenas' capability is
/// neither sent into it and back, nor left in the public arena: the arena
/// `arenaperm` would have sent them to is one another rule refuses them, so
/// they are told and disconnected.
#[test]
fn arenaperm_with_nowhere_to_stay_disconnects_the_player() {
    let mut t = T::new(CONTROLS);
    t.public_needs_cap();
    t.request("b_alice", "duel");
    let alice = t.join("Alice", "duel");
    assert_eq!(t.arena_of(alice).as_deref(), Some("duel"));
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": []}),
    );
    let bob = t.join("Bob", "0");
    for _ in 0..100 {
        assert!(!t.playing(bob) || t.arena_of(bob).is_none(), "never plays");
        t.tick();
    }
    assert!(gone(&t, bob), "disconnected");
    let texts = t.texts(bob);
    assert!(
        !texts.iter().any(|m| m.contains("invite only")),
        "never sent into duel: {texts:?}"
    );
    assert_eq!(
        texts
            .iter()
            .filter(|m| m.contains("no other arena you may join"))
            .count(),
        1,
        "told once: {texts:?}"
    );
}

/// #732 review: with `arenaperm` and `extension` both running, a player
/// without a staff arena's capability, whose only other arena requires a
/// pack their client can't take, never plays in the staff arena: they are
/// told and disconnected.
#[test]
fn a_player_without_the_capability_never_plays_in_the_staff_arena() {
    let mut t = T::new(CONTROLS);
    write(
        &t.dir,
        "arenas/staff/arena.conf",
        b"[Lua]\nModules =\n[General]\nNeedCap = zonelink_arenas\n",
    );
    write(&t.dir, "arenas/(public)/arena.conf", b"[Lua]\nModules =\n");
    oss_server::module::insert(&mut t.zone, "arenaperm").expect("load arenaperm");
    oss_server::module::insert(&mut t.zone, "extension").expect("load extension");
    let op = t.join("Zone Op", "0");
    assert_eq!(t.arena_of(op).as_deref(), Some("0"));
    t.public_packs_conf();
    oss_server::modules::arenaman::reload_config(&mut t.zone);
    let bob = t.join("Bob", "staff");
    for _ in 0..100 {
        assert!(
            !(t.playing(bob) && t.arena_of(bob).as_deref() == Some("staff")),
            "never plays in staff"
        );
        t.tick();
    }
    assert!(gone(&t, bob), "disconnected");
    let texts = t.texts(bob);
    assert_eq!(
        texts
            .iter()
            .filter(|m| m.contains("no other arena you may join"))
            .count(),
        1,
        "told once: {texts:?}"
    );
}

/// #732: a player kept out of an invite-only arena is not sent to a public
/// arena whose required packs they lack (here the packs were required
/// after the arena was running): they go to an arena they may stay in.
#[test]
fn a_player_kept_out_is_not_sent_where_the_packs_refuse_them() {
    let mut t = T::new(CONTROLS);
    write(&t.dir, "arenas/(public)/arena.conf", b"[Lua]\nModules =\n");
    oss_server::module::insert(&mut t.zone, "extension").expect("load extension");
    let op = t.join("Zone Op", "0");
    assert_eq!(t.arena_of(op).as_deref(), Some("0"));
    t.public_packs_conf();
    oss_server::modules::arenaman::reload_config(&mut t.zone);
    t.request("b_alice", "duel");
    let alice = t.join("Alice", "duel");
    assert_eq!(t.arena_of(alice).as_deref(), Some("duel"));
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": []}),
    );
    let carol = t.join("Carol", "taken");
    assert_eq!(t.arena_of(carol).as_deref(), Some("taken"));
    let bob = t.join("Bob", "duel");
    for _ in 0..100 {
        t.tick();
    }
    assert_eq!(t.arena_of(op).as_deref(), Some("0"), "0 still running");
    assert_eq!(t.arena_of(bob).as_deref(), Some("taken"), "not 0");
    assert!(t.playing(bob));
}

/// #732: the rule holds whichever module is loaded first: here `arenaperm`
/// before `arenaown`. A player without the public arenas' capability is not
/// sent into an invite-only arena, and one kept out of it is not sent to a
/// public arena.
#[test]
fn the_rule_holds_with_arenaperm_loaded_before_arenaown() {
    let mut t = T::open_after(zone_dir(CONTROLS), &["arenaperm"]);
    t.public_cap_conf();
    let op = t.join("Zone Op", "0");
    assert_eq!(t.arena_of(op).as_deref(), Some("0"), "has the capability");
    t.request("b_alice", "duel");
    let alice = t.join("Alice", "duel");
    assert_eq!(t.arena_of(alice).as_deref(), Some("duel"));
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "invite", "invited": []}),
    );
    let carol = t.join("Carol", "taken");
    assert_eq!(t.arena_of(carol).as_deref(), Some("taken"));

    let bob = t.join("Bob", "0");
    let helpful = t.join("Helpful", "duel");
    for _ in 0..100 {
        t.tick();
    }
    assert_eq!(t.arena_of(bob).as_deref(), Some("taken"), "not duel");
    assert!(t.playing(bob));
    assert_eq!(t.arena_of(helpful).as_deref(), Some("taken"), "not 0");
    assert!(t.playing(helpful));
}

/// How many fresh zones the order tests try: the arena table's order must
/// not change from one zone (or run) to the next (oss-server#734).
const ORDER_RUNS: usize = 8;

/// A zone where `staff` needs a capability only staff have, `arenaperm` runs,
/// and `Bob` asks for `staff` once `before` has put the others in place.
fn refused_from_staff(before: impl Fn(&mut T)) -> (T, PlayerId) {
    let mut t = T::new(CONTROLS);
    write(
        &t.dir,
        "arenas/staff/arena.conf",
        b"[Lua]\nModules =\n[General]\nNeedCap = zonelink_arenas\n",
    );
    oss_server::module::insert(&mut t.zone, "arenaperm").expect("load arenaperm");
    before(&mut t);
    let bob = t.join("Bob", "staff");
    for _ in 0..30 {
        t.tick();
    }
    (t, bob)
}

/// #734: `arenaperm` sends a refused player to a public arena before any
/// other, whichever was made first, every time.
#[test]
fn arenaperm_sends_a_refused_player_to_a_public_arena_first() {
    for _ in 0..ORDER_RUNS {
        let (t, bob) = refused_from_staff(|t| {
            let carol = t.join("Carol", "taken");
            let alice = t.join("Alice", "0");
            assert_eq!(t.arena_of(carol).as_deref(), Some("taken"));
            assert_eq!(t.arena_of(alice).as_deref(), Some("0"));
        });
        assert_eq!(
            t.arena_of(bob).as_deref(),
            Some("0"),
            "a public arena first"
        );
    }
}

/// #734: among arenas that aren't public, `arenaperm` takes the one made
/// first, every time.
#[test]
fn arenaperm_sends_a_refused_player_to_the_arena_made_first() {
    for _ in 0..ORDER_RUNS {
        let (t, bob) = refused_from_staff(|t| {
            let carol = t.join("Carol", "taken");
            let helpful = t.join("Helpful", "other");
            assert_eq!(t.arena_of(carol).as_deref(), Some("taken"));
            assert_eq!(t.arena_of(helpful).as_deref(), Some("other"));
        });
        assert_eq!(t.arena_of(bob).as_deref(), Some("taken"), "made first");
        let (t, bob) = refused_from_staff(|t| {
            let helpful = t.join("Helpful", "other");
            let carol = t.join("Carol", "taken");
            assert_eq!(t.arena_of(helpful).as_deref(), Some("other"));
            assert_eq!(t.arena_of(carol).as_deref(), Some("taken"));
        });
        assert_eq!(t.arena_of(bob).as_deref(), Some("other"), "made first");
    }
}

/// #734: the required-packs refusal takes the arena made first too.
#[test]
fn the_packs_refusal_sends_a_player_to_the_arena_made_first() {
    for _ in 0..ORDER_RUNS {
        let mut t = T::new(CONTROLS);
        t.public_needs_packs();
        let carol = t.join("Carol", "taken");
        let helpful = t.join("Helpful", "other");
        assert_eq!(t.arena_of(carol).as_deref(), Some("taken"));
        assert_eq!(t.arena_of(helpful).as_deref(), Some("other"));
        let bob = t.join("Bob", "0");
        for _ in 0..30 {
            t.tick();
        }
        assert_eq!(t.arena_of(bob).as_deref(), Some("taken"), "made first");
    }
}

/// #734: a player kept out of an invite-only arena, with no way back and no
/// public arena running, goes to the arena made first.
#[test]
fn a_player_kept_out_goes_to_the_arena_made_first() {
    for _ in 0..ORDER_RUNS {
        let mut t = T::new(CONTROLS);
        t.request("b_alice", "duel");
        let alice = t.join("Alice", "duel");
        assert_eq!(t.arena_of(alice).as_deref(), Some("duel"));
        t.ok(
            "b_alice",
            "set_arena_privacy",
            json!({"name": "duel", "privacy": "invite", "invited": []}),
        );
        let carol = t.join("Carol", "taken");
        let helpful = t.join("Helpful", "other");
        assert_eq!(t.arena_of(carol).as_deref(), Some("taken"));
        assert_eq!(t.arena_of(helpful).as_deref(), Some("other"));
        let bob = t.join("Bob", "duel");
        for _ in 0..30 {
            t.tick();
        }
        assert_eq!(t.arena_of(bob).as_deref(), Some("taken"), "made first");
    }
}

#[test]
fn a_hidden_arena_is_entered_by_name_but_not_listed() {
    let mut t = T::new(CONTROLS);
    t.request("b_alice", "duel");
    t.ok(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "hidden"}),
    );
    let bob = t.join("Bob", "duel");
    assert_eq!(t.arena_of(bob).as_deref(), Some("duel"), "anyone gets in");
    let carol = t.join("Carol", "0");
    assert!(!arenaown::controls::listed(&mut t.zone, carol, "duel"));
    let alice = t.join("Alice", "0");
    assert!(arenaown::controls::listed(&mut t.zone, alice, "duel"));
    // co-mods may not change the privacy; the change ops need OwnerControls
    t.ok(
        "b_alice",
        "add_arena_comod",
        json!({"name": "duel", "player": "Bob"}),
    );
    let e = t.err(
        "b_bob",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "open"}),
    );
    assert_eq!(e["code"], "forbidden");
    // controls are kept with the records
    let dir = t.dir.clone();
    t.keep = true;
    drop(t);
    let mut again = T::open(dir);
    let c = again.ok("b_alice", "arena_controls", json!({"name": "duel"}));
    assert_eq!(c["privacy"], "hidden");
    let mut off = T::new("");
    off.request("b_alice", "duel");
    let e = off.err(
        "b_alice",
        "set_arena_privacy",
        json!({"name": "duel", "privacy": "hidden"}),
    );
    assert_eq!(e["code"], "forbidden", "without OwnerControls");
}

#[test]
fn a_restart_now_sends_everyone_back_in() {
    let mut t = T::new(CONTROLS);
    t.request("b_alice", "duel");
    let bob = t.join("Bob", "duel");
    let id = t
        .zone
        .players
        .get(bob)
        .and_then(|p| p.arena)
        .expect("arena");
    let (res, events) = t.op("b_alice", "restart_arena", json!({"name": "duel"}));
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(events[0].change, Some(json!({"what": "restarted"})));
    assert_ne!(
        t.zone.arenas.get(id).map(|a| a.status),
        Some(oss_server::arena::ArenaStatus::Running),
        "taken down to be built again"
    );
    t.tick();
    assert!(t.texts(bob).iter().any(|m| m.contains("restarting")));
    // the arena reaper runs every 170 ticks
    for _ in 0..400 {
        t.tick();
    }
    assert_eq!(t.arena_of(bob).as_deref(), Some("duel"), "back in");
    // an arena nobody is in is not running
    let mut quiet = T::new(CONTROLS);
    quiet.request("b_alice", "duel");
    let e = quiet.err("b_alice", "restart_arena", json!({"name": "duel"}));
    assert_eq!(e["code"], "not_running");
}

#[test]
fn a_restart_set_for_later_warns_then_takes_place() {
    let mut t = T::new(CONTROLS);
    t.request("b_alice", "duel");
    let bob = t.join("Bob", "duel");
    let t0 = 2_000_000_000;
    t.at(t0);
    let c = t.ok(
        "b_alice",
        "restart_arena",
        json!({"name": "duel", "at": t0 + 120}),
    );
    assert_eq!(c["restart_at"], t0 + 120);
    t.texts(bob);
    t.at(t0 + 30);
    assert!(t.texts(bob).is_empty());
    t.at(t0 + 61);
    let warned = t.texts(bob);
    assert!(
        warned.iter().any(|m| m.contains("in a minute")),
        "{warned:?}"
    );
    t.at(t0 + 62);
    assert!(t.texts(bob).is_empty(), "warned once");
    t.at(t0 + 120);
    let log = t
        .zone
        .res
        .get::<ArenaOwn>()
        .expect("module")
        .book()
        .log
        .clone();
    let last = log.last().expect("event");
    assert_eq!(
        (last.by.as_deref(), last.change.clone()),
        (None, Some(json!({"what": "restarted"})))
    );
    let c = t.ok("b_alice", "arena_controls", json!({"name": "duel"}));
    assert_eq!(c["restart_at"], Value::Null);
    for _ in 0..400 {
        t.tick();
    }
    assert_eq!(t.arena_of(bob).as_deref(), Some("duel"));
    // cancelled: nothing happens
    t.ok(
        "b_alice",
        "restart_arena",
        json!({"name": "duel", "at": t0 + 600}),
    );
    t.ok("b_alice", "cancel_restart", json!({"name": "duel"}));
    let before = t
        .zone
        .res
        .get::<ArenaOwn>()
        .expect("module")
        .book()
        .log
        .len();
    t.at(t0 + 600);
    let after = t
        .zone
        .res
        .get::<ArenaOwn>()
        .expect("module")
        .book()
        .log
        .len();
    assert_eq!(before, after);
}

#[test]
fn the_greeting_and_timed_messages() {
    let mut t = T::new(CONTROLS);
    t.request("b_alice", "duel");
    let t0 = 2_000_000_000;
    t.at(t0);
    t.ok(
        "b_alice",
        "set_arena_messages",
        json!({"name": "duel", "greeting": "Welcome to the duel.", "timed": [{"text": "Duels at noon.", "every": 300}]}),
    );
    let bob = t.join("Bob", "duel");
    assert!(t.texts(bob).iter().any(|m| m == "Welcome to the duel."));
    t.at(t0 + 299);
    assert!(!t.texts(bob).iter().any(|m| m == "Duels at noon."));
    t.at(t0 + 300);
    assert!(t.texts(bob).iter().any(|m| m == "Duels at noon."));
    // a time that passes with no one there is skipped, not sent later
    t.go(bob, "0");
    t.at(t0 + 600);
    t.go(bob, "duel");
    t.texts(bob);
    t.at(t0 + 650);
    assert!(!t.texts(bob).iter().any(|m| m == "Duels at noon."));
    t.at(t0 + 900);
    assert!(t.texts(bob).iter().any(|m| m == "Duels at noon."));
    let e = t.err(
        "b_alice",
        "set_arena_messages",
        json!({"name": "duel", "timed": [{"text": "Spam.", "every": 60}]}),
    );
    assert_eq!(
        (e["limit"].as_str(), e["index"].as_u64()),
        (Some("message_secs"), Some(0))
    );
}
