//! A zone pack's look values in a zone (zone-link 0.23.0, Zone packs), past
//! what the vectors cover: the stores brought into line at start and when an
//! arena comes into existence, a pack taken off the list, and a failed write
//! rolled back. The pack is the vectors' `example.zone-hud`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::features::ops::{self, Change, ConfigureZonePack, OpError, Who};
use oss_server::modules::features::store;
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
