//! The `billing_ssc` client: against a scripted biller (exact packets, from
//! PRIVATE's ASSS-compiled vectors where they apply) and end to end against
//! `oss-biller` over UDP with two zones.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oss_proto::Packet;
use oss_proto::billing::{BillerLogin, BillerToServer, PlayerScore, ServerToBiller, login_result};
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::s2c::{self, ChatBody, LoginResponse, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::config::MemSource;
use oss_server::modules::billing_ssc::{BillerConnector, BillerLink, LinkEvent, LinkState};
use oss_server::modules::core as core_mod;
use oss_server::modules::stats::{Stats, stat};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::registry::{Owner, Scope};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const VECTORS: &str = include_str!("fixtures/asss-vectors/billing-ssc.txt");

fn vector(name: &str) -> Vec<u8> {
    let line = VECTORS
        .lines()
        .find(|l| l.split_whitespace().nth(1) == Some(name))
        .expect("vector");
    let mut f = line.split_whitespace();
    let len: usize = f.nth(2).and_then(|n| n.parse().ok()).expect("len");
    let hex = f.next().expect("hex");
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex"))
        .collect();
    assert_eq!(bytes.len(), len);
    bytes
}

#[derive(Default)]
struct Script {
    to_zone: VecDeque<LinkEvent>,
    from_zone: Vec<Vec<u8>>,
    connects: usize,
    closed: bool,
}

struct FakeLink(Arc<Mutex<Script>>);

impl BillerLink for FakeLink {
    fn poll(&mut self, events: &mut Vec<LinkEvent>) {
        if let Ok(mut s) = self.0.lock() {
            events.extend(s.to_zone.drain(..));
        }
    }
    fn send(&mut self, packet: &[u8], _reliable: bool) {
        if let Ok(mut s) = self.0.lock() {
            s.from_zone.push(packet.to_vec());
        }
    }
    fn close(&mut self) {
        if let Ok(mut s) = self.0.lock() {
            s.closed = true;
        }
    }
}

struct FakeConnector(Arc<Mutex<Script>>);

impl BillerConnector for FakeConnector {
    fn connect(&self, _addr: SocketAddr) -> Option<Box<dyn BillerLink>> {
        if let Ok(mut s) = self.0.lock() {
            s.connects += 1;
            s.closed = false;
        }
        Some(Box::new(FakeLink(self.0.clone())))
    }
}

const GLOBAL: &str = "[Chat]\nMessageReliable = 1\n[Listen]\nPort = 5000\n\
[Billing]\nIP = 127.0.0.1\nPort = 1850\nServerID = 5000\nGroupID = 1\nScoreID = 5000\n\
ServerName = OSS Test Zone\nPassword = billpw\nRetryInterval = 5\n\
LocalChats = zonechat\nLocalChatPrefix = zz\n";

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

/// Builds a zone with `billing_ssc` from `global`.
fn try_zone(global: &str) -> Result<Zone, oss_server::runtime::ServerError> {
    try_zone_with(global, &[])
}

fn try_zone_with(global: &str, extra: &[&str]) -> Result<Zone, oss_server::runtime::ServerError> {
    let src = MemSource::new([
        ("conf/global.conf", global.to_owned()),
        (
            "conf/groupdef.conf",
            "[default]\ncmd_go = 1\ncmd_usage = 1\ncmd_userid = 1\ncmd_userdbadm = 1\ncmd_find = 1\n"
                .to_owned(),
        ),
        (
            "arenas/(default)/arena.conf",
            "[Modules]\nAttachModules = \n".to_owned(),
        ),
    ]);
    let mut modules: Vec<String> = oss_server::modules::DEFAULT_MODULES
        .iter()
        .filter(|s| **s != "auth_file")
        .map(|s| (*s).to_owned())
        .collect();
    modules.push("billing_ssc".into());
    modules.extend(extra.iter().map(|m| (*m).to_owned()));
    ServerBuilder::with_source(src)
        .modules(modules)
        .build_zone()
}

impl H {
    fn new(global: &str) -> Self {
        let zone = try_zone(global).expect("zone");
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

    fn start_login(&mut self, name: &str, pw: &str, new_user: bool) -> PlayerId {
        let p = core_mod::new_connection(&mut self.zone, ClientKind::Vie, None).expect("slot");
        let mut buf = Vec::new();
        Login {
            kind: c2s::kind::LOGIN,
            flags: u8::from(new_user),
            name: FixedStr::new(name.as_bytes()),
            password: FixedStr::new(pw.as_bytes()),
            machine_id: 0xDEAD_BEEF,
            connect_type: 4,
            timezone_bias: -60,
            unknown1: 0,
            client_version: 134,
            field444: 444,
            bound_ip: 0,
            permission_id: 99,
            server_ip: 0,
            bound_port: 0,
            redirect_id: 0,
            using_proxy: 0,
            unused: 0,
            cont_id: None,
        }
        .encode(&mut buf);
        self.send(p, &buf);
        p
    }

    fn login_code(&mut self, p: PlayerId) -> Option<u8> {
        self.take(p)
            .iter()
            .find(|d| d[0] == s2c::kind::LOGIN_RESPONSE)
            .map(|d| LoginResponse::decode(d).expect("login response").code)
    }

    fn enter(&mut self, p: PlayerId) {
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            allow_audio: 1,
            obscenity_filter: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            arena: FixedStr::new(b""),
            optional_graphics: None,
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(10);
        self.take(p);
    }

    fn chat(&mut self, p: PlayerId, kind: u8, target: i16, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind,
            sound: 0,
            pid: target,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
    }
}

fn chats(pkts: &[Vec<u8>]) -> Vec<(u8, String)> {
    pkts.iter()
        .filter(|d| d[0] == s2c::kind::CHAT)
        .map(|d| S2CChat::decode(d).expect("chat").0)
        .map(|c| (c.kind, String::from_utf8_lossy(&c.text).into_owned()))
        .collect()
}

fn scripted() -> (H, Arc<Mutex<Script>>) {
    let mut h = H::new(GLOBAL);
    let script = Arc::new(Mutex::new(Script::default()));
    h.zone.reg.provide::<dyn BillerConnector>(
        Owner(9999),
        Scope::Global,
        Arc::new(FakeConnector(script.clone())),
    );
    (h, script)
}

fn push(s: &Arc<Mutex<Script>>, ev: LinkEvent) {
    s.lock().expect("lock").to_zone.push_back(ev);
}

fn sent(s: &Arc<Mutex<Script>>) -> Vec<Vec<u8>> {
    std::mem::take(&mut s.lock().expect("lock").from_zone)
}

/// The connection id of the one login the zone has sent the biller since
/// [`sent`] was last called.
fn login_cid(s: &Arc<Mutex<Script>>) -> u32 {
    let logins: Vec<u32> = sent(s)
        .iter()
        .filter_map(|d| match ServerToBiller::decode(d) {
            Ok(ServerToBiller::UserLogin(l)) => Some(l.connection_id),
            _ => None,
        })
        .collect();
    assert_eq!(logins.len(), 1, "exactly one login sent");
    logins[0]
}

#[test]
fn scripted_biller() {
    let (mut h, s) = scripted();
    h.tick(10);
    assert_eq!(s.lock().expect("lock").connects, 1);
    push(&s, LinkEvent::Connected);
    h.tick(1);
    // S2B_ServerConnect, byte for byte as ASSS builds it
    assert_eq!(sent(&s), vec![vector("connect")]);

    // logins wait for the biller while it hasn't answered
    assert_eq!(
        oss_server::modules::billing_ssc::link_state(&h.zone),
        LinkState::WaitLogin
    );
    let early = h.start_login("early", "x", false);
    h.tick(10);
    assert!(h.login_code(early).is_some());
    assert!(
        h.zone
            .players
            .get(early)
            .is_some_and(|p| p.name == "^early")
    );

    // any packet from the biller completes its login
    push(&s, LinkEvent::Packet(vec![0x33, b'i', b'd']));
    h.tick(1);
    assert_eq!(sent(&s), vec![vector("capabilities")]);
    assert_eq!(
        oss_server::modules::billing_ssc::link_state(&h.zone),
        LinkState::LoggedIn
    );

    // player login goes to the biller
    let p = h.start_login("player", "pw", false);
    h.tick(1);
    assert_eq!(h.login_code(p), None);
    let out = sent(&s);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].len(), 86, "VIE login stops before ClientExtraData");
    let ServerToBiller::UserLogin(l) = ServerToBiller::decode(&out[0]).expect("decode") else {
        panic!("not a login");
    };
    assert_eq!(l.name.as_bytes(), b"player");
    assert_eq!(l.password.as_bytes(), b"pw");
    // a connection id of its own, not the player id
    let cid = l.connection_id;
    assert_eq!(
        (l.machine_id, l.timezone, l.timezone_high),
        (0xDEAD_BEEF, -60, 0xFFFF)
    );
    assert_eq!(l.client_version, 134);

    // the biller's answer (ASSS vector, with our connection id)
    let mut ok = vector("login_ok");
    ok[2..6].copy_from_slice(&cid.to_le_bytes());
    push(&s, LinkEvent::Packet(ok));
    h.tick(10);
    assert_eq!(h.login_code(p), Some(0));
    {
        let pl = h.zone.players.get(p).expect("player");
        assert_eq!((pl.name.as_str(), pl.squad.as_str()), ("Player", "Squad"));
        assert!(pl.authenticated);
    }
    assert_eq!(
        oss_server::modules::billing_ssc::user_id(&h.zone, p),
        Some(4242)
    );
    h.enter(p);
    h.chat(p, chat_type::PUBLIC, 0, "?usage");
    let texts: Vec<String> = chats(&h.take(p)).into_iter().map(|c| c.1).collect();
    assert!(
        texts
            .iter()
            .any(|t| t == "first played: 08-04-2003 15:55:51")
    );
    assert!(texts.iter().any(|t| t.starts_with("  total:     1:00:")));

    // channel chat, remote privates and unknown commands go to the biller
    sent(&s);
    h.chat(p, chat_type::CHANNEL, 0, "hello");
    h.chat(p, chat_type::CHANNEL, 0, "2;yo");
    h.chat(p, chat_type::REMOTE_PRIVATE, 0, ":someone:hi there");
    h.chat(p, chat_type::PUBLIC, 0, "?squadlist");
    h.chat(p, chat_type::PUBLIC, 0, "?chat=zonechat,other");
    let got: Vec<ServerToBiller> = sent(&s)
        .iter()
        .map(|d| ServerToBiller::decode(d).expect("decode"))
        .collect();
    let chan = |c: &[u8], t: &[u8]| ServerToBiller::UserChannelChat {
        connection_id: cid,
        channel: FixedStr::new(c),
        text: t.to_vec(),
    };
    let cmd = |t: &[u8]| ServerToBiller::UserCommand {
        connection_id: cid,
        text: t.to_vec(),
    };
    assert_eq!(
        got,
        vec![
            chan(b"1", b"hello"),
            chan(b"2", b"yo"),
            ServerToBiller::UserRemotePrivate {
                connection_id: u32::MAX,
                group_id: 1,
                kind: 2,
                sound: 0,
                text: b":someone:(Player)>hi there".to_vec(),
            },
            cmd(b"?squadlist"),
            cmd(b"?chat=$l$zz|zonechat,other"),
        ]
    );

    // messages from the biller
    h.take(p);
    let b2s = |pkt: BillerToServer| LinkEvent::Packet(pkt.to_bytes());
    push(
        &s,
        b2s(BillerToServer::ZoneMessage {
            source_server: 1,
            kind: 2,
            sound: 0,
            text: b":player:(bob)>hey".to_vec(),
        }),
    );
    push(
        &s,
        b2s(BillerToServer::ChannelMessage {
            connection_id: cid,
            channel: 3,
            text: b"bob> hi".to_vec(),
        }),
    );
    push(
        &s,
        b2s(BillerToServer::ArenaMessage {
            connection_id: cid,
            text: b"$l$zz|zonechat: Player".to_vec(),
        }),
    );
    push(
        &s,
        b2s(BillerToServer::UserPacket {
            connection_id: cid,
            data: vec![s2c::kind::LOGIN_TEXT, b'x', 0],
        }),
    );
    h.tick(1);
    let out = h.take(p);
    assert_eq!(
        chats(&out),
        vec![
            (chat_type::REMOTE_PRIVATE, "(bob)>hey".to_owned()),
            (chat_type::CHANNEL, "3:bob> hi".to_owned()),
            (chat_type::ARENA, "(local) zonechat: Player".to_owned()),
        ]
    );
    assert!(out.iter().any(|d| d == &[s2c::kind::LOGIN_TEXT, b'x', 0]));

    // a bad password, then the biller kicks the player out
    let q = h.start_login("other", "bad", false);
    h.tick(1);
    let qcid = login_cid(&s);
    assert_ne!(qcid, cid);
    let mut bad = vector("login_invalidpw");
    bad[2..6].copy_from_slice(&qcid.to_le_bytes());
    push(&s, LinkEvent::Packet(bad));
    h.tick(10);
    assert_eq!(
        h.login_code(q),
        Some(oss_server::modules::core::auth_code::BAD_PASSWORD)
    );

    let mut kick = vector("kickout");
    kick[1..5].copy_from_slice(&cid.to_le_bytes());
    push(&s, LinkEvent::Packet(kick));
    h.tick(50);
    let logoff: Vec<Vec<u8>> = sent(&s).into_iter().filter(|d| d[0] == 0x05).collect();
    assert_eq!(logoff.len(), 1);
    assert_eq!(logoff[0].len(), 15, "score unchanged: logoff without Score");
    assert_eq!(&logoff[0][1..5], &cid.to_le_bytes());

    // losing the biller: retry after Billing:RetryInterval
    push(&s, LinkEvent::Disconnected);
    h.tick(1);
    assert_eq!(
        oss_server::modules::billing_ssc::link_state(&h.zone),
        LinkState::Retry
    );
    h.tick(520);
    assert_eq!(s.lock().expect("lock").connects, 2);
}

#[test]
fn logoff_packets_match_asss() {
    // the zone's encoder against the ASSS layouts
    let full = ServerToBiller::UserLogoff {
        connection_id: 7,
        reason: 0,
        latency: 12,
        ping: 34,
        loss_s2c: 1,
        loss_c2s: 2,
        score: Some(oss_proto::billing::PlayerScore {
            kills: 10,
            deaths: 3,
            flags: 2,
            points: 1234,
            flag_points: 56,
        }),
    };
    assert_eq!(full.to_bytes(), vector("logoff_full"));
    let ServerToBiller::UserLogoff { score, .. } = &full else {
        unreachable!()
    };
    let mut short = full.clone();
    if let ServerToBiller::UserLogoff { score: s, .. } = &mut short {
        *s = None;
    }
    assert!(score.is_some());
    assert_eq!(short.to_bytes(), vector("logoff_noscore"));
    assert_eq!(
        ServerToBiller::decode(&vector("logoff_noscore")).expect("decode"),
        short
    );
    assert_eq!(ServerToBiller::Ping.to_bytes(), vector("ping"));
}

// ---- end to end ---------------------------------------------------------------

fn wait(zones: &mut [&mut H], mut done: impl FnMut(&mut [&mut H]) -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        for h in zones.iter_mut() {
            h.tick(1);
        }
        if done(zones) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let states: Vec<_> = zones
        .iter()
        .map(|h| oss_server::modules::billing_ssc::link_state(&h.zone))
        .collect();
    panic!("timed out; link states {states:?}");
}

fn e2e_zone(biller: SocketAddr, server_id: u32) -> H {
    e2e_zone_pw(biller, server_id, "secret")
}

fn e2e_zone_pw(biller: SocketAddr, server_id: u32, pw: &str) -> H {
    let g = format!(
        "[Chat]\nMessageReliable = 1\n[Billing]\nIP = {}\nPort = {}\nServerID = {server_id}\n\
         ScoreID = 1\nServerName = zone{server_id}\nPassword = {pw}\n",
        biller.ip(),
        biller.port()
    );
    H::new(&g)
}

fn find_text(pkts: &[Vec<u8>], want: &str) -> bool {
    chats(pkts).iter().any(|(_, t)| t == want)
}

#[test]
fn two_zones_through_oss_biller() {
    use oss_biller::{Biller, BillerConfig, BillerHandle, Registration, Store};
    let biller = BillerHandle::spawn(
        ([127, 0, 0, 1], 0).into(),
        Biller::new(
            Store::in_memory().expect("db"),
            BillerConfig {
                password: Some("secret".into()),
                registration: Registration::Ask,
                ..BillerConfig::default()
            },
        ),
    )
    .expect("biller");
    let mut a = e2e_zone(biller.addr(), 1);
    let mut b = e2e_zone(biller.addr(), 2);
    let up = |hs: &mut [&mut H]| {
        hs.iter()
            .all(|h| oss_server::modules::billing_ssc::link_state(&h.zone) == LinkState::LoggedIn)
    };
    wait(&mut [&mut a, &mut b], up);

    // an unknown name is asked to register; then it is created
    let p = a.start_login("alice", "apw", false);
    let mut code = None;
    wait(&mut [&mut a], |hs| {
        code = hs[0].login_code(p);
        code.is_some()
    });
    assert_eq!(code, Some(oss_server::modules::core::auth_code::NEW_NAME));
    let alice = a.start_login("alice", "apw", true);
    let bob = b.start_login("bob", "bpw", true);
    let (mut ca, mut cb) = (None, None);
    wait(&mut [&mut a, &mut b], |hs| {
        ca = ca.or_else(|| hs[0].login_code(alice));
        cb = cb.or_else(|| hs[1].login_code(bob));
        ca.is_some() && cb.is_some()
    });
    assert_eq!((ca, cb), (Some(0), Some(0)));
    a.enter(alice);
    b.enter(bob);

    // chat channels across zones
    a.chat(alice, chat_type::PUBLIC, 0, "?chat=lobby");
    b.chat(bob, chat_type::PUBLIC, 0, "?chat=other,lobby");
    let mut got = Vec::new();
    wait(&mut [&mut a, &mut b], |hs| {
        got.extend(hs[1].take(bob));
        find_text(&got, "lobby: alice,bob")
    });
    a.chat(alice, chat_type::CHANNEL, 0, "hello all");
    got.clear();
    wait(&mut [&mut a, &mut b], |hs| {
        got.extend(hs[1].take(bob));
        find_text(&got, "2:alice> hello all")
    });

    // remote private message, and one to nobody
    a.take(alice);
    b.chat(bob, chat_type::REMOTE_PRIVATE, 0, ":alice:psst");
    b.chat(bob, chat_type::REMOTE_PRIVATE, 0, ":nobody:psst");
    let (mut ga, mut gb) = (Vec::new(), Vec::new());
    wait(&mut [&mut a, &mut b], |hs| {
        ga.extend(hs[0].take(alice));
        gb.extend(hs[1].take(bob));
        find_text(&ga, "(bob)>psst") && find_text(&gb, "nobody is not online.")
    });

    // squads
    a.chat(alice, chat_type::PUBLIC, 0, "?squadcreate=Hawks:sqpw");
    b.chat(bob, chat_type::PUBLIC, 0, "?squadjoin=hawks:wrong");
    let (mut ga, mut gb) = (Vec::new(), Vec::new());
    wait(&mut [&mut a, &mut b], |hs| {
        ga.extend(hs[0].take(alice));
        gb.extend(hs[1].take(bob));
        find_text(&ga, "Squad Hawks created. It shows from your next login.")
            && find_text(&gb, "Wrong squad password.")
    });
    b.chat(bob, chat_type::PUBLIC, 0, "?squadjoin=hawks:sqpw");
    b.chat(bob, chat_type::PUBLIC, 0, "?squadlist");
    b.chat(bob, chat_type::PUBLIC, 0, "?find alice");
    let mut gb = Vec::new();
    wait(&mut [&mut a, &mut b], |hs| {
        gb.extend(hs[1].take(bob));
        find_text(&gb, "Hawks: alice(online), bob(online)") && find_text(&gb, "alice is in zone1")
    });

    // logging in again elsewhere drops the first session; the squad shows now
    let alice2 = b.start_login("Alice", "apw", false);
    let mut c2 = None;
    wait(&mut [&mut a, &mut b], |hs| {
        c2 = c2.or_else(|| hs[1].login_code(alice2));
        c2.is_some() && hs[0].zone.players.get(alice).is_none()
    });
    assert_eq!(c2, Some(0));
    let pl = b.zone.players.get(alice2).expect("alice");
    assert_eq!((pl.name.as_str(), pl.squad.as_str()), ("alice", "Hawks"));

    // wrong password
    let bad = a.start_login("bob", "nope", false);
    let mut c3 = None;
    wait(&mut [&mut a, &mut b], |hs| {
        c3 = hs[0].login_code(bad);
        c3.is_some()
    });
    assert_eq!(c3, Some(oss_server::modules::core::auth_code::BAD_PASSWORD));

    // a zone with the wrong biller password is dropped
    let mut c = e2e_zone_pw(biller.addr(), 3, "wrong");
    wait(&mut [&mut c], |hs| {
        oss_server::modules::billing_ssc::link_state(&hs[0].zone) == LinkState::Retry
    });
    biller.stop();
}

/// A 23-character account name: SubSpace 1.34's name box takes 23, and so
/// does the biller's login reply.
const LONG: &str = "Abcdefghijklmnopqrs1234";

/// The biller is sent the name exactly as the client typed it: not cleaned
/// and not cut to 19, both of which ASSS does. A cleaned or cut name is a
/// different account, so either would keep someone out of their own. What a
/// name may hold is the biller's to decide.
#[test]
fn the_biller_is_sent_the_name_as_typed() {
    let (mut h, s) = scripted();
    h.tick(10);
    push(&s, LinkEvent::Connected);
    h.tick(1);
    push(&s, LinkEvent::Packet(vec![0x33, b'i', b'd']));
    h.tick(1);
    sent(&s);
    for (typed, want) in [
        ("  Ab:c\u{1}  d\u{e9}e ", "  Ab:c\u{1}  d\u{e9}e "),
        (LONG, LONG),
        ("Abcdefghijklmnopqrs12345678", "Abcdefghijklmnopqrs12345678"),
    ] {
        h.start_login(typed, "pw", false);
        h.tick(1);
        let names: Vec<Vec<u8>> = sent(&s)
            .iter()
            .filter_map(|d| match ServerToBiller::decode(d) {
                Ok(ServerToBiller::UserLogin(l)) => Some(l.name.as_bytes().to_vec()),
                _ => None,
            })
            .collect();
        assert_eq!(names, vec![want.as_bytes().to_vec()], "typed {typed:?}");
    }
}

/// The scripted biller's answer to the login with connection id `cid`:
/// accepted, as the account `name`.
fn login_reply(cid: u32, name: &[u8]) -> Vec<u8> {
    BillerToServer::UserLogin(BillerLogin {
        result: login_result::OK,
        connection_id: cid,
        name: FixedStr::new(name),
        user_id: 77,
        score: Some(PlayerScore::default()),
        ..BillerLogin::default()
    })
    .to_bytes()
}

/// A scripted biller with its link up, and `name` logged in through it.
fn scripted_with(name: &str) -> (H, Arc<Mutex<Script>>, PlayerId) {
    let (mut h, s) = scripted();
    h.tick(10);
    push(&s, LinkEvent::Connected);
    h.tick(1);
    push(&s, LinkEvent::Packet(vec![0x33, b'i', b'd']));
    h.tick(1);
    sent(&s);
    let p = login_as(&mut h, &s, name);
    (h, s, p)
}

/// Logs `name` in through the scripted biller, which accepts it as is.
fn login_as(h: &mut H, s: &Arc<Mutex<Script>>, name: &str) -> PlayerId {
    let p = h.start_login(name, "pw", false);
    h.tick(1);
    push(
        s,
        LinkEvent::Packet(login_reply(login_cid(s), name.as_bytes())),
    );
    h.tick(10);
    p
}

/// The biller's name for the account becomes the player's name with spaces
/// as a login name has them: a biller answering `Nova ` (or ` Nova`, or
/// `No  va`) does not bring back a look-alike of `Nova`. A biller answer
/// with no name left keeps the name the player logged in with.
#[test]
fn the_billers_name_is_trimmed_like_a_login_name() {
    for (answer, want, display) in [
        (&b"Nova "[..], "Nova", "Nova"),
        (b"Nova   ", "Nova", "Nova"),
        (b" Nova", "Nova", "Nova"),
        (b"No  va", "No va", "No va"),
        (b"   ", "Nova", "Nova"),
        (
            b"123456789012345678 012345",
            "123456789012345678 0123",
            "123456789012345678",
        ),
        (
            b"1234567890123456789012 45",
            "1234567890123456789012",
            "1234567890123456789",
        ),
        (b"Nova\xa0", "Nova", "Nova"),
        (b"No\x01va", "Nova", "Nova"),
        (b"No:va", "Nova", "Nova"),
        (b":\xa0\x01", "Nova", "Nova"),
    ] {
        let (mut h, s) = scripted();
        h.tick(10);
        push(&s, LinkEvent::Connected);
        h.tick(1);
        push(&s, LinkEvent::Packet(vec![0x33, b'i', b'd']));
        h.tick(1);
        sent(&s);
        let p = h.start_login("Nova", "pw", false);
        h.tick(1);
        push(&s, LinkEvent::Packet(login_reply(login_cid(&s), answer)));
        h.tick(10);
        assert_eq!(h.login_code(p), Some(0), "answer {answer:?}");
        let pl = h.zone.players.get(p).expect("player");
        assert_eq!(pl.name, want, "answer {answer:?}");
        let shown = oss_server::modules::arenaman::player_data(pl).name;
        assert_eq!(shown.as_bytes(), display.as_bytes(), "answer {answer:?}");
    }
}

/// The zone's own duplicate-login check finds the earlier copy of a
/// 23-character player and puts it out. Our biller drops an account's older
/// session itself, which would hide the zone's check, so this runs against
/// a scripted biller that does not. The arena is still shown 19 characters
/// of the name.
#[test]
fn a_second_login_with_a_23_character_name_replaces_the_first() {
    let (mut h, s, first) = scripted_with(LONG);
    assert_eq!(h.login_code(first), Some(0));
    {
        let pl = h.zone.players.get(first).expect("first");
        assert_eq!(pl.name, LONG);
        let shown = oss_server::modules::arenaman::player_data(pl).name;
        assert_eq!(shown.as_bytes(), &LONG.as_bytes()[..19]);
    }
    let second = login_as(&mut h, &s, LONG);
    for _ in 0..500 {
        if h.zone.players.get(first).is_none() {
            break;
        }
        h.tick(1);
    }
    assert!(
        h.zone.players.get(first).is_none(),
        "the first copy is put out"
    );
    assert_eq!(h.login_code(second), Some(0));
    assert_eq!(
        h.zone.players.get(second).map(|p| p.name.as_str()),
        Some(LONG)
    );
}

/// A remote private message to a 23-character player in the same zone is
/// delivered by the zone, not handed to the biller: the typed target is cut
/// no shorter than the name the zone keeps.
#[test]
fn a_23_character_name_is_found_in_the_same_zone() {
    let (mut h, s, long) = scripted_with(LONG);
    let other = login_as(&mut h, &s, "Other");
    h.enter(long);
    h.enter(other);
    sent(&s);
    h.chat(
        other,
        chat_type::REMOTE_PRIVATE,
        0,
        &format!(":{LONG}:psst"),
    );
    h.tick(5);
    assert!(find_text(&h.take(long), "(Other)>psst"));
    let to_biller = sent(&s)
        .iter()
        .filter(|d| {
            matches!(
                ServerToBiller::decode(d),
                Ok(ServerToBiller::UserRemotePrivate { .. })
            )
        })
        .count();
    assert_eq!(to_biller, 0, "delivered here, not by way of the biller");
}

/// The zone and the biller are two zones and a biller apart here, so every
/// step of a remote private message to and from a 23-character player is
/// exercised: the biller routes on the whole name, so the zone has to know
/// the player by the whole name too, in both directions.
#[test]
fn a_23_character_name_sends_and_receives_remote_private_messages() {
    use oss_biller::{Biller, BillerConfig, BillerHandle, Registration, Store};
    let biller = BillerHandle::spawn(
        ([127, 0, 0, 1], 0).into(),
        Biller::new(
            Store::in_memory().expect("db"),
            BillerConfig {
                password: Some("secret".into()),
                registration: Registration::Ask,
                ..BillerConfig::default()
            },
        ),
    )
    .expect("biller");
    let mut a = e2e_zone(biller.addr(), 1);
    let mut b = e2e_zone(biller.addr(), 2);
    let up = |hs: &mut [&mut H]| {
        hs.iter()
            .all(|h| oss_server::modules::billing_ssc::link_state(&h.zone) == LinkState::LoggedIn)
    };
    wait(&mut [&mut a, &mut b], up);

    let long = a.start_login(LONG, "lpw", true);
    let bob = b.start_login("bob", "bpw", true);
    let (mut cl, mut cb) = (None, None);
    wait(&mut [&mut a, &mut b], |hs| {
        cl = cl.or_else(|| hs[0].login_code(long));
        cb = cb.or_else(|| hs[1].login_code(bob));
        cl.is_some() && cb.is_some()
    });
    assert_eq!((cl, cb), (Some(0), Some(0)));
    a.enter(long);
    b.enter(bob);
    {
        let pl = a.zone.players.get(long).expect("long");
        assert_eq!(pl.name, LONG, "the zone knows the player by the whole name");
        assert_eq!(
            pl.send_name,
            &LONG[..19],
            "the arena is shown 19 characters"
        );
    }

    // into the long-named player's zone, addressed by the whole name
    b.chat(bob, chat_type::REMOTE_PRIVATE, 0, &format!(":{LONG}:psst"));
    let mut ga = Vec::new();
    wait(&mut [&mut a, &mut b], |hs| {
        ga.extend(hs[0].take(long));
        find_text(&ga, "(bob)>psst")
    });

    // out of it, and the reply goes back to the name the receiver was shown
    a.chat(long, chat_type::REMOTE_PRIVATE, 0, ":bob:hello");
    let mut gb = Vec::new();
    let mut sender = None;
    wait(&mut [&mut a, &mut b], |hs| {
        gb.extend(hs[1].take(bob));
        sender = chats(&gb).iter().find_map(|(_, t)| {
            t.strip_prefix('(')
                .and_then(|r| r.strip_suffix(")>hello"))
                .map(str::to_owned)
        });
        sender.is_some()
    });
    let sender = sender.expect("sender");
    assert_eq!(
        sender, LONG,
        "the sender's name in (sender)> is the whole name"
    );
    b.chat(
        bob,
        chat_type::REMOTE_PRIVATE,
        0,
        &format!(":{sender}:back"),
    );
    let mut ga = Vec::new();
    wait(&mut [&mut a, &mut b], |hs| {
        ga.extend(hs[0].take(long));
        find_text(&ga, "(bob)>back")
    });

    // and the biller can find them to say a name is not online
    a.chat(long, chat_type::REMOTE_PRIVATE, 0, ":nobody:psst");
    let mut ga = Vec::new();
    wait(&mut [&mut a, &mut b], |hs| {
        ga.extend(hs[0].take(long));
        find_text(&ga, "nobody is not online.")
    });
    biller.stop();
}

/// oss-biller refuses a new account whose name has a colon or a control
/// character, and nothing else past the first character: `%` and `,` are
/// allowed, because the original clients show no rule against them. An
/// account that already has a refused name still logs in, through a zone
/// too, because the zone sends the biller the name as typed; the zone then
/// shows the biller's answer cleaned like a login name (#355).
#[test]
fn the_biller_refuses_a_new_name_with_a_colon_or_a_control_character() {
    use oss_biller::{Biller, BillerConfig, BillerHandle, Registration, Store};
    use oss_server::modules::core::auth_code;
    let store = Store::in_memory().expect("db");
    store.create_user("Ab:cd", "xpw", 0).expect("colon");
    store.create_user("Ef\u{1}gh", "ypw", 0).expect("control");
    let biller = BillerHandle::spawn(
        ([127, 0, 0, 1], 0).into(),
        Biller::new(
            store,
            BillerConfig {
                password: Some("secret".into()),
                registration: Registration::Ask,
                ..BillerConfig::default()
            },
        ),
    )
    .expect("biller");
    let mut a = e2e_zone(biller.addr(), 1);
    wait(&mut [&mut a], |hs| {
        oss_server::modules::billing_ssc::link_state(&hs[0].zone) == LinkState::LoggedIn
    });
    let mut code_for = |name: &str, pw: &str, new_user: bool| {
        let p = a.start_login(name, pw, new_user);
        let mut code = None;
        wait(&mut [&mut a], |hs| {
            code = hs[0].login_code(p);
            code.is_some()
        });
        (code, a.zone.players.get(p).map(|x| x.name.clone()))
    };
    for name in ["New%Name", "New,Name"] {
        assert_eq!(
            code_for(name, "pw", true),
            (Some(0), Some(name.to_owned())),
            "{name:?} is created"
        );
    }
    for name in ["New:Name", "New\u{1}Name"] {
        assert_eq!(
            code_for(name, "pw", true).0,
            Some(auth_code::BAD_NAME),
            "{name:?} is refused"
        );
    }
    // Since #355 the zone cleans the biller's name answer exactly like a
    // typed login name, so the account still logs in but plays under the
    // cleaned name: a name a typed login can't hold never reaches the zone.
    for (name, pw, shown) in [("Ab:cd", "xpw", "Abcd"), ("Ef\u{1}gh", "ypw", "Efgh")] {
        assert_eq!(
            code_for(name, pw, false),
            (Some(0), Some(shown.to_owned())),
            "the existing account {name:?} logs in, shown as {shown:?}"
        );
    }
    biller.stop();
}

/// What a logoff actually carries, and when.
///
/// `billing_ssc` sends the player's score at logoff only when it differs
/// from the one it last recorded -- and leaving a **public** arena records
/// it, so an ordinary public-arena logoff sends the short 15-byte packet and
/// the biller learns nothing. ASSS 1.4.4 `core/billing_ssc.c` does the same:
/// `update_score()` compares against `p->pkt.{killpoints,flagpoints,wins,
/// losses,flagscarried}` and `PA_LEAVEARENA` has just set `saved_score` from
/// the same stats. These two tests pin both sides of that, because the
/// difference is invisible from anywhere else.
fn logged_in_player(h: &mut H, s: &Arc<Mutex<Script>>, name: &str) -> PlayerId {
    h.tick(10);
    push(s, LinkEvent::Connected);
    h.tick(1);
    push(s, LinkEvent::Packet(vec![0x33, b'i', b'd']));
    h.tick(1);
    let p = h.start_login(name, "pw", false);
    h.tick(1);
    let mut ok = vector("login_ok");
    ok[2..6].copy_from_slice(&login_cid(s).to_le_bytes());
    push(s, LinkEvent::Packet(ok));
    h.tick(10);
    assert_eq!(h.login_code(p), Some(0));
    p
}

fn logoff_of(h: &mut H, s: &Arc<Mutex<Script>>, p: PlayerId) -> ServerToBiller {
    sent(s);
    core_mod::kick(&mut h.zone, p);
    h.tick(50);
    let mut found: Vec<ServerToBiller> = sent(s)
        .iter()
        .filter(|d| d[0] == 0x05)
        .map(|d| ServerToBiller::decode(d).expect("logoff"))
        .collect();
    assert_eq!(found.len(), 1, "exactly one logoff");
    found.remove(0)
}

#[test]
fn a_public_arena_score_does_not_reach_the_biller() {
    let (mut h, s) = scripted();
    let p = logged_in_player(&mut h, &s, "player");
    h.enter(p); // no arena name: a public arena
    let stats = h.zone.iface::<dyn Stats>().expect("stats");
    stats.set(&mut h.zone, p, stat::KILLS, 1);
    stats.set(&mut h.zone, p, stat::KILL_POINTS, 11);
    assert_eq!(
        h.zone
            .players
            .get(p)
            .map(|x| (x.score.wins, x.score.kill_points)),
        Some((1, 11)),
        "the zone knows the score"
    );
    let ServerToBiller::UserLogoff { score, .. } = logoff_of(&mut h, &s, p) else {
        panic!("not a logoff");
    };
    assert_eq!(
        score, None,
        "a kill in a public arena is not sent: LeaveArena recorded it first"
    );
}

#[test]
fn a_flag_pickup_is_what_lets_a_public_score_through() {
    // The two sides of the comparison read `flags` from different places:
    // the recorded one from `stat::FLAG_PICKUPS`, the current one from the
    // player's `flags_carried`. Any flag picked up and no longer held makes
    // them differ, and then the whole score goes after all.
    let (mut h, s) = scripted();
    let p = logged_in_player(&mut h, &s, "player");
    h.enter(p);
    let stats = h.zone.iface::<dyn Stats>().expect("stats");
    stats.set(&mut h.zone, p, stat::KILLS, 1);
    stats.set(&mut h.zone, p, stat::KILL_POINTS, 11);
    stats.set(&mut h.zone, p, stat::FLAG_PICKUPS, 1);
    let ServerToBiller::UserLogoff { score, .. } = logoff_of(&mut h, &s, p) else {
        panic!("not a logoff");
    };
    let score = score.expect("the score is sent once the flag counts disagree");
    assert_eq!((score.kills, score.points), (1, 11));
    assert_eq!(score.flags, 0, "flags carried, not flags picked up");
}

/// What the biller sends about a player who has left must not reach the next
/// player given the same player id. ASSS used the player id as the biller's
/// connection id, so a kick or message still on its way for the first player
/// landed on the second. Each login now goes to the biller with a connection
/// id of its own, which stops meaning anyone when the player leaves (Subspace
/// Server .NET `BillingUdp.cs` does the same).
#[test]
fn the_biller_cannot_reach_the_next_player_given_a_leavers_id() {
    let (mut h, s) = scripted();
    let first = logged_in_player(&mut h, &s, "first");
    let first_cid = connection_id_of_logoff(&mut h, &s, first);
    h.tick(200);
    assert!(h.zone.players.get(first).is_none(), "slot freed");

    // the next player is given the same player id, and a new connection id
    let second = h.start_login("second", "pw", false);
    assert_eq!(second, first, "the player id is reused");
    h.tick(1);
    let second_cid = login_cid(&s);
    assert_ne!(second_cid, first_cid);
    let mut ok = vector("login_ok");
    ok[2..6].copy_from_slice(&second_cid.to_le_bytes());
    push(&s, LinkEvent::Packet(ok));
    h.tick(10);
    assert_eq!(h.login_code(second), Some(0));
    h.enter(second);

    // the biller, late, still acting on the first player: none of it lands
    let mut kick = vector("kickout");
    kick[1..5].copy_from_slice(&first_cid.to_le_bytes());
    push(&s, LinkEvent::Packet(kick));
    push(
        &s,
        LinkEvent::Packet(
            BillerToServer::ArenaMessage {
                connection_id: first_cid,
                text: b"meant for first".to_vec(),
            }
            .to_bytes(),
        ),
    );
    push(
        &s,
        LinkEvent::Packet(
            BillerToServer::UserPacket {
                connection_id: first_cid,
                data: vec![s2c::kind::LOGIN_TEXT, b'x', 0],
            }
            .to_bytes(),
        ),
    );
    h.tick(200);
    assert!(
        h.zone.players.get(second).is_some(),
        "the second player was kicked by the biller's kick of the first"
    );
    let out = h.take(second);
    assert!(chats(&out).is_empty(), "{:?}", chats(&out));
    assert!(!out.iter().any(|d| d[0] == s2c::kind::LOGIN_TEXT));

    // what the biller sends for the second player's own id still arrives
    push(
        &s,
        LinkEvent::Packet(
            BillerToServer::ArenaMessage {
                connection_id: second_cid,
                text: b"meant for second".to_vec(),
            }
            .to_bytes(),
        ),
    );
    h.tick(1);
    assert_eq!(
        chats(&h.take(second)),
        vec![(chat_type::ARENA, "meant for second".to_owned())]
    );
}

/// Kicks `p` and returns the connection id its logoff named.
fn connection_id_of_logoff(h: &mut H, s: &Arc<Mutex<Script>>, p: PlayerId) -> u32 {
    match logoff_of(h, s, p) {
        ServerToBiller::UserLogoff { connection_id, .. } => connection_id,
        other => panic!("not a logoff: {other:?}"),
    }
}

/// A `Billing:Password` the connect packet can't carry whole stops the zone
/// at start-up, saying why, rather than being cut and failing every login.
/// The field is 32 bytes, NUL-terminated, so 31 is the most that fits.
#[test]
fn a_billing_password_the_zone_cannot_send_whole_stops_it_at_start_up() {
    let global = |pw: &str| {
        format!(
            "[Billing]\nIP = 127.0.0.1\nPort = 1850\nServerID = 1\nServerName = z\n\
             Password = {pw}\n"
        )
    };
    let limit = oss_server::modules::billing_ssc::PASSWORD_MAX;
    assert_eq!(limit, 31);
    assert!(try_zone(&global(&"p".repeat(limit))).is_ok());
    // Counted in bytes as written: UTF-8 `é` is two, so 15 fit and 16 don't.
    assert!(try_zone(&global(&"\u{e9}".repeat(15))).is_ok());
    for (what, pw) in [
        ("32 bytes", "p".repeat(limit + 1)),
        ("32 bytes of UTF-8", "\u{e9}".repeat(16)),
    ] {
        let err = match try_zone(&global(&pw)) {
            Ok(_) => panic!("{what}: the zone started"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("Billing:Password"), "{what}: {err}");
        assert!(
            !err.contains(&pw),
            "{what}: the message echoes the password"
        );
    }
    let err = try_zone(&global(&"p".repeat(48)))
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(
        err.contains("48 bytes") && err.contains("at most 31"),
        "{err}"
    );
}

/// The longest password both sides accept is one they agree on: a zone with
/// a 31-byte `Billing:Password` logs in to `oss-biller` given the same 31,
/// and a password that is not ASCII is counted and compared the same way by
/// both.
#[test]
fn a_31_byte_billing_password_logs_in_to_oss_biller() {
    use oss_biller::{Biller, BillerConfig, BillerHandle, Store, ZONE_PASSWORD_MAX, zone_password};
    assert_eq!(
        ZONE_PASSWORD_MAX,
        oss_server::modules::billing_ssc::PASSWORD_MAX
    );
    // Both given the same text, as an operator writes it in global.conf and
    // in the biller's password file: 31 ASCII bytes, and 30 bytes of UTF-8.
    for pw in ["k".repeat(31), "\u{e9}".repeat(15)] {
        let biller = BillerHandle::spawn(
            ([127, 0, 0, 1], 0).into(),
            Biller::new(
                Store::in_memory().expect("db"),
                BillerConfig {
                    password: Some(zone_password(pw.as_bytes()).expect("fits")),
                    ..BillerConfig::default()
                },
            ),
        )
        .expect("biller");
        let mut z = e2e_zone_pw(biller.addr(), 1, &pw);
        wait(&mut [&mut z], |hs| {
            oss_server::modules::billing_ssc::link_state(&hs[0].zone) == LinkState::LoggedIn
        });
        biller.stop();
    }
}

// ---- an embedded biller: its own account store and per-zone passwords --------

/// An account store that is not `oss_biller::Store`: names made elsewhere
/// (as a website makes them), each with one password, nothing made at login.
#[derive(Default)]
struct SiteStore {
    users: Mutex<Vec<(oss_biller::db::User, String)>>,
}

impl SiteStore {
    fn with(names: &[(&str, &str)]) -> Self {
        let users = names
            .iter()
            .enumerate()
            .map(|(i, (n, pw))| {
                (
                    oss_biller::db::User {
                        id: 100 + i as u32,
                        name: (*n).to_owned(),
                        created: 0,
                        seconds: 0,
                        banner: Vec::new(),
                        squad: String::new(),
                        chats: String::new(),
                        banned: false,
                    },
                    (*pw).to_owned(),
                )
            })
            .collect();
        Self {
            users: Mutex::new(users),
        }
    }
}

/// The site store's own error: a store that is not SQLite need not fake SQLite's.
#[derive(Debug)]
struct Refused;

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the site keeps this elsewhere")
    }
}

fn refused<T>() -> Result<T, Refused> {
    Err(Refused)
}

impl oss_biller::UserStore for SiteStore {
    type Error = Refused;

    fn user(&self, name: &str) -> Result<Option<oss_biller::db::User>, Refused> {
        let u = self.users.lock().expect("lock");
        Ok(u.iter()
            .find(|(x, _)| x.name.eq_ignore_ascii_case(name))
            .map(|(x, _)| x.clone()))
    }
    fn user_by_id(&self, id: u32) -> Result<Option<oss_biller::db::User>, Refused> {
        let u = self.users.lock().expect("lock");
        Ok(u.iter().find(|(x, _)| x.id == id).map(|(x, _)| x.clone()))
    }
    fn create_user(&self, _: &str, _: &str, _: i64) -> Result<oss_biller::db::User, Refused> {
        refused()
    }
    fn check_password(&self, id: u32, password: &str) -> Result<bool, Refused> {
        let u = self.users.lock().expect("lock");
        Ok(u.iter().any(|(x, pw)| x.id == id && pw == password))
    }
    fn set_password(&self, _: u32, _: &str) -> Result<(), Refused> {
        refused()
    }
    fn add_seconds(&self, id: u32, secs: u32) -> Result<(), Refused> {
        let mut u = self.users.lock().expect("lock");
        if let Some((x, _)) = u.iter_mut().find(|(x, _)| x.id == id) {
            x.seconds += secs;
        }
        Ok(())
    }
    fn set_banner(&self, _: u32, _: &[u8]) -> Result<(), Refused> {
        Ok(())
    }
    fn set_chats(&self, _: u32, _: &str) -> Result<(), Refused> {
        Ok(())
    }
    fn set_demographics(&self, _: u32, _: &[u8]) -> Result<(), Refused> {
        Ok(())
    }
    fn score(&self, _: u32, _: u32) -> Result<Option<oss_biller::db::Score>, Refused> {
        Ok(None)
    }
    fn set_score(&self, _: u32, _: u32, _: &oss_biller::db::Score) -> Result<(), Refused> {
        Ok(())
    }
    fn squad(&self, _: &str) -> Result<Option<oss_biller::db::Squad>, Refused> {
        Ok(None)
    }
    fn create_squad(&self, _: &str, _: &str, _: u32, _: i64) -> Result<(), Refused> {
        refused()
    }
    fn check_squad_password(&self, _: &str, _: &str) -> Result<bool, Refused> {
        Ok(false)
    }
    fn set_squad_password(&self, _: &str, _: &str) -> Result<(), Refused> {
        refused()
    }
    fn set_squad_owner(&self, _: &str, _: u32) -> Result<(), Refused> {
        refused()
    }
    fn set_squad(&self, _: u32, _: &str) -> Result<(), Refused> {
        Ok(())
    }
    fn squad_members(&self, _: &str) -> Result<Vec<String>, Refused> {
        Ok(Vec::new())
    }
    fn dissolve_squad(&self, _: &str) -> Result<(), Refused> {
        refused()
    }
}

/// Zone passwords from a table that can change while the biller runs.
struct ZoneTable(Mutex<Vec<(String, String)>>);

impl oss_biller::ZonePasswords for ZoneTable {
    fn zone_for(&self, password: &str) -> Option<String> {
        self.0
            .lock()
            .expect("lock")
            .iter()
            .find(|(pw, _)| pw == password)
            .map(|(_, z)| z.clone())
    }
}

fn login_code(h: &mut H, name: &str, pw: &str) -> u8 {
    let p = h.start_login(name, pw, false);
    let mut code = None;
    wait(&mut [h], |hs| {
        code = hs[0].login_code(p);
        code.is_some()
    });
    code.expect("code")
}

/// Runs a zone for a while and says whether it ever logged in to the biller.
fn logs_in_within(h: &mut H, ms: u64) -> bool {
    let until = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < until {
        h.tick(1);
        if oss_server::modules::billing_ssc::link_state(&h.zone) == LinkState::LoggedIn {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    false
}

#[test]
fn an_embedded_biller_logs_players_in_from_its_own_store() {
    use oss_biller::{Biller, BillerConfig, BillerHandle, Registration};
    let biller = BillerHandle::spawn(
        ([127, 0, 0, 1], 0).into(),
        Biller::new(
            SiteStore::with(&[("Nova", "nova-pass-1")]),
            BillerConfig {
                password: Some("secret".into()),
                registration: Registration::Closed,
                ..BillerConfig::default()
            },
        ),
    )
    .expect("biller");
    let mut z = e2e_zone(biller.addr(), 1);
    wait(&mut [&mut z], |hs| {
        oss_server::modules::billing_ssc::link_state(&hs[0].zone) == LinkState::LoggedIn
    });
    assert_eq!(
        login_code(&mut z, "nova", "nova-pass-1"),
        0,
        "any case of the name"
    );
    assert_ne!(login_code(&mut z, "Nova", "wrong-pass"), 0);
    assert_ne!(
        login_code(&mut z, "Stranger", "whatever1"),
        0,
        "names are made elsewhere"
    );
    biller.stop();
}

#[test]
fn per_zone_passwords_let_each_zone_in_or_out_on_its_own() {
    use oss_biller::{Biller, BillerConfig, BillerHandle, Store, ZoneCheck};
    let table = Arc::new(ZoneTable(Mutex::new(vec![
        ("pw-zone-a".into(), "zone-a".into()),
        ("pw-zone-b".into(), "zone-b".into()),
    ])));
    let biller = BillerHandle::spawn(
        ([127, 0, 0, 1], 0).into(),
        Biller::new(
            Store::in_memory().expect("db"),
            BillerConfig {
                // ignored while per-zone passwords are on
                password: Some("pw-zone-c".into()),
                zones: Some(ZoneCheck(table.clone())),
                ..BillerConfig::default()
            },
        ),
    )
    .expect("biller");
    let mut a = e2e_zone_pw(biller.addr(), 1, "pw-zone-a");
    let mut b = e2e_zone_pw(biller.addr(), 2, "pw-zone-b");
    wait(&mut [&mut a, &mut b], |hs| {
        hs.iter()
            .all(|h| oss_server::modules::billing_ssc::link_state(&h.zone) == LinkState::LoggedIn)
    });
    let mut c = e2e_zone_pw(biller.addr(), 3, "pw-zone-c");
    assert!(!logs_in_within(&mut c, 1500), "an unknown zone password");
    // revoke zone b: a new connection with its password is refused
    table.0.lock().expect("lock").retain(|(_, z)| z != "zone-b");
    let mut b2 = e2e_zone_pw(biller.addr(), 4, "pw-zone-b");
    assert!(!logs_in_within(&mut b2, 1500), "a revoked zone");
    biller.stop();
}

// ---- token logins through a biller (zone-link 0.38.0) ------------------------

use oss_server::modules::billing_ssc::{CacheResult, PasswordCache, TRUSTED_LOGIN_MARKER};
use oss_server::modules::core::auth_code;
use oss_server::modules::zonelink::chat_token::{self, Begin};

const LINK_SECRET: [u8; 32] = [7; 32];

/// `global` with chat tokens on and, if `trusted`, `[Billing] TrustedLogins`.
fn token_global(global: &str, trusted: bool) -> String {
    let g = if trusted {
        global.replacen("[Billing]\n", "[Billing]\nTrustedLogins = 1\n", 1)
    } else {
        global.to_owned()
    };
    format!("{g}[ZoneLink]\nSite = ws://127.0.0.1:9/link\nChatTokens = 1\n")
}

impl H {
    /// A zone on `global` with zonelink loaded and linked to a site whose
    /// bindings `b_nova`, `b_banned` and `b_comet` are those names, its token
    /// state started long enough ago for a token good for 30 seconds.
    fn linked(global: &str) -> Self {
        let zone = try_zone_with(global, &["zonelink"]).expect("zone");
        let l = zone
            .res
            .get::<oss_server::modules::zonelink::ZoneLink>()
            .expect("zonelink");
        l.shared.lock().expect("shared").stored =
            Some(oss_server::modules::zonelink::store::Stored {
                site: "ws://127.0.0.1:9/link".into(),
                zone_id: "z_test".into(),
                secret: LINK_SECRET.iter().map(|b| format!("{b:02x}")).collect(),
                bindings: ["Nova", "Banned", "Comet"]
                    .iter()
                    .map(|n| (format!("b_{}", n.to_ascii_lowercase()), (*n).to_owned()))
                    .collect(),
            });
        let mut zone = zone;
        zone.res
            .insert(chat_token::ChatTokens::new(chat_token::now_secs() - 120));
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
        }
    }

    /// What the webstatus bridge makes of a fresh token for `name`.
    fn begin_token(&mut self, name: &str) -> Begin {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let now = chat_token::now_secs();
        let binding = format!("b_{}", name.to_ascii_lowercase());
        let token = chat_token::make(&LINK_SECRET, &binding, name, now + 30, &format!("{n:032x}"));
        chat_token::begin(&mut self.zone, name, &token, now)
    }

    fn ticket(&mut self, name: &str) -> String {
        match self.begin_token(name) {
            Begin::Ticket(t) => t,
            other => panic!("no ticket: {other:?}"),
        }
    }

    fn authenticated(&self, p: PlayerId) -> bool {
        self.zone.players.get(p).expect("player").authenticated
    }
}

/// A password cache that records what it was asked and told.
#[derive(Default)]
struct Cache {
    checks: Mutex<Vec<String>>,
    sets: Mutex<Vec<String>>,
}

impl PasswordCache for Cache {
    fn check(&self, _: &mut Zone, name: &str, _: &str) -> CacheResult {
        self.checks.lock().expect("lock").push(name.to_owned());
        CacheResult::Match
    }
    fn set(&self, _: &mut Zone, name: &str, _: &str) {
        self.sets.lock().expect("lock").push(name.to_owned());
    }
}

/// A linked zone on a scripted biller, with a recording password cache.
fn token_zone(trusted: bool, up: bool) -> (H, Arc<Mutex<Script>>, Arc<Cache>) {
    let mut h = H::linked(&token_global(GLOBAL, trusted));
    let script = Arc::new(Mutex::new(Script::default()));
    h.zone.reg.provide::<dyn BillerConnector>(
        Owner(9999),
        Scope::Global,
        Arc::new(FakeConnector(script.clone())),
    );
    let cache = Arc::new(Cache::default());
    h.zone
        .reg
        .provide::<dyn PasswordCache>(Owner(9998), Scope::Global, cache.clone());
    if up {
        h.tick(10);
        push(&script, LinkEvent::Connected);
        h.tick(1);
        push(&script, LinkEvent::Packet(vec![0x33, b'i', b'd']));
        h.tick(1);
        sent(&script);
    }
    (h, script, cache)
}

/// The user logins the zone sent the biller since [`sent`] was last called.
fn logins_sent(s: &Arc<Mutex<Script>>) -> Vec<Vec<u8>> {
    sent(s).into_iter().filter(|d| d[0] == 0x04).collect()
}

#[test]
fn a_token_login_goes_to_the_biller_as_a_trusted_login_and_is_never_authenticated() {
    let (mut h, s, cache) = token_zone(true, true);
    let ticket = h.ticket("Nova");
    let p = h.start_login("Nova", &ticket, true);
    h.tick(1);
    let sent = logins_sent(&s);
    assert_eq!(sent.len(), 1, "one login");
    let raw = &sent[0];
    // make_new 0, the password all zero, 54 5a right after the timezone
    assert_eq!(raw[1], 0, "make_new");
    assert!(raw[38..70].iter().all(|&b| b == 0), "no password");
    assert_eq!(&raw[80..82], &[0x54, 0x5a]);
    let Ok(ServerToBiller::UserLogin(l)) = ServerToBiller::decode(raw) else {
        panic!("a user login");
    };
    assert_eq!(l.timezone_high, TRUSTED_LOGIN_MARKER);
    assert_eq!(l.timezone, -60, "the timezone kept");
    assert_eq!(l.name.as_bytes(), b"Nova");
    // the biller lets it in: not authenticated, and nothing cached
    push(&s, LinkEvent::Packet(login_reply(l.connection_id, b"Nova")));
    h.tick(10);
    assert_eq!(h.login_code(p), Some(auth_code::OK));
    assert!(
        !h.authenticated(p),
        "a trusted login is no verified password"
    );
    assert!(
        cache.sets.lock().expect("lock").is_empty(),
        "nothing cached"
    );
    // and the ticket was used up: used again, it is a wrong password here,
    // and never reaches the biller as a password
    let again = h.start_login("Nova", &ticket, false);
    h.tick(1);
    assert!(logins_sent(&s).is_empty(), "not sent");
    assert_eq!(h.login_code(again), Some(auth_code::BAD_PASSWORD));
}

#[test]
fn an_ordinary_login_is_authenticated_and_cached_as_before() {
    let (mut h, s, cache) = token_zone(true, true);
    let p = h.start_login("Nova", "pw", false);
    h.tick(1);
    let sent = logins_sent(&s);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        &sent[0][80..82],
        &[0xff, 0xff],
        "a timezone of -60: its sign bits"
    );
    let Ok(ServerToBiller::UserLogin(l)) = ServerToBiller::decode(&sent[0]) else {
        panic!("a user login");
    };
    assert_eq!(l.password.as_bytes(), b"pw");
    push(&s, LinkEvent::Packet(login_reply(l.connection_id, b"Nova")));
    h.tick(10);
    assert_eq!(h.login_code(p), Some(auth_code::OK));
    assert!(h.authenticated(p));
    assert_eq!(*cache.sets.lock().expect("lock"), vec!["Nova".to_owned()]);
}

#[test]
fn with_trusted_logins_off_a_token_never_reaches_the_biller() {
    let (mut h, s, _) = token_zone(false, true);
    assert_eq!(
        h.begin_token("Nova"),
        Begin::Refused,
        "the bridge refuses it"
    );
    // a token typed as a password is a wrong password, and not sent on
    let now = chat_token::now_secs();
    let token = chat_token::make(
        &LINK_SECRET,
        "b_nova",
        "Nova",
        now + 30,
        &format!("{:032x}", 999),
    );
    let p = h.start_login("Nova", &token, false);
    h.tick(1);
    assert_eq!(h.login_code(p), Some(auth_code::BAD_PASSWORD));
    assert!(logins_sent(&s).is_empty(), "nothing sent");
}

#[test]
fn with_trusted_logins_on_a_raw_token_is_still_a_wrong_password() {
    let (mut h, s, _) = token_zone(true, true);
    let now = chat_token::now_secs();
    let token = chat_token::make(
        &LINK_SECRET,
        "b_nova",
        "Nova",
        now + 30,
        &format!("{:032x}", 998),
    );
    let p = h.start_login("Nova", &token, false);
    h.tick(1);
    assert_eq!(h.login_code(p), Some(auth_code::BAD_PASSWORD));
    assert!(logins_sent(&s).is_empty(), "nothing sent");
}

#[test]
fn a_ticket_left_when_trusted_logins_are_turned_off_is_refused_not_sent() {
    let (mut h, s, _) = token_zone(true, true);
    let ticket = h.ticket("Nova");
    // the operator turns trusted logins off before the login arrives
    let global = h.zone.cfg.global().clone();
    h.zone
        .cfg
        .set(&global, "Billing", "TrustedLogins", "0", None, false);
    assert!(!oss_server::modules::billing_ssc::trusted_logins(&h.zone));
    let p = h.start_login("Nova", &ticket, false);
    h.tick(1);
    assert_eq!(h.login_code(p), Some(auth_code::BAD_PASSWORD));
    assert!(logins_sent(&s).is_empty(), "nothing sent");
}

#[test]
fn a_token_login_while_the_biller_is_down_is_not_looked_up_in_the_cache() {
    let (mut h, s, cache) = token_zone(true, false);
    let ticket = h.ticket("Nova");
    let p = h.start_login("Nova", &ticket, false);
    h.tick(10);
    assert_eq!(h.login_code(p), Some(auth_code::OK));
    assert!(
        cache.checks.lock().expect("lock").is_empty(),
        "not looked up"
    );
    assert!(!h.authenticated(p));
    assert_eq!(h.zone.players.get(p).expect("player").name, "^Nova");
    assert!(logins_sent(&s).is_empty());
}

/// Through a real oss-biller with two zones, each with its own password,
/// one of them trusted: a token login works only from the trusted zone, for
/// an account that exists and is not banned, and makes no account.
#[test]
fn token_logins_through_oss_biller_from_a_trusted_zone_only() {
    use oss_biller::{
        Biller, BillerConfig, BillerHandle, Registration, Store, ZoneCheck, ZonePasswords,
    };
    struct Keys;
    impl ZonePasswords for Keys {
        fn zone_for(&self, password: &str) -> Option<String> {
            match password {
                "trusted-pw" => Some("z_trusted".into()),
                "other-pw" => Some("z_other".into()),
                _ => None,
            }
        }
    }
    let db = std::env::temp_dir().join(format!(
        "oss-trusted-login-{}-{:?}.db",
        std::process::id(),
        Instant::now()
    ));
    let store = Store::open(&db).expect("db");
    store.create_user("Nova", "novapw", 0).expect("nova");
    store.create_user("Banned", "bpw", 0).expect("banned");
    assert!(store.set_banned("Banned", true).expect("ban"));
    let biller = BillerHandle::spawn(
        ([127, 0, 0, 1], 0).into(),
        Biller::new(
            store,
            BillerConfig {
                registration: Registration::Auto,
                zones: Some(ZoneCheck(Arc::new(Keys))),
                trusted_zones: ["z_trusted".to_owned()].into(),
                ..BillerConfig::default()
            },
        ),
    )
    .expect("biller");
    let zone_on = |pw: &str, id: u32| {
        let g = format!(
            "[Chat]\nMessageReliable = 1\n[Billing]\nIP = {}\nPort = {}\nServerID = {id}\n\
             ScoreID = 1\nServerName = zone{id}\nPassword = {pw}\n",
            biller.addr().ip(),
            biller.addr().port()
        );
        H::linked(&token_global(&g, true))
    };
    let mut a = zone_on("trusted-pw", 1);
    let mut b = zone_on("other-pw", 2);
    let up = |hs: &mut [&mut H]| {
        hs.iter()
            .all(|h| oss_server::modules::billing_ssc::link_state(&h.zone) == LinkState::LoggedIn)
    };
    wait(&mut [&mut a, &mut b], up);
    let code = |h: &mut H, p: PlayerId| {
        let mut c = None;
        wait(&mut [h], |hs| {
            c = hs[0].login_code(p);
            c.is_some()
        });
        c
    };

    // from the trusted zone: in, with no password, and not authenticated
    let t = a.ticket("Nova");
    let nova = a.start_login("Nova", &t, false);
    assert_eq!(code(&mut a, nova), Some(auth_code::OK));
    assert!(!a.authenticated(nova));
    // a banned account stays out
    let t = a.ticket("Banned");
    let banned = a.start_login("Banned", &t, false);
    assert_eq!(code(&mut a, banned), Some(auth_code::LOCKED_OUT));
    // an unknown name gets no account, even with registration automatic
    let t = a.ticket("Comet");
    let comet = a.start_login("Comet", &t, true);
    assert_eq!(code(&mut a, comet), Some(auth_code::NEW_NAME));

    // from the other zone: an empty password, refused
    let t = b.ticket("Nova");
    let other = b.start_login("Nova", &t, false);
    assert_eq!(code(&mut b, other), Some(auth_code::BAD_PASSWORD));

    // Comet still has no account, and Nova's own password still works
    // and a token login cannot change the account: not its password, not
    // its squad (refused at the zone; the biller refuses them too)
    a.enter(nova);
    for t in ["?password=taken", "?squadcreate=Evil:pw"] {
        a.chat(nova, chat_type::PUBLIC, 0, t);
    }
    a.tick(20);
    let real = b.start_login("Nova", "novapw", false);
    assert_eq!(code(&mut b, real), Some(auth_code::OK));
    assert!(b.authenticated(real));
    let check = Store::open(&db).expect("db");
    assert!(
        check.user("Comet").expect("lookup").is_none(),
        "no account made"
    );
    let nova = check.user("Nova").expect("lookup").expect("nova");
    assert!(!check.check_password(nova.id, "taken").expect("check"));
    assert_eq!(nova.squad, "");
    assert!(check.squad("Evil").expect("lookup").is_none());
    drop(check);
    biller.stop();
    let _ = std::fs::remove_file(&db);
}

/// Without per-zone passwords, `trust_password_zone` trusts the zone that
/// holds the biller's one password, and never a biller with no password.
#[test]
fn trust_password_zone_needs_a_password() {
    use oss_biller::{Biller, BillerConfig, BillerHandle, Registration, Store};
    for (password, want) in [
        (Some("billpw2"), auth_code::OK),
        (None, auth_code::BAD_PASSWORD),
    ] {
        let store = Store::in_memory().expect("db");
        store.create_user("Nova", "novapw", 0).expect("nova");
        let biller = BillerHandle::spawn(
            ([127, 0, 0, 1], 0).into(),
            Biller::new(
                store,
                BillerConfig {
                    password: password.map(str::to_owned),
                    registration: Registration::Ask,
                    trust_password_zone: true,
                    ..BillerConfig::default()
                },
            ),
        )
        .expect("biller");
        let g = format!(
            "[Chat]\nMessageReliable = 1\n[Billing]\nIP = {}\nPort = {}\nServerID = 1\n\
             ScoreID = 1\nServerName = zone1\nPassword = {}\n",
            biller.addr().ip(),
            biller.addr().port(),
            password.unwrap_or("")
        );
        let mut a = H::linked(&token_global(&g, true));
        wait(&mut [&mut a], |hs| {
            oss_server::modules::billing_ssc::link_state(&hs[0].zone) == LinkState::LoggedIn
        });
        let t = a.ticket("Nova");
        let p = a.start_login("Nova", &t, false);
        let mut c = None;
        wait(&mut [&mut a], |hs| {
            c = hs[0].login_code(p);
            c.is_some()
        });
        assert_eq!(c, Some(want), "password {password:?}");
        biller.stop();
    }
}

/// A token login's session sends the biller only commands that read, and
/// none of its banner or demographics; an ordinary session beside it sends
/// them all as before.
#[test]
fn a_token_login_sends_the_biller_only_what_reads() {
    let (mut h, s, _) = token_zone(true, true);
    let ticket = h.ticket("Nova");
    let p = h.start_login("Nova", &ticket, false);
    h.tick(1);
    let cid = login_cid(&s);
    push(&s, LinkEvent::Packet(login_reply(cid, b"Nova")));
    h.tick(10);
    assert_eq!(h.login_code(p), Some(auth_code::OK));
    h.enter(p);
    sent(&s);
    let refused = [
        "?password=taken",
        "?PassWord=taken",
        "?squadcreate=Evil:pw",
        "?squadjoin=Evil:pw",
        "?squadpassword=x",
        "?squadgrant=Comet",
        "?squadkick=Comet",
        "?squadleave",
        "?squaddissolve",
        "?SquadOwner=Evil",
        "?chat=evil",
        "?chat evil",
    ];
    // spaced out, under the zone's chat flood limit
    for t in refused {
        h.chat(p, chat_type::PUBLIC, 0, t);
        h.tick(100);
    }
    for t in ["?find Comet", "?SQUAD", "?squadlist=Hawks", "?chat"] {
        h.chat(p, chat_type::PUBLIC, 0, t);
        h.tick(100);
    }
    h.tick(2);
    let arena = h.zone.players.get(p).and_then(|x| x.arena).expect("arena");
    h.zone.fire(&oss_server::modules::banners::BannerSet {
        player: p,
        arena,
        banner: [9; 96],
    });
    let mut demo = vec![c2s::kind::REGISTRATION];
    demo.extend([0; 40]);
    h.send(p, &demo);
    h.tick(2);
    let got: Vec<ServerToBiller> = sent(&s)
        .iter()
        .map(|d| ServerToBiller::decode(d).expect("decode"))
        .collect();
    let cmd = |t: &[u8]| ServerToBiller::UserCommand {
        connection_id: cid,
        text: t.to_vec(),
    };
    assert_eq!(
        got,
        vec![
            cmd(b"?find Comet"),
            cmd(b"?SQUAD"),
            cmd(b"?squadlist=Hawks"),
            cmd(b"?chat"),
        ],
        "only the reads; no banner, no demographics"
    );
    let told = chats(&h.take(p))
        .into_iter()
        .filter(|(_, t)| t.starts_with("A token login cannot change the account"))
        .count();
    assert_eq!(told, refused.len(), "told each time");

    // an ordinary session beside it changes its account as before
    let q = login_as(&mut h, &s, "Comet");
    h.enter(q);
    sent(&s);
    h.chat(q, chat_type::PUBLIC, 0, "?password=newpw");
    h.tick(2);
    let got: Vec<ServerToBiller> = sent(&s)
        .iter()
        .map(|d| ServerToBiller::decode(d).expect("decode"))
        .collect();
    assert!(
        got.iter().any(
            |g| matches!(g, ServerToBiller::UserCommand { text, .. } if text == b"?password=newpw")
        ),
        "{got:?}"
    );
}

#[test]
fn which_biller_commands_a_token_login_may_send() {
    use oss_server::modules::billing_ssc::token_session_may_send as may;
    for ok in [
        "find Nova",
        "FIND=Nova",
        "squad",
        "Squad Nova",
        "squadlist",
        "squadlist=Hawks",
        "chat",
        "CHAT",
    ] {
        assert!(may(ok), "{ok}");
    }
    for no in [
        "password=x",
        "PASSWORD x",
        "squadcreate=a:b",
        "squadjoin=a:b",
        "squadleave",
        "squadkick=x",
        "squadgrant=x",
        "squadpassword=x",
        "squaddissolve",
        "squadowner",
        "chat=a",
        "chat a",
        "chat=",
        "chat ",
        " chat ",
        "Chat\t",
        "chats",
        "findx",
        "",
        "usage",
    ] {
        assert!(!may(no), "{no}");
    }
}

/// With chat tokens on, a password shaped like a ticket that is not a live
/// one is a wrong password here: it never reaches the biller.
#[test]
fn a_stale_or_made_up_ticket_is_refused_not_sent() {
    let (mut h, s, cache) = token_zone(true, true);
    let p = h.start_login("Nova", "zlt.00112233445566778899aabbccddeeff", false);
    h.tick(1);
    assert!(logins_sent(&s).is_empty(), "not sent");
    assert_eq!(h.login_code(p), Some(auth_code::BAD_PASSWORD));
    assert!(cache.checks.lock().expect("lock").is_empty());
    // a live ticket for another name is no ticket for this one
    let t = h.ticket("Comet");
    let q = h.start_login("Nova", &t, false);
    h.tick(1);
    assert!(logins_sent(&s).is_empty(), "not sent");
    assert_eq!(h.login_code(q), Some(auth_code::BAD_PASSWORD));
}

/// Zone passwords an embedder changes while zones are connected.
#[derive(Clone)]
struct LiveKeys(Arc<Mutex<Vec<(String, String)>>>);

impl oss_biller::ZonePasswords for LiveKeys {
    fn zone_for(&self, password: &str) -> Option<String> {
        let keys = self.0.lock().expect("keys");
        keys.iter()
            .find(|(p, _)| p == password)
            .map(|(_, k)| k.clone())
    }
}

/// An embedder that changes a zone's key drops the zone with
/// `BillerHandle::drop_zone`: the zone reconnects by itself and gets its new
/// key, and the other zone stays connected.
#[test]
fn a_dropped_zone_reconnects_and_is_checked_again() {
    use oss_biller::{Biller, BillerConfig, BillerHandle, Store, ZoneCheck};
    let live = LiveKeys(Arc::new(Mutex::new(vec![
        ("secret_a".to_owned(), "z_a".to_owned()),
        ("secret_b".to_owned(), "z_b".to_owned()),
    ])));
    let biller = BillerHandle::spawn(
        ([127, 0, 0, 1], 0).into(),
        Biller::new(
            Store::in_memory().expect("db"),
            BillerConfig {
                zones: Some(ZoneCheck(Arc::new(live.clone()))),
                ..BillerConfig::default()
            },
        ),
    )
    .expect("biller");
    // a zone that lost the biller retries after a second, not three minutes
    let zone = |id: u32, pw: &str| {
        let g = format!(
            "[Billing]\nIP = {}\nPort = {}\nServerID = {id}\nScoreID = 1\n\
             ServerName = zone{id}\nPassword = {pw}\nRetryInterval = 1\n",
            biller.addr().ip(),
            biller.addr().port()
        );
        H::new(&g)
    };
    let mut a = zone(1, "secret_a");
    let mut b = zone(2, "secret_b");
    let state = |h: &H| oss_server::modules::billing_ssc::link_state(&h.zone);
    wait(&mut [&mut a, &mut b], |hs| {
        hs.iter().all(|h| state(h) == LinkState::LoggedIn)
    });

    live.0.lock().expect("keys")[0].1 = "z_a2".to_owned();
    assert_eq!(biller.drop_zone("z_x"), Some(0), "no such zone");
    assert_eq!(biller.drop_zone("z_a"), Some(1));
    wait(&mut [&mut a, &mut b], |hs| {
        state(hs[0]) != LinkState::LoggedIn
    });
    wait(&mut [&mut a, &mut b], |hs| {
        state(hs[0]) == LinkState::LoggedIn
    });
    assert_eq!(state(&b), LinkState::LoggedIn, "the other zone stayed");
    assert_eq!(biller.drop_zone("z_a"), Some(0), "the old key is gone");
    assert_eq!(
        biller.drop_zone("z_a2"),
        Some(1),
        "it came back under its new key"
    );
    biller.stop();
}
