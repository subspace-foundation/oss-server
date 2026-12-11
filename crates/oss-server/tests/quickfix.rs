//! `quickfix` (ASSS `core/quickfix.c`): `?quickfix` / `?getsettings` send
//! `server.set`, and C2S `0x1D` changes the arena's settings. In process,
//! and end to end with an oss-net VIE client against a real server.

use std::collections::VecDeque;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use oss_net::{Config, Connection, Event, VieClientHandshake};
use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login, SettingChange};
use oss_proto::s2c::{self, LoginResponse, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::config::MemSource;
use oss_server::modules::auth_file::hash_password;
use oss_server::modules::cfghelp::CfgHelp;
use oss_server::modules::core as core_mod;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const GROUPS: &str = "[default]\ncmd_quickfix = 1\ncmd_getsettings = 1\n\
[mod]\ncmd_quickfix = 1\ncmd_getsettings = 1\nchangesettings = 1\n";
/// Unknown names may log in, but only alpha and charlie, with passwords,
/// are authenticated, so only they get their staff group.
fn passwd(pw: &str) -> String {
    format!(
        "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[Users]\nalpha = {}\ncharlie = {}\n",
        hash_password("alpha", pw),
        hash_password("charlie", pw)
    )
}

const ARENA: &str = "[Bullet]\nBulletDamageLevel = 200\n[Warbird]\nBombSpeed = 2000\n";

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new() -> Self {
        let src = MemSource::new([
            ("conf/global.conf", String::new()),
            ("conf/passwd.conf", passwd("x")),
            ("conf/groupdef.conf", GROUPS.to_owned()),
            (
                "conf/staff.conf",
                "[(global)]\nalpha = mod\ncharlie = mod\n".to_owned(),
            ),
            ("arenas/(default)/arena.conf", ARENA.to_owned()),
        ]);
        let mut zone = ServerBuilder::with_source(src).build_zone().expect("zone");
        zone.res.insert(oss_server::prng::Prng::new(1));
        for m in ["cfghelp", "quickfix"] {
            oss_server::module::load(&mut zone, m).expect("load");
        }
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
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
        self.lo.collect(&mut self.zone);
    }

    fn take(&mut self, p: PlayerId) -> Vec<Vec<u8>> {
        self.lo.take(p).into_iter().map(|(d, _)| d).collect()
    }

    fn player(&mut self, name: &str, kind: ClientKind) -> PlayerId {
        let p = core_mod::new_connection(&mut self.zone, kind, None).expect("slot");
        let continuum = kind == ClientKind::Continuum;
        let login = Login {
            kind: if continuum {
                c2s::kind::CONT_LOGIN
            } else {
                c2s::kind::LOGIN
            },
            flags: 0,
            name: FixedStr::new(name.as_bytes()),
            password: FixedStr::new(b"x"),
            machine_id: 1,
            connect_type: 4,
            timezone_bias: 0,
            unknown1: 0,
            client_version: if continuum { 40 } else { 134 },
            field444: 444,
            bound_ip: 0,
            permission_id: 1,
            server_ip: 0,
            bound_port: 0,
            redirect_id: 0,
            using_proxy: 0,
            unused: 0,
            cont_id: continuum.then_some([0u8; 64]),
        };
        let mut buf = Vec::new();
        login.encode(&mut buf);
        self.send(p, &buf);
        self.tick(10);
        buf.clear();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(10);
        p
    }

    fn chat(&mut self, p: PlayerId, kind: u8, to: i16, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(s2c::ChatBody {
            kind,
            sound: 0,
            pid: to,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(1);
    }

    /// Sends a 0x1D with these `section:key:value` strings.
    fn change(&mut self, p: PlayerId, entries: &[&str]) {
        let mut buf = Vec::new();
        SettingChange {
            entries: entries.iter().map(|e| e.as_bytes().to_vec()).collect(),
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(1);
    }

    fn arena_get(&self, p: PlayerId, sec: &str, key: &str) -> Option<String> {
        let a = self.zone.players.get(p)?.arena?;
        self.zone
            .arenas
            .get(a)?
            .cfg
            .get(sec, key)
            .map(str::to_owned)
    }
}

fn chats(pkts: &[Vec<u8>]) -> Vec<String> {
    pkts.iter()
        .filter(|d| d[0] == s2c::kind::CHAT)
        .map(|d| String::from_utf8_lossy(&S2CChat::decode(d).expect("chat").0.text).into_owned())
        .collect()
}

/// The `server.set` lines in an S2C 0x10 among some packets, if any.
fn server_set(pkts: &[Vec<u8>]) -> Option<Vec<String>> {
    let d = pkts.iter().find(|d| d[0] == s2c::kind::INCOMING_FILE)?;
    let f = s2c::IncomingFile::decode(d).expect("0x10");
    assert_eq!(f.name.as_bytes(), b"server.set");
    let text: String = f.data.iter().map(|&b| char::from(b)).collect();
    assert!(text.ends_with("\r\n"));
    Some(
        text.trim_end_matches("\r\n")
            .split("\r\n")
            .map(str::to_owned)
            .collect(),
    )
}

fn ask(h: &mut H, p: PlayerId, text: &str) -> Vec<Vec<u8>> {
    h.take(p);
    h.chat(p, oss_proto::common::chat_type::PUBLIC, 0, text);
    h.take(p)
}

#[test]
fn server_set_lists_the_arena_settings() {
    let mut h = H::new();
    let a = h.player("alpha", ClientKind::Vie);
    let got = ask(&mut h, a, "?quickfix");
    assert_eq!(chats(&got), vec!["Sending settings...".to_owned()]);
    let lines = server_set(&got).expect("server.set");
    // every arena key cfghelp knows, ASSS's All section once per ship
    let help = h.zone.iface::<dyn CfgHelp>().expect("cfghelp");
    let want: usize = help
        .sections()
        .iter()
        .map(|s| {
            s.keys.iter().filter(|k| k.loc == "Arena").count() * if s.name == "All" { 8 } else { 1 }
        })
        .sum();
    assert_eq!(lines.len(), want);
    let has = |l: &str| lines.iter().any(|x| x == l);
    // sec:key:value:min:max:help, with the arena's value or <unset>
    assert!(has(
        "Bullet:BulletDamageLevel:200:::Maximum amount of damage that a L1 bullet will cause"
    ));
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("Warbird:BombSpeed:2000:"))
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("Shark:BombSpeed:<unset>:"))
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("Legalship:ArenaMask:<unset>:0:255:The ship mask"))
    );
    // global settings aren't listed
    assert!(!lines.iter().any(|l| l.starts_with("Billing:")));

    // limiting text matches a section or key name, ignoring case
    let got = ask(&mut h, a, "?getsettings bombspeed");
    let lines = server_set(&got).expect("server.set");
    assert_eq!(lines.len(), 8, "{lines:?}");
    assert!(lines.iter().all(|l| l.contains(":BombSpeed:")));
    let got = ask(&mut h, a, "?quickfix legalship");
    assert!(
        server_set(&got)
            .expect("server.set")
            .iter()
            .all(|l| l.starts_with("Legalship:"))
    );
    let got = ask(&mut h, a, "?quickfix zzzz");
    assert_eq!(
        chats(&got),
        vec!["No settings matched your query.".to_owned()]
    );
    assert!(server_set(&got).is_none());

    // a Continuum client gets it too
    let c = h.player("charlie", ClientKind::Continuum);
    assert_eq!(
        h.zone.players.get(c).map(|p| p.kind),
        Some(ClientKind::Continuum)
    );
    let got = ask(&mut h, c, "?quickfix BulletDamageLevel");
    assert_eq!(server_set(&got).expect("server.set").len(), 1);
}

#[test]
fn setting_changes_apply() {
    let mut h = H::new();
    let a = h.player("alpha", ClientKind::Vie);
    h.take(a);
    h.change(
        a,
        &[
            "Bullet:BulletDamageLevel:500",
            "__pragma:perm:0",
            "Warbird:BombSpeed:1500",
            "__pragma:flush:1",
        ],
    );
    assert_eq!(
        h.arena_get(a, "Bullet", "BulletDamageLevel").as_deref(),
        Some("500")
    );
    assert_eq!(
        h.arena_get(a, "Warbird", "BombSpeed").as_deref(),
        Some("1500")
    );
    // the arena gets the new client settings
    assert!(h.take(a).iter().any(|d| d[0] == s2c::kind::SETTINGS));
    // and server.set shows the new values
    let lines = server_set(&ask(&mut h, a, "?quickfix BulletDamageLevel")).expect("file");
    assert_eq!(
        lines,
        vec![
            "Bullet:BulletDamageLevel:500:::Maximum amount of damage that a L1 bullet will cause"
                .to_owned()
        ]
    );

    // a badly formatted entry stops the packet there
    h.change(
        a,
        &[
            "Bullet:BulletAliveTime:600",
            "no colons",
            "Bullet:ExactDamage:1",
        ],
    );
    assert_eq!(
        h.arena_get(a, "Bullet", "BulletAliveTime").as_deref(),
        Some("600")
    );
    assert_eq!(h.arena_get(a, "Bullet", "ExactDamage"), None);
}

#[test]
fn both_need_changesettings() {
    let mut h = H::new();
    let b = h.player("bravo", ClientKind::Vie);
    let no = "You are not authorized to view or change settings in this arena.";
    let got = ask(&mut h, b, "?quickfix");
    assert_eq!(chats(&got), vec![no.to_owned()]);
    assert!(server_set(&got).is_none());
    h.take(b);
    h.change(b, &["Bullet:BulletDamageLevel:999"]);
    assert_eq!(chats(&h.take(b)), vec![no.to_owned()]);
    assert_eq!(
        h.arena_get(b, "Bullet", "BulletDamageLevel").as_deref(),
        Some("200")
    );
}

// ---- end to end: a real server on UDP and an oss-net VIE client ---------

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempZone(PathBuf);

impl Drop for TempZone {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_zone() -> TempZone {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let root =
        std::env::temp_dir().join(format!("oss-quickfix-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&root).expect("a directory of this name already exists");
    let w = |rel: &str, data: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    };
    w("conf/global.conf", "");
    w("conf/passwd.conf", &passwd("pw"));
    w("conf/groupdef.conf", GROUPS);
    w("conf/staff.conf", "[(global)]\nalpha = mod\n");
    w("arenas/(default)/arena.conf", ARENA);
    TempZone(root)
}

struct Client {
    sock: UdpSocket,
    server: SocketAddr,
    conn: Connection,
    start: Instant,
    inbox: VecDeque<Vec<u8>>,
    connected: bool,
}

impl Client {
    fn new(server: SocketAddr, seed: u32) -> Self {
        let sock = UdpSocket::bind("127.0.0.1:0").expect("bind");
        sock.set_read_timeout(Some(Duration::from_millis(5)))
            .expect("timeout");
        let conn = Connection::client(Config::client(), Box::new(VieClientHandshake::new(seed)), 0);
        Self {
            sock,
            server,
            conn,
            start: Instant::now(),
            inbox: VecDeque::new(),
            connected: false,
        }
    }

    fn pump(&mut self) {
        let now = self.start.elapsed().as_millis() as u64;
        self.conn.tick(now);
        while let Some(d) = self.conn.poll_transmit() {
            let _ = self.sock.send_to(&d, self.server);
        }
        let mut buf = [0u8; 2048];
        while let Ok((n, _)) = self.sock.recv_from(&mut buf) {
            let now = self.start.elapsed().as_millis() as u64;
            self.conn.handle_datagram(now, &buf[..n]);
        }
        while let Some(e) = self.conn.poll_event() {
            match e {
                Event::Connected => self.connected = true,
                Event::Packet(p) => self.inbox.push_back(p),
                Event::Disconnected(r) => panic!("disconnected: {r:?}"),
                _ => {}
            }
        }
        while let Some(d) = self.conn.poll_transmit() {
            let _ = self.sock.send_to(&d, self.server);
        }
    }

    fn send(&mut self, p: &[u8]) {
        self.conn.send(p, true);
        self.pump();
    }

    fn wait_for(&mut self, kind: u8) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = Vec::new();
        loop {
            while let Some(p) = self.inbox.pop_front() {
                if p.first() == Some(&kind) {
                    return p;
                }
                seen.push(p[0]);
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for packet {kind:#04x}; got {seen:?}"
            );
            self.pump();
        }
    }

    fn connect_and_enter(&mut self, name: &str) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.connected {
            assert!(Instant::now() < deadline, "handshake timed out");
            self.pump();
        }
        assert_eq!(self.conn.cipher_name(), Some("vie"));
        let mut buf = Vec::new();
        Login {
            kind: c2s::kind::LOGIN,
            flags: 0,
            name: FixedStr::new(name.as_bytes()),
            password: FixedStr::new(b"pw"),
            machine_id: 7,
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
        self.send(&buf);
        let lr = LoginResponse::decode(&self.wait_for(s2c::kind::LOGIN_RESPONSE)).expect("0x0A");
        assert_eq!(lr.code, 0);
        buf.clear();
        GoArena {
            ship: 8,
            allow_audio: 0,
            obscenity_filter: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            arena: FixedStr::new(b""),
            optional_graphics: None,
        }
        .encode(&mut buf);
        self.send(&buf);
        let settings = self.wait_for(s2c::kind::SETTINGS);
        self.wait_for(s2c::kind::ENTERING_ARENA);
        settings
    }

    fn say(&mut self, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(s2c::ChatBody {
            kind: oss_proto::common::chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(&buf);
    }

    fn server_set(&mut self) -> String {
        let d = self.wait_for(s2c::kind::INCOMING_FILE);
        let f = s2c::IncomingFile::decode(&d).expect("0x10");
        assert_eq!(f.name.as_bytes(), b"server.set");
        f.data.iter().map(|&b| char::from(b)).collect()
    }
}

/// A VIE client logged in over UDP asks for server.set, gets it, sends a
/// 0x1D change, and the change is applied: the client gets the new settings,
/// server.set shows it, and it is saved in the arena's config file.
#[test]
fn a_client_gets_server_set_and_its_changes_apply() {
    let zone = make_zone();
    let mut modules: Vec<&str> = oss_server::modules::DEFAULT_MODULES.to_vec();
    modules.extend(["cfghelp", "quickfix"]);
    let server = ServerBuilder::new(&zone.0)
        .bind("127.0.0.1:0".parse().expect("addr"))
        .modules(modules)
        .start()
        .expect("server starts");
    let mut alpha = Client::new(server.game_addr(), 1);
    let first = alpha.connect_and_enter("alpha");
    let first = oss_proto::ClientSettings::decode(&first).expect("settings");
    assert_eq!(first.bullet_damage_level(), 200_000);

    alpha.say("?quickfix BulletDamageLevel");
    assert_eq!(
        alpha.server_set(),
        "Bullet:BulletDamageLevel:200:::Maximum amount of damage that a L1 bullet will cause\r\n"
    );

    let mut buf = Vec::new();
    SettingChange {
        entries: vec![b"Bullet:BulletDamageLevel:500".to_vec()],
    }
    .encode(&mut buf);
    alpha.send(&buf);
    let new =
        oss_proto::ClientSettings::decode(&alpha.wait_for(s2c::kind::SETTINGS)).expect("settings");
    assert_eq!(new.bullet_damage_level(), 500_000);

    alpha.say("?quickfix BulletDamageLevel");
    assert!(
        alpha
            .server_set()
            .starts_with("Bullet:BulletDamageLevel:500:")
    );

    let conf = std::fs::read_to_string(zone.0.join("arenas/(default)/arena.conf")).expect("conf");
    assert!(conf.contains("; set by alpha with ?quickfix at "), "{conf}");
    assert!(conf.contains("Bullet:BulletDamageLevel = 500"), "{conf}");
}
