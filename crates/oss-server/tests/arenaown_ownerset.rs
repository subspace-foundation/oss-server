//! `?ownerset` and in-zone settings writes (oss-server#322): one write path
//! with a site's `set_arena_settings`, so both refuse the same things, share
//! the per-minute limit and log the change; removing the owner's value
//! brings the template's back; the command works only for a logged-in owner.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::wire::FixedStr;
use oss_server::commands::{Invocation, Target};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown::{self, settings_cmd};
use oss_server::modules::core as core_mod;
use oss_server::modules::pack_archive;
use oss_server::modules::zonelink::arenas::{Event, Kind};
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

fn change(section: &str, key: &str, value: Option<&str>) -> Vec<(String, String, Option<String>)> {
    vec![(section.to_owned(), key.to_owned(), value.map(str::to_owned))]
}

fn site(section: &str, key: &str, value: Option<&str>) -> Value {
    json!({"name": "duel", "changes": [{"section": section, "key": key, "value": value}]})
}

impl T {
    /// An in-zone write, as `?ownerset` and modules make it.
    fn game(
        &mut self,
        player: &str,
        section: &str,
        key: &str,
        value: Option<&str>,
    ) -> Result<writes::SettingsWritten, String> {
        arenaown::set_settings(&mut self.zone, "Duel", player, &change(section, key, value))
            .map_err(|e| e.code)
    }

    fn log_len(&mut self) -> usize {
        let book = arenaown::take_book(&mut self.zone);
        let n = book.log.len();
        arenaown::put_book(&mut self.zone, book);
        n
    }

    fn ownerset(&mut self, p: PlayerId, params: &str) {
        let arena = self.zone.players.get(p).and_then(|p| p.arena);
        settings_cmd::c_ownerset(
            &mut self.zone,
            &Invocation {
                name: "ownerset",
                params,
                sender: p,
                arena,
                target: Target::None,
            },
        );
    }
}

#[test]
fn an_in_zone_write_changes_the_arena_logs_it_and_says_what_it_replaced() {
    let mut t = T::new("");
    let before = t.log_len();
    let w = t
        .game("Alice", "misc", "greetmessage", Some("Hi"))
        .expect("written");
    assert_eq!(t.setting("Misc", "GreetMessage").as_deref(), Some("Hi"));
    assert_eq!(
        w.before,
        change("Misc", "GreetMessage", None),
        "the owner had no value: None"
    );
    assert_eq!(w.event.kind, Kind::Changed);
    assert_eq!(w.event.by.as_deref(), Some("alice"));
    assert_eq!(t.log_len(), before + 1, "in the arena log");

    let w = t
        .game("alice", "Misc", "GreetMessage", Some("Again"))
        .expect("written");
    assert_eq!(w.before, change("Misc", "GreetMessage", Some("Hi")));
    // writing back what it replaced undoes it exactly: here, removing it
    let w = t
        .game("alice", "Misc", "GreetMessage", None)
        .expect("removed");
    assert_eq!(w.before, change("Misc", "GreetMessage", Some("Again")));
    assert_eq!(
        t.setting("Misc", "GreetMessage").as_deref(),
        Some("Hello."),
        "the template's again"
    );
}

#[test]
fn site_and_game_refuse_the_same_things() {
    let mut t = T::new("");
    let cases: [(&str, &str, &str, Option<&str>); 4] = [
        ("b_bob", "Misc", "GreetMessage", Some("x")), // not the owner
        ("b_alice", "General", "Map", Some("x.lvl")), // not an owner setting
        ("b_alice", "Ship1", "InitialSpeed", Some("-1")), // doesn't fit
        ("b_alice", "Ship1", "InitialSpeed", Some("9999")),
    ];
    for (binding, s, k, v) in cases {
        let player = t.bindings[binding].clone();
        let from_site = t.err(binding, "set_arena_settings", site(s, k, v), None);
        let from_game = t.game(&player, s, k, v).expect_err("refused");
        assert_eq!(from_game, from_site, "{binding} {s}:{k}");
    }
    assert_eq!(t.setting("Ship1", "InitialSpeed"), None, "nothing written");
    // staff may, as from the site
    t.game("Zone Op", "Ship1", "InitialSpeed", Some("10"))
        .expect("staff");
    assert_eq!(
        t.game(
            "Alice",
            "Ship1",
            "InitialSpeed",
            Some("x".repeat(2000).as_str())
        )
        .expect_err("too long"),
        "bad_request"
    );
}

#[test]
fn site_and_game_share_the_minute() {
    let mut t = T::new("WritesPerMinute = 2");
    t.ok(
        "b_alice",
        "set_arena_settings",
        site("Ship1", "InitialSpeed", Some("1")),
        None,
    );
    t.game("alice", "Ship1", "InitialSpeed", Some("2"))
        .expect("second");
    assert_eq!(
        t.game("alice", "Ship1", "InitialSpeed", Some("3"))
            .expect_err("third"),
        "limit_reached"
    );
    assert_eq!(
        t.err(
            "b_alice",
            "set_arena_settings",
            site("Ship1", "InitialSpeed", Some("4")),
            None
        ),
        "limit_reached"
    );
}

#[test]
fn the_command_is_for_a_logged_in_owner_in_their_arena() {
    let mut t = T::new("");
    let alice = t.join("Alice", "duel");
    // not logged in: never an owner, nothing changes
    t.ownerset(alice, "Misc:GreetMessage Hijacked");
    assert_eq!(t.setting("Misc", "GreetMessage").as_deref(), Some("Hello."));

    if let Some(p) = t.zone.players.get_mut(alice) {
        p.authenticated = true;
    }
    t.ownerset(alice, "Misc:GreetMessage Welcome home");
    assert_eq!(
        t.setting("Misc", "GreetMessage").as_deref(),
        Some("Welcome home")
    );
    t.ownerset(alice, "Misc:GreetMessage -");
    assert_eq!(t.setting("Misc", "GreetMessage").as_deref(), Some("Hello."));

    // someone else, logged in, is not the owner
    let bob = t.join("Bob", "duel");
    if let Some(p) = t.zone.players.get_mut(bob) {
        p.authenticated = true;
    }
    t.ownerset(bob, "Misc:GreetMessage Mine now");
    assert_eq!(t.setting("Misc", "GreetMessage").as_deref(), Some("Hello."));
}
