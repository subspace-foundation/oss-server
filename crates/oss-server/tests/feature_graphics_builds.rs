//! Feature graphics files (zone-link 0.29.0) the zone builds outside any
//! feature op: at its first start with a store from before it built them,
//! and in an arena it makes after the feature is installed. The ops' own
//! builds and refusals are the zone-link vectors' (`graphics.json`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::features::ops::{self, Bundle, Install, OpError, Scope, Who};
use oss_server::modules::features::{ModuleState, ModuleStatus, StatusSource, bundle, store};
use oss_server::modules::pack_archive;
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use ring::signature::{Ed25519KeyPair, KeyPair};

const SEED: [u8; 32] = [9; 32];
const ID: &str = "example.beacon-hunt";
/// A feature with two graphics slots, each with a stock picture.
const BUNDLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/vectors/extensions/fixtures/zone-link/gfx-hunt-1.0.0.feature.zip"
);

fn key() -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&SEED).expect("seed")
}

fn sign(zip: &[u8]) -> String {
    let h = pack_archive::hex(&pack_archive::sha256(zip));
    let sig = key().sign(format!("feature-bundle/1 sign\n{h}\n").as_bytes());
    format!(
        "feature-bundle-signature 1\nkey {}\nsig {}\n",
        pack_archive::hex(key().public_key().as_ref()),
        pack_archive::hex(sig.as_ref())
    )
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);

fn temp_zone() -> TempDir {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-gfx-builds-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let public = pack_archive::hex(key().public_key().as_ref());
    for (path, data) in [
        ("conf/global.conf", format!("[Features]\nKeys = {public}\n")),
        (
            "conf/passwd.conf",
            "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".into(),
        ),
        ("arenas/(default)/arena.conf", "[Lua]\nModules =\n".into()),
        (
            "arenas/turf/arena.conf",
            "[General]\nLevelFiles = turf.lvz\n[Lua]\nModules =\n".into(),
        ),
    ] {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    TempDir(dir)
}

/// Every module runs.
struct Running;

impl ModuleStatus for Running {
    fn state(&self, _zone: &Zone, _arena: ArenaId, _module: &str) -> Option<ModuleState> {
        Some(ModuleState {
            running: true,
            last_error: None,
        })
    }
}

struct H {
    zone: Zone,
    t: u64,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "features", "lua"]);
        let mut zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        zone.res.insert(StatusSource(Arc::new(Running)));
        Self { zone, t: 0 }
    }

    /// Installs the feature in `arenas`, ticking until it answers.
    fn install(&mut self, arenas: &[&str]) {
        self.install_bundle(
            std::fs::read(BUNDLE).expect("bundle"),
            Scope::Arenas(arenas.iter().map(|a| a.to_string()).collect()),
        );
    }

    /// Installs the feature, made to run zone-wide too, in every arena.
    fn install_zone_wide(&mut self) {
        let checked =
            bundle::check_feature(&std::fs::read(BUNDLE).expect("bundle")).expect("bundle");
        let feature = String::from_utf8(checked.files["feature.toml"].clone())
            .expect("text")
            .replace("scope = [\"arena\"]", "scope = [\"arena\", \"zone\"]");
        let files: Vec<(&str, &[u8])> = checked
            .files
            .iter()
            .map(|(k, v)| {
                let v = if k == "feature.toml" {
                    feature.as_bytes()
                } else {
                    v.as_slice()
                };
                (k.as_str(), v)
            })
            .collect();
        self.install_bundle(pack_archive::stored_zip(&files), Scope::Zone);
    }

    fn install_bundle(&mut self, bytes: Vec<u8>, scope: Scope) {
        let req = Install {
            id: ID.into(),
            version: "1.0.0".into(),
            bundle: Bundle {
                sha256: pack_archive::hex(&pack_archive::sha256(&bytes)),
                signature: sign(&bytes),
                bytes,
            },
            scope,
            settings: BTreeMap::new(),
            pack_required: false,
        };
        let slot: Arc<Mutex<Option<Result<(), OpError>>>> = Default::default();
        let s2 = slot.clone();
        ops::install(
            &mut self.zone,
            Who::default(),
            req,
            Box::new(move |_, r| *s2.lock().expect("lock") = Some(r.map(|_| ()))),
        );
        for _ in 0..3000 {
            if let Some(r) = slot.lock().expect("lock").take() {
                return r.expect("installed");
            }
            self.t += 1;
            self.zone.set_now(Ticks(self.t));
            oss_server::timers::run_due(&mut self.zone);
        }
        panic!("the install never answered");
    }
}

/// The `zlgfx-` level files in the arena folder `arena`, by name, with
/// their bytes.
fn graphics_files(dir: &TempDir, arena: &str) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir.0.join("arenas").join(arena))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (name.starts_with("zlgfx-") && name.ends_with(".lvz"))
                .then(|| (name, std::fs::read(e.path()).expect("read")))
        })
        .collect()
}

#[test]
fn the_first_start_gives_an_older_record_its_slots_and_builds_its_file() {
    let dir = temp_zone();
    let (built, p) = {
        let mut h = H::new(&dir);
        h.install(&["turf"]);
        (graphics_files(&dir, "turf"), ops::paths(&h.zone))
    };
    assert_eq!(built.len(), 1, "the install built the file: {built:?}");
    // the store as a zone from before feature graphics left it: no slots in
    // the record, and no file
    let mut r = store::read_records(&p).expect("records");
    r.get_mut(ID).expect("record").graphics_slots = None;
    let bytes = store::records_bytes(&r).expect("bytes");
    store::write_durably(&p.records(), &bytes).expect("write");
    for name in built.keys() {
        std::fs::remove_file(dir.0.join("arenas/turf").join(name)).expect("rm");
    }
    let h = H::new(&dir);
    assert_eq!(graphics_files(&dir, "turf"), built, "built again, the same");
    let slots = store::read_records(&p).expect("records")[ID]
        .graphics_slots
        .clone()
        .expect("the record has its slots again");
    let ids: Vec<&str> = slots.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["flag", "beacon"]);
    assert!(
        !dir.0.join("data/features/journal.json").exists(),
        "the build's journal is gone"
    );
    let listed = ops::graphics_files(&h.zone, "turf");
    assert_eq!(listed.len(), 1, "{listed:?}");
}

#[test]
fn an_arena_made_after_the_install_gets_its_graphics_file() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    h.install_zone_wide();
    let turf = graphics_files(&dir, "turf");
    assert_eq!(turf.len(), 1);
    // an arena of its own, made later
    let later = dir.0.join("arenas/later");
    std::fs::create_dir_all(&later).expect("mkdir");
    std::fs::write(later.join("arena.conf"), "[Lua]\nModules =\n").expect("write");
    assert!(graphics_files(&dir, "later").is_empty());
    ops::arena_keys(&mut h.zone, "later");
    assert_eq!(
        graphics_files(&dir, "later"),
        turf,
        "the same feature's file, built in the new arena"
    );
    let listed = ops::graphics_files(&h.zone, "later");
    let name = turf.keys().next().expect("name");
    assert_eq!(listed, vec![later.join(name)]);
    // a download is named after the path's last '/', on every platform
    let text = listed[0].to_string_lossy();
    assert_eq!(text.rsplit_once('/').map(|(_, n)| n), Some(name.as_str()));
    assert!(!dir.0.join("data/features/journal.json").exists());
}
