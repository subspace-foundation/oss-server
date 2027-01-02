//! The zone-link 0.2.1 feature vectors (`features.json`, and the
//! `answer.json` cases that model a features store), run against a real
//! zone: each case's model zone is built on disk (configuration, groups,
//! maps with the case's regions, players in the live arenas), its installed
//! features installed through the features store, and the request answered
//! by the link's own [`serve`] with the store doing the work. What a model
//! zone states but a real one can't be made to do on demand (a module that
//! fails to start, a throwaway load that fails, a fetch, a rollback that
//! fails) goes through the zone's seams: [`ModuleStatus`], [`LoadCheck`],
//! [`ModuleLogs`] and [`Fetch`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::wire::FixedStr;
use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown;
use oss_server::modules::core as core_mod;
use oss_server::modules::features::ops::{self as fops, Bundle, Install, OpError, Scope, Who};
use oss_server::modules::features::{
    LoadCheck, LoadCheckSource, ModuleState, ModuleStatus, NativeCapabilities, ServerApi,
    StatusSource, WriteCheck, WriteCheckSource, bundle, graphics, store,
};
use oss_server::modules::zonelink::features::allowed;
use oss_server::modules::zonelink::fetch::{Fetch, FetchError, Fetching};
use oss_server::modules::zonelink::live::LiveZone;
use oss_server::modules::zonelink::ops;
use oss_server::modules::zonelink::proto::{self, Frame, Software};
use oss_server::modules::zonelink::serve::{
    self, FetchWith, Game, Job, Link, LogLine, LogSource, ModuleLogs, Req,
};
use oss_server::net::Loopback;
use oss_server::player::ClientKind;
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};

const VECTORS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/vectors/extensions/zone-link"
);
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/vectors/extensions/fixtures"
);

fn load(name: &str) -> Vec<Value> {
    let text = std::fs::read_to_string(format!("{VECTORS}/{name}.json")).expect("vectors");
    let v: Value = serde_json::from_str(&text).expect("json");
    v["cases"].as_array().expect("cases").clone()
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{FIXTURES}/{name}")).expect("fixture")
}

/// The harness's own signing key, for the features a case has installed
/// already: the vectors' keys are not public, and the harness trusts this
/// one only while it installs them.
fn harness_key() -> ring::signature::Ed25519KeyPair {
    ring::signature::Ed25519KeyPair::from_seed_unchecked(&[0x5a; 32]).expect("key")
}

fn harness_public() -> String {
    use ring::signature::KeyPair;
    hex(harness_key().public_key().as_ref())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|k| u8::from_str_radix(&s[k..k + 2], 16).expect("hex"))
        .collect()
}

/// A signature by the harness's key, as feature-bundle signs.
fn harness_sign(sha256_hex: &str) -> String {
    let message = format!("feature-bundle/1 sign\n{sha256_hex}\n");
    let sig = harness_key().sign(message.as_bytes());
    format!(
        "feature-bundle-signature 1\nkey {}\nsig {}\n",
        harness_public(),
        hex(sig.as_ref())
    )
}

/// `[Features] Keys` as the case gives them.
fn keys_line(i: &Value) -> String {
    format!("Keys = {}\n", strings(&i["keys"]).join(", "))
}

fn sha_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ---- the zone on disk -----------------------------------------------------------

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);

/// What the case expects, an owner feature entry without graphics as
/// [`bare_graphics`] leaves it.
fn wanted(c: &Value) -> Value {
    bare_graphics(&c["expect"]["ok"])
}

/// An owner feature entry with no graphics as a vector file from before
/// zone-link 0.29.0 writes it: the spec compares an entry that has neither
/// `graphics` nor `graphics_name` as if it had `{}` and `null`, so each
/// side's `{}` and `null` are left out, wherever they stand.
fn bare_graphics(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let none = o.get("graphics") == Some(&json!({}))
                && o.get("graphics_name") == Some(&Value::Null);
            Value::Object(
                o.iter()
                    .filter(|(k, _)| !(none && (*k == "graphics" || *k == "graphics_name")))
                    .map(|(k, x)| (k.clone(), bare_graphics(x)))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(bare_graphics).collect()),
        other => other.clone(),
    }
}

/// `zone_info`'s `ops` without `my_rights`. The vendored `zone_info` cases
/// are from zone-link versions before 0.28.0, which had no `my_rights`; the
/// 0.28.0 files list every op of the page, the owner script ops and
/// `set_arena_npc_pack` included, which this server doesn't offer yet. So
/// the runner compares a `zone_info` result with `my_rights` left out of
/// its `ops`, wherever it stands in the result. Those cases also predate
/// the owner scripts (zone-link 0.27.0), so the seven script ops are left
/// out of `ops` too, and `owner_scripts` and `script_store_max_bytes` out
/// of `arenas`, and so are zone-link 0.41.0's `arena_zone_packs` and
/// `set_arena_zone_pack`.
fn before_my_rights(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let info = o.contains_key("protocol") && o["ops"].is_array();
            Value::Object(
                o.iter()
                    .map(|(k, x)| {
                        let x = if info && k == "ops" {
                            Value::Array(
                                x.as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter(|op| {
                                        !matches!(
                                            op.as_str(),
                                            Some(
                                                "my_rights"
                                                    | "set_arena_feature_graphics"
                                                    | "arena_zone_packs"
                                                    | "set_arena_zone_pack"
                                            )
                                        ) && !op.as_str().is_some_and(|o| {
                                            oss_server::modules::zonelink::writes::OPS.contains(&o)
                                                && (o.contains("script") || o.contains("timers"))
                                        })
                                    })
                                    .cloned()
                                    .collect(),
                            )
                        } else if info && k == "arenas" {
                            let mut a = before_my_rights(x);
                            if let Some(o) = a.as_object_mut() {
                                o.remove("owner_scripts");
                                o.remove("script_store_max_bytes");
                                o.remove("timers_max");
                            }
                            a
                        } else {
                            before_my_rights(x)
                        };
                        (k.clone(), x)
                    })
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(before_my_rights).collect()),
        other => other.clone(),
    }
}

/// A level whose regions are named squares, one per name.
fn level(regions: &[String]) -> Vec<u8> {
    use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap};
    let chunks = regions
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let mut tiles = RegionBitmap::new();
            let at = 100 + 20 * i as u32;
            for x in at..at + 10 {
                for y in at..at + 10 {
                    tiles.set(x, y, true);
                }
            }
            Chunk::Region(Region::new(name, &tiles))
        })
        .collect();
    Level {
        metadata: Some(Metadata {
            reserved: 0,
            chunks,
        }),
        ..Level::default()
    }
    .to_bytes()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .map(|s| s.as_str().expect("string").to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Every region any arena of the case has. The installed features go in
/// while every arena's map has all of them, so a setting bound to a region
/// of one arena passes in all; the case's own maps follow.
fn every_region(i: &Value) -> Vec<String> {
    let mut all: Vec<String> = i["zone"]["arenas"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|a| strings(&a["regions"]))
        .collect();
    all.sort();
    all.dedup();
    all
}

/// The folder an arena's configuration is in: a public arena's (a number)
/// is `(public)`.
fn folder(arena: &str) -> String {
    if arena.bytes().all(|b| b.is_ascii_digit()) {
        "(public)".into()
    } else {
        arena.into()
    }
}

/// Writes each arena's own map.
fn own_maps(dir: &TempDir, i: &Value) {
    for a in i["zone"]["arenas"].as_array().expect("arenas") {
        let name = a["name"].as_str().expect("arena name");
        std::fs::write(
            dir.0.join(format!("arenas/{}/{name}.lvl", folder(name))),
            level(&strings(&a["regions"])),
        )
        .expect("map");
    }
}

/// Whether the zone has a folder for the arena.
fn folder_exists(h: &H, arena: &str) -> bool {
    h.zone
        .dir
        .as_ref()
        .is_some_and(|d| d.root().join("arenas").join(folder(arena)).is_dir())
}

/// The zone packs' look values for `target` (`"zone"` or an arena), as
/// `[Look:<pack_id>]` sections. A target that is not one of the case's
/// arenas has no configuration to keep them in, so it gets none.
fn look_lines(i: &Value, target: &str) -> String {
    let mut out = String::new();
    for (pack, by) in i["zone_pack_settings"].as_object().into_iter().flatten() {
        let Some(values) = by[target].as_object() else {
            continue;
        };
        out += &format!("[Look:{pack}]\n");
        for (k, v) in values {
            out += &format!("{k} = {}\n", v.as_str().expect("value"));
        }
    }
    out
}

/// The case's zone, laid out on disk.
fn zone_dir(i: &Value) -> TempDir {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("zl-features-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let w = |p: &str, data: &[u8]| {
        let p = dir.join(p);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    };
    // the harness's key too, until the installed features are in
    let mut global = format!(
        "[Directory]\nName = {}\n[Features]\nKeys = {}\n",
        i["zone"]["name"].as_str().expect("name"),
        strings(&i["keys"])
            .into_iter()
            .chain([harness_public()])
            .collect::<Vec<_>>()
            .join(", ")
    );
    if i.get("sources").is_some() {
        global += &format!("Sources = {}\n", strings(&i["sources"]).join(", "));
    }
    // owned arenas (zone-link 0.3.0): OwnerMay and OwnerList, and the records
    if let Some(m) = i["owner_may"].as_str() {
        global += &format!("OwnerMay = {m}\n");
    }
    if i.get("owner_list").is_some() {
        global += &format!("OwnerList = {}\n", strings(&i["owner_list"]).join(", "));
    }
    // zone-link 0.18.0
    if let Some(v) = i["owner_look_text"].as_str() {
        global += &format!("OwnerLookText = {v}\n");
    }
    // the owner writes' policy (zone-link 0.4.0 and 0.5.0)
    let mut arenas = String::new();
    for (k, key) in [
        ("writes_per_minute", "WritesPerMinute"),
        ("features_max", "FeaturesMax"),
    ] {
        if let Some(v) = i["policy"][k].as_u64() {
            arenas += &format!("{key} = {v}\n");
        }
    }
    // zone-link 0.41.0: `look` allows set_arena_zone_pack
    if let Some(v) = i["policy"]["owner_writes"].as_str() {
        arenas += &format!("OwnerWrites = {v}\n");
    }
    // zone-link 0.27.0: `all` opens every setting that is not locked
    if let Some(v) = i["policy"]["owner_settings"].as_str() {
        arenas += &format!("OwnerSettings = {v}\n");
    }
    if !arenas.is_empty() {
        global += &format!("[Arenas]\n{arenas}");
    }
    // the zone's own pack list (zone-link 0.17.0, One pack per id)
    if let Some(p) = i.get("zone_packs") {
        global += &format!(
            "[Packs]\nRequired = {}\nOptional = {}\n",
            strings(&p["required"]).join(", "),
            strings(&p["optional"]).join(", ")
        );
    }
    if let Some(r) = i.get("records") {
        let log = i.get("log").cloned().unwrap_or(json!([]));
        w(
            "data/arenas.json",
            serde_json::to_string(&json!({"records": r, "log": log}))
                .expect("records")
                .as_bytes(),
        );
    }
    w("conf/global.conf", global.as_bytes());
    w(
        "conf/passwd.conf",
        b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
    );
    // a group per player, globally and per arena
    // players may enter arenas
    let mut groupdef = String::from("[default]\ncmd_go\n");
    let mut staff: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, (name, g)) in i["groups"].as_object().into_iter().flatten().enumerate() {
        let global = strings(&g["global"]);
        if !global.is_empty() {
            groupdef += &format!("[g{k}]\n{}\n", global.join("\n"));
            staff
                .entry("(global)".into())
                .or_default()
                .push(format!("{name} = g{k}"));
        }
        for (arena, caps) in g["arenas"].as_object().into_iter().flatten() {
            groupdef += &format!("[g{k}{arena}]\n{}\n", strings(caps).join("\n"));
            staff
                .entry(arena.clone())
                .or_default()
                .push(format!("{name} = g{k}{arena}"));
        }
    }
    w("conf/groupdef.conf", groupdef.as_bytes());
    let staff: String = staff
        .iter()
        .map(|(s, lines)| format!("[{s}]\n{}\n", lines.join("\n")))
        .collect();
    w("conf/staff.conf", staff.as_bytes());
    // the zone packs' archives and look values (zone-link 0.23.0)
    for (entry, f) in i["zone_pack_files"].as_object().into_iter().flatten() {
        let (id, version) = entry.split_once(' ').expect("id version");
        w(
            &format!("packs/{id}-{version}.zip"),
            &fixture(f["archive_file"].as_str().expect("archive_file")),
        );
    }
    w(
        "arenas/(default)/arena.conf",
        format!("[Lua]\nModules =\n{}", look_lines(i, "zone")).as_bytes(),
    );
    for a in i["zone"]["arenas"].as_array().expect("arenas") {
        let name = a["name"].as_str().expect("arena name");
        let folder = folder(name);
        // its level files (each written unless `missing`), then its owner's
        // files (zone-link 0.29.0 compares the level files a zone lists)
        let mut level_files = Vec::new();
        for lf in a["level_files"].as_array().into_iter().flatten() {
            let n = lf["name"].as_str().expect("name");
            if let Some(h) = lf["data_hex"].as_str() {
                w(&format!("arenas/{folder}/{n}"), &unhex(h));
            }
            level_files.push(n.to_owned());
        }
        let mut owner_files = Vec::new();
        for of in a["owner_files"].as_array().into_iter().flatten() {
            let n = of["name"].as_str().expect("name");
            let data = unhex(of["data_hex"].as_str().expect("data_hex"));
            w(&format!("arenas/{folder}/owner/{n}"), &data);
            owner_files.push(json!({"name": n, "size": data.len(), "sha256": sha_hex(&data)}));
            level_files.push(format!("owner/{n}"));
        }
        // the arena's own settings, as its configuration holds them, or
        // with `seed_owner` (this harness's, oss-server#714) as its owner's
        // values, in owner.json and the owner.conf the arena includes
        let seeded: Vec<(&str, &str, &str)> = a["settings"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|st| {
                (
                    st["section"].as_str().expect("section"),
                    st["key"].as_str().expect("key"),
                    st["value"].as_str().expect("value"),
                )
            })
            .collect();
        let as_owner = i["seed_owner"] == true && !seeded.is_empty();
        let lines = |list: &[(&str, &str, &str)]| -> String {
            list.iter()
                .map(|(s, k, v)| format!("{s}:{k} = {v}\n"))
                .collect()
        };
        if !owner_files.is_empty() || as_owner {
            let mut state = json!({"files": owner_files});
            if as_owner {
                state["settings"] = json!(seeded);
                w(
                    &format!("arenas/{folder}/owner.conf"),
                    lines(&seeded).as_bytes(),
                );
            }
            w(
                &format!("arenas/{folder}/owner.json"),
                state.to_string().as_bytes(),
            );
        }
        let level_line = if level_files.is_empty() {
            String::new()
        } else {
            format!("LevelFiles = {}\n", level_files.join(","))
        };
        let own = if as_owner {
            "#include owner.conf\n".to_string()
        } else {
            lines(&seeded)
        };
        w(
            &format!("arenas/{folder}/arena.conf"),
            format!(
                "[General]\nMap = {name}.lvl\n{level_line}[Lua]\nModules =\n{}{own}",
                look_lines(i, name)
            )
            .as_bytes(),
        );
        w(
            &format!("arenas/{folder}/{name}.lvl"),
            &level(&every_region(i)),
        );
    }
    // modules the zone runs without a feature
    for m in i["modules"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(m, _)| m)
    {
        w(
            &format!("lua/{m}/main.lua"),
            b"-- a module of the zone's own\n",
        );
    }
    TempDir(dir)
}

// ---- the seams ------------------------------------------------------------------

/// The case's word on modules: what `start_errors`, `status_errors` and
/// `rollback_fails` say. Until `live`, every module runs (the installed
/// features go in).
struct Model {
    live: AtomicBool,
    /// bundle SHA-256 → arena → text (`timeout`: no answer)
    start_errors: BTreeMap<String, BTreeMap<String, String>>,
    /// module → arena → text, for the installed features
    status_errors: BTreeMap<String, BTreeMap<String, String>>,
    load_errors: BTreeMap<String, BTreeMap<String, String>>,
    logs: BTreeMap<String, Vec<(String, LogLine)>>,
    rollback_fails: bool,
    sabotaged: AtomicBool,
    /// The op has answered: its starts are over.
    over: AtomicBool,
    /// module → the archive it ran last
    seen: Mutex<BTreeMap<String, String>>,
}

fn text_map(v: &Value) -> BTreeMap<String, BTreeMap<String, String>> {
    v.as_object()
        .into_iter()
        .flatten()
        .map(|(k, m)| {
            (
                k.clone(),
                m.as_object()
                    .into_iter()
                    .flatten()
                    .map(|(a, t)| (a.clone(), t.as_str().expect("text").to_owned()))
                    .collect(),
            )
        })
        .collect()
}

struct Status(Arc<Model>);

impl ModuleStatus for Status {
    fn state(&self, zone: &Zone, arena: ArenaId, module: &str) -> Option<ModuleState> {
        let running = Some(ModuleState {
            running: true,
            last_error: None,
        });
        let m = &self.0;
        if !m.live.load(Ordering::SeqCst) {
            return running;
        }
        let name = zone.arenas.get(arena)?.name.clone();
        let p = fops::paths(zone);
        // once sabotaged the records can't be read: the module's archive
        // is the one it had
        let sha = store::read_records(&p)
            .ok()
            .and_then(|r| {
                r.values()
                    .find(|r| r.module.as_deref() == Some(module))
                    .map(|r| r.sha256.clone())
            })
            .or_else(|| {
                let seen = m.seen.lock().expect("lock");
                seen.get(module).cloned()
            });
        if let Some(s) = &sha {
            m.seen
                .lock()
                .expect("lock")
                .insert(module.to_owned(), s.clone());
        }
        if let Some(text) = sha
            .as_ref()
            .filter(|_| !m.over.load(Ordering::SeqCst))
            .and_then(|s| m.start_errors.get(s))
            .and_then(|a| a.get(&name))
        {
            if m.rollback_fails && !m.sabotaged.swap(true, Ordering::SeqCst) {
                // the records file becomes something the rollback can't
                // write over
                let records = p.records();
                std::fs::remove_file(&records).expect("rm records");
                std::fs::create_dir_all(records.join("in-the-way")).expect("mkdir");
            }
            if text == "timeout" {
                return None;
            }
            return Some(ModuleState {
                running: false,
                last_error: Some(text.clone()),
            });
        }
        if let Some(text) = m.status_errors.get(module).and_then(|a| a.get(&name)) {
            return Some(ModuleState {
                running: false,
                last_error: Some(text.clone()),
            });
        }
        running
    }
}

/// `write_fails` (zone pack ops): the first store write fails. With
/// `rollback_fails`, the records file then becomes something the rollback
/// can't read, as for the feature ops: the files go back, and it fails.
struct Writes {
    model: Arc<Model>,
    write_fails: bool,
    records: PathBuf,
    failed: AtomicBool,
}

impl WriteCheck for Writes {
    fn check(&self, path: &std::path::Path) -> std::io::Result<()> {
        let store = path.extension().is_some_and(|e| e == "settings");
        if !(self.write_fails && store) || self.failed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        // put back by `finish`, as the feature ops' sabotage is
        if self.model.rollback_fails && !self.model.sabotaged.swap(true, Ordering::SeqCst) {
            let _ = std::fs::remove_file(&self.records);
            std::fs::create_dir_all(self.records.join("in-the-way"))?;
        }
        Err(std::io::Error::other("the case's store write fails"))
    }
}

struct Loads(Arc<Model>);

impl LoadCheck for Loads {
    fn check(&self, _zone: &Zone, sha256: &str, arena: &str) -> Option<String> {
        self.0.load_errors.get(sha256)?.get(arena).cloned()
    }
}

struct Logs(Arc<Model>);

impl ModuleLogs for Logs {
    fn lines(&self, _zone: &Zone, module: &str, arenas: &[String]) -> Vec<(String, LogLine)> {
        self.0
            .logs
            .get(module)
            .into_iter()
            .flatten()
            .filter(|(a, _)| arenas.contains(a))
            .cloned()
            .collect()
    }
}

/// `fetch`: url → archive, bytes (`data_hex`, zone-link 0.29.0's
/// pictures) or status; a url not in it is not reachable. Counts the
/// fetches asked for.
struct Net(BTreeMap<String, Value>, Arc<AtomicU64>);

impl Fetch for Net {
    fn fetch(&self, url: String, sources: Vec<String>) -> Fetching {
        self.1.fetch_add(1, Ordering::SeqCst);
        let got = if !allowed(&url, &sources) {
            Err(FetchError {
                code: "source_denied",
                message: String::new(),
            })
        } else {
            match self.0.get(&url) {
                Some(v) if v.get("archive_file").is_some() => {
                    Ok(fixture(v["archive_file"].as_str().expect("archive_file")))
                }
                Some(v) if v.get("data_hex").is_some() => {
                    Ok(unhex(v["data_hex"].as_str().expect("data_hex")))
                }
                _ => Err(FetchError {
                    code: "fetch_failed",
                    message: String::new(),
                }),
            }
        };
        Box::pin(async move { got })
    }
}

/// The game thread: jobs wait until the harness runs them between ticks.
#[derive(Clone, Default)]
struct Queue(Arc<Mutex<Vec<Job>>>);

impl Game for Queue {
    fn run(&self, job: Job) -> bool {
        self.0.lock().expect("lock").push(job);
        true
    }
}

// ---- driving the zone -------------------------------------------------------------

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    queue: Queue,
}

impl H {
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
        for _ in 0..20 {
            self.tick();
        }
    }

    /// Ticks until `slot` is filled (at most 20 seconds of ticks).
    fn wait<T>(&mut self, slot: &Arc<Mutex<Option<T>>>) -> T {
        for _ in 0..2000 {
            if let Some(v) = slot.lock().expect("lock").take() {
                return v;
            }
            self.tick();
        }
        panic!("no answer");
    }
}

/// Installs one of the case's installed features through the store.
/// Puts in place a feature the case has installed already: installed by
/// staff in the arenas of the zone it runs in, then its record made the
/// case's (scope, arenas, owner arenas and settings), which a real zone
/// may not have reached the same way.
fn install(h: &mut H, f: &Value, regions: &[String], names: &[String], order: u64) {
    let bytes = fixture(f["bundle_file"].as_str().expect("bundle_file"));
    let checked = bundle::check_feature(&bytes).expect("a good bundle");
    let sig = harness_sign(&sha_hex(&bytes));
    // a public arena (`0`, zone-link 0.25.0) has its config in `(public)`,
    // which `install_feature` does not name, and a numbered one (`field1`)
    // reads its base name's folder, which `install_feature` refuses
    // (oss-server#583): it is installed in a named arena and given the
    // case's arenas below, as its scope is
    let staff_named = |a: &str| folder(a) == a && oss_server::arena::basename(a) == a;
    let here: Vec<String> = strings(&f["arenas"])
        .into_iter()
        .filter(|a| staff_named(a))
        .filter(|a| h.zone.arenas.iter().any(|x| x.basename == *a) || folder_exists(h, a))
        .collect();
    let here = if here.is_empty() {
        names
            .iter()
            .filter(|a| staff_named(a))
            .take(1)
            .cloned()
            .collect()
    } else {
        here
    };
    let scope = Scope::Arenas(here);
    let req = Install {
        id: checked.feature.id.clone(),
        version: checked.feature.version.clone(),
        bundle: Bundle {
            sha256: sha_hex(&bytes),
            bytes,
            signature: sig,
        },
        scope,
        settings: BTreeMap::new(),
        pack_required: f["pack_required"].as_bool().unwrap_or(false),
    };
    let mut settings: BTreeMap<String, String> = BTreeMap::new();
    for kv in f["settings"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(_, kv)| kv)
    {
        for (k, v) in kv.as_object().into_iter().flatten() {
            settings
                .entry(k.clone())
                .or_insert_with(|| v.as_str().expect("value").to_owned());
        }
    }
    let r = loop {
        let mut req = req.clone();
        req.settings = settings.clone();
        let slot: Arc<Mutex<Option<Result<store::Record, OpError>>>> = Default::default();
        let s2 = slot.clone();
        fops::install(
            &mut h.zone,
            Who::default(),
            req,
            Box::new(move |_, r| *s2.lock().expect("lock") = Some(r)),
        );
        match h.wait(&slot) {
            Ok(r) => break r,
            Err(e) if e.code == "bad_settings" => {
                let mut changed = false;
                for s in &e.detail.settings {
                    if s.problem == "unbound" {
                        if let Some(r) = regions.first()
                            && !settings.contains_key(&s.key)
                        {
                            settings.insert(s.key.clone(), r.clone());
                            changed = true;
                        }
                    } else if settings.remove(&s.key).is_some() {
                        changed = true;
                    }
                }
                assert!(changed, "the installed feature installs: {e:?}");
            }
            Err(e) => panic!("the installed feature installs: {e:?}"),
        }
    };
    // its settings as the case has them, some of which (from an older
    // version, say) its schema would no longer take
    let p = fops::paths(&h.zone);
    let mut records = store::read_records(&p).expect("records");
    let rec = records.get_mut(&r.id).expect("record");
    rec.scope = f["scope"].as_str().unwrap_or("arena").to_owned();
    rec.arenas = strings(&f["arenas"]);
    rec.owner_arenas = strings(&f["owner_arenas"]);
    // installed in the case's order
    rec.owner_order = rec
        .owner_arenas
        .iter()
        .map(|a| (a.clone(), order))
        .collect();
    rec.settings = f["settings"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(t, kv)| {
            (
                t.clone(),
                kv.as_object()
                    .into_iter()
                    .flatten()
                    .map(|(k, v)| (k.clone(), v.as_str().expect("value").to_owned()))
                    .collect(),
            )
        })
        .collect();
    // its picks before the op (zone-link 0.29.0), each picture where the
    // zone keeps it
    for (arena, slots) in f["graphics"].as_object().into_iter().flatten() {
        for (slot, pic) in slots.as_object().into_iter().flatten() {
            let data = unhex(pic["data_hex"].as_str().expect("data_hex"));
            let pick: graphics::Pick = serde_json::from_value(json!({
                "sha256": sha_hex(&data),
                "size": data.len(),
                "type": pic["type"],
            }))
            .expect("pick");
            let path = graphics::picture_path(&p.pictures(), &pick);
            std::fs::create_dir_all(p.pictures()).expect("mkdir");
            std::fs::write(path, &data).expect("picture");
            rec.graphics
                .entry(arena.clone())
                .or_default()
                .insert(slot.clone(), pick);
        }
    }
    store::write_durably(
        &p.records(),
        &store::records_bytes(&records).expect("records bytes"),
    )
    .expect("write records");
}

/// `installed_at_turn` (zone-link 0.29.1): the installed features as a
/// sysop's update leaves them at the op's turn. Each feature whose bundle
/// differs is updated through the store, with the harness's key trusted
/// for it as it was for the installed features.
fn update_at_turn(h: &mut H, dir: &TempDir, i: &Value) {
    let global = dir.0.join("conf/global.conf");
    let text = std::fs::read_to_string(&global).expect("global.conf");
    let trusting = text.replace(
        &keys_line(i),
        &format!("{}, {}\n", keys_line(i).trim_end(), harness_public()),
    );
    std::fs::write(&global, &trusting).expect("global.conf");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    let p = fops::paths(&h.zone);
    for f in i["installed_at_turn"].as_array().into_iter().flatten() {
        let bytes = fixture(f["bundle_file"].as_str().expect("bundle_file"));
        let sha = sha_hex(&bytes);
        let checked = bundle::check_feature(&bytes).expect("a good bundle");
        let records = store::read_records(&p).expect("records");
        if records
            .get(&checked.feature.id)
            .is_none_or(|r| r.sha256 == sha)
        {
            continue;
        }
        let req = fops::Update {
            id: checked.feature.id.clone(),
            version: checked.feature.version.clone(),
            bundle: Bundle {
                signature: harness_sign(&sha),
                sha256: sha,
                bytes,
            },
            settings: BTreeMap::new(),
        };
        let slot: Arc<Mutex<Option<Result<(), OpError>>>> = Default::default();
        let s2 = slot.clone();
        fops::update(
            &mut h.zone,
            Who::default(),
            req,
            Box::new(move |_, r| *s2.lock().expect("lock") = Some(r.map(|_| ()))),
        );
        h.wait(&slot).expect("the update at the op's turn");
    }
    std::fs::write(&global, text).expect("global.conf");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
}

/// Blanks an error object's free text.
fn blank(e: &mut Map<String, Value>) {
    if e.contains_key("message") {
        e.insert("message".into(), "".into());
    }
}

fn frame_value(f: &Frame) -> Value {
    let mut v = serde_json::to_value(f).expect("frame");
    if let Some(e) = v.get_mut("error").and_then(Value::as_object_mut) {
        blank(e);
    }
    if let Some(p) = v
        .get_mut("ok")
        .and_then(|o| o.get_mut("problem"))
        .and_then(Value::as_object_mut)
    {
        blank(p);
    }
    v
}

/// Runs one case; gives `{"frames", "after"}`, or for a `zone_info` case
/// the `res`.
fn run(c: &Value) -> Value {
    let i = &c["input"];
    let dir = zone_dir(i);
    let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
    modules.extend(["extension", "packsettings", "features", "lua", "arenaown"]);
    let zone = ServerBuilder::new(&dir.0)
        .modules(modules)
        .build_zone()
        .expect("zone");
    let mut h = H {
        zone,
        lo: Loopback::default(),
        t: 0,
        queue: Queue::default(),
    };
    let mut logs: BTreeMap<String, Vec<(String, LogLine)>> = BTreeMap::new();
    // a feature without a module: its log is the zone's own lines
    let mut notes: Vec<(String, String, &'static str, String)> = Vec::new();
    let mut status_errors = BTreeMap::new();
    for f in i["installed"].as_array().into_iter().flatten() {
        let bytes = fixture(f["bundle_file"].as_str().expect("bundle_file"));
        let checked = bundle::check_feature(&bytes).expect("bundle");
        let module = checked.module.map(|m| m.manifest.id.clone());
        if module.is_none() {
            for l in f["log"].as_array().into_iter().flatten() {
                let level = match l["level"].as_str() {
                    Some("info") => "info",
                    Some("warn") => "warn",
                    _ => "error",
                };
                notes.push((
                    checked.feature.id.clone(),
                    l["arena"].as_str().expect("arena").to_owned(),
                    level,
                    l["text"].as_str().expect("text").to_owned(),
                ));
            }
        }
        if let Some(m) = module {
            status_errors.insert(
                m.clone(),
                text_map(&json!({"x": f["status_errors"]}))
                    .remove("x")
                    .unwrap_or_default(),
            );
            let lines = f["log"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|l| {
                    let level = match l["level"].as_str() {
                        Some("info") => "info",
                        Some("warn") => "warn",
                        _ => "error",
                    };
                    (
                        l["arena"].as_str().expect("arena").to_owned(),
                        LogLine {
                            level,
                            text: l["text"].as_str().expect("text").to_owned(),
                        },
                    )
                })
                .collect();
            logs.insert(m, lines);
        }
    }
    let model = Arc::new(Model {
        live: AtomicBool::new(false),
        start_errors: text_map(&i["start_errors"]),
        status_errors,
        load_errors: text_map(&i["load_errors"]),
        logs,
        rollback_fails: i["rollback_fails"].as_bool().unwrap_or(false),
        sabotaged: AtomicBool::new(false),
        over: AtomicBool::new(false),
        seen: Mutex::default(),
    });
    let z = &mut h.zone;
    z.res.insert(StatusSource(Arc::new(Status(model.clone()))));
    z.res
        .insert(LoadCheckSource(Arc::new(Loads(model.clone()))));
    z.res.insert(LogSource(Arc::new(Logs(model.clone()))));
    let records = fops::paths(z).records();
    z.res.insert(WriteCheckSource(Arc::new(Writes {
        model: model.clone(),
        write_fails: i["write_fails"].as_bool().unwrap_or(false),
        records,
        failed: AtomicBool::new(false),
    })));
    let net: BTreeMap<String, Value> = i["fetch"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let fetched = Arc::new(AtomicU64::new(0));
    z.res.insert(FetchWith(Arc::new(Net(net, fetched.clone()))));
    if let Some(s) = i.get("server") {
        let v =
            bundle::version_parts(s["server_api"].as_str().expect("server_api")).expect("version");
        z.res.insert(ServerApi(v));
        let caps = s["capabilities"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), v.as_u64().expect("version") as u32))
            .collect();
        z.res.insert(NativeCapabilities(caps));
    }
    let regions = every_region(i);
    let names: Vec<String> = i["zone"]["arenas"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["name"].as_str().map(str::to_owned))
        .collect();
    for (n, f) in i["installed"].as_array().into_iter().flatten().enumerate() {
        install(&mut h, f, &regions, &names, n as u64 + 1);
    }
    for (id, arena, level, text) in notes {
        oss_server::modules::features::note(&mut h.zone, &id, &arena, level, text);
    }
    // the config as the records now say
    if !i["installed"].as_array().is_none_or(Vec::is_empty) {
        fops::render_records(&mut h.zone).expect("render");
    }
    // the case's keys from here on
    let global = dir.0.join("conf/global.conf");
    let text = std::fs::read_to_string(&global).expect("global.conf");
    let text: String = text
        .lines()
        .map(|l| {
            if l.starts_with("Keys = ") {
                keys_line(i)
            } else {
                format!("{l}\n")
            }
        })
        .collect();
    std::fs::write(&global, text).expect("global.conf");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    own_maps(&dir, i);
    // the arena ops' clock, and the writes begun in the last minute
    if let Some(now) = i["now"].as_u64() {
        h.zone.res.insert(arenaown::FixedNow(now));
    }
    for (arena, times) in i["begun"].as_object().into_iter().flatten() {
        let times = times
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| t.as_u64().expect("time"))
            .collect();
        arenaown::set_begun(&mut h.zone, arena, times);
    }
    let log_before = arenaown::book(&h.zone).map_or(0, |b| b.log.len());
    // the site's arena events, after its res
    let (etx, mut erx) = tokio::sync::mpsc::unbounded_channel();
    arenaown::subscribe(
        &mut h.zone,
        etx,
        None,
        i["arena_changes"].as_bool().unwrap_or(false),
    );
    // players in the live arenas
    for a in i["zone"]["arenas"].as_array().expect("arenas") {
        if a["live"].as_bool() == Some(true) {
            let name = a["name"].as_str().expect("name");
            let n = a["players"].as_u64().unwrap_or(0).max(1);
            for k in 0..n {
                h.join(&format!("p{name}x{k}"), name);
            }
        }
    }
    model.live.store(true, Ordering::SeqCst);
    let p = fops::paths(&h.zone);
    // the pack signature files before the op (zone-link 0.42.1), in place
    // of those the installs above wrote, with their vouchers
    if let Some(files) = i.get("pack_signature_files") {
        set_signature_files(&p, files);
    }
    let records_before = std::fs::read(p.records()).ok();
    if i["blocked"].as_bool() == Some(true) {
        store::set_blocked(&p, "a vector says so").expect("blocked");
    }
    let audit_before = store::read_audit(&p).len();
    let bindings: BTreeMap<String, String> = i["bindings"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), v.as_str().expect("name").to_owned()))
        .collect();
    let scopes = strings(&i["scopes"]);
    let Frame::Req {
        id,
        op,
        binding,
        args,
    } = proto::parse_frame(&i["request"].to_string(), proto::MAX_FRAME).expect("req")
    else {
        panic!("not a req");
    };
    let in_flight = i["in_flight"].as_u64().unwrap_or(0) as usize;
    if op == "zone_info" || op == "list_arenas" {
        let software: Software =
            serde_json::from_value(i["zone"]["software"].clone()).expect("software");
        let mut view = LiveZone {
            zone: &mut h.zone,
            bindings: &bindings,
        };
        let res = ops::answer(
            &mut view, &software, &scopes, in_flight, &id, &op, &binding, &args,
        );
        return frame_value(&res);
    }
    let frames: Arc<Mutex<Vec<Frame>>> = Default::default();
    // arena_content, with the arena's owner features
    if oss_server::modules::zonelink::writes::OPS.contains(&op.as_str()) {
        let (begun, _) = arenaown::begin_write(
            &mut h.zone,
            &bindings,
            &scopes,
            in_flight,
            &id,
            &op,
            &binding,
            &args,
        );
        let oss_server::modules::zonelink::writes::Begun::Done(res) = begun else {
            panic!("the owner writes run in zonelink_vectors");
        };
        frames.lock().expect("lock").push(res);
        return finish(
            c,
            h,
            frames,
            &mut erx,
            &model,
            &p,
            None,
            audit_before,
            log_before,
            &dir,
        );
    }
    let f2 = frames.clone();
    let link = Link {
        game: Arc::new(h.queue.clone()),
        scopes,
        bindings,
        changing: Arc::new(AtomicBool::new(i["changing"].as_bool().unwrap_or(false))),
    };
    let req = Req {
        id,
        op,
        binding,
        args,
        in_flight,
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("rt");
    let done = Arc::new(Mutex::new(None::<()>));
    let d2 = done.clone();
    let task = async move {
        serve::serve(
            link,
            req,
            Arc::new(move |f| f2.lock().expect("lock").push(f)),
        )
        .await;
        *d2.lock().expect("lock") = Some(());
    };
    let mut task = Box::pin(task);
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    let _guard = rt.enter();
    let mut at_turn = i.get("installed_at_turn").is_some();
    for _ in 0..3000 {
        if task.as_mut().poll(&mut cx).is_ready() {
            break;
        }
        // the op has fetched and checked, and waits for its turn: a sysop's
        // update goes first
        if at_turn && fetched.load(Ordering::SeqCst) > 0 {
            at_turn = false;
            let held: Vec<Job> = std::mem::take(&mut *h.queue.0.lock().expect("lock"));
            update_at_turn(&mut h, &dir, i);
            h.queue.0.lock().expect("lock").extend(held);
        }
        h.tick();
    }
    assert!(
        done.lock().expect("lock").is_some(),
        "the op never answered"
    );
    finish(
        c,
        h,
        frames,
        &mut erx,
        &model,
        &p,
        records_before,
        audit_before,
        log_before,
        &dir,
    )
}

/// The case's result once its op has answered.
#[allow(clippy::too_many_arguments)]
fn finish(
    c: &Value,
    mut h: H,
    frames: Arc<Mutex<Vec<Frame>>>,
    erx: &mut tokio::sync::mpsc::UnboundedReceiver<Frame>,
    model: &Model,
    p: &store::Paths,
    records_before: Option<Vec<u8>>,
    audit_before: usize,
    log_before: usize,
    _dir: &TempDir,
) -> Value {
    let i = &c["input"];
    model.over.store(true, Ordering::SeqCst);
    if i["check_cleared"] == true {
        check_cleared(&mut h.zone, p, i);
    }
    // a rollback that failed left the records unreadable; put them back as
    // the operator would, to read what is installed
    if model.sabotaged.load(Ordering::SeqCst) {
        let _ = std::fs::remove_dir_all(p.records());
        if let Some(b) = &records_before {
            std::fs::write(p.records(), b).expect("records back");
        }
    }
    let listing = fops::list(&h.zone).expect("list");
    let at_turn = i.get("installed_at_turn").is_some();
    let audit: Vec<Value> = store::read_audit(p)
        .into_iter()
        .skip(audit_before)
        .filter(|l| !(at_turn && l.op == "update_feature" && l.binding.is_none()))
        .map(|l| {
            json!({
                "binding": l.binding,
                "name": l.player.map(|n| n.to_lowercase()),
                "op": l.op,
                "id": l.id,
                "from": l.from,
                "to": l.to,
                "sha256": l.sha256,
                "result": l.result,
            })
        })
        .collect();
    let mut frames: Vec<Value> = frames
        .lock()
        .expect("lock")
        .iter()
        .map(frame_value)
        .collect();
    while let Ok(f) = erx.try_recv() {
        frames.push(frame_value(&f));
    }
    let mut after = json!({
        "features": listing.features.iter().map(|(r, s)| oss_server::modules::zonelink::features::entry(r, s)).collect::<Vec<_>>(),
        "blocked": listing.blocked,
        "audit": audit,
    });
    // the arena ops' side (zone-link 0.5.0), for the cases that have it
    let want = &c["expect"]["ok"]["after"];
    // each arena's zone keys (zone-link 0.9.0), for the cases that have them
    if want.get("stores").is_some() {
        let stores = stores(&mut h.zone, i);
        after
            .as_object_mut()
            .expect("after")
            .insert("stores".into(), stores);
    }
    // the pack signature files beside the pack archives (zone-link 0.42.1)
    if want.get("pack_signature_files").is_some() {
        after
            .as_object_mut()
            .expect("after")
            .insert("pack_signature_files".into(), signature_files(p));
    }
    // the zone packs as list_zone_packs shows them (zone-link 0.23.0)
    if want.get("zone_packs").is_some() {
        after
            .as_object_mut()
            .expect("after")
            .insert("zone_packs".into(), fops::list_zone_packs(&h.zone).into());
    }
    // each arena's level files as the zone lists them (zone-link 0.29.0):
    // what a player who enters the running arena now is sent, after its map
    if let Some(lf) = want.get("level_files").and_then(Value::as_object) {
        let mut out = Map::new();
        for name in lf.keys() {
            let a = h
                .zone
                .arenas
                .iter()
                .find(|a| a.name == *name)
                .expect("the case's level_files are a running arena's");
            let sent = a
                .ext
                .get::<oss_server::modules::mapnewsdl::ArenaDownloads>()
                .expect("the arena's downloads");
            // each as the file it was read from: a download carries a
            // shortened name
            let files: Vec<String> = oss_server::modules::mapnewsdl::lvz_files(&h.zone, a.id)
                .into_iter()
                .filter_map(|(path, _)| path.file_name().map(|n| n.to_string_lossy().into_owned()))
                .collect();
            let names: Vec<Value> = sent
                .0
                .iter()
                .skip(1)
                .map(|d| {
                    files
                        .iter()
                        .find(|f| f.starts_with(&d.name))
                        .cloned()
                        .unwrap_or_else(|| format!("{} (sent, no such file now)", d.name))
                        .into()
                })
                .collect();
            out.insert(name.clone(), names.into());
        }
        after
            .as_object_mut()
            .expect("after")
            .insert("level_files".into(), out.into());
    }
    if want.get("records").is_some() || want.get("content").is_some() {
        let book = arenaown::book(&h.zone).expect("arenaown");
        let a = after.as_object_mut().expect("after");
        a.insert(
            "records".into(),
            serde_json::to_value(book.records.values().collect::<Vec<_>>()).expect("records"),
        );
        a.insert(
            "events".into(),
            serde_json::to_value(&book.log[log_before.min(book.log.len())..]).expect("events"),
        );
        // a feature op's `content_arena` (zone-link 0.29.0)
        let arena = i["content_arena"]
            .as_str()
            .or(i["request"]["args"]["name"].as_str())
            .unwrap_or_default()
            .to_owned();
        // null after an error from steps 1 to 5 of Authorizing a request
        let early = frames.iter().any(|f| {
            f["type"] == "res"
                && [
                    "unknown_op",
                    "scope_denied",
                    "unknown_binding",
                    "bad_request",
                    "not_found",
                ]
                .contains(&f["error"]["code"].as_str().unwrap_or_default())
        });
        let mut content = if early {
            Value::Null
        } else {
            arenaown::content_now(&mut h.zone, &arena)
        };
        // the vectors give an arena regions without a map file, which a zone
        // can't have: the harness writes a map for the regions, and reads
        // `map` as the case gives it
        let given = i["zone"]["arenas"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|a| a["name"] == arena.as_str());
        if let (Some(c), Some(a)) = (content.as_object_mut(), given)
            && a["map"].is_null()
        {
            c.insert("map".into(), Value::Null);
            for f in frames.iter_mut() {
                if let Some(ok) = f.get_mut("ok").and_then(Value::as_object_mut)
                    && ok.contains_key("pending_map")
                {
                    ok.insert("map".into(), Value::Null);
                }
            }
        }
        a.insert("content".into(), content);
        // the keys the case looks at
        a.retain(|k, _| want.get(k).is_some());
    }
    json!({
        "frames": frames,
        "after": after,
    })
}

/// After an op that adds a module to an arena (zone-link 0.27.0, Applying),
/// what the case seeded in the arenas' settings is gone from the
/// configuration the module reads, the arena's merged one: a key is there
/// only as the feature's own settings give it. The owner's values hold
/// none of the module's section either (oss-server#714). A setting this
/// harness marks `kept`, in an arena the op does not add the module to or
/// after an op that rolled back, is still there as it was, in the owner's
/// values too when the case seeded it there.
fn check_cleared(zone: &mut oss_server::zone::Zone, p: &store::Paths, i: &Value) {
    use oss_server::modules::arenaown::owner;
    let records = store::read_records(p).expect("records");
    for a in i["zone"]["arenas"].as_array().expect("arenas") {
        let name = a["name"].as_str().expect("arena name");
        for st in a["settings"].as_array().into_iter().flatten() {
            let section = st["section"].as_str().expect("section");
            let key = st["key"].as_str().expect("key");
            if st["kept"] == true {
                let cfg = zone
                    .cfg
                    .open_arena(&owner::base_of(name))
                    .expect("arena config");
                assert_eq!(
                    cfg.get(section, key),
                    st["value"].as_str(),
                    "{name} {section}:{key} kept"
                );
                if i["seed_owner"] == true {
                    let held = owner::section_keys(zone, name, section);
                    assert!(held.iter().any(|k| k == key), "{name} owner keys {held:?}");
                }
                continue;
            }
            let Some(r) = records.values().find(|r| {
                r.module
                    .as_deref()
                    .is_some_and(|m| m.eq_ignore_ascii_case(section))
            }) else {
                panic!("no feature runs {section} in {name}");
            };
            let written = [name, "zone"]
                .iter()
                .filter_map(|t| r.settings.get(*t))
                .find_map(|s| s.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)))
                .map(|(_, v)| v.clone());
            let cfg = zone
                .cfg
                .open_arena(&owner::base_of(name))
                .expect("arena config");
            assert_eq!(
                cfg.get(section, key).map(str::to_owned),
                written,
                "{name} {section}:{key}"
            );
            let held = owner::section_keys(zone, name, section);
            assert!(held.is_empty(), "{name} owner keys {held:?}");
        }
    }
}

/// The `.pack.sig` files in the zone's pack folder.
fn signature_paths(p: &store::Paths) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(&p.pack_dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|f| f.to_string_lossy().ends_with(".pack.sig"))
        .collect();
    out.sort();
    out
}

/// The file name of the signature file beside a record's pack archive.
fn signature_name(pk: &store::PackRecord) -> String {
    format!("{}-{}.pack.sig", pk.id, pk.version)
}

/// A case's `pack_signature_files` before the op: each file's text beside
/// the archives, and no other, and each installed feature whose pack is that
/// archive vouching for it when the case names it.
fn set_signature_files(p: &store::Paths, files: &Value) {
    for f in signature_paths(p) {
        std::fs::remove_file(f).expect("remove a signature file");
    }
    let files = files.as_object().expect("pack_signature_files");
    std::fs::create_dir_all(&p.pack_dir).expect("mkdir");
    for (name, f) in files {
        let text = f["text"].as_str().expect("text");
        std::fs::write(p.pack_dir.join(name), text).expect("signature file");
    }
    let mut records = store::read_records(p).expect("records");
    if records.is_empty() {
        return;
    }
    for r in records.values_mut() {
        let id = r.id.clone();
        if let Some(pk) = r.pack.as_mut() {
            pk.vouches = files
                .get(&signature_name(pk))
                .is_some_and(|f| strings(&f["vouchers"]).contains(&id));
        }
    }
    store::write_durably(
        &p.records(),
        &store::records_bytes(&records).expect("records bytes"),
    )
    .expect("write records");
}

/// The pack signature files after the op, as a case's `after` gives them:
/// each file's text and the installed features that vouch for it, sorted.
fn signature_files(p: &store::Paths) -> Value {
    let records = store::read_records(p).expect("records");
    let mut out = Map::new();
    for f in signature_paths(p) {
        let name = f.file_name().expect("name").to_string_lossy().into_owned();
        let text = std::fs::read_to_string(&f).expect("signature file");
        let mut vouchers: Vec<&str> = records
            .values()
            .filter(|r| {
                r.pack
                    .as_ref()
                    .is_some_and(|pk| pk.vouches && signature_name(pk) == name)
            })
            .map(|r| r.id.as_str())
            .collect();
        vouchers.sort();
        out.insert(name, json!({ "text": text, "vouchers": vouchers }));
    }
    out.into()
}

/// `{arena: {pack id: {key: value}}}` of the `feature.` keys in each
/// arena's pack settings store, for the packs of the case's bundles.
fn stores(zone: &mut oss_server::zone::Zone, i: &Value) -> Value {
    let files = i["installed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["bundle_file"].as_str())
        .chain(
            i["fetch"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(_, v)| v["archive_file"].as_str()),
        );
    let mut packs: BTreeSet<String> = files
        .filter_map(|f| {
            let checked = bundle::check_feature(&fixture(f)).ok()?;
            checked.feature.pack.map(|p| p.id)
        })
        .collect();
    // the zone packs' (zone-link 0.23.0)
    packs.extend(
        i["zone_pack_files"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(e, _)| e.split_once(' ').map(|(id, _)| id.to_owned())),
    );
    let mut out = Map::new();
    for a in i["zone"]["arenas"].as_array().into_iter().flatten() {
        let name = a["name"].as_str().expect("name");
        let base = oss_server::arena::basename(name);
        let mut per_pack = Map::new();
        for pack in &packs {
            let store = oss_server::modules::packsettings::current_base(zone, &base, pack);
            let keys: Map<String, Value> = store
                .entries
                .iter()
                .filter(|(k, _)| k.starts_with("feature.") || k.starts_with("look."))
                .map(|(k, v)| (k.clone(), String::from_utf8_lossy(v).into_owned().into()))
                .collect();
            if !keys.is_empty() {
                per_pack.insert(pack.clone(), keys.into());
            }
        }
        if !per_pack.is_empty() {
            out.insert(name.to_owned(), per_pack.into());
        }
    }
    out.into()
}

fn check(c: &Value, got: &Value) {
    let got = &bare_graphics(&before_my_rights(got));
    let id = c["id"].as_str().unwrap_or("?");
    let want = &wanted(c);
    if got != want {
        panic!(
            "zone-link case {id}\n got: {}\nwant: {}",
            serde_json::to_string_pretty(got).unwrap_or_default(),
            serde_json::to_string_pretty(want).unwrap_or_default()
        );
    }
}

/// zone-link 0.9.0, Pack choices in the store.
#[test]
fn pack_choice_vectors() {
    run_all(load("pack-choices"), 22);
}

#[test]
fn feature_vectors() {
    run_all(load("features"), 83);
}

/// The owner feature ops (zone-link 0.5.0).
#[test]
fn arena_feature_vectors() {
    run_all(load("owner-features"), 85);
}

/// The arena owners' feature ops (zone-link 0.3.0, `OwnerMay = listed`):
/// the `arenas` cases with installed features or a fetch, but for the
/// owner writes.
#[test]
fn owner_feature_vectors() {
    let cases: Vec<Value> = load("arenas")
        .into_iter()
        .filter(|c| c["input"].get("installed").is_some() || c["input"].get("fetch").is_some())
        // the owner writes' fetches run in zonelink_vectors
        .filter(|c| {
            !oss_server::modules::zonelink::writes::OPS
                .contains(&c["input"]["request"]["op"].as_str().unwrap_or_default())
        })
        .collect();
    run_all(cases, 12);
}

/// zone-link 0.28.0, Staff levels: zone-wide staff at their level remove
/// an owner's feature (the other `staff-levels` cases run in
/// zonelink_staff_levels and zonelink_vectors).
#[test]
fn staff_level_feature_vectors() {
    let cases: Vec<Value> = load("staff-levels")
        .into_iter()
        .filter(|c| c["op"] == "answer" && c["input"].get("server").is_some())
        .collect();
    run_all(cases, 1);
}

/// zone-link 0.25.0, Zone arenas: an owner feature op on public arena `0`,
/// which has no record (the other zone-arena cases run in
/// zonelink_vectors).
#[test]
fn zone_arena_feature_vectors() {
    let cases: Vec<Value> = load("zone-arenas")
        .into_iter()
        .filter(|c| c["input"].get("installed").is_some())
        .collect();
    run_all(cases, 2);
}

/// zone-link 0.8.0, Owner pack ids: a feature whose pack has the `owner.`
/// prefix (the `set_arena_pack` cases run in zonelink_vectors).
#[test]
fn owner_pack_feature_vectors() {
    let cases: Vec<Value> = load("owner-packs")
        .into_iter()
        .filter(|c| {
            !oss_server::modules::zonelink::writes::OPS
                .contains(&c["input"]["request"]["op"].as_str().unwrap_or_default())
        })
        .collect();
    run_all(cases, 1);
}

/// zone-link 0.10.0: a co-moderator changes an owner feature's settings
/// (the other co-moderator cases run in zonelink_vectors).
#[test]
fn comod_feature_vectors() {
    let cases: Vec<Value> = load("comods")
        .into_iter()
        .filter(|c| c["input"].get("installed").is_some())
        .collect();
    run_all(cases, 1);
}

/// zone-link 0.17.0, One pack per id: a feature whose pack the zone's own
/// `[Packs]` has at another version is refused (`pack_conflict`); the same
/// version, or other ids, install.
#[test]
fn one_pack_vectors() {
    run_all(load("one-pack"), 4);
}

/// zone-link 0.18.0: a feature's pack's look, as `look.<key>` settings, in
/// the store, dropped on update, and set by owners within `[owner]` and
/// `OwnerLookText`.
#[test]
fn look_vectors() {
    run_all(load("look"), 8);
}

/// zone-link 0.30.0, Feature settings dry run: `set_arena_feature_settings`
/// with `dry_run` lists its changes and every refused key, changing,
/// counting and logging nothing, and is refused `busy`, `blocked`,
/// `wrong_state` and `not_installed` as the write is.
#[test]
fn dry_run_vectors() {
    let cases: Vec<Value> = load("dry-run").iter().map(without_unbuilt).collect();
    run_all(cases, 9);
}

/// A case whose `after.content` is compared without the member of a part
/// of the page this server does not build yet: `npc_pack` (owner NPC
/// packs, `set_arena_npc_pack`). Its `arena_content` doesn't give it, so
/// the dry-run cases, written at 0.30.0, are compared as one without it.
fn without_unbuilt(c: &Value) -> Value {
    let mut c = c.clone();
    if let Some(content) = c
        .pointer_mut("/expect/ok/after/content")
        .and_then(Value::as_object_mut)
    {
        content.remove("npc_pack");
    }
    c
}

/// zone-link 0.29.0 to 0.47.1, Feature graphics: `set_arena_feature_graphics`,
/// the graphics files the zone builds and lists, and what the other owner
/// and staff feature ops refuse for them. The two owner file writes in the
/// file (a reserved name) run in `zonelink_vectors`.
#[test]
fn graphics_vectors() {
    let cases: Vec<Value> = load("graphics")
        .iter()
        .filter(|c| {
            !oss_server::modules::zonelink::writes::OPS
                .contains(&c["input"]["request"]["op"].as_str().unwrap_or_default())
        })
        .map(without_unbuilt)
        .map(|c| graphics_as_specified(&c))
        .collect();
    run_all(cases, 50);
}

/// Three slips in graphics.json at spec version 0.47.1 (subspace-extensions
/// #472), put right as the spec has it, each in the cases it is in and no
/// other; a listed case that no longer needs its correction fails the test,
/// so a vector fixed upstream is noticed and its correction taken out:
/// - [`NEEDS_FEATURES_SCOPE`] allow the scopes `read` and `arenas` and expect
///   the op to run, but feature ops are in scope `features`, which a zone
///   without it refuses `scope_denied`: they are run with `features` too;
/// - `list_features` lists the features sorted by id, and
///   [`NEEDS_SORTED_FEATURES`] list them in the order installed: their
///   `after.features` is sorted by id;
/// - `update_feature`'s result has `migrated`, which [`NEEDS_MIGRATED`]
///   leaves out: its only target, `duel`, has no settings, so nothing in it
///   is renamed, dropped or in conflict.
fn graphics_as_specified(c: &Value) -> Value {
    let mut c = c.clone();
    let id = c["id"].as_str().unwrap_or_default().to_owned();
    let needed = |what: &str, changed: bool| {
        assert!(
            changed,
            "graphics.json case {id} no longer needs its correction ({what}): take it out"
        );
    };
    if NEEDS_FEATURES_SCOPE.contains(&id.as_str()) {
        let s = c["input"]["scopes"].as_array_mut();
        let changed = s.is_some_and(|s| {
            let missing = !s.contains(&json!("features"));
            if missing {
                s.push(json!("features"));
            }
            missing
        });
        needed("the features scope", changed);
    }
    if NEEDS_SORTED_FEATURES.contains(&id.as_str()) {
        let f = c
            .pointer_mut("/expect/ok/after/features")
            .and_then(Value::as_array_mut);
        let changed = f.is_some_and(|f| {
            let before = f.clone();
            f.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
            *f != before
        });
        needed("after.features sorted by id", changed);
    }
    if NEEDS_MIGRATED.contains(&id.as_str()) {
        let res = c
            .pointer_mut("/expect/ok/frames")
            .and_then(Value::as_array_mut)
            .and_then(|f| f.iter_mut().find(|f| f["type"] == "res"))
            .and_then(|f| f.get_mut("ok"))
            .and_then(Value::as_object_mut);
        let changed = res.is_some_and(|res| {
            let missing = !res.contains_key("migrated");
            if missing {
                res.insert(
                    "migrated".into(),
                    json!({"duel": {"renamed": [], "dropped": [], "conflicts": []}}),
                );
            }
            missing
        });
        needed("update_feature's migrated", changed);
    }
    c
}

/// The graphics.json cases whose feature op leaves out the `features` scope.
const NEEDS_FEATURES_SCOPE: &[&str] = &[
    "gfx-update",
    "gfx-install-file-too-large",
    "gfx-update-file-too-large",
];

/// The graphics.json cases whose `after.features` is in install order.
const NEEDS_SORTED_FEATURES: &[&str] = &[
    "gfx-entry-name-taken",
    "gfx-entry-name-first-listed",
    "gfx-entry-name-take-back",
    "gfx-entry-name-take-back-first",
    "gfx-entry-name-keep",
];

/// The graphics.json case whose `update_feature` result has no `migrated`.
const NEEDS_MIGRATED: &[&str] = &["gfx-update"];

/// zone-link 0.23.0, Zone packs.
#[test]
fn zone_packs_vectors() {
    run_all(load("zone-packs"), 31);
}

/// zone-link 0.41.0, Zone packs for owners: `arena_zone_packs` and
/// `set_arena_zone_pack`, and since 0.44.0 none in a numbered arena.
#[test]
fn zone_packs_owner_vectors() {
    let mut cases = load("zone-packs-owner");
    for c in &mut cases {
        grouped_stores(&mut c["expect"]["ok"]["after"]["stores"]);
    }
    run_all(cases, 30);
}

/// zone-link 0.27.0, locked settings: the owner-scripts cases of ops that
/// add a module to an arena, which clear its section there first
/// (oss-server#714).
#[test]
fn module_section_clear_vectors() {
    let ids = [
        "osc-install-clears-section",
        "osc-update-adds-module-clears",
    ];
    let cases: Vec<Value> = load("owner-scripts")
        .into_iter()
        .filter(|c| ids.contains(&c["id"].as_str().unwrap_or_default()))
        .map(|c| without_unbuilt(&c))
        .collect();
    // each as given, the seeded keys in the arena's configuration, and
    // again as its owner's values; both times the harness reads what the
    // arena's configuration holds after the op
    let mut all = Vec::new();
    for c in cases {
        for owner in [false, true] {
            let mut c = c.clone();
            c["input"]["check_cleared"] = json!(true);
            if owner {
                c["input"]["seed_owner"] = json!(true);
                c["id"] = json!(format!("{} (owner values)", c["id"].as_str().expect("id")));
            }
            all.push(c);
        }
    }
    run_all(all, ids.len() * 2);
}

/// zone-link 0.27.0, Applying: an `install_feature` clears the module's
/// section in each arena it adds the module to, one of its `arenas` or,
/// for scope `"zone"`, each arena the zone has, a public one's in
/// `(public)`; an arena it does not add the module to keeps its keys, and
/// an install whose start fails rolls back, putting the keys back. The
/// features cases, with keys the harness seeds in the module's section
/// (oss-server#714).
#[test]
fn install_feature_clears_module_section() {
    let set = |section: &str, key: &str, value: &str, kept: bool| json!({"section": section, "key": key, "value": value, "kept": kept});
    // a start that fails rolls back: the cleared keys are back
    let rollback: [(&str, Vec<(&str, Value)>); 1] = [(
        "install-start-failed",
        vec![
            ("duel", set("beacon_run", "RoundSecs", "9", true)),
            ("duel", set("Beacon_Run", "Stale", "1", true)),
            ("pub", set("beacon_run", "Stale", "1", true)),
        ],
    )];
    let seeds: [(&str, Vec<(&str, Value)>); 2] = [
        (
            "install-arena",
            vec![
                ("duel", set("beacon_run", "RoundSecs", "9", false)),
                ("duel", set("Beacon_Run", "Stale", "1", false)),
                ("pub", set("beacon_run", "Stale", "1", true)),
            ],
        ),
        (
            "install-zone",
            vec![
                ("duel", set("Beacon_Run", "Stale", "1", false)),
                ("pub", set("beacon_run", "RoundSecs", "9", false)),
                ("0", set("beacon_run", "Stale", "1", false)),
            ],
        ),
    ];
    let features = load("features");
    let mut cases = Vec::new();
    for (id, seeded) in seeds.iter().chain(&rollback) {
        let c = features.iter().find(|c| c["id"] == *id).expect("case");
        for owner in [false, true] {
            let mut c = c.clone();
            for (arena, st) in seeded {
                let a = c["input"]["zone"]["arenas"]
                    .as_array_mut()
                    .expect("arenas")
                    .iter_mut()
                    .find(|a| a["name"] == *arena)
                    .expect("arena");
                a["settings"]
                    .as_array_mut()
                    .expect("settings")
                    .push(st.clone());
            }
            c["input"]["check_cleared"] = json!(true);
            if owner {
                c["input"]["seed_owner"] = json!(true);
                c["id"] = json!(format!("{id} (owner values)"));
            }
            cases.push(c);
        }
    }
    // no public arena runs: (public) is cleared all the same, as its
    // configuration is what one reads when it starts
    let mut c = features
        .iter()
        .find(|c| c["id"] == "install-zone")
        .expect("case")
        .clone();
    let zero = c["input"]["zone"]["arenas"]
        .as_array_mut()
        .expect("arenas")
        .iter_mut()
        .find(|a| a["name"] == "0")
        .expect("arena 0");
    zero["live"] = json!(false);
    zero["settings"] = json!([set("beacon_run", "Stale", "1", false)]);
    // the module runs in no public arena, so none is in its status
    let frame = c["expect"]["ok"]["frames"]
        .as_array()
        .expect("frames")
        .iter()
        .position(|f| f.pointer("/ok/feature/status").is_some())
        .expect("the answer frame");
    for at in [
        "/expect/ok/after/features/0/status".to_owned(),
        format!("/expect/ok/frames/{frame}/ok/feature/status"),
    ] {
        let status = c
            .pointer_mut(&at)
            .and_then(Value::as_array_mut)
            .expect("status");
        let before = status.len();
        status.retain(|s| s["arena"] != "0");
        assert_eq!(status.len(), before - 1, "arena 0 was in the status");
    }
    c["input"]["check_cleared"] = json!(true);
    c["id"] = json!("install-zone (no public arena running)");
    cases.push(c);
    run_all(cases, 7);
}

/// The pack signature files beside the pack archives (zone-link 0.42.0 to
/// 0.42.2; the vectors as of 0.47.4).
#[test]
fn pack_signature_file_vectors() {
    let cases: Vec<Value> = load("pack-signature-files")
        .iter()
        .map(without_unbuilt)
        .collect();
    run_all(cases, 23);
}

/// zone-link 0.41.0: an arena that exists with only a declined record is a
/// zone arena, where zone-wide `zonelink_arenas` alone may neither read nor
/// set zone pack looks, and the declined record grants its owner nothing.
/// The two `zonelink_arenas` cases on the zone arena `pub`, run again with
/// a declined record for it, then again sent by that record's owner.
#[test]
fn a_declined_record_leaves_a_zone_arena_to_zonelink_features() {
    let ids = [
        "zone-packs-owner-zone-arena-read-arenas-staff",
        "zone-packs-owner-zone-arena-set-arenas-staff",
    ];
    let staff: Vec<Value> = load("zone-packs-owner")
        .into_iter()
        .filter(|c| c["id"].as_str().is_some_and(|id| ids.contains(&id)))
        .collect();
    assert_eq!(staff.len(), 2);
    // the same requests from the declined record's owner, a player with no
    // group of note
    let asker: Vec<Value> = staff
        .iter()
        .cloned()
        .map(|mut c| {
            c["id"] = format!("{}-declined-owner", c["id"].as_str().unwrap_or("?")).into();
            c["input"]["request"]["binding"] = json!("b_none");
            c
        })
        .collect();
    let mut cases: Vec<Value> = staff.into_iter().chain(asker).collect();
    let declined = json!({
        "name": "pub",
        "owner": "some player",
        "state": "declined",
        "template": "default",
        "pitch": "A busy square.",
        "reason": "Name kept for the zone."
    });
    for c in &mut cases {
        for path in ["/input/records", "/expect/ok/after/records"] {
            let list = c
                .pointer_mut(path)
                .and_then(Value::as_array_mut)
                .expect("records");
            list.push(declined.clone());
            list.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        }
        grouped_stores(&mut c["expect"]["ok"]["after"]["stores"]);
        let code = c["expect"]["ok"]["frames"][0]["error"]["code"].clone();
        assert_eq!(code, "forbidden");
    }
    run_all(cases, 4);
}

/// An expected `stores` as this server keeps them: it groups arenas by base
/// name, so an arena whose name ends in digits (`duel2`) loads its base
/// name's configuration and wears its store (zone-link 0.44.0, Numbered
/// arenas, allows this), where the file's model keeps one per arena name.
fn grouped_stores(stores: &mut Value) {
    let Some(by_arena) = stores.as_object_mut() else {
        return;
    };
    let names: Vec<String> = by_arena.keys().cloned().collect();
    for name in names {
        let base = oss_server::arena::basename(&name);
        if base == name || base == oss_server::arena::PUBLIC_BASENAME {
            continue;
        }
        match by_arena.get(&base).cloned() {
            Some(v) => {
                by_arena.insert(name, v);
            }
            None => {
                by_arena.remove(&name);
            }
        }
    }
}

fn run_all(cases: Vec<Value>, count: usize) {
    assert_eq!(cases.len(), count);
    let only = std::env::var("ZL_CASE").ok();
    let mut failed = Vec::new();
    for c in &cases {
        let id = c["id"].as_str().unwrap_or("?").to_owned();
        if only.as_ref().is_some_and(|o| *o != id) {
            continue;
        }
        let want = wanted(c);
        let got = std::panic::catch_unwind(|| run(c)).map(|g| bare_graphics(&before_my_rights(&g)));
        match got {
            Ok(g) if g == want => {}
            Ok(g) => {
                eprintln!(
                    "FAIL {id}\n got: {}\nwant: {}",
                    serde_json::to_string(&g).unwrap_or_default(),
                    serde_json::to_string(&want).unwrap_or_default()
                );
                failed.push(id);
            }
            Err(_) => failed.push(format!("{id} (panicked)")),
        }
    }
    assert!(failed.is_empty(), "{} failed: {failed:?}", failed.len());
}

/// A site's `zone_facts` (zone-link, harness operations), as site-service
/// reads a `zone_info`: what the zone's own answer must pass.
fn zone_facts(info: &Map<String, Value>) -> Result<Value, &'static str> {
    let part = |p: &str| {
        !p.is_empty()
            && p.len() <= 5
            && p.bytes().all(|b| b.is_ascii_digit())
            && !(p.len() > 1 && p.starts_with('0'))
            && p.parse::<u32>().is_ok_and(|n| n <= 65535)
    };
    let name = |s: &str, max: usize, dot: bool| {
        (1..=max).contains(&s.len())
            && s.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || b == b'_'
                    || b == b'-'
                    || (dot && b == b'.')
            })
    };
    let m = ["server_api", "capabilities", "modules"].map(|k| info.get(k));
    if m.iter().all(Option::is_none) {
        return Ok(json!({"reported": false}));
    }
    let [Some(api), Some(caps), Some(mods)] = m else {
        return Err("malformed");
    };
    let api = api
        .as_str()
        .filter(|s| {
            let p: Vec<&str> = s.split('.').collect();
            p.len() == 3 && p.iter().all(|x| part(x))
        })
        .ok_or("malformed")?;
    for (k, v) in caps.as_object().ok_or("malformed")? {
        if !(name(k, 32, false) && v.as_u64().is_some_and(|n| (1..=65535).contains(&n))) {
            return Err("malformed");
        }
    }
    for (k, v) in mods.as_object().ok_or("malformed")? {
        let ok = match v {
            Value::Null => true,
            Value::String(f) => name(f, 64, true),
            _ => false,
        };
        if !ok || !name(k, 32, false) {
            return Err("malformed");
        }
    }
    Ok(json!({"reported": true, "server_api": api, "capabilities": caps, "modules": mods}))
}

#[test]
fn zone_facts_vectors() {
    let cases = load("zone_facts");
    assert_eq!(cases.len(), 21);
    for c in &cases {
        let id = c["id"].as_str().unwrap_or("?");
        let got = zone_facts(c["input"]["info"].as_object().expect("info"));
        match (&c["expect"]["ok"], &c["expect"]["error"]) {
            (Value::Null, Value::String(e)) => assert_eq!(got.err(), Some(e.as_str()), "{id}"),
            (ok, _) => assert_eq!(got.as_ref().ok(), Some(ok), "{id}"),
        }
    }
}

#[test]
fn zone_info_with_a_features_store() {
    let cases: Vec<Value> = load("answer")
        .into_iter()
        .filter(|c| c["input"].get("server").is_some())
        .collect();
    assert_eq!(cases.len(), 2);
    for c in &cases {
        let res = run(c);
        check(c, &res);
        // a site reads it as zone_facts does: all three, valid, or none
        let info = res["ok"].as_object().expect("ok");
        let facts = zone_facts(info).expect("a site can read the zone's facts");
        let features = c["input"]["scopes"]
            .as_array()
            .is_some_and(|s| s.iter().any(|s| s == "features"));
        assert_eq!(facts["reported"], features);
    }
}

#[test]
fn zone_info_leaves_out_names_a_site_could_not_read() {
    // a module folder whose name is no module id, and a capability name
    // with a capital, would make a site discard all three facts
    let mut c = load("answer")
        .into_iter()
        .find(|c| c["id"] == "zone-info-features")
        .expect("case");
    c["input"]["modules"] = json!({"fg_wz": null, "Odd Folder": null});
    c["input"]["server"]["capabilities"] = json!({"ledger": 1, "Voice": 1});
    let res = run(&c);
    let info = res["ok"].as_object().expect("ok");
    assert!(zone_facts(info).is_ok(), "{info:?}");
    assert_eq!(info["capabilities"], json!({"ledger": 1}));
    assert!(info["modules"].get("Odd Folder").is_none());
    assert_eq!(info["modules"]["fg_wz"], Value::Null);
}
