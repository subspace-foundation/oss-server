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
    self, Bundle, Install, OpError, OwnerInstall, Remove, Scope, Update, Who,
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
    npc_bundle_of(ID, version, alive, drone, pack, &[])
}

/// A signed data-only NPC pack of feature `id`, as [`npc_bundle_with`]
/// makes, with `extra` more files.
fn npc_bundle_of(
    id: &str,
    version: &str,
    alive: u32,
    drone: &str,
    pack: bool,
    extra: &[(&str, &str)],
) -> Bundle {
    let zip = pack.then(|| pack_archive::build_archive(PACK, version, "", &[]));
    let pack_line = zip.as_ref().map_or(String::new(), |z| {
        format!(
            "pack = {{ id = \"{PACK}\", version = \"{version}\", sha256 = \"{}\" }}\n",
            pack_archive::hex(&pack_archive::sha256(z))
        )
    });
    let feature = format!(
        "id = \"{id}\"\nversion = \"{version}\"\nname = \"Rift NPCs\"\nsummary = \"The drones of the rift.\"\nlicense = \"MIT\"\nkind = \"npcs\"\n{pack_line}\n[requires]\nserver = [\"npc>=1\"]\nfeatures = []\n"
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
    for (path, text) in extra {
        files.push((path, text.as_bytes()));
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
    install_in(ID, b, version, ARENA)
}

fn install_in(id: &str, b: Bundle, version: &str, arena: &str) -> Install {
    Install {
        id: id.into(),
        version: version.into(),
        bundle: b,
        scope: Scope::Arenas(vec![arena.into()]),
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
                    .run(|eng| eng.summary())
                    .expect("the world is free")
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

/// A quest that starts on a signal and waits an hour.
const HOLD: &str = "format = 1\nid = \"hold\"\nname = \"Hold\"\nrepeat = \"always\"\nstart = { on = \"signal\", name = \"hold\" }\n[[stage]]\nid = \"s\"\ngoals = [ { id = \"wait\", on = \"elapsed\", seconds = 3600 } ]\n";

const HOLD_FILE: (&str, &str) = ("server/quests/hold.quest.toml", HOLD);

impl H {
    /// Sends `p` to `arena`.
    fn go(&mut self, p: PlayerId, arena: &str) {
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
        self.tick(200);
    }

    fn start_quest(&mut self, p: PlayerId, quest: &str) {
        let a = self.arena_of(p);
        npc::quest::fire(
            &mut self.zone,
            a,
            oss_npc::quest::Trigger::StartQuest {
                pid: i64::from(p.0),
                quest: quest.into(),
            },
        );
        self.tick(2);
    }
}

#[test]
fn quest_state_is_kept_by_the_feature_id_across_an_update() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    h.install(install_req(
        npc_bundle_of(ID, "1.0.0", 1, DRONE, false, &[HOLD_FILE]),
        "1.0.0",
    ))
    .expect("installed");
    let p = h.join("rift-pilot", ARENA);
    h.tick(100);
    h.start_quest(p, "hold");
    let before = npc::quest::states(&h.zone, p);
    assert!(before.contains_key("hold"), "{before:?}");
    h.update(Update {
        id: ID.into(),
        version: "1.1.0".into(),
        bundle: npc_bundle_of(ID, "1.1.0", 1, DRONE, false, &[HOLD_FILE]),
        settings: BTreeMap::new(),
    })
    .expect("updated");
    h.tick(300);
    let after = npc::quest::states(&h.zone, p);
    // the rebuild ends the live run, and the player's record of it stays
    assert!(
        after.contains_key("hold"),
        "kept across the update: {after:?}"
    );
}

#[test]
fn two_features_at_one_version_keep_their_own_progress() {
    let dir = temp_zone();
    std::fs::create_dir_all(dir.0.join("arenas/reef")).expect("mkdir");
    std::fs::write(
        dir.0.join("arenas/reef/arena.conf"),
        "[General]\nMap = reef.lvl\n",
    )
    .expect("write");
    let mut h = H::new(&dir);
    h.install(install_in(
        ID,
        npc_bundle_of(ID, "1.0.0", 1, DRONE, false, &[HOLD_FILE]),
        "1.0.0",
        ARENA,
    ))
    .expect("rift installed");
    let reef = "example.npc-reef";
    h.install(install_in(
        reef,
        npc_bundle_of(reef, "1.0.0", 1, DRONE, false, &[HOLD_FILE]),
        "1.0.0",
        "reef",
    ))
    .expect("reef installed");
    let p = h.join("rift-pilot", ARENA);
    h.tick(100);
    h.start_quest(p, "hold");
    assert!(npc::quest::states(&h.zone, p).contains_key("hold"));
    h.go(p, "reef");
    assert!(
        npc::has_world(&h.zone, h.arena_of(p)),
        "reef runs its own pack"
    );
    let there = npc::quest::states(&h.zone, p);
    assert!(
        there.is_empty(),
        "the rift's quest is not the reef's: {there:?}"
    );
}

#[test]
fn a_pack_clashing_with_the_arenas_own_is_refused_with_nothing_changed() {
    let dir = temp_zone();
    std::fs::write(
        dir.0.join(format!("arenas/{ARENA}/arena.conf")),
        format!("{ARENA_CONF}[Npc]\nPacks = packs/own.npcs\n"),
    )
    .expect("write");
    let own = dir.0.join("packs/own.npcs/server");
    std::fs::create_dir_all(own.join("npcs")).expect("mkdir");
    std::fs::write(own.join("places.toml"), PLACES).expect("write");
    std::fs::write(
        own.join("npcs/scout.npc.toml"),
        DRONE.replace("\"drone\"", "\"scout\""),
    )
    .expect("write");
    let mut h = H::new(&dir);
    let p = h.join("rift-pilot", ARENA);
    let a = h.arena_of(p);
    h.tick(100);
    assert!(npc::has_world(&h.zone, a), "the arena's own pack runs");
    let before = tree(&dir);
    let e = h
        .install(install_req(npc_bundle("1.0.0", 1, DRONE), "1.0.0"))
        .expect_err("refused");
    assert_eq!((e.code, e.stage), ("load_failed", Some("checking")), "{e}");
    assert_eq!(e.detail.arena.as_deref(), Some(ARENA));
    assert!(e.message.contains("server/places.toml"), "{}", e.message);
    assert!(tree(&dir) == before, "nothing changed");
    h.tick(100);
    assert!(npc::has_world(&h.zone, a), "its world still runs");
}

#[test]
fn an_update_that_would_clash_is_refused_and_the_old_version_runs_on() {
    let dir = temp_zone();
    std::fs::write(
        dir.0.join(format!("arenas/{ARENA}/arena.conf")),
        format!("{ARENA_CONF}[Npc]\nPacks = packs/own.npcs\n"),
    )
    .expect("write");
    let own = dir.0.join("packs/own.npcs/server/npcs");
    std::fs::create_dir_all(&own).expect("mkdir");
    let scout = DRONE.replace("\"drone\"", "\"scout\"");
    std::fs::write(own.join("scout.npc.toml"), &scout).expect("write");
    let mut h = H::new(&dir);
    h.install(install_req(npc_bundle("1.0.0", 2, DRONE), "1.0.0"))
        .expect("installed");
    let p = h.join("rift-pilot", ARENA);
    let a = h.arena_of(p);
    h.tick(300);
    assert_eq!(h.alive(a, "drone"), 2);
    let before = tree(&dir);
    let e = h
        .update(Update {
            id: ID.into(),
            version: "1.1.0".into(),
            bundle: npc_bundle_of(
                ID,
                "1.1.0",
                3,
                DRONE,
                false,
                &[("server/npcs/scout.npc.toml", &scout)],
            ),
            settings: BTreeMap::new(),
        })
        .expect_err("refused");
    assert_eq!((e.code, e.stage), ("load_failed", Some("checking")), "{e}");
    assert!(
        e.message.contains("server/npcs/scout.npc.toml"),
        "{}",
        e.message
    );
    assert!(tree(&dir) == before, "nothing changed");
    h.tick(300);
    assert_eq!(h.alive(a, "drone"), 2, "1.0.0 runs on");
}

#[test]
fn removing_a_pack_with_a_client_half_takes_it_off_packs() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    h.install(install_req(
        npc_bundle_with("1.0.0", 1, DRONE, true),
        "1.0.0",
    ))
    .expect("installed");
    assert!(read(&dir, &format!("arenas/{ARENA}/arena.conf")).contains(PACK));
    assert!(!h.remove().expect("removed"));
    let conf = read(&dir, &format!("arenas/{ARENA}/arena.conf"));
    assert_eq!(conf, ARENA_CONF, "no Packs line, no Npc line");
    assert!(!read(&dir, "conf/global.conf").contains(PACK));
}

#[test]
fn a_pack_that_only_fails_beside_the_arenas_own_is_refused_at_checking() {
    // the bundle's spawner names `rift_home` and does not define it, which
    // passes the bundle's own checks; the arena's own pack makes it a path,
    // where a spawner needs an area: only the merged world fails to build
    let dir = temp_zone();
    std::fs::write(
        dir.0.join(format!("arenas/{ARENA}/arena.conf")),
        format!("{ARENA_CONF}[Npc]\nPacks = packs/own.npcs\n"),
    )
    .expect("write");
    let own = dir.0.join("packs/own.npcs/server");
    std::fs::create_dir_all(own.join("npcs")).expect("mkdir");
    std::fs::write(
        own.join("places.toml"),
        "[path]\nrift_home = [[7000, 7000], [9000, 9000]]\n",
    )
    .expect("write");
    std::fs::write(
        own.join("npcs/scout.npc.toml"),
        DRONE.replace("\"drone\"", "\"scout\""),
    )
    .expect("write");
    let mut h = H::new(&dir);
    let p = h.join("rift-pilot", ARENA);
    let a = h.arena_of(p);
    h.tick(100);
    assert!(npc::has_world(&h.zone, a), "the arena's own pack runs");
    let feature = format!(
        "id = \"{ID}\"\nversion = \"1.0.0\"\nname = \"Rift NPCs\"\nsummary = \"The drones of the rift.\"\nlicense = \"MIT\"\nkind = \"npcs\"\n\n[requires]\nserver = [\"npc>=1\"]\nfeatures = []\n"
    );
    let spawners = "[[spawner]]\nnpc = \"drone\"\nregion = \"rift_home\"\nmax_alive = 1\ngroup_size = 1\nrespawn_s = 0\n";
    let b = signed(&[
        ("feature.toml", feature.as_bytes()),
        ("server/npcs/drone.npc.toml", DRONE.as_bytes()),
        ("server/spawners.toml", spawners.as_bytes()),
    ]);
    let before = tree(&dir);
    let e = h.install(install_req(b, "1.0.0")).expect_err("refused");
    assert_eq!((e.code, e.stage), ("load_failed", Some("checking")), "{e}");
    assert_eq!(e.detail.arena.as_deref(), Some(ARENA));
    assert!(e.message.contains("rift_home"), "{}", e.message);
    assert!(tree(&dir) == before, "nothing changed");
    h.tick(100);
    assert!(npc::has_world(&h.zone, a), "its world still runs");
}

/// A signed data-only NPC pack of feature [`ID`] with an `[owner]` table,
/// so arena owners may install it: `server` are its NPC files.
fn owner_npc_bundle(version: &str, server: &[(&str, &str)]) -> Bundle {
    let feature = format!(
        "id = \"{ID}\"\nversion = \"{version}\"\nname = \"Rift NPCs\"\nsummary = \"The drones of the rift.\"\nlicense = \"MIT\"\nkind = \"npcs\"\n\n[requires]\nserver = [\"npc>=1\"]\nfeatures = []\n\n[owner]\n"
    );
    let mut files: Vec<(&str, &[u8])> = vec![("feature.toml", feature.as_bytes())];
    for (path, text) in server {
        files.push((path, text.as_bytes()));
    }
    signed(&files)
}

fn rift_server() -> Vec<(&'static str, String)> {
    vec![
        ("server/npcs/drone.npc.toml", DRONE.to_owned()),
        ("server/places.toml", PLACES.to_owned()),
        (
            "server/spawners.toml",
            "[[spawner]]\nnpc = \"drone\"\nregion = \"rift_home\"\nmax_alive = 1\ngroup_size = 1\nrespawn_s = 0\n".to_owned(),
        ),
    ]
}

impl H {
    fn owner_install(&mut self, arena: &str, b: Bundle) -> Result<store::Record, OpError> {
        let (s, done) = slot();
        let req = OwnerInstall {
            arena: arena.into(),
            id: ID.into(),
            version: "1.0.0".into(),
            bundle: b,
            settings: BTreeMap::new(),
        };
        let who = Who {
            binding: Some("b_owner".into()),
            player: Some("turf owner".into()),
        };
        ops::owner_install(&mut self.zone, who, req, 8, Box::new(|_| true), done);
        self.wait(&s)
    }
}

/// The arena `name` with its own NPC pack `packs/own.npcs`, whose
/// `server/places.toml` an NPC pack of [`rift_server`]'s files clashes with.
fn arena_with_own_pack(dir: &TempDir, name: &str) {
    let a = dir.0.join(format!("arenas/{name}"));
    std::fs::create_dir_all(&a).expect("mkdir");
    std::fs::write(
        a.join("arena.conf"),
        format!("{ARENA_CONF}[Npc]\nPacks = packs/own.npcs\n"),
    )
    .expect("write");
    let own = dir.0.join("packs/own.npcs/server");
    std::fs::create_dir_all(own.join("npcs")).expect("mkdir");
    std::fs::write(own.join("places.toml"), PLACES).expect("write");
    std::fs::write(
        own.join("npcs/scout.npc.toml"),
        DRONE.replace("\"drone\"", "\"scout\""),
    )
    .expect("write");
}

fn server_refs<'a>(v: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    v.iter().map(|(k, t)| (*k, t.as_str())).collect()
}

#[test]
fn an_owner_install_that_would_clash_is_refused_with_nothing_changed() {
    let dir = temp_zone();
    arena_with_own_pack(&dir, ARENA);
    let mut h = H::new(&dir);
    let before = tree(&dir);
    let server = rift_server();
    let e = h
        .owner_install(ARENA, owner_npc_bundle("1.0.0", &server_refs(&server)))
        .expect_err("refused");
    assert_eq!((e.code, e.stage), ("load_failed", Some("checking")), "{e}");
    assert_eq!(e.detail.arena.as_deref(), Some(ARENA));
    assert!(e.message.contains("server/places.toml"), "{}", e.message);
    assert!(tree(&dir) == before, "nothing changed");
}

#[test]
fn an_owner_adding_a_shared_pack_that_would_clash_is_refused() {
    let dir = temp_zone();
    arena_with_own_pack(&dir, "reef");
    let mut h = H::new(&dir);
    let server = rift_server();
    let b = owner_npc_bundle("1.0.0", &server_refs(&server));
    h.owner_install(ARENA, b.clone())
        .expect("the rift's owner installs it");
    assert!(read(&dir, &format!("arenas/{ARENA}/arena.conf")).contains(&unpacked("1.0.0")));
    let before = tree(&dir);
    let e = h.owner_install("reef", b).expect_err("refused");
    assert_eq!((e.code, e.stage), ("load_failed", Some("checking")), "{e}");
    assert_eq!(e.detail.arena.as_deref(), Some("reef"));
    assert!(tree(&dir) == before, "nothing changed");
}

#[test]
fn an_owner_install_of_a_pack_with_hooks_is_refused() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let before = tree(&dir);
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/vectors/extensions/fixtures/feature-bundle/npc-npc-pack.feature.zip");
    let mut files = bundle_files(&std::fs::read(p).expect("fixture"));
    let feature = files.get_mut("feature.toml").expect("feature.toml");
    feature.extend_from_slice(b"\n[owner]\n");
    let files: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_slice()))
        .collect();
    let e = h.owner_install(ARENA, signed(&files)).expect_err("refused");
    assert_eq!((e.code, e.stage), ("load_failed", Some("checking")), "{e}");
    assert!(e.message.contains("NPC hooks"), "{}", e.message);
    assert!(tree(&dir) == before, "nothing changed");
}

#[test]
fn a_new_npc_feature_goes_after_those_already_listed() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    h.install(install_req(npc_bundle("1.0.0", 1, DRONE), "1.0.0"))
        .expect("installed");
    // sorts before the installed feature's id, and still goes after it
    let early = "aaa.npcs";
    let scout = DRONE.replace("\"drone\"", "\"scout\"");
    let b = signed(&[
        (
            "feature.toml",
            format!("id = \"{early}\"\nversion = \"1.0.0\"\nname = \"Scouts\"\nsummary = \"A scout.\"\nlicense = \"MIT\"\nkind = \"npcs\"\n\n[requires]\nserver = [\"npc>=1\"]\nfeatures = []\n").as_bytes(),
        ),
        ("server/npcs/scout.npc.toml", scout.as_bytes()),
    ]);
    h.install(install_in(early, b, "1.0.0", ARENA))
        .expect("installed");
    let line = |dir: &TempDir| {
        read(dir, &format!("arenas/{ARENA}/arena.conf"))
            .lines()
            .find(|l| l.starts_with("Npc:Packs"))
            .map(str::to_owned)
    };
    assert_eq!(
        line(&dir).as_deref(),
        Some("Npc:Packs = features/example.npc-rift/1.0.0 features/aaa.npcs/1.0.0")
    );
    h.update(Update {
        id: ID.into(),
        version: "1.1.0".into(),
        bundle: npc_bundle("1.1.0", 1, DRONE),
        settings: BTreeMap::new(),
    })
    .expect("updated");
    assert_eq!(
        line(&dir).as_deref(),
        Some("Npc:Packs = features/example.npc-rift/1.1.0 features/aaa.npcs/1.0.0"),
        "the update keeps its place"
    );
}

#[test]
fn a_pack_clashing_with_a_zone_wide_one_the_store_would_add_is_refused() {
    // the arena takes no lines from the default arena, but once an arena
    // feature reaches it the store writes the zone-wide features' folders
    // into its own list too
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let wide = "example.npc-wide";
    let mut req = install_in(
        wide,
        npc_bundle_of(wide, "1.0.0", 1, DRONE, false, &[]),
        "1.0.0",
        ARENA,
    );
    req.scope = Scope::Zone;
    h.install(req).expect("installed zone-wide");
    let before = tree(&dir);
    let e = h
        .install(install_req(npc_bundle("1.0.0", 1, DRONE), "1.0.0"))
        .expect_err("refused");
    assert_eq!((e.code, e.stage), ("load_failed", Some("checking")), "{e}");
    assert_eq!(e.detail.arena.as_deref(), Some(ARENA));
    assert!(tree(&dir) == before, "nothing changed");
}

/// The public arenas' folder with its own NPC pack, which a zone-wide pack
/// of [`rift_server`]'s files clashes with; `running` sends a player to
/// arena "0" first.
fn public_clash(running: bool) {
    let dir = temp_zone();
    arena_with_own_pack(&dir, "(public)");
    let mut h = H::new(&dir);
    let zero = running.then(|| {
        let p = h.join("public-pilot", "0");
        h.tick(100);
        let a = h.arena_of(p);
        assert!(npc::has_world(&h.zone, a), "arena 0 runs (public)'s pack");
        a
    });
    let before = tree(&dir);
    let mut req = install_req(npc_bundle("1.0.0", 1, DRONE), "1.0.0");
    req.scope = Scope::Zone;
    let e = h.install(req).expect_err("refused");
    assert_eq!((e.code, e.stage), ("load_failed", Some("checking")), "{e}");
    assert_eq!(e.detail.arena.as_deref(), Some("(public)"));
    assert!(e.message.contains("server/places.toml"), "{}", e.message);
    assert!(tree(&dir) == before, "nothing changed");
    if let Some(a) = zero {
        h.tick(100);
        assert!(npc::has_world(&h.zone, a), "arena 0's world still runs");
    }
}

#[test]
fn a_zone_wide_pack_clashing_with_the_public_arenas_pack_is_refused() {
    public_clash(false);
}

#[test]
fn a_zone_wide_pack_clashing_with_a_running_public_arenas_pack_is_refused() {
    public_clash(true);
}

/// With no `(public)` folder and no public arena running, the public arenas
/// build from `(default)`: a zone-wide pack clashing with `(default)`'s own
/// is refused for them all the same (oss-server#584). The named arena has
/// its own config, so only the public arenas read `(default)`'s packs.
#[test]
fn a_zone_wide_pack_clashing_with_the_defaults_pack_is_refused_with_no_public_folder() {
    let dir = temp_zone();
    arena_with_own_pack(&dir, "(default)");
    assert!(!dir.0.join("arenas/(public)").exists());
    let mut h = H::new(&dir);
    let before = tree(&dir);
    let mut req = install_req(npc_bundle("1.0.0", 1, DRONE), "1.0.0");
    req.scope = Scope::Zone;
    let e = h.install(req).expect_err("refused");
    assert_eq!((e.code, e.stage), ("load_failed", Some("checking")), "{e}");
    assert_eq!(e.detail.arena.as_deref(), Some("(public)"));
    assert!(e.message.contains("server/places.toml"), "{}", e.message);
    assert!(tree(&dir) == before, "nothing changed");
}

/// The same with no clash: the zone-wide pack installs, and public arena
/// "0", which has no folder of its own, runs its NPCs.
#[test]
fn a_zone_wide_pack_with_no_public_folder_installs_and_runs_in_arena_zero() {
    let dir = temp_zone();
    assert!(!dir.0.join("arenas/(public)").exists());
    let mut h = H::new(&dir);
    let mut req = install_req(npc_bundle("1.0.0", 1, DRONE), "1.0.0");
    req.scope = Scope::Zone;
    h.install(req).expect("installed");
    let p = h.join("public-pilot", "0");
    let a = h.arena_of(p);
    h.tick(300);
    assert_eq!(h.alive(a, "drone"), 1);
}

/// With no `arenas/(default)/arena.conf` and no fallback `arena.conf`, the
/// check of the public arenas still reads the `Npc:Packs` line the install
/// would write there (oss-server#642): a zone-wide pack clashing with one
/// already installed zone-wide is refused for `(public)`, and nothing is
/// written.
#[test]
fn the_public_check_reads_the_default_config_the_install_would_create() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let wide = "example.npc-wide";
    let mut req = install_in(
        wide,
        npc_bundle_of(wide, "1.0.0", 1, DRONE, false, &[]),
        "1.0.0",
        ARENA,
    );
    req.scope = Scope::Zone;
    h.install(req).expect("installed zone-wide");
    // the file the install wrote is gone (an operator removed it, say), and
    // there is no other `arena.conf` for (public) to fall back on: the next
    // install writes it again, with both packs on its `Npc:Packs` line
    std::fs::remove_file(dir.0.join("arenas/(default)/arena.conf")).expect("rm");
    assert!(!dir.0.join("arena.conf").exists() && !dir.0.join("conf/arena.conf").exists());
    let before = tree(&dir);
    let mut req = install_req(npc_bundle("1.0.0", 1, DRONE), "1.0.0");
    req.scope = Scope::Zone;
    let e = h.install(req).expect_err("refused");
    assert_eq!((e.code, e.stage), ("load_failed", Some("checking")), "{e}");
    assert_eq!(e.detail.arena.as_deref(), Some("(public)"));
    assert!(e.message.contains("more than one pack"), "{}", e.message);
    assert!(tree(&dir) == before, "nothing changed");
    assert!(!dir.0.join("arenas/(default)/arena.conf").exists());
}

/// A config folder of its own for an arena that reads another's: a stray
/// `arenas/<name>/arena.conf` no arena loads (oss-server#583).
fn stray_conf(dir: &TempDir, name: &str) {
    let a = dir.0.join(format!("arenas/{name}"));
    std::fs::create_dir_all(&a).expect("mkdir");
    std::fs::write(a.join("arena.conf"), ARENA_CONF).expect("write");
}

/// Every `arenas` or `owner_arenas` list in the installed features that is
/// `[from]`, made `[to]`.
fn rename_installed_arena(dir: &TempDir, from: &str, to: &str) {
    fn walk(v: &mut serde_json::Value, from: &str, to: &str) {
        match v {
            serde_json::Value::Object(m) => {
                for (k, v) in m.iter_mut() {
                    if (k == "arenas" || k == "owner_arenas") && *v == serde_json::json!([from]) {
                        *v = serde_json::json!([to]);
                    } else {
                        walk(v, from, to);
                    }
                }
            }
            serde_json::Value::Array(a) => a.iter_mut().for_each(|v| walk(v, from, to)),
            _ => {}
        }
    }
    let path = dir.0.join("data/features/installed.json");
    let text = std::fs::read_to_string(&path).expect("read");
    let mut v: serde_json::Value = serde_json::from_str(&text).expect("json");
    walk(&mut v, from, to);
    let renamed = serde_json::to_string(&v).expect("json");
    assert!(renamed.contains(&format!("\"{to}\"")), "renamed: {renamed}");
    std::fs::write(&path, renamed).expect("write");
}

#[test]
fn an_arena_scope_naming_a_numbered_arena_is_refused_naming_its_folder() {
    let dir = temp_zone();
    // even with folders of their own, which no arena reads
    stray_conf(&dir, "rift2");
    stray_conf(&dir, "0");
    let mut h = H::new(&dir);
    let before = tree(&dir);
    for (name, folder) in [("rift2", "arenas/rift/"), ("0", "arenas/(public)/")] {
        let req = install_in(ID, npc_bundle("1.0.0", 1, DRONE), "1.0.0", name);
        let e = h.install(req).expect_err("refused");
        assert_eq!((e.code, e.stage), ("bad_request", None), "{e}");
        assert!(e.message.contains(folder), "{name}: {}", e.message);
        assert!(tree(&dir) == before, "{name}: nothing changed");
    }
    let e = h
        .install(install_in(
            ID,
            npc_bundle("1.0.0", 1, DRONE),
            "1.0.0",
            "rift2",
        ))
        .expect_err("refused");
    assert!(e.message.contains("install to rift "), "{}", e.message);
    // a name over 19 characters with no digits is named by its folder's
    // length, not as a numbered arena
    let long = "abcdefghijklmnopqrstu";
    let e = h
        .install(install_in(ID, npc_bundle("1.0.0", 1, DRONE), "1.0.0", long))
        .expect_err("refused");
    assert_eq!((e.code, e.stage), ("bad_request", None), "{e}");
    assert!(
        e.message.contains("arenas/abcdefghijklmnopqrs/")
            && e.message.contains("19 characters")
            && !e.message.contains("with a number"),
        "{}",
        e.message
    );
    assert!(tree(&dir) == before, "{long}: nothing changed");
    // a name that is its own folder is unaffected
    h.install(install_in(
        ID,
        npc_bundle("1.0.0", 1, DRONE),
        "1.0.0",
        ARENA,
    ))
    .expect("installed");
    assert!(read(&dir, &format!("arenas/{ARENA}/arena.conf")).contains(&unpacked("1.0.0")));
}

#[test]
fn an_update_of_an_install_naming_a_numbered_arena_is_refused() {
    let dir = temp_zone();
    stray_conf(&dir, "rift2");
    let mut h = H::new(&dir);
    h.install(install_req(npc_bundle("1.0.0", 1, DRONE), "1.0.0"))
        .expect("installed");
    // as an install from before arena scopes named config folders left it
    rename_installed_arena(&dir, ARENA, "rift2");
    let before = tree(&dir);
    let up = Update {
        id: ID.into(),
        version: "1.1.0".into(),
        bundle: npc_bundle("1.1.0", 2, DRONE),
        settings: BTreeMap::new(),
    };
    let e = h.update(up).expect_err("refused");
    assert_eq!((e.code, e.stage), ("bad_request", None), "{e}");
    assert!(e.message.contains("arenas/rift/"), "{}", e.message);
    assert!(tree(&dir) == before, "nothing changed");
}

#[test]
fn an_owner_feature_in_a_numbered_arena_is_name_refused_and_an_older_one_still_updates() {
    // zone-link 0.44.0, "Numbered arenas": install_arena_feature in an arena
    // whose name ends in a digit, other than `0`, is name_refused before
    // anything changes
    let dir = temp_zone();
    stray_conf(&dir, "rift2");
    let mut h = H::new(&dir);
    let server = rift_server();
    let before = tree(&dir);
    let e = h
        .owner_install("rift2", owner_npc_bundle("1.0.0", &server_refs(&server)))
        .expect_err("refused");
    // the link asks before any fetch, with no stage (zone_arenas_features);
    // here the store refuses it again at its own install
    assert_eq!(e.code, "name_refused", "{e}");
    assert!(e.message.contains("rift"), "{}", e.message);
    assert!(tree(&dir) == before, "nothing changed");

    // one installed there before 0.44.0 is not refused: a staff update of
    // it goes through, as its owner arenas are named as they are
    h.owner_install("rift", owner_npc_bundle("1.0.0", &server_refs(&server)))
        .expect("the rift owner installs it");
    drop(h);
    rename_installed_arena(&dir, "rift", "rift2");
    let mut h = H::new(&dir);
    let up = Update {
        id: ID.into(),
        version: "1.1.0".into(),
        bundle: owner_npc_bundle("1.1.0", &server_refs(&server)),
        settings: BTreeMap::new(),
    };
    h.update(up).expect("updated");
}
