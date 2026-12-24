//! NPC packs from feature bundles (feature-bundle 0.9.0, "NPC packs"),
//! installed through the zone link's `features` ops on a running local
//! zone: a data-only pack's spawners keep their NPCs in the arena it is
//! installed in, an update or removal rebuilds or drops the world with no
//! restart, and an invalid pack is refused at install.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::wire::FixedStr;
use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::features::ops::{
    self, Bundle, Install, OpError, Remove, Scope, Update, Who,
};
use oss_server::modules::features::store;
use oss_server::modules::{npc, pack_archive};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use ring::signature::{Ed25519KeyPair, KeyPair};

const SEED: [u8; 32] = [9; 32];
const ID: &str = "example.npc-rift";
const PACK: &str = "example.npc-rift-art";
const ARENA: &str = "rift";
const ARENA_CONF: &str = "[General]\nMap = rift.lvl\n";

fn key() -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&SEED).expect("seed")
}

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

const DRONE: &str = "format = 1\nid = \"drone\"\nname = \"Test Drone\"\n\n[stats]\nhp = 500\nship = 3\n\n[behaviour]\ninitial = \"idle\"\nstates = [ { id = \"idle\", kind = \"idle\" } ]\n";

const PLACES: &str = "[circle]\nrift_home = { x = 8000, y = 8000, r = 200 }\n";

/// A signed data-only NPC pack: one NPC, and a spawner keeping `alive` of
/// it at `rift_home`. `drone` replaces the NPC file.
fn npc_bundle(version: &str, alive: u32, drone: &str) -> Bundle {
    npc_bundle_with(version, alive, drone, false)
}

/// [`npc_bundle`], with `pack`, the client half [`PACK`].
fn npc_bundle_with(version: &str, alive: u32, drone: &str, pack: bool) -> Bundle {
    let zip = pack.then(|| pack_archive::build_archive(PACK, version, "", &[]));
    let pack_line = zip.as_ref().map_or(String::new(), |z| {
        format!(
            "pack = {{ id = \"{PACK}\", version = \"{version}\", sha256 = \"{}\" }}\n",
            pack_archive::hex(&pack_archive::sha256(z))
        )
    });
    let feature = format!(
        "id = \"{ID}\"\nversion = \"{version}\"\nname = \"Rift NPCs\"\nsummary = \"The drones of the rift.\"\nlicense = \"MIT\"\nkind = \"npcs\"\n{pack_line}\n[requires]\nserver = [\"npc>=1\"]\nfeatures = []\n"
    );
    let pack_path = format!("pack/{PACK}-{version}.zip");
    let spawners = format!(
        "[[spawner]]\nnpc = \"drone\"\nregion = \"rift_home\"\nmax_alive = {alive}\ngroup_size = {alive}\nrespawn_s = 0\n"
    );
    let mut files: Vec<(&str, &[u8])> = vec![
        ("feature.toml", feature.as_bytes()),
        ("server/npcs/drone.npc.toml", drone.as_bytes()),
        ("server/places.toml", PLACES.as_bytes()),
        ("server/spawners.toml", spawners.as_bytes()),
    ];
    if let Some(z) = &zip {
        files.push((&pack_path, z));
    }
    signed(&files)
}

/// The files as a signed bundle.
fn signed(files: &[(&str, &[u8])]) -> Bundle {
    let zip = pack_archive::stored_zip(files);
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
        scope: Scope::Arenas(vec![ARENA.into()]),
        settings: BTreeMap::new(),
        pack_required: false,
    }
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
    let dir = std::env::temp_dir().join(format!("oss-npc-install-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let public = pack_archive::hex(key().public_key().as_ref());
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            format!("[Chat]\nMessageReliable = 1\n[Features]\nKeys = {public}\n").into_bytes(),
        ),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_go = 1\n".to_vec(),
        ),
        ("arenas/(default)/arena.conf".into(), Vec::new()),
        (
            format!("arenas/{ARENA}/arena.conf"),
            ARENA_CONF.as_bytes().to_vec(),
        ),
    ];
    for (path, data) in files {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    TempDir(dir)
}

/// Every file under `dir` but logs and other modules' databases.
fn tree(dir: &TempDir) -> BTreeMap<String, Vec<u8>> {
    let mut t = store::read_tree(&dir.0).expect("tree");
    t.retain(|k, _| !k.contains(".db") && !k.ends_with(".log"));
    t
}

fn read(dir: &TempDir, path: &str) -> String {
    std::fs::read_to_string(dir.0.join(path)).unwrap_or_default()
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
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

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "features", "fake", "npc"]);
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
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

    fn join(&mut self, name: &str, arena: &str) -> PlayerId {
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

    fn arena_of(&self, p: PlayerId) -> ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("in an arena")
    }

    /// The living NPCs of id `id` in `a`'s world.
    fn alive(&self, a: ArenaId, id: &str) -> usize {
        npc::with(&self.zone, |n| {
            n.arenas.get(&a).map_or(0, |st| {
                st.world
                    .summary()
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|x| x["alive"].as_bool() == Some(true) && x["id"] == id)
                    .count()
            })
        })
        .unwrap_or(0)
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

    fn remove(&mut self) -> Result<bool, OpError> {
        let (s, done) = slot();
        let req = Remove {
            id: ID.into(),
            delete_data: false,
            confirm: None,
        };
        ops::remove(&mut self.zone, Who::default(), req, done);
        self.wait(&s)
    }

    fn wait<T>(&mut self, s: &Slot<T>) -> Result<T, OpError> {
        for _ in 0..1500 {
            if let Some(r) = s.lock().expect("lock").take() {
                return r;
            }
            self.tick(1);
        }
        panic!("the op never answered");
    }
}

fn unpacked(version: &str) -> String {
    format!("features/{ID}/{version}")
}

#[test]
fn the_npc_module_gives_the_zone_the_npc_capability() {
    let dir = temp_zone();
    let h = H::new(&dir);
    assert_eq!(ops::facts(&h.zone).capabilities.get("npc"), Some(&1));
}

#[test]
fn a_data_only_npc_pack_installs_runs_updates_and_goes_without_a_restart() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("rift-pilot", ARENA);
    let a = h.arena_of(p);
    assert!(!npc::has_world(&h.zone, a), "no packs: no world");

    let r = h
        .install(install_req(npc_bundle("1.0.0", 2, DRONE), "1.0.0"))
        .expect("installed");
    assert_eq!(r.module, None, "data-only: no module");
    assert!(
        dir.0
            .join(format!("{}/server/spawners.toml", unpacked("1.0.0")))
            .is_file()
    );
    let conf = read(&dir, &format!("arenas/{ARENA}/arena.conf"));
    assert!(conf.starts_with(ARENA_CONF), "{conf}");
    assert!(
        conf.contains(&format!("Npc:Packs = {}\n", unpacked("1.0.0"))),
        "{conf}"
    );
    assert!(
        !read(&dir, "arenas/(default)/arena.conf").contains("Npc:Packs"),
        "only the arena it was installed in"
    );
    // the world is built from the bundle, and its spawner fills it
    h.tick(300);
    assert!(npc::has_world(&h.zone, a), "built from the bundle");
    assert_eq!(h.alive(a, "drone"), 2, "the spawner's drones");

    // an update rewrites the line and rebuilds the world
    let up = Update {
        id: ID.into(),
        version: "1.1.0".into(),
        bundle: npc_bundle("1.1.0", 3, DRONE),
        settings: BTreeMap::new(),
    };
    h.update(up).expect("updated");
    let conf = read(&dir, &format!("arenas/{ARENA}/arena.conf"));
    assert!(
        conf.contains(&format!("Npc:Packs = {}\n", unpacked("1.1.0"))),
        "{conf}"
    );
    assert!(!conf.contains("1.0.0"), "{conf}");
    h.tick(300);
    assert_eq!(h.alive(a, "drone"), 3, "the new spawner's drones");

    // removed: the line goes and the world with it
    assert!(!h.remove().expect("removed"), "no saved data to delete");
    assert_eq!(
        read(&dir, &format!("arenas/{ARENA}/arena.conf")),
        ARENA_CONF
    );
    h.tick(100);
    assert!(!npc::has_world(&h.zone, a), "no packs left: no world");
    assert_eq!(h.alive(a, "drone"), 0);
}

#[test]
fn the_bundles_pack_goes_next_to_the_arenas_own_packs() {
    let dir = temp_zone();
    std::fs::write(
        dir.0.join(format!("arenas/{ARENA}/arena.conf")),
        format!("{ARENA_CONF}[Npc]\nPacks = packs/own.npcs\n"),
    )
    .expect("write");
    let own = dir.0.join("packs/own.npcs/server/npcs");
    std::fs::create_dir_all(&own).expect("mkdir");
    std::fs::write(
        own.join("scout.npc.toml"),
        DRONE.replace("\"drone\"", "\"scout\""),
    )
    .expect("write");
    let mut h = H::new(&dir);
    h.install(install_req(npc_bundle("1.0.0", 1, DRONE), "1.0.0"))
        .expect("installed");
    let conf = read(&dir, &format!("arenas/{ARENA}/arena.conf"));
    assert!(
        conf.contains(&format!(
            "Npc:Packs = packs/own.npcs {}\n",
            unpacked("1.0.0")
        )),
        "{conf}"
    );
    let p = h.join("rift-pilot", ARENA);
    let a = h.arena_of(p);
    h.tick(300);
    assert_eq!(
        h.alive(a, "drone"),
        1,
        "the bundle's drone, by the arena's own pack"
    );
}

#[test]
fn an_invalid_npc_pack_is_refused_at_install_with_its_inner_code() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let before = tree(&dir);
    let bad = DRONE.replace("hp = 500", "hp = \"lots\"");
    let e = h
        .install(install_req(npc_bundle("1.0.0", 1, &bad), "1.0.0"))
        .expect_err("refused");
    assert_eq!(e.code, "invalid_bundle", "{e}");
    let check = e.detail.check.as_ref().expect("the check's problem");
    assert_eq!(check.code, "npc_pack_invalid", "{check:?}");
    assert_eq!(check.inner, Some("wrong_type"), "{check:?}");
    assert_eq!(check.at.as_deref(), Some("server/npcs/drone.npc.toml"));
    assert!(tree(&dir) == before, "nothing changed");
}

#[test]
fn the_packs_client_half_is_served_from_packs() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let r = h
        .install(install_req(
            npc_bundle_with("1.0.0", 1, DRONE, true),
            "1.0.0",
        ))
        .expect("installed");
    assert_eq!(r.pack.as_ref().map(|p| p.id.as_str()), Some(PACK));
    let conf = read(&dir, &format!("arenas/{ARENA}/arena.conf"));
    assert!(
        conf.contains(&format!("Packs:Optional = {PACK} 1.0.0\n")),
        "{conf}"
    );
    assert!(
        conf.contains(&format!("Npc:Packs = {}\n", unpacked("1.0.0"))),
        "{conf}"
    );
    assert!(dir.0.join(format!("packs/{PACK}-1.0.0.zip")).is_file());
}

#[test]
fn an_npc_pack_with_hooks_is_refused_until_the_lua_host_runs_them() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let before = tree(&dir);
    // the spec's NPC pack with hooks, signed with this zone's key
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/vectors/extensions/fixtures/feature-bundle/npc-npc-pack.feature.zip");
    let files = bundle_files(&std::fs::read(p).expect("fixture"));
    let files: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_slice()))
        .collect();
    let e = h
        .install(install_req(signed(&files), "1.0.0"))
        .expect_err("refused");
    assert_eq!((e.code, e.stage), ("load_failed", Some("checking")), "{e}");
    assert!(e.message.contains("NPC hooks"), "{}", e.message);
    assert!(tree(&dir) == before, "nothing changed");
}

/// A bundle's files, by path.
fn bundle_files(zip: &[u8]) -> BTreeMap<String, Vec<u8>> {
    oss_server::modules::features::bundle::check_feature(zip)
        .expect("a valid bundle")
        .files
}

#[test]
fn a_zone_wide_npc_pack_reaches_arenas_through_the_default_arena() {
    let dir = temp_zone();
    // as the example zone's arenas do, the arena takes the default's lines
    let conf = format!("#include arenas/(default)/arena.conf\n{ARENA_CONF}");
    std::fs::write(dir.0.join(format!("arenas/{ARENA}/arena.conf")), &conf).expect("write");
    let mut h = H::new(&dir);
    let mut req = install_req(npc_bundle("1.0.0", 1, DRONE), "1.0.0");
    req.scope = Scope::Zone;
    h.install(req).expect("installed");
    assert!(
        read(&dir, "arenas/(default)/arena.conf")
            .contains(&format!("Npc:Packs = {}\n", unpacked("1.0.0")))
    );
    assert_eq!(
        read(&dir, &format!("arenas/{ARENA}/arena.conf")),
        conf,
        "the arena has no packs of its own: it takes the default's"
    );
    let p = h.join("rift-pilot", ARENA);
    let a = h.arena_of(p);
    h.tick(300);
    assert_eq!(h.alive(a, "drone"), 1);
}
