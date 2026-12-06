//! `webstatus` on a running server: real sockets on loopback, chat said by
//! chat-protocol clients, read back over HTTP.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use oss_server::config::MemSource;
use oss_server::runtime::{RunningServer, ServerBuilder};

fn start(global: &str, with_module: bool) -> RunningServer {
    let src = MemSource::new([
        ("conf/global.conf", global),
        (
            "conf/passwd.conf",
            "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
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
