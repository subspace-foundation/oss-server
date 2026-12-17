//! A zone pack's look values in a zone (zone-link 0.23.0, Zone packs), past
//! what the vectors cover: the stores brought into line at start and when an
//! arena comes into existence, a pack taken off the list, and a failed write
//! rolled back. The pack is the vectors' `example.zone-hud`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::features::ops::{
    self, Bundle, Change, ConfigureZonePack, Install, OpError, Scope, Who,
};
use oss_server::modules::features::store;
use oss_server::modules::features::{WriteCheck, WriteCheckSource};
use oss_server::modules::packsettings;
use oss_server::net::Loopback;
use oss_server::player::ClientKind;
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const PACK: &str = "example.zone-hud";
const ARCHIVE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/vectors/extensions/fixtures/zone-link/example.zone-hud-1.0.0.zip"
);
const LISTED: &str = "[Packs]\nRequired = example.zone-hud 1.0.0\n";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A zone serving the pack, its values zone-wide (one the pack does not
/// read) and in `duel`.
fn temp_zone() -> TempDir {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-zone-packs-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("conf/global.conf", LISTED.as_bytes().to_vec()),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        ("conf/groupdef.conf", b"[default]\ncmd_go = 1\n".to_vec()),
        (
            "arenas/(default)/arena.conf",
            b"[Lua]\nModules =\n[Look:example.zone-hud]\nlook.credits = top_right\nlook.banner = neon\n"
                .to_vec(),
        ),
        (
            "arenas/duel/arena.conf",
            b"[Lua]\nModules =\n[Look:example.zone-hud]\nlook.Notices = 0\n".to_vec(),
        ),
        (
            "packs/example.zone-hud-1.0.0.zip",
            std::fs::read(ARCHIVE).expect("archive"),
        ),
    ];
    for (path, data) in files {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    TempDir(dir)
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    /// The zone with `modules` after the defaults, in that order.
    fn new(dir: &TempDir, modules: &[&'static str]) -> Self {
        let mut all: Vec<&str> = DEFAULT_MODULES.to_vec();
        all.extend(modules);
        let zone = ServerBuilder::new(&dir.0)
            .modules(all)
            .build_zone()
            .expect("zone");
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

    /// A player enters `arena`, creating it.
    fn enter(&mut self, name: &str, arena: &str) {
        let p = core_mod::new_connection(&mut self.zone, ClientKind::Vie, None).expect("slot");
        let mut buf = Vec::new();
        Login {
            kind: c2s::kind::LOGIN,
            name: FixedStr::new(name.as_bytes()),
            password: FixedStr::new(b"x"),
            machine_id: 1,
            connect_type: 4,
            client_version: 134,
            field444: 444,
            permission_id: 1,
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(10);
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
    }

    /// The `look.` keys of the pack's store for arenas named `base`.
    fn store(&mut self, base: &str) -> BTreeMap<String, String> {
        packsettings::current_base(&mut self.zone, base, PACK)
            .entries
            .into_iter()
            .filter(|(k, _)| k.starts_with("look."))
            .map(|(k, v)| (k, String::from_utf8_lossy(&v).into_owned()))
            .collect()
    }

    fn configure(
        &mut self,
        target: &str,
        settings: &[(&str, Option<&str>)],
    ) -> Result<(Vec<Change>, serde_json::Value), OpError> {
        type Answer = Result<(Vec<Change>, serde_json::Value), OpError>;
        let slot: Arc<Mutex<Option<Answer>>> = Arc::default();
        let s2 = slot.clone();
        ops::configure_zone_pack(
            &mut self.zone,
            Who::default(),
            ConfigureZonePack {
                pack_id: PACK.into(),
                target: target.into(),
                settings: settings
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.map(str::to_owned)))
                    .collect(),
                preview: false,
            },
            Box::new(move |_, r| *s2.lock().expect("lock") = Some(r)),
        );
        for _ in 0..100 {
            if let Some(r) = slot.lock().expect("lock").take() {
                return r;
            }
            self.tick(1);
        }
        panic!("the op never answered");
    }
}

fn keys(list: &[(&str, &str)]) -> BTreeMap<String, String> {
    list.iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn read(dir: &TempDir, path: &str) -> String {
    std::fs::read_to_string(dir.0.join(path)).expect("read")
}

/// No token of `s` is an absolute path: none starts with `/`, and none has
/// a drive letter (`C:`).
fn no_absolute_path(s: &str) {
    for token in s.split_whitespace() {
        assert!(!token.starts_with('/'), "absolute path in {s:?}");
        let b = token.as_bytes();
        assert!(
            !(b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic()),
            "drive letter in {s:?}"
        );
    }
}

#[test]
fn the_stores_get_the_values_at_start_and_a_new_arena_gets_the_zone_s() {
    let dir = temp_zone();
    let mut h = H::new(&dir, &["extension", "packsettings", "features"]);
    // at start, before anyone enters: as the pack spells its keys, without
    // the value it does not read
    assert_eq!(
        h.store("duel"),
        keys(&[("look.credits", "top_right"), ("look.notices", "0")])
    );
    // an arena without a folder of its own, on entry
    h.enter("someone", "race");
    assert_eq!(h.store("race"), keys(&[("look.credits", "top_right")]));
}

#[test]
fn with_the_store_module_after_features_an_arena_gets_them_when_it_exists() {
    let dir = temp_zone();
    // the order of the default zone's modules.conf
    let mut h = H::new(&dir, &["extension", "features", "packsettings"]);
    h.enter("someone", "duel");
    assert_eq!(
        h.store("duel"),
        keys(&[("look.credits", "top_right"), ("look.notices", "0")])
    );
}

#[test]
fn a_pack_off_the_list_has_its_keys_deleted_and_its_values_kept() {
    let dir = temp_zone();
    {
        let mut h = H::new(&dir, &["extension", "packsettings", "features"]);
        assert!(!h.store("duel").is_empty());
    }
    std::fs::write(dir.0.join("conf/global.conf"), "").expect("global");
    let mut h = H::new(&dir, &["extension", "packsettings", "features"]);
    assert_eq!(h.store("duel"), BTreeMap::new());
    assert!(read(&dir, "arenas/duel/arena.conf").contains("look.Notices = 0"));
    // listed again (with its archive, which the start deleted as one
    // nothing named), the values come back
    std::fs::write(dir.0.join("conf/global.conf"), LISTED).expect("global");
    std::fs::write(
        dir.0.join("packs/example.zone-hud-1.0.0.zip"),
        std::fs::read(ARCHIVE).expect("archive"),
    )
    .expect("archive");
    drop(h);
    let mut h = H::new(&dir, &["extension", "packsettings", "features"]);
    assert_eq!(
        h.store("duel"),
        keys(&[("look.credits", "top_right"), ("look.notices", "0")])
    );
}

#[test]
fn an_arena_without_a_file_gets_one_that_keeps_its_configuration() {
    let dir = temp_zone();
    let mut h = H::new(&dir, &["extension", "packsettings", "features"]);
    h.enter("someone", "race");
    let (changes, pack) = h
        .configure("race", &[("look.notices", Some("0"))])
        .expect("configured");
    assert_eq!(changes.len(), 1);
    assert_eq!(pack["settings"]["race"]["look.notices"], "0");
    assert_eq!(
        read(&dir, "arenas/race/arena.conf"),
        "#include arenas/(default)/arena.conf\n[Look:example.zone-hud]\nlook.notices = 0\n"
    );
    assert_eq!(
        h.store("race"),
        keys(&[("look.credits", "top_right"), ("look.notices", "0")])
    );
}

#[test]
fn a_failed_store_write_is_rolled_back() {
    let dir = temp_zone();
    let mut h = H::new(&dir, &["extension", "packsettings", "features"]);
    let conf = read(&dir, "arenas/duel/arena.conf");
    let store_dir = packsettings::store_dir(&h.zone).expect("store dir");
    let file = packsettings::settings_path(&store_dir, "duel", PACK);
    let before = std::fs::read(&file).expect("store");
    // the store's write goes through a temporary file: a folder there
    let name = file.file_name().expect("name").to_string_lossy();
    let tmp = file.with_file_name(format!(".{name}.features-tmp"));
    std::fs::create_dir_all(&tmp).expect("in the way");
    let e = h
        .configure("duel", &[("look.notices", Some("1"))])
        .expect_err("failed");
    assert_eq!(
        (e.code, e.stage, e.rolled_back),
        ("internal", Some("installing"), true),
        "{e:?}"
    );
    assert_eq!(read(&dir, "arenas/duel/arena.conf"), conf);
    assert_eq!(std::fs::read(&file).expect("store"), before);
    let p = ops::paths(&h.zone);
    assert!(!p.journal().exists());
    assert!(!store::is_blocked(&p));
    let last = store::read_audit(&p).pop().expect("audit");
    assert_eq!(
        (last.op.as_str(), last.id.as_str(), last.result.as_str()),
        ("configure_zone_pack", PACK, "internal")
    );
}

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/vectors/extensions/fixtures/zone-link"
);
/// The vectors' key, which signed their bundles.
const VECTOR_KEY: &str = "b35975e6bf4132db218df12e1f400b0fc4a522f281876a26b0ace680051da6be";
const LOOK_RACE_SIG: &str = "feature-bundle-signature 1\nkey b35975e6bf4132db218df12e1f400b0fc4a522f281876a26b0ace680051da6be\nsig 22698216d517b520f02e2f7647dfc0a258c2e30eedd415afcfbf2e33e6a866bbe764ea3a8f9f1c2e2c91db737970ff5495530ab335acbf2526bb3c21a5a45704\n";

#[test]
fn an_arena_named_like_a_featured_one_does_not_mix_the_looks_in_their_store() {
    let dir = temp_zone();
    // example.look-hud is a zone pack, and the pack of example.look-race
    std::fs::write(
        dir.0.join("conf/global.conf"),
        format!(
            "[Packs]\nRequired = example.zone-hud 1.0.0\nOptional = example.look-hud 1.0.0\n[Features]\nKeys = {VECTOR_KEY}\n"
        ),
    )
    .expect("global");
    std::fs::write(
        dir.0.join("packs/example.look-hud-1.0.0.zip"),
        std::fs::read(format!("{FIXTURES}/example.look-hud-1.0.0.zip")).expect("archive"),
    )
    .expect("archive");
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        "[Lua]\nModules =\n[Look:example.look-hud]\nlook.banner = classic\n",
    )
    .expect("default");
    let mut h = H::new(&dir, &["extension", "packsettings", "features", "lua"]);
    let bytes = std::fs::read(format!("{FIXTURES}/look-race-1.0.0.feature.zip")).expect("bundle");
    let slot: Arc<Mutex<Option<Result<store::Record, OpError>>>> = Arc::default();
    let s2 = slot.clone();
    ops::install(
        &mut h.zone,
        Who::default(),
        Install {
            id: "example.look-race".into(),
            version: "1.0.0".into(),
            bundle: Bundle {
                sha256: oss_server::modules::pack_archive::hex(
                    &oss_server::modules::pack_archive::sha256(&bytes),
                ),
                bytes,
                signature: LOOK_RACE_SIG.into(),
            },
            scope: Scope::Arenas(vec!["duel".into()]),
            settings: BTreeMap::from([("look.banner".into(), "neon".into())]),
            pack_required: false,
        },
        Box::new(move |_, r| *s2.lock().expect("lock") = Some(r)),
    );
    for _ in 0..100 {
        if slot.lock().expect("lock").is_some() {
            break;
        }
        h.tick(1);
    }
    let installed = slot.lock().expect("lock").take().expect("answered");
    installed.expect("installed");
    let banner = |h: &mut H, base: &str| {
        packsettings::current_base(&mut h.zone, base, "example.look-hud")
            .entries
            .get("look.banner")
            .map(|v| String::from_utf8_lossy(v).into_owned())
    };
    assert_eq!(banner(&mut h, "duel").as_deref(), Some("neon"));
    // duel2 shares duel's store: it is the feature's, not the zone pack's
    h.enter("someone", "duel2");
    assert_eq!(banner(&mut h, "duel").as_deref(), Some("neon"));
    h.enter("another", "race");
    assert_eq!(banner(&mut h, "race").as_deref(), Some("classic"));
}

#[test]
fn a_text_value_the_config_would_not_keep_is_invalid() {
    let dir = temp_zone();
    std::fs::write(
        dir.0.join("conf/global.conf"),
        "[Packs]\nOptional = example.look-hud 1.0.0\n",
    )
    .expect("global");
    std::fs::write(
        dir.0.join("packs/example.look-hud-1.0.0.zip"),
        std::fs::read(format!("{FIXTURES}/example.look-hud-1.0.0.zip")).expect("archive"),
    )
    .expect("archive");
    let mut h = H::new(&dir, &["extension", "packsettings", "features"]);
    let conf = read(&dir, "arenas/duel/arena.conf");
    // the pack reads each, but a trailing space is not kept by the config,
    // and a trailing backslash would join the next line
    for text in ["GO ", " GO", "GO\\"] {
        let e = configure_pack(&mut h, "example.look-hud", &[("look.capture_text", text)])
            .expect_err("invalid");
        assert_eq!(
            (e.code, e.stage),
            ("bad_settings", Some("checking")),
            "{text:?}"
        );
        assert_eq!(e.detail.settings[0].problem, "invalid", "{text:?}");
    }
    assert_eq!(read(&dir, "arenas/duel/arena.conf"), conf);
    configure_pack(
        &mut h,
        "example.look-hud",
        &[("look.capture_text", "GO {team}")],
    )
    .expect("kept");
}

fn configure_pack(
    h: &mut H,
    pack: &str,
    settings: &[(&str, &str)],
) -> Result<(Vec<Change>, serde_json::Value), OpError> {
    let s: Vec<(&str, Option<&str>)> = settings.iter().map(|(k, v)| (*k, Some(*v))).collect();
    configure_pack_opt(h, pack, &s)
}

fn configure_pack_opt(
    h: &mut H,
    pack: &str,
    settings: &[(&str, Option<&str>)],
) -> Result<(Vec<Change>, serde_json::Value), OpError> {
    type Answer = Result<(Vec<Change>, serde_json::Value), OpError>;
    let slot: Arc<Mutex<Option<Answer>>> = Arc::default();
    let s2 = slot.clone();
    ops::configure_zone_pack(
        &mut h.zone,
        Who::default(),
        ConfigureZonePack {
            pack_id: pack.into(),
            target: "duel".into(),
            settings: settings
                .iter()
                .map(|(k, v)| (k.to_string(), v.map(str::to_owned)))
                .collect(),
            preview: false,
        },
        Box::new(move |_, r| *s2.lock().expect("lock") = Some(r)),
    );
    for _ in 0..100 {
        if let Some(r) = slot.lock().expect("lock").take() {
            return r;
        }
        h.tick(1);
    }
    panic!("the op never answered");
}

/// Two packs listed, both served: example.zone-hud and example.look-hud.
fn two_packs() -> TempDir {
    let dir = temp_zone();
    std::fs::write(
        dir.0.join("conf/global.conf"),
        "[Packs]\nRequired = example.zone-hud 1.0.0\nOptional = example.look-hud 1.0.0\n",
    )
    .expect("global");
    std::fs::write(
        dir.0.join("packs/example.look-hud-1.0.0.zip"),
        std::fs::read(format!("{FIXTURES}/example.look-hud-1.0.0.zip")).expect("archive"),
    )
    .expect("archive");
    dir
}

#[test]
fn a_damaged_store_fails_the_op_that_must_write_it_and_no_other() {
    let dir = two_packs();
    let race = dir.0.join("arenas/race/arena.conf");
    std::fs::create_dir_all(race.parent().expect("parent")).expect("mkdir");
    std::fs::write(&race, "[Lua]\nModules =\n").expect("race");
    let mut h = H::new(&dir, &["extension", "packsettings", "features"]);
    let store_dir = packsettings::store_dir(&h.zone).expect("store dir");
    // the same pack's store in another arena: duel's values don't reach it
    let other = packsettings::settings_path(&store_dir, "race", PACK);
    std::fs::write(&other, b"\xff not a store").expect("damage");
    h.configure("duel", &[("look.credits", Some("hidden"))])
        .expect("race's store is not this op's");
    assert_eq!(std::fs::read(&other).expect("store"), b"\xff not a store");
    let file = packsettings::settings_path(&store_dir, "duel", PACK);
    std::fs::write(&file, b"\xff not a store").expect("damage");
    assert!(packsettings::read_file(&file).is_none(), "damaged");
    // another pack's values go in, the damaged store left as it is
    configure_pack(
        &mut h,
        "example.look-hud",
        &[("look.capture_text", "GO {team}")],
    )
    .expect("another pack");
    assert_eq!(std::fs::read(&file).expect("store"), b"\xff not a store");
    // the pack whose store it is can't be configured: it fails before
    // anything is written, so nothing is rolled back
    let conf = read(&dir, "arenas/duel/arena.conf");
    let e = h
        .configure("duel", &[("look.notices", Some("1"))])
        .expect_err("its store can't be read");
    assert_eq!(
        (e.code, e.stage, e.rolled_back),
        ("internal", Some("installing"), false),
        "{e:?}"
    );
    assert_eq!(read(&dir, "arenas/duel/arena.conf"), conf);
}

#[test]
fn the_unreadable_store_answer_names_no_path() {
    let dir = temp_zone();
    let mut h = H::new(&dir, &["extension", "packsettings", "features"]);
    let store_dir = packsettings::store_dir(&h.zone).expect("store dir");
    let file = packsettings::settings_path(&store_dir, "duel", PACK);
    std::fs::write(&file, b"\xff not a store").expect("damage");
    let e = h
        .configure("duel", &[("look.notices", Some("1"))])
        .expect_err("its store can't be read");
    assert_eq!(
        (e.code, e.stage, e.rolled_back),
        ("internal", Some("installing"), false),
        "{e:?}"
    );
    // the answer names the arena and the pack, and no path
    assert!(e.message.contains("duel"), "{e:?}");
    assert!(e.message.contains(PACK), "{e:?}");
    no_absolute_path(&e.message);
}

#[test]
fn the_targets_listed_are_the_arenas_that_read_each_file() {
    let dir = temp_zone();
    for (folder, value) in [("(public)", "1"), ("duel2", "1"), ("0", "1")] {
        let f = dir.0.join(format!("arenas/{folder}/arena.conf"));
        std::fs::create_dir_all(f.parent().expect("parent")).expect("mkdir");
        std::fs::write(f, format!("[Look:{PACK}]\nlook.notices = {value}\n")).expect("conf");
    }
    let h = H::new(&dir, &["extension", "packsettings", "features"]);
    let list = ops::list_zone_packs(&h.zone);
    let targets: Vec<&String> = list[0]["settings"]
        .as_object()
        .expect("settings")
        .keys()
        .collect();
    // the public arenas' folder as 0; duel2's and 0's folders no arena reads
    assert_eq!(targets, ["0", "duel", "zone"], "{list:?}");
}

#[test]
fn a_kept_value_the_file_would_not_keep_is_refused_not_rewritten() {
    let dir = two_packs();
    // written by hand, last line with no newline: reads as `GO\` only there
    let hand = "[Look:example.look-hud]\nlook.capture_text = GO\\\\";
    std::fs::write(dir.0.join("arenas/duel/arena.conf"), hand).expect("conf");
    let mut h = H::new(&dir, &["extension", "packsettings", "features"]);
    // keys sorting before and after it: either rewrite would change it
    for key in ["look.banner", "look.mode"] {
        let value = if key == "look.mode" { "digits" } else { "neon" };
        let e = configure_pack(&mut h, "example.look-hud", &[(key, value)])
            .expect_err("the kept value can't be written again");
        assert_eq!(
            (e.code, e.stage),
            ("bad_settings", Some("checking")),
            "{e:?}"
        );
        let s = &e.detail.settings;
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(
            (s[0].key.as_str(), s[0].problem),
            ("look.capture_text", "invalid")
        );
        assert_eq!(read(&dir, "arenas/duel/arena.conf"), hand);
    }
    // removing it is how the operator gets past it
    let e = configure_pack_opt(
        &mut h,
        "example.look-hud",
        &[("look.capture_text", None), ("look.mode", Some("digits"))],
    );
    e.expect("removed and set");
    assert_eq!(
        read(&dir, "arenas/duel/arena.conf"),
        "[Look:example.look-hud]\nlook.mode = digits\n"
    );
}

/// A feature whose id is `id`, with module `module`, in the store's records
/// (data/features/installed.json), for a test that needs one installed.
fn seed(dir: &TempDir, id: &str, module: &str) {
    let record = serde_json::json!({
        "id": id,
        "version": "1.0.0",
        "sha256": "0".repeat(64),
        "name": "Seeded",
        "module": module,
        "pack": null,
        "scope": "zone",
        "arenas": [],
        "requires_features": [],
        "uses": {"ledger": null, "store": "none", "scope": ["zone"]},
        "settings": {},
    });
    let mut map = serde_json::Map::new();
    map.insert(id.to_string(), record);
    let path = dir.0.join("data/features/installed.json");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(
        &path,
        serde_json::to_string(&serde_json::Value::Object(map)).expect("json"),
    )
    .expect("records");
}

/// The store write fails, and the arena's config file then becomes a folder
/// the rollback can't write over: the rollback fails, and the zone is
/// blocked.
struct Writes {
    arena: PathBuf,
    failed: AtomicBool,
    sabotaged: AtomicBool,
}

impl WriteCheck for Writes {
    fn check(&self, path: &std::path::Path) -> std::io::Result<()> {
        let store = path.extension().is_some_and(|e| e == "settings");
        if !store || self.failed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if !self.sabotaged.swap(true, Ordering::SeqCst) {
            let _ = std::fs::remove_file(&self.arena);
            std::fs::create_dir_all(self.arena.join("in-the-way"))?;
        }
        Err(std::io::Error::other("the store write fails"))
    }
}

#[test]
fn a_configured_zone_pack_holds_no_module_of_a_feature_with_its_id() {
    let dir = temp_zone();
    // a feature whose id is the zone pack's, with a module
    seed(&dir, PACK, "hud");
    let mut h = H::new(&dir, &["extension", "packsettings", "features"]);
    let p = ops::paths(&h.zone);
    h.zone.res.insert(WriteCheckSource(Arc::new(Writes {
        arena: p.root.join("arenas/duel/arena.conf"),
        failed: AtomicBool::new(false),
        sabotaged: AtomicBool::new(false),
    })));
    let e = h
        .configure("duel", &[("look.notices", Some("1"))])
        .expect_err("failed");
    assert_eq!(e.code, "rollback_failed", "{e:?}");
    assert_eq!(e.stage, Some("installing"), "{e:?}");
    assert!(!e.rolled_back);
    assert!(store::is_blocked(&p));
    let journal = match store::read_journal(&p) {
        store::Found::Whole(j) => j,
        _ => panic!("the journal stays for the rollback that failed"),
    };
    // the pack's id is no feature's: its module is not held
    assert!(journal.modules.is_empty(), "{:?}", journal.modules);
    assert!(oss_server::lua::host::held_modules(&h.zone).is_empty());
}
