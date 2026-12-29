//! The `bots` module (spec page `bots` 0.2.0): who may manage bots, the
//! burst limit, malformed payloads, limits and names, one-time passes, teams,
//! priorities and match sizes, making room for pilots, and bots leaving. Bots are started by a test launcher that records what it was
//! asked; the tests then log the bot in as the real bot program would. Every
//! name here is invented for the test.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::bots::{
    ArenaSenses, Behaviour, BotEntry, BotsMessage, MatchSize, State, code, kind,
};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaman;
use oss_server::modules::billing_ssc::{BillerConnector, BillerLink};
use oss_server::modules::bots::{self, BotProcess, Ended, Launch, Launcher, PACK_ID};
use oss_server::modules::core as core_mod;
use oss_server::modules::directory;
use oss_server::modules::pack_archive;
use oss_server::modules::zonelink::botops::{Senses, Skill};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId, PlayerStatus, Ship};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

/// An invented pack archive, one the zone's pack checks take.
static ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(PACK_ID, "2.0.0", "", &[]));

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A zone whose default group has `managebots` when `staff` is true.
fn temp_zone(staff: bool, bots_conf: &str) -> TempDir {
    temp_zone_with(
        staff,
        bots_conf,
        "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[Users]\nkept-name = any\n",
    )
}

/// [`temp_zone`] with `passwd` as its `passwd.conf`.
fn temp_zone_with(staff: bool, bots_conf: &str, passwd: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-bots-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let global = format!(
        "[Packs]\nOptional = {PACK_ID} 2.0.0\n[Bots]\nServer = 127.0.0.1:5000\n{bots_conf}\n"
    );
    let groupdef = if staff {
        "[default]\ncmd_go = 1\nmanagebots = 1\n"
    } else {
        "[default]\ncmd_go = 1\n"
    };
    let files: [(&str, &[u8]); 6] = [
        ("conf/global.conf", global.as_bytes()),
        ("conf/passwd.conf", passwd.as_bytes()),
        ("conf/groupdef.conf", groupdef.as_bytes()),
        ("conf/staff.conf", b""),
        ("arenas/(default)/arena.conf", b"[Misc]\nA = 1\n"),
        (&format!("packs/{PACK_ID}-2.0.0.zip"), &ARCHIVE[..]),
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

/// A bot program the test can end. `asked` is set when the module asks how
/// it ended, which it does only to log it.
struct FakeProcess {
    alive: Arc<AtomicBool>,
    asked: Arc<AtomicBool>,
}

impl BotProcess for FakeProcess {
    fn running(&mut self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn stop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
    }

    /// An invented crash, for the log and the arena message.
    fn ended(&mut self) -> Ended {
        self.asked.store(true, Ordering::SeqCst);
        Ended {
            status: "exit status: 101".into(),
            output: vec!["thread 'main' panicked at invented.rs:1:1".into()],
        }
    }
}

/// One started bot: what it was started with, and whether it still runs.
type Run = (Launch, Arc<AtomicBool>);

/// A started bot and whether the module asked how its program ended.
type Asked = (Run, Arc<AtomicBool>);

#[derive(Clone, Default)]
struct Started(Arc<Mutex<Vec<Asked>>>);

impl Launcher for Started {
    fn start(&mut self, l: &Launch) -> Result<Box<dyn BotProcess>, String> {
        let alive = Arc::new(AtomicBool::new(true));
        let asked = Arc::new(AtomicBool::new(false));
        self.0
            .lock()
            .unwrap()
            .push(((l.clone(), alive.clone()), asked.clone()));
        Ok(Box::new(FakeProcess { alive, asked }))
    }
}

impl Started {
    fn get(&self, i: usize) -> Run {
        self.0.lock().unwrap()[i].0.clone()
    }

    /// Whether the module asked how the `i`th program ended (to log it).
    fn asked(&self, i: usize) -> bool {
        self.0.lock().unwrap()[i].1.load(Ordering::SeqCst)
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
        Self::with(dir, &[])
    }

    /// A zone with `extra` modules loaded too (before `bots`).
    fn with(dir: &TempDir, extra: &[&str]) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(extra);
        modules.extend(["extension", "bots"]);
        Self::modules(dir, modules)
    }

    /// A zone with `extension` and `bots` loaded before the default modules,
    /// so before `auth_file`.
    fn bots_first(dir: &TempDir) -> Self {
        let mut modules = vec!["extension", "bots"];
        modules.extend(DEFAULT_MODULES);
        Self::modules(dir, modules)
    }

    /// A zone whose authenticator is `billing_ssc`, with a biller that is
    /// never reached, and `bots` before or after the auth modules.
    fn billed(dir: &TempDir, bots_first: bool) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.push("billing_ssc");
        if bots_first {
            modules.splice(0..0, ["extension", "bots"]);
        } else {
            modules.extend(["extension", "bots"]);
        }
        let mut h = Self::modules(dir, modules);
        h.zone.reg.provide::<dyn BillerConnector>(
            oss_server::registry::Owner(9999),
            oss_server::registry::Scope::Global,
            Arc::new(NeverConnects),
        );
        h
    }

    /// A zone with no auth module at all (the core's default lets anyone in).
    fn no_auth(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES
            .iter()
            .copied()
            .filter(|m| *m != "auth_file")
            .collect();
        modules.extend(["extension", "bots"]);
        Self::modules(dir, modules)
    }

    fn modules(dir: &TempDir, modules: Vec<&str>) -> Self {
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
        self.go(p, ship, "");
    }

    /// Sends `p` to the arena named `arena` (`""`: the default one).
    fn go(&mut self, p: PlayerId, ship: u8, arena: &str) {
        let mut buf = Vec::new();
        GoArena {
            ship,
            x_res: 1024,
            y_res: 768,
            arena_type: if arena.is_empty() {
                -1
            } else {
                c2s::arena_type::NAMED
            },
            arena: FixedStr::new(arena.as_bytes()),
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
                    version: [2, 0, 0],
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
        self.add_at(p, ship, behaviour, team, 5, name);
    }

    fn add_at(
        &mut self,
        p: PlayerId,
        ship: u8,
        behaviour: Behaviour,
        team: u16,
        priority: u8,
        name: &str,
    ) {
        self.request(
            p,
            &BotsMessage::AddReq {
                ship,
                behaviour,
                team,
                priority,
                name: name.into(),
                route: None,
                region: None,
                skill: None,
                senses: None,
            },
        );
    }

    /// The arena's `LIST`, as `p` gets it.
    fn list(&mut self, p: PlayerId) -> (Vec<BotEntry>, Vec<MatchSize>) {
        self.request(p, &BotsMessage::ListReq);
        match self.take(p).pop() {
            Some(BotsMessage::List { bots, matches, .. }) => (bots, matches),
            other => panic!("{other:?}"),
        }
    }

    /// The states of the arena's bots, by name.
    fn states(&mut self, p: PlayerId) -> Vec<(String, State)> {
        self.list(p)
            .0
            .into_iter()
            .map(|b| (b.name, b.state))
            .collect()
    }

    /// The arena messages `p` was sent since the last take.
    fn arena_lines(&mut self, p: PlayerId) -> Vec<String> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
            .map(|(d, _)| S2CChat::decode(&d).expect("chat").0)
            .filter(|c| c.kind == chat_type::ARENA)
            .map(|c| String::from_utf8_lossy(&c.text).into_owned())
            .collect()
    }

    /// Puts `p` in `ship` (0–7, or 8 to spectate) on `freq`.
    fn fly(&mut self, p: PlayerId, ship: u8, freq: u16) {
        oss_server::modules::game::set_ship_and_freq(&mut self.zone, p, Ship(ship), freq);
        self.tick(2);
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
        priority: 5,
        name: name.into(),
        // a bot without its own skill, with the arena's (human) senses
        skill: Some(oss_proto::ext::bots::Skill::Default),
        senses: Some(oss_proto::ext::bots::Senses::Human),
        fill: Some(false),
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
            senses: ArenaSenses::default(),
            fill_teams: false,
            bots: vec![],
            matches: vec![]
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

/// With nothing configured in `passwd.conf`, the zone makes a zone password
/// wherever `bots` sits in the module list: a guessed login is refused. A
/// bot still logs in once on its pass, and nobody else under its name.
fn bot_logins_with_a_zone_password(bots_first: bool) {
    // staff-pilot is listed with no password, so the zone password is still
    // made (a listed name doesn't close the door to unlisted ones)
    let dir = temp_zone_with(true, "", "[Users]\nstaff-pilot = any\n");
    let mut h = if bots_first {
        H::bots_first(&dir)
    } else {
        H::new(&dir)
    };
    assert_eq!(h.login("someone", "a-guess"), None, "a guess is refused");

    let staff = h.join("staff-pilot", true);
    h.add(staff, 3, Behaviour::Roam, 7, "Sparrow");
    let (l, _) = h.started.get(0);
    assert_eq!(
        h.login("Sparrow", "a-guess"),
        None,
        "a guess at a bot's name"
    );
    let bot = h.bot_arrives(0);
    assert!(bots::is_bot(&h.zone, bot));
    let pl = h.zone.players.get(bot).expect("bot");
    assert!(!pl.authenticated, "a bot is never an authenticated login");
    assert_eq!(h.login("Sparrow", &l.password), None, "the pass works once");
}

#[test]
fn the_zone_password_holds_with_bots_before_auth_file() {
    bot_logins_with_a_zone_password(true);
}

#[test]
fn the_zone_password_holds_with_bots_after_auth_file() {
    bot_logins_with_a_zone_password(false);
}

/// A biller that can never be reached, so the link stays down.
struct NeverConnects;

impl BillerConnector for NeverConnects {
    fn connect(&self, _addr: std::net::SocketAddr) -> Option<Box<dyn BillerLink>> {
        None
    }
}

const BILLING: &str = "[Billing]\nIP = 127.0.0.1\nPort = 1850\nServerID = 5000\nGroupID = 1\n\
ScoreID = 5000\nServerName = OSS Test Zone\nPassword = billpw\nRetryInterval = 5\n";

/// A bot logs in once on its pass and nobody else under its name, in a zone
/// the auth module `h` was built with decides every other login for.
fn a_bot_and_only_the_bot_logs_in(mut h: H) {
    let staff = h.join("staff-pilot", true);
    h.add(staff, 3, Behaviour::Roam, 7, "Sparrow");
    let (l, _) = h.started.get(0);
    assert_eq!(
        h.login("Sparrow", "a-guess"),
        None,
        "a guess at a bot's name"
    );
    let bot = h.bot_arrives(0);
    assert!(bots::is_bot(&h.zone, bot));
    let pl = h.zone.players.get(bot).expect("bot");
    assert_eq!(pl.name, "Sparrow", "the bot's own name");
    assert!(!pl.authenticated, "a bot is never an authenticated login");
    assert_eq!(h.login("Sparrow", &l.password), None, "the pass works once");
}

#[test]
fn with_a_biller_a_bot_logs_in_on_its_pass_whatever_the_module_order() {
    for bots_first in [true, false] {
        let dir = temp_zone_with(true, BILLING, "[Users]\n");
        a_bot_and_only_the_bot_logs_in(H::billed(&dir, bots_first));
    }
}

#[test]
fn with_no_auth_module_a_bot_logs_in_on_its_pass() {
    let dir = temp_zone_with(true, "", "[Users]\n");
    a_bot_and_only_the_bot_logs_in(H::no_auth(&dir));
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
                senses: ArenaSenses::default(),
                fill_teams: false,
                bots: joining.clone(),
                matches: vec![]
            }
        ]
    );
    assert_eq!(
        h.take(watcher),
        vec![BotsMessage::List {
            manage: true,
            max: 8,
            senses: ArenaSenses::default(),
            fill_teams: false,
            bots: joining,
            matches: vec![]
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
            senses: ArenaSenses::default(),
            fill_teams: false,
            bots: vec![entry(State::Playing, 3, Behaviour::Roam, 7, "Sparrow")],
            matches: vec![]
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
            senses: ArenaSenses::default(),
            fill_teams: false,
            bots: vec![entry(State::Playing, 2, Behaviour::Roam, 1, "Heron")],
            matches: vec![]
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
            senses: ArenaSenses::default(),
            fill_teams: false,
            bots: vec![],
            matches: vec![]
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
        &[0x02, 0x09, 0x01, 0x00, 0x00, 0x05, 0x00][..], // ship 9
        &[0x02, 0x01, 0x06, 0x00, 0x00, 0x05, 0x00][..], // behaviour 6
        &[0x02, 0x01, 0x01, 0x10, 0x27, 0x05, 0x00][..], // team 10000
        &[0x02, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00][..], // priority 0
        &[0x02, 0x01, 0x04, 0x00, 0x00, 0x05, 0x00, 0x00][..], // patrol, no waypoints
        &[0x02, 0x01, 0x01, 0x00, 0x00, 0x05, 0x03, b'A', 0x0a, b'B'][..], // control character
        &[0x06, 0x01, 0x00, 0x11][..],                   // match size 17
        &[0x03, 0x00][..],                               // empty name
        &[0x03, 0x05, b'A'][..],                         // truncated
        &[0x10, 0x01, 0x08, 0x00][..],                   // LIST from a client
        &[0x11, 0x02, 0x00][..],                         // RESULT from a client
        &[0x7f][..],                                     // unknown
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
            senses: ArenaSenses::default(),
            fill_teams: false,
            bots: vec![],
            matches: vec![]
        })
    );
}

#[test]
fn bots_leave_an_arena_with_no_pilot() {
    let dir = temp_zone(true, "IdleLeave = 3");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.fly(staff, 0, 0);
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    h.bot_arrives(0);
    h.tick(500);
    assert!(h.started.get(0).1.load(Ordering::SeqCst), "a pilot is here");
    core_mod::kick(&mut h.zone, staff);
    h.tick(500);
    assert!(
        !h.started.get(0).1.load(Ordering::SeqCst),
        "nobody left: stopped"
    );
}

/// A manager who adds bots and watches from the spectators loses them after
/// `IdleLeave`, as bots 0.4.0 says; the arena is told why.
#[test]
fn an_idle_arena_is_told_why_its_bots_left() {
    let dir = temp_zone(true, "IdleLeave = 3");
    let mut h = H::new(&dir);
    let staff = h.join("staff-watcher", true);
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    h.bot_arrives(0);
    h.arena_lines(staff);
    h.tick(500);
    assert!(!h.started.get(0).1.load(Ordering::SeqCst), "stopped");
    assert_eq!(
        h.arena_lines(staff),
        vec![
            "The bots left: nobody has flown here for 3 seconds, and spectators don't keep bots."
                .to_string()
        ]
    );
}

/// A recycled arena (`?recyclearena`, an owner's restart) sends everyone out
/// and straight back in: its bots stay, their programs run on, and they come
/// back playing, or stepping aside, as they were. Before, each bot's leave
/// took it out and stopped its program, so recycling an arena emptied it of
/// bots.
#[test]
fn a_recycled_arena_keeps_its_bots() {
    // One team, so the pilot comes back on team 0 and Heron stays aside.
    let dir = temp_zone(true, "IdleLeave = 600");
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        "[Bots]\nBurst = 50\n[Team]\nMaxFrequency = 1\nDesiredTeams = 1\n",
    )
    .expect("write");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.request(staff, &BotsMessage::MatchReq { team: 0, size: 2 });
    h.add_at(staff, 1, Behaviour::Roam, 0, 7, "Sparrow");
    h.add_at(staff, 3, Behaviour::Roam, 0, 3, "Heron");
    let sparrow = h.bot_arrives(0);
    let heron = h.bot_arrives(1);
    h.fly(staff, 0, 0);
    assert_eq!(state(&mut h, staff, "Heron"), State::Leaving);
    let arena = h.zone.players.get(staff).and_then(|p| p.arena).expect("in");
    h.arena_lines(staff);

    assert!(arenaman::recycle_arena(&mut h.zone, arena), "recycled");
    h.tick(300);

    assert_eq!(h.started.len(), 2, "no program started again");
    assert!(h.started.get(0).1.load(Ordering::SeqCst), "Sparrow runs");
    assert!(h.started.get(1).1.load(Ordering::SeqCst), "Heron runs");
    for bot in [sparrow, heron] {
        let p = h.zone.players.get(bot).expect("still connected");
        assert_eq!(p.arena, Some(arena), "back in the arena");
    }
    let pilot = h.zone.players.get(staff).map(|p| (p.ship, p.freq));
    assert_eq!(pilot, Some((Ship(0), 0)), "the pilot is back on team 0");
    let s = h.zone.players.get(sparrow).expect("Sparrow");
    assert_eq!((s.ship, s.freq), (Ship(0), 0), "Sparrow plays as before");
    assert_eq!(state(&mut h, staff, "Sparrow"), State::Playing);
    assert_eq!(state(&mut h, staff, "Heron"), State::Leaving, "still aside");
    let p = h.zone.players.get(heron).expect("Heron");
    assert_eq!(p.ship, Ship::SPEC, "spectating, not back in its ship");
    assert!(
        h.arena_lines(staff).iter().all(|l| !l.contains("Bot ")),
        "no bot went"
    );
}

/// A program that ends on its own takes its bot out, and the arena is told
/// how it ended; the log has its last output too.
#[test]
fn a_program_that_ends_on_its_own_is_told_to_the_arena() {
    let dir = temp_zone(true, "");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.fly(staff, 0, 0);
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    h.add(staff, 1, Behaviour::Idle, 0, "Heron");
    h.bot_arrives(0);
    h.bot_arrives(1);
    h.arena_lines(staff);

    // Removed by staff: no message, the staff did it.
    h.request(
        staff,
        &BotsMessage::RemoveReq {
            name: "Heron".into(),
        },
    );
    h.tick(150);
    assert_eq!(h.arena_lines(staff), Vec::<String>::new());

    h.started.get(0).1.store(false, Ordering::SeqCst);
    h.tick(150);
    assert_eq!(
        h.arena_lines(staff),
        vec!["Bot Sparrow stopped (exit status: 101) and was removed.".to_string()]
    );
    assert!(h.states(staff).is_empty(), "out of the list");
}

/// A bot whose connection drops (here the zone kicks it, as a lag or
/// security check would) leaves the list and the arena is told.
#[test]
fn a_bot_that_drops_out_is_told_to_the_arena() {
    let dir = temp_zone(true, "");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.fly(staff, 0, 0);
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    let sparrow = h.bot_arrives(0);
    h.arena_lines(staff);
    core_mod::kick(&mut h.zone, sparrow);
    h.tick(150);
    assert_eq!(
        h.arena_lines(staff),
        vec!["Bot Sparrow left the arena unexpectedly and was removed.".to_string()]
    );
    assert!(h.states(staff).is_empty(), "out of the list");
    // Its program had a moment to end; it hasn't, so it is stopped and how
    // it ended is logged.
    assert!(h.started.get(0).1.load(Ordering::SeqCst), "a moment to end");
    assert!(!h.started.asked(0));
    h.tick(300);
    assert!(!h.started.get(0).1.load(Ordering::SeqCst), "stopped");
    assert!(h.started.asked(0), "how it ended is logged");
}

/// Unloading the module (`?rmmod bots`, the zone stopping) stops a program
/// still in its grace period after its bot left, and logs how it ended:
/// nothing would stop it once the module is gone.
#[test]
fn unloading_stops_a_program_in_its_grace_period() {
    let dir = temp_zone(true, "");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.fly(staff, 0, 0);
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    let sparrow = h.bot_arrives(0);
    core_mod::kick(&mut h.zone, sparrow);
    h.tick(20);
    assert!(h.started.get(0).1.load(Ordering::SeqCst), "in its grace");
    oss_server::module::unload(&mut h.zone, "bots").expect("unload");
    assert!(!h.started.get(0).1.load(Ordering::SeqCst), "stopped");
    assert!(h.started.asked(0), "how it ended is logged");
}

/// A program that logs out before it exits (oss-bot does on a socket
/// error: it leaves the arena, disconnects, then exits) is not stopped at
/// its leave: it ends on its own, and how it ended is logged.
#[test]
fn a_program_that_logs_out_before_it_exits_has_its_end_logged() {
    let dir = temp_zone(true, "");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.fly(staff, 0, 0);
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    let sparrow = h.bot_arrives(0);
    core_mod::kick(&mut h.zone, sparrow);
    h.tick(150);
    assert!(h.states(staff).is_empty(), "out of the list at once");
    assert!(
        h.started.get(0).1.load(Ordering::SeqCst),
        "not stopped: a sweep later it still has time to end"
    );
    assert!(!h.started.asked(0));
    // It exits on its own a moment later.
    h.started.get(0).1.store(false, Ordering::SeqCst);
    h.tick(150);
    assert!(h.started.asked(0), "its exit status and output are logged");
}

/// A bot whose program never logs in goes when its pass lapses, and the
/// arena is told.
#[test]
fn a_bot_that_never_comes_is_told_to_the_arena() {
    let dir = temp_zone(true, "PassSeconds = 5");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.fly(staff, 0, 0);
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    h.arena_lines(staff);
    h.tick(700);
    assert_eq!(
        h.arena_lines(staff),
        vec!["Bot Sparrow never came into the arena and was removed.".to_string()]
    );
    assert!(!h.started.get(0).1.load(Ordering::SeqCst), "stopped");
    assert!(h.started.asked(0), "what it wrote is logged");
}

/// `?recyclearena` is how staff apply changed `[Bots]` settings: a kept
/// bot whose program was started with other senses than the arena allows
/// now starts again with the new ones, and `LIST` and the program agree.
#[test]
fn a_recycle_applies_changed_bot_settings() {
    let dir = temp_zone(true, "IdleLeave = 600");
    let conf = dir.0.join("arenas/(default)/arena.conf");
    std::fs::write(&conf, "[Bots]\nSenses = machine\nAllowMachine = on\n").expect("write");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.fly(staff, 0, 0);
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    h.bot_arrives(0);
    assert_eq!(h.started.get(0).0.senses, Senses::Machine);

    std::fs::write(&conf, "[Bots]\nSenses = machine\nAllowMachine = off\n").expect("write");
    arenaman::reload_config(&mut h.zone);
    let arena = h.zone.players.get(staff).and_then(|p| p.arena).expect("in");
    assert!(arenaman::recycle_arena(&mut h.zone, arena), "recycled");
    h.tick(300);
    assert!(
        !h.started.get(0).1.load(Ordering::SeqCst),
        "the machine-senses program stopped"
    );
    h.tick(1600);
    assert_eq!(h.started.len(), 2, "started again");
    let (again, _) = h.started.get(1);
    assert_eq!(again.name, "Sparrow");
    assert_eq!(again.senses, Senses::Human, "the arena allows no machine");
    h.bot_arrives(1);
    let (bots, _) = h.list(staff);
    assert_eq!(bots.len(), 1);
    assert_eq!(bots[0].state, State::Playing);
    h.tick(300);
    assert_eq!(h.started.len(), 2, "no further restarts");
}

/// A lowered `Bots:Max` never removes bots players added (bots page,
/// Limits): after a recycle the arena keeps all three, and `ADD_REQ` is
/// refused with code 3 until it is under the new limit.
#[test]
fn a_lowered_max_keeps_the_added_bots_and_refuses_new_ones() {
    let dir = temp_zone(true, "IdleLeave = 600");
    let conf = dir.0.join("arenas/(default)/arena.conf");
    std::fs::write(&conf, "[Bots]\nMax = 3\nBurst = 50\n").expect("write");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.fly(staff, 0, 0);
    h.add_at(staff, 1, Behaviour::Idle, 0, 3, "Sparrow");
    h.add_at(staff, 1, Behaviour::Idle, 0, 7, "Heron");
    h.add_at(staff, 1, Behaviour::Idle, 0, 3, "Osprey");
    for i in 0..3 {
        h.bot_arrives(i);
    }
    h.arena_lines(staff);
    std::fs::write(&conf, "[Bots]\nMax = 2\nBurst = 50\n").expect("write");
    arenaman::reload_config(&mut h.zone);
    let arena = h.zone.players.get(staff).and_then(|p| p.arena).expect("in");
    assert!(arenaman::recycle_arena(&mut h.zone, arena), "recycled");
    h.tick(300);
    let lines = h.arena_lines(staff);
    assert!(
        !lines.iter().any(|l| l.contains("was removed")),
        "{lines:?}"
    );
    let names: Vec<String> = h.states(staff).into_iter().map(|(n, _)| n).collect();
    assert_eq!(names, ["Sparrow", "Heron", "Osprey"]);
    assert!(
        (0..3).all(|i| h.started.get(i).1.load(Ordering::SeqCst)),
        "every program still runs"
    );
    let (list, _) = h.list(staff);
    assert_eq!(list.len(), 3);
    h.take(staff);
    h.add(staff, 1, Behaviour::Idle, 0, "Bramble");
    assert_eq!(h.take(staff), vec![result(kind::ADD_REQ, code::FULL)]);
    for name in ["Osprey", "Heron"] {
        h.request(staff, &BotsMessage::RemoveReq { name: name.into() });
    }
    h.take(staff);
    h.add(staff, 1, Behaviour::Idle, 0, "Bramble");
    assert_eq!(h.take(staff)[0], result(kind::ADD_REQ, code::DONE));
}

/// Writes an executable script for a launcher test from a child `sh`, fed
/// on its standard input and waited for. The test process never opens the
/// file for writing, so no fork another test thread makes can inherit a
/// write handle to it and make the spawn fail with "text file busy"
/// (`ETXTBSY`); the launcher's retry covers that case too.
#[cfg(unix)]
fn write_script(path: &std::path::Path, text: impl AsRef<[u8]>) {
    use std::io::Write;
    let mut sh = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("sh writes the script");
    let mut stdin = sh.stdin.take().expect("stdin");
    stdin.write_all(text.as_ref()).expect("script text");
    drop(stdin);
    assert!(sh.wait().expect("sh").success(), "the script was written");
}

/// A guard against a launcher test that hangs: long past anything a busy
/// machine needs, so it never decides a result, only ends a stuck run.
#[cfg(unix)]
const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(300);

/// Waits until `done`, with no limit that decides the result: past
/// [`HANG_GUARD`] the test panics "hung".
#[cfg(unix)]
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let guard = std::time::Instant::now() + HANG_GUARD;
    while !done() {
        assert!(std::time::Instant::now() < guard, "hung: {what}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// A program whose `--help` writes far more than a pipe holds (256 KiB of
/// padding, then the flags) still answers: the help is read while the
/// program runs, so it never blocks on a full pipe. The flags at the end are
/// found.
#[cfg(unix)]
#[test]
fn a_long_help_is_read_while_it_is_written() {
    let dir = temp_zone(false, "");
    let out = dir.0.join("seen.txt");
    let script = dir.0.join("wordy-bot.sh");
    write_script(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$1\" = --help ]; then head -c 262144 /dev/zero | tr '\\000' '#'; printf '\\n  --senses <how>\\n  --no-packs  x\\n'; exit 0; fi\nfor a in \"$@\"; do printf 'arg %s\\n' \"$a\"; done > '{}.tmp'\nmv '{}.tmp' '{}'\n",
            out.display(),
            out.display(),
            out.display()
        ),
    );
    let launch = Launch {
        server: "127.0.0.1:5000".parse().unwrap(),
        name: "Kestrel".into(),
        password: "invented-pass-0123".into(),
        arena: "0".into(),
        ship: 3,
        behaviour: Behaviour::Chase,
        route: None,
        region: None,
        skill: Skill::Normal,
        senses: Senses::Machine,
        radar_px: None,
    };
    let mut launcher = bots::ProgramLauncher {
        program: script,
        takes: None,
        help_wait: None,
    };
    let _child = launcher.start(&launch).expect("the script starts");
    assert_eq!(
        launcher.takes,
        Some(bots::Takes {
            senses: true,
            no_packs: true,
            ..bots::Takes::default()
        })
    );
    wait_for("the script's output", || out.exists());
    let seen = std::fs::read_to_string(&out).expect("the script ran");
    assert!(seen.contains("arg --senses\narg machine\n"), "{seen}");
    assert!(seen.contains("arg --no-packs\n"), "{seen}");
}

/// A program whose `--help` never answers in the launcher's wait gets none
/// of the newer flags, and still starts. The zone waits [`bots::HELP_WAIT`];
/// this launcher waits a fifth of a second for a `--help` that sleeps ten
/// minutes, so the result never depends on how busy the machine is.
#[cfg(unix)]
#[test]
fn a_program_whose_help_never_answers_gets_no_new_flags() {
    assert_eq!(bots::HELP_WAIT, std::time::Duration::from_secs(3));
    assert_eq!(
        bots::ProgramLauncher::new("oss-bot".into()).help_wait,
        Some(bots::HELP_WAIT)
    );
    let dir = temp_zone(false, "");
    let out = dir.0.join("seen.txt");
    let script = dir.0.join("silent-bot.sh");
    write_script(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$1\" = --help ]; then exec sleep 600; fi\nfor a in \"$@\"; do printf 'arg %s\\n' \"$a\"; done > '{}.tmp'\nmv '{}.tmp' '{}'\n",
            out.display(),
            out.display(),
            out.display()
        ),
    );
    let launch = Launch {
        server: "127.0.0.1:5000".parse().unwrap(),
        name: "Kestrel".into(),
        password: "invented-pass-0123".into(),
        arena: "0".into(),
        ship: 3,
        behaviour: Behaviour::Chase,
        route: None,
        region: None,
        skill: Skill::Hard,
        senses: Senses::Machine,
        radar_px: Some(512),
    };
    let mut launcher = bots::ProgramLauncher {
        program: script,
        takes: None,
        help_wait: Some(std::time::Duration::from_millis(200)),
    };
    let asked = std::time::Instant::now();
    let _child = launcher.start(&launch).expect("the script starts");
    assert!(
        asked.elapsed() < std::time::Duration::from_secs(600),
        "the --help was stopped, not waited out"
    );
    assert_eq!(launcher.takes, Some(bots::Takes::default()));
    wait_for("the script's output", || out.exists());
    let seen = std::fs::read_to_string(&out).expect("the script ran");
    assert!(seen.contains("arg --no-extensions\n"), "{seen}");
    for flag in ["--skill", "--senses", "--no-packs", "--radar-px"] {
        assert!(!seen.contains(flag), "{flag}: {seen}");
    }
}

/// The real launcher keeps the last lines a program writes to its standard
/// error, each cut short, and says how it ended.
#[cfg(unix)]
#[test]
fn the_real_launcher_keeps_how_a_program_ended() {
    let dir = temp_zone(false, "");
    let script = dir.0.join("crashing-bot.sh");
    let long = "x".repeat(bots::ENDED_LINE_CHARS + 50);
    write_script(
        &script,
        format!(
            "#!/bin/sh\n[ \"$1\" = --help ] && exit 0\ni=1\nwhile [ $i -le 12 ]; do echo \"line $i\" >&2; i=$((i+1)); done\necho '{long}' >&2\necho \"thread 'main' panicked at invented.rs:1:1\" >&2\nexit 3\n"
        ),
    );
    let launch = Launch {
        server: "127.0.0.1:5000".parse().unwrap(),
        name: "Kestrel".into(),
        password: "invented-pass-0123".into(),
        arena: "duel".into(),
        ship: 3,
        behaviour: Behaviour::Idle,
        route: None,
        region: None,
        skill: Skill::Normal,
        senses: Senses::Human,
        radar_px: None,
    };
    let mut launcher = bots::ProgramLauncher {
        program: script,
        takes: None,
        help_wait: None,
    };
    let mut child = launcher.start(&launch).expect("the script starts");
    wait_for("the script to end", || !child.running());
    assert!(!child.running(), "the script ended");
    // the reader may not have read the last lines when the program ends
    // (`ended` waits for it only a moment): ask again until they are there
    let mut how = child.ended();
    wait_for("the last line", || {
        how = child.ended();
        how.output.last().map(String::as_str) == Some("thread 'main' panicked at invented.rs:1:1")
    });
    assert!(how.status.contains('3'), "{}", how.status);
    assert_eq!(how.output.len(), bots::ENDED_LINES, "{:?}", how.output);
    assert_eq!(
        how.output.last().map(String::as_str),
        Some("thread 'main' panicked at invented.rs:1:1")
    );
    assert_eq!(how.output[0], "line 7", "the last lines, oldest first");
    let cut = &how.output[bots::ENDED_LINES - 2];
    assert_eq!(cut.chars().count(), bots::ENDED_LINE_CHARS, "cut short");
}

/// Two megabytes of standard error with no line break come back as one
/// line cut short: the launcher reads it in chunks and keeps only the start.
#[cfg(unix)]
#[test]
fn the_real_launcher_cuts_output_with_no_line_breaks() {
    let dir = temp_zone(false, "");
    let script = dir.0.join("chatty-bot.sh");
    write_script(
        &script,
        "#!/bin/sh\n[ \"$1\" = --help ] && exit 0\nhead -c 2000000 /dev/zero | tr '\\000' y >&2\nexit 4\n",
    );
    let launch = Launch {
        server: "127.0.0.1:5000".parse().unwrap(),
        name: "Kestrel".into(),
        password: "invented-pass-0123".into(),
        arena: "duel".into(),
        ship: 3,
        behaviour: Behaviour::Idle,
        route: None,
        region: None,
        skill: Skill::Normal,
        senses: Senses::Human,
        radar_px: None,
    };
    let mut launcher = bots::ProgramLauncher {
        program: script,
        takes: None,
        help_wait: None,
    };
    let mut child = launcher.start(&launch).expect("the script starts");
    wait_for("the script to end", || !child.running());
    assert!(
        !child.running(),
        "the script ended, never blocked on its pipe"
    );
    // as above: ask again until the reader has read to the end
    let mut how = child.ended();
    wait_for("the output", || {
        how = child.ended();
        !how.output.is_empty()
    });
    assert!(how.status.contains('4'), "{}", how.status);
    assert_eq!(how.output, vec!["y".repeat(bots::ENDED_LINE_CHARS)]);
}

/// The real launcher hands the pass over in the environment, never on the
/// command line (which any local user can list), and an arena whose name
/// starts with `-` reaches the program as `--arena`'s value.
#[cfg(unix)]
#[test]
fn the_pass_goes_in_the_environment_not_on_the_command_line() {
    let dir = temp_zone(false, "");
    let out = dir.0.join("seen.txt");
    let script = dir.0.join("fake-bot.sh");
    write_script(
        &script,
        format!(
            "#!/bin/sh\n{{ for a in \"$@\"; do printf 'arg %s\\n' \"$a\"; done; printf 'env %s\\n' \"${}\"; }} > '{}'\n",
            bots::PASS_ENV,
            out.display()
        ),
    );

    let launch = Launch {
        server: "127.0.0.1:5000".parse().unwrap(),
        name: "Kestrel".into(),
        password: "invented-pass-0123".into(),
        arena: "-x".into(),
        ship: 3,
        behaviour: Behaviour::Idle,
        route: None,
        region: None,
        skill: Skill::Normal,
        senses: Senses::Human,
        radar_px: None,
    };
    let args = bots::launch_args(&launch);
    assert!(
        !args.iter().any(|a| a.contains("invented-pass")),
        "{args:?}"
    );
    assert!(!args.iter().any(|a| a == "--password"), "{args:?}");
    let at = args.iter().position(|a| a == "--arena").unwrap();
    assert_eq!(args[at + 1], "-x");

    let mut launcher = bots::ProgramLauncher {
        program: script,
        takes: None,
        help_wait: None,
    };
    let mut child = launcher.start(&launch).expect("the script starts");
    wait_for("the script to end", || !child.running());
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

/// The real launcher asks the program's `--help` once and passes only the
/// newer flags it lists: an `oss-bot` without `--skill` still starts.
#[cfg(unix)]
#[test]
fn the_program_gets_only_the_flags_its_help_lists() {
    let dir = temp_zone(false, "");
    let out = dir.0.join("seen.txt");
    let asked = dir.0.join("asked.txt");
    let script = dir.0.join("fake-bot.sh");
    write_script(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$1\" = --help ]; then echo help >> '{}'; printf '  --senses <how>         human or machine\\n'; exit 0; fi\nfor a in \"$@\"; do printf 'arg %s\\n' \"$a\"; done > '{}'\n",
            asked.display(),
            out.display()
        ),
    );
    let mut launch = Launch {
        server: "127.0.0.1:5000".parse().unwrap(),
        name: "Kestrel".into(),
        password: "invented-pass-0123".into(),
        arena: "0".into(),
        ship: 3,
        behaviour: Behaviour::Roam,
        route: None,
        region: None,
        skill: Skill::Hard,
        senses: Senses::Machine,
        radar_px: None,
    };
    let mut launcher = bots::ProgramLauncher {
        program: script,
        takes: None,
        help_wait: None,
    };
    let seen = |launcher: &mut bots::ProgramLauncher, l: &Launch| {
        let _ = std::fs::remove_file(&out);
        let mut child = launcher.start(l).expect("the script starts");
        wait_for("the script to end", || !child.running());
        std::fs::read_to_string(&out).expect("the script ran")
    };
    let first = seen(&mut launcher, &launch);
    assert!(first.contains("arg --senses\narg machine\n"), "{first}");
    assert!(!first.contains("--skill"), "{first}");
    assert!(first.contains("arg --no-extensions\n"), "{first}");
    assert!(!first.contains("--no-packs"), "{first}");
    launch.senses = Senses::Human;
    let second = seen(&mut launcher, &launch);
    assert!(second.contains("arg --senses\narg human\n"), "{second}");
    assert_eq!(
        std::fs::read_to_string(&asked).unwrap(),
        "help\n",
        "asked once"
    );
    assert_eq!(
        bots::Takes::from_help(
            "  --skill <level>  easy\n  --senses <how>\n  --no-packs  x\n  --radar-px <pixels>"
        ),
        bots::Takes::ALL
    );
    let all = bots::launch_args(&launch);
    let at = all.iter().position(|a| a == "--skill").unwrap();
    assert_eq!(all[at + 1..], ["hard", "--senses", "human"]);
}

/// A program whose `--help` lists `--no-packs` is started with it, keeping
/// the movement extensions (and so `position_rate`) without the zone's
/// packs, and never with `--no-extensions`.
#[cfg(unix)]
#[test]
fn a_program_that_takes_no_packs_keeps_the_extensions() {
    let dir = temp_zone(false, "");
    let out = dir.0.join("seen.txt");
    let script = dir.0.join("fake-bot.sh");
    write_script(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$1\" = --help ]; then printf '  --no-packs             Offer the extensions\\n'; exit 0; fi\nfor a in \"$@\"; do printf 'arg %s\\n' \"$a\"; done > '{}'\n",
            out.display()
        ),
    );
    let launch = Launch {
        server: "127.0.0.1:5000".parse().unwrap(),
        name: "Kestrel".into(),
        password: "invented-pass-0123".into(),
        arena: "0".into(),
        ship: 3,
        behaviour: Behaviour::Chase,
        route: None,
        region: None,
        skill: Skill::Normal,
        senses: Senses::Human,
        radar_px: None,
    };
    let mut launcher = bots::ProgramLauncher {
        program: script,
        takes: None,
        help_wait: None,
    };
    let mut child = launcher.start(&launch).expect("the script starts");
    wait_for("the script to end", || !child.running());
    let seen = std::fs::read_to_string(&out).expect("the script ran");
    assert!(seen.contains("arg --no-packs\n"), "{seen}");
    assert!(!seen.contains("--no-extensions"), "{seen}");
    assert!(seen.contains("arg --chase\n"), "{seen}");
}

/// A program whose `--help` doesn't list `--radar-px` gets no `--radar-px`
/// even with `Bots:Radar` set: an `oss-bot` without the radar setting still
/// starts, as with `--skill` and `--senses`.
#[cfg(unix)]
#[test]
fn a_program_whose_help_lacks_radar_px_gets_no_radar_flag() {
    let dir = temp_zone(true, "Radar = 512");
    let out = dir.0.join("seen.txt");
    let script = dir.0.join("fake-bot.sh");
    write_script(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$1\" = --help ]; then printf '  --skill <level>  easy\\n  --senses <how>\\n'; exit 0; fi\nfor a in \"$@\"; do printf 'arg %s\\n' \"$a\"; done > '{}.tmp'\nmv '{}.tmp' '{}'\n",
            out.display(),
            out.display(),
            out.display()
        ),
    );
    let mut h = H::new(&dir);
    // The real launcher, which asks the program itself what it takes.
    bots::set_launcher(
        &mut h.zone,
        Box::new(bots::ProgramLauncher {
            program: script,
            takes: None,
            help_wait: None,
        }),
    );
    let staff = h.join("staff-pilot", true);
    h.add(staff, 1, Behaviour::Chase, 0, "Sparrow");
    assert_eq!(
        h.take(staff),
        vec![
            result(kind::ADD_REQ, code::DONE),
            BotsMessage::List {
                manage: true,
                max: 8,
                senses: ArenaSenses::default(),
                fill_teams: false,
                bots: vec![entry(State::Joining, 1, Behaviour::Chase, 0, "Sparrow")],
                matches: vec![],
            },
        ]
    );
    wait_for("the script's output", || out.exists());
    let seen = std::fs::read_to_string(&out).expect("the script ran");
    assert!(seen.contains("arg --chase\n"), "{seen}");
    assert!(!seen.contains("--radar-px"), "{seen}");
}

/// Skill and senses over the zone link (zone-link 0.11.0 and 0.12.0): the
/// zone's defaults and highest from `[Bots]`, each bot's own capped to
/// them, the program started with what the bot plays at, and a changed
/// skill starting it again.
#[test]
fn skill_and_senses_over_the_zone_link() {
    let dir = temp_zone(false, "");
    let w = |p: &str, data: &[u8]| {
        let p = dir.0.join(p);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    };
    w(
        "conf/global.conf",
        format!(
            "[Packs]\nOptional = {PACK_ID} 2.0.0\n[Bots]\nServer = 127.0.0.1:5000\nIdleLeave = 600\nSkill = easy\nMaxSkill = hard\nSenses = machine\n[Arenas]\nOwnerWrites = bots\n"
        )
        .as_bytes(),
    );
    w(
        "conf/groupdef.conf",
        b"[default]\ncmd_go\n[sysop]\ncmd_go\nzonelink_arenas\n",
    );
    w("conf/staff.conf", b"[(global)]\nzone op = sysop\n");
    w("arena-templates/default/arena.conf", b"[Misc]\nA = 1\n");
    // an arena of the zone's that allows no machine senses
    w("arenas/calm/arena.conf", b"[Bots]\nAllowMachine = off\n");
    let mut h = H::with(&dir, &["arenaown"]);
    let bindings: std::collections::BTreeMap<String, String> = [("b_op", "zone op")]
        .map(|(b, n)| (b.to_owned(), n.to_owned()))
        .into();
    let scopes = ["read".to_owned(), "arenas".to_owned()];
    let ask = |h: &mut H, op: &str, args: serde_json::Value| {
        let args: serde_json::Map<String, serde_json::Value> =
            serde_json::from_value(args).expect("args");
        let (res, _) =
            bots::link_answer(&mut h.zone, &bindings, &scopes, 0, "r", op, "b_op", &args);
        let res = serde_json::to_value(res).expect("res");
        assert!(res["error"].is_null(), "{res}");
        res["ok"].clone()
    };
    let op = h.join("zone op", true);
    h.go(op, 8, "duel");
    let ok = ask(
        &mut h,
        "set_bots",
        serde_json::json!({"name": "duel", "changes": [
            {"do": "add", "bot": "Plain", "ship": 1, "behaviour": "roam", "team": 1, "priority": 5},
            {"do": "add", "bot": "Ace", "ship": 2, "behaviour": "roam", "team": 1, "priority": 5,
             "skill": "expert", "senses": "human"},
        ]}),
    );
    assert_eq!(
        ok["skills"],
        serde_json::json!({"default": "easy", "max": "hard"})
    );
    assert_eq!(
        ok["senses"],
        serde_json::json!({"default": "machine", "machine": true})
    );
    assert!(ok["bots"][0].get("skill").is_none(), "{ok}");
    assert_eq!(ok["bots"][1]["skill"], "hard", "capped to the highest");
    assert_eq!(ok["bots"][1]["senses"], "human");
    let plain = h.started.get(0).0;
    assert_eq!((plain.skill, plain.senses), (Skill::Easy, Senses::Machine));
    let ace = h.started.get(1).0;
    assert_eq!((ace.skill, ace.senses), (Skill::Hard, Senses::Human));

    // a set without skill or senses starts nothing again
    ask(
        &mut h,
        "set_bots",
        serde_json::json!({"name": "duel", "changes": [
            {"do": "set", "bot": "plain", "team": 1, "priority": 6},
        ]}),
    );
    assert!(h.started.get(0).1.load(Ordering::SeqCst));
    assert_eq!(h.started.len(), 2);
    // a changed skill: the program stops, and the bot comes back with it
    let ok = ask(
        &mut h,
        "set_bots",
        serde_json::json!({"name": "duel", "changes": [
            {"do": "set", "bot": "plain", "team": 1, "priority": 6, "skill": "hard"},
        ]}),
    );
    assert_eq!(ok["bots"][0]["skill"], "hard", "{ok}");
    assert!(!h.started.get(0).1.load(Ordering::SeqCst), "stopped");
    h.tick(1600);
    assert_eq!(h.started.len(), 3, "back with a new program");
    let again = h.started.get(2).0;
    assert_eq!((again.name.as_str(), again.skill), ("Plain", Skill::Hard));

    // machine senses where the arena allows none are human
    h.go(op, 8, "calm");
    let ok = ask(
        &mut h,
        "set_bots",
        serde_json::json!({"name": "calm", "changes": [
            {"do": "add", "bot": "Quiet", "ship": 1, "behaviour": "roam", "team": 1, "priority": 5,
             "senses": "machine"},
        ]}),
    );
    assert_eq!(
        ok["senses"],
        serde_json::json!({"default": "human", "machine": false})
    );
    assert_eq!(ok["bots"][0]["senses"], "human");
    let quiet = h.started.get(3).0;
    assert_eq!(
        (quiet.name.as_str(), quiet.senses),
        ("Quiet", Senses::Human)
    );
}

/// Skill and senses from the pack (bots 0.3.0 and 0.4.0): a bot's own,
/// capped to `MaxSkill`, in its program's launch and in `LIST`, which also
/// carries the arena's senses; `SET_REQ` changes them, and a bot whose
/// skill changes starts again with it.
#[test]
fn skill_and_senses_from_the_pack() {
    use oss_proto::ext::bots::{Senses as WireSenses, Skill as WireSkill};

    let dir = temp_zone(
        true,
        "IdleLeave = 600\nBurst = 50\nSkill = easy\nMaxSkill = hard\nSenses = machine",
    );
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    let add = |h: &mut H, name: &str, skill, senses| {
        h.request(
            staff,
            &BotsMessage::AddReq {
                ship: 1,
                behaviour: Behaviour::Roam,
                team: 0,
                priority: 5,
                name: name.into(),
                route: None,
                region: None,
                skill,
                senses,
            },
        );
        assert_eq!(h.take(staff)[0], result(kind::ADD_REQ, code::DONE));
    };
    // a 0.2.0 ADD_REQ, a 0.3.0 one asking for more than the arena allows,
    // and a 0.4.0 one with its own senses
    add(&mut h, "Plain", None, None);
    add(&mut h, "Ace", Some(WireSkill::Expert), None);
    add(
        &mut h,
        "Calm",
        Some(WireSkill::Default),
        Some(WireSenses::Human),
    );
    let launched: Vec<(String, Skill, Senses)> = (0..3)
        .map(|i| {
            let l = h.started.get(i).0;
            (l.name, l.skill, l.senses)
        })
        .collect();
    assert_eq!(
        launched,
        [
            ("Plain".into(), Skill::Easy, Senses::Machine),
            ("Ace".into(), Skill::Hard, Senses::Machine),
            ("Calm".into(), Skill::Easy, Senses::Human),
        ]
    );
    h.request(staff, &BotsMessage::ListReq);
    let Some(BotsMessage::List { senses, bots, .. }) = h.take(staff).pop() else {
        panic!("no LIST");
    };
    assert_eq!(
        senses,
        ArenaSenses {
            default: WireSenses::Machine,
            machine: true
        }
    );
    let shown: Vec<_> = bots.iter().map(|b| (b.skill, b.senses)).collect();
    assert_eq!(
        shown,
        [
            (Some(WireSkill::Default), Some(WireSenses::Machine)),
            (Some(WireSkill::Hard), Some(WireSenses::Machine)),
            (Some(WireSkill::Default), Some(WireSenses::Human)),
        ],
        "each bot's own skill, 0 for the arena's, and the senses it has"
    );

    // a 0.2.0 SET_REQ leaves both, and starts nothing again
    let plain = h.bot_arrives(0);
    h.take(staff);
    let set = |h: &mut H, skill, senses| {
        h.request(
            staff,
            &BotsMessage::SetReq {
                name: "plain".into(),
                team: 0,
                priority: 6,
                skill,
                senses,
            },
        );
        assert_eq!(h.take(staff)[0], result(kind::SET_REQ, code::DONE));
    };
    set(&mut h, None, None);
    assert!(h.started.get(0).1.load(Ordering::SeqCst));
    assert!(h.zone.players.get(plain).is_some(), "still in");
    // a skill of its own: the program stops, and the bot comes back with it
    set(&mut h, Some(WireSkill::Normal), None);
    assert!(!h.started.get(0).1.load(Ordering::SeqCst), "stopped");
    h.tick(1600);
    assert_eq!(h.started.len(), 4, "back with a new program");
    let again = h.started.get(3).0;
    assert_eq!(
        (again.name.as_str(), again.skill, again.senses),
        ("Plain", Skill::Normal, Senses::Machine)
    );
    let (bots, _) = h.list(staff);
    assert_eq!(bots[0].skill, Some(WireSkill::Normal));
    // senses alone, with the skill as LIST has it
    set(&mut h, Some(WireSkill::Normal), Some(WireSenses::Human));
    let (bots, _) = h.list(staff);
    assert_eq!(
        (bots[0].skill, bots[0].senses),
        (Some(WireSkill::Normal), Some(WireSenses::Human))
    );
    // and back to the arena's
    set(&mut h, Some(WireSkill::Default), Some(WireSenses::Default));
    let (bots, _) = h.list(staff);
    assert_eq!(
        (bots[0].skill, bots[0].senses),
        (Some(WireSkill::Default), Some(WireSenses::Machine))
    );
}

/// Where an arena allows no machine senses, a bot asking for them from the
/// pack gets human ones, and `LIST` says so.
#[test]
fn no_machine_senses_where_the_arena_allows_none() {
    use oss_proto::ext::bots::{Senses as WireSenses, Skill as WireSkill};

    let dir = temp_zone(true, "Senses = machine\nAllowMachine = off");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.request(
        staff,
        &BotsMessage::AddReq {
            ship: 1,
            behaviour: Behaviour::Roam,
            team: 0,
            priority: 5,
            name: "Quiet".into(),
            route: None,
            region: None,
            skill: Some(WireSkill::Hard),
            senses: Some(WireSenses::Machine),
        },
    );
    assert_eq!(h.take(staff)[0], result(kind::ADD_REQ, code::DONE));
    assert_eq!(h.started.get(0).0.senses, Senses::Human);
    h.request(staff, &BotsMessage::ListReq);
    let Some(BotsMessage::List { senses, bots, .. }) = h.take(staff).pop() else {
        panic!("no LIST");
    };
    assert_eq!(
        senses,
        ArenaSenses {
            default: WireSenses::Human,
            machine: false
        }
    );
    assert_eq!(bots[0].senses, Some(WireSenses::Human));
}

/// The match-size test zone: an arena that keeps its bots, and a staff pilot.
fn team_zone() -> (TempDir, H, PlayerId) {
    let dir = temp_zone(true, "IdleLeave = 600");
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        "[Bots]\nBurst = 50\n",
    )
    .expect("write");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    (dir, h, staff)
}

fn state(h: &mut H, p: PlayerId, name: &str) -> State {
    h.states(p)
        .into_iter()
        .find(|(n, _)| n == name)
        .map(|(_, s)| s)
        .unwrap_or_else(|| panic!("no bot {name}"))
}

#[test]
fn bots_step_aside_for_pilots_wait_and_come_back() {
    let (_dir, mut h, staff) = team_zone();
    h.request(staff, &BotsMessage::MatchReq { team: 0, size: 2 });
    assert_eq!(h.take(staff)[0], result(kind::MATCH_REQ, code::DONE));
    h.add_at(staff, 1, Behaviour::Roam, 0, 7, "Sparrow");
    h.add_at(staff, 1, Behaviour::Roam, 0, 3, "Heron");
    let heron = {
        h.bot_arrives(0);
        h.bot_arrives(1)
    };
    let (bots, matches) = h.list(staff);
    assert_eq!(matches, vec![MatchSize { team: 0, size: 2 }]);
    assert!(bots.iter().all(|b| b.state == State::Playing), "{bots:?}");

    // A pilot takes a seat: the lower priority bot spectates at once.
    h.fly(staff, 0, 0);
    assert_eq!(state(&mut h, staff, "Heron"), State::Leaving);
    assert_eq!(state(&mut h, staff, "Sparrow"), State::Playing);
    let pl = h.zone.players.get(heron).expect("still here");
    assert_eq!(pl.ship, Ship::SPEC, "spectating");
    assert!(h.started.get(1).1.load(Ordering::SeqCst), "still running");

    // 20 to 60 seconds later it leaves the arena and its program stops.
    h.tick(6100);
    assert_eq!(state(&mut h, staff, "Heron"), State::Waiting);
    assert!(!h.started.get(1).1.load(Ordering::SeqCst), "stopped");
    assert!(
        h.zone.players.get(heron).is_none_or(|p| p.arena.is_none()),
        "out of the arena"
    );
    assert_eq!(h.started.len(), 2);

    // The pilot spectates again: 3 to 15 seconds later the bot comes back
    // with a new program and a new pass.
    h.fly(staff, 8, SPEC);
    assert_eq!(state(&mut h, staff, "Heron"), State::Waiting);
    h.tick(1600);
    assert_eq!(h.started.len(), 3, "a new program");
    let (old, _) = h.started.get(1);
    let (new, _) = h.started.get(2);
    assert_eq!(new.name, "Heron");
    assert_ne!(new.password, old.password, "a new pass");
    assert_eq!(state(&mut h, staff, "Heron"), State::Joining);
    let back = h.bot_arrives(2);
    assert_eq!(state(&mut h, staff, "Heron"), State::Playing);
    let pl = h.zone.players.get(back).expect("back");
    assert_eq!((pl.ship, pl.freq), (Ship(0), 0));
}

#[test]
fn a_leaving_bot_goes_back_in_and_a_waiting_one_stays_out_if_it_no_longer_should_play() {
    let (_dir, mut h, staff) = team_zone();
    h.request(staff, &BotsMessage::MatchReq { team: 0, size: 1 });
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    let sparrow = h.bot_arrives(0);
    h.fly(staff, 0, 0);
    assert_eq!(state(&mut h, staff, "Sparrow"), State::Leaving);
    // The pilot leaves before the bot does: back into its ship at once.
    h.fly(staff, 8, SPEC);
    assert_eq!(state(&mut h, staff, "Sparrow"), State::Playing);
    let pl = h.zone.players.get(sparrow).expect("bot");
    assert_eq!((pl.ship, pl.freq), (Ship(0), 0));

    // Out to waiting; then the pilot spectates and comes back before the
    // bot's return: it stays out.
    h.fly(staff, 0, 0);
    h.tick(6100);
    assert_eq!(state(&mut h, staff, "Sparrow"), State::Waiting);
    h.fly(staff, 8, SPEC);
    h.fly(staff, 0, 0);
    h.tick(1600);
    assert_eq!(h.started.len(), 1, "never started again");
    assert_eq!(state(&mut h, staff, "Sparrow"), State::Waiting);
}

#[test]
fn a_bot_added_where_pilots_fill_the_team_waits_and_counts_against_the_limits() {
    let dir = temp_zone(true, "IdleLeave = 600");
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        "[Bots]\nMax = 1\nBurst = 50\n",
    )
    .expect("write");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.fly(staff, 0, 0);
    h.request(staff, &BotsMessage::MatchReq { team: 0, size: 1 });
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    assert_eq!(h.started.len(), 0, "no program for a bot that waits");
    assert_eq!(state(&mut h, staff, "Sparrow"), State::Waiting);
    h.take(staff);
    h.add(staff, 1, Behaviour::Idle, 1, "Heron");
    assert_eq!(h.take(staff), vec![result(kind::ADD_REQ, code::FULL)]);
    // A team with no match size takes every bot.
    h.request(
        staff,
        &BotsMessage::RemoveReq {
            name: "Sparrow".into(),
        },
    );
    h.add(staff, 1, Behaviour::Idle, 1, "Heron");
    assert_eq!(h.started.len(), 1);
}

#[test]
fn set_moves_a_playing_bot_and_match_sizes_belong_to_the_arena() {
    let (_dir, mut h, staff) = team_zone();
    h.add(staff, 2, Behaviour::Idle, 0, "Sparrow");
    let sparrow = h.bot_arrives(0);
    h.take(staff);
    h.request(
        staff,
        &BotsMessage::SetReq {
            name: "sparrow".into(),
            team: 4,
            priority: 9,
            skill: None,
            senses: None,
        },
    );
    let got = h.take(staff);
    assert_eq!(got[0], result(kind::SET_REQ, code::DONE));
    assert_eq!(h.zone.players.get(sparrow).map(|p| p.freq), Some(4));
    let (bots, _) = h.list(staff);
    assert_eq!((bots[0].team, bots[0].priority), (4, 9));
    h.request(
        staff,
        &BotsMessage::SetReq {
            name: "Nobody".into(),
            team: 1,
            priority: 1,
            skill: None,
            senses: None,
        },
    );
    assert_eq!(
        h.take(staff),
        vec![result(kind::SET_REQ, code::NO_SUCH_BOT)]
    );

    // Eight teams may have a match size; a ninth is refused. Size 0 clears
    // one, and they outlast the bots.
    for team in 0..8 {
        h.request(staff, &BotsMessage::MatchReq { team, size: 2 });
    }
    h.take(staff);
    h.request(staff, &BotsMessage::MatchReq { team: 8, size: 2 });
    assert_eq!(
        h.take(staff),
        vec![result(kind::MATCH_REQ, code::TOO_MANY_MATCHES)]
    );
    h.request(staff, &BotsMessage::MatchReq { team: 3, size: 0 });
    h.request(staff, &BotsMessage::MatchReq { team: 8, size: 4 });
    h.request(staff, &BotsMessage::RemoveAllReq);
    let (bots, matches) = h.list(staff);
    assert!(bots.is_empty());
    let teams: Vec<(u16, u8)> = matches.iter().map(|m| (m.team, m.size)).collect();
    assert_eq!(
        teams,
        vec![
            (0, 2),
            (1, 2),
            (2, 2),
            (4, 2),
            (5, 2),
            (6, 2),
            (7, 2),
            (8, 4)
        ]
    );
}

#[test]
fn the_spectator_team_is_no_bots() {
    let (_dir, mut h, staff) = team_zone();
    let spec = SPEC;
    h.add(staff, 1, Behaviour::Idle, spec, "Sparrow");
    h.request(
        staff,
        &BotsMessage::SetReq {
            name: "Sparrow".into(),
            team: spec,
            priority: 1,
            skill: None,
            senses: None,
        },
    );
    h.request(
        staff,
        &BotsMessage::MatchReq {
            team: spec,
            size: 1,
        },
    );
    assert_eq!(
        h.take(staff),
        vec![
            result(kind::ADD_REQ, code::BAD_TEAM),
            result(kind::SET_REQ, code::BAD_TEAM),
            result(kind::MATCH_REQ, code::BAD_TEAM),
        ]
    );
    assert_eq!(h.started.len(), 0);
}

#[test]
fn a_player_has_a_limit_of_their_own() {
    // The recommended default: the arena's Max or half of MaxTotal rounded
    // up, whichever is smaller (here min(8, 3) = 3).
    let dir = temp_zone(true, "MaxTotal = 5\nIdleLeave = 600");
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        "[Bots]\nBurst = 50\n",
    )
    .expect("write");
    let mut h = H::new(&dir);
    let first = h.join("first-pilot", true);
    let second = h.join("second-pilot", true);
    for _ in 0..3 {
        h.add(first, 1, Behaviour::Idle, 0, "");
    }
    h.take(first);
    h.add(first, 1, Behaviour::Idle, 0, "");
    assert_eq!(h.take(first), vec![result(kind::ADD_REQ, code::YOUR_LIMIT)]);
    h.add(second, 1, Behaviour::Idle, 0, "");
    h.add(second, 1, Behaviour::Idle, 0, "");
    h.take(second);
    // The zone is full now: that is code 3, checked before the player's.
    h.add(second, 1, Behaviour::Idle, 0, "");
    assert_eq!(h.take(second), vec![result(kind::ADD_REQ, code::FULL)]);
    assert_eq!(h.started.len(), 5);
    // Removing one of the first player's bots frees one of their own.
    h.request(
        first,
        &BotsMessage::RemoveReq {
            name: "Kestrel".into(),
        },
    );
    h.add(first, 1, Behaviour::Idle, 0, "");
    assert_eq!(
        h.take(first)
            .last()
            .map(|m| matches!(m, BotsMessage::List { .. })),
        Some(true)
    );
    assert_eq!(h.started.len(), 6);
}

#[test]
fn per_player_setting_and_zero_for_none() {
    for (conf, adds, started) in [
        ("PerPlayer = 1", 2, 1),
        ("PerPlayer = 0\nMaxTotal = 4", 4, 4),
    ] {
        let dir = temp_zone(true, &format!("{conf}\nIdleLeave = 600"));
        std::fs::write(
            dir.0.join("arenas/(default)/arena.conf"),
            "[Bots]\nBurst = 50\n",
        )
        .expect("write");
        let mut h = H::new(&dir);
        let p = h.join("staff-pilot", true);
        for _ in 0..adds {
            h.add(p, 1, Behaviour::Idle, 0, "");
        }
        assert_eq!(h.started.len(), started, "{conf}");
    }
}

#[test]
fn an_arena_with_no_pilot_loses_every_bot_waiting_ones_too() {
    let dir = temp_zone(true, "IdleLeave = 5");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.fly(staff, 0, 0);
    h.request(staff, &BotsMessage::MatchReq { team: 0, size: 1 });
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow"); // waits: the pilot plays
    h.add(staff, 1, Behaviour::Idle, 1, "Heron");
    h.bot_arrives(0);
    h.tick(800);
    assert_eq!(h.states(staff).len(), 2, "a pilot keeps them");
    // A spectator doesn't keep bots.
    h.fly(staff, 8, SPEC);
    h.tick(300);
    assert_eq!(h.states(staff).len(), 2, "not yet");
    h.tick(300);
    assert!(h.states(staff).is_empty(), "every bot out");
    assert!(!h.started.get(0).1.load(Ordering::SeqCst));
    // Match sizes stay with the arena.
    assert_eq!(h.list(staff).1, vec![MatchSize { team: 0, size: 1 }]);
}

#[test]
fn idle_leave_is_at_most_ten_minutes() {
    let dir = temp_zone(true, "IdleLeave = 100000");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    h.bot_arrives(0);
    h.tick(59_000);
    assert_eq!(h.states(staff).len(), 1);
    h.tick(1_200);
    assert!(h.states(staff).is_empty(), "out after 600 seconds");
}

/// The arena's spectator frequency (the default).
const SPEC: u16 = 8025;

const MAP: &[u8] = include_bytes!("../../../zone/arenas/escort/escort.lvl");

#[test]
fn a_guard_region_must_be_one_of_the_maps() {
    let dir = temp_zone(true, "");
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        "[General]\nMap = guarded.lvl\n[Bots]\nBurst = 50\n",
    )
    .expect("write");
    std::fs::create_dir_all(dir.0.join("maps")).expect("mkdir");
    std::fs::write(dir.0.join("maps/guarded.lvl"), MAP).expect("write");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    let guard = |region: &str| BotsMessage::AddReq {
        ship: 1,
        behaviour: Behaviour::Guard,
        team: 0,
        priority: 5,
        name: String::new(),
        route: None,
        region: Some(region.into()),
        skill: None,
        senses: None,
    };
    h.request(staff, &guard("Nowhere"));
    assert_eq!(
        h.take(staff),
        vec![result(kind::ADD_REQ, code::NO_SUCH_REGION)]
    );
    // oss-bot trims the region it is given, and so does the module.
    h.request(staff, &guard(" AttackStart "));
    assert_eq!(h.take(staff)[0], result(kind::ADD_REQ, code::DONE));
    let (l, _) = h.started.get(0);
    assert_eq!(
        (l.behaviour, l.region.as_deref()),
        (Behaviour::Guard, Some("AttackStart"))
    );
    h.request(staff, &guard(" "));
    assert_eq!(
        h.take(staff),
        vec![result(kind::ADD_REQ, code::NO_SUCH_REGION)]
    );

    h.request(
        staff,
        &BotsMessage::AddReq {
            ship: 2,
            behaviour: Behaviour::Patrol,
            team: 1,
            priority: 5,
            name: String::new(),
            route: Some(vec![(10, 20), (30, 40), (512, 1023)]),
            region: None,
            skill: None,
            senses: None,
        },
    );
    assert_eq!(h.take(staff)[0], result(kind::ADD_REQ, code::DONE));
    assert_eq!(
        h.started.get(1).0.route,
        Some(vec![(10, 20), (30, 40), (512, 1023)])
    );
}

#[test]
fn each_behaviour_is_its_flags() {
    let mut l = Launch {
        server: "127.0.0.1:5000".parse().unwrap(),
        name: "Kestrel".into(),
        password: "invented-pass-0123".into(),
        arena: "0".into(),
        ship: 3,
        behaviour: Behaviour::Idle,
        route: None,
        region: None,
        skill: Skill::Normal,
        senses: Senses::Human,
        radar_px: None,
    };
    let tail = |l: &Launch| {
        let a = bots::launch_args_taking(l, bots::Takes::default());
        let at = a.iter().position(|x| x == "--no-extensions").unwrap();
        a[at + 1..].to_vec()
    };
    assert_eq!(tail(&l), ["--manoeuvre", "stationary"]);
    l.behaviour = Behaviour::Roam;
    assert_eq!(tail(&l), ["--fly"]);
    l.behaviour = Behaviour::Chase;
    assert_eq!(tail(&l), ["--chase"]);
    l.behaviour = Behaviour::Patrol;
    l.route = Some(vec![(1, 2), (300, 1023)]);
    // Tiles on the wire, the tile's centre in pixels for oss-bot.
    assert_eq!(tail(&l), ["--patrol", "24,40;4808,16376"]);
    l.route = Some(vec![(0, 0)]);
    assert_eq!(tail(&l), ["--patrol", "8,8"]);
    l.behaviour = Behaviour::Guard;
    l.region = Some("-Base One".into());
    assert_eq!(tail(&l), ["--guard", "-Base One"], "one argument, as given");
}

/// The hunting range: unset or `map` (of any case) starts the bots without
/// `--radar-px` — they hunt the whole map, as before.
#[test]
fn the_default_and_map_pass_no_radar_flag() {
    for conf in ["", "Radar = map", "Radar = MAP"] {
        let dir = temp_zone(true, conf);
        let mut h = H::new(&dir);
        let staff = h.join("staff-pilot", true);
        h.add(staff, 1, Behaviour::Chase, 0, "Sparrow");
        assert_eq!(
            h.take(staff),
            vec![
                result(kind::ADD_REQ, code::DONE),
                BotsMessage::List {
                    manage: true,
                    max: 8,
                    senses: ArenaSenses::default(),
                    fill_teams: false,
                    bots: vec![entry(State::Joining, 1, Behaviour::Chase, 0, "Sparrow")],
                    matches: vec![],
                },
            ]
        );
        let (l, _) = h.started.get(0);
        assert_eq!(l.radar_px, None, "{conf:?}");
        let args = bots::launch_args(&l);
        assert!(!args.iter().any(|a| a == "--radar-px"), "{args:?}");
    }
}

/// A radar range goes to each bot the module starts as `--radar-px
/// <pixels>`: the arena's own `Bots:Radar` wins over the global one, as the
/// other per-arena settings do, and the bounds 1 and 16384 are ranges.
#[test]
fn a_radar_range_goes_to_each_bot_as_radar_px() {
    let dir = temp_zone(true, "Radar = 512");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.add(staff, 1, Behaviour::Chase, 0, "Sparrow");
    h.add(staff, 2, Behaviour::Roam, 0, "Heron");
    assert_eq!(
        h.take(staff),
        vec![
            result(kind::ADD_REQ, code::DONE),
            BotsMessage::List {
                manage: true,
                max: 8,
                senses: ArenaSenses::default(),
                fill_teams: false,
                bots: vec![entry(State::Joining, 1, Behaviour::Chase, 0, "Sparrow")],
                matches: vec![],
            },
            result(kind::ADD_REQ, code::DONE),
            BotsMessage::List {
                manage: true,
                max: 8,
                senses: ArenaSenses::default(),
                fill_teams: false,
                bots: vec![
                    entry(State::Joining, 1, Behaviour::Chase, 0, "Sparrow"),
                    entry(State::Joining, 2, Behaviour::Roam, 0, "Heron"),
                ],
                matches: vec![],
            },
        ]
    );
    for i in 0..2 {
        let (l, _) = h.started.get(i);
        assert_eq!(l.radar_px, Some(512));
        let args = bots::launch_args(&l);
        let at = args
            .iter()
            .position(|a| a == "--radar-px")
            .expect("the flag");
        assert_eq!(args[at + 1..], ["512"], "its value, last of all");
    }

    // The arena's own [Bots] wins over the global one.
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        "[Misc]\nA = 1\n[Bots]\nRadar = 256\n",
    )
    .expect("write");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.add(staff, 1, Behaviour::Chase, 0, "Sparrow");
    assert_eq!(
        h.take(staff),
        vec![
            result(kind::ADD_REQ, code::DONE),
            BotsMessage::List {
                manage: true,
                max: 8,
                senses: ArenaSenses::default(),
                fill_teams: false,
                bots: vec![entry(State::Joining, 1, Behaviour::Chase, 0, "Sparrow")],
                matches: vec![],
            },
        ]
    );
    assert_eq!(h.started.get(0).0.radar_px, Some(256));

    // The bounds are ranges.
    for px in [1_u32, 16_384] {
        let dir = temp_zone(true, &format!("Radar = {px}"));
        let mut h = H::new(&dir);
        let staff = h.join("staff-pilot", true);
        h.add(staff, 1, Behaviour::Chase, 0, "Sparrow");
        assert_eq!(
            h.take(staff),
            vec![
                result(kind::ADD_REQ, code::DONE),
                BotsMessage::List {
                    manage: true,
                    max: 8,
                    senses: ArenaSenses::default(),
                    fill_teams: false,
                    bots: vec![entry(State::Joining, 1, Behaviour::Chase, 0, "Sparrow")],
                    matches: vec![],
                },
            ]
        );
        assert_eq!(h.started.get(0).0.radar_px, Some(px));
    }
}

/// `Bots:Radar` that is no range — 0, a negative, over 16384, or not a
/// number — is refused: the bots hunt the whole map, and the module warns
/// of a global one when it loads. An arena's own bad value is refused the
/// same, over a good global one.
#[test]
fn a_radar_range_that_is_no_range_is_refused() {
    use tracing_subscriber::prelude::*;

    for value in ["0", "-1", "16385", "fast", "1.5"] {
        let dir = temp_zone(true, &format!("Radar = {value}"));
        let logs = Logs::default();
        let sub = tracing_subscriber::registry().with(logs.clone());
        let mut h = tracing::subscriber::with_default(sub, || H::new(&dir));
        let lines = logs.0.lock().unwrap().clone();
        let warned = lines
            .iter()
            .any(|l| l.0 == "bots" && l.1.contains(&format!("radar={value}")));
        assert!(warned, "{value:?}: {lines:?}");
        let staff = h.join("staff-pilot", true);
        h.add(staff, 1, Behaviour::Chase, 0, "Sparrow");
        assert_eq!(
            h.take(staff),
            vec![
                result(kind::ADD_REQ, code::DONE),
                BotsMessage::List {
                    manage: true,
                    max: 8,
                    senses: ArenaSenses::default(),
                    fill_teams: false,
                    bots: vec![entry(State::Joining, 1, Behaviour::Chase, 0, "Sparrow")],
                    matches: vec![],
                },
            ]
        );
        let (l, _) = h.started.get(0);
        assert_eq!(l.radar_px, None, "{value:?}");
        let args = bots::launch_args(&l);
        assert!(!args.iter().any(|a| a == "--radar-px"), "{args:?}");
    }

    // An arena's own bad value is refused too: the whole map, whatever the
    // global one says.
    let dir = temp_zone(true, "Radar = 512");
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        "[Misc]\nA = 1\n[Bots]\nRadar = 0\n",
    )
    .expect("write");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.add(staff, 1, Behaviour::Chase, 0, "Sparrow");
    assert_eq!(
        h.take(staff),
        vec![
            result(kind::ADD_REQ, code::DONE),
            BotsMessage::List {
                manage: true,
                max: 8,
                senses: ArenaSenses::default(),
                fill_teams: false,
                bots: vec![entry(State::Joining, 1, Behaviour::Chase, 0, "Sparrow")],
                matches: vec![],
            },
        ]
    );
    assert_eq!(h.started.get(0).0.radar_px, None);
}

// ---- the spec's vectors --------------------------------------------------------

mod vectors {
    //! The bots vectors (`vectors/extensions/bots/`, bots 0.5.1 from
    //! subspace-extensions 66c014b: messages and fill 0.5.0, room 0.5.1, the
    //! rest 0.2.0): `decode`, `encode`, `check_name`, `room`, `who_plays` and
    //! `fill` through the oss-proto functions this module uses, and each
    //! `who_plays` case, and each `fill` case that starts with no fill bot and
    //! no bots elsewhere, again through a zone, with real pilots and bots.

    use super::*;
    use oss_proto::ext::bots::{
        self as spec, BotsError, FillAction, FillBot, FillCount, FillLimits, Limits, Seat,
    };
    use serde_json::{Value, json};

    pub const MESSAGES: &str = include_str!("vectors/extensions/bots/messages.json");
    pub const NAMES: &str = include_str!("vectors/extensions/bots/names.json");
    pub const ROOM: &str = include_str!("vectors/extensions/bots/room.json");
    pub const WHO_PLAYS: &str = include_str!("vectors/extensions/bots/who-plays.json");
    pub const FILL: &str = include_str!("vectors/extensions/bots/fill.json");

    fn num<T: TryFrom<u64>>(v: &Value) -> T {
        T::try_from(v.as_u64().expect("a number"))
            .ok()
            .expect("in range")
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
            .collect()
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    fn request_name(t: u8) -> &'static str {
        match t {
            kind::LIST_REQ => "list_req",
            kind::ADD_REQ => "add_req",
            kind::REMOVE_REQ => "remove_req",
            kind::REMOVE_ALL_REQ => "remove_all_req",
            kind::SET_REQ => "set_req",
            kind::MATCH_REQ => "match_req",
            other => panic!("request byte {other} decoded"),
        }
    }

    fn request_byte(s: &str) -> u8 {
        match s {
            "list_req" => kind::LIST_REQ,
            "add_req" => kind::ADD_REQ,
            "remove_req" => kind::REMOVE_REQ,
            "remove_all_req" => kind::REMOVE_ALL_REQ,
            "set_req" => kind::SET_REQ,
            "match_req" => kind::MATCH_REQ,
            other => panic!("unknown request {other}"),
        }
    }

    fn to_json(m: &BotsMessage) -> Value {
        match m {
            BotsMessage::ListReq => json!({ "msg": "list_req" }),
            BotsMessage::AddReq {
                ship,
                behaviour,
                team,
                priority,
                name,
                route,
                region,
                skill,
                senses,
            } => {
                let mut v = json!({
                    "msg": "add_req", "ship": ship, "behaviour": behaviour.name(),
                    "team": team, "priority": priority, "name": name
                });
                if let Some(r) = route {
                    v["route"] = json!(r.iter().map(|&(x, y)| json!([x, y])).collect::<Vec<_>>());
                }
                if let Some(r) = region {
                    v["region"] = json!(r);
                }
                play_json(&mut v, *skill, *senses);
                v
            }
            BotsMessage::RemoveReq { name } => json!({ "msg": "remove_req", "name": name }),
            BotsMessage::RemoveAllReq => json!({ "msg": "remove_all_req" }),
            BotsMessage::SetReq {
                name,
                team,
                priority,
                skill,
                senses,
            } => {
                let mut v =
                    json!({ "msg": "set_req", "name": name, "team": team, "priority": priority });
                play_json(&mut v, *skill, *senses);
                v
            }
            BotsMessage::MatchReq { team, size } => {
                json!({ "msg": "match_req", "team": team, "size": size })
            }
            BotsMessage::List {
                manage,
                max,
                senses,
                fill_teams,
                bots,
                matches,
            } => json!({
                "msg": "list", "manage": manage, "max": max,
                "senses": { "default": senses.default.name(), "machine": senses.machine },
                "fill_teams": fill_teams,
                "bots": bots.iter().map(|b| {
                    let mut e = json!({
                        "state": b.state.name(), "ship": b.ship, "behaviour": b.behaviour.name(),
                        "team": b.team, "priority": b.priority, "name": b.name,
                    });
                    play_json(&mut e, b.skill, b.senses);
                    if let Some(f) = b.fill {
                        e["fill"] = json!(f);
                    }
                    e
                }).collect::<Vec<_>>(),
                "matches": matches
                    .iter()
                    .map(|m| json!({ "team": m.team, "size": m.size }))
                    .collect::<Vec<_>>(),
            }),
            BotsMessage::Result {
                request,
                code,
                seconds,
            } => {
                let mut v =
                    json!({ "msg": "result", "request": request_name(*request), "code": code });
                if let Some(s) = seconds {
                    v["seconds"] = json!(s);
                }
                v
            }
        }
    }

    /// Adds `skill` and `senses` when they are there (bots 0.3.0, 0.4.0).
    fn play_json(v: &mut Value, skill: Option<spec::Skill>, senses: Option<spec::Senses>) {
        if let Some(k) = skill {
            v["skill"] = json!(k.name());
        }
        if let Some(s) = senses {
            v["senses"] = json!(s.name());
        }
    }

    /// `skill` and `senses` from a message; a name the spec doesn't have is
    /// `malformed`, as encoding it would be.
    fn play_from(v: &Value) -> Result<(Option<spec::Skill>, Option<spec::Senses>), BotsError> {
        let skill = match v.get("skill") {
            None => None,
            Some(k) => Some(
                spec::Skill::from_name(k.as_str().unwrap()).ok_or(BotsError::Malformed("skill"))?,
            ),
        };
        let senses = match v.get("senses") {
            None => None,
            Some(s) => Some(
                spec::Senses::from_name(s.as_str().unwrap())
                    .ok_or(BotsError::Malformed("senses"))?,
            ),
        };
        Ok((skill, senses))
    }

    fn from_json(v: &Value) -> Result<BotsMessage, BotsError> {
        let s = |k: &str| v[k].as_str().expect("a string").to_owned();
        let behaviour = |v: &Value| Behaviour::from_name(v["behaviour"].as_str().unwrap()).unwrap();
        let play = || play_from(v);
        Ok(match v["msg"].as_str().expect("msg") {
            "list_req" => BotsMessage::ListReq,
            "add_req" => BotsMessage::AddReq {
                ship: num(&v["ship"]),
                behaviour: behaviour(v),
                team: num(&v["team"]),
                priority: num(&v["priority"]),
                name: s("name"),
                route: v.get("route").map(|r| {
                    r.as_array()
                        .unwrap()
                        .iter()
                        .map(|p| (num(&p[0]), num(&p[1])))
                        .collect()
                }),
                region: v.get("region").map(|r| r.as_str().unwrap().to_owned()),
                skill: play()?.0,
                senses: play()?.1,
            },
            "remove_req" => BotsMessage::RemoveReq { name: s("name") },
            "remove_all_req" => BotsMessage::RemoveAllReq,
            "set_req" => BotsMessage::SetReq {
                name: s("name"),
                team: num(&v["team"]),
                priority: num(&v["priority"]),
                skill: play()?.0,
                senses: play()?.1,
            },
            "match_req" => BotsMessage::MatchReq {
                team: num(&v["team"]),
                size: num(&v["size"]),
            },
            "list" => BotsMessage::List {
                manage: v["manage"].as_bool().unwrap(),
                max: num(&v["max"]),
                senses: match v.get("senses") {
                    None => spec::ArenaSenses::default(),
                    Some(a) => spec::ArenaSenses {
                        default: spec::Senses::from_name(a["default"].as_str().unwrap())
                            .ok_or(BotsError::Malformed("senses"))?,
                        machine: a["machine"].as_bool().unwrap(),
                    },
                },
                fill_teams: v.get("fill_teams").is_some_and(|f| f.as_bool().unwrap()),
                bots: v["bots"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|b| {
                        let (skill, senses) = play_from(b)?;
                        Ok(BotEntry {
                            state: State::from_name(b["state"].as_str().unwrap()).unwrap(),
                            ship: num(&b["ship"]),
                            behaviour: behaviour(b),
                            team: num(&b["team"]),
                            priority: num(&b["priority"]),
                            name: b["name"].as_str().unwrap().to_owned(),
                            skill,
                            senses,
                            fill: b.get("fill").map(|f| f.as_bool().unwrap()),
                        })
                    })
                    .collect::<Result<_, BotsError>>()?,
                matches: v["matches"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|m| MatchSize {
                        team: num(&m["team"]),
                        size: num(&m["size"]),
                    })
                    .collect(),
            },
            "result" => BotsMessage::Result {
                request: request_byte(v["request"].as_str().unwrap()),
                code: num(&v["code"]),
                seconds: v.get("seconds").map(num),
            },
            other => panic!("unknown bots msg {other}"),
        })
    }

    /// A `who_plays` case's teams (`matches` or `pilots`), as (team, n).
    pub fn team_map(input: &Value, k: &str) -> Vec<(u16, u32)> {
        input[k]
            .as_object()
            .expect("an object")
            .iter()
            .map(|(t, n)| (t.parse().expect("a team"), num(n)))
            .collect()
    }

    fn op(op: &str, input: &Value) -> Result<Value, BotsError> {
        Ok(match op {
            "decode" => to_json(&BotsMessage::decode(&unhex(
                input["payload_hex"].as_str().unwrap(),
            ))?),
            "encode" => json!({ "payload_hex": hex(&from_json(&input["message"])?.encode()?) }),
            "check_name" => {
                let name = input["name"].as_str().unwrap();
                spec::check_name(name)?;
                json!({ "name": name })
            }
            "who_plays" => {
                let matches = team_map(input, "matches");
                let pilots = team_map(input, "pilots");
                let list = input["bots"].as_array().unwrap();
                let seats: Vec<Seat> = list
                    .iter()
                    .map(|b| Seat {
                        team: num(&b["team"]),
                        priority: num(&b["priority"]),
                    })
                    .collect();
                let play = spec::who_plays(
                    &seats,
                    |t| matches.iter().find(|m| m.0 == t).map(|m| m.1 as u8),
                    |t| pilots.iter().find(|p| p.0 == t).map_or(0, |p| p.1),
                );
                let names = |want: bool| -> Vec<Value> {
                    list.iter()
                        .zip(&play)
                        .filter(|(_, p)| **p == want)
                        .map(|(b, _)| b["name"].clone())
                        .collect()
                };
                json!({ "play": names(true), "wait": names(false) })
            }
            "room" => {
                let r = spec::room_with_fill(
                    Limits {
                        arena_limit: num(&input["arena_limit"]),
                        zone_limit: num(&input["zone_limit"]),
                        player_limit: input["player_limit"].as_u64().map(|v| v as u16),
                        arena_bots: num(&input["arena_bots"]),
                        zone_bots: num(&input["zone_bots"]),
                        player_bots: num(&input["player_bots"]),
                    },
                    FillCount {
                        arena: input.get("arena_fill").map_or(0, num),
                        zone: input.get("zone_fill").map_or(0, num),
                    },
                );
                json!({ "max": r.max, "add": r.add })
            }
            "fill" => {
                let matches: Vec<MatchSize> = team_map(input, "matches")
                    .into_iter()
                    .map(|(team, size)| MatchSize {
                        team,
                        size: size as u8,
                    })
                    .collect();
                let pilots = team_map(input, "pilots");
                let added = input["bots"].as_array().unwrap();
                let seats: Vec<Seat> = added
                    .iter()
                    .map(|b| Seat {
                        team: num(&b["team"]),
                        priority: num(&b["priority"]),
                    })
                    .collect();
                let fills = input["fill_bots"].as_array().unwrap();
                let fill_bots: Vec<FillBot> = fills
                    .iter()
                    .map(|f| FillBot {
                        team: num(&f["team"]),
                        state: State::from_name(f["state"].as_str().unwrap()).unwrap(),
                    })
                    .collect();
                let r = spec::fill(
                    input["fill_teams"].as_bool().unwrap(),
                    &seats,
                    &fill_bots,
                    &matches,
                    &pilots,
                    FillLimits {
                        arena_limit: num(&input["arena_limit"]),
                        zone_limit: num(&input["zone_limit"]),
                        zone_other: num(&input["zone_other"]),
                    },
                );
                let names = |want: bool| -> Vec<Value> {
                    added
                        .iter()
                        .zip(&r.play)
                        .filter(|(_, p)| **p == want)
                        .map(|(b, _)| b["name"].clone())
                        .collect()
                };
                let doing = |what: FillAction| -> Vec<Value> {
                    fills
                        .iter()
                        .zip(&r.actions)
                        .filter(|(_, a)| **a == what)
                        .map(|(f, _)| f["name"].clone())
                        .collect()
                };
                json!({
                    "play": names(true), "wait": names(false), "fill": by_team(&r.teams),
                    "leave": doing(FillAction::Leave), "back": doing(FillAction::Back),
                    "remove": doing(FillAction::Remove), "add": by_team(&r.add),
                })
            }
            other => panic!("unknown bots op {other}"),
        })
    }

    /// `(team, count)` pairs as a `{ team: count }` object.
    pub fn by_team(list: &[(u16, u16)]) -> Value {
        Value::Object(
            list.iter()
                .map(|(t, n)| (t.to_string(), json!(n)))
                .collect(),
        )
    }

    /// The cases of a bots vector file, 0.2 to 0.5.
    pub fn cases(text: &str) -> Vec<Value> {
        let file: Value = serde_json::from_str(text).expect("json");
        assert_eq!(file["spec"], "bots");
        assert!(file["spec_version"].as_str().is_some_and(|v| {
            ["0.2.", "0.3.", "0.4.", "0.5."]
                .iter()
                .any(|m| v.starts_with(m))
        }));
        file["cases"].as_array().expect("cases").clone()
    }

    /// Runs a vector file through oss-proto; its number of cases.
    pub fn run(text: &str) -> usize {
        let cases = cases(text);
        let mut failures = Vec::new();
        for case in &cases {
            let got = op(case["op"].as_str().unwrap(), &case["input"]);
            let expect = &case["expect"];
            let ok = match (&got, expect.get("ok"), expect.get("error")) {
                (Ok(v), Some(want), None) => v == want,
                (Err(e), None, Some(want)) => e.code() == want,
                _ => false,
            };
            if !ok {
                failures.push(format!("{}: expected {expect}, got {got:?}", case["id"]));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        cases.len()
    }
}

#[test]
fn message_vectors() {
    assert_eq!(vectors::run(vectors::MESSAGES), 212);
}

#[test]
fn name_vectors() {
    assert_eq!(vectors::run(vectors::NAMES), 15);
}

#[test]
fn room_vectors() {
    assert_eq!(vectors::run(vectors::ROOM), 18);
}

#[test]
fn fill_vectors() {
    assert_eq!(vectors::run(vectors::FILL), 24);
}

#[test]
fn who_plays_vectors() {
    assert_eq!(vectors::run(vectors::WHO_PLAYS), 12);
}

/// Each `who_plays` case in a zone: its pilots fly on their teams, a staff
/// spectator sets the match sizes and adds the bots in order, and the bots
/// that play are the ones the module starts (`joining`); the rest wait.
#[test]
fn who_plays_vectors_in_a_zone() {
    let cases = vectors::cases(vectors::WHO_PLAYS);
    for case in &cases {
        let id = case["id"].as_str().expect("id");
        let input = &case["input"];
        let dir = temp_zone(true, "IdleLeave = 600");
        std::fs::write(
            dir.0.join("arenas/(default)/arena.conf"),
            "[Bots]\nMax = 16\nBurst = 50\n",
        )
        .expect("write");
        let mut h = H::new(&dir);
        let staff = h.join("staff-watcher", true);
        let mut n = 0;
        for (team, pilots) in vectors::team_map(input, "pilots") {
            for _ in 0..pilots {
                n += 1;
                let p = h.join(&format!("pilot-{n}"), false);
                h.fly(p, 0, team);
            }
        }
        for (team, size) in vectors::team_map(input, "matches") {
            h.request(
                staff,
                &BotsMessage::MatchReq {
                    team,
                    size: size as u8,
                },
            );
        }
        for b in input["bots"].as_array().expect("bots") {
            h.add_at(
                staff,
                1,
                Behaviour::Idle,
                b["team"].as_u64().expect("team") as u16,
                b["priority"].as_u64().expect("priority") as u8,
                b["name"].as_str().expect("name"),
            );
        }
        let states = h.states(staff);
        let names = |f: fn(State) -> bool| -> Vec<String> {
            states
                .iter()
                .filter(|(_, s)| f(*s))
                .map(|(n, _)| n.clone())
                .collect()
        };
        let got = serde_json::json!({
            "play": names(|s| matches!(s, State::Joining | State::Playing)),
            "wait": names(|s| matches!(s, State::Waiting | State::Leaving)),
        });
        assert_eq!(got, case["expect"]["ok"], "{id}");
        let play = got["play"].as_array().expect("play").len();
        let running = (0..h.started.len())
            .filter(|&i| h.started.get(i).1.load(Ordering::SeqCst))
            .count();
        assert_eq!(running, play, "{id}: one program per playing bot");
    }
    assert_eq!(cases.len(), 12);
}

// ---- filling teams (bots 0.5.0) ------------------------------------------------

/// A zone whose default arena fills teams (`extra` more `[Bots]` lines), a
/// staff pilot on team 1, and team 1's match size `size`.
fn fill_zone(extra: &str, size: u8) -> (TempDir, H, PlayerId) {
    fill_zone_with("", extra, size)
}

/// [`fill_zone`] with `global` more lines in the zone's `[Bots]`.
fn fill_zone_with(global: &str, extra: &str, size: u8) -> (TempDir, H, PlayerId) {
    let dir = temp_zone(true, &format!("IdleLeave = 600\nPerPlayer = 0\n{global}"));
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        format!("[Bots]\nBurst = 50\nFillTeams = yes\n{extra}\n"),
    )
    .expect("write");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.fly(staff, 0, 1);
    h.request(staff, &BotsMessage::MatchReq { team: 1, size });
    h.take(staff);
    (dir, h, staff)
}

/// The arena's fill bots in `LIST`, by name, with their states.
fn fill_bots(h: &mut H, p: PlayerId) -> Vec<(String, State)> {
    h.list(p)
        .0
        .into_iter()
        .filter(|b| b.fill == Some(true))
        .map(|b| (b.name, b.state))
        .collect()
}

#[test]
fn a_team_below_its_size_gets_fill_bots_that_join_later() {
    let (_dir, mut h, staff) = fill_zone("FillShip = 3\nFillBehaviour = chase", 3);
    // one pilot, size 3: two fill bots, joining, no program yet
    h.request(staff, &BotsMessage::ListReq);
    let Some(BotsMessage::List {
        fill_teams, bots, ..
    }) = h.take(staff).pop()
    else {
        panic!("a list")
    };
    assert!(fill_teams, "LIST says the arena fills teams");
    let fills: Vec<&BotEntry> = bots.iter().filter(|b| b.fill == Some(true)).collect();
    assert_eq!(fills.len(), 2, "{bots:?}");
    for b in &fills {
        assert_eq!(
            (b.state, b.ship, b.behaviour, b.team, b.priority),
            (State::Joining, 3, Behaviour::Chase, 1, 1)
        );
    }
    assert_eq!(h.started.len(), 0, "a fill bot joins 3 to 15 seconds later");

    // a bot a player added that plays takes a fill bot's place: the one
    // added last, still joining, goes at once; the added bot is listed first
    h.add(staff, 1, Behaviour::Idle, 1, "Bramble");
    let (list, _) = h.list(staff);
    let names: Vec<(&str, Option<bool>)> = list.iter().map(|b| (b.name.as_str(), b.fill)).collect();
    assert_eq!(names, [("Bramble", Some(false)), ("Kestrel", Some(true))]);

    h.tick(1600);
    assert_eq!(h.started.len(), 2, "Bramble, then the fill bot");
    let (l, _) = h.started.get(1);
    assert_eq!(
        (l.name.as_str(), l.ship, l.behaviour),
        ("Kestrel", 3, Behaviour::Chase)
    );
    let kestrel = h.bot_arrives(1);
    assert_eq!(
        fill_bots(&mut h, staff),
        [("Kestrel".into(), State::Playing)]
    );
    let pl = h.zone.players.get(kestrel).expect("fill bot");
    assert_eq!((pl.ship, pl.freq), (Ship(2), 1));
    assert!(bots::is_bot(&h.zone, kestrel));
}

#[test]
fn a_surplus_fill_bot_steps_aside_and_goes_never_waiting() {
    let (_dir, mut h, staff) = fill_zone("", 2);
    h.tick(1600);
    let kestrel = h.bot_arrives(0);
    assert_eq!(
        fill_bots(&mut h, staff),
        [("Kestrel".into(), State::Playing)]
    );

    // a second pilot: the fill bot spectates at once
    let second = h.join("second-pilot", true);
    h.fly(second, 0, 1);
    assert_eq!(
        fill_bots(&mut h, staff),
        [("Kestrel".into(), State::Leaving)]
    );
    assert_eq!(
        h.zone.players.get(kestrel).map(|p| p.ship),
        Some(Ship::SPEC)
    );

    // the pilot leaves before it goes: back in at once, no new program
    h.fly(second, 8, SPEC);
    assert_eq!(
        fill_bots(&mut h, staff),
        [("Kestrel".into(), State::Playing)]
    );
    assert_eq!(h.started.len(), 1);

    // the pilot comes back: it steps aside again, and 20 to 60 seconds
    // later it is removed rather than waiting
    h.fly(second, 0, 1);
    h.tick(6100);
    assert!(fill_bots(&mut h, staff).is_empty());
    assert!(
        !h.started.get(0).1.load(Ordering::SeqCst),
        "its program stopped"
    );
    assert_eq!(h.started.len(), 1, "no new fill bot: the team is full");
}

#[test]
fn players_cannot_set_or_remove_a_fill_bot_and_remove_all_leaves_them() {
    let (_dir, mut h, staff) = fill_zone("", 3);
    h.add(staff, 1, Behaviour::Idle, 1, "Bramble");
    assert_eq!(fill_bots(&mut h, staff).len(), 1);
    h.tick(1600);
    h.bot_arrives(0);
    h.bot_arrives(1);
    assert_eq!(
        fill_bots(&mut h, staff),
        [("Kestrel".into(), State::Playing)]
    );
    h.take(staff);
    h.request(
        staff,
        &BotsMessage::SetReq {
            name: "Kestrel".into(),
            team: 2,
            priority: 9,
            skill: None,
            senses: None,
        },
    );
    h.request(
        staff,
        &BotsMessage::RemoveReq {
            name: "kestrel".into(),
        },
    );
    assert_eq!(
        h.take(staff),
        vec![
            result(kind::SET_REQ, code::NO_SUCH_BOT),
            result(kind::REMOVE_REQ, code::NO_SUCH_BOT),
        ]
    );
    h.request(staff, &BotsMessage::RemoveAllReq);
    // Kestrel plays on, and a new fill bot takes Bramble's place
    assert_eq!(
        fill_bots(&mut h, staff),
        [
            ("Kestrel".into(), State::Playing),
            ("Sparrow".into(), State::Joining)
        ]
    );
    assert!(
        h.started.get(1).1.load(Ordering::SeqCst),
        "Kestrel's program runs"
    );
}

/// Adding a bot where the zone-wide limit is full of another arena's fill
/// bots takes one of those out at once.
#[test]
fn an_added_bot_takes_a_fill_bots_place_zone_wide() {
    let (_dir, mut h, staff) = fill_zone_with("MaxTotal = 2", "", 3);
    let watcher = h.join("watching-pilot", true);
    h.fly(watcher, 0, 1);
    assert_eq!(fill_bots(&mut h, watcher).len(), 1, "size 3, two pilots");
    h.fly(watcher, 0, 2);
    assert_eq!(fill_bots(&mut h, watcher).len(), 2);
    h.go(staff, 8, "elsewhere");
    h.take(staff);
    h.add(staff, 1, Behaviour::Idle, 0, "Bramble");
    assert_eq!(h.take(staff)[0], result(kind::ADD_REQ, code::DONE));
    assert_eq!(
        fill_bots(&mut h, watcher),
        [("Kestrel".into(), State::Joining)]
    );
    h.add(staff, 1, Behaviour::Idle, 0, "Thistle");
    assert_eq!(h.take(staff)[0], result(kind::ADD_REQ, code::DONE));
    assert!(fill_bots(&mut h, watcher).is_empty());
    h.add(staff, 1, Behaviour::Idle, 0, "Clover");
    assert_eq!(h.take(staff), vec![result(kind::ADD_REQ, code::FULL)]);
}

#[test]
fn a_match_size_only_caps_a_team_unless_the_arena_fills_teams() {
    let (_dir, mut h, staff) = team_zone();
    h.fly(staff, 0, 1);
    h.request(staff, &BotsMessage::MatchReq { team: 1, size: 4 });
    h.tick(1600);
    h.request(staff, &BotsMessage::ListReq);
    match h.take(staff).pop() {
        Some(BotsMessage::List {
            fill_teams, bots, ..
        }) => {
            assert!(!fill_teams);
            assert!(bots.is_empty(), "{bots:?}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(h.started.len(), 0);
}

#[test]
fn fill_bots_give_way_to_bots_players_add_and_max_leaves_them_out() {
    let (_dir, mut h, staff) = fill_zone("Max = 2", 4);
    h.tick(1600);
    h.bot_arrives(0);
    h.bot_arrives(1);
    h.request(staff, &BotsMessage::ListReq);
    match h.take(staff).pop() {
        Some(BotsMessage::List { max, bots, .. }) => {
            assert_eq!(max, 2, "fill bots are left out of max");
            assert_eq!(bots.len(), 2);
        }
        other => panic!("{other:?}"),
    }
    // the arena is full with its fill bots: an added bot is still allowed,
    // and the fill bot added last goes at once to make room
    h.add(staff, 1, Behaviour::Idle, 2, "Bramble");
    assert_eq!(h.take(staff)[0], result(kind::ADD_REQ, code::DONE));
    assert_eq!(
        fill_bots(&mut h, staff),
        [("Kestrel".into(), State::Playing)]
    );
    // the two joined 3 to 15 seconds apart, in either order
    let sparrow = (0..2)
        .find(|&i| h.started.get(i).0.name == "Sparrow")
        .expect("Sparrow started");
    assert!(
        !h.started.get(sparrow).1.load(Ordering::SeqCst),
        "Sparrow stopped"
    );
    h.add(staff, 1, Behaviour::Idle, 2, "Thistle");
    assert_eq!(h.take(staff)[0], result(kind::ADD_REQ, code::DONE));
    assert!(fill_bots(&mut h, staff).is_empty());
    // added bots alone fill the arena: code 3
    h.add(staff, 1, Behaviour::Idle, 2, "Clover");
    assert_eq!(h.take(staff), vec![result(kind::ADD_REQ, code::FULL)]);
}

/// The same, where the added bot's program fails to start: code 7, and the
/// fill bot that would have made room plays on, its program still running.
#[test]
fn a_bot_that_fails_to_start_takes_no_fill_bots_place() {
    let (_dir, mut h, staff) = fill_zone("Max = 2", 4);
    h.tick(1600);
    h.bot_arrives(0);
    h.bot_arrives(1);
    let before = fill_bots(&mut h, staff);
    assert_eq!(
        before.iter().map(|(_, s)| *s).collect::<Vec<_>>(),
        [State::Playing, State::Playing]
    );
    bots::set_launcher(&mut h.zone, Box::new(Failing));
    h.add(staff, 1, Behaviour::Idle, 2, "Bramble");
    assert_eq!(h.take(staff)[0], result(kind::ADD_REQ, code::UNAVAILABLE));
    assert_eq!(fill_bots(&mut h, staff), before, "both fill bots play on");
    assert!(
        (0..2).all(|i| h.started.get(i).1.load(Ordering::SeqCst)),
        "neither program stopped"
    );
}

#[test]
fn an_arena_with_no_pilot_has_no_fill_bots() {
    let (_dir, mut h, staff) = fill_zone("", 3);
    assert_eq!(fill_bots(&mut h, staff).len(), 2);
    h.fly(staff, 8, SPEC);
    assert!(
        fill_bots(&mut h, staff).is_empty(),
        "joining ones go at once"
    );
}

/// `FillTeams` may be set for the whole zone and reads as a switch,
/// `FillShip` is held to 1 to 8, and a behaviour that is not roam or chase
/// is roam.
#[test]
fn fill_settings_read_globally_and_out_of_range_values_are_held() {
    let dir = temp_zone(
        true,
        "IdleLeave = 600\nFillTeams = 1\nFillShip = 12\nFillBehaviour = sideways",
    );
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        "[Bots]\nBurst = 50\n",
    )
    .expect("write");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.fly(staff, 0, 1);
    h.request(staff, &BotsMessage::MatchReq { team: 1, size: 2 });
    let (list, _) = h.list(staff);
    let fills: Vec<(u8, Behaviour)> = list
        .iter()
        .filter(|b| b.fill == Some(true))
        .map(|b| (b.ship, b.behaviour))
        .collect();
    assert_eq!(fills, [(8, Behaviour::Roam)]);

    // switched off for this arena alone: the fill bot goes at once
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        "[Bots]\nBurst = 50\nFillTeams = off\n",
    )
    .expect("write");
    arenaman::reload_config(&mut h.zone);
    let arena = h.zone.players.get(staff).and_then(|p| p.arena).expect("in");
    assert!(arenaman::recycle_arena(&mut h.zone, arena), "recycled");
    h.tick(300);
    assert!(fill_bots(&mut h, staff).is_empty());
}

/// A bot added without a name when fill bots hold all sixteen names: one of
/// them gives its name up, and the added bot takes it.
#[test]
fn an_unnamed_bot_takes_a_fill_bots_name_when_none_is_free() {
    let (_dir, mut h, staff) = fill_zone("Max = 16", 8);
    h.request(staff, &BotsMessage::MatchReq { team: 2, size: 9 });
    assert_eq!(fill_bots(&mut h, staff).len(), 16, "7 and 9");
    h.take(staff);
    h.add(staff, 1, Behaviour::Idle, 3, "");
    assert_eq!(h.take(staff)[0], result(kind::ADD_REQ, code::DONE));
    let (list, _) = h.list(staff);
    let added: Vec<&BotEntry> = list.iter().filter(|b| b.fill == Some(false)).collect();
    assert_eq!(added.len(), 1);
    assert_eq!(
        added[0].name, "Dunlin",
        "the latest fill bot's, the last of the sixteen"
    );
    let mut names: Vec<&str> = list.iter().map(|b| b.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), list.len(), "each name once");
    assert_eq!(list.len(), 16, "within Max");
}

/// The same, refused for its region: the request is checked before a fill
/// bot gives its name, so the fill bot stays.
#[test]
fn an_unnamed_bot_refused_for_its_region_takes_no_fill_bots_name() {
    let (_dir, mut h, staff) = fill_zone("Max = 16", 8);
    h.request(staff, &BotsMessage::MatchReq { team: 2, size: 9 });
    let before = fill_bots(&mut h, staff);
    assert_eq!(before.len(), 16, "7 and 9");
    h.take(staff);
    h.request(
        staff,
        &BotsMessage::AddReq {
            ship: 1,
            behaviour: Behaviour::Guard,
            team: 3,
            priority: 5,
            name: String::new(),
            route: None,
            region: Some("Nowhere".into()),
            skill: None,
            senses: None,
        },
    );
    assert_eq!(
        h.take(staff),
        vec![result(kind::ADD_REQ, code::NO_SUCH_REGION)]
    );
    assert_eq!(fill_bots(&mut h, staff), before, "every fill bot stays");
}

/// The same, where the added bot's program then fails to start: the
/// request is answered code 7 and changes nothing, so the fill bot whose
/// name it would have taken is still there and still running, by the same
/// name. Giving up its name also makes the room (16 bots become 15), so no
/// other fill bot is set aside; the next test sets aside two.
#[test]
fn an_unnamed_bot_that_fails_to_start_keeps_every_fill_bot() {
    let (_dir, mut h, staff) = fill_zone("Max = 16", 8);
    h.request(staff, &BotsMessage::MatchReq { team: 2, size: 9 });
    h.take(staff);
    // every fill bot's program starts and runs
    h.tick(1600);
    let before = fill_bots(&mut h, staff);
    assert_eq!(before.len(), 16, "7 and 9");
    let started = h.started.len();
    assert_eq!(started, 16);
    bots::set_launcher(&mut h.zone, Box::new(Failing));
    h.add(staff, 1, Behaviour::Idle, 3, "");
    assert_eq!(h.take(staff)[0], result(kind::ADD_REQ, code::UNAVAILABLE));
    assert_eq!(fill_bots(&mut h, staff), before, "every fill bot stays");
    assert!(
        (0..started).all(|i| h.started.get(i).1.load(Ordering::SeqCst)),
        "none of their programs stopped"
    );
}

/// Two fill bots set aside for one request, from the middle of the list:
/// arena `reef` fills first, then the default arena, so the list holds
/// reef's fill bots before the default arena's. An unnamed request in the
/// full default arena takes its name from reef's `leaving` fill bot (one in
/// the middle of the list) and makes room by setting aside the default
/// arena's last fill bot. When the added bot's program fails to start, both
/// go back where they were: each arena lists its bots in the same order as
/// before, every program still running.
#[test]
fn a_failed_start_puts_two_fill_bots_back_in_their_places() {
    let dir = temp_zone(true, "IdleLeave = 600\nPerPlayer = 0\n");
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        "[Bots]\nBurst = 50\nFillTeams = yes\nMax = 8\n",
    )
    .expect("write");
    let mut h = H::new(&dir);
    // reef: one pilot on team 1 of 9, so eight fill bots (its Max)
    let reef_pilot = h.join("reef-pilot", true);
    h.go(reef_pilot, 8, "reef");
    h.fly(reef_pilot, 0, 1);
    h.request(reef_pilot, &BotsMessage::MatchReq { team: 1, size: 9 });
    h.take(reef_pilot);
    // the default arena: the same, so all sixteen names are held
    let staff = h.join("staff-pilot", true);
    h.fly(staff, 0, 1);
    h.request(staff, &BotsMessage::MatchReq { team: 1, size: 9 });
    h.take(staff);
    h.tick(1600);
    assert_eq!(h.started.len(), 16);
    for i in 0..16 {
        // each bot program enters the arena it was started for
        let (l, _) = h.started.get(i);
        let p = h.login(&l.name, &l.password).expect("bot logged in");
        h.go(p, l.ship - 1, &l.arena);
    }
    // a second pilot in reef: one of its fill bots steps aside, `leaving`
    let second = h.join("second-pilot", true);
    h.go(second, 8, "reef");
    h.fly(second, 0, 1);
    let order = |h: &mut H, p: PlayerId| -> Vec<(String, State)> {
        h.list(p).0.into_iter().map(|b| (b.name, b.state)).collect()
    };
    let reef = order(&mut h, reef_pilot);
    let home = order(&mut h, staff);
    assert_eq!((reef.len(), home.len()), (8, 8));
    assert_eq!(
        reef.iter().filter(|(_, s)| *s == State::Leaving).count(),
        1,
        "{reef:?}"
    );
    assert!(home.iter().all(|(_, s)| *s == State::Playing), "{home:?}");
    bots::set_launcher(&mut h.zone, Box::new(Failing));
    h.add(staff, 1, Behaviour::Idle, 3, "");
    assert_eq!(h.take(staff)[0], result(kind::ADD_REQ, code::UNAVAILABLE));
    assert_eq!(order(&mut h, reef_pilot), reef, "reef as it was");
    assert_eq!(order(&mut h, staff), home, "the default arena as it was");
    assert!(
        (0..16).all(|i| h.started.get(i).1.load(Ordering::SeqCst)),
        "no program stopped"
    );
}

/// With every name taken and no fill bot holding one, an unnamed request
/// is refused for its name (code 5) before its region is judged, as the
/// spec orders the checks. Players hold the names here, so no bot can give
/// one up.
#[test]
fn an_unnamed_bot_with_no_name_to_have_is_refused_for_its_name_first() {
    let dir = temp_zone(true, "");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    for n in bots::NAMES {
        h.join(n, false);
    }
    h.take(staff);
    h.request(
        staff,
        &BotsMessage::AddReq {
            ship: 1,
            behaviour: Behaviour::Guard,
            team: 0,
            priority: 5,
            name: String::new(),
            route: None,
            region: Some("Nowhere".into()),
            skill: None,
            senses: None,
        },
    );
    assert_eq!(h.take(staff), vec![result(kind::ADD_REQ, code::NAME_TAKEN)]);
}

/// A pending join the arena no longer wants by the time it comes due never
/// starts: a second pilot takes one of the two seats first.
#[test]
fn a_pending_join_no_longer_wanted_never_starts() {
    let (_dir, mut h, staff) = fill_zone("", 3);
    assert_eq!(fill_bots(&mut h, staff).len(), 2);
    let second = h.join("second-pilot", true);
    h.fly(second, 0, 1);
    h.tick(1600);
    assert_eq!(h.started.len(), 1, "one program, for the one still wanted");
    assert_eq!(h.started.get(0).0.name, "Kestrel");
    assert_eq!(fill_bots(&mut h, staff).len(), 1);
}

/// A fill bot whose program ends is removed like any bot, and the arena is
/// filled again: a new one joins 3 to 15 seconds later with a new program.
/// One whose program can't start at all is removed too.
#[test]
fn a_fill_bot_whose_program_ends_or_fails_is_replaced() {
    let (_dir, mut h, staff) = fill_zone("", 2);
    h.tick(1600);
    assert_eq!(h.started.len(), 1);
    h.bot_arrives(0);
    h.arena_lines(staff);
    h.started.get(0).1.store(false, Ordering::SeqCst);
    h.tick(150);
    let lines = h.arena_lines(staff);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("Kestrel") && l.contains("removed")),
        "{lines:?}"
    );
    assert_eq!(
        fill_bots(&mut h, staff),
        [("Kestrel".into(), State::Joining)]
    );
    h.tick(1600);
    assert_eq!(h.started.len(), 2, "a new program for the replacement");
    assert!(h.started.get(1).1.load(Ordering::SeqCst));

    // a program that can't start: removed when its join comes due, and
    // a new one added; none ever plays
    bots::set_launcher(&mut h.zone, Box::new(Failing));
    h.started.get(1).1.store(false, Ordering::SeqCst);
    h.tick(1600);
    assert!(
        fill_bots(&mut h, staff)
            .iter()
            .all(|(_, s)| *s == State::Joining),
        "never playing"
    );
    assert!(fill_bots(&mut h, staff).len() <= 1);
}

/// Each `fill` case that starts with no fill bot and no bots elsewhere, in a
/// zone: its pilots fly, a staff spectator sets the match sizes and adds the
/// bots, and the arena then has the fill bots the case says, per team.
#[test]
fn fill_vectors_in_a_zone() {
    let cases: Vec<serde_json::Value> = vectors::cases(vectors::FILL)
        .into_iter()
        .filter(|c| {
            c["input"]["fill_bots"]
                .as_array()
                .is_some_and(Vec::is_empty)
                && c["input"]["zone_other"] == 0
        })
        .collect();
    for case in &cases {
        let id = case["id"].as_str().expect("id");
        let input = &case["input"];
        let dir = temp_zone(
            true,
            &format!(
                "IdleLeave = 600\nPerPlayer = 0\nMaxTotal = {}",
                input["zone_limit"]
            ),
        );
        std::fs::write(
            dir.0.join("arenas/(default)/arena.conf"),
            format!(
                "[Bots]\nMax = {}\nBurst = 50\nFillTeams = {}\n",
                input["arena_limit"],
                if input["fill_teams"] == true {
                    "yes"
                } else {
                    "no"
                }
            ),
        )
        .expect("write");
        let mut h = H::new(&dir);
        let staff = h.join("staff-watcher", true);
        let mut n = 0;
        for (team, pilots) in vectors::team_map(input, "pilots") {
            for _ in 0..pilots {
                n += 1;
                let p = h.join(&format!("pilot-{n}"), false);
                h.fly(p, 0, team);
            }
        }
        for (team, size) in vectors::team_map(input, "matches") {
            h.request(
                staff,
                &BotsMessage::MatchReq {
                    team,
                    size: size as u8,
                },
            );
        }
        for b in input["bots"].as_array().expect("bots") {
            h.add_at(
                staff,
                1,
                Behaviour::Idle,
                b["team"].as_u64().expect("team") as u16,
                b["priority"].as_u64().expect("priority") as u8,
                // the vector's names may be the zone's own fill names
                &format!("Added{}", b["name"].as_str().expect("name")),
            );
        }
        let (list, _) = h.list(staff);
        let mut teams: Vec<(u16, u16)> = Vec::new();
        for b in list.iter().filter(|b| b.fill == Some(true)) {
            match teams.iter_mut().find(|t| t.0 == b.team) {
                Some(t) => t.1 += 1,
                None => teams.push((b.team, 1)),
            }
        }
        teams.sort_unstable();
        let names = |f: fn(State) -> bool| -> Vec<String> {
            list.iter()
                .filter(|b| b.fill == Some(false) && f(b.state))
                .map(|b| b.name.trim_start_matches("Added").to_owned())
                .collect()
        };
        let want = &case["expect"]["ok"];
        assert_eq!(vectors::by_team(&teams), want["fill"], "{id}");
        assert_eq!(want["add"], want["fill"], "{id}: all of them added now");
        assert_eq!(
            serde_json::json!(names(|s| matches!(s, State::Joining | State::Playing))),
            want["play"],
            "{id}"
        );
        assert_eq!(
            serde_json::json!(names(|s| matches!(s, State::Waiting | State::Leaving))),
            want["wait"],
            "{id}"
        );
    }
    assert_eq!(cases.len(), 6);
}

/// The example zone's grant: `arenaowner` has `managebots`, and an owner has
/// that group only in their own arena. They manage bots there, and nowhere
/// else; another player in their arena doesn't.
#[test]
fn an_arena_owner_manages_bots_in_their_own_arena_only() {
    let dir = temp_zone(false, "IdleLeave = 600");
    let w = |p: &str, data: &[u8]| {
        let p = dir.0.join(p);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    };
    let grant = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../zone/conf/groupdef.dir/arenaowner"),
    )
    .expect("the example zone's arenaowner group");
    w(
        "conf/groupdef.conf",
        format!("[default]\ncmd_go\n[arenaowner]\ncmd_go\n{grant}\n").as_bytes(),
    );
    // The owner signs in with a password, so the zone gives them their groups.
    w(
        "conf/passwd.conf",
        format!(
            "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[users]\nowner-pilot = {}\n",
            oss_server::modules::auth_file::hash_password("owner-pilot", "x")
        )
        .as_bytes(),
    );
    w(
        "arena-templates/default/arena.conf",
        b"[Bots]\nBurst = 50\n",
    );
    w("arenas/elsewhere/arena.conf", b"[Bots]\nBurst = 50\n");
    w("arenas/(default)/arena.conf", b"[Bots]\nBurst = 50\n");
    let mut h = H::with(&dir, &["arenaown"]);
    let bindings: std::collections::BTreeMap<String, String> =
        [("b_owner".to_owned(), "owner-pilot".to_owned())].into();
    let args: serde_json::Map<String, serde_json::Value> =
        serde_json::from_value(serde_json::json!({"name": "duel", "pitch": "a place to duel"}))
            .expect("args");
    let scopes = ["read".to_owned(), "arenas".to_owned()];
    let (res, events) = oss_server::modules::arenaown::answer(
        &mut h.zone,
        &bindings,
        &scopes,
        0,
        "r1",
        "request_arena",
        "b_owner",
        &args,
    );
    let res = serde_json::to_value(res).expect("res");
    assert!(res["error"].is_null(), "{res}");
    oss_server::modules::arenaown::publish(&mut h.zone, &events);

    let owner = h.join("owner-pilot", true);
    let guest = h.join("guest-pilot", true);
    h.go(owner, 8, "duel");
    h.go(guest, 8, "duel");
    h.take(owner);
    h.take(guest);

    // In their own arena: the owner may, a guest there may not.
    h.add(owner, 1, Behaviour::Idle, 0, "Sparrow");
    assert_eq!(h.take(owner)[0], result(kind::ADD_REQ, code::DONE));
    assert_eq!(h.started.get(0).0.arena, "duel");
    h.add(guest, 1, Behaviour::Idle, 0, "Heron");
    h.request(
        guest,
        &BotsMessage::RemoveReq {
            name: "Sparrow".into(),
        },
    );
    let got: Vec<BotsMessage> = h
        .take(guest)
        .into_iter()
        .filter(|m| matches!(m, BotsMessage::Result { .. }))
        .collect();
    assert_eq!(
        got,
        vec![
            result(kind::ADD_REQ, code::NOT_ALLOWED),
            result(kind::REMOVE_REQ, code::NOT_ALLOWED),
        ]
    );
    h.request(guest, &BotsMessage::ListReq);
    assert!(
        matches!(
            h.take(guest).pop(),
            Some(BotsMessage::List { manage: false, .. })
        ),
        "the guest sees the list, without the controls"
    );

    // Anywhere else, the owner is a player like any other.
    for arena in ["elsewhere", ""] {
        h.go(owner, 8, arena);
        h.take(owner);
        h.request(owner, &BotsMessage::ListReq);
        assert!(
            matches!(
                h.take(owner).pop(),
                Some(BotsMessage::List { manage: false, .. })
            ),
            "{arena:?}"
        );
        h.add(owner, 1, Behaviour::Idle, 0, "Heron");
        h.request(owner, &BotsMessage::RemoveAllReq);
        assert_eq!(
            h.take(owner),
            vec![
                result(kind::ADD_REQ, code::NOT_ALLOWED),
                result(kind::REMOVE_ALL_REQ, code::NOT_ALLOWED),
            ],
            "{arena:?}"
        );
    }
    assert_eq!(h.started.len(), 1);
    assert!(h.started.get(0).1.load(Ordering::SeqCst), "the bot stays");
}

/// A destroyed arena takes its bots, waiting ones too: none comes back into
/// a later arena of the same name.
#[test]
fn a_destroyed_arena_takes_its_waiting_bots() {
    let dir = temp_zone(true, "IdleLeave = 600");
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        "[Bots]\nBurst = 50\n",
    )
    .expect("write");
    let mut h = H::new(&dir);
    let staff = h.join("staff-pilot", true);
    h.go(staff, 8, "duel");
    h.fly(staff, 0, 0);
    h.request(staff, &BotsMessage::MatchReq { team: 0, size: 1 });
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    assert_eq!(state(&mut h, staff, "Sparrow"), State::Waiting);
    assert_eq!(h.started.len(), 0);

    // The pilot leaves; the empty arena goes.
    h.go(staff, 8, "");
    h.tick(500);
    assert!(
        !h.zone.arenas.iter().any(|a| a.name == "duel"),
        "the arena was destroyed"
    );
    // The bot may have started coming back as the pilot left, before the
    // arena went (3 to 15 seconds); either way it is gone with the arena.
    let running = |h: &H| {
        (0..h.started.len())
            .filter(|&i| h.started.get(i).1.load(Ordering::SeqCst))
            .count()
    };
    let before = h.started.len();
    assert_eq!(running(&h), 0, "no program runs for the gone arena");
    h.tick(2000);
    assert_eq!(h.started.len(), before, "the bot never comes back");
    assert_eq!(running(&h), 0);

    // A new arena of that name starts with no bots and no match sizes, and
    // the bot's name and room are free again.
    h.go(staff, 8, "duel");
    h.take(staff);
    assert_eq!(h.list(staff), (vec![], vec![]));
    h.add(staff, 1, Behaviour::Idle, 0, "Sparrow");
    assert_eq!(h.take(staff)[0], result(kind::ADD_REQ, code::DONE));
}

/// A log line: its target and its fields, `name=value`.
#[derive(Debug, Clone)]
struct Logged(String, Vec<String>);

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<Logged>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Logs {
    fn on_event(&self, ev: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct V(Vec<String>);
        impl tracing::field::Visit for V {
            fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                self.0.push(format!("{}={v:?}", f.name()));
            }
        }
        let mut v = V(Vec::new());
        ev.record(&mut v);
        self.0
            .lock()
            .unwrap()
            .push(Logged(ev.metadata().target().to_owned(), v.0));
    }
}

/// The module warns at load when `[Packs]` offers the Bots pack at a major
/// version other than the one that speaks bots 0.2.0, and not otherwise.
#[test]
fn offering_the_pack_at_another_major_version_is_warned_about() {
    use tracing_subscriber::prelude::*;

    for (version, warned) in [
        ("1.0.0", true),
        ("2.0.0", false),
        ("2.3.1", false),
        ("3.0.0", true),
    ] {
        let dir = temp_zone(true, "");
        let global = std::fs::read_to_string(dir.0.join("conf/global.conf")).expect("read");
        std::fs::write(
            dir.0.join("conf/global.conf"),
            global.replace(&format!("{PACK_ID} 2.0.0"), &format!("{PACK_ID} {version}")),
        )
        .expect("write");
        let logs = Logs::default();
        let sub = tracing_subscriber::registry().with(logs.clone());
        tracing::subscriber::with_default(sub, || drop(H::new(&dir)));
        let lines = logs.0.lock().unwrap().clone();
        let warning = lines.iter().any(|l| {
            l.0 == "bots"
                && l.1.contains(&format!("pack={PACK_ID}"))
                && l.1.contains(&format!("version={version}"))
        });
        assert_eq!(warning, warned, "{version}: {lines:?}");
    }
}

/// The bot ops over the zone link (zone-link 0.6.0): the owner manages bots
/// in their own arena when `OwnerWrites` has `bots`, staff with
/// `zonelink_arenas` in any arena, a guest in none; the bots are the
/// game's, started and listed at once, and an owned arena logs the change.
#[test]
fn the_bot_ops_over_the_zone_link() {
    let dir = temp_zone(false, "IdleLeave = 600");
    let w = |p: &str, data: &[u8]| {
        let p = dir.0.join(p);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    };
    w(
        "conf/global.conf",
        format!(
            "[Packs]\nOptional = {PACK_ID} 2.0.0\n[Bots]\nServer = 127.0.0.1:5000\nIdleLeave = 600\n[Arenas]\nOwnerWrites = settings, bots\n"
        )
        .as_bytes(),
    );
    w(
        "conf/groupdef.conf",
        b"[default]\ncmd_go\n[sysop]\ncmd_go\nzonelink_arenas\n",
    );
    w("conf/staff.conf", b"[(global)]\nzone op = sysop\n");
    w("arena-templates/default/arena.conf", b"[Misc]\nA = 1\n");
    let mut h = H::with(&dir, &["arenaown"]);
    let bindings: std::collections::BTreeMap<String, String> = [
        ("b_owner", "owner-pilot"),
        ("b_guest", "guest-pilot"),
        ("b_op", "zone op"),
    ]
    .map(|(b, n)| (b.to_owned(), n.to_owned()))
    .into();
    let scopes = ["read".to_owned(), "arenas".to_owned()];
    let ask = |h: &mut H, n: u32, op: &str, binding: &str, args: serde_json::Value| {
        let args: serde_json::Map<String, serde_json::Value> =
            serde_json::from_value(args).expect("args");
        let id = format!("r{n}");
        let (res, events) = if op == "request_arena" {
            oss_server::modules::arenaown::answer(
                &mut h.zone,
                &bindings,
                &scopes,
                0,
                &id,
                op,
                binding,
                &args,
            )
        } else {
            bots::link_answer(&mut h.zone, &bindings, &scopes, 0, &id, op, binding, &args)
        };
        oss_server::modules::arenaown::publish(&mut h.zone, &events);
        let events: Vec<serde_json::Value> = events
            .iter()
            .map(|e| serde_json::to_value(e).expect("event"))
            .collect();
        (serde_json::to_value(res).expect("res"), events)
    };
    let (res, _) = ask(
        &mut h,
        1,
        "request_arena",
        "b_owner",
        serde_json::json!({"name": "duel", "pitch": "a place to duel"}),
    );
    assert!(res["error"].is_null(), "{res}");
    let owner = h.join("owner-pilot", true);
    let guest = h.join("guest-pilot", true);
    h.go(owner, 8, "duel");
    h.take(owner);
    h.take(guest);

    let (res, _) = ask(
        &mut h,
        2,
        "list_bots",
        "b_owner",
        serde_json::json!({"name": "Duel"}),
    );
    assert_eq!(res["ok"]["arena"], "duel", "{res}");
    assert_eq!(res["ok"]["bots"], serde_json::json!([]));
    let add = serde_json::json!({"name": "duel", "changes": [
        {"do": "add", "bot": "Sparrow", "ship": 2, "behaviour": "patrol", "team": 1,
         "priority": 4, "route": [[10, 20], [30, 40]]},
    ]});
    let (res, _) = ask(&mut h, 3, "set_bots", "b_guest", add.clone());
    assert_eq!(res["error"]["code"], "forbidden", "{res}");
    assert_eq!(h.started.len(), 0);

    let (res, events) = ask(&mut h, 4, "set_bots", "b_owner", add);
    assert!(res["error"].is_null(), "{res}");
    let bot = &res["ok"]["bots"][0];
    assert_eq!(bot["name"], "Sparrow");
    assert_eq!(bot["state"], "joining");
    assert_eq!(bot["by"], "owner-pilot");
    assert_eq!(res["ok"]["your_bots"], 1);
    assert_eq!(h.started.len(), 1, "the bot's program starts at once");
    let (launch, alive) = h.started.get(0);
    assert_eq!(launch.arena, "duel");
    assert_eq!(launch.route, Some(vec![(10, 20), (30, 40)]));
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0]["change"],
        serde_json::json!({"what": "bots", "added": ["Sparrow"], "removed": [], "set": [], "matches": []})
    );
    h.tick(2);
    assert!(
        h.take(owner)
            .iter()
            .any(|m| matches!(m, BotsMessage::List { bots, .. } if bots.len() == 1)),
        "players in the arena holding the pack see the bot at once"
    );

    // the name is the zone's now, over the link and in the game
    let (res, _) = ask(
        &mut h,
        5,
        "set_bots",
        "b_op",
        serde_json::json!({"name": "0", "changes": [
            {"do": "add", "bot": "sparrow", "ship": 1, "behaviour": "idle", "team": 0, "priority": 5},
        ]}),
    );
    assert_eq!(res["error"]["code"], "name_taken", "{res}");
    assert_eq!(res["error"]["index"], 0);

    // staff, in an arena without a record: no log
    let (res, events) = ask(
        &mut h,
        6,
        "set_bots",
        "b_op",
        serde_json::json!({"name": "0", "changes": [
            {"do": "add", "bot": "Heron", "ship": 1, "behaviour": "idle", "team": 0, "priority": 5},
        ]}),
    );
    assert!(res["error"].is_null(), "{res}");
    assert!(events.is_empty());
    assert_eq!(res["ok"]["zone_bots"], 2);
    assert_eq!(h.started.len(), 2);

    // all or nothing: the second change fails, so the first never happens
    let (res, _) = ask(
        &mut h,
        7,
        "set_bots",
        "b_owner",
        serde_json::json!({"name": "duel", "changes": [
            {"do": "remove_all"},
            {"do": "remove", "bot": "Nobody"},
        ]}),
    );
    assert_eq!(res["error"]["code"], "no_such_bot", "{res}");
    assert_eq!(res["error"]["index"], 1);
    assert!(alive.load(Ordering::SeqCst), "nothing changed");

    let (res, events) = ask(
        &mut h,
        8,
        "set_bots",
        "b_owner",
        serde_json::json!({"name": "duel", "changes": [{"do": "remove_all"}]}),
    );
    assert_eq!(res["ok"]["bots"], serde_json::json!([]), "{res}");
    assert_eq!(
        events[0]["change"]["removed"],
        serde_json::json!(["Sparrow"])
    );
    assert!(!alive.load(Ordering::SeqCst), "its program stops");
}

// ---- bot ops follow-ups (#213) ------------------------------------------------

/// A launcher whose programs never start.
struct Failing;

impl Launcher for Failing {
    fn start(&mut self, _: &Launch) -> Result<Box<dyn BotProcess>, String> {
        Err("no such program".into())
    }
}

/// A zone with arena ownership and the bot ops: the owner's arena `duel` is
/// active and the owner is in it; `zone op` is staff.
fn link_zone() -> (TempDir, H, PlayerId) {
    let dir = temp_zone(false, "IdleLeave = 600");
    let w = |p: &str, data: &[u8]| {
        let p = dir.0.join(p);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    };
    w(
        "conf/global.conf",
        format!(
            "[Packs]\nOptional = {PACK_ID} 2.0.0\n[Bots]\nServer = 127.0.0.1:5000\nIdleLeave = 600\n[Arenas]\nOwnerWrites = settings, bots\n"
        )
        .as_bytes(),
    );
    w(
        "conf/groupdef.conf",
        b"[default]\ncmd_go\n[sysop]\ncmd_go\nzonelink_arenas\n",
    );
    w("conf/staff.conf", b"[(global)]\nzone op = sysop\n");
    w("arena-templates/default/arena.conf", b"[Misc]\nA = 1\n");
    let mut h = H::with(&dir, &["arenaown"]);
    let (res, _) = ask(
        &mut h,
        "request_arena",
        "b_owner",
        serde_json::json!({"name": "duel", "pitch": "a place to duel"}),
    );
    assert!(res["error"].is_null(), "{res}");
    let owner = h.join("owner-pilot", true);
    h.go(owner, 8, "duel");
    h.take(owner);
    (dir, h, owner)
}

/// An arena op or bot op over the zone link, its events published: the
/// `res`, as JSON.
fn ask(h: &mut H, op: &str, binding: &str, args: serde_json::Value) -> (serde_json::Value, usize) {
    let bindings: std::collections::BTreeMap<String, String> = [
        ("b_owner", "owner-pilot"),
        ("b_other", "other-pilot"),
        ("b_op", "zone op"),
    ]
    .map(|(b, n)| (b.to_owned(), n.to_owned()))
    .into();
    let scopes = ["read".to_owned(), "arenas".to_owned()];
    let args: serde_json::Map<String, serde_json::Value> =
        serde_json::from_value(args).expect("args");
    let (res, events) = if op.ends_with("_bots") {
        bots::link_answer(&mut h.zone, &bindings, &scopes, 0, "r", op, binding, &args)
    } else {
        oss_server::modules::arenaown::answer(
            &mut h.zone,
            &bindings,
            &scopes,
            0,
            "r",
            op,
            binding,
            &args,
        )
    };
    oss_server::modules::arenaown::publish(&mut h.zone, &events);
    (serde_json::to_value(res).expect("res"), events.len())
}

fn add_one(arena: &str) -> serde_json::Value {
    serde_json::json!({"name": arena, "changes": [
        {"do": "add", "bot": "Sparrow", "ship": 2, "behaviour": "idle", "team": 1, "priority": 4},
    ]})
}

/// The site sees and changes only the bots players added: fill bots are not
/// in `list_bots`, `set_bots` can't remove them, and their names are still
/// taken.
#[test]
fn the_zone_link_leaves_fill_bots_alone() {
    let (dir, mut h, owner) = link_zone();
    std::fs::write(
        dir.0.join("arenas/duel/arena.conf"),
        "[Misc]\nA = 1\n[Bots]\nFillTeams = yes\n",
    )
    .expect("write");
    arenaman::reload_config(&mut h.zone);
    h.fly(owner, 0, 1);
    let (res, _) = ask(
        &mut h,
        "set_bots",
        "b_owner",
        serde_json::json!({"name": "duel", "changes": [{"do": "match", "team": 1, "size": 2}]}),
    );
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(
        fill_bots(&mut h, owner),
        [("Kestrel".into(), State::Joining)]
    );

    let list = serde_json::json!({"name": "duel"});
    let (res, _) = ask(&mut h, "list_bots", "b_owner", list.clone());
    assert_eq!(res["ok"]["bots"], serde_json::json!([]), "{res}");

    let (res, _) = ask(
        &mut h,
        "set_bots",
        "b_owner",
        serde_json::json!({"name": "duel", "changes": [{"do": "remove_all"}]}),
    );
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(
        fill_bots(&mut h, owner),
        [("Kestrel".into(), State::Joining)]
    );

    let (res, _) = ask(
        &mut h,
        "set_bots",
        "b_owner",
        serde_json::json!({"name": "duel", "changes": [
            {"do": "add", "bot": "Kestrel", "ship": 2, "behaviour": "idle", "team": 1, "priority": 4},
        ]}),
    );
    assert!(!res["error"].is_null(), "a fill bot's name is taken: {res}");
    assert_eq!(
        fill_bots(&mut h, owner),
        [("Kestrel".into(), State::Joining)]
    );
}

/// A `set_bots` add where another arena's fill bots fill the zone: one of
/// them gives way, and that arena is filled again only once the site's bot
/// is in, so the zone stays within `MaxTotal` and no name is used twice,
/// even when the site's bot has the name the refill would take. A player
/// holds "Kestrel" while duel fills, so its fill bots are Sparrow and
/// Heron; they leave, and the site adds "Kestrel": Heron gives way, and a
/// refill made before the site's bot is in would take "Kestrel" again.
#[test]
fn a_site_bot_taking_a_fill_bots_place_keeps_the_zone_within_its_limit() {
    let (dir, mut h, owner) = link_zone();
    std::fs::write(
        dir.0.join("conf/global.conf"),
        format!(
            "[Packs]\nOptional = {PACK_ID} 2.0.0\n[Bots]\nServer = 127.0.0.1:5000\nIdleLeave = 600\nMaxTotal = 2\nFillTeams = yes\n[Arenas]\nOwnerWrites = settings, bots\n"
        ),
    )
    .expect("write");
    arenaman::reload_config(&mut h.zone);
    // a player holds the first name while duel fills
    let holder = h.join("Kestrel", false);
    // duel fills team 1 to 3 around its owner: two fill bots, the zone full
    h.fly(owner, 0, 1);
    let (res, _) = ask(
        &mut h,
        "set_bots",
        "b_owner",
        serde_json::json!({"name": "duel", "changes": [{"do": "match", "team": 1, "size": 3}]}),
    );
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(
        fill_bots(&mut h, owner),
        [
            ("Sparrow".into(), State::Joining),
            ("Heron".into(), State::Joining)
        ]
    );
    // the player leaves, so "Kestrel" is free again
    core_mod::kick(&mut h.zone, holder);
    h.tick(5);

    // another owner's arena, with a player in it so it runs
    let (res, _) = ask(
        &mut h,
        "request_arena",
        "b_other",
        serde_json::json!({"name": "rally", "pitch": "laps"}),
    );
    assert!(res["error"].is_null(), "{res}");
    let other = h.join("other-pilot", true);
    h.go(other, 8, "rally");
    // the site adds "Kestrel", the first free name, which a refill of duel
    // made before the site's bot is in would take; Heron gives way
    let (res, _) = ask(
        &mut h,
        "set_bots",
        "b_other",
        serde_json::json!({"name": "rally", "changes": [
            {"do": "add", "bot": "Kestrel", "ship": 2, "behaviour": "idle", "team": 0, "priority": 4},
        ]}),
    );
    assert!(res["error"].is_null(), "{res}");
    h.tick(20);
    let mut names: Vec<String> = h
        .list(owner)
        .0
        .into_iter()
        .chain(h.list(other).0)
        .map(|b| b.name)
        .collect();
    assert_eq!(names.len(), 2, "within MaxTotal: {names:?}");
    names.sort();
    names.dedup();
    assert_eq!(names, ["Kestrel", "Sparrow"], "each name once");
}

/// A bot whose program fails to start is answered as it is, `waiting`, not
/// as the placement had it.
#[test]
fn set_bots_answers_a_bot_whose_program_failed_to_start_as_waiting() {
    let (_dir, mut h, _owner) = link_zone();
    bots::set_launcher(&mut h.zone, Box::new(Failing));
    let (res, _) = ask(&mut h, "set_bots", "b_owner", add_one("duel"));
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(res["ok"]["bots"][0]["name"], "Sparrow", "{res}");
    assert_eq!(res["ok"]["bots"][0]["state"], "waiting", "{res}");
    let (res, _) = ask(
        &mut h,
        "list_bots",
        "b_owner",
        serde_json::json!({"name": "duel"}),
    );
    assert_eq!(res["ok"]["bots"][0]["state"], "waiting", "{res}");
}

/// The arena read ops read `arenas/` at most once a second of host time,
/// and an arena the zone makes is known at once.
#[test]
fn the_arena_list_is_read_at_most_once_a_second() {
    let (dir, mut h, _owner) = link_zone();
    let list =
        |h: &mut H, name: &str| ask(h, "list_bots", "b_op", serde_json::json!({ "name": name })).0;
    assert_eq!(list(&mut h, "later")["error"]["code"], "not_found");
    // a folder made behind the zone's back shows after the second is up
    std::fs::create_dir_all(dir.0.join("arenas/later")).expect("mkdir");
    assert_eq!(
        list(&mut h, "later")["error"]["code"],
        "not_found",
        "the last read serves"
    );
    h.tick(100);
    let res = list(&mut h, "later");
    assert!(res["error"].is_null(), "read again: {res}");
    assert_eq!(res["ok"]["arena"], "later");

    // one the zone makes itself is there at once
    assert_eq!(list(&mut h, "rally")["error"]["code"], "not_found");
    let (res, _) = ask(
        &mut h,
        "request_arena",
        "b_other",
        serde_json::json!({"name": "rally", "pitch": "laps"}),
    );
    assert!(res["error"].is_null(), "{res}");
    let res = list(&mut h, "rally");
    assert!(res["error"].is_null(), "{res}");
}

/// A suspended arena does not run: `set_bots` is `not_running` for it,
/// even while it is still live with players being sent out.
#[test]
fn set_bots_on_a_suspended_arena_is_not_running() {
    let (_dir, mut h, _owner) = link_zone();
    let (res, _) = ask(
        &mut h,
        "suspend_arena",
        "b_op",
        serde_json::json!({"name": "duel", "reason": "a rest"}),
    );
    assert!(res["error"].is_null(), "{res}");
    assert!(h.zone.arenas.iter().any(|a| a.name == "duel"), "still live");
    let (res, _) = ask(&mut h, "set_bots", "b_op", add_one("duel"));
    assert_eq!(res["error"]["code"], "not_running", "{res}");
    assert_eq!(h.started.len(), 0);
}
