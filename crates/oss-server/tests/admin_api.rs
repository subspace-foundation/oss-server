//! The admin HTTP/WebSocket API on a running server (real sockets, localhost).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use oss_server::config::MemSource;
use oss_server::modules::core::{Action, PlayerAction};
use oss_server::player::PlayerId;
use oss_server::runtime::ServerBuilder;

fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> (u16, String) {
    let mut s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Content-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).expect("write");
    let mut resp = String::new();
    let _ = s.read_to_string(&mut resp);
    let status = resp
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .expect("status");
    let body = resp
        .split_once("\r\n\r\n")
        .map_or("", |(_, b)| b)
        .to_owned();
    (status, body)
}

/// Opens a WebSocket by hand (enough of RFC 6455 for one text frame).
fn ws_connect(addr: SocketAddr, path: &str, token: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n\
         Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    s.write_all(req.as_bytes()).expect("write");
    // read the 101 response headers
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut b).expect("handshake");
        head.push(b[0]);
    }
    assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 101"));
    s
}

fn ws_text(s: &mut TcpStream) -> String {
    let mut h = [0u8; 2];
    s.read_exact(&mut h).expect("frame");
    assert_eq!(h[0], 0x81, "unfragmented text frame");
    let len = match h[1] & 0x7F {
        126 => {
            let mut l = [0u8; 2];
            s.read_exact(&mut l).expect("len");
            usize::from(u16::from_be_bytes(l))
        }
        n => usize::from(n),
    };
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).expect("payload");
    String::from_utf8(body).expect("utf8")
}

#[test]
fn admin_api() {
    let src = MemSource::new([
        (
            "conf/global.conf",
            "[Admin]\nListen = 127.0.0.1:0\nToken = s3cret\n",
        ),
        (
            "conf/passwd.conf",
            "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("arenas/(default)/arena.conf", ""),
    ]);
    let server = ServerBuilder::with_source(src)
        .bind(([127, 0, 0, 1], 0).into())
        .start()
        .expect("server");
    let addr = server.admin_addr().expect("admin api");
    let t = Some("s3cret");

    // auth
    assert_eq!(http(addr, "GET", "/api/status", None, "").0, 401);
    assert_eq!(http(addr, "GET", "/api/status", Some("wrong"), "").0, 401);

    // read-only endpoints
    let (code, body) = http(addr, "GET", "/api/status", t, "");
    assert_eq!(code, 200);
    let v: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(v["players"], 0);
    assert!(v["modules"].as_u64().is_some_and(|n| n > 10));
    let (code, body) = http(addr, "GET", "/api/modules", t, "");
    assert_eq!(code, 200);
    assert!(body.contains("\"admin\""));
    assert_eq!(http(addr, "GET", "/api/players", t, "").1, "[]");
    std::thread::sleep(Duration::from_millis(100));
    let (code, metrics) = http(addr, "GET", "/metrics", t, "");
    assert_eq!(code, 200);
    for want in [
        "oss_ticks_total ",
        "oss_game_busy_seconds_total ",
        "oss_tick_duration_seconds_bucket{le=\"+Inf\"} ",
        "oss_arenas 0",
        "oss_modules ",
    ] {
        assert!(metrics.contains(want), "missing {want} in\n{metrics}");
    }

    // actions
    assert_eq!(http(addr, "POST", "/api/players/77/kick", t, "").0, 404);
    assert_eq!(
        http(addr, "POST", "/api/message", t, r#"{"text":"hello"}"#).0,
        404,
        "no arenas yet"
    );
    assert_eq!(
        http(addr, "POST", "/api/message", t, r#"{"nope":1}"#).0,
        422
    );
    let (code, body) = http(addr, "POST", "/api/reload", t, "");
    assert_eq!((code, body.as_str()), (200, r#"{"files":0}"#));
    assert_eq!(http(addr, "POST", "/api/modules/freqowners", t, "").0, 400);
    assert_eq!(
        http(addr, "DELETE", "/api/modules/freqowners", t, "").0,
        204
    );
    assert!(
        !http(addr, "GET", "/api/modules", t, "")
            .1
            .contains("freqowners")
    );
    assert_eq!(http(addr, "POST", "/api/modules/freqowners", t, "").0, 204);

    // event stream
    let mut ws = ws_connect(addr, "/api/events", "s3cret");
    std::thread::sleep(Duration::from_millis(100));
    server.handle().run(|z| {
        z.fire(&PlayerAction {
            player: PlayerId(3),
            action: Action::Connect,
            arena: None,
        });
    });
    let ev: serde_json::Value = serde_json::from_str(&ws_text(&mut ws)).expect("event");
    assert_eq!(ev["type"], "login");
    assert_eq!(ev["pid"], 3);
    server.handle().run(|z| {
        z.fire(&oss_server::modules::anticheat::CheatSuspected {
            player: PlayerId(3),
            arena: oss_server::arena::ArenaId(0),
            check: oss_server::modules::anticheat::Check::Clock,
            detail: "client clock running 20.0% fast".into(),
            trust: 70,
        });
    });
    let ev: serde_json::Value = serde_json::from_str(&ws_text(&mut ws)).expect("event");
    assert_eq!(
        (
            ev["type"].as_str(),
            ev["check"].as_str(),
            ev["trust"].as_i64()
        ),
        (Some("cheat_suspected"), Some("clock"), Some(70))
    );

    drop(ws);
    assert!(server.stop().is_some());
}

/// Runs `f` on the game thread and gives its result.
fn on_zone<T: Send + 'static>(
    server: &oss_server::runtime::RunningServer,
    f: impl FnOnce(&mut oss_server::zone::Zone) -> T + Send + 'static,
) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    assert!(server.handle().run(move |z| {
        let _ = tx.send(f(z));
    }));
    rx.recv_timeout(Duration::from_secs(10))
        .expect("game thread")
}

#[test]
fn reload_announces_newly_listed_packs_to_pack_list_clients() {
    use oss_proto::c2s::{self, Login};
    use oss_proto::ext::{Capabilities, Caps, Frame, Message, Via};
    use oss_proto::wire::FixedStr;
    use oss_server::modules::{DEFAULT_MODULES, arenaman, extension, pack_archive};
    use oss_server::player::ClientKind;

    let dir = std::env::temp_dir().join(format!("oss-admin-reload-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let w = |p: &str, data: &[u8]| {
        let p = dir.join(p);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("dir");
        std::fs::write(p, data).expect("write");
    };
    w(
        "conf/global.conf",
        b"[Admin]\nListen = 127.0.0.1:0\nToken = s3cret\n[Config]\nCheckModifiedFilesInterval = 0\n",
    );
    w(
        "conf/passwd.conf",
        b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
    );
    w("arenas/(default)/arena.conf", b"");
    let server = ServerBuilder::new(&dir)
        .modules(DEFAULT_MODULES.iter().copied().chain(["extension"]))
        .bind(([127, 0, 0, 1], 0).into())
        .start()
        .expect("server");
    let addr = server.admin_addr().expect("admin api");
    let t = Some("s3cret");

    // a client granted pack_list, logged in on the game thread
    let pid = on_zone(&server, |z| {
        let p = oss_server::modules::core::new_connection(z, ClientKind::Vie, None).expect("slot");
        let mut buf = Vec::new();
        Login {
            kind: c2s::kind::LOGIN,
            flags: 0,
            name: FixedStr::new(b"list-pilot"),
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
        z.handle_packet(p, &buf);
        p
    });
    std::thread::sleep(Duration::from_millis(300));
    on_zone(&server, move |z| {
        let caps = Frame::control(Message::Caps(Caps {
            ext_protocol: 1,
            api_version: 1,
            caps: Capabilities {
                pack_list: true,
                ..Capabilities::default()
            },
            packs: Vec::new(),
        }));
        z.handle_packet(pid, &caps.encode(Via::DATAGRAM).expect("encode"));
    });
    std::thread::sleep(Duration::from_millis(300));

    // an operator lists a pack and reloads: the client is told of it
    let list = |id: &str| {
        w(
            &format!("packs/{id}-1.0.0.zip"),
            &pack_archive::build_archive(id, "1.0.0", "", &[]),
        );
        let g = std::fs::read_to_string(dir.join("conf/global.conf")).expect("global");
        let g = match g.find("[Packs]") {
            Some(_) => g.replace("Optional = ", &format!("Optional = {id} 1.0.0, ")),
            None => format!("{g}[Packs]\nOptional = {id} 1.0.0\n"),
        };
        std::fs::write(dir.join("conf/global.conf"), g).expect("global");
    };
    list("example.first-hud");
    let (code, body) = http(addr, "POST", "/api/reload", t, "");
    assert_eq!((code, body.as_str()), (200, r#"{"files":1}"#));
    assert_eq!(
        on_zone(&server, extension::announce_catalogue),
        0,
        "the reload told the client already"
    );
    // a second reload sends nothing
    let (code, body) = http(addr, "POST", "/api/reload", t, "");
    assert_eq!((code, body.as_str()), (200, r#"{"files":0}"#));
    assert_eq!(on_zone(&server, extension::announce_catalogue), 0);

    // the client could be told: a plain re-read of the config leaves a new
    // pack untold, as /api/reload would without the announce
    list("example.second-hud");
    assert_eq!(on_zone(&server, arenaman::reload_config), 1);
    assert_eq!(on_zone(&server, extension::announce_catalogue), 1);
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}
