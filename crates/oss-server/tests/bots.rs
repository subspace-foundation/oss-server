//! The `bots` module (spec page `bots` 0.1.0): who may add and remove bots,
//! the burst limit, malformed payloads, caps and names, one-time passes, and
//! bots leaving. Bots are started by a test launcher that records what it was
//! asked; the tests then log the bot in as the real bot program would. Every
//! name here is invented for the test.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::bots::{Behaviour, BotEntry, BotsMessage, State, code, kind};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::bots::{self, BotProcess, Launch, Launcher, PACK_ID};
use oss_server::modules::core as core_mod;
use oss_server::modules::directory;
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId, PlayerStatus, Ship};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

/// An invented pack archive, one the zone's pack checks take.
static ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(PACK_ID, "1.0.0", "", &[]));

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A zone whose default group has `managebots` when `staff` is true.
fn temp_zone(staff: bool, bots_conf: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-bots-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let global = format!(
        "[Packs]\nOptional = {PACK_ID} 1.0.0\n[Bots]\nServer = 127.0.0.1:5000\n{bots_conf}\n"
    );
    let groupdef = if staff {
        "[default]\ncmd_go = 1\nmanagebots = 1\n"
    } else {
        "[default]\ncmd_go = 1\n"
    };
    let files: [(&str, &[u8]); 6] = [
        ("conf/global.conf", global.as_bytes()),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[Users]\nkept-name = any\n",
        ),
        ("conf/groupdef.conf", groupdef.as_bytes()),
        ("conf/staff.conf", b""),
        ("arenas/(default)/arena.conf", b"[Misc]\nA = 1\n"),
        (&format!("packs/{PACK_ID}-1.0.0.zip"), &ARCHIVE[..]),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(data).into()
}

/// A bot program the test can end.
struct FakeProcess(Arc<AtomicBool>);

impl BotProcess for FakeProcess {
    fn running(&mut self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn stop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// One started bot: what it was started with, and whether it still runs.
type Run = (Launch, Arc<AtomicBool>);

#[derive(Clone, Default)]
struct Started(Arc<Mutex<Vec<Run>>>);

impl Launcher for Started {
    fn start(&mut self, l: &Launch) -> Result<Box<dyn BotProcess>, String> {
        let alive = Arc::new(AtomicBool::new(true));
        self.0.lock().unwrap().push((l.clone(), alive.clone()));
        Ok(Box::new(FakeProcess(alive)))
    }
}

impl Started {
    fn get(&self, i: usize) -> Run {
        self.0.lock().unwrap()[i].clone()
    }

    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    started: Started,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "bots"]);
        let mut zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        let started = Started::default();
        bots::set_launcher(&mut zone, Box::new(started.clone()));
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            started,
        }
    }

    fn tick(&mut self, n: u64) {
        for _ in 0..n {
            self.t += 1;
            self.zone.set_now(Ticks(self.t));
            oss_server::timers::run_due(&mut self.zone);
            self.lo.collect(&mut self.zone);
        }
    }

    fn send(&mut self, p: PlayerId, data: &[u8]) {
        self.zone.handle_packet(p, data);
        self.tick(2);
    }

    /// Logs in with `password`; `None` if the login was refused.
    fn login(&mut self, name: &str, password: &str) -> Option<PlayerId> {
        let p = core_mod::new_connection(&mut self.zone, ClientKind::Vie, None).expect("slot");
        let mut buf = Vec::new();
        Login {
            kind: c2s::kind::LOGIN,
            flags: 0,
            name: FixedStr::new(name.as_bytes()),
            password: FixedStr::new(password.as_bytes()),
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
        self.tick(10);
        let logged_in = self
            .zone
            .players
            .get(p)
            .is_some_and(|pl| pl.status == PlayerStatus::LoggedIn);
        logged_in.then_some(p)
    }

    fn enter(&mut self, p: PlayerId, ship: u8) {
        let mut buf = Vec::new();
        GoArena {
            ship,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            arena: FixedStr::new(b""),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
    }

    /// A player holding the pack (or not) in the default arena.
    fn join(&mut self, name: &str, packed: bool) -> PlayerId {
        let p = self.login(name, "x").expect("logged in");
        let caps = Frame::control(Message::Caps(Caps {
            ext_protocol: 1,
            api_version: 1,
            caps: Capabilities::default(),
            packs: if packed {
                vec![PackEntry {
                    id: PACK_ID.into(),
                    version: [1, 0, 0],
                    sha256: sha256(&ARCHIVE[..]),
                }]
            } else {
                vec![]
            },
        }));
        self.send(p, &caps.encode(Via::DATAGRAM).expect("encode"));
        self.enter(p, 8);
        self.lo.take(p);
        p
    }

    fn request(&mut self, p: PlayerId, m: &BotsMessage) {
        let f = Frame::data(0, m.encode().expect("encode"));
        self.send(p, &f.encode(Via::DATAGRAM).expect("encode"));
    }

    fn raw(&mut self, p: PlayerId, payload: &[u8]) {
        let f = Frame::data(0, payload.to_vec());
        self.send(p, &f.encode(Via::DATAGRAM).expect("encode"));
    }

    /// The Bots messages `p` was sent since the last call.
    fn take(&mut self, p: PlayerId) -> Vec<BotsMessage> {
        let mut out = Vec::new();
        for (d, _) in self.lo.take(p) {
            if d.first() == Some(&ext::TYPE)
                && let Message::Data(b) = Frame::decode(&d, Via::DATAGRAM).expect("frame").message
            {
                out.push(BotsMessage::decode(&b).expect("bots"));
            }
        }
        out
    }

    fn add(&mut self, p: PlayerId, ship: u8, behaviour: Behaviour, team: u16, name: &str) {
        self.request(
            p,
            &BotsMessage::AddReq {
                ship,
                behaviour,
                team,
                name: name.into(),
            },
        );
    }

    /// Logs the `i`th started bot in on its pass and puts it in the arena,
    /// asking for its ship on the way in as the bot program does.
    fn bot_arrives(&mut self, i: usize) -> PlayerId {
        let (l, _) = self.started.get(i);
        let p = self.login(&l.name, &l.password).expect("bot logged in");
        // The bot program asks for its ship as it enters, as oss-bot does.
        self.enter(p, l.ship - 1);
        p
    }
}

fn result(request: u8, c: u8) -> BotsMessage {
    BotsMessage::Result {
        request,
        code: c,
        seconds: None,
    }
}

fn entry(state: State, ship: u8, behaviour: Behaviour, team: u16, name: &str) -> BotEntry {
    BotEntry {
        state,
        ship,
        behaviour,
        team,
        name: name.into(),
    }
}

#[test]
fn a_player_without_the_right_may_list_but_not_change_bots() {
    let dir = temp_zone(false, "");
    let mut h = H::new(&dir);
    let p = h.join("plain-pilot", true);

    h.request(p, &BotsMessage::ListReq);
    assert_eq!(
        h.take(p),
        vec![BotsMessage::List {
            manage: false,
            max: 8,
            bots: vec![]
        }]
    );
    h.add(p, 1, Behaviour::Idle, 0, "Sparrow");
    h.request(
        p,
        &BotsMessage::RemoveReq {
            name: "Sparrow".into(),
        },
    );
    h.request(p, &BotsMessage::RemoveAllReq);
    assert_eq!(
        h.take(p),
        vec![
            result(kind::ADD_REQ, code::NOT_ALLOWED),
            result(kind::REMOVE_REQ, code::NOT_ALLOWED),
            result(kind::REMOVE_ALL_REQ, code::NOT_ALLOWED),
        ]
    );
    assert_eq!(h.started.len(), 0, "nothing was started");
}

#[test]
fn staff_add_a_bot_that_logs_in_once_on_its_pass_and_holds_its_ship_and_team() {
    let dir = temp_zone(true, "");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    let watcher = h.join("watching-pilot", true);
    let classic = h.join("classic-pilot", false);

    h.add(staff, 3, Behaviour::Roam, 7, "Sparrow");
    let (l, _) = h.started.get(0);
    assert_eq!(
        (l.name.as_str(), l.arena.as_str(), l.ship, l.behaviour),
        ("Sparrow", "0", 3, Behaviour::Roam)
    );
    assert_eq!(l.server.to_string(), "127.0.0.1:5000");
    assert!(l.password.len() >= 20, "a long one-time pass");
    let joining = vec![entry(State::Joining, 3, Behaviour::Roam, 7, "Sparrow")];
    assert_eq!(
        h.take(staff),
        vec![
            result(kind::ADD_REQ, code::DONE),
            BotsMessage::List {
                manage: true,
                max: 8,
                bots: joining.clone()
            }
        ]
    );
    assert_eq!(
        h.take(watcher),
        vec![BotsMessage::List {
            manage: true,
            max: 8,
            bots: joining
        }]
    );
    assert!(
        h.take(classic).is_empty(),
        "nothing for a client without the pack"
    );

    // Somebody else trying the bot's name first is refused.
    assert_eq!(h.login("Sparrow", "a-guess"), None);

    let bot = h.bot_arrives(0);
    let pl = h.zone.players.get(bot).expect("bot");
    assert_eq!((pl.ship, pl.freq), (Ship(2), 7), "its ship and team");
    assert!(!pl.authenticated, "a bot is never an authenticated login");
    assert!(bots::is_bot(&h.zone, bot));
    let last = h.take(staff).pop().expect("a list");
    assert_eq!(
        last,
        BotsMessage::List {
            manage: true,
            max: 8,
            bots: vec![entry(State::Playing, 3, Behaviour::Roam, 7, "Sparrow")]
        }
    );

    // The pass worked once.
    assert_eq!(h.login("Sparrow", &l.password), None);

    // A team change is undone, and so is a ship change it asks for.
    oss_server::modules::game::set_freq(&mut h.zone, bot, 2);
    h.tick(2);
    assert_eq!(h.zone.players.get(bot).map(|p| p.freq), Some(7));
    let mut buf = Vec::new();
    oss_proto::c2s::SetShip { ship: 0 }.encode(&mut buf);
    h.send(bot, &buf);
    let pl = h.zone.players.get(bot).expect("bot");
    assert_eq!((pl.ship, pl.freq), (Ship(2), 7));

    // A second bot, on another team, keeps its own.
    h.add(staff, 3, Behaviour::Idle, 0, "Heron");
    let heron = h.bot_arrives(1);
    let pl = h.zone.players.get(heron).expect("bot");
    assert_eq!((pl.ship, pl.freq), (Ship(2), 0));
    assert_eq!(h.zone.players.get(bot).map(|p| p.freq), Some(7));
}

#[test]
fn bots_are_not_population() {
    let dir = temp_zone(true, "");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    let before = directory::population(&h.zone, None);
    h.add(staff, 1, Behaviour::Idle, 0, "");
    h.bot_arrives(0);
    assert_eq!(directory::population(&h.zone, None), before);
    assert_eq!(h.zone.players.len(), 2);
}

#[test]
fn removing_stops_the_program_and_takes_the_bot_out() {
    let dir = temp_zone(true, "");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    h.add(staff, 2, Behaviour::Roam, 1, "Heron");
    let sparrow = h.bot_arrives(0);
    h.bot_arrives(1);
    h.take(staff);

    h.request(
        staff,
        &BotsMessage::RemoveReq {
            name: "SPARROW".into(),
        },
    );
    assert!(
        !h.started.get(0).1.load(Ordering::SeqCst),
        "program stopped"
    );
    h.tick(50);
    assert!(
        h.zone
            .players
            .get(sparrow)
            .is_none_or(|p| p.arena.is_none()),
        "out of the arena"
    );
    let got = h.take(staff);
    assert_eq!(got[0], result(kind::REMOVE_REQ, code::DONE));
    assert_eq!(
        got.last(),
        Some(&BotsMessage::List {
            manage: true,
            max: 8,
            bots: vec![entry(State::Playing, 2, Behaviour::Roam, 1, "Heron")]
        })
    );

    h.request(
        staff,
        &BotsMessage::RemoveReq {
            name: "Sparrow".into(),
        },
    );
    assert_eq!(
        h.take(staff),
        vec![result(kind::REMOVE_REQ, code::NO_SUCH_BOT)]
    );

    h.request(staff, &BotsMessage::RemoveAllReq);
    assert!(!h.started.get(1).1.load(Ordering::SeqCst));
    let got = h.take(staff);
    assert_eq!(got[0], result(kind::REMOVE_ALL_REQ, code::DONE));
    assert_eq!(
        got.last(),
        Some(&BotsMessage::List {
            manage: true,
            max: 8,
            bots: vec![]
        })
    );
}

#[test]
fn every_request_counts_toward_the_burst_and_the_pause_drops_the_rest() {
    let dir = temp_zone(false, "");
    let mut h = H::new(&dir);
    let p = h.join("busy-pilot", true);
    for _ in 0..5 {
        h.add(p, 1, Behaviour::Idle, 0, "Sparrow");
    }
    assert_eq!(h.take(p).len(), 5, "five refusals");
    h.request(p, &BotsMessage::ListReq);
    assert_eq!(
        h.take(p),
        vec![BotsMessage::Result {
            request: kind::LIST_REQ,
            code: code::TOO_FAST,
            seconds: Some(10)
        }]
    );
    h.request(p, &BotsMessage::ListReq);
    assert!(h.take(p).is_empty(), "dropped during the pause");
    h.tick(1000);
    h.request(p, &BotsMessage::ListReq);
    assert_eq!(h.take(p).len(), 1, "answered after the pause");
}

#[test]
fn malformed_payloads_and_server_messages_from_a_client_are_dropped() {
    let dir = temp_zone(true, "");
    let mut h = H::new(&dir);
    let p = h.join("staff-pilot", true);
    for payload in [
        &[][..],
        &[0x02, 0x09, 0x01, 0x00, 0x00, 0x00][..], // ship 9
        &[0x02, 0x01, 0x03, 0x00, 0x00, 0x00][..], // behaviour 3
        &[0x02, 0x01, 0x01, 0x10, 0x27, 0x00][..], // team 10000
        &[0x02, 0x01, 0x01, 0x00, 0x00, 0x03, b'A', 0x0a, b'B'][..], // control character
        &[0x03, 0x00][..],                         // empty name
        &[0x03, 0x05, b'A'][..],                   // truncated
        &[0x10, 0x01, 0x08, 0x00][..],             // LIST from a client
        &[0x11, 0x02, 0x00][..],                   // RESULT from a client
        &[0x7f][..],                               // unknown
    ] {
        h.raw(p, payload);
    }
    assert!(h.take(p).is_empty());
    assert_eq!(h.started.len(), 0);
}

#[test]
fn caps_and_names() {
    let dir = temp_zone(true, "MaxTotal = 3");
    let mut h = H::new(&dir);
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        "[Bots]\nMax = 2\nBurst = 50\n",
    )
    .expect("write");
    let p = h.join("staff-pilot", true);
    let max = |h: &mut H| {
        h.request(p, &BotsMessage::ListReq);
        match h.take(p).pop() {
            Some(BotsMessage::List { max, .. }) => max,
            other => panic!("{other:?}"),
        }
    };
    let arena_max = max(&mut h);

    for (name, want) in [
        ("_Sparrow", code::BAD_NAME),
        ("Two  Spaces", code::BAD_NAME),
        ("staff-pilot", code::NAME_TAKEN),
        ("KEPT-NAME", code::NAME_TAKEN),
    ] {
        h.add(p, 1, Behaviour::Idle, 0, name);
        assert_eq!(h.take(p), vec![result(kind::ADD_REQ, want)], "{name}");
        h.tick(200);
    }
    h.add(p, 1, Behaviour::Idle, 0, "");
    assert_eq!(h.started.get(0).0.name, "Kestrel", "the first free name");
    h.take(p);
    h.tick(200);
    h.add(p, 1, Behaviour::Idle, 0, "kestrel");
    assert_eq!(h.take(p), vec![result(kind::ADD_REQ, code::NAME_TAKEN)]);
    h.tick(200);
    for _ in 0..usize::from(arena_max) + 1 {
        h.add(p, 1, Behaviour::Idle, 0, "");
        h.tick(200);
    }
    let codes: Vec<BotsMessage> = h
        .take(p)
        .into_iter()
        .filter(|m| matches!(m, BotsMessage::Result { .. }))
        .collect();
    assert_eq!(
        codes.last(),
        Some(&result(kind::ADD_REQ, code::FULL)),
        "the arena or zone cap"
    );
    assert_eq!(h.started.len(), 2, "the arena takes two");
}

#[test]
fn an_unused_pass_expires_and_an_ended_program_takes_its_bot_out() {
    let dir = temp_zone(true, "PassSeconds = 5");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    h.add(staff, 1, Behaviour::Idle, 0, "Heron");
    h.bot_arrives(1);
    h.tick(600);
    assert!(
        !h.started.get(0).1.load(Ordering::SeqCst),
        "never came: stopped"
    );
    let (l, _) = h.started.get(0);
    assert!(
        h.login("Sparrow", &l.password).is_some(),
        "the name is free again"
    );

    h.started.get(1).1.store(false, Ordering::SeqCst);
    h.tick(150);
    h.request(staff, &BotsMessage::ListReq);
    assert_eq!(
        h.take(staff).pop(),
        Some(BotsMessage::List {
            manage: true,
            max: 8,
            bots: vec![]
        })
    );
}

#[test]
fn bots_leave_an_arena_with_no_other_player() {
    let dir = temp_zone(true, "IdleLeave = 3");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    h.bot_arrives(0);
    h.tick(500);
    assert!(
        h.started.get(0).1.load(Ordering::SeqCst),
        "a player is here"
    );
    core_mod::kick(&mut h.zone, staff);
    h.tick(500);
    assert!(
        !h.started.get(0).1.load(Ordering::SeqCst),
        "nobody left: stopped"
    );
}

/// The real launcher hands the pass over in the environment, never on the
/// command line (which any local user can list), and an arena whose name
/// starts with `-` reaches the program as `--arena`'s value.
#[cfg(unix)]
#[test]
fn the_pass_goes_in_the_environment_not_on_the_command_line() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_zone(false, "");
    let out = dir.0.join("seen.txt");
    let script = dir.0.join("fake-bot.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n{{ for a in \"$@\"; do printf 'arg %s\\n' \"$a\"; done; printf 'env %s\\n' \"${}\"; }} > '{}'\n",
            bots::PASS_ENV,
            out.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let launch = Launch {
        server: "127.0.0.1:5000".parse().unwrap(),
        name: "Kestrel".into(),
        password: "invented-pass-0123".into(),
        arena: "-x".into(),
        ship: 3,
        behaviour: Behaviour::Idle,
    };
    let args = bots::launch_args(&launch);
    assert!(
        !args.iter().any(|a| a.contains("invented-pass")),
        "{args:?}"
    );
    assert!(!args.iter().any(|a| a == "--password"), "{args:?}");
    let at = args.iter().position(|a| a == "--arena").unwrap();
    assert_eq!(args[at + 1], "-x");

    let mut launcher = bots::ProgramLauncher { program: script };
    let mut child = launcher.start(&launch).expect("the script starts");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while child.running() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let seen = std::fs::read_to_string(&out).expect("the script ran");
    let lines: Vec<&str> = seen.lines().collect();
    assert!(lines.contains(&"env invented-pass-0123"), "{seen}");
    assert!(
        !lines
            .iter()
            .any(|l| l.starts_with("arg") && l.contains("invented-pass")),
        "{seen}"
    );
    let at = lines.iter().position(|l| *l == "arg --arena").unwrap();
    assert_eq!(lines[at + 1], "arg -x");
}
