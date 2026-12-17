//! A feature's pack's look (zone-link 0.18.0) in a zone: the zone's staff
//! and an arena's owner set `look.<key>` settings, the zone checks them
//! against the pack's own `[[setting]]` and `[owner]`, writes them to the
//! pack's settings store in the writer's form, and every player in the arena
//! who runs the pack gets them in `SETTINGS`. `[Features] OwnerLookText`
//! keeps owners from text; an update whose pack drops a variant drops the
//! value. Every name here is invented for the test.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::settings::{
    self, Assembler, Chunk, Entries, ListKind, Settings, SettingsResult, SettingsSet, Status,
};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::features::ops::{
    self, Bundle, Configure, Install, OpError, OwnerInstall, OwnerSet, Scope, Update, Who,
};
use oss_server::modules::features::store;
use oss_server::modules::pack_archive;
use oss_server::modules::packsettings;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use ring::signature::{Ed25519KeyPair, KeyPair};

const SEED: [u8; 32] = [9; 32];
const ID: &str = "example.banner-run";
const PACK: &str = "example.banner-hud";
const ARENA: &str = "turf";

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

// ---- the bundle --------------------------------------------------------------

/// The pack's look: banners `classic` and, with `neon`, `neon`; with
/// `motto`, a motto; a panel size from 0.5 to 1.5.
fn look_with(neon: bool, motto: bool) -> String {
    let mut s = String::from(
        "[[variant]]\nset = \"banner\"\nid = \"classic\"\nname = \"Classic\"\ndir = \"assets/banners/classic\"\n\n",
    );
    if neon {
        s += "[[variant]]\nset = \"banner\"\nid = \"neon\"\nname = \"Neon\"\ndir = \"assets/banners/neon\"\n\n";
    }
    s += "[[setting]]\nkey = \"banner\"\ntype = \"variant\"\nfrom = \"banner\"\nname = \"Banner\"\n\n";
    if motto {
        s += "[[setting]]\nkey = \"motto\"\ntype = \"text\"\nmax = 24\ndefault = \"\"\nname = \"Motto\"\n\n";
    }
    s += "[[setting]]\nkey = \"panel_scale\"\ntype = \"scale\"\nmin = 0.5\nmax = 1.5\nname = \"Panel size\"\n";
    s
}

fn pack(version: &str, neon: bool) -> Vec<u8> {
    pack_with(version, neon, true)
}

fn pack_with(version: &str, neon: bool, motto: bool) -> Vec<u8> {
    let mut files: Vec<(&str, &[u8])> = vec![("assets/banners/classic/about.txt", b"classic")];
    if neon {
        files.push(("assets/banners/neon/about.txt", b"neon"));
    }
    pack_archive::build_archive(PACK, version, &look_with(neon, motto), &files)
}

/// A pack-only bundle whose `[owner]` names the banner (narrowed to what
/// the pack has), the motto and the panel size (0.75 to 1.25).
fn bundle(version: &str, neon: bool) -> Bundle {
    bundle_with(version, neon, true)
}

/// [`bundle`], whose pack and `[owner]` have the motto only when `motto`.
fn bundle_with(version: &str, neon: bool, motto: bool) -> Bundle {
    let pack = pack_with(version, neon, motto);
    let motto_owner = if motto { "\"look.motto\" = {}\n" } else { "" };
    let choices = if neon {
        "[\"classic\", \"neon\"]"
    } else {
        "[\"classic\"]"
    };
    let feature = format!(
        "id = \"{ID}\"\nversion = \"{version}\"\nname = \"Banner run\"\nsummary = \"Run under the arena's banner.\"\nlicense = \"MIT\"\npack = {{ id = \"{PACK}\", version = \"{version}\", sha256 = \"{}\" }}\n\n[requires]\nclient_api = \">=0.15\"\n\n[owner.settings]\n\"look.banner\" = {{ choices = {choices} }}\n{motto_owner}\"look.panel_scale\" = {{ min = 0.75, max = 1.25 }}\n",
        pack_archive::hex(&pack_archive::sha256(&pack)),
    );
    let pack_path = format!("pack/{PACK}-{version}.zip");
    let zip =
        pack_archive::stored_zip(&[("feature.toml", feature.as_bytes()), (&pack_path, &pack)]);
    Bundle {
        sha256: pack_archive::hex(&pack_archive::sha256(&zip)),
        signature: sign(&zip),
        bytes: zip,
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

fn temp_zone(features: &str) -> TempDir {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-features-look-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let public = pack_archive::hex(key().public_key().as_ref());
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            format!("[Features]\nKeys = {public}\n{features}").into_bytes(),
        ),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_go = 1\n[mod]\ncmd_go = 1\npacksettings = 1\n".to_vec(),
        ),
        ("conf/staff.conf".into(), b"[(global)]\nkeeper = mod\n".to_vec()),
        ("arenas/(default)/arena.conf".into(), b"[Lua]\nModules =\n".to_vec()),
        (format!("arenas/{ARENA}/arena.conf"), b"[Misc]\nA = 1\n".to_vec()),
        // the arena is an owned one, so an owner's pack is its own
        (
            "data/arenas.json".into(),
            format!("{{\"records\": [{{\"name\": \"{ARENA}\", \"owner\": \"turf owner\", \"pitch\": \"Laps.\", \"reason\": null, \"state\": \"active\", \"template\": \"default\"}}], \"log\": []}}").into_bytes(),
        ),
    ];
    for (path, data) in files {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    TempDir(dir)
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

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    asm: HashMap<PlayerId, Assembler<(u16, u32, u32, bool)>>,
    epoch: HashMap<PlayerId, u32>,
}

/// What a player was sent about settings: a whole `SETTINGS` (pack index,
/// revision, entries) or a write's answer.
#[derive(Debug, PartialEq)]
enum Seen {
    Settings(u16, u32, Entries),
    Result(SettingsResult),
}

fn owner() -> Who {
    Who {
        binding: Some("b_owner".into()),
        player: Some("turf owner".into()),
    }
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "features", "packsettings", "arenaown"]);
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            asm: HashMap::new(),
            epoch: HashMap::new(),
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

    fn frame(&mut self, p: PlayerId, f: Frame) {
        self.zone
            .handle_packet(p, &f.encode(Via::DATAGRAM).expect("encode"));
        self.tick(2);
    }

    /// A player who runs the pack (`version`) with the `pack_settings`
    /// capability, in the arena.
    fn join(&mut self, name: &str, version: &str, neon: bool) -> PlayerId {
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
        let v: Vec<u16> = version.split('.').map(|x| x.parse().expect("n")).collect();
        self.frame(
            p,
            Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities {
                    pack_settings: true,
                    pack_list: true,
                    ..Capabilities::default()
                },
                packs: vec![PackEntry {
                    id: PACK.into(),
                    version: [v[0], v[1], v[2]],
                    sha256: pack_archive::sha256(&pack(version, neon)),
                }],
            })),
        );
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: c2s::arena_type::NAMED,
            arena: FixedStr::new(ARENA.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        p
    }

    fn seen(&mut self, p: PlayerId) -> Vec<Seen> {
        let mut out = Vec::new();
        for (d, _) in self.lo.take(p) {
            if d.first() != Some(&ext::TYPE) {
                continue;
            }
            match Frame::decode(&d, Via::DATAGRAM).expect("frame").message {
                Message::Settings(b) => {
                    let s = Settings::decode(&b).expect("SETTINGS");
                    let asm = self.asm.entry(p).or_default();
                    if let Some(((idx, epoch, rev, _), list)) =
                        asm.push(s.header(), &s.chunk).expect("in order")
                    {
                        self.epoch.insert(p, epoch);
                        let e = settings::decode_list(ListKind::Settings, &list).expect("list");
                        out.push(Seen::Settings(idx, rev, e));
                    }
                }
                Message::SettingsResult(b) => {
                    out.push(Seen::Result(SettingsResult::decode(&b).expect("result")));
                }
                _ => {}
            }
        }
        out
    }

    /// The last `SETTINGS` entries `p` was sent since the last look.
    fn last_settings(&mut self, p: PlayerId) -> Option<Entries> {
        self.seen(p).into_iter().rev().find_map(|s| match s {
            Seen::Settings(_, _, e) => Some(e),
            Seen::Result(_) => None,
        })
    }

    /// A player's own write of `changes` to pack 0, in one chunk.
    fn write(&mut self, p: PlayerId, base: u32, changes: &Entries) {
        let list = settings::encode_list(ListKind::Changes, changes).expect("list");
        let set = SettingsSet {
            pack_idx: 0,
            request: 1,
            epoch: self.epoch.get(&p).copied().unwrap_or(0),
            base,
            chunk: Chunk {
                total: list.len() as u16,
                offset: 0,
                data: list,
            },
        };
        let mut body = Vec::new();
        set.encode(&mut body).expect("encode");
        self.frame(p, Frame::control(Message::SettingsSet(body)));
    }

    fn wait<T>(&mut self, s: &Slot<T>) -> Result<T, OpError> {
        for _ in 0..1500 {
            if let Some(r) = s.lock().expect("lock").take() {
                // what the op sent goes out on the next ticks
                self.tick(2);
                return r;
            }
            self.tick(1);
        }
        panic!("the op never answered");
    }

    fn install(&mut self, settings: &[(&str, &str)]) -> Result<store::Record, OpError> {
        let (s, done) = slot();
        let req = Install {
            id: ID.into(),
            version: "1.0.0".into(),
            bundle: bundle("1.0.0", true),
            scope: Scope::Arenas(vec![ARENA.into()]),
            settings: map(settings),
            pack_required: false,
        };
        ops::install(&mut self.zone, Who::default(), req, done);
        self.wait(&s)
    }

    fn owner_install(&mut self, settings: &[(&str, &str)]) -> Result<store::Record, OpError> {
        let (s, done) = slot();
        let req = OwnerInstall {
            arena: ARENA.into(),
            id: ID.into(),
            version: "1.0.0".into(),
            bundle: bundle("1.0.0", true),
            settings: map(settings),
        };
        ops::owner_install(&mut self.zone, owner(), req, 8, Box::new(|_| true), done);
        self.wait(&s)
    }

    fn owner_set(&mut self, settings: &[(&str, Option<&str>)]) -> Result<store::Record, OpError> {
        let (s, done) = slot();
        let req = OwnerSet {
            arena: ARENA.into(),
            id: ID.into(),
            settings: settings
                .iter()
                .map(|(k, v)| ((*k).into(), v.map(Into::into)))
                .collect(),
        };
        ops::owner_set(&mut self.zone, owner(), req, Box::new(|_| true), done);
        self.wait(&s).map(|(_, r)| r)
    }

    fn configure(&mut self, settings: &[(&str, Option<&str>)]) -> Result<store::Record, OpError> {
        let (s, done) = slot();
        let req = Configure {
            id: ID.into(),
            target: ARENA.into(),
            settings: settings
                .iter()
                .map(|(k, v)| ((*k).into(), v.map(Into::into)))
                .collect(),
            preview: false,
        };
        ops::configure(&mut self.zone, Who::default(), req, done);
        self.wait(&s).map(|(_, r)| r)
    }

    fn update(&mut self, neon: bool) -> Result<store::Record, OpError> {
        self.update_with(bundle("1.1.0", neon))
    }

    fn update_with(&mut self, bundle: Bundle) -> Result<store::Record, OpError> {
        let (s, done) = slot();
        let req = Update {
            id: ID.into(),
            version: "1.1.0".into(),
            bundle,
            settings: BTreeMap::new(),
        };
        ops::update(&mut self.zone, Who::default(), req, done);
        self.wait(&s).map(|(r, _)| r)
    }

    /// The pack's store for the arena.
    fn store(&self) -> oss_proto::ext::settings::Store {
        let dir = packsettings::store_dir(&self.zone).expect("store dir");
        packsettings::read_file(&packsettings::settings_path(&dir, ARENA, PACK)).unwrap_or_default()
    }

    fn look_keys(&self) -> BTreeMap<String, String> {
        self.store()
            .entries
            .into_iter()
            .filter(|(k, _)| k.starts_with("look."))
            .map(|(k, v)| (k, String::from_utf8(v).expect("text")))
            .collect()
    }
}

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}

fn strings(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    map(pairs)
}

fn entries(pairs: &[(&str, &str)]) -> Entries {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.as_bytes().to_vec()))
        .collect()
}

fn problems(e: &OpError) -> Vec<(Option<String>, String, &'static str)> {
    e.detail
        .settings
        .iter()
        .map(|p| (p.arena.clone(), p.key.clone(), p.problem))
        .collect()
}

// ---- the tests ---------------------------------------------------------------

#[test]
fn an_owners_look_reaches_another_player_in_the_arena() {
    let dir = temp_zone("");
    let mut h = H::new(&dir);
    let r = h
        .owner_install(&[("look.Banner", "neon"), ("look.panel_scale", "1.10")])
        .expect("installed");
    assert_eq!(
        r.settings[ARENA],
        strings(&[("look.Banner", "neon"), ("look.panel_scale", "1.10")]),
        "the record keeps the values as given"
    );
    let look = r.look.as_ref().expect("the record keeps the pack's look");
    assert_eq!(look["settings"].as_array().map(Vec::len), Some(3));
    assert_eq!(
        h.look_keys(),
        strings(&[("look.banner", "neon"), ("look.panel_scale", "1.1")]),
        "the store has the pack's spelling and the writer's form"
    );
    // players who run the pack, entering the arena now
    let writer = h.join("Pilot", "1.0.0", true);
    let other = h.join("Wing", "1.0.0", true);
    assert_eq!(
        h.last_settings(other),
        Some(entries(&[
            ("look.banner", "neon"),
            ("look.panel_scale", "1.1")
        ]))
    );
    h.seen(writer);

    h.owner_set(&[("look.motto", Some("Hold the line")), ("look.Banner", None)])
        .expect("set");
    assert_eq!(
        h.look_keys(),
        strings(&[("look.motto", "Hold the line"), ("look.panel_scale", "1.1")])
    );
    assert_eq!(
        h.last_settings(other),
        Some(entries(&[
            ("look.motto", "Hold the line"),
            ("look.panel_scale", "1.1"),
        ])),
        "unset, the banner's key is gone: the pack's default"
    );
}

#[test]
fn a_value_out_of_range_is_refused_per_key_and_nothing_is_written() {
    let dir = temp_zone("");
    let mut h = H::new(&dir);
    h.owner_install(&[("look.banner", "neon")])
        .expect("installed");
    let before = h.store();
    let e = h
        .owner_set(&[
            // within the setting's 0.5 to 1.5, outside [owner]'s 1.25
            ("look.panel_scale", Some("1.5")),
            ("look.banner", Some("stencil")),
            ("look.trail", Some("1")),
        ])
        .expect_err("refused");
    assert_eq!(e.code, "bad_settings", "{e:?}");
    assert_eq!(
        problems(&e),
        [
            (None, "look.trail".into(), "unknown"),
            (Some(ARENA.into()), "look.banner".into(), "invalid"),
            (Some(ARENA.into()), "look.panel_scale".into(), "invalid"),
        ],
        "unknown first, then the pack's [[setting]] order"
    );
    let after = h.store();
    assert_eq!(
        (after.revision, after.entries),
        (before.revision, before.entries)
    );

    // staff are held to the setting's own range only
    h.configure(&[("look.panel_scale", Some("1.5"))])
        .expect("within the setting");
    let e = h
        .configure(&[("look.panel_scale", Some("1.6"))])
        .expect_err("outside the setting");
    assert_eq!(
        problems(&e),
        [(Some(ARENA.into()), "look.panel_scale".into(), "invalid")]
    );
}

#[test]
fn a_player_may_not_write_a_look_key_even_staff() {
    let dir = temp_zone("");
    let mut h = H::new(&dir);
    h.install(&[("look.banner", "neon")]).expect("installed");
    let p = h.join("Pilot", "1.0.0", true);
    let rev = h.store().revision;
    h.seen(p);
    h.write(p, rev, &entries(&[("look.banner", "classic")]));
    let answer = h.seen(p).into_iter().find_map(|s| match s {
        Seen::Result(r) => Some(r.status),
        Seen::Settings(..) => None,
    });
    assert_eq!(answer, Some(Status::Denied));
    assert_eq!(h.look_keys(), strings(&[("look.banner", "neon")]));
}

#[test]
fn with_owner_look_text_off_owners_cannot_set_text_but_staff_can() {
    let dir = temp_zone("OwnerLookText = off\n");
    let mut h = H::new(&dir);
    h.owner_install(&[("look.banner", "neon")])
        .expect("installed");
    let e = h
        .owner_set(&[("look.motto", Some("Hold the line"))])
        .expect_err("not the owner's");
    assert_eq!(problems(&e), [(None, "look.motto".into(), "not_owner")]);
    h.configure(&[("look.motto", Some("Hold the line"))])
        .expect("staff may");
    assert_eq!(
        h.look_keys(),
        strings(&[("look.banner", "neon"), ("look.motto", "Hold the line")])
    );
}

#[test]
fn an_update_whose_pack_drops_a_variant_falls_back_and_says_so() {
    let dir = temp_zone("");
    let mut h = H::new(&dir);
    h.install(&[("look.banner", "neon"), ("look.motto", "Go")])
        .expect("installed");
    let r = h.update(false).expect("updated");
    assert_eq!(
        r.settings[ARENA],
        strings(&[("look.motto", "Go")]),
        "the banner is dropped"
    );
    assert_eq!(h.look_keys(), strings(&[("look.motto", "Go")]));
    let p = h.join("Pilot", "1.1.0", false);
    assert_eq!(
        h.last_settings(p),
        Some(entries(&[("look.motto", "Go")])),
        "the pack falls back to its default banner"
    );
    assert_eq!(
        oss_server::modules::features::notes(&h.zone, ID, &[ARENA.into()]),
        [(
            ARENA.to_string(),
            "warn",
            format!(
                "look.banner \"neon\" does not fit {PACK} 1.1.0; using the zone's or the default."
            ),
        )],
        "the feature's log says why"
    );
}

#[test]
fn an_update_whose_pack_drops_a_setting_drops_its_value_and_says_so() {
    let dir = temp_zone("");
    let mut h = H::new(&dir);
    h.install(&[("look.banner", "neon"), ("look.motto", "Go")])
        .expect("installed");
    let r = h
        .update_with(bundle_with("1.1.0", true, false))
        .expect("updated, not refused for a key the pack no longer has");
    assert_eq!(
        r.settings[ARENA],
        strings(&[("look.banner", "neon")]),
        "the motto is dropped"
    );
    assert_eq!(h.look_keys(), strings(&[("look.banner", "neon")]));
    assert_eq!(
        oss_server::modules::features::notes(&h.zone, ID, &[ARENA.into()]),
        [(
            ARENA.to_string(),
            "warn",
            format!(
                "look.motto \"Go\" does not fit {PACK} 1.1.0; using the zone's or the default."
            ),
        )],
        "the feature's log says why"
    );
}
