//! Owned arenas over a real link (zone-link 0.3.1): a running server and a
//! fake site on localhost. The `res` comes before its `arena_event` frames;
//! a site that reconnects with `ready.arena_after` is caught up with
//! exactly the events it missed, before any other frame; a site without
//! `arena_after` gets no catch-up; and a malformed `arena_after` ends the
//! connection.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::routing::get;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::runtime::ServerBuilder;
use serde_json::{Value, json};
use tokio::sync::mpsc;

const SECRET: &str = "1f1e1d1c1b1a191817161514131211100f0e0d0c0b0a09080706050403020100";

fn zone_dir(site: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("arenaown-link-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let w = |p: &str, data: &[u8]| {
        let p = d.join(p);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("dir");
        std::fs::write(p, data).expect("write");
    };
    w(
        "conf/global.conf",
        format!(
            "[ZoneLink]\nSite = {site}\nScopes = read, arenas\n[Directory]\nName = Invented Zone\n"
        )
        .as_bytes(),
    );
    w("conf/groupdef.conf", b"[default]\ncmd_go\n");
    w("conf/passwd.conf", b"[General]\nAllowUnknown = yes\n");
    w("arenas/(default)/arena.conf", b"[Lua]\nModules =\n");
    w("arena-templates/default/arena.conf", b"[Lua]\nModules =\n");
    w(
        "data/zonelink.json",
        json!({"site": site, "zone_id": "z_a1", "secret": SECRET,
               "bindings": {"b_alice": "Alice", "b_bob": "Bob"}})
        .to_string()
        .as_bytes(),
    );
    d
}

/// The next frame, or `None` when the zone closes the connection.
async fn recv(ws: &mut WebSocket) -> Option<Value> {
    loop {
        match tokio::time::timeout(Duration::from_secs(20), ws.recv()).await {
            Ok(Some(Ok(Message::Text(t)))) => {
                return Some(serde_json::from_str(t.as_str()).expect("json"));
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => return None,
            Ok(Some(Ok(_))) => {}
            Err(_) => panic!("site: no frame in time"),
        }
    }
}

async fn send(ws: &mut WebSocket, v: Value) {
    ws.send(Message::Text(v.to_string().into()))
        .await
        .expect("send");
}

/// The handshake, then `ready` with `after` (a JSON value, or none).
async fn handshake(ws: &mut WebSocket, after: Option<Value>) {
    assert_eq!(recv(ws).await.expect("hello")["type"], "hello");
    send(ws, json!({"type": "challenge", "nonce": "5a".repeat(32)})).await;
    assert_eq!(recv(ws).await.expect("auth")["type"], "auth");
    let mut ready = json!({"type": "ready", "zone_id": "z_a1"});
    if let Some(a) = after {
        ready["arena_after"] = a;
    }
    send(ws, ready).await;
}

/// What a frame is, in short: `res <id>` or `event <seq>`.
fn short(f: &Value) -> String {
    match f["type"].as_str() {
        Some("res") => format!("res {}", f["id"].as_str().unwrap_or("?")),
        Some("arena_event") => format!("event {}", f["event"]["seq"]),
        t => format!("{t:?}"),
    }
}

async fn take(ws: &mut WebSocket, n: usize) -> Vec<String> {
    let mut out = Vec::new();
    for _ in 0..n {
        out.push(short(&recv(ws).await.expect("frame")));
    }
    out
}

fn request(id: &str, binding: &str, name: &str) -> Value {
    json!({"type": "req", "id": id, "op": "request_arena", "binding": binding,
           "args": {"name": name, "pitch": "a place of my own"}})
}

async fn script(n: usize, mut ws: WebSocket) -> Vec<String> {
    match n {
        // a site with nothing yet: no arena_after, so no catch-up
        0 => {
            handshake(&mut ws, None).await;
            send(&mut ws, request("a", "b_alice", "duel")).await;
            let mut got = take(&mut ws, 4).await;
            send(&mut ws, request("b", "b_bob", "racing")).await;
            got.extend(take(&mut ws, 4).await);
            got
        }
        // it had 1..=4 when the link dropped
        1 => {
            handshake(&mut ws, Some(json!(4))).await;
            send(
                &mut ws,
                json!({"type": "req", "id": "z", "op": "zone_info", "binding": "b_alice"}),
            )
            .await;
            take(&mut ws, 3).await
        }
        // a malformed arena_after: the zone drops the connection
        2 => {
            handshake(&mut ws, Some(json!(4.0))).await;
            match recv(&mut ws).await {
                None => vec!["closed".into()],
                Some(f) => vec![short(&f)],
            }
        }
        // up to date: nothing until it asks
        _ => {
            handshake(&mut ws, Some(json!(6))).await;
            send(
                &mut ws,
                json!({"type": "req", "id": "s", "op": "arena_status", "binding": "b_bob",
                       "args": {"name": "racing"}}),
            )
            .await;
            take(&mut ws, 1).await
        }
    }
}

#[test]
fn a_site_is_caught_up_after_a_reconnect() {
    let rt = tokio::runtime::Runtime::new().expect("rt");
    let (tx, mut rx) = mpsc::unbounded_channel::<(usize, Vec<String>)>();
    let count = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route(
        "/link/v1",
        get(move |ws: WebSocketUpgrade| {
            let (count, tx) = (count.clone(), tx.clone());
            async move {
                ws.protocols(["zone-link.1"])
                    .on_upgrade(move |sock| async move {
                        let n = count.fetch_add(1, Ordering::SeqCst);
                        if n < 4 {
                            let got = script(n, sock).await;
                            let _ = tx.send((n, got));
                        }
                    })
            }
        }),
    );
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    rt.spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let dir = zone_dir(&format!("ws://{addr}/link/v1"));
    let server = ServerBuilder::new(&dir)
        .modules(
            DEFAULT_MODULES
                .iter()
                .copied()
                .chain(["arenaown", "zonelink"]),
        )
        .bind(([127, 0, 0, 1], 0).into())
        .start()
        .expect("server");
    let got: Mutex<Vec<(usize, Vec<String>)>> = Mutex::default();
    for _ in 0..4 {
        let r = rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(60), rx.recv())
                .await
                .expect("in time")
                .expect("report")
        });
        got.lock().expect("lock").push(r);
    }
    let got = got.into_inner().expect("lock");
    let of = |n: usize| -> Vec<&str> {
        got.iter()
            .find(|(k, _)| *k == n)
            .map(|(_, v)| v.iter().map(String::as_str).collect())
            .expect("connection")
    };
    assert_eq!(
        of(0),
        [
            "res a", "event 1", "event 2", "event 3", "res b", "event 4", "event 5", "event 6"
        ],
        "each res before its events, and no catch-up without arena_after"
    );
    assert_eq!(
        of(1),
        ["event 5", "event 6", "res z"],
        "exactly the missed events, before any other frame"
    );
    assert_eq!(of(2), ["closed"]);
    assert_eq!(of(3), ["res s"]);
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}
