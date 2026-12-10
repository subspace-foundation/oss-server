//! Owner writes over a real link (zone-link 0.4.0): while an owner's file
//! is still being fetched, staff ops are answered; the write's `res` comes
//! when the fetch ends, then its `changed` event, which only a site that
//! sent `ready.arena_changes` gets.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::routing::get;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::pack_archive;
use oss_server::modules::zonelink::fetch::{Fetch, FetchError, Fetching};
use oss_server::modules::zonelink::serve::FetchWith;
use oss_server::runtime::ServerBuilder;
use serde_json::{Value, json};
use tokio::sync::mpsc;

const SECRET: &str = "1f1e1d1c1b1a191817161514131211100f0e0d0c0b0a09080706050403020100";
const MAP: &[u8] = &[0x0a, 0x40, 0x01, 0x01];
/// How long the fake fetch takes.
const SLOW: Duration = Duration::from_secs(3);

/// A fetch that takes [`SLOW`], then gives [`MAP`].
struct Slow;

impl Fetch for Slow {
    fn fetch(&self, url: String, sources: Vec<String>) -> Fetching {
        Box::pin(async move {
            if !sources.iter().any(|s| url.starts_with(s.as_str())) {
                return Err(FetchError {
                    code: "source_denied",
                    message: String::new(),
                });
            }
            tokio::time::sleep(SLOW).await;
            Ok(MAP.to_vec())
        })
    }
}

fn zone_dir(site: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("arenaown-writes-link-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let w = |p: &str, data: &[u8]| {
        let p = d.join(p);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("dir");
        std::fs::write(p, data).expect("write");
    };
    w(
        "conf/global.conf",
        format!(
            "[ZoneLink]\nSite = {site}\nScopes = read, arenas\n[Directory]\nName = Invented Zone\n[Arenas]\nMode = approve\nOwnerWrites = map\nSources = https://files.example\n"
        )
        .as_bytes(),
    );
    w(
        "conf/groupdef.conf",
        b"[default]\ncmd_go\n[sysop]\ncmd_go\nzonelink_arenas\n",
    );
    w("conf/staff.conf", b"[(global)]\nzone op = sysop\n");
    w("conf/passwd.conf", b"[General]\nAllowUnknown = yes\n");
    w("arenas/(default)/arena.conf", b"[Lua]\nModules =\n");
    w("arenas/duel/arena.conf", b"[Lua]\nModules =\n");
    w("arena-templates/default/arena.conf", b"[Lua]\nModules =\n");
    let record = |name: &str, owner: &str, state: &str| {
        json!({"name": name, "owner": owner, "state": state, "template": "default",
               "pitch": "a place of my own", "reason": null})
    };
    w(
        "data/arenas.json",
        json!({"records": [record("duel", "alice", "active"), record("racing", "bob", "requested")],
               "log": []})
        .to_string()
        .as_bytes(),
    );
    w(
        "data/zonelink.json",
        json!({"site": site, "zone_id": "z_a1", "secret": SECRET,
               "bindings": {"b_alice": "Alice", "b_op": "Zone Op"}})
        .to_string()
        .as_bytes(),
    );
    d
}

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

async fn handshake(ws: &mut WebSocket, changes: bool) {
    assert_eq!(recv(ws).await.expect("hello")["type"], "hello");
    send(ws, json!({"type": "challenge", "nonce": "5a".repeat(32)})).await;
    assert_eq!(recv(ws).await.expect("auth")["type"], "auth");
    send(
        ws,
        json!({"type": "ready", "zone_id": "z_a1", "arena_changes": changes}),
    )
    .await;
}

/// `res <id>` or `event <kind>`, and when it came after the start.
fn short(f: &Value) -> String {
    match f["type"].as_str() {
        Some("res") => format!("res {}", f["id"].as_str().unwrap_or("?")),
        Some("arena_event") => format!("event {}", f["event"]["kind"].as_str().unwrap_or("?")),
        t => format!("{t:?}"),
    }
}

/// Owner writes in flight at once: every slot of the connection.
const WRITES: usize = 8;

/// The site: [`WRITES`] owner writes, then at once a staff op; the frames
/// until every write's `res` and event; and how long the staff op's `res`
/// took.
async fn script(mut ws: WebSocket) -> (Vec<String>, Duration) {
    handshake(&mut ws, true).await;
    let start = tokio::time::Instant::now();
    for n in 0..WRITES {
        send(
            &mut ws,
            json!({"type": "req", "id": format!("w{n}"), "op": "set_arena_map", "binding": "b_alice",
                   "args": {"name": "duel", "file": "mine.lvl", "url": "https://files.example/mine.lvl",
                            "sha256": pack_archive::hex(&pack_archive::sha256(MAP)), "size": MAP.len()}}),
        )
        .await;
    }
    send(
        &mut ws,
        json!({"type": "req", "id": "s", "op": "approve_arena", "binding": "b_op",
               "args": {"name": "racing"}}),
    )
    .await;
    let mut got = Vec::new();
    let mut staff = Duration::ZERO;
    while got.iter().filter(|g| *g == "event changed").count() < WRITES {
        let f = recv(&mut ws).await.expect("frame");
        let s = short(&f);
        if s == "res s" {
            staff = start.elapsed();
            assert!(f["error"].is_null(), "{f}");
        }
        if s.starts_with("res w") {
            assert!(f["error"].is_null(), "{f}");
        }
        got.push(s);
    }
    (got, staff)
}

#[test]
fn slow_fetches_in_every_slot_hold_up_no_staff_op() {
    let rt = tokio::runtime::Runtime::new().expect("rt");
    let (tx, mut rx) = mpsc::unbounded_channel::<(Vec<String>, Duration)>();
    let count = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route(
        "/link/v1",
        get(move |ws: WebSocketUpgrade| {
            let (count, tx) = (count.clone(), tx.clone());
            async move {
                ws.protocols(["zone-link.1"])
                    .on_upgrade(move |sock| async move {
                        if count.fetch_add(1, Ordering::SeqCst) == 0 {
                            let _ = tx.send(script(sock).await);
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
    assert!(server.handle().run(|z| {
        z.res.insert(FetchWith(Arc::new(Slow)));
    }));
    let got: Mutex<Option<(Vec<String>, Duration)>> = Mutex::default();
    let r = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(60), rx.recv())
            .await
            .expect("in time")
            .expect("report")
    });
    *got.lock().expect("lock") = Some(r);
    let (frames, staff) = got.into_inner().expect("lock").expect("got");
    let at = |s: &str| frames.iter().position(|f| f == s).expect(s);
    // staff have slots of their own: neither busy nor kept waiting
    assert!(at("res s") < at("res w0"), "{frames:?}");
    assert!(staff < SLOW, "the staff op waited for the fetch: {staff:?}");
    for n in 0..WRITES {
        // each write's res comes right before its event
        let w = at(&format!("res w{n}"));
        assert_eq!(frames[w + 1], "event changed", "{frames:?}");
    }
    let owner_map = std::fs::read(dir.join("arenas/duel/owner/mine.lvl")).expect("map");
    assert_eq!(owner_map, MAP);
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}
