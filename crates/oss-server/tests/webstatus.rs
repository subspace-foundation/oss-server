//! `webstatus` on a running server: real sockets on loopback, chat said by
//! chat-protocol clients, read back over HTTP.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use oss_server::config::MemSource;
use oss_server::runtime::{RunningServer, ServerBuilder};

fn start(global: &str, with_module: bool) -> RunningServer {
    start_with(
        global,
        "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        with_module,
    )
}

fn start_with(global: &str, passwd: &str, with_module: bool) -> RunningServer {
    let src = MemSource::new([
        ("conf/global.conf", global),
        ("conf/passwd.conf", passwd),
        ("conf/groupdef.conf", "[default]\ncmd_go = 1\n"),
        ("conf/staff.conf", ""),
        ("arenas/(default)/arena.conf", "[Team]\nDesiredTeams = 2\n"),
    ]);
    let mut modules: Vec<String> = oss_server::modules::DEFAULT_MODULES
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    modules.push("chatnet".into());
    if with_module {
        modules.push("webstatus".into());
    }
    ServerBuilder::with_source(src)
        .modules(modules)
        .bind(([127, 0, 0, 1], 0).into())
        .start()
        .expect("server")
}

const CONF: &str = "[Net]\nChatListen = 127.0.0.1:0\nChatMessageDelay = 0\n\
                    [WebStatus]\nListen = 127.0.0.1:0\nChatLines = 3\n";

fn get(addr: SocketAddr, path: &str) -> (u16, String, String) {
    let mut s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).expect("write");
    let mut resp = String::new();
    let _ = s.read_to_string(&mut resp);
    let status = resp
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .expect("status");
    let (head, body) = resp.split_once("\r\n\r\n").unwrap_or((&resp, ""));
    (status, head.to_ascii_lowercase(), body.to_owned())
}

fn json(addr: SocketAddr, path: &str) -> serde_json::Value {
    let (code, _, body) = get(addr, path);
    assert_eq!(code, 200, "{path}: {body}");
    serde_json::from_str(&body).expect("json")
}

/// A chat-protocol client: logs in and goes to `arena`.
struct Chatter {
    w: TcpStream,
    r: BufReader<TcpStream>,
}

impl Chatter {
    fn new(addr: SocketAddr, name: &str, arena: &str) -> Self {
        let w = TcpStream::connect(addr).expect("chat connect");
        w.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let r = BufReader::new(w.try_clone().expect("clone"));
        let mut c = Self { w, r };
        c.send(&format!("LOGIN:1;test:{name}:pw"));
        c.wait("LOGINOK:");
        c.send(&format!("GO:{arena}"));
        c.wait("INARENA:");
        c
    }
    fn send(&mut self, line: &str) {
        self.w
            .write_all(format!("{line}\n").as_bytes())
            .expect("send");
    }
    fn wait(&mut self, prefix: &str) -> String {
        let mut line = String::new();
        loop {
            line.clear();
            self.r.read_line(&mut line).expect("read");
            assert!(!line.is_empty(), "connection closed waiting for {prefix}");
            if line.starts_with(prefix) {
                return line.trim_end().to_owned();
            }
        }
    }
}

fn chat_addr(server: &RunningServer) -> SocketAddr {
    let (tx, rx) = std::sync::mpsc::channel();
    server.handle().run(move |z| {
        let _ = tx.send(oss_server::modules::chatnet::local_addr(z));
    });
    rx.recv_timeout(Duration::from_secs(5))
        .expect("zone")
        .expect("chat is listening")
}

/// Puts a zone secret and its bindings on the zone, so chat tokens can be
/// checked without running the whole zone-link.
fn seed_tokens(server: &RunningServer, secret: [u8; 32], bindings: BTreeMap<String, String>) {
    let (tx, rx) = std::sync::mpsc::channel();
    assert!(
        server.handle().run(move |z| {
            z.res
                .insert(oss_server::modules::webstatus::TokenSeed { secret, bindings });
            let _ = tx.send(());
        }),
        "the zone handle refused the seed"
    );
    rx.recv_timeout(Duration::from_secs(5)).expect("seed");
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn chat_token(secret: &[u8; 32], binding: &str, name: &str, expiry: u64, nonce: u8) -> String {
    oss_server::modules::webstatus::make_chat_token(secret, binding, name, expiry, &[nonce; 8])
}

/// Polls `path` until `ok` holds (the zone handles chat on its own thread).
fn until(
    addr: SocketAddr,
    path: &str,
    ok: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let v = json(addr, path);
        if ok(&v) || Instant::now() > end {
            return v;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn texts(v: &serde_json::Value) -> Vec<String> {
    v["lines"]
        .as_array()
        .expect("lines")
        .iter()
        .map(|l| l["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[test]
fn arenas_players_and_public_chat() {
    let server = start(CONF, true);
    let web = server.webstatus_addr().expect("webstatus is on");
    assert!(web.ip().is_loopback());
    let chat = chat_addr(&server);

    // nobody yet: no arenas, no players, no lines
    assert_eq!(json(web, "/arenas"), serde_json::json!([]));
    assert_eq!(json(web, "/players?arena=0"), serde_json::json!([]));
    let empty = json(web, "/chat?arena=0");
    assert_eq!(empty["lines"], serde_json::json!([]));
    let (_, head, _) = get(web, "/arenas");
    assert!(head.contains("cache-control: no-store"), "{head}");

    let mut alice = Chatter::new(chat, "alice", "");
    let mut bob = Chatter::new(chat, "bob", "");
    let mut eve = Chatter::new(chat, "eve", "#secret");

    let arenas = until(web, "/arenas", |v| {
        v.as_array()
            .is_some_and(|a| a.iter().any(|x| x["players"] == 2))
    });
    assert_eq!(
        arenas,
        serde_json::json!([{"name": "0", "players": 2}]),
        "#secret is not listed"
    );
    let players = json(web, "/players?arena=0");
    assert_eq!(
        players
            .as_array()
            .expect("list")
            .iter()
            .map(|p| (p["name"].as_str().unwrap_or_default(), p["ship"].as_u64()))
            .collect::<Vec<_>>(),
        [("alice", Some(8)), ("bob", Some(8))]
    );
    assert_eq!(json(web, "/players"), players, "no arena is arena 0");
    assert_eq!(json(web, "/players?arena=%23secret"), serde_json::json!([]));
    assert_eq!(json(web, "/players?arena=nowhere"), serde_json::json!([]));

    // public chat is kept; team chat, commands and a private arena's chat are not
    alice.send("SEND:PUB:hello there");
    bob.wait("MSG:PUB:alice:hello there");
    alice.send("SEND:FREQ:8025:team only");
    alice.send("SEND:CMD:?help");
    eve.send("SEND:PUB:in private");
    bob.send("SEND:PUB:hi alice");
    alice.wait("MSG:PUB:bob:hi alice");
    let v = until(web, "/chat?arena=0", |v| texts(v).len() >= 2);
    assert_eq!(texts(&v), ["hello there", "hi alice"]);
    let first = &v["lines"][0];
    assert_eq!(first["name"], "alice");
    assert_eq!(first["kind"], "pub");
    assert!(first["at"].as_u64().is_some_and(|t| t > 1_600_000_000_000));
    let next = v["next"].as_u64().expect("next");
    assert_eq!(Some(next), v["lines"][1]["id"].as_u64());
    assert_eq!(
        json(web, "/chat?arena=%23secret")["lines"],
        serde_json::json!([])
    );

    // after= returns only newer lines; ChatLines = 3 keeps the last three
    let later = json(web, &format!("/chat?arena=0&after={next}"));
    assert_eq!(later["lines"], serde_json::json!([]));
    assert_eq!(later["next"].as_u64(), Some(next));
    for t in ["one", "two", "three"] {
        bob.send(&format!("SEND:PUB:{t}"));
        alice.wait(&format!("MSG:PUB:bob:{t}"));
    }
    let v = until(web, &format!("/chat?arena=0&after={next}"), |v| {
        texts(v).len() >= 3
    });
    assert_eq!(texts(&v), ["one", "two", "three"]);
    assert_eq!(texts(&json(web, "/chat?arena=0")), ["one", "two", "three"]);

    // read-only: nothing but GET
    let mut s = TcpStream::connect(web).expect("connect");
    s.write_all(
        b"POST /chat HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .expect("write");
    let mut resp = String::new();
    let _ = s.read_to_string(&mut resp);
    assert!(resp.starts_with("HTTP/1.1 405"), "{resp}");
    assert_eq!(get(web, "/api/players").0, 404, "no admin routes here");

    drop((alice, bob, eve));
    assert!(server.stop().is_some());
}

#[test]
fn off_unless_loaded_and_on_loopback() {
    // the module without Listen: nothing listens
    let s = start("[Net]\nChatListen = 127.0.0.1:0\n", true);
    assert!(s.webstatus_addr().is_none());
    assert!(s.stop().is_some());
    // Listen without the module: nothing listens
    let s = start(CONF, false);
    assert!(s.webstatus_addr().is_none());
    assert!(s.stop().is_some());
    // a public address is refused
    let s = start(
        "[Net]\nChatListen = 127.0.0.1:0\n[WebStatus]\nListen = 0.0.0.0:0\n",
        true,
    );
    assert!(s.webstatus_addr().is_none());
    assert!(s.stop().is_some());
    // nor is it in the default module set
    assert!(!oss_server::modules::DEFAULT_MODULES.contains(&"webstatus"));
}

// ---- /chat/ws: the chat protocol over a WebSocket ----------------------------

/// Opens `/chat/ws` by hand; `Err(status)` when the upgrade is refused.
fn ws_open(
    addr: SocketAddr,
    origin: Option<&str>,
    host: &str,
    forwarded: Option<&str>,
) -> Result<TcpStream, u16> {
    let mut s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let origin = origin.map_or(String::new(), |o| format!("Origin: {o}\r\n"));
    let fwd = forwarded.map_or(String::new(), |f| format!("X-Forwarded-For: {f}\r\n"));
    let req = format!(
        "GET /chat/ws HTTP/1.1\r\nHost: {host}\r\n{origin}{fwd}Upgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    s.write_all(req.as_bytes()).expect("write");
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if s.read_exact(&mut b).is_err() {
            break;
        }
        head.push(b[0]);
    }
    let head = String::from_utf8_lossy(&head);
    let code: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    if code == 101 { Ok(s) } else { Err(code) }
}

/// Sends one masked text frame (clients must mask).
fn ws_send(s: &mut TcpStream, text: &str) {
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let p = text.as_bytes();
    let mut f = vec![0x81u8];
    if p.len() < 126 {
        f.push(0x80 | p.len() as u8);
    } else {
        f.push(0x80 | 126);
        f.extend_from_slice(&(p.len() as u16).to_be_bytes());
    }
    f.extend_from_slice(&mask);
    f.extend(p.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    s.write_all(&f).expect("send frame");
}

/// The next text frame's payload; `None` on a close frame or a closed socket.
fn ws_recv(s: &mut TcpStream) -> Option<String> {
    let mut h = [0u8; 2];
    s.read_exact(&mut h).ok()?;
    let len = match h[1] & 0x7F {
        126 => {
            let mut l = [0u8; 2];
            s.read_exact(&mut l).ok()?;
            usize::from(u16::from_be_bytes(l))
        }
        n => usize::from(n),
    };
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).ok()?;
    match h[0] & 0x0F {
        0x1 => String::from_utf8(body).ok(),
        0x8 => None,
        _ => ws_recv(s),
    }
}

fn ws_wait(s: &mut TcpStream, prefix: &str) -> String {
    loop {
        let line = ws_recv(s).unwrap_or_else(|| panic!("closed waiting for {prefix}"));
        if line.starts_with(prefix) {
            return line;
        }
    }
}

const BRIDGE: &str = "[Net]\nChatListen = 127.0.0.1:0\nChatMessageDelay = 0\n\
                      [WebStatus]\nListen = 127.0.0.1:0\nChatBridge = 1\nChatClients = 2\n";

#[test]
fn chat_over_a_websocket() {
    let server = start(BRIDGE, true);
    let web = server.webstatus_addr().expect("webstatus is on");
    let chat = chat_addr(&server);
    let host = "zone.example.org";
    let page = Some("https://zone.example.org");

    // a page of another site, or no Origin at all, is refused
    assert_eq!(
        ws_open(web, Some("https://evil.example"), host, None).err(),
        Some(403)
    );
    assert_eq!(ws_open(web, None, host, None).err(), Some(403));

    let mut bob = Chatter::new(chat, "bob", "");
    let mut ws = ws_open(
        web,
        page,
        host,
        Some("198.51.100.8\r\nX-Forwarded-For: 198.51.100.9, 203.0.113.7"),
    )
    .expect("upgrade");
    ws_send(&mut ws, "LOGIN:1;web:carol:pw");
    assert_eq!(ws_wait(&mut ws, "LOGIN"), "LOGINOK:carol");
    // the zone saw the browser's address (the last header's last entry: the proxy's) before the login
    let (tx, rx) = std::sync::mpsc::channel();
    server.handle().run(move |z| {
        let p = z.players.iter().find(|p| p.name == "carol");
        let _ = tx.send(p.and_then(|p| p.addr).map(|a| a.ip()));
    });
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).expect("zone"),
        Some(std::net::IpAddr::from([203, 0, 113, 7]))
    );
    ws_send(&mut ws, "GO:");
    ws_wait(&mut ws, "INARENA:");
    bob.wait("ENTERING:carol");

    // web to game and back, through the zone's own chat
    ws_send(&mut ws, "SEND:PUB:hello from the web");
    bob.wait("MSG:PUB:carol:hello from the web");
    bob.send("SEND:PUB:hi carol");
    assert_eq!(ws_wait(&mut ws, "MSG:"), "MSG:PUB:bob:hi carol");
    let v = until(web, "/chat?arena=0", |v| texts(v).len() >= 2);
    assert_eq!(texts(&v), ["hello from the web", "hi carol"]);

    // ChatClients = 2: a second fits, a third is turned away
    let second = ws_open(web, page, host, None).expect("second");
    assert_eq!(ws_open(web, page, host, None).err(), Some(503));
    drop(second);

    // a message with a line break in it would be two lines: the bridge closes instead
    ws_send(&mut ws, "SEND:PUB:one\nSEND:PUB:two");
    assert_eq!(ws_recv(&mut ws), None);
    bob.wait("LEAVING:carol");
    // and the slot is free again
    let end = Instant::now() + Duration::from_secs(5);
    while ws_open(web, page, host, None).is_err() {
        assert!(Instant::now() < end, "slots were not given back");
        std::thread::sleep(Duration::from_millis(20));
    }

    drop(bob);
    assert!(server.stop().is_some());
}

#[test]
fn the_bridge_is_off_unless_asked_and_origins_can_be_listed() {
    let server = start(CONF, true);
    let web = server.webstatus_addr().expect("webstatus is on");
    assert_eq!(
        ws_open(
            web,
            Some("https://zone.example.org"),
            "zone.example.org",
            None
        )
        .err(),
        Some(404)
    );
    assert!(server.stop().is_some());

    let server = start(
        &format!("{BRIDGE}Origins = https://page.example.org, https://other.example.org/\n"),
        true,
    );
    let web = server.webstatus_addr().expect("webstatus is on");
    // listed origins are allowed whatever the Host; the request's own host no longer is
    assert!(ws_open(web, Some("https://other.example.org"), "127.0.0.1", None).is_ok());
    assert_eq!(
        ws_open(
            web,
            Some("https://zone.example.org"),
            "zone.example.org",
            None
        )
        .err(),
        Some(403)
    );
    assert!(server.stop().is_some());
}

#[test]
fn guessing_and_idling_are_cut_short() {
    let server = start_with(
        &format!(
            "{}ChatLoginSeconds = 1\nChatClientsPerIp = 2\n",
            BRIDGE.replace("ChatClients = 2", "ChatClients = 10")
        ),
        "[General]\nAllowUnknown = yes\nRegisterUnknown = yes\n",
        true,
    );
    let web = server.webstatus_addr().expect("webstatus is on");
    let page = Some("https://zone.example.org");
    let host = "zone.example.org";

    // dave registers by logging in once (an open zone keeps the first password)
    let mut ws = ws_open(web, page, host, Some("198.51.100.20")).expect("upgrade");
    ws_send(&mut ws, "LOGIN:1;web:dave:right");
    assert_eq!(ws_wait(&mut ws, "LOGIN"), "LOGINOK:dave");
    drop(ws);

    // three wrong passwords and the socket is closed
    let mut ws = ws_open(web, page, host, Some("198.51.100.21")).expect("upgrade");
    let mut refusals = 0;
    for _ in 0..5 {
        ws_send(&mut ws, "LOGIN:1;web:dave:wrong");
        match ws_recv(&mut ws) {
            Some(l) if l.starts_with("LOGINBAD:") => refusals += 1,
            Some(other) => panic!("unexpected {other}"),
            None => break,
        }
    }
    assert!(ws_recv(&mut ws).is_none(), "closed after the refusals");
    assert_eq!(refusals, 3, "closed after the third refusal");

    // a socket that never logs in is closed after ChatLoginSeconds
    let mut idle = ws_open(web, page, host, Some("198.51.100.22")).expect("upgrade");
    let t = Instant::now();
    assert_eq!(
        ws_recv(&mut idle).as_deref(),
        Some("LOGINBAD:Not logged in in time.")
    );
    assert!(ws_recv(&mut idle).is_none());
    assert!(t.elapsed() < Duration::from_secs(4));

    // ChatClientsPerIp = 2: a third from one address gets 429, another address still fits.
    // Each socket logs in at once, so the 1 s login deadline never frees a slot meanwhile.
    let logged_in = |mut ws, name: &str| {
        ws_send(&mut ws, &format!("LOGIN:1;web:{name}:pw"));
        assert_eq!(ws_wait(&mut ws, "LOGIN"), format!("LOGINOK:{name}"));
        ws
    };
    let a1 = logged_in(
        ws_open(web, page, host, Some("203.0.113.30")).expect("first"),
        "erin",
    );
    let a2 = logged_in(
        ws_open(web, page, host, Some("203.0.113.30")).expect("second"),
        "frank",
    );
    assert_eq!(
        ws_open(web, page, host, Some("203.0.113.30")).err(),
        Some(429)
    );
    let b1 = logged_in(
        ws_open(web, page, host, Some("203.0.113.31")).expect("another address"),
        "gina",
    );
    // closing one gives that address its slot back, and only the one
    drop(a1);
    let end = Instant::now() + Duration::from_secs(5);
    let a3 = loop {
        match ws_open(web, page, host, Some("203.0.113.30")) {
            Ok(ws) => break logged_in(ws, "hank"),
            Err(code) => assert!(
                code == 429 && Instant::now() < end,
                "the address's slot was not given back ({code})"
            ),
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        ws_open(web, page, host, Some("203.0.113.30")).err(),
        Some(429)
    );
    drop((a2, a3, b1));
    assert!(server.stop().is_some());
}

// ---- chat tokens: a site account talks without the zone password -------------

#[test]
fn a_site_account_can_talk_with_a_chat_token() {
    let server = start(BRIDGE, true);
    let web = server.webstatus_addr().expect("webstatus is on");
    let chat = chat_addr(&server);
    let host = "zone.example.org";
    let page = Some("https://zone.example.org");

    let secret: [u8; 32] = [0x5a; 32];
    seed_tokens(
        &server,
        secret,
        [("b1".to_owned(), "carol".to_owned())].into(),
    );
    let now = unix_secs();
    let good = chat_token(&secret, "b1", "carol", now + 300, 1);

    // the token logs the page in as the bound name, and it can talk
    let mut bob = Chatter::new(chat, "bob", "");
    let mut ws = ws_open(web, page, host, Some("198.51.100.40")).expect("upgrade");
    ws_send(&mut ws, &format!("LOGIN:1;web:carol:{good}"));
    assert_eq!(ws_wait(&mut ws, "LOGIN"), "LOGINOK:carol");
    ws_send(&mut ws, "GO:");
    ws_wait(&mut ws, "INARENA:");
    bob.wait("ENTERING:carol");
    ws_send(&mut ws, "SEND:PUB:hello from the site");
    bob.wait("MSG:PUB:carol:hello from the site");
    // the zone saw the browser's address before the login, so IP bans hold
    let (tx, rx) = std::sync::mpsc::channel();
    server.handle().run(move |z| {
        let p = z.players.iter().find(|p| p.name == "carol");
        let _ = tx.send(p.and_then(|p| p.addr).map(|a| a.ip()));
    });
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).expect("zone"),
        Some(std::net::IpAddr::from([198, 51, 100, 40]))
    );

    // a password login still works for another name
    let mut pw = ws_open(web, page, host, Some("198.51.100.41")).expect("upgrade");
    ws_send(&mut pw, "LOGIN:1;web:dave:pw");
    assert_eq!(ws_wait(&mut pw, "LOGIN"), "LOGINOK:dave");
    drop(pw);

    // the token is single-use: a replay is refused
    let mut replay = ws_open(web, page, host, Some("198.51.100.42")).expect("upgrade");
    ws_send(&mut replay, &format!("LOGIN:1;web:carol:{good}"));
    assert_eq!(
        ws_wait(&mut replay, "LOGIN"),
        "LOGINBAD:chat token already used"
    );
    drop(replay);

    // an expired token is refused
    let mut stale = ws_open(web, page, host, Some("198.51.100.43")).expect("upgrade");
    let expired = chat_token(&secret, "b1", "carol", now - 1, 2);
    ws_send(&mut stale, &format!("LOGIN:1;web:carol:{expired}"));
    assert_eq!(ws_wait(&mut stale, "LOGIN"), "LOGINBAD:chat token expired");
    drop(stale);

    // a token for carol names a player the account is not bound to when it is
    // used to log in as someone else
    let mut impostor = ws_open(web, page, host, Some("198.51.100.44")).expect("upgrade");
    let for_carol = chat_token(&secret, "b1", "carol", now + 300, 3);
    ws_send(&mut impostor, &format!("LOGIN:1;web:mallory:{for_carol}"));
    assert_eq!(
        ws_wait(&mut impostor, "LOGIN"),
        "LOGINBAD:chat token is not for this name"
    );
    drop(impostor);

    drop((ws, bob));
    assert!(server.stop().is_some());
}

#[test]
fn a_banned_name_is_refused_for_a_chat_token() {
    let server = start(BRIDGE, true);
    let web = server.webstatus_addr().expect("webstatus is on");
    let host = "zone.example.org";
    let page = Some("https://zone.example.org");

    let secret: [u8; 32] = [0x5a; 32];
    seed_tokens(
        &server,
        secret,
        [("b1".to_owned(), "carol".to_owned())].into(),
    );
    let (tx, rx) = std::sync::mpsc::channel();
    assert!(server.handle().run(move |z| {
        let _ = tx.send(oss_server::modules::bans::add(
            z,
            &oss_server::modules::bans::Ban {
                id: 0,
                name: Some("carol".into()),
                ip: None,
                machine_id: None,
                key: None,
                expires: None,
                reason: "testing".into(),
                by: "test".into(),
            },
        ));
    }));
    rx.recv_timeout(Duration::from_secs(5)).expect("ban");

    let token = chat_token(&secret, "b1", "carol", unix_secs() + 300, 1);
    let mut ws = ws_open(web, page, host, Some("198.51.100.50")).expect("upgrade");
    ws_send(&mut ws, &format!("LOGIN:1;web:carol:{token}"));
    let line = ws_wait(&mut ws, "LOGIN");
    assert!(line.starts_with("LOGINBAD:"), "{line}");
    assert!(line.contains("banned"), "{line}");
    drop(ws);
    assert!(server.stop().is_some());
}
