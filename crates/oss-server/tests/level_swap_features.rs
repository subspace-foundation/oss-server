//! Live swap (zone-link 0.45.0) through the features store: a graphics file
//! the install builds, and the removal takes away, reaches a granted client
//! in the arena only once the op can no longer be rolled back; until then
//! the arena serves entering players the files as they were.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::{self, Capabilities, Caps, Frame, LevelFile, LevelFileAction, Message, Via};
use oss_proto::wire::FixedStr;
use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::features::ops::{
    self, Bundle, Install, OpError, Remove, Scope, Update, Who,
};
use oss_server::modules::features::{ModuleState, ModuleStatus, StatusSource, bundle};
use oss_server::modules::level_swap::ArenaGraphics;
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use ring::signature::{Ed25519KeyPair, KeyPair};
use sha2::Digest;

const SEED: [u8; 32] = [7; 32];
const ID: &str = "example.beacon-hunt";
/// A feature with two graphics slots, each with a stock picture.
const BUNDLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/vectors/extensions/fixtures/zone-link/gfx-hunt-1.0.0.feature.zip"
);
/// The same feature, its second slot's pictures smaller: a different file.
const BUNDLE_1_1: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/vectors/extensions/fixtures/zone-link/gfx-hunt-1.1.0.feature.zip"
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
    let dir = std::env::temp_dir().join(format!("oss-level-swap-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let public = pack_archive::hex(key().public_key().as_ref());
    for (path, data) in [
        ("conf/global.conf", format!("[Features]\nKeys = {public}\n")),
        (
            "conf/passwd.conf",
            "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".into(),
        ),
        ("conf/groupdef.conf", "[default]\ncmd_go\n".into()),
        ("arenas/(default)/arena.conf", "[Lua]\nModules =\n".into()),
        ("arenas/turf/arena.conf", "[Lua]\nModules =\n".into()),
        ("arenas/hall/arena.conf", "[Lua]\nModules =\n".into()),
    ] {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    TempDir(dir)
}

/// Every module runs, once the host has said nothing for the number of looks
/// the counter holds: an op that starts a module waits that long.
struct Running(Arc<AtomicU32>);

impl ModuleStatus for Running {
    fn state(&self, _zone: &Zone, _arena: ArenaId, _module: &str) -> Option<ModuleState> {
        // the zone runs on one thread: a load and a store are enough
        let silent = self.0.load(Ordering::Relaxed);
        if silent > 0 {
            self.0.store(silent - 1, Ordering::Relaxed);
            return None;
        }
        Some(ModuleState {
            running: true,
            last_error: None,
        })
    }
}

/// What a tick of an op saw while its journal was on disk.
#[derive(Default)]
struct DuringOp {
    /// Moments, between ticks, with the journal on disk.
    ticks: usize,
    /// Packets that reached the client at those moments.
    swaps: usize,
    /// Moments at which the arena served graphics files other than before.
    served_other: usize,
}

struct H {
    dir: PathBuf,
    zone: Zone,
    lo: Loopback,
    t: u64,
    got: Vec<(PlayerId, Vec<u8>)>,
    /// Looks at a starting module that answer nothing yet.
    silent: Arc<AtomicU32>,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "features", "lua"]);
        let mut zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        let silent = Arc::new(AtomicU32::new(0));
        zone.res
            .insert(StatusSource(Arc::new(Running(silent.clone()))));
        Self {
            dir: dir.0.clone(),
            zone,
            lo: Loopback::default(),
            t: 0,
            got: Vec::new(),
            silent,
        }
    }

    fn tick(&mut self) {
        self.t += 1;
        self.zone.set_now(Ticks(self.t));
        oss_server::timers::run_due(&mut self.zone);
        self.lo.collect(&mut self.zone);
        for id in self.zone.players.ids() {
            for (d, _) in self.lo.take(id) {
                if d.first() == Some(&ext::TYPE) {
                    self.got.push((id, d));
                }
            }
        }
    }

    fn ticks(&mut self, n: u64) {
        for _ in 0..n {
            self.tick();
        }
    }

    /// Logs in as `name`, offers `level_file_swap` when `swap`, and enters
    /// `arena`.
    fn join(&mut self, name: &str, swap: bool, arena: &str) -> PlayerId {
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
        self.ticks(10);
        if let Some(pl) = self.zone.players.get_mut(p) {
            pl.authenticated = true;
        }
        let caps = Frame::control(Message::Caps(Caps {
            ext_protocol: 1,
            api_version: 1,
            caps: Capabilities {
                level_file_swap: swap,
                ..Capabilities::default()
            },
            packs: vec![],
        }));
        self.zone
            .handle_packet(p, &caps.encode(Via::DATAGRAM).expect("encode"));
        self.ticks(2);
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: c2s::arena_type::NAMED,
            arena: FixedStr::new(arena.as_bytes()),
            optional_graphics: Some(1),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.ticks(20);
        p
    }

    fn served(&self, arena: &str) -> BTreeMap<String, [u8; 32]> {
        self.zone
            .arenas
            .iter()
            .find(|a| a.name == arena)
            .and_then(|a| a.ext.get::<ArenaGraphics>())
            .map(|g| g.0.iter().map(|(n, f)| (n.clone(), f.sha256)).collect())
            .unwrap_or_default()
    }

    /// `LEVEL_FILE` frames sent to `p` since the last call.
    fn swaps(&mut self, p: PlayerId) -> Vec<LevelFile> {
        let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.got)
            .into_iter()
            .partition(|(to, _)| *to == p);
        self.got = rest;
        mine.into_iter()
            .filter_map(|(_, d)| {
                let f = Frame::decode(&d, Via::DATAGRAM)
                    .or_else(|_| Frame::decode(&d, Via::Sized))
                    .expect("valid frame");
                match f.message {
                    Message::LevelFile(m) => Some(m),
                    _ => None,
                }
            })
            .collect()
    }

    /// Ticks until `slot` holds the op's answer, noting what each tick saw
    /// while the op's journal was on disk.
    fn run_op(
        &mut self,
        watch: PlayerId,
        slot: Arc<Mutex<Option<Result<(), OpError>>>>,
    ) -> DuringOp {
        let journal = self.dir.join("data/features/journal.json");
        let before = self.served("turf");
        let mut during = DuringOp::default();
        for _ in 0..3000 {
            if let Some(r) = slot.lock().expect("lock").take() {
                r.expect("the op succeeds");
                return during;
            }
            // the files changed on disk and the journal not yet gone: what
            // the zone serves, and has sent, is still as before
            if journal.exists() {
                during.ticks += 1;
                self.lo.collect(&mut self.zone);
                during.swaps += self.lo.take(watch).len();
                if self.served("turf") != before {
                    during.served_other += 1;
                }
            }
            self.tick();
        }
        panic!("the op never answered");
    }

    fn install(&mut self, watch: PlayerId) -> DuringOp {
        self.install_in(watch, &["turf"])
    }

    fn install_in(&mut self, watch: PlayerId, arenas: &[&str]) -> DuringOp {
        let slot = self.start_install(arenas);
        self.run_op(watch, slot)
    }

    /// Starts the install of 1.0.0 in `arenas`; its answer goes in the slot
    /// returned.
    fn start_install(&mut self, arenas: &[&str]) -> Arc<Mutex<Option<Result<(), OpError>>>> {
        self.start_install_scope(
            std::fs::read(BUNDLE).expect("bundle"),
            Scope::Arenas(arenas.iter().map(|a| a.to_string()).collect()),
        )
    }

    /// Sends `p` to `arena`.
    fn go(&mut self, p: PlayerId, arena: &str) {
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: c2s::arena_type::NAMED,
            arena: FixedStr::new(arena.as_bytes()),
            optional_graphics: Some(1),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.ticks(20);
    }

    fn running(&self, arena: &str) -> bool {
        self.zone.arenas.iter().any(|a| a.name == arena)
    }

    /// Starts the install of 1.0.0, `bytes`, with `scope`; its answer goes
    /// in the slot returned.
    fn start_install_scope(
        &mut self,
        bytes: Vec<u8>,
        scope: Scope,
    ) -> Arc<Mutex<Option<Result<(), OpError>>>> {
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
        slot
    }

    fn update(&mut self, watch: PlayerId) -> DuringOp {
        let slot = self.start_update();
        self.run_op(watch, slot)
    }

    /// Starts the update to 1.1.0; its answer goes in the slot returned.
    fn start_update(&mut self) -> Arc<Mutex<Option<Result<(), OpError>>>> {
        self.start_update_with(std::fs::read(BUNDLE_1_1).expect("bundle"))
    }

    /// Starts the update to 1.1.0, `bytes`; its answer goes in the slot
    /// returned.
    fn start_update_with(&mut self, bytes: Vec<u8>) -> Arc<Mutex<Option<Result<(), OpError>>>> {
        let req = Update {
            id: ID.into(),
            version: "1.1.0".into(),
            bundle: Bundle {
                sha256: pack_archive::hex(&pack_archive::sha256(&bytes)),
                signature: sign(&bytes),
                bytes,
            },
            settings: BTreeMap::new(),
        };
        let slot: Arc<Mutex<Option<Result<(), OpError>>>> = Default::default();
        let s2 = slot.clone();
        ops::update(
            &mut self.zone,
            Who::default(),
            req,
            Box::new(move |_, r| *s2.lock().expect("lock") = Some(r.map(|_| ()))),
        );
        slot
    }

    /// Ticks until `slot` holds the op's answer.
    fn answer(&mut self, slot: &Mutex<Option<Result<(), OpError>>>) -> Result<(), OpError> {
        for _ in 0..3000 {
            if let Some(r) = slot.lock().expect("lock").take() {
                return r;
            }
            self.tick();
        }
        panic!("the op never answered");
    }

    fn journal(&self) -> bool {
        self.dir.join("data/features/journal.json").exists()
    }

    fn remove(&mut self, watch: PlayerId) -> DuringOp {
        let req = Remove {
            id: ID.into(),
            delete_data: false,
            confirm: None,
        };
        let slot: Arc<Mutex<Option<Result<(), OpError>>>> = Default::default();
        let s2 = slot.clone();
        ops::remove(
            &mut self.zone,
            Who::default(),
            req,
            Box::new(move |_, r| *s2.lock().expect("lock") = Some(r.map(|_| ()))),
        );
        self.run_op(watch, slot)
    }
}

/// The bundle at `path`, made to run zone-wide too.
fn zone_wide(path: &str) -> Vec<u8> {
    let checked = bundle::check_feature(&std::fs::read(path).expect("bundle")).expect("bundle");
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
    pack_archive::stored_zip(&files)
}

/// The `zlgfx-` file in `arenas/turf`, by name, with its bytes.
fn built(dir: &TempDir) -> (String, Vec<u8>) {
    built_in(dir, "turf")
}

/// The `zlgfx-` file in `arenas/<folder>`, by name, with its bytes.
fn built_in(dir: &TempDir, folder: &str) -> (String, Vec<u8>) {
    let mut found: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir.0.join("arenas").join(folder))
        .expect("dir")
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("zlgfx-")
                .then(|| (name, std::fs::read(e.path()).expect("read")))
        })
        .collect();
    assert_eq!(found.len(), 1, "one graphics file");
    found.remove(0)
}

fn swap(stay: u32, seq: u32, name: &str, bytes: &[u8]) -> LevelFile {
    LevelFile {
        version: 0,
        stay,
        seq,
        name: name.into(),
        action: LevelFileAction::Swap {
            sha256: sha2::Sha256::digest(bytes).into(),
            file: bytes.to_vec(),
        },
    }
}

fn removal(seq: u32, name: &str) -> LevelFile {
    LevelFile {
        version: 0,
        stay: 1,
        seq,
        name: name.into(),
        action: LevelFileAction::Remove,
    }
}

#[test]
fn graphics_files_go_out_once_settled_and_are_served_as_settled() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let ann = h.join("ann", true, "turf");
    let bob = h.join("bob", false, "turf");
    h.swaps(ann);
    h.swaps(bob);

    // the install builds the file
    let during = h.install(ann);
    assert_eq!(during.swaps, 0, "nothing goes before the op is settled");
    h.ticks(2);
    let (name, bytes) = built(&dir);
    let sha: [u8; 32] = sha2::Sha256::digest(&bytes).into();
    assert_eq!(
        h.served("turf").get(&name),
        Some(&sha),
        "served once settled"
    );
    assert_eq!(h.swaps(ann), [swap(1, 1, &name, &bytes)]);
    assert!(h.swaps(bob).is_empty(), "not granted");

    // the update waits for its module to start in turf, with its journal on
    // disk and the rebuilt file written: nothing changes for the arena yet
    h.ticks(100);
    let before = h.served("turf");
    h.silent.store(3, Ordering::Relaxed);
    let during = h.update(ann);
    assert!(
        during.ticks > 0,
        "the update waited a tick with its journal"
    );
    assert_eq!(during.swaps, 0, "nothing goes before the update is settled");
    assert_eq!(
        during.served_other, 0,
        "an entering player is served the files as they were settled"
    );
    h.ticks(2);
    let (name2, bytes2) = built(&dir);
    assert_ne!(bytes2, bytes, "the update rebuilt the file");
    assert_ne!(h.served("turf"), before);
    let got = h.swaps(ann);
    if name2 == name {
        assert_eq!(got, [swap(1, 2, &name, &bytes2)]);
    } else {
        let mut want = vec![removal(2, &name), swap(1, 1, &name2, &bytes2)];
        want.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(got, want);
    }

    // the removal takes it away
    h.ticks(100);
    let during = h.remove(ann);
    assert_eq!(during.swaps, 0);
    h.ticks(2);
    assert!(h.served("turf").is_empty());
    let seq = if name2 == name { 3 } else { 2 };
    assert_eq!(h.swaps(ann), [removal(seq, &name2)]);
}

#[test]
fn an_arena_made_while_an_op_waits_gets_the_settled_files_and_keeps_them_after_a_rollback() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let ann = h.join("ann", true, "turf");
    h.install_in(ann, &["turf", "hall"]);
    h.ticks(2);
    let sha = |b: &[u8]| -> [u8; 32] { sha2::Sha256::digest(b).into() };
    let (name, bytes) = built_in(&dir, "hall");
    let hall = BTreeMap::from([(name, sha(&bytes))]);
    let turf = h.served("turf");
    assert!(!turf.is_empty());
    h.ticks(100);
    h.swaps(ann);

    // the update waits for its module to start in turf, and never hears
    // that it did; meanwhile it has written hall's file
    h.silent.store(u32::MAX, Ordering::Relaxed);
    let slot = h.start_update();
    h.ticks(1);
    assert!(h.journal(), "the update waits with its journal on disk");
    assert_ne!(built_in(&dir, "hall").1, bytes, "hall's file is rewritten");

    // nobody was in hall: the arena is made now, while the op may still
    // roll back, and serves the files as settled
    let dan = h.join("dan", true, "hall");
    assert!(h.journal(), "still waiting");
    assert_eq!(h.served("hall"), hall);
    assert_eq!(h.served("turf"), turf);

    // the module never reports: the update rolls back
    let r = h.answer(&slot);
    assert!(r.is_err(), "the update fails");
    h.silent.store(0, Ordering::Relaxed);
    h.ticks(2);
    assert!(!h.journal());
    assert_eq!(built_in(&dir, "hall").1, bytes, "hall's file is put back");
    assert_eq!(h.served("hall"), hall);
    assert_eq!(h.served("turf"), turf);
    assert!(h.swaps(dan).is_empty(), "dan holds the settled file");
    assert!(h.swaps(ann).is_empty(), "nothing changed in turf");
}

#[test]
fn a_folder_without_graphics_files_when_an_op_began_has_none_until_it_settles() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let ann = h.join("ann", true, "turf");
    h.swaps(ann);

    // the install waits for its module to start in turf, and never hears
    // that it did; meanwhile it has written the files of turf and hall
    h.silent.store(u32::MAX, Ordering::Relaxed);
    let slot = h.start_install(&["turf", "hall"]);
    h.ticks(1);
    assert!(h.journal(), "the install waits with its journal on disk");
    built_in(&dir, "hall");

    // hall is made now: it had no graphics files when the op began, so it
    // serves none while the op may still roll back
    let dan = h.join("dan", true, "hall");
    assert!(h.journal(), "still waiting");
    assert!(h.served("hall").is_empty());
    assert!(h.served("turf").is_empty());

    // the module never reports: the install rolls back
    let r = h.answer(&slot);
    assert!(r.is_err(), "the install fails");
    h.silent.store(0, Ordering::Relaxed);
    h.ticks(2);
    assert!(!h.journal());
    assert!(h.served("hall").is_empty());
    assert!(h.served("turf").is_empty());
    assert!(h.swaps(dan).is_empty());
    assert!(h.swaps(ann).is_empty());
}

#[test]
fn the_public_arenas_files_stay_settled_while_no_public_arena_runs() {
    let sha = |b: &[u8]| -> [u8; 32] { sha2::Sha256::digest(b).into() };
    let on_disk = |dir: &TempDir| -> BTreeMap<String, [u8; 32]> {
        std::fs::read_dir(dir.0.join("arenas/(public)"))
            .expect("dir")
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.starts_with("zlgfx-")
                    .then(|| (name, sha(&std::fs::read(e.path()).expect("read"))))
            })
            .collect()
    };
    let dir = temp_zone();
    let mut h = H::new(&dir);

    // installed for the whole zone while a public arena runs: its folder
    // gets a graphics file, and no arena.conf of its own
    let ann = h.join("ann", true, "0");
    let slot = h.start_install_scope(zone_wide(BUNDLE), Scope::Zone);
    h.answer(&slot).expect("the install succeeds");
    h.ticks(2);
    let public = on_disk(&dir);
    assert_eq!(public.len(), 1);
    assert_eq!(h.served("0"), public);
    assert!(!dir.0.join("arenas/(public)/arena.conf").exists());

    // the public arena empties and goes; its file stays, and stays settled
    // through a settle made while no public arena runs (journal recovery,
    // `?features unblock`)
    h.go(ann, "turf");
    h.ticks(200);
    assert!(!h.running("0"));
    assert_eq!(on_disk(&dir), public);
    oss_server::modules::mapnewsdl::settle_graphics(&mut h.zone);
    h.swaps(ann);

    // the update waits for its module to start, and never hears that it
    // did; meanwhile it has taken the public arenas' file away, since no
    // public arena runs
    h.silent.store(u32::MAX, Ordering::Relaxed);
    let slot = h.start_update_with(zone_wide(BUNDLE_1_1));
    h.ticks(1);
    assert!(h.journal(), "the update waits with its journal on disk");
    assert_ne!(on_disk(&dir), public);

    // a public arena made now serves the file as it was when the op began,
    // as one made just before it would have
    let cy = h.join("cy", true, "0");
    assert!(h.journal(), "still waiting");
    assert_eq!(h.served("0"), public);

    // the module never reports: the update rolls back
    let r = h.answer(&slot);
    assert!(r.is_err(), "the update fails");
    h.silent.store(0, Ordering::Relaxed);
    h.ticks(2);
    assert!(!h.journal());
    assert_eq!(on_disk(&dir), public, "the file is put back");
    assert_eq!(h.served("0"), public);
    assert!(h.swaps(cy).is_empty(), "cy holds the settled file");
}

#[test]
fn an_arena_loaded_after_the_features_module_unloads_serves_no_graphics_files() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let ann = h.join("ann", true, "turf");
    h.install(ann);
    h.ticks(2);
    assert!(!h.served("turf").is_empty());

    oss_server::module::unload(&mut h.zone, "features").expect("unload");
    // an arena already running keeps what it loaded
    assert!(!h.served("turf").is_empty());

    // turf empties, goes, and is made again: a zone without the features
    // module builds no graphics files, and serves none
    h.go(ann, "hall");
    h.ticks(200);
    assert!(!h.running("turf"));
    h.join("bob", true, "turf");
    assert!(h.running("turf"));
    assert!(h.served("turf").is_empty());
}
