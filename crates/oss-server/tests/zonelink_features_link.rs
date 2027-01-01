//! The feature ops over a real link: a running server with the features
//! store, a fake site on localhost driving it as site-service relays a
//! sysop's request (the bundle's url, SHA-256 and signature filled in from
//! its catalogue), and the bundle fetched through a stand-in for the web.
//! Checks the `progress` frames before the `res`, `busy` for a second
//! change while one is in progress, and the zone_info facts.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::routing::get;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::zonelink::features::allowed;
use oss_server::modules::zonelink::fetch::{Fetch, FetchError, Fetching};
use oss_server::modules::zonelink::serve::FetchWith;
use oss_server::runtime::ServerBuilder;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

const SECRET: &str = "1f1e1d1c1b1a191817161514131211100f0e0d0c0b0a09080706050403020100";
const KEY: &str = "5e2e0aa6f5fa6cf91192bf0a45635bfbdc18ab607f28456c63e79ca7aa084601";
const URL: &str = "https://subspacefoundation.com/features/beacon-run-0.2.0.feature.zip";
const SHA: &str = "4aa3282598d58928ec879caa9dd6bdc72b127de58de2946e7fcc0b1862cea510";
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/vectors/extensions/fixtures/zone-link"
);

/// The bundle's signature, as the vectors give it.
fn signature() -> String {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/vectors/extensions/zone-link/features.json"
    ))
    .expect("vectors");
    let v: Value = serde_json::from_str(&text).expect("json");
    v["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .find_map(|c| {
            let a = &c["input"]["request"]["args"];
            (a["sha256"] == SHA)
                .then(|| a["signature"].as_str().map(str::to_owned))
                .flatten()
        })
        .expect("a signature")
}

/// The web: one bundle, from the Foundation site only; counts fetches.
struct Web(Arc<Mutex<usize>>);

impl Fetch for Web {
    fn fetch(&self, url: String, sources: Vec<String>) -> Fetching {
        *self.0.lock().expect("lock") += 1;
        let got = if !allowed(&url, &sources) {
            Err(FetchError {
                code: "source_denied",
                message: "not listed".into(),
            })
        } else if url == URL {
            Ok(std::fs::read(format!("{FIXTURES}/beacon-run-0.2.0.feature.zip")).expect("zip"))
        } else {
            Err(FetchError {
                code: "fetch_failed",
                message: "404".into(),
            })
        };
        Box::pin(async move {
            // long enough that a second request comes while this one runs
            tokio::time::sleep(Duration::from_millis(300)).await;
            got
        })
    }
}

fn level(region: &str) -> Vec<u8> {
    use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap};
    let mut tiles = RegionBitmap::new();
    for x in 100..110 {
        for y in 100..110 {
            tiles.set(x, y, true);
        }
    }
    Level {
        metadata: Some(Metadata {
            reserved: 0,
            chunks: vec![Chunk::Region(Region::new(region, &tiles))],
        }),
        ..Level::default()
    }
    .to_bytes()
}

fn zone_dir(site: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("zl-features-link-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let w = |p: &str, data: &[u8]| {
        let p = d.join(p);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("dir");
        std::fs::write(p, data).expect("write");
    };
    w(
        "conf/global.conf",
        format!(
            "[ZoneLink]\nSite = {site}\nScopes = read, features\n[Features]\nKeys = {KEY}\nOwnerMay = any\n[Directory]\nName = Invented Zone\n"
        )
        .as_bytes(),
    );
    w(
        "conf/groupdef.conf",
        b"[owner]\nzonelink_arena\nzonelink_features\n[sysop]\nzonelink_zone\nzonelink_features\n",
    );
    w(
        "conf/staff.conf",
        b"[(global)]\nZone Op = sysop\n[duel]\nArena Boss = owner\n",
    );
    w("conf/passwd.conf", b"[General]\nAllowUnknown = yes\n");
    w("arenas/(default)/arena.conf", b"[Lua]\nModules =\n");
    w(
        "arenas/duel/arena.conf",
        b"[General]\nMap = duel.lvl\n[Lua]\nModules =\n",
    );
    w("arenas/duel/duel.lvl", &level("goal_a"));
    w(
        "data/zonelink.json",
        json!({"site": site, "zone_id": "z_f1", "secret": SECRET,
               "bindings": {"b_op": "Zone Op", "b_boss": "Arena Boss"}})
        .to_string()
        .as_bytes(),
    );
    d
}

async fn recv(ws: &mut WebSocket) -> Value {
    loop {
        match tokio::time::timeout(Duration::from_secs(20), ws.recv()).await {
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

/// Reads frames until the `res` of each of `ids`; gives every frame.
async fn until_answered(ws: &mut WebSocket, ids: &[&str]) -> Vec<Value> {
    let mut got = Vec::new();
    let mut left: Vec<&str> = ids.to_vec();
    while !left.is_empty() {
        let f = recv(ws).await;
        if f["type"] == "res" {
            left.retain(|i| f["id"] != *i);
        }
        got.push(f);
    }
    got
}

type Script = Box<dyn FnOnce(WebSocket, mpsc::UnboundedSender<Vec<Value>>) -> BoxFut + Send>;
type BoxFut = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

#[test]
fn a_sysop_installs_a_bundle_through_the_link() {
    let rt = tokio::runtime::Runtime::new().expect("rt");
    let (go_tx, go_rx) = oneshot::channel::<()>();
    let install = json!({"type": "req", "id": "i1", "op": "install_feature", "binding": "b_op",
        "args": {"id": "example.beacon-run", "version": "0.2.0", "url": URL, "sha256": SHA,
                 "signature": signature(), "scope": "arena", "arenas": ["duel"],
                 "settings": {"Goal": "goal_a", "RoundSecs": "240"}}});
    let script: Script = Box::new(move |mut ws, tx| {
        Box::pin(async move {
            assert_eq!(recv(&mut ws).await["type"], "hello");
            send(
                &mut ws,
                json!({"type": "challenge", "nonce": "5a".repeat(32)}),
            )
            .await;
            assert_eq!(recv(&mut ws).await["type"], "auth");
            send(&mut ws, json!({"type": "ready", "zone_id": "z_f1"})).await;
            let _ = go_rx.await;
            // an arena owner may not, whatever OwnerMay says
            let mut owner = install.clone();
            owner["id"] = "o1".into();
            owner["binding"] = "b_boss".into();
            send(&mut ws, owner).await;
            tx.send(until_answered(&mut ws, &["o1"]).await)
                .expect("report");
            // two changes at once: the second is busy
            send(&mut ws, install.clone()).await;
            let mut again = install.clone();
            again["id"] = "i2".into();
            send(&mut ws, again).await;
            tx.send(until_answered(&mut ws, &["i1", "i2"]).await)
                .expect("report");
            for r in [
                json!({"type": "req", "id": "l1", "op": "list_features", "binding": "b_op"}),
                json!({"type": "req", "id": "z1", "op": "zone_info", "binding": "b_op"}),
                json!({"type": "req", "id": "r1", "op": "remove_feature", "binding": "b_op",
                       "args": {"id": "example.beacon-run"}}),
            ] {
                let id = r["id"].as_str().expect("id").to_owned();
                send(&mut ws, r).await;
                tx.send(until_answered(&mut ws, &[&id]).await)
                    .expect("report");
            }
        })
    });
    let (tx, mut rx) = mpsc::unbounded_channel();
    let script = Arc::new(Mutex::new(Some(script)));
    let app = Router::new().route(
        "/link/v1",
        get(move |ws: WebSocketUpgrade| {
            let (script, tx) = (script.clone(), tx.clone());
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
    let dir = zone_dir(&format!("ws://{addr}/link/v1"));
    let server = ServerBuilder::new(&dir)
        .modules(DEFAULT_MODULES.iter().copied().chain([
            "extension",
            "features",
            "lua",
            "zonelink",
        ]))
        .bind(([127, 0, 0, 1], 0).into())
        .start()
        .expect("server");
    let fetches = Arc::new(Mutex::new(0));
    let (set_tx, set_rx) = std::sync::mpsc::channel();
    let web = Web(fetches.clone());
    assert!(server.handle().run(move |z| {
        z.res.insert(FetchWith(Arc::new(web)));
        let _ = set_tx.send(());
    }));
    set_rx.recv_timeout(Duration::from_secs(10)).expect("set");
    go_tx.send(()).expect("go");
    let next = |rx: &mut mpsc::UnboundedReceiver<Vec<Value>>| {
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(30), rx.recv())
                .await
                .expect("in time")
                .expect("report")
        })
    };

    let owner = next(&mut rx);
    assert_eq!(
        owner.len(),
        1,
        "no progress for a refused request: {owner:?}"
    );
    assert_eq!(owner[0]["error"]["code"], "forbidden");
    assert_eq!(owner[0]["error"]["stage"], Value::Null);
    assert_eq!(owner[0]["error"]["rolled_back"], false);

    let both = next(&mut rx);
    let of = |id: &str| -> Vec<&Value> { both.iter().filter(|f| f["id"] == id).collect() };
    // the two are answered on their own tasks: either may be first
    let (won, lost) = if of("i1").len() > 1 {
        ("i1", "i2")
    } else {
        ("i2", "i1")
    };
    let busy = of(lost);
    assert_eq!(busy.len(), 1, "{both:?}");
    assert_eq!(busy[0]["error"]["code"], "busy");
    assert_eq!(busy[0]["error"]["stage"], Value::Null);
    let stages: Vec<&str> = of(won)
        .iter()
        .filter(|f| f["type"] == "progress")
        .map(|f| f["stage"].as_str().expect("stage"))
        .collect();
    assert_eq!(stages, ["fetching", "checking", "installing", "starting"]);
    let res = of(won).into_iter().last().expect("res");
    assert_eq!(res["type"], "res", "the res comes last");
    let feature = &res["ok"]["feature"];
    assert_eq!(feature["id"], "example.beacon-run");
    assert_eq!(
        feature["settings"],
        json!({"duel": {"Goal": "goal_a", "RoundSecs": "240"}})
    );
    assert_eq!(
        *fetches.lock().expect("lock"),
        1,
        "the busy request fetched nothing"
    );

    let list = next(&mut rx);
    assert_eq!(list[0]["ok"]["blocked"], false);
    assert_eq!(list[0]["ok"]["features"][0]["sha256"], SHA);

    let info = next(&mut rx);
    let info = &info[0]["ok"];
    // the 44 ops of zone-link 0.23.0 other than the bot ops, 0.27.0's seven
    // owner script ops, 0.28.0's my_rights, 0.29.0's
    // set_arena_feature_graphics, 0.32.0's two timer ops and 0.41.0's
    // arena_zone_packs and set_arena_zone_pack (this zone has no
    // set_arena_npc_pack)
    assert_eq!(info["ops"].as_array().map(Vec::len), Some(57));
    assert!(
        info["ops"]
            .as_array()
            .is_some_and(|o| o.contains(&json!("set_arena_feature_graphics"))),
        "{info}"
    );
    assert!(info["server_api"].is_string(), "{info}");
    assert_eq!(info["capabilities"]["ledger"], 1, "{info}");
    assert_eq!(
        info["modules"]["beacon_run"], "example.beacon-run",
        "{info}"
    );

    let removed = next(&mut rx);
    assert_eq!(
        removed[0]["ok"],
        json!({"removed": "example.beacon-run", "data_deleted": false})
    );
    // the zone's own audit log names who asked
    let audit = std::fs::read_to_string(dir.join("data/features.log")).expect("audit");
    let lines: Vec<Value> = audit
        .lines()
        .map(|l| serde_json::from_str(l).expect("line"))
        .collect();
    let ops: Vec<(&str, &str, &str)> = lines
        .iter()
        .map(|l| {
            (
                l["op"].as_str().unwrap_or(""),
                l["player"].as_str().unwrap_or(""),
                l["result"].as_str().unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        ops,
        [
            ("install_feature", "Zone Op", "done"),
            ("remove_feature", "Zone Op", "done")
        ],
        "refusals before the stages (forbidden, busy) are not logged"
    );
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}
