//! The zone link on a running server, against a fake site on localhost:
//! claiming from configuration, proving a stored link, answering requests
//! with the zone's own groups, and revocation.

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::routing::get;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::zonelink::proto;
use oss_server::runtime::ServerBuilder;
use serde_json::{Value, json};
use tokio::sync::mpsc;

const SECRET: &str = "1f1e1d1c1b1a191817161514131211100f0e0d0c0b0a09080706050403020100";
const LVL: &[u8] = &[0, 0, 0, 0, 1, 0, 16, 4];

fn zone_dir(tag: &str, site: &str, extra_global: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("zonelink-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let w = |p: &str, data: &[u8]| {
        let p = d.join(p);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("dir");
        std::fs::write(p, data).expect("write");
    };
    w(
        "conf/global.conf",
        format!("[ZoneLink]\nSite = {site}\n{extra_global}\n[Directory]\nName = Invented Zone\n")
            .as_bytes(),
    );
    w(
        "conf/groupdef.conf",
        b"[owner]\nzonelink_arena\n[sysop]\nzonelink_zone\nzonelink_link\n",
    );
    w(
        "conf/staff.conf",
        b"[(global)]\nZone Op = sysop\n[duel]\nArena Boss = owner\n",
    );
    w("conf/passwd.conf", b"[General]\nAllowUnknown = yes\n");
    // the zone's own settings an arena includes, with keys named for a
    // password or a token, and a section named for a secret whose key
    // isn't (oss-server#710)
    w(
        "conf/zone-shared.conf",
        b"[Relay]\nApiToken = invented-token\nPort = 5000\n\
          [Secrets]\nShown = yes\n[Misc]\nSpecPASSWD = invented\n",
    );
    w("arenas/(default)/arena.conf", b"");
    w(
        "arenas/duel/arena.conf",
        b"#include zone-shared.conf\n\
          [General]\nMap = duel.lvl\nLevelFiles = duel.lvz,+absent.lvz\n\
          [Misc]\nTeleportDelay = 250\nAdminPassword = invented\n\
          [Chat]\nBotSecret = invented\n[Modules]\nAttachModules = fg_wz\n",
    );
    w("arenas/duel/duel.lvl", LVL);
    w("arenas/duel/duel.lvz", b"invented lvz");
    w("arenas/pub/arena.conf", b"[Misc]\nGreetMessage = Hello\n");
    d
}

/// What the fake site does with one zone connection.
type Script = Box<dyn FnOnce(WebSocket, mpsc::UnboundedSender<Value>) -> BoxFut + Send>;
type BoxFut = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Starts a fake site; returns its ws:// URL and the frames it reports.
fn site(rt: &tokio::runtime::Runtime, script: Script) -> (String, mpsc::UnboundedReceiver<Value>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let script = std::sync::Arc::new(std::sync::Mutex::new(Some(script)));
    let app = Router::new().route(
        "/link/v1",
        get(move |ws: WebSocketUpgrade| {
            let script = script.clone();
            let tx = tx.clone();
            async move {
                ws.protocols(["zone-link.1"])
                    .on_upgrade(move |sock| async move {
                        let s = script.lock().expect("lock").take();
                        if let Some(s) = s {
                            s(sock, tx).await;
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
    (format!("ws://{addr}/link/v1"), rx)
}

async fn recv(ws: &mut WebSocket) -> Value {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), ws.recv()).await {
            Ok(Some(Ok(Message::Text(t)))) => {
                return serde_json::from_str(t.as_str()).expect("json");
            }
            Ok(Some(Ok(_))) => {}
            other => panic!("site: no frame ({:?})", other.is_ok()),
        }
    }
}

async fn send(ws: &mut WebSocket, v: Value) {
    ws.send(Message::Text(v.to_string().into()))
        .await
        .expect("send");
}

fn next(rt: &tokio::runtime::Runtime, rx: &mut mpsc::UnboundedReceiver<Value>) -> Value {
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), rx.recv())
            .await
            .expect("site report in time")
            .expect("site report")
    })
}

fn start(dir: &Path) -> oss_server::runtime::RunningServer {
    ServerBuilder::new(dir)
        .modules(DEFAULT_MODULES.iter().copied().chain(["zonelink"]))
        .bind(([127, 0, 0, 1], 0).into())
        .start()
        .expect("server")
}

#[test]
fn stored_link_answers_requests_with_the_zones_groups() {
    let rt = tokio::runtime::Runtime::new().expect("rt");
    let (url, mut rx) = site(
        &rt,
        Box::new(|mut ws, tx| {
            Box::pin(async move {
                let hello = recv(&mut ws).await;
                tx.send(hello).expect("report");
                let nonce = "5a".repeat(32);
                send(&mut ws, json!({"type": "challenge", "nonce": nonce})).await;
                let auth = recv(&mut ws).await;
                tx.send(auth).expect("report");
                send(&mut ws, json!({"type": "ready", "zone_id": "z_t1"})).await;
                let reqs = [
                    json!({"type":"req","id":"a","op":"list_arenas","binding":"b_boss"}),
                    json!({"type":"req","id":"b","op":"get_settings","binding":"b_boss","args":{"arena":"duel"}}),
                    json!({"type":"req","id":"c","op":"get_settings","binding":"b_boss","args":{"arena":"pub"}}),
                    json!({"type":"req","id":"d","op":"get_map","binding":"b_boss","args":{"arena":"DUEL"}}),
                    json!({"type":"req","id":"e","op":"list_files","binding":"b_op","args":{"arena":"duel"}}),
                    json!({"type":"req","id":"f","op":"zone_info","binding":"b_stranger"}),
                    json!({"type":"req","id":"g","op":"get_settings","binding":"b_op","args":{"arena":"../conf"}}),
                    json!({"type":"req","id":"h","op":"set_settings","binding":"b_op","args":{}}),
                ];
                for r in reqs {
                    send(&mut ws, r).await;
                    let res = recv(&mut ws).await;
                    tx.send(res).expect("report");
                }
            })
        }),
    );
    let dir = zone_dir("stored", &url, "");
    std::fs::create_dir_all(dir.join("data")).expect("data");
    std::fs::write(
        dir.join("data/zonelink.json"),
        json!({"site": url, "zone_id": "z_t1", "secret": SECRET,
               "bindings": {"b_boss": "Arena Boss", "b_op": "Zone Op"}})
        .to_string(),
    )
    .expect("state");
    let server = start(&dir);

    let hello = next(&rt, &mut rx);
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["zone_id"], "z_t1");
    assert_eq!(hello["software"]["name"], "oss-server");
    assert!(hello.get("claim").is_none());
    let auth = next(&rt, &mut rx);
    let secret: Vec<u8> = (0..32)
        .map(|i| u8::from_str_radix(&SECRET[i * 2..i * 2 + 2], 16).expect("hex"))
        .collect();
    assert_eq!(
        auth["proof"],
        proto::auth_proof(&secret, "z_t1", &"5a".repeat(32))
    );

    let list = next(&rt, &mut rx);
    let arenas = list["ok"]["arenas"].as_array().expect("arenas");
    let names: Vec<_> = arenas
        .iter()
        .map(|a| a["name"].as_str().expect("name"))
        .collect();
    assert_eq!(names, ["duel", "pub"], "template folders are not listed");
    assert_eq!(arenas[0]["may_edit"], true);
    assert_eq!(arenas[1]["may_edit"], false);
    assert_eq!(arenas[0]["map"]["name"], "duel.lvl");
    assert_eq!(arenas[0]["map"]["size"], LVL.len());

    let settings = next(&rt, &mut rx);
    assert_eq!(
        settings["ok"]["settings"],
        json!([
            {"section": "Misc", "key": "TeleportDelay", "value": "250"},
            {"section": "Relay", "key": "Port", "value": "5000"},
            {"section": "Secrets", "key": "Shown", "value": "yes"},
        ]),
        "General:Map, General:LevelFiles, Modules, and keys named for a \
         password, a secret or a token, are never sent"
    );
    assert_eq!(next(&rt, &mut rx)["error"]["code"], "forbidden");
    let map = next(&rt, &mut rx);
    assert_eq!(map["ok"]["arena"], "duel");
    assert_eq!(map["ok"]["map"]["data"], "AAAAAAEAEAQ=");
    let files = next(&rt, &mut rx);
    assert_eq!(files["ok"]["files"][0]["name"], "duel.lvz");
    assert_eq!(files["ok"]["files"][0]["size"], 12);
    assert_eq!(
        files["ok"]["files"][1],
        json!({"name": "absent.lvz", "size": null, "sha256": null})
    );
    assert_eq!(next(&rt, &mut rx)["error"]["code"], "unknown_binding");
    assert_eq!(next(&rt, &mut rx)["error"]["code"], "bad_request");
    assert_eq!(next(&rt, &mut rx)["error"]["code"], "unknown_op");

    server.stop();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn claim_from_config_links_then_revoke_unlinks() {
    let rt = tokio::runtime::Runtime::new().expect("rt");
    let (url, mut rx) = site(
        &rt,
        Box::new(|mut ws, tx| {
            Box::pin(async move {
                let hello = recv(&mut ws).await;
                tx.send(hello).expect("report");
                send(
                    &mut ws,
                    json!({"type": "welcome", "zone_id": "z_new", "secret": SECRET, "binding": null}),
                )
                .await;
                send(
                    &mut ws,
                    json!({"type":"req","id":"1","op":"zone_info","binding":"b_none"}),
                )
                .await;
                let res = recv(&mut ws).await;
                tx.send(res).expect("report");
                send(&mut ws, json!({"type": "revoked"})).await;
                // the zone closes and does not dial again
                let _ = tokio::time::timeout(Duration::from_secs(5), ws.recv()).await;
                tx.send(json!({"closed": true})).expect("report");
            })
        }),
    );
    let dir = zone_dir("claim", &url, "Claim = 7kq2-m9xd\n");
    let server = start(&dir);
    let hello = next(&rt, &mut rx);
    assert_eq!(hello["claim"], json!({"code": "7KQ2M9XD", "name": null}));
    assert!(hello.get("zone_id").is_none());
    let res = next(&rt, &mut rx);
    assert_eq!(res["error"]["code"], "unknown_binding");
    // the link was stored before any request was answered
    let state = dir.join("data/zonelink.json");
    assert_eq!(next(&rt, &mut rx), json!({"closed": true}));
    let mut gone = false;
    for _ in 0..50 {
        if !state.exists() {
            gone = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(gone, "revoked deletes the stored link");
    server.stop();
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(unix)]
#[test]
fn claimed_link_is_stored_privately() {
    use std::os::unix::fs::PermissionsExt;
    let rt = tokio::runtime::Runtime::new().expect("rt");
    let (url, mut rx) = site(
        &rt,
        Box::new(|mut ws, tx| {
            Box::pin(async move {
                let _ = recv(&mut ws).await;
                send(
                    &mut ws,
                    json!({"type": "welcome", "zone_id": "z_p", "secret": SECRET, "binding": null}),
                )
                .await;
                send(
                    &mut ws,
                    json!({"type":"req","id":"1","op":"zone_info","binding":"x"}),
                )
                .await;
                let res = recv(&mut ws).await;
                tx.send(res).expect("report");
            })
        }),
    );
    let dir = zone_dir("private", &url, "Claim = 7KQ2M9XD\n");
    let server = start(&dir);
    let _ = next(&rt, &mut rx);
    let state = dir.join("data/zonelink.json");
    let v: Value =
        serde_json::from_str(&std::fs::read_to_string(&state).expect("state")).expect("json");
    assert_eq!(v["zone_id"], "z_p");
    assert_eq!(v["secret"], SECRET);
    let mode = std::fs::metadata(&state)
        .expect("meta")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    server.stop();
    let _ = std::fs::remove_dir_all(dir);
}
