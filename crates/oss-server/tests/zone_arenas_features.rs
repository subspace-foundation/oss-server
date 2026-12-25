//! Zone arenas and the owner feature ops (zone-link 0.25.0), through the
//! link's own `serve`: staff with `zonelink_features` install an owner
//! feature in public arena `0`, and a player who is not staff is
//! `forbidden`; both land in the zone-arena audit log with how they ended.
//! Since zone-link 0.44.0 an install in a numbered arena (`duel2`, `1`) is
//! `name_refused` before any fetch, and a staff write to public arena `1`
//! lands in the public arenas' folder even when `arenas/1/` has an
//! `arena.conf` (oss-server#583).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown;
use oss_server::modules::core as core_mod;
use oss_server::modules::zonelink::features::allowed;
use oss_server::modules::zonelink::fetch::{Fetch, FetchError, Fetching};
use oss_server::modules::zonelink::proto::Frame;
use oss_server::modules::zonelink::serve::{self, FetchWith, Game, Job, Link, Req};
use oss_server::modules::zonelink::writes::Begun;
use oss_server::net::Loopback;
use oss_server::player::ClientKind;
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};

const VECTORS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/vectors/extensions/zone-link/zone-arenas.json"
);
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/vectors/extensions/fixtures"
);

static NEXT: AtomicU64 = AtomicU64::new(0);

/// The input of the zone-arenas vector case where staff install an owner
/// feature in arena `0`: its signed bundle, the zone's keys and the
/// owners' list, so this test signs nothing of its own.
fn case() -> Value {
    let text = std::fs::read_to_string(VECTORS).expect("vectors");
    let v: Value = serde_json::from_str(&text).expect("json");
    v["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .find(|c| c["id"] == "za-sysop-feature")
        .expect("the case")["input"]
        .clone()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_str().map(str::to_owned))
        .collect()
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

/// The web: the case's bundles, by url, and how many fetches it was asked
/// for.
struct Net(BTreeMap<String, String>, Arc<AtomicUsize>);

impl Fetch for Net {
    fn fetch(&self, url: String, sources: Vec<String>) -> Fetching {
        self.1.fetch_add(1, Ordering::Relaxed);
        let got = match self.0.get(&url) {
            Some(f) if allowed(&url, &sources) => {
                Ok(std::fs::read(format!("{FIXTURES}/{f}")).expect("fixture"))
            }
            _ => Err(FetchError {
                code: "fetch_failed",
                message: String::new(),
            }),
        };
        Box::pin(async move { got })
    }
}

/// The game thread: jobs wait until the test runs them between ticks.
#[derive(Clone, Default)]
struct Queue(Arc<Mutex<Vec<Job>>>);

impl Game for Queue {
    fn run(&self, job: Job) -> bool {
        self.0.lock().expect("lock").push(job);
        true
    }
}

struct T {
    zone: Zone,
    dir: PathBuf,
    lo: Loopback,
    t: u64,
    queue: Queue,
    bindings: BTreeMap<String, String>,
    request: Value,
    fetches: Arc<AtomicUsize>,
}

impl Drop for T {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl T {
    /// A zone whose public arenas have a folder and a map of their own,
    /// with a player in arena `0`; staff `Zone Sysop` has
    /// `zonelink_zone`, `zonelink_arenas` and `zonelink_features`, `Plain
    /// Player` nothing.
    fn new() -> T {
        T::with("")
    }

    /// [`T::new`], with `extra` at the end of `global.conf`.
    fn with(extra: &str) -> T {
        let i = case();
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("zone-arenas-features-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = |p: &str, data: &[u8]| {
            let p = dir.join(p);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::fs::write(p, data).expect("write");
        };
        w(
            "conf/global.conf",
            format!(
                "[Directory]\nName = Invented Zone\n[Features]\nKeys = {}\nOwnerMay = {}\nOwnerList = {}\n{extra}",
                strings(&i["keys"]).join(", "),
                i["owner_may"].as_str().expect("owner_may"),
                strings(&i["owner_list"]).join(", "),
            )
            .as_bytes(),
        );
        w(
            "conf/groupdef.conf",
            b"[default]\ncmd_go\n[sysop]\ncmd_go\nzonelink_zone\nzonelink_arenas\nzonelink_features\n",
        );
        w("conf/staff.conf", b"[(global)]\nZone Sysop = sysop\n");
        w(
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        );
        w("arenas/(default)/arena.conf", b"[Lua]\nModules =\n");
        w(
            "arenas/(public)/arena.conf",
            b"[General]\nMap = 0.lvl\n[Lua]\nModules =\n",
        );
        w("arenas/(public)/0.lvl", &level("base_a"));
        let zone = ServerBuilder::new(&dir)
            .modules(DEFAULT_MODULES.iter().copied().chain([
                "extension",
                "packsettings",
                "features",
                "lua",
                "arenaown",
            ]))
            .build_zone()
            .expect("zone");
        let net = i["fetch"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(u, v)| {
                (
                    u.clone(),
                    v["archive_file"].as_str().expect("archive_file").to_owned(),
                )
            })
            .collect();
        let fetches = Arc::new(AtomicUsize::new(0));
        let bindings = [("b_sys", "Zone Sysop"), ("b_plain", "Plain Player")]
            .into_iter()
            .map(|(b, n)| (b.to_owned(), n.to_owned()))
            .collect();
        let mut t = T {
            zone,
            dir,
            lo: Loopback::default(),
            t: 0,
            queue: Queue::default(),
            bindings,
            request: i["request"].clone(),
            fetches: fetches.clone(),
        };
        t.zone.res.insert(FetchWith(Arc::new(Net(net, fetches))));
        t.join("Carol", "0");
        t
    }

    fn tick(&mut self) {
        let jobs: Vec<Job> = std::mem::take(&mut *self.queue.0.lock().expect("lock"));
        for j in jobs {
            j(&mut self.zone);
        }
        self.t += 1;
        self.zone.set_now(Ticks(self.t));
        oss_server::timers::run_due(&mut self.zone);
        self.lo.collect(&mut self.zone);
    }

    fn join(&mut self, name: &str, arena: &str) {
        let p = core_mod::new_connection(&mut self.zone, ClientKind::Vie, None).expect("slot");
        let mut buf = Vec::new();
        Login {
            kind: c2s::kind::LOGIN,
            flags: 0,
            name: FixedStr::new(name.as_bytes()),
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
        self.zone.handle_packet(p, &buf);
        for _ in 0..10 {
            self.tick();
        }
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: c2s::arena_type::NAMED,
            arena: FixedStr::new(arena.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        for _ in 0..30 {
            self.tick();
        }
    }

    /// Runs one op through the link's `serve`, ticking the zone until it
    /// answers: every frame, the `res` last.
    fn serve(&mut self, binding: &str, op: &str, args: Map<String, Value>) -> Vec<Value> {
        let frames: Arc<Mutex<Vec<Frame>>> = Default::default();
        let f2 = frames.clone();
        let link = Link {
            game: Arc::new(self.queue.clone()),
            scopes: vec!["read".to_owned(), "arenas".to_owned()],
            bindings: self.bindings.clone(),
            changing: Arc::new(AtomicBool::new(false)),
        };
        let req = Req {
            id: "r1".to_owned(),
            op: op.to_owned(),
            binding: binding.to_owned(),
            args,
            in_flight: 0,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("rt");
        let _guard = rt.enter();
        let mut task = Box::pin(serve::serve(
            link,
            req,
            Arc::new(move |f| f2.lock().expect("lock").push(f)),
        ));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut done = false;
        for _ in 0..3000 {
            if task.as_mut().poll(&mut cx).is_ready() {
                done = true;
                break;
            }
            self.tick();
        }
        assert!(done, "the op never answered");
        let frames = frames.lock().expect("lock");
        frames
            .iter()
            .map(|f| serde_json::to_value(f).expect("frame"))
            .collect()
    }

    /// The case's `install_arena_feature` on arena `0`, as `binding`.
    fn install(&mut self, binding: &str) -> Value {
        self.install_in(binding, "0")
    }

    /// The case's `install_arena_feature`, on arena `arena`.
    fn install_in(&mut self, binding: &str, arena: &str) -> Value {
        let mut args: Map<String, Value> =
            serde_json::from_value(self.request["args"].clone()).expect("args");
        assert_eq!(args["name"], "0");
        args.insert("name".to_owned(), arena.into());
        let frames = self.serve(binding, "install_arena_feature", args);
        let res = frames.last().expect("a res").clone();
        assert_eq!(res["type"], "res", "the res comes last: {frames:?}");
        res
    }

    fn audit(&self) -> Vec<(String, Option<String>, String, String, String)> {
        arenaown::read_zone_audit(&self.zone)
            .into_iter()
            .map(|l| (l.binding, l.player, l.op, l.arena, l.result))
            .collect()
    }
}

fn line(
    binding: &str,
    player: &str,
    op: &str,
    result: &str,
) -> (String, Option<String>, String, String, String) {
    (
        binding.to_owned(),
        Some(player.to_owned()),
        op.to_owned(),
        "0".to_owned(),
        result.to_owned(),
    )
}

#[test]
fn staff_install_a_feature_in_arena_0_and_it_is_audited_done() {
    let mut t = T::new();
    let res = t.install("b_sys");
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(res["ok"]["arena"], "0", "{res}");
    assert_eq!(res["ok"]["feature"]["id"], "example.flag-duel", "{res}");
    assert_eq!(
        t.audit(),
        [line("b_sys", "Zone Sysop", "install_arena_feature", "done")]
    );
    assert!(
        arenaown::read_zone_audit(&t.zone)
            .iter()
            .all(|l| l.time > 0)
    );
}

#[test]
fn a_player_who_is_not_staff_is_forbidden_and_it_is_audited() {
    let mut t = T::new();
    let res = t.install("b_plain");
    assert_eq!(res["error"]["code"], "forbidden", "{res}");
    // the other feature ops too
    let res = t
        .serve(
            "b_plain",
            "remove_arena_feature",
            serde_json::from_value(json!({"name": "0", "id": "example.flag-duel"})).expect("args"),
        )
        .pop()
        .expect("res");
    assert_eq!(res["error"]["code"], "forbidden", "{res}");
    assert_eq!(
        t.audit(),
        [
            line(
                "b_plain",
                "Plain Player",
                "install_arena_feature",
                "forbidden"
            ),
            line(
                "b_plain",
                "Plain Player",
                "remove_arena_feature",
                "forbidden"
            ),
        ]
    );
    assert!(
        t.zone
            .dir
            .as_ref()
            .is_some_and(|d| d.root().join(arenaown::ZONE_ARENA_LOG).is_file())
    );
}

/// `set_arena_feature_settings` on arena `0`, as `binding`, with or without
/// `dry_run`: its `res`.
fn set_settings(t: &mut T, binding: &str, dry_run: bool) -> Value {
    let mut args = json!({
        "name": "0",
        "id": "example.flag-duel",
        "settings": {"RoundSecs": "900"},
    });
    if dry_run {
        args["dry_run"] = true.into();
    }
    let args: Map<String, Value> = serde_json::from_value(args).expect("args");
    t.serve(binding, "set_arena_feature_settings", args)
        .pop()
        .expect("res")
}

/// zone-link 0.30.0: a dry run goes in no audit log, the zone-arena log
/// included, whether it is answered or refused.
#[test]
fn a_dry_run_on_arena_0_is_not_audited() {
    let mut t = T::new();
    let res = t.install("b_sys");
    assert!(res["error"].is_null(), "{res}");
    let before = t.audit();
    assert_eq!(
        before,
        [line("b_sys", "Zone Sysop", "install_arena_feature", "done")]
    );

    let res = set_settings(&mut t, "b_sys", true);
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(res["ok"]["dry_run"], true, "{res}");
    assert_eq!(
        res["ok"]["changes"],
        json!([{"key": "RoundSecs", "old": null, "new": "900"}]),
        "{res}"
    );
    let res = set_settings(&mut t, "b_plain", true);
    assert_eq!(res["error"]["code"], "forbidden", "{res}");
    assert_eq!(t.audit(), before);

    // the write itself is audited, as before
    let res = set_settings(&mut t, "b_sys", false);
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(
        t.audit()[1..],
        [line(
            "b_sys",
            "Zone Sysop",
            "set_arena_feature_settings",
            "done"
        )]
    );
}

/// zone-link 0.30.0: a dry run is not begun and not counted toward
/// `WritesPerMinute`. At one write a minute, a dry run then a write both
/// pass, and a second write is the one refused.
#[test]
fn a_dry_run_is_not_counted_toward_writes_per_minute() {
    let mut t = T::with("[Arenas]\nWritesPerMinute = 1\n");
    t.zone.res.insert(arenaown::FixedNow(1_000_000));
    let res = t.install("b_sys");
    assert!(res["error"].is_null(), "{res}");
    // the install was counted: start the minute afresh
    arenaown::set_begun(&mut t.zone, "0", Vec::new());

    let res = set_settings(&mut t, "b_sys", true);
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(arenaown::begun_times(&t.zone, "0"), Some(Vec::new()));
    let res = set_settings(&mut t, "b_sys", false);
    assert!(res["error"].is_null(), "{res}");
    let res = set_settings(&mut t, "b_sys", false);
    assert_eq!(res["error"]["code"], "limit_reached", "{res}");
    assert_eq!(res["error"]["limit"], "per_minute", "{res}");
}

/// zone-link 0.44.0, the vectors `za-feature-numbered` and
/// `za-feature-public-other`: staff with `zonelink_features` installing in a
/// zone arena whose name ends in a digit, `duel2`, or in public arena `1`,
/// are `name_refused` before anything is fetched, and nothing is installed.
/// `0` still takes the feature.
#[test]
fn an_install_in_a_numbered_arena_or_public_arena_1_is_name_refused_before_any_fetch() {
    let mut t = T::new();
    t.join("Dave", "duel2");
    t.join("Erin", "1");
    for arena in ["duel2", "1"] {
        let res = t.install_in("b_sys", arena);
        assert_eq!(res["error"]["code"], "name_refused", "{arena}: {res}");
        assert!(res["error"]["stage"].is_null(), "{arena}: {res}");
        assert_ne!(res["error"]["rolled_back"], true, "{arena}: {res}");
    }
    assert_eq!(t.fetches.load(Ordering::Relaxed), 0, "nothing fetched");
    let installed = t.dir.join("data/features/installed.json");
    assert!(
        std::fs::read_to_string(&installed).map_or(true, |s| !s.contains("example.flag-duel")),
        "nothing installed"
    );
    let res = t.install("b_sys");
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(t.fetches.load(Ordering::Relaxed), 1);
}

/// oss-server#583: the zone loads every public arena by the base name
/// `(public)`, so a staff write to public arena `1` goes to
/// `arenas/(public)/` even when `arenas/1/arena.conf` exists, which the zone
/// reads for no arena; the public arenas, `0` among them, then read it.
#[test]
fn a_write_to_public_arena_1_lands_in_the_public_folder_even_with_a_folder_of_its_own() {
    let mut t =
        T::with("[Arenas]\nOwnerWrites = settings\nOwnerSettings = Misc:GreetMessage text 40\n");
    std::fs::create_dir_all(t.dir.join("arenas/1")).expect("mkdir");
    std::fs::write(
        t.dir.join("arenas/1/arena.conf"),
        b"[General]\nMap = 0.lvl\n[Lua]\nModules =\n",
    )
    .expect("write");
    t.join("Erin", "1");
    // an owner write as the link runs it (it fetches nothing)
    let args: Map<String, Value> = serde_json::from_value(json!({
        "name": "1",
        "changes": [{"section": "misc", "key": "greetmessage", "value": "Hello publics"}],
    }))
    .expect("args");
    let scopes = ["read".to_owned(), "arenas".to_owned()];
    let (begun, _dir) = arenaown::begin_write(
        &mut t.zone,
        &t.bindings,
        &scopes,
        0,
        "w1",
        "set_arena_settings",
        "b_sys",
        &args,
    );
    let plan = match begun {
        Begun::Done(res) => panic!("refused: {}", serde_json::to_value(res).expect("res")),
        Begun::Go(plan) => plan,
    };
    let (res, events) = arenaown::finish_write(&mut t.zone, &t.bindings, &plan, Ok(None), None);
    arenaown::publish(&mut t.zone, &events);
    let res = serde_json::to_value(res).expect("res");
    assert!(res["error"].is_null(), "{res}");
    assert!(!t.dir.join("arenas/1/owner.json").exists());
    assert!(!t.dir.join("arenas/1/owner.conf").exists());
    let conf =
        std::fs::read_to_string(t.dir.join("arenas/(public)/owner.conf")).expect("owner.conf");
    assert!(conf.contains("Hello publics"), "{conf}");
    let cfg = t.zone.cfg.open_arena("(public)").expect("cfg");
    assert_eq!(cfg.get("Misc", "GreetMessage"), Some("Hello publics"));
}
