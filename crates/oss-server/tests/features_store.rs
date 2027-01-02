//! The features store in a zone: installing, updating, configuring and
//! removing bundles; refusing bad ones before anything changes; rolling
//! back a failed start byte-for-byte; the journal at start; `blocked`; the
//! audit log; and `?features`.
//!
//! Most tests say whether a module started through a fake
//! [`ModuleStatus`], so they can fail a start at will; `?luastatus` shows
//! what actually runs. The `real_host` tests use the Lua host's own
//! `module_state`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, Via};
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::features::ops::{
    self, Bundle, Configure, Install, OpError, Remove, Scope, Update, Who,
};
use oss_server::modules::features::{
    ModuleState, ModuleStatus, NativeCapabilities, StatusSource, store,
};
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use ring::signature::{Ed25519KeyPair, KeyPair};

const SEED: [u8; 32] = [7; 32];
const ID: &str = "example.beacon-run";
const MODULE: &str = "beacon_run";
const PACK: &str = "example.beacon-hud";

fn key() -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&SEED).expect("seed")
}

/// Signs `zip` as the feature bundle signature file does.
fn sign(zip: &[u8]) -> String {
    let h = pack_archive::hex(&pack_archive::sha256(zip));
    let sig = key().sign(format!("feature-bundle/1 sign\n{h}\n").as_bytes());
    format!(
        "feature-bundle-signature 1\nkey {}\nsig {}\n",
        pack_archive::hex(key().public_key().as_ref()),
        sig.as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}

/// What a test bundle has.
struct Spec<'a> {
    version: &'a str,
    main: &'a str,
    settings: &'a str,
    migrate: &'a str,
    requires_server: &'a str,
    /// More `[uses]` lines.
    uses: &'a str,
    pack: bool,
    pack_id: &'a str,
    /// Has a module; without one (and with a pack) it is a pack-only bundle.
    module: bool,
    /// More pack manifest lines (`[[layout]]`).
    pack_extra: &'a str,
    /// More `feature.toml` lines, at its end (`[pack_settings]`).
    feature_extra: &'a str,
    /// The module's id in `server/module.toml`.
    module_id: &'a str,
}

impl Default for Spec<'_> {
    fn default() -> Self {
        Self {
            version: "0.1.0",
            main: "on('player.enter', function(p) server.message(p.pid, 'beacon ' .. tostring(settings.RoundSecs)) end)",
            settings: "[[setting]]\nkey = \"RoundSecs\"\ntype = \"int\"\nlabel = \"Round\"\ndefault = 300\nmin = 10\nmax = 3600\n",
            migrate: "",
            requires_server: "",
            uses: "",
            pack: false,
            pack_id: PACK,
            module: true,
            pack_extra: "",
            feature_extra: "",
            module_id: MODULE,
        }
    }
}

fn pack_zip(version: &str) -> Vec<u8> {
    pack_archive::build_archive(PACK, version, "", &[])
}

/// A signed bundle.
fn bundle(s: &Spec<'_>) -> Bundle {
    let pack = s
        .pack
        .then(|| pack_archive::build_archive(s.pack_id, s.version, s.pack_extra, &[]));
    let pack_line = pack.as_ref().map_or(String::new(), |z| {
        format!(
            "pack = {{ id = \"{}\", version = \"{}\", sha256 = \"{}\" }}\n",
            s.pack_id,
            s.version,
            pack_archive::hex(&pack_archive::sha256(z))
        )
    });
    let mut feature = if s.module {
        format!(
            "id = \"{ID}\"\nversion = \"{v}\"\nname = \"Beacon run\"\nsummary = \"Carry the beacon.\"\nlicense = \"MIT\"\nmodule = \"server/\"\n{pack_line}\n[requires]\nserver_api = \">=0.4\"\n{rs}\n[uses]\nstore = \"module\"\n{uses}\n{mig}",
            v = s.version,
            uses = s.uses,
            rs = s.requires_server,
            mig = s.migrate,
        )
    } else {
        format!(
            "id = \"{ID}\"\nversion = \"{v}\"\nname = \"Beacon run\"\nsummary = \"Carry the beacon.\"\nlicense = \"MIT\"\n{pack_line}",
            v = s.version,
        )
    };
    feature.push_str(&format!("\n{}", s.feature_extra));
    let module = format!(
        "id = \"{}\"\nname = \"Beacon run\"\nversion = \"{}\"\napi = \"0.4.0\"\nsummary = \"Carry the beacon.\"\n\n{}",
        s.module_id, s.version, s.settings
    );
    let pack_path = format!("pack/{}-{}.zip", s.pack_id, s.version);
    let mut files: Vec<(&str, &[u8])> = vec![("feature.toml", feature.as_bytes())];
    if s.module {
        files.extend([
            ("server/module.toml", module.as_bytes()),
            ("server/main.lua", s.main.as_bytes()),
            ("server/scripts/util.lua", b"return {}".as_slice()),
        ]);
    }
    if let Some(z) = &pack {
        files.push((&pack_path, z));
    }
    let zip = pack_archive::stored_zip(&files);
    Bundle {
        sha256: pack_archive::hex(&pack_archive::sha256(&zip)),
        signature: sign(&zip),
        bytes: zip,
    }
}

fn install_req(b: Bundle, version: &str) -> Install {
    Install {
        id: ID.into(),
        version: version.into(),
        bundle: b,
        scope: Scope::Arenas(vec!["turf".into()]),
        settings: BTreeMap::from([("RoundSecs".into(), "240".into())]),
        pack_required: false,
    }
}

// ---- the zone ----------------------------------------------------------------

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);

const ARENA_CONF: &str = "[General]\nMap = turf.lvl\n[Lua]\nModules = greet\n";

fn temp_zone() -> TempDir {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-features-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let public = pack_archive::hex(key().public_key().as_ref());
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            format!("[Chat]\nMessageReliable = 1\n[Features]\nKeys = {}\n", public.to_uppercase()).into_bytes(),
        ),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_go = 1\ncmd_luastatus = 1\ncmd_features = 1\n[mod]\nzonelink_features\ncmd_go = 1\ncmd_luastatus = 1\ncmd_features = 1\n[sysop]\nzonelink_features\nfeatures_unblock\ncmd_go = 1\ncmd_luastatus = 1\ncmd_features = 1\n".to_vec(),
        ),
        ("conf/staff.conf".into(), b"[(global)]\nzone-op = sysop\nzone-mod = mod\n".to_vec()),
        ("arenas/(default)/arena.conf".into(), b"[Lua]\nModules =\n".to_vec()),
        ("arenas/turf/arena.conf".into(), ARENA_CONF.as_bytes().to_vec()),
        ("lua/greet/main.lua".into(), b"on('player.enter', function(p) server.message(p.pid, 'greet') end)".to_vec()),
    ];
    for (path, data) in files {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    TempDir(dir)
}

/// Every file under `dir` but the audit log, by path.
fn tree(dir: &Path) -> BTreeMap<String, String> {
    let mut t = store::read_tree(dir).expect("tree");
    t.remove("data/features.log");
    // other modules' databases
    t.retain(|k, _| !k.contains(".db"));
    t.into_iter()
        .map(|(k, v)| (k, String::from_utf8_lossy(&v).into_owned()))
        .collect()
}

/// What the fake says about every module.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Says {
    Running,
    /// Running, with an error from long ago.
    Stale,
    /// Running, with a new error (a reload that failed keeps the old version).
    Errored,
    Failed,
    Nothing,
}

/// Answers in turn; the last answer repeats.
struct Fake(Arc<Mutex<Vec<Says>>>);

impl ModuleStatus for Fake {
    fn state(&self, _zone: &Zone, _arena: ArenaId, _module: &str) -> Option<ModuleState> {
        let says = {
            let mut q = self.0.lock().expect("lock");
            if q.len() > 1 { q.remove(0) } else { q[0] }
        };
        match says {
            Says::Running => Some(ModuleState {
                running: true,
                last_error: None,
            }),
            Says::Stale => Some(ModuleState {
                running: true,
                last_error: Some("main.lua:9: an old handler error".into()),
            }),
            Says::Errored => Some(ModuleState {
                running: true,
                last_error: Some("main.lua:2: the new version's error".into()),
            }),
            Says::Failed => Some(ModuleState {
                running: false,
                last_error: Some("main.lua:1: boom".into()),
            }),
            Says::Nothing => None,
        }
    }
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    says: Arc<Mutex<Vec<Says>>>,
}

type Slot<T> = Arc<Mutex<Option<Result<T, OpError>>>>;

fn slot<T: Send + 'static>() -> (Slot<T>, ops::Done<T>) {
    let s: Slot<T> = Arc::new(Mutex::new(None));
    let s2 = s.clone();
    (
        s,
        Box::new(move |_z, r| *s2.lock().expect("lock") = Some(r)),
    )
}

fn take<T>(s: &Slot<T>) -> Option<Result<T, OpError>> {
    s.lock().expect("lock").take()
}

impl H {
    fn new(dir: &TempDir) -> Self {
        Self::with_status(dir, true)
    }

    fn with_status(dir: &TempDir, status: bool) -> Self {
        Self::build(dir, status, &[])
    }

    fn build(dir: &TempDir, status: bool, more: &[&'static str]) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "features", "lua"]);
        modules.extend(more);
        let mut zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        let says = Arc::new(Mutex::new(vec![Says::Running]));
        if status {
            zone.res.insert(StatusSource(Arc::new(Fake(says.clone()))));
        }
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            says,
        }
    }

    fn says(&self, s: Says) {
        self.says_in_turn(&[s]);
    }

    fn says_in_turn(&self, s: &[Says]) {
        *self.says.lock().expect("lock") = s.to_vec();
    }

    fn tick(&mut self, n: u64) {
        for _ in 0..n {
            self.t += 1;
            self.zone.set_now(Ticks(self.t));
            oss_server::timers::run_due(&mut self.zone);
            self.lo.collect(&mut self.zone);
        }
    }

    fn join(&mut self, name: &str, arena: &str) -> PlayerId {
        self.join_as(name, arena, false)
    }

    /// Joins `arena`; with `ext`, after the extension handshake.
    fn join_as(&mut self, name: &str, arena: &str, ext: bool) -> PlayerId {
        self.join_with(name, arena, ext.then(Capabilities::default))
    }

    /// Joins `arena`; with `caps`, after the extension handshake offering
    /// them.
    fn join_with(&mut self, name: &str, arena: &str, caps: Option<Capabilities>) -> PlayerId {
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
        self.tick(10);
        if let Some(caps) = caps {
            let caps = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps,
                packs: Vec::new(),
            }));
            self.zone
                .handle_packet(p, &caps.encode(Via::DATAGRAM).expect("encode"));
            self.tick(2);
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
        self.tick(20);
        p
    }

    fn chat(&mut self, p: PlayerId, text: &str) -> Vec<String> {
        self.texts(p);
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
        self.texts(p)
    }

    fn texts(&mut self, p: PlayerId) -> Vec<String> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
            .map(|(d, _)| {
                String::from_utf8_lossy(&S2CChat::decode(&d).expect("chat").0.text).into_owned()
            })
            .collect()
    }

    /// Whether the zone serves `zip` to `p` when asked for it.
    fn serves(&mut self, p: PlayerId, zip: &[u8]) -> bool {
        self.lo.take(p);
        let f = Frame::control(Message::PackWant {
            sha256: pack_archive::sha256(zip),
        });
        self.zone
            .handle_packet(p, &f.encode(Via::DATAGRAM).expect("encode"));
        self.tick(2);
        let got = self.lo.take(p);
        let refused = got.iter().any(|(d, _)| {
            d.first() == Some(&ext::TYPE)
                && Frame::decode(d, Via::DATAGRAM)
                    .is_ok_and(|f| matches!(f.message, Message::PackUnavailable { .. }))
        });
        !got.is_empty() && !refused
    }

    fn install(&mut self, req: Install) -> Result<store::Record, OpError> {
        let (s, done) = slot();
        ops::install(&mut self.zone, Who::default(), req, done);
        self.wait(&s)
    }

    fn update(&mut self, req: Update) -> Result<store::Record, OpError> {
        let (s, done) = slot();
        ops::update(&mut self.zone, Who::default(), req, done);
        self.wait(&s).map(|(r, _)| r)
    }

    fn remove(&mut self, req: Remove) -> Result<bool, OpError> {
        let (s, done) = slot();
        ops::remove(&mut self.zone, Who::default(), req, done);
        self.wait(&s)
    }

    /// Ticks until the op answers (at most 15 seconds).
    fn wait<T>(&mut self, s: &Slot<T>) -> Result<T, OpError> {
        for _ in 0..1500 {
            if let Some(r) = take(s) {
                return r;
            }
            self.tick(1);
        }
        panic!("the op never answered");
    }
}

fn audit(dir: &TempDir) -> Vec<store::AuditLine> {
    store::read_audit(&store::Paths {
        root: dir.0.clone(),
        lua_dir: dir.0.join("lua"),
        pack_dir: dir.0.join("packs"),
    })
}

fn read(dir: &TempDir, path: &str) -> String {
    std::fs::read_to_string(dir.0.join(path)).unwrap_or_default()
}

// ---- tests -------------------------------------------------------------------

#[test]
fn a_good_bundle_installs_into_one_arena_and_runs_without_a_restart() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("zone-op", "turf");
    let before = h.chat(p, "?luastatus");
    assert!(!before.iter().any(|t| t.starts_with(MODULE)), "{before:?}");
    let r = h
        .install(install_req(
            bundle(&Spec {
                pack: true,
                ..Spec::default()
            }),
            "0.1.0",
        ))
        .expect("installed");
    assert_eq!(r.module.as_deref(), Some(MODULE));
    let status = h.chat(p, "?luastatus");
    assert!(
        status
            .iter()
            .any(|t| t == &format!("{MODULE} [no pack]: running")),
        "{status:?}"
    );
    assert!(
        status.iter().any(|t| t.starts_with("greet")),
        "the arena's own module still runs: {status:?}"
    );
    // the source of truth, the live copy derived from it, and the config
    assert!(
        dir.0
            .join(format!("features/{ID}/0.1.0/feature.toml"))
            .is_file()
    );
    assert_eq!(
        read(&dir, &format!("lua/{MODULE}/main.lua")),
        read(&dir, &format!("features/{ID}/0.1.0/server/main.lua"))
    );
    let arena = read(&dir, "arenas/turf/arena.conf");
    assert!(arena.starts_with(ARENA_CONF), "{arena}");
    assert!(
        arena.contains("Lua:Modules = greet beacon_run\n"),
        "{arena}"
    );
    assert!(arena.contains("beacon_run:RoundSecs = 240\n"), "{arena}");
    assert!(
        arena.contains(&format!("Packs:Optional = {PACK} 0.1.0\n")),
        "{arena}"
    );
    assert!(read(&dir, "conf/global.conf").contains(&format!("Packs:Optional = {PACK} 0.1.0\n")));
    assert!(dir.0.join(format!("packs/{PACK}-0.1.0.zip")).is_file());
    assert!(!dir.0.join("data/features/journal.json").exists());
    // the default arena is untouched
    assert_eq!(
        read(&dir, "arenas/(default)/arena.conf"),
        "[Lua]\nModules =\n"
    );
    // a new player hears the module, with its setting
    let q = h.join("player-two", "turf");
    let heard = h.texts(q);
    assert!(heard.iter().any(|t| t == "beacon 240"), "{heard:?}");
    let lines = audit(&dir);
    assert_eq!(lines.len(), 1);
    assert_eq!(
        (lines[0].op.as_str(), lines[0].result.as_str()),
        ("install_feature", "done")
    );
    assert_eq!(lines[0].to.as_deref(), Some("0.1.0"));
}

#[test]
fn a_syntax_error_is_refused_before_anything_changes_naming_file_and_line() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let before = tree(&dir.0);
    let b = bundle(&Spec {
        main: "local x = 1\non('player.enter', function(p)\n  server.message(p.pid, 'x'\nend)\n",
        ..Spec::default()
    });
    let e = h.install(install_req(b, "0.1.0")).expect_err("refused");
    assert_eq!(
        (e.code, e.stage, e.rolled_back),
        ("load_failed", Some("checking"), false),
        "{e:?}"
    );
    assert_eq!(e.detail.arena.as_deref(), Some("turf"));
    assert!(e.message.contains("server/main.lua:4:"), "{}", e.message);
    assert_eq!(tree(&dir.0), before, "nothing changed but the audit log");
    let lines = audit(&dir);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].result, "load_failed");
}

#[test]
fn a_failed_start_is_rolled_back_byte_for_byte() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("zone-op", "turf");
    let before = tree(&dir.0);
    h.says(Says::Failed);
    let e = h
        .install(install_req(
            bundle(&Spec {
                pack: true,
                ..Spec::default()
            }),
            "0.1.0",
        ))
        .expect_err("rolled back");
    assert_eq!(
        (e.code, e.stage, e.rolled_back),
        ("start_failed", Some("starting"), true),
        "{e:?}"
    );
    assert_eq!(e.detail.arena.as_deref(), Some("turf"));
    assert!(e.message.contains("boom"), "{}", e.message);
    assert_eq!(
        tree(&dir.0),
        before,
        "config, folders and pack folder as before"
    );
    let status = h.chat(p, "?luastatus");
    assert!(status.iter().any(|t| t.starts_with("greet")), "{status:?}");
    assert!(!status.iter().any(|t| t.starts_with(MODULE)), "{status:?}");
    assert_eq!(
        audit(&dir).last().map(|l| l.result.clone()).as_deref(),
        Some("start_failed")
    );
}

#[test]
fn no_answer_in_ten_seconds_is_a_failed_start() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    h.join("zone-op", "turf");
    let before = tree(&dir.0);
    h.says(Says::Nothing);
    let t0 = h.t;
    let e = h
        .install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect_err("rolled back");
    assert_eq!((e.code, e.rolled_back), ("start_failed", true), "{e:?}");
    assert!(e.message.contains("10 seconds"), "{}", e.message);
    assert!(
        h.t - t0 >= ops::START_WAIT_TICKS,
        "waited {} ticks",
        h.t - t0
    );
    assert_eq!(tree(&dir.0), before);
}

#[test]
fn without_a_module_status_a_running_arena_install_is_refused_and_rolled_back() {
    let dir = temp_zone();
    let mut h = H::with_status(&dir, false);
    h.zone.res.remove::<StatusSource>();
    h.join("zone-op", "turf");
    let before = tree(&dir.0);
    let e = h
        .install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect_err("refused");
    assert_eq!((e.code, e.rolled_back), ("start_failed", true), "{e:?}");
    assert!(e.message.contains("no module status"), "{}", e.message);
    assert_eq!(tree(&dir.0), before);
}

#[test]
fn a_missing_capability_is_unmet_with_the_spec_code() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let before = tree(&dir.0);
    // the Lua host offers ledger 1, not 2
    let b = bundle(&Spec {
        requires_server: "server = [\"ledger>=2\"]",
        ..Spec::default()
    });
    let e = h
        .install(install_req(b.clone(), "0.1.0"))
        .expect_err("unmet");
    assert_eq!((e.code, e.stage), ("unmet", Some("checking")));
    assert_eq!(e.detail.unmet.len(), 1);
    assert_eq!(
        (
            e.detail.unmet[0].kind,
            e.detail.unmet[0].need.as_str(),
            e.detail.unmet[0].have.as_deref()
        ),
        ("capability", "ledger>=2", Some("1"))
    );
    assert_eq!(tree(&dir.0), before);
    // a zone with the capability takes it
    h.zone
        .res
        .insert(NativeCapabilities(BTreeMap::from([("ledger".into(), 2)])));
    h.install(install_req(b, "0.1.0")).expect("installed");
}

#[test]
fn the_lua_host_offers_ledger_1_while_it_is_loaded() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let caps = |h: &H| {
        h.zone
            .res
            .get::<NativeCapabilities>()
            .and_then(|c| c.0.get("ledger").copied())
    };
    assert_eq!(caps(&h), Some(1));
    let b = bundle(&Spec {
        requires_server: "server = [\"ledger>=1\"]",
        ..Spec::default()
    });
    h.install(install_req(b, "0.1.0"))
        .expect("ledger>=1 is met");
    oss_server::module::unload(&mut h.zone, "lua").expect("unloaded");
    assert_eq!(caps(&h), None);
}

#[test]
fn refusals_before_the_stages() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let b = bundle(&Spec::default());
    let mut wrong = b.clone();
    wrong.sha256 = "ab".repeat(32);
    assert_eq!(
        h.install(install_req(wrong, "0.1.0"))
            .expect_err("hash")
            .code,
        "hash_mismatch"
    );
    let mut unsigned = b.clone();
    unsigned.signature = sign(b"something else");
    let e = h
        .install(install_req(unsigned, "0.1.0"))
        .expect_err("signature");
    assert_eq!(
        (e.code, e.detail.check.as_ref().map(|c| c.code)),
        ("signature_rejected", Some("bad_signature"))
    );
    assert_eq!(
        h.install(install_req(b.clone(), "0.2.0"))
            .expect_err("mismatch")
            .code,
        "bundle_mismatch"
    );
    let mut nowhere = install_req(b.clone(), "0.1.0");
    nowhere.scope = Scope::Arenas(vec!["nowhere".into()]);
    assert_eq!(h.install(nowhere).expect_err("arena").code, "not_found");
    let mut required = install_req(b.clone(), "0.1.0");
    required.scope = Scope::Zone;
    required.pack_required = true;
    assert_eq!(
        h.install(required).expect_err("required").code,
        "bad_request"
    );
    let mut bad = install_req(b.clone(), "0.1.0");
    bad.settings.insert("Speed".into(), "1".into());
    let e = h.install(bad).expect_err("settings");
    assert_eq!(e.code, "bad_settings");
    assert_eq!(
        (
            e.detail.settings[0].key.as_str(),
            e.detail.settings[0].problem
        ),
        ("Speed", "unknown")
    );
    let mut invalid = install_req(b.clone(), "0.1.0");
    invalid.settings.insert("RoundSecs".into(), "5".into());
    let e = h.install(invalid).expect_err("settings");
    assert_eq!(
        (
            e.detail.settings[0].arena.as_deref(),
            e.detail.settings[0].problem
        ),
        (Some("turf"), "invalid")
    );
    h.install(install_req(b.clone(), "0.1.0"))
        .expect("installed");
    assert_eq!(
        h.install(install_req(b, "0.1.0")).expect_err("again").code,
        "already_installed"
    );
    // only the ops that reached a stage are logged (zone-link, Audit log:
    // those that passed authorizing); a refusal before the stages is not
    assert_eq!(audit(&dir).len(), 6);
    assert!(audit(&dir).iter().all(|l| l.result != "already_installed"
        && l.result != "not_found"
        && l.result != "bad_request"));
}

#[test]
fn an_update_migrates_settings_and_a_failed_update_keeps_the_old_version() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("zone-op", "turf");
    h.install(install_req(
        bundle(&Spec {
            pack: true,
            ..Spec::default()
        }),
        "0.1.0",
    ))
    .expect("0.1");
    let v2 = Spec {
        version: "0.2.0",
        main: "on('player.enter', function(p) server.message(p.pid, 'beacon2 ' .. tostring(settings.RoundTime)) end)",
        settings: "[[setting]]\nkey = \"RoundTime\"\ntype = \"int\"\nlabel = \"Round\"\ndefault = 300\nmin = 10\nmax = 3600\n",
        migrate: "\n[migrate]\n\"0.2.0\" = { rename = { RoundSecs = \"RoundTime\" } }\n",
        pack: true,
        ..Spec::default()
    };
    // a failed start: 0.1 keeps running, its files and config as they were
    let before = tree(&dir.0);
    h.says(Says::Failed);
    let e = h
        .update(Update {
            id: ID.into(),
            version: "0.2.0".into(),
            bundle: bundle(&v2),
            settings: BTreeMap::new(),
        })
        .expect_err("rolled back");
    assert_eq!((e.code, e.rolled_back), ("start_failed", true));
    assert_eq!(tree(&dir.0), before);
    let status = h.chat(p, "?luastatus");
    assert!(
        status
            .iter()
            .any(|t| t == &format!("{MODULE} [no pack]: running")),
        "{status:?}"
    );
    let q = h.join("player-two", "turf");
    assert!(
        h.texts(q).iter().any(|t| t == "beacon 240"),
        "0.1 still answers"
    );
    // and now it starts
    h.says(Says::Running);
    let (s, done) = slot();
    ops::update(
        &mut h.zone,
        Who::default(),
        Update {
            id: ID.into(),
            version: "0.2.0".into(),
            bundle: bundle(&v2),
            settings: BTreeMap::new(),
        },
        done,
    );
    let (r, migrated) = h.wait(&s).expect("0.2");
    assert_eq!(r.version, "0.2.0");
    assert_eq!(
        migrated["turf"].renamed,
        [("RoundSecs".to_string(), "RoundTime".to_string())]
    );
    let arena = read(&dir, "arenas/turf/arena.conf");
    assert!(
        arena.contains("beacon_run:RoundTime = 240\n") && !arena.contains("RoundSecs"),
        "{arena}"
    );
    assert!(
        arena.contains(&format!("Packs:Optional = {PACK} 0.2.0\n")),
        "{arena}"
    );
    assert!(
        !dir.0.join(format!("features/{ID}/0.1.0")).exists(),
        "the old folder goes once 0.2 runs"
    );
    assert!(
        dir.0.join(format!("packs/{PACK}-0.1.0.zip")).is_file(),
        "archives stay until restart"
    );
    let q = h.join("player-three", "turf");
    assert!(h.texts(q).iter().any(|t| t == "beacon2 240"));
    let e = h
        .update(Update {
            id: ID.into(),
            version: "0.2.0".into(),
            bundle: bundle(&v2),
            settings: BTreeMap::new(),
        })
        .expect_err("same version");
    assert_eq!(e.code, "not_newer");
    let ops: Vec<(String, String)> = audit(&dir).into_iter().map(|l| (l.op, l.result)).collect();
    assert_eq!(
        ops,
        [
            ("install_feature".to_string(), "done".to_string()),
            ("update_feature".into(), "start_failed".into()),
            ("update_feature".into(), "done".into()),
        ],
        "not_newer is refused before the stages, so not logged"
    );
}

#[test]
fn remove_stops_the_module_unlists_the_pack_and_keeps_saved_data() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("zone-op", "turf");
    let before = tree(&dir.0);
    h.install(install_req(
        bundle(&Spec {
            pack: true,
            ..Spec::default()
        }),
        "0.1.0",
    ))
    .expect("installed");
    let saved = dir.0.join(format!("data/lua/turf/{MODULE}.json"));
    std::fs::create_dir_all(saved.parent().expect("dir")).expect("mkdir");
    std::fs::write(&saved, "{\"best\":\"7\"}").expect("saved data");
    let e = h
        .remove(Remove {
            id: ID.into(),
            delete_data: true,
            confirm: Some("example.other".into()),
        })
        .expect_err("confirm");
    assert_eq!(e.code, "bad_request");
    let deleted = h
        .remove(Remove {
            id: ID.into(),
            delete_data: false,
            confirm: None,
        })
        .expect("removed");
    assert!(!deleted);
    let status = h.chat(p, "?luastatus");
    assert!(!status.iter().any(|t| t.starts_with(MODULE)), "{status:?}");
    assert!(saved.is_file(), "saved data stays");
    let mut after = tree(&dir.0);
    after.remove(&format!("data/lua/turf/{MODULE}.json"));
    after.remove(&format!("packs/{PACK}-0.1.0.zip"));
    assert_eq!(
        after, before,
        "config and folders as before the install; the archive stays until restart"
    );
    assert!(dir.0.join(format!("packs/{PACK}-0.1.0.zip")).is_file());
    assert_eq!(
        h.remove(Remove {
            id: ID.into(),
            delete_data: false,
            confirm: None,
        })
        .expect_err("gone")
        .code,
        "not_installed"
    );
    // installed again, it finds its data; removed with delete_data, it goes
    h.install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect("again");
    assert!(saved.is_file());
    assert!(
        h.remove(Remove {
            id: ID.into(),
            delete_data: true,
            confirm: Some(ID.into()),
        })
        .expect("removed")
    );
    assert!(!saved.exists());
    assert_eq!(
        audit(&dir).len(),
        4,
        "one line per action that passed authorizing (not the refusals)"
    );
}

#[test]
fn configure_previews_and_applies() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    h.install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect("installed");
    let before = tree(&dir.0);
    let req = |preview: bool, v: &str| Configure {
        id: ID.into(),
        target: "turf".into(),
        settings: BTreeMap::from([("RoundSecs".into(), Some(v.to_string()))]),
        preview,
    };
    let (s, done) = slot();
    ops::configure(&mut h.zone, Who::default(), req(true, "600"), done);
    let (changes, _) = h.wait(&s).expect("preview");
    assert_eq!(changes.len(), 1);
    assert_eq!(
        (changes[0].old.as_deref(), changes[0].new.as_deref()),
        (Some("240"), Some("600"))
    );
    assert_eq!(tree(&dir.0), before, "a preview changes nothing");
    let (s, done) = slot();
    ops::configure(&mut h.zone, Who::default(), req(false, "5"), done);
    assert_eq!(h.wait(&s).expect_err("invalid").code, "bad_settings");
    let (s, done) = slot();
    ops::configure(&mut h.zone, Who::default(), req(false, "600"), done);
    h.wait(&s).expect("applied");
    assert!(read(&dir, "arenas/turf/arena.conf").contains("beacon_run:RoundSecs = 600\n"));
    let (s, done) = slot();
    ops::configure(
        &mut h.zone,
        Who::default(),
        Configure {
            target: "zone".into(),
            ..req(false, "600")
        },
        done,
    );
    assert_eq!(h.wait(&s).expect_err("not placed").code, "not_placed");
    let results: Vec<String> = audit(&dir).into_iter().map(|l| l.result).collect();
    assert_eq!(
        results,
        ["done", "bad_settings", "done"],
        "neither a preview nor a refusal before the stages is logged"
    );
}

#[test]
fn an_interrupted_op_is_rolled_back_at_start() {
    let dir = temp_zone();
    let before = tree(&dir.0);
    {
        let mut h = H::new(&dir);
        h.join("zone-op", "turf");
        h.says(Says::Nothing);
        let (_s, done) = slot::<store::Record>();
        ops::install(
            &mut h.zone,
            Who::default(),
            install_req(
                bundle(&Spec {
                    pack: true,
                    ..Spec::default()
                }),
                "0.1.0",
            ),
            done,
        );
        h.tick(5);
        assert!(
            dir.0.join("data/features/journal.json").is_file(),
            "starting, with its journal"
        );
        assert!(read(&dir, "arenas/turf/arena.conf").contains(MODULE));
        // the zone stops here, mid-op
    }
    let _h = H::new(&dir);
    assert_eq!(tree(&dir.0), before, "everything as before the op");
    let last = audit(&dir).pop().expect("line");
    assert_eq!(
        (last.op.as_str(), last.result.as_str()),
        ("install_feature", "rolled_back_at_start")
    );
}

#[test]
fn a_partial_journal_means_nothing_changed() {
    let dir = temp_zone();
    std::fs::create_dir_all(dir.0.join("data/features")).expect("mkdir");
    std::fs::write(
        dir.0.join("data/features/journal.json.tmp"),
        "{\"op\":\"insta",
    )
    .expect("tmp");
    let before = {
        let mut t = tree(&dir.0);
        t.remove("data/features/journal.json.tmp");
        t
    };
    let _h = H::new(&dir);
    assert_eq!(tree(&dir.0), before);
    assert!(audit(&dir).is_empty());
}

#[test]
fn blocked_refuses_changes_until_the_operator_clears_it() {
    let dir = temp_zone();
    let p = store::Paths {
        root: dir.0.clone(),
        lua_dir: dir.0.join("lua"),
        pack_dir: dir.0.join("packs"),
    };
    store::set_blocked(&p, "a test").expect("blocked");
    let mut h = H::new(&dir);
    let op = h.join("zone-op", "turf");
    let e = h
        .install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect_err("blocked");
    assert_eq!((e.code, e.stage), ("blocked", None));
    let listed = h.chat(op, "?features");
    assert!(
        listed.iter().any(|t| t.starts_with("BLOCKED")),
        "{listed:?}"
    );
    // a restart does not clear it
    drop(h);
    let mut h = H::new(&dir);
    let op = h.join("zone-op", "turf");
    assert_eq!(
        h.install(install_req(bundle(&Spec::default()), "0.1.0"))
            .expect_err("blocked")
            .code,
        "blocked"
    );
    let other = h.join("player-two", "turf");
    let refused = h.chat(other, "?features unblock");
    assert!(
        refused.iter().any(|t| t.contains("zonelink_features")),
        "{refused:?}"
    );
    assert!(store::is_blocked(&p));
    let cleared = h.chat(op, "?features unblock");
    assert!(
        cleared.iter().any(|t| t.contains("no longer blocked")),
        "{cleared:?}"
    );
    h.install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect("installed");
}

#[test]
fn features_lists_what_runs_where_for_sysops_only() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let op = h.join("zone-op", "turf");
    let player = h.join("player-two", "turf");
    assert!(
        h.chat(op, "?features")
            .iter()
            .any(|t| t == "No features installed.")
    );
    h.install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect("installed");
    let listed = h.chat(op, "?features");
    assert!(
        listed
            .iter()
            .any(|t| t == &format!("{ID} 0.1.0 (Beacon run): turf")),
        "{listed:?}"
    );
    assert!(listed.iter().any(|t| t == "  turf: running"), "{listed:?}");
    let refused = h.chat(player, "?features");
    assert!(
        refused.iter().any(|t| t.contains("zonelink_features")),
        "{refused:?}"
    );
    assert!(!refused.iter().any(|t| t.contains(ID)), "{refused:?}");
}

#[test]
fn a_zone_wide_install_goes_in_the_default_arena_config() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let before = tree(&dir.0);
    let mut req = install_req(bundle(&Spec::default()), "0.1.0");
    req.scope = Scope::Zone;
    h.install(req).expect("installed");
    let default = read(&dir, "arenas/(default)/arena.conf");
    assert!(default.contains("Lua:Modules = beacon_run\n"), "{default}");
    assert!(
        default.contains("beacon_run:RoundSecs = 240\n"),
        "{default}"
    );
    // turf sets its own list, so it gets the module too
    assert!(read(&dir, "arenas/turf/arena.conf").contains("Lua:Modules = greet beacon_run\n"));
    h.remove(Remove {
        id: ID.into(),
        delete_data: false,
        confirm: None,
    })
    .expect("removed");
    assert_eq!(tree(&dir.0), before);
}

/// zone-link 0.27.0 (Applying): a zone-wide install clears the module's
/// section only in the arenas that will run the module once it is in: one
/// that sets its own `[Lua] Modules` (which the install adds it to), one
/// that reads the zone's defaults' (where the install names it), but not
/// one that does neither, whose keys are its staff's for something else
/// (oss-server#714).
#[test]
fn a_zone_wide_install_clears_the_section_only_where_the_module_will_run() {
    let dir = temp_zone();
    let w = |path: &str, text: &str| {
        let p = dir.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, text).expect("write");
    };
    w(
        "arenas/turf/arena.conf",
        &format!("{ARENA_CONF}[beacon_run]\nStale = 1\n"),
    );
    w(
        "arenas/inherits/arena.conf",
        "#include arenas/(default)/arena.conf\n[General]\nMap = inherits.lvl\n[beacon_run]\nStale = 1\n",
    );
    w(
        "arenas/plain/arena.conf",
        "[General]\nMap = plain.lvl\n[beacon_run]\nStale = 1\n",
    );
    let mut h = H::new(&dir);
    let mut req = install_req(bundle(&Spec::default()), "0.1.0");
    req.scope = Scope::Zone;
    h.install(req).expect("installed");
    for arena in ["turf", "inherits"] {
        let conf = read(&dir, &format!("arenas/{arena}/arena.conf"));
        assert!(!conf.contains("Stale"), "{arena}: {conf}");
    }
    let plain = read(&dir, "arenas/plain/arena.conf");
    assert!(plain.contains("[beacon_run]\nStale = 1\n"), "{plain}");
    assert!(!plain.contains("beacon_run:"), "{plain}");
}

/// A module may not take the id of a settings section the server reads
/// itself (a client setting's, a native one's): adding it would clear that
/// section of the staff's settings in each arena (zone-link 0.27.0,
/// Applying), so the install is refused `module_taken`, as for a native
/// module, with no feature holding it (oss-server#714).
#[test]
fn a_module_named_for_a_server_settings_section_is_refused() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let before = tree(&dir.0);
    for id in ["flag", "soccer", "warbird", "prizeweight", "general"] {
        let b = bundle(&Spec {
            module_id: id,
            ..Spec::default()
        });
        let e = h.install(install_req(b, "0.1.0")).expect_err("unmet");
        assert_eq!((e.code, e.stage), ("unmet", Some("checking")), "{id}");
        assert_eq!(e.detail.unmet.len(), 1, "{id}: {:?}", e.detail.unmet);
        let u = &e.detail.unmet[0];
        assert_eq!(
            (
                u.kind,
                u.name.as_deref(),
                u.need.as_str(),
                u.have.as_deref()
            ),
            ("module_taken", Some(id), ID, None),
            "{id}"
        );
        assert_eq!(tree(&dir.0), before, "{id}");
    }
    // an arena owner's first install of such a bundle, the same
    for id in ["flag", "rpg"] {
        let b = bundle(&Spec {
            module_id: id,
            feature_extra: "[owner.settings]\nRoundSecs = { min = 10, max = 3600 }\n",
            ..Spec::default()
        });
        let (s, done) = slot();
        let req = ops::OwnerInstall {
            arena: "turf".into(),
            id: ID.into(),
            version: "0.1.0".into(),
            bundle: b,
            settings: BTreeMap::new(),
        };
        ops::owner_install(
            &mut h.zone,
            Who::default(),
            req,
            8,
            Box::new(|_| true),
            done,
        );
        let e = h.wait(&s).expect_err("unmet");
        assert_eq!(
            (e.code, e.stage),
            ("unmet", Some("checking")),
            "{id}: {e:?}"
        );
        let u = &e.detail.unmet[0];
        assert_eq!(
            (u.kind, u.name.as_deref(), u.have.as_deref()),
            ("module_taken", Some(id), None),
            "{id}"
        );
        assert_eq!(tree(&dir.0), before, "{id}");
    }
    assert!(oss_server::modules::features::ops::server_section(
        &h.zone, "Flag"
    ));
    assert!(!oss_server::modules::features::ops::server_section(
        &h.zone, MODULE
    ));
    h.install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect("installed");
}

/// A feature installed before the check on server sections, whose module
/// has such an id, is still updated (an update that keeps its module adds
/// it nowhere), but not added to one more arena by its owner, which would
/// clear the section there (oss-server#714).
#[test]
fn a_feature_holding_a_server_section_id_updates_but_goes_in_no_new_arena() {
    let dir = temp_zone();
    std::fs::create_dir_all(dir.0.join("arenas/duel")).expect("duel");
    std::fs::write(dir.0.join("arenas/duel/arena.conf"), ARENA_CONF).expect("duel");
    let mut h = H::new(&dir);
    let spec = |version| Spec {
        version,
        module_id: "king",
        feature_extra: "[owner.settings]\nRoundSecs = { min = 10, max = 3600 }\n",
        ..Spec::default()
    };
    assert_eq!(
        h.install(install_req(bundle(&spec("0.1.0")), "0.1.0"))
            .expect_err("refused now")
            .code,
        "unmet"
    );
    // as it was installed before: the same feature, its module renamed in
    // the record and the zone's configuration
    h.install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect("installed");
    let p = paths(&dir);
    let mut records = store::read_records(&p).expect("records");
    records.get_mut(ID).expect("record").module = Some("king".into());
    std::fs::write(p.records(), store::records_bytes(&records).expect("bytes")).expect("write");
    ops::render_records(&mut h.zone).expect("render");
    let turf = read(&dir, "arenas/turf/arena.conf");
    assert!(turf.contains("king"), "{turf}");
    let update = Update {
        id: ID.into(),
        version: "0.2.0".into(),
        bundle: bundle(&spec("0.2.0")),
        settings: BTreeMap::new(),
    };
    h.update(update).expect("updated, its module kept");
    let (s, done) = slot();
    let req = ops::OwnerInstall {
        arena: "duel".into(),
        id: ID.into(),
        version: "0.2.0".into(),
        bundle: bundle(&spec("0.2.0")),
        settings: BTreeMap::new(),
    };
    let before = read(&dir, "arenas/duel/arena.conf");
    ops::owner_install(
        &mut h.zone,
        Who::default(),
        req,
        8,
        Box::new(|_| true),
        done,
    );
    let e = h.wait(&s).expect_err("unmet");
    assert_eq!(e.code, "unmet", "{e:?}");
    let u = &e.detail.unmet[0];
    assert_eq!(
        (u.kind, u.name.as_deref(), u.have.as_deref()),
        ("module_taken", Some("king"), None)
    );
    assert_eq!(read(&dir, "arenas/duel/arena.conf"), before);
}

#[test]
fn an_installed_pack_is_served_without_a_restart() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let early = h.join_as("player-one", "turf", true);
    assert!(
        !h.serves(early, &pack_zip("0.1.0")),
        "not in the catalogue yet"
    );
    h.install(install_req(
        bundle(&Spec {
            pack: true,
            ..Spec::default()
        }),
        "0.1.0",
    ))
    .expect("installed");
    let late = h.join_as("player-two", "turf", true);
    assert!(h.serves(late, &pack_zip("0.1.0")), "the catalogue has it");
}

#[test]
fn an_old_error_does_not_fail_a_good_update_and_a_new_one_does() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    h.join("zone-op", "turf");
    h.says(Says::Stale);
    // a new install must start clean
    let e = h
        .install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect_err("an error on a fresh start");
    assert_eq!(e.code, "start_failed");
    h.says(Says::Running);
    h.install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect("installed");
    let update = |v: &'static str| Update {
        id: ID.into(),
        version: v.into(),
        bundle: bundle(&Spec {
            version: v,
            ..Spec::default()
        }),
        settings: BTreeMap::new(),
    };
    // the module had an error before the update, and the same one after
    h.says(Says::Stale);
    h.update(update("0.2.0")).expect("updated");
    // running, with an error it did not have before: a failed update
    h.says_in_turn(&[Says::Stale, Says::Errored]);
    let e = h.update(update("0.3.0")).expect_err("rolled back");
    assert_eq!((e.code, e.rolled_back), ("start_failed", true));
    assert!(e.message.contains("new version's error"), "{}", e.message);
}

#[test]
fn real_host_a_good_install_and_update_start() {
    let dir = temp_zone();
    let mut h = H::with_status(&dir, false);
    let p = h.join("zone-op", "turf");
    h.install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect("installed");
    let v2 = Spec {
        version: "0.2.0",
        main: "on('player.enter', function(p) server.message(p.pid, 'beacon two') end)",
        ..Spec::default()
    };
    h.update(Update {
        id: ID.into(),
        version: "0.2.0".into(),
        bundle: bundle(&v2),
        settings: BTreeMap::new(),
    })
    .expect("updated");
    let status = h.chat(p, "?luastatus");
    assert!(
        status
            .iter()
            .any(|t| t == &format!("{MODULE} [no pack]: running")),
        "{status:?}"
    );
    let q = h.join("player-two", "turf");
    assert!(h.texts(q).iter().any(|t| t == "beacon two"));
}

#[test]
fn real_host_a_start_failure_in_a_live_arena_is_rolled_back() {
    let dir = temp_zone();
    let mut h = H::with_status(&dir, false);
    let p = h.join("zone-op", "turf");
    let before = tree(&dir.0);
    // passes the throwaway host, which has no players, and fails in turf
    let b = bundle(&Spec {
        main: "if #server.players() > 0 then error('not with players about') end",
        ..Spec::default()
    });
    let e = h.install(install_req(b, "0.1.0")).expect_err("rolled back");
    assert_eq!(
        (e.code, e.stage, e.rolled_back),
        ("start_failed", Some("starting"), true),
        "{e:?}"
    );
    assert_eq!(e.detail.arena.as_deref(), Some("turf"));
    assert!(
        e.message.contains("not with players about"),
        "{}",
        e.message
    );
    assert_eq!(tree(&dir.0), before);
    let status = h.chat(p, "?luastatus");
    assert!(status.iter().any(|t| t.starts_with("greet")), "{status:?}");
    assert!(!status.iter().any(|t| t.starts_with(MODULE)), "{status:?}");
}

#[test]
fn real_host_a_failed_update_keeps_the_old_version_running() {
    let dir = temp_zone();
    let mut h = H::with_status(&dir, false);
    let p = h.join("zone-op", "turf");
    h.install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect("installed");
    let before = tree(&dir.0);
    let v2 = Spec {
        version: "0.2.0",
        main: "if #server.players() > 0 then error('0.2 breaks here') end",
        ..Spec::default()
    };
    let e = h
        .update(Update {
            id: ID.into(),
            version: "0.2.0".into(),
            bundle: bundle(&v2),
            settings: BTreeMap::new(),
        })
        .expect_err("rolled back");
    assert_eq!((e.code, e.rolled_back), ("start_failed", true), "{e:?}");
    assert!(e.message.contains("0.2 breaks here"), "{}", e.message);
    assert_eq!(tree(&dir.0), before);
    let status = h.chat(p, "?luastatus");
    assert!(
        status
            .iter()
            .any(|t| t == &format!("{MODULE} [no pack]: running")),
        "{status:?}"
    );
    let q = h.join("player-two", "turf");
    assert!(h.texts(q).iter().any(|t| t == "beacon 240"), "0.1 answers");
}

// ---- ledger access ------------------------------------------------------------

/// A zone with the items module in turf, whose own `[Ledger.beacon_run]`
/// would give the module wide access.
fn ledger_zone() -> TempDir {
    let dir = temp_zone();
    let add = |path: &str, text: &str| {
        let p = dir.0.join(path);
        let mut s = std::fs::read_to_string(&p).expect("read");
        s.push_str(text);
        std::fs::write(&p, s).expect("write");
    };
    add(
        "conf/global.conf",
        "[Packs]\nOptional = example.shop 1.0.0\n[Items]\nStartMoney = 1000\nCategory1 = Hull\n\
         [Item1]\nName = Test Cell\nKey = cell\nCategory = 1\nBuy = 300\nSell = 150\nShips = all\nMax = 3\n",
    );
    add(
        "arenas/turf/arena.conf",
        "[Modules]\nAttachModules = items\n[Ledger.beacon_run]\nEarnPerPlayerHour = 100000\n\
         SpendPerPlayerHour = 100000\nItems = cell\nItemsPerPlayerHour = 100\n",
    );
    let shop = pack_archive::build_archive(
        "example.shop",
        "1.0.0",
        "",
        &[("assets/readme.txt", b"shop")],
    );
    std::fs::create_dir_all(dir.0.join("packs")).expect("mkdir");
    std::fs::write(dir.0.join("packs/example.shop-1.0.0.zip"), shop).expect("write");
    dir
}

/// Answers `credit <n>` with what `wallet.credit` returned.
const BANKER: &str = r#"
on('chat.message', function(p, kind, text)
  local n = tonumber(text:match('^credit (%d+)$'))
  if n then
    local a, b = wallet.credit(p.pid, { money = n }, 'test pay')
    server.message(p.pid, tostring(a) .. ' ' .. tostring(b))
  end
end)
"#;

fn ledger_h(dir: &TempDir) -> H {
    let mut h = H::build(dir, true, &["items"]);
    h.zone
        .res
        .insert(NativeCapabilities(BTreeMap::from([("ledger".into(), 1)])));
    h
}

#[test]
fn a_bundle_without_uses_ledger_gets_no_ledger_access_whatever_the_arena_says() {
    let dir = ledger_zone();
    let mut h = ledger_h(&dir);
    let p = h.join("zone-op", "turf");
    h.install(install_req(
        bundle(&Spec {
            main: BANKER,
            ..Spec::default()
        }),
        "0.1.0",
    ))
    .expect("installed");
    assert_eq!(h.chat(p, "credit 10"), ["nil not_allowed"]);

    // an update that fails to start leaves the old grant: still none
    h.says(Says::Failed);
    let with_ledger = |v: &'static str| Update {
        id: ID.into(),
        version: v.into(),
        bundle: bundle(&Spec {
            version: v,
            main: BANKER,
            requires_server: "server = [\"ledger>=1\"]",
            uses: "ledger = { earn_per_player_hour = 50 }",
            ..Spec::default()
        }),
        settings: BTreeMap::new(),
    };
    let e = h.update(with_ledger("0.2.0")).expect_err("rolled back");
    assert_eq!((e.code, e.rolled_back), ("start_failed", true), "{e:?}");
    assert_eq!(h.chat(p, "credit 10"), ["nil not_allowed"]);

    // a good update gives what the bundle declares, not the arena's 100000
    h.says(Says::Running);
    h.update(with_ledger("0.2.0")).expect("updated");
    assert_eq!(h.chat(p, "credit 40"), ["40 0"]);
    assert_eq!(h.chat(p, "credit 40"), ["nil rate"]);

    // grants live in memory: a restarted zone sets them again at start
    drop(h);
    let mut h = ledger_h(&dir);
    let p = h.join("zone-op", "turf");
    assert_eq!(
        h.chat(p, "credit 60"),
        ["nil rate"],
        "50 an hour, as declared"
    );
}

// ---- the review's crash, rollback-failure and busy cases ----------------------

fn paths(dir: &TempDir) -> store::Paths {
    store::Paths {
        root: dir.0.clone(),
        lua_dir: dir.0.join("lua"),
        pack_dir: dir.0.join("packs"),
    }
}

fn update_req(v: &'static str) -> Update {
    Update {
        id: ID.into(),
        version: v.into(),
        bundle: bundle(&Spec {
            version: v,
            pack: true,
            ..Spec::default()
        }),
        settings: BTreeMap::new(),
    }
}

#[test]
fn a_crash_between_the_journal_and_the_old_folders_leaves_a_working_zone() {
    let dir = temp_zone();
    let p = paths(&dir);
    let old_dir = p.unpacked(ID, "0.1.0");
    let old_zip = p.pack_archive(PACK, "0.1.0");
    {
        let mut h = H::new(&dir);
        h.join("zone-op", "turf");
        h.install(install_req(
            bundle(&Spec {
                pack: true,
                ..Spec::default()
            }),
            "0.1.0",
        ))
        .expect("installed");
        let saved = store::read_tree(&old_dir).expect("0.1.0 unpacked");
        h.update(update_req("0.2.0")).expect("updated");
        assert!(
            !old_dir.exists(),
            "the old folder goes once the journal has"
        );
        assert!(
            old_zip.is_file(),
            "the old archive stays while the zone runs"
        );
        // as a crash after the journal went, before the folder did, leaves it
        store::write_tree(&old_dir, &saved).expect("put back");
    }
    let mut h = H::new(&dir);
    assert!(!store::is_blocked(&p));
    assert!(!old_dir.exists(), "deleted at start");
    assert!(!old_zip.exists(), "nothing names it: deleted at start");
    assert!(p.pack_archive(PACK, "0.2.0").is_file());
    assert!(p.unpacked(ID, "0.2.0").is_dir());
    let p2 = h.join("player-two", "turf");
    assert!(h.texts(p2).iter().any(|t| t.starts_with("beacon")));
}

#[test]
fn a_failed_rollback_holds_the_module_stopped_until_unblock_rolls_back() {
    let dir = temp_zone();
    let p = paths(&dir);
    let mut h = H::new(&dir);
    let op = h.join("zone-op", "turf");
    h.install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect("installed");
    // the update applies, then fails to start; meanwhile the records file
    // becomes something the rollback can't write over
    h.says(Says::Nothing);
    let (s, done) = slot::<(
        store::Record,
        BTreeMap<String, oss_server::modules::features::bundle::Migrated>,
    )>();
    ops::update(
        &mut h.zone,
        Who::default(),
        Update {
            id: ID.into(),
            version: "0.2.0".into(),
            bundle: bundle(&Spec {
                version: "0.2.0",
                ..Spec::default()
            }),
            settings: BTreeMap::new(),
        },
        done,
    );
    h.tick(3);
    let records = p.records();
    std::fs::remove_file(&records).expect("rm");
    std::fs::create_dir_all(records.join("in-the-way")).expect("mkdir");
    // an archive nothing names, as an earlier update leaves while the zone runs
    let unnamed = p.pack_archive("example.old", "1.0.0");
    std::fs::create_dir_all(&p.pack_dir).expect("mkdir");
    std::fs::write(&unnamed, b"an old archive").expect("write");
    h.says(Says::Failed);
    let e = h.wait(&s).expect_err("rollback failed");
    assert_eq!(e.code, "rollback_failed", "{e:?}");
    assert!(store::is_blocked(&p));
    assert!(p.journal().is_file(), "the journal stays for the sysop");
    // the config lists the module again, but it is held stopped
    assert!(read(&dir, "arenas/turf/arena.conf").contains(MODULE));
    let held = |h: &mut H, op| {
        !h.chat(op, "?luastatus")
            .iter()
            .any(|t| t.starts_with(MODULE))
    };
    assert!(held(&mut h, op), "stopped in every arena");
    // no op may write over the kept journal, even with the flag gone
    store::clear_blocked(&p).expect("clear");
    let refused = h
        .install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect_err("refused");
    assert_eq!(refused.code, "blocked");
    assert!(
        refused.message.contains("not rolled back"),
        "{}",
        refused.message
    );
    store::set_blocked(&p, "again").expect("blocked");

    // a restart keeps it held
    drop(h);
    let mut h = H::new(&dir);
    let op = h.join("zone-op", "turf");
    assert!(held(&mut h, op), "still held after a restart");
    // unblock needs its own capability, not just the listing's
    let moderator = h.join("zone-mod", "turf");
    let listed = h.chat(moderator, "?features");
    assert!(!listed.iter().any(|t| t.contains(" needs ")), "{listed:?}");
    let no = h.chat(moderator, "?features unblock");
    assert!(no.iter().any(|t| t.contains("features_unblock")), "{no:?}");
    // unblock retries the rollback: still in the way, so still blocked
    let again = h.chat(op, "?features unblock");
    assert!(
        again.iter().any(|t| t.contains("failed again")),
        "{again:?}"
    );
    assert!(store::is_blocked(&p));
    // the sysop clears the way; unblock rolls back and starts 0.1 again
    std::fs::remove_dir_all(&records).expect("rm");
    let ok = h.chat(op, "?features unblock");
    assert!(ok.iter().any(|t| t.contains("no longer blocked")), "{ok:?}");
    assert!(!store::is_blocked(&p));
    assert!(!p.journal().exists());
    assert!(
        unnamed.is_file(),
        "unblock leaves archives while the zone runs"
    );
    let status = h.chat(op, "?luastatus");
    assert!(
        status
            .iter()
            .any(|t| t == &format!("{MODULE} [no pack]: running")),
        "{status:?}"
    );
    assert_eq!(
        store::read_records(&p).expect("records")[ID].version,
        "0.1.0"
    );
    let last = audit(&dir).pop().expect("line");
    assert_eq!(
        (last.op.as_str(), last.result.as_str()),
        ("unblock", "rolled_back")
    );
}

#[test]
fn a_second_op_while_one_applies_is_busy() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    h.join("zone-op", "turf");
    h.says(Says::Nothing);
    let (s, done) = slot::<store::Record>();
    ops::install(
        &mut h.zone,
        Who::default(),
        install_req(bundle(&Spec::default()), "0.1.0"),
        done,
    );
    h.tick(3);
    let e = h
        .remove(Remove {
            id: ID.into(),
            delete_data: false,
            confirm: None,
        })
        .expect_err("busy");
    assert_eq!((e.code, e.stage), ("busy", None));
    h.says(Says::Running);
    h.wait(&s).expect("the first op finishes");
}

#[test]
fn a_crash_before_the_journal_goes_rolls_back_with_the_old_folder_there() {
    let dir = temp_zone();
    let p = paths(&dir);
    let journal;
    {
        let mut h = H::new(&dir);
        h.join("zone-op", "turf");
        h.install(install_req(bundle(&Spec::default()), "0.1.0"))
            .expect("installed");
        h.says(Says::Nothing);
        let (s, done) = slot::<(
            store::Record,
            BTreeMap<String, oss_server::modules::features::bundle::Migrated>,
        )>();
        let mut req = update_req("0.2.0");
        req.bundle = bundle(&Spec {
            version: "0.2.0",
            ..Spec::default()
        });
        ops::update(&mut h.zone, Who::default(), req, done);
        h.tick(3);
        // the journal can't be deleted: the op stops there, as a crash would
        journal = std::fs::read(p.journal()).expect("journal");
        std::fs::remove_file(p.journal()).expect("rm");
        std::fs::create_dir_all(p.journal().join("in-the-way")).expect("mkdir");
        h.says(Says::Running);
        h.wait(&s).expect("updated");
        assert!(
            p.unpacked(ID, "0.1.0").is_dir(),
            "the old folder stays while the journal does"
        );
    }
    std::fs::remove_dir_all(p.journal()).expect("rm");
    std::fs::write(p.journal(), journal).expect("journal back");
    let _h = H::new(&dir);
    assert!(!store::is_blocked(&p), "rolled back, not blocked");
    assert_eq!(
        store::read_records(&p).expect("records")[ID].version,
        "0.1.0"
    );
    let last = audit(&dir).pop().expect("line");
    assert_eq!(last.result, "rolled_back_at_start");
}

#[test]
fn unblock_releases_held_modules_after_the_features_module_was_reloaded() {
    let dir = temp_zone();
    let p = paths(&dir);
    let mut h = H::new(&dir);
    let op = h.join("zone-op", "turf");
    h.install(install_req(bundle(&Spec::default()), "0.1.0"))
        .expect("installed");
    let old_records = std::fs::read(p.records()).expect("records");
    h.says(Says::Nothing);
    let (s, done) = slot::<(
        store::Record,
        BTreeMap<String, oss_server::modules::features::bundle::Migrated>,
    )>();
    let mut req = update_req("0.2.0");
    req.bundle = bundle(&Spec {
        version: "0.2.0",
        ..Spec::default()
    });
    ops::update(&mut h.zone, Who::default(), req, done);
    h.tick(3);
    std::fs::remove_file(p.records()).expect("rm");
    std::fs::create_dir_all(p.records().join("in-the-way")).expect("mkdir");
    h.says(Says::Failed);
    assert_eq!(h.wait(&s).expect_err("failed").code, "rollback_failed");
    // the sysop repairs by hand: the records as they were, no journal
    std::fs::remove_dir_all(p.records()).expect("rm");
    std::fs::write(p.records(), old_records).expect("records back");
    std::fs::remove_file(p.journal()).expect("rm journal");
    // the features module reloads: its own record of what it held is gone
    oss_server::module::unload(&mut h.zone, "features").expect("unloaded");
    oss_server::module::load(&mut h.zone, "features").expect("loaded");
    assert_eq!(
        oss_server::lua::host::held_modules(&h.zone),
        [MODULE.to_string()]
    );
    let ok = h.chat(op, "?features unblock");
    assert!(ok.iter().any(|t| t.contains("no longer blocked")), "{ok:?}");
    assert!(oss_server::lua::host::held_modules(&h.zone).is_empty());
    let status = h.chat(op, "?luastatus");
    assert!(
        status
            .iter()
            .any(|t| t == &format!("{MODULE} [no pack]: running")),
        "{status:?}"
    );
}

/// The `PACK_LIST_ADD` frames among `packets`.
fn list_adds<F>(packets: &[(Vec<u8>, F)]) -> Vec<ext::PackListAdd> {
    packets
        .iter()
        .filter(|(d, _)| d.first() == Some(&ext::TYPE))
        .filter_map(|(d, _)| Frame::decode(d, Via::Sized).ok())
        .filter_map(|f| match f.message {
            Message::PackListAdd(a) => Some(a),
            _ => None,
        })
        .collect()
}

#[test]
fn a_pack_list_client_hears_of_the_pack_only_once_the_install_succeeds() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join_with(
        "list-pilot",
        "turf",
        Some(Capabilities {
            pack_list: true,
            ..Capabilities::default()
        }),
    );
    h.lo.take(p);
    let with_pack = || {
        bundle(&Spec {
            pack: true,
            ..Spec::default()
        })
    };
    // rolled back: never announced
    h.says(Says::Failed);
    let e = h
        .install(install_req(with_pack(), "0.1.0"))
        .expect_err("start failed");
    assert_eq!(e.code, "start_failed");
    h.tick(2);
    assert!(list_adds(&h.lo.take(p)).is_empty(), "a rolled-back pack");
    // succeeded: announced, once
    h.says(Says::Running);
    h.install(install_req(with_pack(), "0.1.0"))
        .expect("installed");
    h.tick(2);
    let adds = list_adds(&h.lo.take(p));
    let ids: Vec<&str> = adds
        .iter()
        .flat_map(|a| a.packs.iter().map(|e| e.pack.id.as_str()))
        .collect();
    assert_eq!(ids, [PACK], "{adds:?}");
    assert_eq!(
        oss_server::modules::extension::announce_catalogue(&mut h.zone),
        0,
        "told once"
    );
}

/// How an operator reloads in [`reload_announces_only_when_no_op_could_roll_back`].
#[derive(Clone, Copy, Debug)]
enum Reload {
    /// `features::operator_reload` itself.
    Direct,
    /// The `CheckModifiedFilesInterval` timer.
    Timer,
    /// `?reloadconf` from a staff member.
    Command,
}

/// Each reload path tells a `pack_list` client of a pack an operator lists
/// by hand, tells no one while an install waiting in `starting` (which has
/// listed its own pack) could still roll back, and tells nothing twice.
fn reload_announces_only_when_no_op_could_roll_back(how: Reload) {
    use oss_server::modules::features::{may_roll_back, operator_reload};
    let dir = temp_zone();
    let global = dir.0.join("conf/global.conf");
    let mut text = std::fs::read_to_string(&global).expect("global");
    // the timer only where it is what reloads
    let interval = if matches!(how, Reload::Timer) { 5 } else { 0 };
    text.push_str(&format!(
        "[Config]\nCheckModifiedFilesInterval = {interval}\n"
    ));
    std::fs::write(&global, text).expect("global");
    // as in hot_reload.rs: the harness's logins all get [default]
    let groups = dir.0.join("conf/groupdef.conf");
    let g = std::fs::read_to_string(&groups).expect("groupdef");
    std::fs::write(
        &groups,
        g.replace("[default]\n", "[default]\ncmd_reloadconf = 1\n"),
    )
    .expect("groupdef");
    let mut h = H::new(&dir);
    let op = h.join("zone-op", "turf");
    let p = h.join_with(
        "list-pilot",
        "turf",
        Some(Capabilities {
            pack_list: true,
            ..Capabilities::default()
        }),
    );
    h.lo.take(p);
    let reload = |h: &mut H| {
        match how {
            Reload::Direct => {
                operator_reload(&mut h.zone);
            }
            Reload::Timer => {}
            Reload::Command => {
                let said = h.chat(op, "?reloadconf");
                assert!(said.iter().any(|t| t.starts_with("Reloaded")), "{said:?}");
            }
        }
        h.tick(6);
    };
    let ids = |h: &mut H| -> Vec<String> {
        list_adds(&h.lo.take(p))
            .iter()
            .flat_map(|a| a.packs.iter().map(|e| e.pack.id.clone()))
            .collect()
    };
    // an operator lists a pack by hand: the reload announces it
    let hand = "example.hand-hud";
    std::fs::create_dir_all(dir.0.join("packs")).expect("packs");
    std::fs::write(
        dir.0.join(format!("packs/{hand}-1.0.0.zip")),
        pack_archive::build_archive(hand, "1.0.0", "", &[]),
    )
    .expect("pack");
    let mut text = std::fs::read_to_string(&global).expect("global");
    text.push_str(&format!("[Packs]\nOptional = {hand} 1.0.0\n"));
    std::fs::write(&global, text).expect("global");
    assert!(!may_roll_back(&h.zone));
    reload(&mut h);
    assert_eq!(ids(&mut h), [hand], "{how:?}");
    reload(&mut h);
    assert!(
        ids(&mut h).is_empty(),
        "{how:?}: a second reload tells nothing"
    );

    // an install waiting in `starting` has listed its pack, and may still
    // roll back: a reload then tells no one
    h.says(Says::Nothing);
    let (s, done) = slot();
    ops::install(
        &mut h.zone,
        Who::default(),
        install_req(
            bundle(&Spec {
                pack: true,
                ..Spec::default()
            }),
            "0.1.0",
        ),
        done,
    );
    h.tick(1);
    assert!(take(&s).is_none(), "still starting");
    assert!(may_roll_back(&h.zone));
    assert!(
        std::fs::read_to_string(&global)
            .expect("global")
            .contains(PACK)
    );
    // touched, so the reload has a changed file to re-read
    let text = std::fs::read_to_string(&global).expect("global");
    std::fs::write(&global, format!("{text}; touched\n")).expect("global");
    reload(&mut h);
    assert!(take(&s).is_none(), "still starting after the reload");
    assert!(
        ids(&mut h).is_empty(),
        "{how:?}: nothing while it may roll back"
    );

    // it succeeds: its own success announces the pack, once
    h.says(Says::Running);
    h.wait(&s).expect("installed");
    assert!(!may_roll_back(&h.zone));
    h.tick(2);
    assert_eq!(ids(&mut h), [PACK], "{how:?}");
    reload(&mut h);
    assert!(ids(&mut h).is_empty(), "{how:?}: told once");
}

#[test]
fn operator_reload_announces_only_when_no_feature_op_could_roll_back() {
    reload_announces_only_when_no_op_could_roll_back(Reload::Direct);
}

#[test]
fn the_reload_timer_announces_only_when_no_feature_op_could_roll_back() {
    reload_announces_only_when_no_op_could_roll_back(Reload::Timer);
}

#[test]
fn reloadconf_announces_only_when_no_feature_op_could_roll_back() {
    reload_announces_only_when_no_op_could_roll_back(Reload::Command);
}

/// zone-link 0.5.0: in an owner arena a feature's pack is always Optional,
/// even where another arena requires it, and an update keeps it so.
#[test]
fn a_pack_required_elsewhere_stays_optional_in_an_owner_arena_after_an_update() {
    let dir = temp_zone();
    std::fs::create_dir_all(dir.0.join("arenas/duel")).expect("mkdir");
    std::fs::write(dir.0.join("arenas/duel/arena.conf"), ARENA_CONF).expect("duel");
    let mut h = H::new(&dir);
    let mut req = install_req(
        bundle(&Spec {
            pack: true,
            ..Spec::default()
        }),
        "0.1.0",
    );
    req.pack_required = true;
    h.install(req).expect("0.1");
    // the owner of duel installs it there too (as install_arena_feature does)
    let p = paths(&dir);
    let mut records = store::read_records(&p).expect("records");
    let r = records.get_mut(ID).expect("record");
    r.arenas.push("duel".into());
    r.owner_arenas.push("duel".into());
    let duel = r.settings["turf"].clone();
    r.settings.insert("duel".into(), duel);
    std::fs::write(p.records(), store::records_bytes(&records).expect("bytes")).expect("write");
    ops::render_records(&mut h.zone).expect("render");
    h.update(update_req("0.2.0")).expect("0.2");

    let record = &store::read_records(&p).expect("records")[ID];
    assert_eq!(record.owner_arenas, ["duel"], "kept by the update");
    assert!(record.pack.as_ref().is_some_and(|k| k.required));
    let turf = read(&dir, "arenas/turf/arena.conf");
    let duel = read(&dir, "arenas/duel/arena.conf");
    let want = format!("{PACK} 0.2.0");
    let line = |text: &str, key: &str| {
        text.lines()
            .find(|l| l.starts_with(&format!("Packs:{key} =")) && l.contains(PACK))
            .map(str::to_owned)
    };
    assert!(
        line(&turf, "Required").is_some_and(|l| l.contains(&want)),
        "{turf}"
    );
    assert!(line(&duel, "Required").is_none(), "{duel}");
    assert!(
        line(&duel, "Optional").is_some_and(|l| l.contains(&want)),
        "{duel}"
    );
}

/// A feature whose pack id starts with `owner.`, which owner packs keep,
/// is refused (`pack_conflict`, zone-link 0.8.0) at `checking`, before
/// `unmet`, and changes nothing.
#[test]
fn a_feature_never_takes_an_owner_pack_id() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let before = tree(&dir.0);
    let spec = Spec {
        pack: true,
        pack_id: "owner.turf.hud",
        // unmet too: pack_conflict comes first
        requires_server: "server = [\"ledger>=99\"]",
        ..Spec::default()
    };
    let e = h
        .install(install_req(bundle(&spec), "0.1.0"))
        .expect_err("refused");
    assert_eq!((e.code, e.stage), ("pack_conflict", Some("checking")));
    assert_eq!(tree(&dir.0), before);
}

/// One pack per id (oss-server#265, zone-link 0.17.0): a feature whose pack
/// the zone's own global `[Packs]` lists at another version is refused
/// (`pack_conflict`) at `checking`, changing nothing: players would get both
/// copies. The same version installs (the zone already serves that archive),
/// and an update over the store's own line for the earlier version installs
/// too: that line is the store's, not the zone's.
#[test]
fn a_feature_whose_pack_the_zone_offers_at_another_version_is_refused() {
    let dir = temp_zone();
    let global = dir.0.join("conf/global.conf");
    let own = std::fs::read_to_string(&global).expect("global.conf");
    std::fs::write(&global, format!("{own}[Packs]\nOptional = {PACK} 9.0.0\n")).expect("write");
    let mut h = H::new(&dir);
    let before = tree(&dir.0);
    let with_pack = |version| {
        bundle(&Spec {
            version,
            pack: true,
            ..Spec::default()
        })
    };
    let e = h
        .install(install_req(with_pack("0.1.0"), "0.1.0"))
        .expect_err("refused");
    assert_eq!((e.code, e.stage), ("pack_conflict", Some("checking")));
    assert!(
        e.message.contains(&format!("{PACK} 9.0.0"))
            && e.message.contains(&format!("{PACK} 0.1.0")),
        "{}",
        e.message
    );
    assert_eq!(tree(&dir.0), before);
    // check_feature says the same
    let e = ops::check(&h.zone, &install_req(with_pack("0.1.0"), "0.1.0")).expect_err("check");
    assert_eq!(e.code, "pack_conflict");

    // the zone offering the same version is no conflict
    std::fs::write(&global, format!("{own}[Packs]\nOptional = {PACK} 0.1.0\n")).expect("write");
    std::fs::create_dir_all(dir.0.join("packs")).expect("mkdir");
    std::fs::write(
        dir.0.join(format!("packs/{PACK}-0.1.0.zip")),
        pack_zip("0.1.0"),
    )
    .expect("zip");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.install(install_req(with_pack("0.1.0"), "0.1.0"))
        .expect("the same version installs");

    // a zone without its own entry: the store lists 0.1.0, and 0.2.0 updates
    let dir = temp_zone();
    let mut h = H::new(&dir);
    h.install(install_req(with_pack("0.1.0"), "0.1.0"))
        .expect("0.1");
    assert!(read(&dir, "conf/global.conf").contains(&format!("{PACK} 0.1.0")));
    h.update(update_req("0.2.0"))
        .expect("the store's own line is no conflict");
}

/// `arena_content` lists an arena's owner features in the order they were
/// first installed in it, not by id.
#[test]
fn an_arenas_owner_features_come_in_the_order_first_installed() {
    let dir = temp_zone();
    let h = H::new(&dir);
    let record = |id: &str, order: u64| {
        format!(
            r#""{id}": {{"id": "{id}", "version": "1.0.0", "sha256": "00", "name": "{id}", "module": null, "pack": null,
            "scope": "arena", "arenas": ["turf"], "requires_features": [],
            "uses": {{"ledger": null, "store": "none", "scope": []}}, "settings": {{"turf": {{}}}},
            "owner_arenas": ["turf"], "owner_order": {{"turf": {order}}}}}"#
        )
    };
    let text = format!(
        "{{{}, {}}}",
        record("example.alpha", 2),
        record("example.zeta", 1)
    );
    let p = paths(&dir);
    std::fs::create_dir_all(p.records().parent().expect("parent")).expect("mkdir");
    std::fs::write(p.records(), text).expect("records");
    let ids: Vec<String> = ops::owner_entries(&h.zone, "turf")
        .into_iter()
        .map(|(r, _)| r.id)
        .collect();
    assert_eq!(ids, ["example.zeta", "example.alpha"]);
}

// ---- pack-only bundles (feature-bundle 0.3.0) ---------------------------------

fn pack_only(version: &str) -> Bundle {
    bundle(&Spec {
        version,
        pack: true,
        module: false,
        ..Spec::default()
    })
}

#[test]
fn a_pack_only_bundle_installs_updates_and_removes_only_its_pack() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("zone-op", "turf");
    let before = tree(&dir.0);
    let mut req = install_req(pack_only("0.1.0"), "0.1.0");
    req.settings.clear();
    req.pack_required = true;
    h.install(req).expect("installed");
    let turf = read(&dir, "arenas/turf/arena.conf");
    assert!(
        turf.contains(&format!("Packs:Required = {PACK} 0.1.0\n")),
        "listed as the install asked: {turf}"
    );
    assert!(dir.0.join(format!("packs/{PACK}-0.1.0.zip")).is_file());
    assert!(!turf.contains(MODULE), "nothing runs: {turf}");
    let status = h.chat(p, "?luastatus");
    assert!(!status.iter().any(|t| t.starts_with(MODULE)), "{status:?}");
    // a setting is unknown: it has no module
    let mut bad = update_req("0.2.0");
    bad.bundle = pack_only("0.2.0");
    bad.settings = BTreeMap::from([("RoundSecs".into(), Some("240".into()))]);
    assert_eq!(h.update(bad).expect_err("no settings").code, "bad_settings");

    let mut up = update_req("0.2.0");
    up.bundle = pack_only("0.2.0");
    h.update(up).expect("updated");
    let turf = read(&dir, "arenas/turf/arena.conf");
    assert!(
        turf.contains(&format!("Packs:Required = {PACK} 0.2.0\n")) && !turf.contains("0.1.0"),
        "the new pack in place of the old, Required as before: {turf}"
    );
    assert!(dir.0.join(format!("packs/{PACK}-0.2.0.zip")).is_file());

    h.remove(Remove {
        id: ID.into(),
        delete_data: false,
        confirm: None,
    })
    .expect("removed");
    let mut after = tree(&dir.0);
    after.remove(&format!("packs/{PACK}-0.1.0.zip"));
    after.remove(&format!("packs/{PACK}-0.2.0.zip"));
    assert_eq!(
        after, before,
        "unlisted everywhere; archives stay until restart"
    );
}

#[test]
fn a_pack_only_feature_installs_zone_wide_and_an_update_may_add_a_module_but_not_drop_one() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    h.join("zone-op", "turf");
    let mut req = install_req(pack_only("0.1.0"), "0.1.0");
    req.settings.clear();
    req.scope = Scope::Zone;
    h.install(req).expect("installed");
    let default = read(&dir, "arenas/(default)/arena.conf");
    assert!(
        default.contains(&format!("Packs:Optional = {PACK} 0.1.0\n")),
        "{default}"
    );
    // no module id to keep: the update to a version with a module is checked
    // as an install is
    h.update(update_req("0.2.0")).expect("a module added");
    assert!(read(&dir, "arenas/(default)/arena.conf").contains("Lua:Modules = beacon_run\n"));
    // and back to pack-only drops the module: module_changed
    let mut back = update_req("0.3.0");
    back.bundle = pack_only("0.3.0");
    let e = h.update(back).expect_err("module dropped");
    assert_eq!((e.code, e.stage), ("unmet", Some("checking")));
    assert_eq!(e.detail.unmet[0].kind, "module_changed");
}

#[cfg(unix)]
#[test]
fn a_pack_only_install_that_fails_to_place_its_pack_is_rolled_back() {
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_zone();
    let mut h = H::new(&dir);
    h.join("zone-op", "turf");
    let packs = dir.0.join("packs");
    std::fs::create_dir_all(&packs).expect("mkdir");
    let before = tree(&dir.0);
    let mode = |m: u32| {
        std::fs::set_permissions(&packs, std::fs::Permissions::from_mode(m)).expect("chmod");
    };
    mode(0o555);
    let mut req = install_req(pack_only("0.1.0"), "0.1.0");
    req.settings.clear();
    let got = h.install(req);
    mode(0o755);
    let e = got.expect_err("the pack can't be put in the zone");
    assert_eq!(e.stage, Some("installing"), "{e:?}");
    assert!(e.rolled_back, "{e:?}");
    let mut after = tree(&dir.0);
    after.remove(&format!("packs/{PACK}-0.1.0.zip"));
    assert_eq!(after, before, "nothing listed, nothing recorded");
    assert!(
        !store::read_records(&paths(&dir))
            .expect("records")
            .contains_key(ID)
    );
}

// ---- pack choices (zone-link 0.9.0) ---------------------------------------------

const LAYOUTS: &str = "[[layout]]\nid = \"classic\"\nname = \"Classic\"\ndescription = \"The usual.\"\n\n[[layout]]\nid = \"minimal\"\nname = \"Minimal\"\ndescription = \"Less.\"\n";
const CHOICE: &str = "[pack_settings]\nlayout = { type = \"choice\", from = \"layouts\" }\n";

fn layout_spec(version: &'static str) -> Spec<'static> {
    Spec {
        version,
        pack: true,
        pack_extra: LAYOUTS,
        feature_extra: CHOICE,
        ..Spec::default()
    }
}

/// The pack's store for arena `turf`.
fn turf_store(h: &H) -> oss_proto::ext::settings::Store {
    let dir = oss_server::modules::packsettings::store_dir(&h.zone).expect("store dir");
    let path = oss_server::modules::packsettings::settings_path(&dir, "turf", PACK);
    oss_server::modules::packsettings::read_file(&path).expect("readable")
}

fn layout_of(s: &oss_proto::ext::settings::Store) -> Option<String> {
    s.entries
        .get("feature.layout")
        .map(|v| String::from_utf8_lossy(v).into_owned())
}

#[test]
fn a_layout_goes_to_the_packs_store_and_a_rollback_puts_it_back_as_a_new_revision() {
    let dir = temp_zone();
    let mut h = H::build(&dir, true, &["packsettings"]);
    h.join("zone-op", "turf");
    let mut req = install_req(bundle(&layout_spec("0.1.0")), "0.1.0");
    req.settings.insert("layout".into(), "minimal".into());
    h.install(req).expect("installed");
    let s = turf_store(&h);
    assert_eq!(layout_of(&s).as_deref(), Some("minimal"));
    assert_eq!(s.revision, 1);
    // the module's config has its own settings only
    let conf = read(&dir, "arenas/turf/arena.conf");
    assert!(conf.contains("RoundSecs"), "{conf}");
    assert!(!conf.to_lowercase().contains("layout"), "{conf}");

    // an update that sets another layout and fails to start
    h.says(Says::Failed);
    let mut up = update_req("0.2.0");
    up.bundle = bundle(&layout_spec("0.2.0"));
    up.settings.insert("layout".into(), Some("classic".into()));
    let e = h.update(up).expect_err("rolled back");
    assert_eq!((e.code, e.rolled_back), ("start_failed", true), "{e:?}");
    let s = turf_store(&h);
    assert_eq!(
        layout_of(&s).as_deref(),
        Some("minimal"),
        "the layout is back"
    );
    assert_eq!(s.revision, 3, "the write and the rollback each a revision");

    // a layout not in the pack is refused before anything changes
    h.says(Says::Running);
    let mut up = update_req("0.2.0");
    up.bundle = bundle(&layout_spec("0.2.0"));
    up.settings.insert("layout".into(), Some("Classic".into()));
    let e = h.update(up).expect_err("not a layout");
    assert_eq!(e.code, "bad_settings", "{e:?}");
    assert_eq!(turf_store(&h).revision, 3);

    // removing the feature deletes the key, keeping the revision going
    h.remove(Remove {
        id: ID.into(),
        delete_data: false,
        confirm: None,
    })
    .expect("removed");
    let s = turf_store(&h);
    assert_eq!(layout_of(&s), None);
    assert_eq!(s.revision, 4);
}

#[test]
fn a_rollback_at_start_puts_a_stores_keys_back_as_a_new_revision() {
    let dir = temp_zone();
    let mut h = H::build(&dir, true, &["packsettings"]);
    let mut req = install_req(bundle(&layout_spec("0.1.0")), "0.1.0");
    req.settings.insert("layout".into(), "minimal".into());
    h.install(req).expect("installed");
    // a journal for an op that wrote `classic`, as a crash would leave it
    let path = {
        let d = oss_server::modules::packsettings::store_dir(&h.zone).expect("dir");
        oss_server::modules::packsettings::settings_path(&d, "turf", PACK)
    };
    let old = std::fs::read(&path).expect("store file");
    let mut next = turf_store(&h);
    next.entries
        .insert("feature.layout".into(), b"classic".to_vec());
    next.revision += 1;
    std::fs::write(
        &path,
        oss_server::modules::packsettings::encode_file(&next).expect("bytes"),
    )
    .expect("write");
    let p = paths(&dir);
    let j = store::Journal {
        op: "configure_feature".into(),
        id: ID.into(),
        snapshot: vec![store::Saved {
            path: path.clone(),
            old: Some(pack_archive::hex(&old)),
        }],
        live: Vec::new(),
        added_dirs: Vec::new(),
        added_archive: None,
        modules: Vec::new(),
        stores: vec![path.clone()],
    };
    store::write_journal(&p, &j).expect("journal");
    drop(h);
    let h = H::build(&dir, true, &["packsettings"]);
    let s = turf_store(&h);
    assert_eq!(layout_of(&s).as_deref(), Some("minimal"));
    assert_eq!(s.revision, 3);
    assert!(!p.journal().exists(), "the journal goes");
}

#[test]
fn an_arena_created_after_the_install_gets_its_layout_without_another_op() {
    let dir = temp_zone();
    let mut h = H::build(&dir, true, &["packsettings"]);
    let mut req = install_req(bundle(&layout_spec("0.1.0")), "0.1.0");
    req.scope = Scope::Zone;
    req.settings.insert("layout".into(), "minimal".into());
    h.install(req).expect("installed");
    let dir_of = |h: &H| oss_server::modules::packsettings::store_dir(&h.zone).expect("dir");
    let duel = oss_server::modules::packsettings::settings_path(&dir_of(&h), "duel", PACK);
    assert!(!duel.exists(), "no arena duel yet");
    h.join("pilot", "duel1");
    h.tick(2);
    let s = oss_server::modules::packsettings::read_file(&duel).expect("readable");
    assert_eq!(layout_of(&s).as_deref(), Some("minimal"));
    assert_eq!(s.revision, 1);
    assert!(!paths(&dir).journal().exists(), "the journal goes");
    // entering again changes nothing
    h.join("other", "duel2");
    h.tick(2);
    let again = oss_server::modules::packsettings::read_file(&duel).expect("readable");
    assert_eq!(again.revision, 1);
}

// ---- pack signature files at start (zone-link 0.42.0, Applying) --------------

/// Puts a signature file beside `version`'s archive, as a verified install
/// or update leaves one (or an operator does: start-up doesn't ask which).
fn put_signature(p: &store::Paths, version: &str) -> PathBuf {
    let sig = p.pack_signature(PACK, version);
    std::fs::write(&sig, format!("a signature for {version}\n")).expect("sig");
    sig
}

/// A removal and an update to another pack leave the old archive and its
/// signature file while the zone runs; at the next start, nothing names the
/// archive, so both go, and the new version's pair stays.
#[test]
fn an_unnamed_archive_and_its_signature_go_at_start() {
    // a removal
    let dir = temp_zone();
    let p = paths(&dir);
    let (zip, sig) = {
        let mut h = H::new(&dir);
        h.install(install_req(
            bundle(&Spec {
                pack: true,
                ..Spec::default()
            }),
            "0.1.0",
        ))
        .expect("installed");
        let sig = put_signature(&p, "0.1.0");
        h.remove(Remove {
            id: ID.into(),
            delete_data: false,
            confirm: None,
        })
        .expect("removed");
        let zip = p.pack_archive(PACK, "0.1.0");
        assert!(
            zip.is_file() && sig.is_file(),
            "both stay while the zone runs"
        );
        (zip, sig)
    };
    let _h = H::new(&dir);
    assert!(!zip.exists(), "nothing names it: deleted at start");
    assert!(!sig.exists(), "its signature goes with it");

    // an update to another pack version
    let dir = temp_zone();
    let p = paths(&dir);
    let (old_zip, old_sig, new_sig) = {
        let mut h = H::new(&dir);
        h.install(install_req(
            bundle(&Spec {
                pack: true,
                ..Spec::default()
            }),
            "0.1.0",
        ))
        .expect("installed");
        let old_sig = put_signature(&p, "0.1.0");
        h.update(update_req("0.2.0")).expect("updated");
        let new_sig = put_signature(&p, "0.2.0");
        let old_zip = p.pack_archive(PACK, "0.1.0");
        assert!(
            old_zip.is_file() && old_sig.is_file(),
            "both stay while the zone runs"
        );
        (old_zip, old_sig, new_sig)
    };
    let _h = H::new(&dir);
    assert!(!old_zip.exists(), "nothing names it: deleted at start");
    assert!(!old_sig.exists(), "its signature goes with it");
    assert!(
        p.pack_archive(PACK, "0.2.0").is_file(),
        "the feature names it"
    );
    assert!(new_sig.is_file(), "and its signature stays");
}

/// An archive that the zone's own `[Packs]` or another installed feature
/// still names keeps its signature file at start, once the feature that
/// brought it is removed.
#[test]
fn a_named_archive_keeps_its_signature_at_start() {
    let with_pack = || {
        bundle(&Spec {
            pack: true,
            ..Spec::default()
        })
    };
    let remove = |h: &mut H| {
        h.remove(Remove {
            id: ID.into(),
            delete_data: false,
            confirm: None,
        })
        .expect("removed");
    };

    // named by the zone's own [Packs]
    let dir = temp_zone();
    let p = paths(&dir);
    let global = dir.0.join("conf/global.conf");
    let own = std::fs::read_to_string(&global).expect("global.conf");
    std::fs::write(&global, format!("{own}[Packs]\nOptional = {PACK} 0.1.0\n")).expect("write");
    std::fs::create_dir_all(&p.pack_dir).expect("mkdir");
    std::fs::write(p.pack_archive(PACK, "0.1.0"), pack_zip("0.1.0")).expect("zip");
    let sig = {
        let mut h = H::new(&dir);
        h.install(install_req(with_pack(), "0.1.0"))
            .expect("installed");
        let sig = put_signature(&p, "0.1.0");
        remove(&mut h);
        sig
    };
    let _h = H::new(&dir);
    assert!(p.pack_archive(PACK, "0.1.0").is_file(), "[Packs] names it");
    assert!(sig.is_file(), "so its signature stays");

    // named by another installed feature
    let dir = temp_zone();
    let p = paths(&dir);
    let sig = {
        let mut h = H::new(&dir);
        h.install(install_req(with_pack(), "0.1.0"))
            .expect("installed");
        let sig = put_signature(&p, "0.1.0");
        // another feature using the same archive, as its record says
        let mut records = store::read_records(&p).expect("records");
        let mut other = records[ID].clone();
        other.id = "example.other".into();
        other.module = None;
        records.insert(other.id.clone(), other);
        std::fs::write(
            p.records(),
            store::records_bytes(&records).expect("not empty"),
        )
        .expect("records");
        remove(&mut h);
        sig
    };
    let _h = H::new(&dir);
    assert!(
        p.pack_archive(PACK, "0.1.0").is_file(),
        "another feature names it"
    );
    assert!(sig.is_file(), "so its signature stays");
}
