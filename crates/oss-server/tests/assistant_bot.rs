//! The Assistant bot (oss-server#324) in a zone, with a fake provider: off
//! without a key; one spectating bot per occupied arena that never plays and
//! leaves with the last player; its name reserved; fake players left out of
//! player counts; who may ask, checked again right before each write; exact
//! undo; names kept from the provider.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown;
use oss_server::modules::assistant::bot::{self, Asker, HELP, Job, NAME, NOT_ALLOWED};
use oss_server::modules::assistant::prompt::{Proposal, Request};
use oss_server::modules::assistant::provider::{Answer, Proposing, Provider};
use oss_server::modules::assistant::service::UNSAFE_NAMES;
use oss_server::modules::assistant::validate::Proposed;
use oss_server::modules::core as core_mod;
use oss_server::modules::game;
use oss_server::modules::zonelink::live::LiveZone;
use oss_server::modules::zonelink::ops::ZoneView;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId, PlayerStatus, Ship};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

const GLOBAL: &str = "[Directory]\nName = Invented Zone\n[Arenas]\nOwnerWrites = settings\nOwnerSettings = Misc:GreetMessage text 40, Ship1:InitialSpeed int 0 5000\n";

/// A provider that answers with `next` and keeps every request.
struct FakeProvider {
    seen: Mutex<Vec<Request>>,
    next: Mutex<Proposal>,
}

impl Provider for FakeProvider {
    fn model(&self) -> &str {
        "gpt-4.1-mini"
    }

    fn propose(&self, request: Request, _max_output_tokens: u32) -> Proposing {
        self.seen.lock().expect("lock").push(request);
        let p = self.next.lock().expect("lock").clone();
        Box::pin(async move {
            Answer {
                proposal: Some(p),
                usage: Some((100, 50)),
                calls: 1,
            }
        })
    }
}

/// Asks at once, on the caller's thread.
struct Now;

impl Asker for Now {
    fn ask(&self, zone: &mut Zone, job: Job) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let outcome = rt.block_on(job.service.ask(&job.catalogue, &job.caps, job.ask));
        (job.done)(zone, outcome);
    }
}

struct T {
    zone: Zone,
    dir: PathBuf,
    lo: Loopback,
    t: u64,
    bindings: BTreeMap<String, String>,
    n: u32,
    provider: Arc<FakeProvider>,
}

impl Drop for T {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn write(dir: &std::path::Path, p: &str, data: &[u8]) {
    let p = dir.join(p);
    std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    std::fs::write(&p, data).expect("write");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).expect("mode");
    }
}

fn proposal(value: &str) -> Proposal {
    Proposal {
        say: "A warmer greeting.".into(),
        changes: vec![Proposed {
            section: "Misc".into(),
            key: "GreetMessage".into(),
            value: value.into(),
            why: "friendlier".into(),
        }],
    }
}

impl T {
    /// A zone whose `[Assistant]` is `assistant` (`None`: no section), with
    /// Alice's arena `duel`, and the fake provider installed when the module
    /// turned on.
    fn new(assistant: Option<&str>) -> T {
        Self::with_global(assistant, GLOBAL)
    }

    fn with_global(assistant: Option<&str>, global: &str) -> T {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("assistant-bot-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = |p: &str, data: &[u8]| write(&dir, p, data);
        let section = assistant.map_or(String::new(), |a| format!("[Assistant]\n{a}\n"));
        w("conf/global.conf", format!("{global}{section}").as_bytes());
        // not a real key: the fake provider never sends it anywhere
        w("conf/assistant.key", b"test-key-not-real\n");
        w(
            "conf/groupdef.conf",
            b"[default]\ncmd_go\ncmd_ai\ncmd_arena\n[arenaowner]\ncmd_go\ncmd_ai\n[arenacomod]\ncmd_go\ncmd_ai\n[sysop]\ncmd_go\ncmd_ai\nzonelink_arenas\n",
        );
        w("conf/staff.conf", b"[(global)]\nzone op = sysop\n");
        w(
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        );
        w(
            "arenas/(default)/arena.conf",
            b"[Lua]\nModules =\n[Misc]\nGreetMessage = Hello.\n",
        );
        w(
            "arena-templates/default/arena.conf",
            b"; the default template\n[Misc]\nGreetMessage = Hello.\n[Lua]\nModules =\n",
        );
        let zone = ServerBuilder::new(&dir)
            .modules(
                DEFAULT_MODULES
                    .iter()
                    .copied()
                    .chain(["arenaown", "fake", "assistant"]),
            )
            .build_zone()
            .expect("zone");
        let bindings = [
            ("b_op", "Zone Op"),
            ("b_alice", "Alice"),
            ("b_bob", "Bob"),
            ("b_carol", "Carol"),
        ]
        .into_iter()
        .map(|(b, n)| (b.to_owned(), n.to_owned()))
        .collect();
        let provider = Arc::new(FakeProvider {
            seen: Mutex::new(Vec::new()),
            next: Mutex::new(proposal("Welcome")),
        });
        let mut t = T {
            zone,
            dir,
            lo: Loopback::default(),
            t: 0,
            bindings,
            n: 0,
            provider,
        };
        if t.zone.res.get::<bot::Bot>().is_some() {
            bot::install(&mut t.zone, t.provider.clone(), Arc::new(Now));
        }
        t.ok(
            "b_alice",
            "request_arena",
            json!({"name": "duel", "pitch": "a place to duel"}),
        );
        t
    }

    fn op(&mut self, binding: &str, op: &str, args: Value) -> Value {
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
        serde_json::to_value(res).expect("res")
    }

    fn ok(&mut self, binding: &str, op: &str, args: Value) {
        let res = self.op(binding, op, args);
        assert!(res["error"].is_null(), "{op}: {res}");
    }

    fn setting(&mut self, section: &str, key: &str) -> Option<String> {
        let cfg = self.zone.cfg.open_arena("duel").expect("cfg");
        cfg.get(section, key).map(str::to_owned)
    }

    /// The base name of the arena `p` is in.
    fn basename(&self, p: PlayerId) -> String {
        self.zone
            .players
            .get(p)
            .and_then(|p| p.arena)
            .and_then(|a| self.zone.arenas.get(a))
            .map(|a| a.basename.clone())
            .expect("in an arena")
    }

    /// The value the arena `p` is in reads for `section:key`.
    fn live_setting(&mut self, p: PlayerId, section: &str, key: &str) -> Option<String> {
        let a = self.arena_of(p);
        self.zone
            .arenas
            .get(a)
            .and_then(|a| a.cfg.get(section, key))
            .map(str::to_owned)
    }

    /// What is in the file `rel` of the zone's folder.
    fn file(&self, rel: &str) -> String {
        std::fs::read_to_string(self.dir.join(rel)).expect("read")
    }

    fn log_len(&mut self) -> usize {
        let book = arenaown::take_book(&mut self.zone);
        let n = book.log.len();
        arenaown::put_book(&mut self.zone, book);
        n
    }

    fn sent(&self) -> usize {
        self.provider.seen.lock().expect("lock").len()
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

    /// A player who logged in with a password.
    fn member(&mut self, name: &str, arena: &str) -> PlayerId {
        let p = self.join(name, arena);
        if let Some(pl) = self.zone.players.get_mut(p) {
            pl.authenticated = true;
        }
        p
    }

    /// A player whose group is the one the staff list gives them, as it is
    /// after a real login: `member` is authenticated after the fact, so its
    /// group is still the default one.
    fn staff(&mut self, name: &str, arena: &str) -> PlayerId {
        let p = self.member(name, arena);
        oss_server::modules::capman::regroup(&mut self.zone, p);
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

    fn arena_of(&self, p: PlayerId) -> oss_server::arena::ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|p| p.arena)
            .expect("in an arena")
    }

    /// The bot of `p`'s arena.
    fn bot(&self, p: PlayerId) -> PlayerId {
        bot::bot_in(&self.zone, self.arena_of(p)).expect("a bot")
    }

    /// `p` sends chat of `kind` (to `pid` for a private message).
    fn chat(&mut self, p: PlayerId, kind: u8, pid: i16, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind,
            sound: 0,
            pid,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick();
    }

    /// `p` sends the bot a private message.
    fn pm(&mut self, p: PlayerId, text: &str) -> Vec<String> {
        self.heard(p);
        let b = self.bot(p);
        self.chat(p, chat_type::PRIVATE, b.0 as i16, text);
        self.heard(p)
    }

    /// What the bot said to `p` since last asked.
    fn heard(&mut self, p: PlayerId) -> Vec<String> {
        self.tick();
        let bot = self
            .zone
            .players
            .get(p)
            .and_then(|pl| pl.arena)
            .and_then(|a| bot::bot_in(&self.zone, a));
        let mut out = Vec::new();
        for (d, _) in self.lo.take(p) {
            if d.first() == Some(&s2c::kind::CHAT) {
                let c = S2CChat::decode(&d).expect("chat").0;
                if c.kind == chat_type::PRIVATE && bot.is_some_and(|b| c.pid == b.0 as i16) {
                    out.push(String::from_utf8_lossy(&c.text).into_owned());
                }
            }
        }
        out
    }
}

fn has(lines: &[String], text: &str) -> bool {
    lines.iter().any(|l| l.contains(text))
}

// ---- on, the bot, its name and counts --------------------------------------

#[test]
fn off_without_a_key() {
    for assistant in [None, Some("KeyFile = conf/missing.key")] {
        let mut t = T::new(assistant);
        assert!(t.zone.res.get::<bot::Bot>().is_none(), "{assistant:?}");
        let alice = t.member("Alice", "duel");
        let a = t.arena_of(alice);
        assert_eq!(bot::bot_in(&t.zone, a), None, "no bot");
        assert_eq!(t.sent(), 0);
    }
}

#[test]
fn one_spectating_bot_per_occupied_arena_that_leaves_with_the_last_player() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    let alice = t.member("Alice", "duel");
    let duel = t.arena_of(alice);
    let b = t.bot(alice);
    let p = t.zone.players.get(b).expect("the bot");
    assert_eq!((p.name.as_str(), p.kind), (NAME, ClientKind::Fake));
    assert_eq!(p.ship, Ship::SPEC);
    assert_eq!(p.freq, 8025, "the spectator frequency");

    let bob = t.member("Bob", "other");
    let other = t.bot(bob);
    assert_ne!(other, b, "one bot an arena");

    // whatever changes its ship, it goes back to spectating
    game::set_ship_and_freq(&mut t.zone, b, Ship(0), 0);
    let p = t.zone.players.get(b).expect("the bot");
    assert_eq!((p.ship, p.freq), (Ship::SPEC, 8025));

    // a second player, then both leave: it stays, then goes
    let carol = t.member("Carol", "duel");
    t.go(alice, "other");
    assert_eq!(bot::bot_in(&t.zone, duel), Some(b), "Carol is still there");
    t.go(carol, "other");
    assert_eq!(
        bot::bot_in(&t.zone, duel),
        None,
        "gone with the last player"
    );
    assert!(
        t.zone
            .players
            .get(b)
            .is_none_or(|p| p.kind != ClientKind::Fake),
        "the fake player ended"
    );
}

#[test]
fn nobody_logs_in_with_the_bots_name() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    // spaces around the name are trimmed at login, so these are all its name
    for name in [
        "Assistant",
        "assistant",
        "Assistant ",
        "Assistant  ",
        " assistant",
    ] {
        let p = t.join(name, "duel");
        let playing = t
            .zone
            .players
            .get(p)
            .is_some_and(|p| p.status == PlayerStatus::Playing && p.arena.is_some());
        assert!(!playing, "{name} refused");
    }
    let alice = t.member("Alice", "duel");
    assert!(
        t.zone
            .players
            .get(alice)
            .is_some_and(|p| p.status == PlayerStatus::Playing)
    );
}

#[test]
fn the_links_counts_leave_the_bot_out() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    let alice = t.member("Alice", "duel");
    t.bot(alice);
    let bindings = BTreeMap::new();
    let mut live = LiveZone {
        zone: &mut t.zone,
        bindings: &bindings,
    };
    assert_eq!(live.players(), 1, "Alice, not the bot");
    let duel = live
        .arenas()
        .into_iter()
        .find(|a| a.name == "duel")
        .expect("duel");
    assert_eq!(duel.players, 1);
}

#[test]
fn the_zone_list_population_leaves_the_bot_out() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    let alice = t.member("Alice", "duel");
    t.bot(alice);
    let snap = oss_server::ping::PingSnapshot::build(&t.zone);
    assert_eq!((snap.total, snap.playing), (1, 0), "Alice, not the bot");
    assert_eq!(snap.by_basename.get("duel"), Some(&1));
}

#[test]
fn the_arena_list_leaves_the_bot_out() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    let alice = t.member("Alice", "duel");
    t.bot(alice);
    t.heard(alice);
    t.chat(alice, chat_type::PUBLIC, 0, "?arena");
    t.tick();
    let list =
        t.lo.take(alice)
            .into_iter()
            .find(|(d, _)| d.first() == Some(&s2c::kind::ARENA_LIST))
            .map(|(d, _)| s2c::ArenaList::decode(&d).expect("decode"))
            .expect("an arena list");
    let duel = list
        .arenas
        .iter()
        .find(|a| a.name == b"duel")
        .expect("duel");
    assert_eq!(duel.population, -1, "Alice, not the bot");
}

// ---- messages and who may ask ------------------------------------------------

#[test]
fn messages_arrive_by_private_message_remote_message_and_ai() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    let bob = t.member("Bob", "duel");
    assert!(has(&t.pm(bob, "help"), HELP[0]), "private message");
    t.chat(bob, chat_type::REMOTE_PRIVATE, 0, &format!(":{NAME}:help"));
    assert!(has(&t.heard(bob), HELP[0]), "remote private message");
    t.chat(bob, chat_type::PUBLIC, 0, "?ai help");
    assert!(has(&t.heard(bob), HELP[0]), "?ai");
    // help asks owners not to type names
    assert!(HELP.iter().any(|l| l.contains("names")));
}

#[test]
fn only_a_logged_in_owner_may_ask_and_others_hear_so_rarely() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    let bob = t.member("Bob", "duel");
    assert_eq!(t.pm(bob, "make the greeting warmer"), [NOT_ALLOWED]);
    assert!(t.pm(bob, "please?").is_empty(), "at most every ten minutes");
    assert_eq!(t.sent(), 0, "nothing sent for Bob");

    let alice = t.join("Alice", "duel");
    t.pm(alice, "make the greeting warmer");
    assert_eq!(t.sent(), 0, "not logged in: never the owner");

    let alice2 = t.member("Alice", "duel");
    let said = t.pm(alice2, "make the greeting warmer");
    assert_eq!(t.sent(), 1);
    assert!(
        has(&said, "Misc:GreetMessage  Hello. -> Welcome"),
        "{said:?}"
    );
    assert!(has(&said, "Reply yes"));
}

#[test]
fn yes_applies_through_the_owner_path_and_undo_removes_a_value_the_owner_did_not_have() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    let alice = t.member("Alice", "duel");
    let log = t.log_len();
    t.pm(alice, "make the greeting warmer");
    assert_eq!(
        t.setting("Misc", "GreetMessage").as_deref(),
        Some("Hello."),
        "not before yes"
    );
    let said = t.pm(alice, "yes");
    assert!(has(&said, "Applied"), "{said:?}");
    assert_eq!(
        t.setting("Misc", "GreetMessage").as_deref(),
        Some("Welcome")
    );
    assert_eq!(t.log_len(), log + 1, "in the arena log");

    let said = t.pm(alice, "undo");
    assert!(has(&said, "Undone"), "{said:?}");
    assert_eq!(
        t.setting("Misc", "GreetMessage").as_deref(),
        Some("Hello."),
        "the template's again"
    );
    let dir = arenaown::owner::arena_dir(&t.zone, "duel").expect("dir");
    assert!(
        arenaown::owner::load(&dir)
            .settings
            .iter()
            .all(|(_, k, _)| k != "GreetMessage"),
        "no owner value left"
    );
    assert_eq!(t.log_len(), log + 2, "the undo in the log too");
    assert!(has(&t.pm(alice, "undo"), "Nothing to undo"));
    let said = t.pm(alice, "log");
    assert!(
        has(&said, "undo") && has(&said, "applied, undone"),
        "{said:?}"
    );
}

#[test]
fn undo_writes_back_an_earlier_owner_value() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    let alice = t.member("Alice", "duel");
    arenaown::set_settings(
        &mut t.zone,
        "duel",
        "alice",
        &[("Misc".into(), "GreetMessage".into(), Some("Mine".into()))],
    )
    .expect("the owner's own value");
    t.pm(alice, "make the greeting warmer");
    t.pm(alice, "yes");
    assert_eq!(
        t.setting("Misc", "GreetMessage").as_deref(),
        Some("Welcome")
    );
    t.pm(alice, "undo");
    assert_eq!(t.setting("Misc", "GreetMessage").as_deref(), Some("Mine"));
}

#[test]
fn rights_are_checked_again_right_before_yes_writes() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    let alice = t.member("Alice", "duel");
    t.pm(alice, "make the greeting warmer");
    // the proposal waits under the name: someone using the name without the
    // password since may not apply it, though the owner write path, which
    // takes a name, would
    if let Some(p) = t.zone.players.get_mut(alice) {
        p.authenticated = false;
    }
    let said = t.pm(alice, "yes");
    assert!(!has(&said, "Applied"), "{said:?}");
    assert_eq!(t.setting("Misc", "GreetMessage").as_deref(), Some("Hello."));

    // and an owner no longer the owner changes nothing either
    if let Some(p) = t.zone.players.get_mut(alice) {
        p.authenticated = true;
    }
    t.member("Bob", "duel");
    t.pm(alice, "make the greeting warmer");
    t.ok(
        "b_op",
        "transfer_arena",
        json!({"name": "duel", "to": "Bob"}),
    );
    assert!(!has(&t.pm(alice, "yes"), "Applied"));
    assert_eq!(t.setting("Misc", "GreetMessage").as_deref(), Some("Hello."));
}

#[test]
fn rights_are_checked_again_right_before_undo_writes() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key\nCoModsMayAsk = 1"));
    let alice = t.member("Alice", "duel");
    t.ok(
        "b_alice",
        "add_arena_comod",
        json!({"name": "duel", "player": "Carol"}),
    );
    let carol = t.member("Carol", "duel");
    t.pm(alice, "make the greeting warmer");
    t.pm(alice, "yes");
    t.ok(
        "b_alice",
        "remove_arena_comod",
        json!({"name": "duel", "player": "Carol"}),
    );
    let said = t.pm(carol, "undo");
    assert!(!has(&said, "Undone"), "{said:?}");
    assert_eq!(
        t.setting("Misc", "GreetMessage").as_deref(),
        Some("Welcome")
    );

    // the owner, no longer logged in, may not undo, though the owner write
    // path, which takes a name, would
    if let Some(p) = t.zone.players.get_mut(alice) {
        p.authenticated = false;
    }
    assert!(!has(&t.pm(alice, "undo"), "Undone"));
    assert_eq!(
        t.setting("Misc", "GreetMessage").as_deref(),
        Some("Welcome")
    );
}

#[test]
fn with_co_moderators_off_an_active_one_may_not_undo() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    let alice = t.member("Alice", "duel");
    t.ok(
        "b_alice",
        "add_arena_comod",
        json!({"name": "duel", "player": "Carol"}),
    );
    let carol = t.member("Carol", "duel");
    t.pm(alice, "make the greeting warmer");
    t.pm(alice, "yes");
    // the owner write path lets an active co-moderator write; the bot doesn't
    let said = t.pm(carol, "undo");
    assert!(!has(&said, "Undone"), "{said:?}");
    assert_eq!(
        t.setting("Misc", "GreetMessage").as_deref(),
        Some("Welcome")
    );
}

#[test]
fn co_moderators_ask_only_when_the_zone_lets_them() {
    // off by default
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    t.ok(
        "b_alice",
        "add_arena_comod",
        json!({"name": "duel", "player": "Carol"}),
    );
    let carol = t.member("Carol", "duel");
    assert_eq!(t.pm(carol, "make the greeting warmer"), [NOT_ALLOWED]);
    assert_eq!(t.sent(), 0);

    // on: an active co-moderator may
    let mut t = T::new(Some("KeyFile = conf/assistant.key\nCoModsMayAsk = yes"));
    t.ok(
        "b_alice",
        "add_arena_comod",
        json!({"name": "duel", "player": "Carol"}),
    );
    let carol = t.member("Carol", "duel");
    t.pm(carol, "make the greeting warmer");
    assert_eq!(t.sent(), 1);
    assert!(has(&t.pm(carol, "yes"), "Applied"));
    assert_eq!(
        t.setting("Misc", "GreetMessage").as_deref(),
        Some("Welcome")
    );

    // on, before the write: no longer one, refused
    t.pm(carol, "make the greeting warmer");
    t.ok(
        "b_alice",
        "remove_arena_comod",
        json!({"name": "duel", "player": "Carol"}),
    );
    *t.provider.next.lock().expect("lock") = proposal("Again");
    assert!(!has(&t.pm(carol, "yes"), "Applied"));
    assert_eq!(
        t.setting("Misc", "GreetMessage").as_deref(),
        Some("Welcome")
    );

    // on: a co-moderator no longer active may not ask (a suspended arena
    // keeps everyone out, so no one asks from inside one)
    let sent = t.sent();
    assert_eq!(t.pm(carol, "make the greeting warmer"), [NOT_ALLOWED]);
    assert_eq!(t.sent(), sent, "inactive");
}

// ---- an arena with no owner record ------------------------------------------------

/// `(public)` has no owner record, so it has no owner to ask: only staff may
/// change it, and its changes go to the settings file its arena reads as
/// `?seta` does (oss-server#441).
#[test]
fn staff_may_change_an_arena_with_no_owner_record() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    let op = t.staff("zone op", "0");
    assert_eq!(t.basename(op), "(public)");
    assert!(!arenaown::has_record(&t.zone, "(public)"));

    let said = t.pm(op, "make the greeting warmer");
    assert!(
        has(&said, "Misc:GreetMessage  Hello. -> Welcome"),
        "{said:?}"
    );
    assert!(has(&said, "Reply yes"));
    let said = t.pm(op, "yes");
    assert!(has(&said, "Applied in (public)"), "{said:?}");
    assert_eq!(
        t.live_setting(op, "Misc", "GreetMessage").as_deref(),
        Some("Welcome"),
        "the arena reads it"
    );
    // as ?seta writes it, and says who asked; in the public arenas' own
    // configuration, which includes what they read before
    let text = t.file("arenas/(public)/arena.conf");
    assert!(text.contains("#include "), "{text}");
    assert!(text.contains("Misc:GreetMessage = Welcome"), "{text}");
    assert!(
        text.contains("set by the assistant for zone op at "),
        "{text}"
    );

    let said = t.pm(op, "undo");
    assert!(has(&said, "Undone in (public)"), "{said:?}");
    assert_eq!(
        t.live_setting(op, "Misc", "GreetMessage").as_deref(),
        Some("Hello."),
        "what the arena read before"
    );
    let said = t.pm(op, "log");
    assert!(has(&said, "applied, undone"), "{said:?}");
}

/// The public arenas read the default arena's configuration, as other arenas
/// with no folder of their own do: a staff change to them goes to a
/// configuration of their own, and the others read what they did before.
#[test]
fn a_staff_change_in_public_leaves_other_arenas_reading_the_default_alone() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    let default_before = t.file("arenas/(default)/arena.conf");
    let other = t.join("Mallory", "elsewhere");
    assert_eq!(t.basename(other), "elsewhere");
    let op = t.staff("zone op", "0");
    t.pm(op, "make the greeting warmer");
    let said = t.pm(op, "yes");
    assert!(has(&said, "Applied in (public)"), "{said:?}");
    assert_eq!(
        t.live_setting(op, "Misc", "GreetMessage").as_deref(),
        Some("Welcome")
    );
    assert_eq!(
        t.live_setting(other, "Misc", "GreetMessage").as_deref(),
        Some("Hello."),
        "another arena reading the default is unchanged"
    );
    assert_eq!(
        t.file("arenas/(default)/arena.conf"),
        default_before,
        "the default arena's configuration is unchanged"
    );
    let said = t.pm(op, "undo");
    assert!(has(&said, "Undone in (public)"), "{said:?}");
    assert_eq!(
        t.file("arenas/(default)/arena.conf"),
        default_before,
        "and undo leaves it alone too"
    );
}

#[test]
fn nobody_else_may_change_an_arena_with_no_owner_record() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    let bob = t.member("Bob", "0");
    assert_eq!(t.pm(bob, "make the greeting warmer"), [NOT_ALLOWED]);
    assert!(t.pm(bob, "please?").is_empty(), "at most every ten minutes");
    assert_eq!(t.sent(), 0, "nothing sent for Bob");

    let anon = t.join("Mallory", "0");
    assert_eq!(t.pm(anon, "make the greeting warmer"), [NOT_ALLOWED]);
    assert_eq!(t.sent(), 0, "and nothing for one not logged in");
}

/// A settings file only gains a value, so a change to a setting the arena
/// had no value of can't be taken back: the bot says so and leaves it.
#[test]
fn a_change_to_a_setting_the_arena_had_no_value_of_stays() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    *t.provider.next.lock().expect("lock") = Proposal {
        say: "Quicker.".into(),
        changes: vec![Proposed {
            section: "Ship1".into(),
            key: "InitialSpeed".into(),
            value: "2500".into(),
            why: "a quicker start".into(),
        }],
    };
    let op = t.staff("zone op", "0");
    t.pm(op, "make it faster");
    let said = t.pm(op, "yes");
    assert!(has(&said, "Applied in (public)"), "{said:?}");
    assert_eq!(
        t.live_setting(op, "Ship1", "InitialSpeed").as_deref(),
        Some("2500")
    );
    let said = t.pm(op, "undo");
    assert!(
        has(&said, "Ship1:InitialSpeed had no value here before"),
        "{said:?}"
    );
    assert_eq!(
        t.live_setting(op, "Ship1", "InitialSpeed").as_deref(),
        Some("2500"),
        "left as it is"
    );
}

/// An owned arena is unchanged: staff asking in one still goes through the
/// owner's own write path, and the reply names no arena.
#[test]
fn an_owned_arena_still_takes_a_staff_change_through_its_owner() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    let op = t.staff("zone op", "duel");
    t.pm(op, "make the greeting warmer");
    let said = t.pm(op, "yes");
    assert!(has(&said, "Applied:"), "{said:?}");
    assert!(!has(&said, "in ("), "{said:?}");
    let dir = arenaown::owner::arena_dir(&t.zone, "duel").expect("dir");
    assert!(
        arenaown::owner::load(&dir)
            .settings
            .iter()
            .any(|(s, k, v)| s == "Misc" && k == "GreetMessage" && v == "Welcome"),
        "the owner's own value"
    );
    assert_eq!(
        t.setting("Misc", "GreetMessage").as_deref(),
        Some("Welcome")
    );
}

// ---- what reaches the provider -------------------------------------------------

#[test]
fn ship_bounce_requests_distinguish_bombs_from_prize_weights() {
    let global = "[Arenas]\nOwnerWrites = settings\nOwnerSettings = Warbird:InitialBounty int 0 1000, Warbird:BombBounceCount int 0 3, PrizeWeight:BouncingBullets int 0 255\n";
    let mut t = T::with_global(Some("KeyFile = conf/assistant.key"), global);
    let alice = t.member("Alice", "duel");
    let bombs = "make bombs bounce once in warbird";
    *t.provider.next.lock().expect("lock") = Proposal {
        say: "One bounce.".into(),
        changes: vec![Proposed {
            section: "Warbird".into(),
            key: "BombBounceCount".into(),
            value: "1".into(),
            why: "Bounce once".into(),
        }],
    };
    let said = t.pm(alice, bombs);
    assert!(has(&said, "BombBounceCount"), "{said:?}");
    t.pm(alice, "yes");
    assert_eq!(
        t.setting("Warbird", "BombBounceCount").as_deref(),
        Some("1")
    );
    let said = t.pm(alice, "undo. thats not the correct setting");
    assert!(has(&said, "Undone"), "{said:?}");
    assert_eq!(t.sent(), 1);

    let bullets = "make bullets in wb not bounce";
    let refusal = "No allowed setting controls Warbird bullet bounce.";
    *t.provider.next.lock().expect("lock") = Proposal {
        say: refusal.into(),
        changes: vec![],
    };
    let said = t.pm(alice, bullets);
    assert!(has(&said, refusal), "{said:?}");
    let seen = t.provider.seen.lock().expect("lock");
    assert!(seen[0].input.ends_with(bombs));
    assert!(seen[0].catalogue.contains("Warbird:BombBounceCount | int 0..3\n  cfghelp: Integer | Number of times a ship's bombs bounce"));
    assert!(
        seen[0]
            .catalogue
            .contains("Number of 'Greens' given to ships when they start")
    );
    assert!(seen[1].input.ends_with(bullets));
    assert!(
        seen[1]
            .catalogue
            .contains("Likelihood of 'Bouncing Bullets' prize appearing")
    );
    assert!(seen[1].instructions.contains("prefer its per-ship key"));
    assert!(
        seen[1]
            .instructions
            .contains("Never invent a setting or substitute")
    );
    assert!(
        seen[1]
            .instructions
            .contains("return no changes and say so plainly")
    );
}

#[test]
fn names_never_reach_the_provider() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    t.ok(
        "b_alice",
        "add_arena_comod",
        json!({"name": "duel", "player": "Carol"}),
    );
    let alice = t.member("Alice", "duel");
    let bob = t.member("Bob", "duel");
    if let Some(p) = t.zone.players.get_mut(bob) {
        p.squad = "Rockets".into();
    }
    t.pm(
        alice,
        "make it friendlier for Bob, the Rockets, Carol, zone op, the Assistant and alice in duel",
    );
    assert_eq!(t.sent(), 1);
    let seen = t.provider.seen.lock().expect("lock");
    let input = seen[0].input.to_lowercase();
    for name in [
        "bob",
        "rockets",
        "carol",
        "zone op",
        "assistant",
        "alice",
        "duel",
    ] {
        assert!(!input.contains(name), "{name} in {input}");
    }
    assert!(input.contains("[pilot]"));
}

#[test]
fn a_name_that_cannot_be_scrubbed_gets_the_services_reply_as_it_is() {
    let mut t = T::new(Some("KeyFile = conf/assistant.key"));
    let alice = t.member("Alice", "duel");
    t.member("Bob", "duel");
    // game chat arrives as Latin-1, so the hidden character comes the way
    // any text reaching the bot would
    t.heard(alice);
    let duel = t.arena_of(alice);
    bot::handle(&mut t.zone, alice, duel, "make Bo\u{200B}b faster");
    let said = t.heard(alice);
    assert_eq!(said, [UNSAFE_NAMES]);
    assert_eq!(t.sent(), 0);
}

// ---- web status counts, on a running server ----------------------------------

#[test]
fn web_status_and_admin_counts_leave_the_bot_out() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::time::{Duration, Instant};

    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("assistant-web-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let w = |p: &str, data: &[u8]| write(&dir, p, data);
    w(
        "conf/global.conf",
        b"[Net]\nChatListen = 127.0.0.1:0\nChatMessageDelay = 0\n[WebStatus]\nListen = 127.0.0.1:0\n[Admin]\nListen = 127.0.0.1:0\nToken = test-token\n[Assistant]\nKeyFile = conf/assistant.key\n",
    );
    w("conf/assistant.key", b"test-key-not-real\n");
    w(
        "conf/passwd.conf",
        b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
    );
    w("conf/groupdef.conf", b"[default]\ncmd_go = 1\n");
    w("conf/staff.conf", b"");
    w("arenas/(default)/arena.conf", b"[Team]\nDesiredTeams = 2\n");
    let modules =
        DEFAULT_MODULES
            .iter()
            .copied()
            .chain(["chatnet", "webstatus", "fake", "assistant"]);
    let server = ServerBuilder::new(&dir)
        .modules(modules)
        .bind(([127, 0, 0, 1], 0).into())
        .start()
        .expect("server");
    let web = server.webstatus_addr().expect("webstatus");
    let (tx, rx) = std::sync::mpsc::channel();
    server.handle().run(move |z| {
        let _ = tx.send(oss_server::modules::chatnet::local_addr(z));
    });
    let chat = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("zone")
        .expect("chat");

    let admin = server.admin_addr().expect("admin");
    let get_from = |addr: std::net::SocketAddr, path: &str| -> Value {
        let mut s = TcpStream::connect(addr).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer test-token\r\nConnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).expect("write");
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
        let body = resp.split_once("\r\n\r\n").map_or("", |(_, b)| b);
        serde_json::from_str(body).expect("json")
    };
    let get = |path: &str| get_from(web, path);

    let mut c = TcpStream::connect(chat).expect("chat connect");
    c.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let mut r = BufReader::new(c.try_clone().expect("clone"));
    let wait = |r: &mut BufReader<TcpStream>, prefix: &str| loop {
        let mut line = String::new();
        r.read_line(&mut line).expect("read");
        assert!(!line.is_empty(), "closed waiting for {prefix}");
        if line.starts_with(prefix) {
            break;
        }
    };
    c.write_all(b"LOGIN:1;test:alice:pw\n").expect("send");
    wait(&mut r, "LOGINOK:");
    c.write_all(b"GO:\n").expect("send");
    wait(&mut r, "INARENA:");

    // the bot is there (Alice sees it enter), and not counted
    let end = Instant::now() + Duration::from_secs(5);
    let arenas = loop {
        let v = get("/arenas");
        let listed = v.as_array().is_some_and(|a| !a.is_empty());
        let (tx, rx) = std::sync::mpsc::channel();
        server.handle().run(move |z| {
            let fakes = z
                .players
                .iter()
                .filter(|p| p.kind == ClientKind::Fake)
                .count();
            let _ = tx.send(fakes);
        });
        let fakes = rx.recv_timeout(Duration::from_secs(5)).unwrap_or(0);
        if (listed && fakes == 1) || Instant::now() > end {
            break v;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(arenas, json!([{"name": "0", "players": 1}]));
    // the admin API counts people too, and lists the bot with its kind
    let status = get_from(admin, "/api/status");
    assert_eq!(
        (&status["players"], &status["playing"]),
        (&json!(1), &json!(1))
    );
    assert_eq!(
        get_from(admin, "/api/arenas"),
        json!([{"name": "0", "players": 1, "in_ships": 0}])
    );
    let players = get_from(admin, "/api/players");
    assert!(
        players
            .as_array()
            .is_some_and(|a| a.iter().any(|p| p["name"] == NAME && p["kind"] == "Fake")),
        "{players}"
    );
    drop(c);
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}
