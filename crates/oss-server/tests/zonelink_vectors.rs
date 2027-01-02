//! The zone-link spec's conformance vectors (`parse_frame`, `normalize_code`,
//! `auth_proof`, `answer`), vendored in `vectors/extensions/zone-link/`.

use oss_server::modules::zonelink::arenas::{self, ArenaWorld, Book, Policy, Record};
use oss_server::modules::zonelink::botops::{
    self, Applied, BotArena, BotEntry, BotLimits, BotWorld, SensesPolicy, Skills,
};
use oss_server::modules::zonelink::controls::{self, Controls};
use oss_server::modules::zonelink::ops::{self, ArenaSummary, FileData, MapFile, ZoneView};
use oss_server::modules::zonelink::proto::{self, ErrorObj, Frame, Software};
use oss_server::modules::zonelink::rights::{self, Level, Rights};
use oss_server::modules::zonelink::scripts::{LogLine, Script, Scripts};
use oss_server::modules::zonelink::timers::Timer;
use oss_server::modules::zonelink::writes::{
    self, Begun, Change, Content, FileInfo, LockModules, OwnerPolicy, OwnerWorld, PackInfo,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn load(name: &str) -> Vec<Value> {
    let text = match name {
        "frames" => include_str!("vectors/extensions/zone-link/frames.json"),
        "codes" => include_str!("vectors/extensions/zone-link/codes.json"),
        "proof" => include_str!("vectors/extensions/zone-link/proof.json"),
        "arenas" => include_str!("vectors/extensions/zone-link/arenas.json"),
        "owner-packs" => include_str!("vectors/extensions/zone-link/owner-packs.json"),
        "bots" => include_str!("vectors/extensions/zone-link/bots.json"),
        "comods" => include_str!("vectors/extensions/zone-link/comods.json"),
        "owner-settings" => include_str!("vectors/extensions/zone-link/owner-settings.json"),
        "arena-timers" => include_str!("vectors/extensions/zone-link/arena-timers.json"),
        "arena-timers-blank" => {
            include_str!("vectors/extensions/zone-link/arena-timers-blank.json")
        }
        "owner-settings-keys" => {
            include_str!("vectors/extensions/zone-link/owner-settings-keys.json")
        }
        "arena-controls" => include_str!("vectors/extensions/zone-link/arena-controls.json"),
        "arena-discard" => include_str!("vectors/extensions/zone-link/arena-discard.json"),
        "adopt" => include_str!("vectors/extensions/zone-link/adopt.json"),
        "limits" => include_str!("vectors/extensions/zone-link/limits.json"),
        "zone-arenas" => include_str!("vectors/extensions/zone-link/zone-arenas.json"),
        "zone-arenas-audit" => {
            include_str!("vectors/extensions/zone-link/zone-arenas-audit.json")
        }
        "staff-levels" => include_str!("vectors/extensions/zone-link/staff-levels.json"),
        "owner-scripts" => include_str!("vectors/extensions/zone-link/owner-scripts.json"),
        "my-rights-staff" => include_str!("vectors/extensions/zone-link/my-rights-staff.json"),
        "graphics" => include_str!("vectors/extensions/zone-link/graphics.json"),
        _ => include_str!("vectors/extensions/zone-link/answer.json"),
    };
    let v: Value = serde_json::from_str(text).expect("json");
    assert_eq!(v["spec"], "zone-link");
    v["cases"].as_array().expect("cases").clone()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

/// `zone_info`'s `ops` without `my_rights`. The vendored `zone_info` cases
/// are from zone-link versions before 0.28.0, which had no `my_rights`; the
/// 0.28.0 files list every op of the page, the owner script ops and
/// `set_arena_npc_pack` included, which this server doesn't offer yet. So
/// the runner compares a `zone_info` result with `my_rights` left out of
/// its `ops`, wherever it stands in the result. Those cases also predate
/// the owner scripts (zone-link 0.27.0), so the seven script ops are left
/// out of `ops` too, and `owner_scripts`, `script_store_max_bytes` and
/// `owner_settings_all` out of `arenas`
/// (`zone_info_reports_the_script_policy` checks those).
/// Likewise the owner timer ops and `timers_max` (zone-link 0.32.0;
/// `zone_info_reports_the_timer_policy` checks those),
/// `set_arena_feature_graphics` (0.29.0; the link test that counts the ops
/// checks it), and `arena_zone_packs` and `set_arena_zone_pack` (0.41.0;
/// the same link test, and the `zone-packs-owner` cases in
/// zonelink_features_vectors, check those).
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
                                            writes::OPS.contains(&o)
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
                                o.remove("owner_settings_all");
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

/// Whether `got` is what case `c` expects.
fn matches(c: &Value, got: &Result<Value, &str>) -> bool {
    match (&c["expect"]["ok"], &c["expect"]["error"]) {
        (Value::Null, Value::String(e)) => got.as_ref().err() == Some(&e.as_str()),
        (ok, _) => {
            got.as_ref()
                .ok()
                .map(|v| bare_graphics(&before_my_rights(v)))
                .as_ref()
                == Some(&bare_graphics(ok))
        }
    }
}

fn check(c: &Value, got: Result<Value, &str>) {
    let got = got.map(|v| bare_graphics(&before_my_rights(&v)));
    let id = c["id"].as_str().unwrap_or("?");
    match (&c["expect"]["ok"], &c["expect"]["error"]) {
        (Value::Null, Value::String(e)) => {
            assert_eq!(got.err(), Some(e.as_str()), "zone-link case {id}");
        }
        (ok, _) => assert_eq!(
            got.as_ref().ok(),
            Some(&bare_graphics(ok)),
            "zone-link case {id}"
        ),
    }
}

#[test]
fn parse_frame_vectors() {
    let cases = load("frames");
    assert_eq!(cases.len(), 45);
    for c in &cases {
        let i = &c["input"];
        let max = i["max_bytes"]
            .as_u64()
            .map_or(proto::MAX_FRAME, |n| n as usize);
        let got = proto::parse_frame(i["text"].as_str().expect("text"), max)
            .map(|f| serde_json::to_value(f).expect("value"))
            .map_err(proto::FrameError::code);
        check(c, got);
    }
}

#[test]
fn normalize_code_vectors() {
    let cases = load("codes");
    assert_eq!(cases.len(), 10);
    for c in &cases {
        let got = proto::normalize_code(c["input"]["code"].as_str().expect("code"))
            .map(|code| json!({ "code": code }))
            .ok_or("malformed");
        check(c, got);
    }
}

#[test]
fn auth_proof_vectors() {
    let cases = load("proof");
    assert_eq!(cases.len(), 3);
    for c in &cases {
        let i = &c["input"];
        let proof = proto::auth_proof(
            &unhex(i["secret"].as_str().expect("secret")),
            i["zone_id"].as_str().expect("zone_id"),
            i["nonce"].as_str().expect("nonce"),
        );
        check(c, Ok(json!({ "proof": proof })));
    }
}

/// The vectors' model zone.
struct Model<'a>(&'a Value);

impl Model<'_> {
    fn arena(&self, name: &str) -> Option<&Value> {
        self.0["zone"]["arenas"].as_array()?.iter().find(|a| {
            a["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
    }
}

fn file(v: &Value) -> FileData {
    FileData {
        name: v["name"].as_str().expect("name").to_owned(),
        data: unhex(v["data_hex"].as_str().expect("data_hex")),
    }
}

/// A `policy` member as the configuration's text.
fn policy_text(i: &Value, k: &str) -> Option<String> {
    match &i["policy"][k] {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Array(a) => Some(
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(","),
        ),
        v => Some(v.to_string()),
    }
}

/// The owner policy a case gives (zone-link 0.4.0).
fn owner_policy(i: &Value) -> OwnerPolicy {
    let get = |k: &str| policy_text(i, k);
    let (policy, _) = OwnerPolicy::from_settings(|key| match key {
        "OwnerWrites" => get("owner_writes"),
        "OwnerSettings" => get("owner_settings"),
        // zone-link 0.31.0: OwnerSettings2 to OwnerSettings16 by number
        k if k.starts_with("OwnerSettings") => i["policy"]["owner_settings_more"]
            [k.trim_start_matches("OwnerSettings")]
        .as_str()
        .map(str::to_owned),
        "WritesPerMinute" => get("writes_per_minute"),
        "MapMaxBytes" => get("map_max_bytes"),
        "FilesMax" => get("files_max"),
        "FileMaxBytes" => get("file_max_bytes"),
        "Sources" => get("sources"),
        "FeaturesMax" => get("features_max"),
        // zone-link 0.27.0, owner scripts
        "OwnerScripts" => get("owner_scripts"),
        "ScriptStoreMaxBytes" => get("script_store_max_bytes"),
        // zone-link 0.32.0, owner timers
        "TimersMax" => get("timers_max"),
        _ => None,
    });
    // zone-link 0.14.0: the [OwnerSettingText] section's keys and values
    let mut policy = policy;
    if let Some(text) = i["policy"]["owner_setting_text"].as_object() {
        policy.read_text(
            text.iter()
                .map(|(k, v)| (k.as_str(), v.as_str().expect("text"))),
        );
    }
    policy
}

/// The policy a case gives, each member defaulting as the spec says.
fn policy(i: &Value) -> Policy {
    let get = |k: &str| policy_text(i, k);
    let (policy, _) = Policy::from_settings(|key| match key {
        "Mode" => get("mode"),
        "PerPlayer" => get("per_player"),
        "PerDay" => get("per_day"),
        "Templates" => get("templates"),
        "ArchiveAfterDays" => get("archive_after_days"),
        "Reserved" => get("reserved"),
        "CoModsMax" => get("comods_max"),
        "WritesPerMinute" => get("writes_per_minute"),
        // zone-link 0.16.0
        "OwnerControls" => get("owner_controls"),
        "InvitesMax" => get("invites_max"),
        "MessagesMax" => get("messages_max"),
        "MessageMinSecs" => get("message_min_secs"),
        "RestartsPerHour" => get("restarts_per_hour"),
        _ => None,
    });
    policy
}

fn book(i: &Value) -> Book {
    let records: Vec<Record> =
        serde_json::from_value(i.get("records").cloned().unwrap_or(json!([]))).expect("records");
    // zone-link 0.16.0: each arena's controls
    let controls = i["zone"]["arenas"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a.get("controls").is_some())
        .map(|a| {
            let name = a["name"].as_str().expect("name").to_ascii_lowercase();
            let c: Controls = serde_json::from_value(a["controls"].clone()).expect("controls");
            (name, c)
        })
        .collect();
    Book {
        records: records.into_iter().map(|r| (r.name.clone(), r)).collect(),
        log: serde_json::from_value(i.get("log").cloned().unwrap_or(json!([]))).expect("log"),
        controls,
        // zone-link 0.21.0: the players' own limits
        limits: i["limits"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|l| {
                let n = l["per_player"].as_u64().expect("per_player");
                (
                    l["player"].as_str().expect("player").to_owned(),
                    u32::try_from(n).expect("limit"),
                )
            })
            .collect(),
    }
}

impl ArenaWorld for Model<'_> {
    fn binding(&mut self, id: &str) -> Option<String> {
        ZoneView::binding(self, id)
    }
    fn has_global_cap(&mut self, player: &str, cap: &str) -> bool {
        self.has_cap(player, None, cap)
    }
    fn has_arena_cap(&mut self, player: &str, arena: &str, cap: &str) -> bool {
        self.has_cap(player, Some(arena), cap)
    }
    fn arenas(&mut self) -> Vec<String> {
        self.0["zone"]["arenas"]
            .as_array()
            .expect("arenas")
            .iter()
            .map(|a| a["name"].as_str().expect("name").to_ascii_lowercase())
            .collect()
    }
    fn occupied(&mut self, arena: &str) -> bool {
        self.arena(arena)
            .is_some_and(|a| a["players"].as_u64().unwrap_or(0) > 0)
    }
    fn knows(&mut self, name: &str) -> bool {
        let i = self.0;
        let listed = |v: &Value| v.as_str().is_some_and(|n| n.eq_ignore_ascii_case(name));
        i["known"].as_array().is_some_and(|k| k.iter().any(listed))
            || i["bindings"]
                .as_object()
                .is_some_and(|b| b.values().any(listed))
            || i["records"]
                .as_array()
                .is_some_and(|r| r.iter().any(|r| listed(&r["owner"])))
    }
    fn now(&mut self) -> u64 {
        self.0["now"].as_u64().expect("now")
    }
    // the read-only model counts nothing; the ops that count run on an
    // OwnerModel or a BotModel
    fn begun(&mut self, arena: &str) -> Vec<u64> {
        serde_json::from_value(self.0["begun"][arena].clone()).unwrap_or_default()
    }
    fn begin(&mut self, _arena: &str, _at: u64) {}
}

impl ZoneView for Model<'_> {
    fn serves_bots(&mut self) -> bool {
        self.0.get("bots").is_some()
    }
    fn arena_policy(&mut self) -> Option<Value> {
        let i = self.0;
        let (listed, _) = arenas::owner_may(i["owner_may"].as_str());
        let list: Vec<&str> = i["owner_list"]
            .as_array()
            .map(|l| l.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let (ids, _) = arenas::owner_list(Some(&list.join(",")));
        let mut v = policy(i).report(listed, &ids);
        owner_policy(i).report(&mut v);
        Some(v)
    }
    fn helps_active(&mut self, player: &str, arena: &str) -> bool {
        book(self.0)
            .records
            .get(arena)
            .is_some_and(|r| r.comod_active(player))
    }
    fn listed_for(&mut self, player: &str, arena: &str) -> bool {
        controls::listed_for(&book(self.0), arena, player)
    }
    fn owns_active(&mut self, player: &str, arena: &str) -> bool {
        self.0["records"].as_array().is_some_and(|r| {
            r.iter().any(|r| {
                r["name"] == arena
                    && r["state"] == "active"
                    && r["owner"]
                        .as_str()
                        .is_some_and(|o| o.eq_ignore_ascii_case(player))
            })
        })
    }
    fn zone_name(&mut self) -> String {
        self.0["zone"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }
    fn players(&mut self) -> usize {
        self.0["zone"]["players"].as_u64().unwrap_or(0) as usize
    }
    fn binding(&mut self, id: &str) -> Option<String> {
        self.0["bindings"][id].as_str().map(str::to_owned)
    }
    fn arenas(&mut self) -> Vec<ArenaSummary> {
        self.0["zone"]["arenas"]
            .as_array()
            .expect("arenas")
            .iter()
            .map(|a| ArenaSummary {
                name: a["name"].as_str().expect("name").to_ascii_lowercase(),
                live: a["live"].as_bool().unwrap_or(false),
                players: a["players"].as_u64().unwrap_or(0) as usize,
                map: (!a["map"].is_null()).then(|| file(&a["map"])),
            })
            .collect()
    }
    fn arena_exists(&mut self, arena: &str) -> bool {
        self.arena(arena).is_some()
    }
    fn has_record(&mut self, arena: &str) -> bool {
        // zone-link 0.25.0: a record that is not declined
        self.0["records"].as_array().is_some_and(|r| {
            r.iter()
                .any(|r| r["name"] == arena && r["state"] != "declined")
        })
    }
    fn has_cap(&mut self, player: &str, arena: Option<&str>, cap: &str) -> bool {
        // zone-link 0.28.0: in an arena a capability holds when the global
        // group or the arena's has it, the zone-wide-only ones from the
        // global group alone
        let g = &self.0["groups"][player.to_ascii_lowercase()];
        let has = |v: &Value| {
            v.as_array()
                .is_some_and(|c| c.iter().any(|x| x.as_str() == Some(cap)))
        };
        has(&g["global"])
            || arena.is_some_and(|a| !rights::ZONE_ONLY.contains(&cap) && has(&g["arenas"][a]))
    }
    fn rights(&mut self, player: &str) -> Value {
        let b = book(self.0);
        rights::rights(&mut Defs(self.0), &b, player)
    }
    fn settings(&mut self, arena: &str) -> Vec<(String, String, String)> {
        self.arena(arena).expect("arena")["settings"]
            .as_array()
            .expect("settings")
            .iter()
            .map(|s| {
                let f = |k: &str| s[k].as_str().expect("str").to_owned();
                (f("section"), f("key"), f("value"))
            })
            .collect()
    }
    fn map(&mut self, arena: &str, max: u64) -> MapFile {
        let m = &self.arena(arena).expect("arena")["map"];
        if m.is_null() {
            return MapFile::None;
        }
        let f = file(m);
        if f.data.len() as u64 > max {
            MapFile::TooLarge
        } else {
            MapFile::File(f)
        }
    }
    fn level_files(&mut self, arena: &str) -> Vec<(String, Option<Vec<u8>>)> {
        let a = self.arena(arena).expect("arena");
        let owner = a["owner_files"].as_array().cloned().unwrap_or_default();
        a["level_files"]
            .as_array()
            .expect("level_files")
            .iter()
            .chain(owner.iter())
            .map(|f| {
                let name = f["name"].as_str().expect("name").to_owned();
                if f["missing"].as_bool() == Some(true) {
                    (name, None)
                } else {
                    (name, Some(unhex(f["data_hex"].as_str().expect("data_hex"))))
                }
            })
            .collect()
    }
}

fn info(v: &Value) -> FileInfo {
    let f = file(v);
    FileInfo::of(&f.name, &f.data)
}

/// The vectors' model zone with what owner writes change.
struct OwnerModel<'a> {
    m: Model<'a>,
    policy: OwnerPolicy,
    content: BTreeMap<String, Content>,
    begun: BTreeMap<String, Vec<u64>>,
    /// zone-link 0.27.0: each arena's owner scripts.
    scripts: BTreeMap<String, Scripts>,
    /// zone-link 0.32.0: each arena's owner timers.
    timers: BTreeMap<String, Vec<Timer>>,
}

/// An arena's `scripts`, `script_data` and `script_log` (zone-link 0.27.0).
fn arena_scripts(a: &Value) -> Scripts {
    let list = |k: &str| a[k].as_array().cloned().unwrap_or_default();
    Scripts {
        scripts: list("scripts")
            .iter()
            .map(|x| Script {
                script: x["script"].as_str().expect("script").to_owned(),
                source: x["source"].as_str().expect("source").to_owned(),
                enabled: x["enabled"].as_bool().expect("enabled"),
                failed: x["failed"].as_bool().unwrap_or(false),
            })
            .collect(),
        data: serde_json::from_value(a.get("script_data").cloned().unwrap_or(json!({})))
            .expect("script_data"),
        log: serde_json::from_value::<Vec<LogLine>>(
            a.get("script_log").cloned().unwrap_or(json!([])),
        )
        .expect("script_log"),
    }
}

/// The modules an arena of a case runs, for `OwnerSettings = all`'s locked
/// settings (zone-link 0.27.0): the names its `[Lua] Modules` and
/// `NpcModules` list. A case's zone loads no other module, so the list is
/// complete.
fn lua_modules(settings: &[(String, String, String)]) -> LockModules {
    let modules = settings
        .iter()
        .filter(|(s, k, _)| {
            s.eq_ignore_ascii_case("lua")
                && (k.eq_ignore_ascii_case("modules") || k.eq_ignore_ascii_case("npcmodules"))
        })
        .flat_map(|(_, _, v)| v.split([',', ' ', '\t']))
        .filter(|m| !m.is_empty())
        // `name` or `name:pack`, the module being `name` either way
        .map(|m| m.split(':').next().unwrap_or(m).to_owned())
        .collect();
    LockModules {
        modules,
        complete: true,
    }
}

impl<'a> OwnerModel<'a> {
    fn new(i: &'a Value) -> Self {
        let mut content = BTreeMap::new();
        let mut scripts = BTreeMap::new();
        let mut timers = BTreeMap::new();
        for a in i["zone"]["arenas"].as_array().expect("arenas") {
            let name = a["name"].as_str().expect("name").to_ascii_lowercase();
            scripts.insert(name.clone(), arena_scripts(a));
            let list: Vec<Timer> =
                serde_json::from_value(a.get("timers").cloned().unwrap_or(json!([])))
                    .expect("timers");
            timers.insert(name.clone(), list);
            let list = |k: &str| a[k].as_array().cloned().unwrap_or_default();
            let settings = Model(i).settings(a["name"].as_str().expect("name"));
            let lock_modules = Some(lua_modules(&settings));
            content.insert(
                name,
                Content {
                    settings,
                    lock_modules,
                    map: (!a["map"].is_null()).then(|| info(&a["map"])),
                    pending_map: a.get("pending_map").filter(|m| !m.is_null()).map(info),
                    level_files: list("level_files")
                        .iter()
                        .map(|f| f["name"].as_str().expect("name").to_owned())
                        .collect(),
                    owner_files: list("owner_files").iter().map(info).collect(),
                    // the vectors have no level-file line: a short one, so
                    // only FilesMax limits them
                    level_files_line: Default::default(),
                    packs: list("packs")
                        .iter()
                        .map(|p| p.as_str().expect("pack").to_owned())
                        .collect(),
                    owner_pack: a
                        .get("owner_pack")
                        .filter(|p| !p.is_null())
                        .map(|p| PackInfo {
                            id: p["id"].as_str().expect("id").to_owned(),
                            version: p["version"].as_str().expect("version").to_owned(),
                            sha256: p["sha256"].as_str().expect("sha256").to_owned(),
                        }),
                },
            );
        }
        let begun = i
            .get("begun")
            .and_then(Value::as_object)
            .map(|b| {
                b.iter()
                    .map(|(k, v)| {
                        let times = v
                            .as_array()
                            .expect("times")
                            .iter()
                            .map(|t| t.as_u64().expect("time"))
                            .collect();
                        (k.clone(), times)
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            m: Model(i),
            policy: owner_policy(i),
            content,
            begun,
            scripts,
            timers,
        }
    }

    /// What the case's `fetch` gives for `url`.
    fn fetch(&self, url: &str) -> Result<Vec<u8>, ErrorObj> {
        let gone = || ErrorObj::new("fetch_failed", "");
        let f = self.m.0["fetch"].get(url).ok_or_else(gone)?;
        if let Some(h) = f["data_hex"].as_str() {
            Ok(unhex(h))
        } else if let Some(a) = f["archive_file"].as_str() {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/vectors/extensions/fixtures")
                .join(a);
            Ok(std::fs::read(path).expect("fixture"))
        } else {
            Err(gone())
        }
    }
}

impl ArenaWorld for OwnerModel<'_> {
    fn binding(&mut self, id: &str) -> Option<String> {
        ArenaWorld::binding(&mut self.m, id)
    }
    fn has_global_cap(&mut self, player: &str, cap: &str) -> bool {
        self.m.has_global_cap(player, cap)
    }
    fn has_arena_cap(&mut self, player: &str, arena: &str, cap: &str) -> bool {
        self.m.has_arena_cap(player, arena, cap)
    }
    fn arenas(&mut self) -> Vec<String> {
        ArenaWorld::arenas(&mut self.m)
    }
    fn occupied(&mut self, arena: &str) -> bool {
        self.m.occupied(arena)
    }
    fn knows(&mut self, name: &str) -> bool {
        self.m.knows(name)
    }
    fn now(&mut self) -> u64 {
        self.m.now()
    }
    fn begun(&mut self, arena: &str) -> Vec<u64> {
        self.begun.get(arena).cloned().unwrap_or_default()
    }
    fn begin(&mut self, arena: &str, at: u64) {
        self.begun.entry(arena.to_owned()).or_default().push(at);
    }
    fn arena_live(&mut self, arena: &str) -> bool {
        self.m.arena(arena).is_some_and(|a| a["live"] == true)
    }
    fn restarts(&mut self, arena: &str) -> Vec<u64> {
        serde_json::from_value(self.m.0["restarts"][arena].clone()).unwrap_or_default()
    }
    fn disable_scripts(&mut self, arena: &str) -> Result<(), String> {
        for x in &mut self.scripts.entry(arena.to_owned()).or_default().scripts {
            x.enabled = false;
        }
        Ok(())
    }
}

impl OwnerWorld for OwnerModel<'_> {
    fn content(&mut self, arena: &str) -> Option<Content> {
        self.content.get(arena).cloned()
    }
    fn scripts(&mut self, arena: &str) -> Result<Scripts, String> {
        Ok(self.scripts.get(arena).cloned().unwrap_or_default())
    }
    fn runs_scripts(&mut self) -> bool {
        true
    }
    fn timers(&mut self, arena: &str) -> Result<Vec<Timer>, String> {
        Ok(self.timers.get(arena).cloned().unwrap_or_default())
    }
    fn served_pack(&mut self, archive: &str) -> Option<String> {
        self.m.0["served_packs"][archive]
            .as_str()
            .map(str::to_owned)
    }
    fn apply(&mut self, arena: &str, change: &Change) -> Result<(), String> {
        let c = self.content.entry(arena.to_owned()).or_default();
        match change {
            Change::Settings(list) => {
                for (section, key, value) in list {
                    let at = c.settings.iter().position(|(s, k, _)| {
                        s.eq_ignore_ascii_case(section) && k.eq_ignore_ascii_case(key)
                    });
                    match (at, value) {
                        (Some(n), Some(v)) => {
                            c.settings[n] = (section.clone(), key.clone(), v.clone());
                        }
                        (None, Some(v)) => {
                            c.settings.push((section.clone(), key.clone(), v.clone()));
                        }
                        (Some(n), None) => {
                            c.settings.remove(n);
                        }
                        (None, None) => {}
                    }
                }
            }
            Change::Map { info, pending, .. } => {
                let f = info.clone();
                if *pending {
                    c.pending_map = Some(f);
                } else {
                    c.map = Some(f);
                    c.pending_map = None;
                }
            }
            Change::AddFile { info, .. } => {
                let f = info.clone();
                match c.owner_files.iter_mut().find(|o| o.name == info.name) {
                    Some(o) => *o = f,
                    None => c.owner_files.push(f),
                }
            }
            Change::RemoveFile { name } => c.owner_files.retain(|o| o.name != *name),
            Change::Pack(p) => c.owner_pack = p.as_ref().map(|(p, _)| p.clone()),
            Change::Scripts(s) => {
                self.scripts.insert(arena.to_owned(), s.clone());
            }
            Change::Timers(t) => {
                self.timers.insert(arena.to_owned(), t.clone());
            }
        }
        Ok(())
    }
}

/// An owner write or `arena_content`, as the harness runs it:
/// `{"frames", "after": {"records", "events", "content"}}`; a script op
/// (zone-link 0.27.0) has `scripts` in `after` in place of `content`, and a
/// timer op (0.32.0) `timers`, what `get_arena_timers` would answer.
fn owner_answer(i: &Value) -> Value {
    let (id, op, binding, args) = req(i);
    let scopes: Vec<String> = serde_json::from_value(i["scopes"].clone()).expect("scopes");
    let in_flight = i["in_flight"].as_u64().unwrap_or(0) as usize;
    let changes = i["arena_changes"].as_bool() == Some(true);
    let mut b = book(i);
    let mut w = OwnerModel::new(i);
    let policy = w.policy.clone();
    let begun = writes::begin(
        &b, &mut w, &policy, &scopes, in_flight, &id, &op, &binding, &args,
    );
    let (mut res, events) = match begun {
        Begun::Done(f) => (f, Vec::new()),
        Begun::Go(plan) => {
            let fetched = match &plan.fetch {
                None => Ok(None),
                Some((need, check)) => writes::fetch_and_check(need, *check, |u| w.fetch(u), 1, 1),
            };
            let a = writes::finish(&mut b, &mut w, &policy, &plan, fetched);
            (a.res, a.events)
        }
    };
    // a bad_request of the op's own checks (zone-link 0.27.0: a script's
    // source, a wipe's confirm), not of the args' shape, is no early one
    let early = matches!(
        &res,
        Frame::Res { error: Some(e), .. } if ["unknown_op", "scope_denied", "unknown_binding", "bad_request", "not_found"].contains(&e.code.as_str())
            && !(e.code == "bad_request" && writes::args_ok(&op, &args))
    );
    blank(&mut res);
    let mut frames = vec![serde_json::to_value(&res).expect("value")];
    frames.extend(
        events
            .iter()
            .filter(|e| changes || !e.is_change())
            .map(|e| serde_json::to_value(b.frame(e)).expect("value")),
    );
    let script_op = op.contains("script");
    let timer_op = op.contains("timers");
    let content = match args.get("name").and_then(Value::as_str) {
        Some(n) if !early => {
            let n = n.to_ascii_lowercase();
            if timer_op {
                let list = OwnerWorld::timers(&mut w, &n).expect("timers");
                writes::timers_json(&n, &list)
            } else if script_op {
                writes::scripts_json(&b, &mut w, &policy, &n).expect("scripts")
            } else {
                let c = w.content(&n);
                writes::content_json(&policy, &n, c.as_ref(), Vec::new())
            }
        }
        _ => Value::Null,
    };
    let records: Vec<&Record> = b.records.values().collect();
    let key = if timer_op {
        "timers"
    } else if script_op {
        "scripts"
    } else {
        "content"
    };
    json!({
        "frames": frames,
        "after": { "records": records, "events": events, key: content },
    })
}

/// zone-link 0.27.0, owner scripts: `transfer_arena` on an arena with
/// scripts, with `scripts` in `after` as a script op has.
fn transfer_answer(i: &Value) -> Value {
    let (id, op, binding, args) = req(i);
    let scopes: Vec<String> = serde_json::from_value(i["scopes"].clone()).expect("scopes");
    let mut b = book(i);
    let mut w = OwnerModel::new(i);
    let owner_policy = w.policy.clone();
    let answer = arenas::answer(
        &mut b,
        &mut w,
        &policy(i),
        &scopes,
        0,
        &id,
        &op,
        &binding,
        &args,
    );
    let mut res = answer.res;
    blank(&mut res);
    let mut frames = vec![serde_json::to_value(res).expect("value")];
    frames.extend(
        answer
            .events
            .iter()
            .map(|e| serde_json::to_value(b.frame(e)).expect("value")),
    );
    let n = args["name"].as_str().expect("name").to_ascii_lowercase();
    let scripts = writes::scripts_json(&b, &mut w, &owner_policy, &n).expect("scripts");
    let records: Vec<&Record> = b.records.values().collect();
    json!({
        "frames": frames,
        "after": { "records": records, "events": answer.events, "scripts": scripts },
    })
}

/// zone-link 0.27.0: `zone_info` reports the script policy, with
/// `owner_settings_all`, and offers the seven script ops.
#[test]
fn zone_info_reports_the_script_policy() {
    let cases = load("owner-scripts");
    let c = cases
        .iter()
        .find(|c| c["id"] == "osc-zone-info")
        .expect("osc-zone-info");
    let i = &c["input"];
    let (id, op, binding, args) = req(i);
    let scopes: Vec<String> = serde_json::from_value(i["scopes"].clone()).expect("scopes");
    let software: Software =
        serde_json::from_value(i["zone"]["software"].clone()).expect("software");
    let res = ops::answer(
        &mut Model(i),
        &software,
        &scopes,
        0,
        &id,
        &op,
        &binding,
        &args,
    );
    let got = serde_json::to_value(res).expect("value");
    let want = &c["expect"]["ok"]["ok"];
    for k in [
        "owner_scripts",
        "script_store_max_bytes",
        "owner_writes",
        "owner_settings_all",
    ] {
        assert_eq!(got["ok"]["arenas"][k], want["arenas"][k], "{k}");
    }
    for o in [
        "list_arena_scripts",
        "get_arena_script",
        "set_arena_script",
        "remove_arena_script",
        "set_arena_script_enabled",
        "arena_script_log",
        "wipe_arena_script_data",
    ] {
        assert!(
            got["ok"]["ops"]
                .as_array()
                .expect("ops")
                .contains(&json!(o)),
            "{o}"
        );
        assert!(
            want["ops"].as_array().expect("ops").contains(&json!(o)),
            "{o}"
        );
    }
}

/// zone-link 0.32.0: `zone_info` reports `timers_max` and `timers` on
/// `owner_writes`, and offers the two timer ops right after
/// `remove_arena_feature`.
#[test]
fn zone_info_reports_the_timer_policy() {
    let cases = load("arena-timers");
    let c = cases
        .iter()
        .find(|c| c["id"] == "timers-zone-info")
        .expect("timers-zone-info");
    let i = &c["input"];
    let (id, op, binding, args) = req(i);
    let scopes: Vec<String> = serde_json::from_value(i["scopes"].clone()).expect("scopes");
    let software: Software =
        serde_json::from_value(i["zone"]["software"].clone()).expect("software");
    let res = ops::answer(
        &mut Model(i),
        &software,
        &scopes,
        0,
        &id,
        &op,
        &binding,
        &args,
    );
    let got = serde_json::to_value(res).expect("value");
    let want = &c["expect"]["ok"]["ok"];
    for k in ["owner_writes", "timers_max"] {
        assert_eq!(got["ok"]["arenas"][k], want["arenas"][k], "{k}");
    }
    let after = |ops: &Value| {
        let ops = ops.as_array().expect("ops");
        let at = ops
            .iter()
            .position(|o| o == "remove_arena_feature")
            .expect("remove_arena_feature");
        ops[at + 1..at + 3].to_vec()
    };
    let timer_ops = vec![json!("get_arena_timers"), json!("set_arena_timers")];
    assert_eq!(after(&got["ok"]["ops"]), timer_ops);
    assert_eq!(after(&want["ops"]), timer_ops);
}

/// zone-link 0.41.0: `zone_info` offers `arena_zone_packs` and
/// `set_arena_zone_pack` between `set_arena_feature_graphics` and
/// `remove_arena_feature`, its ops are the newer file's whole (less what
/// this server doesn't offer yet), and `owner_writes` lists `look`, last,
/// when the operator does.
#[test]
fn zone_info_offers_the_zone_pack_ops_and_look() {
    let cases = load("arena-timers");
    let c = cases
        .iter()
        .find(|c| c["id"] == "timers-zone-info")
        .expect("timers-zone-info");
    let answer = |i: &Value| {
        let (id, op, binding, args) = req(i);
        let scopes: Vec<String> = serde_json::from_value(i["scopes"].clone()).expect("scopes");
        let software: Software =
            serde_json::from_value(i["zone"]["software"].clone()).expect("software");
        let res = ops::answer(
            &mut Model(i),
            &software,
            &scopes,
            0,
            &id,
            &op,
            &binding,
            &args,
        );
        serde_json::to_value(res).expect("value")
    };
    let got = answer(&c["input"]);
    let mut want = c["expect"]["ok"]["ok"].clone();
    not_yet_offered(&mut want);
    assert_eq!(got["ok"]["ops"], want["ops"]);
    let ops = got["ok"]["ops"].as_array().expect("ops");
    let at = ops
        .iter()
        .position(|o| o == "set_arena_feature_graphics")
        .expect("set_arena_feature_graphics");
    assert_eq!(
        ops[at + 1..at + 4].to_vec(),
        vec![
            json!("arena_zone_packs"),
            json!("set_arena_zone_pack"),
            json!("remove_arena_feature")
        ]
    );

    let mut i = c["input"].clone();
    i["policy"]["owner_writes"] = json!("look, settings, timers");
    let got = answer(&i);
    assert_eq!(
        got["ok"]["arenas"]["owner_writes"],
        json!(["settings", "timers", "look"])
    );
}

/// A declined record grants no owner capabilities on an arena that exists:
/// such an arena is a zone arena. The zone arena cases staff pass, sent
/// instead by the player whose request for that arena was declined, are
/// each `forbidden`.
#[test]
fn a_declined_record_grants_no_owner_capabilities_on_a_zone_arena() {
    let cases = load("zone-arenas");
    let ids = [
        "za-staff-settings-configured",
        "za-staff-map-configured",
        "za-staff-content",
        "za-staff-privacy",
    ];
    for id in ids {
        let c = cases.iter().find(|c| c["id"] == id).expect(id);
        let mut i = c["input"].clone();
        let arena = i["request"]["args"]["name"]
            .as_str()
            .expect("name")
            .to_owned();
        i["request"]["binding"] = json!("b_new");
        let asker = i["bindings"]["b_new"]
            .as_str()
            .expect("b_new")
            .to_lowercase();
        let records = i["records"].as_array_mut().expect("records");
        records.retain(|r| r["name"] != arena.as_str());
        records.push(json!({
            "name": arena,
            "owner": asker,
            "state": "declined",
            "template": "default",
            "pitch": "Mine, please.",
            "reason": "Kept for the zone."
        }));
        let got = if controls::OPS.contains(&i["request"]["op"].as_str().unwrap_or_default()) {
            control_answer(&i)
        } else {
            owner_answer(&i)
        };
        let text = got.to_string();
        let res = got["frames"]
            .as_array()
            .and_then(|f| f.iter().find(|f| f["type"] == "res"))
            .unwrap_or(&got);
        assert_eq!(res["error"]["code"], "forbidden", "{id}: {text}");
    }
}

/// zone-link 0.27.0: a script is `running` only while its arena is running
/// and its record `active`, else `stopped`; the vectors' skyhall is always
/// both, so this varies them on `osc-list`'s, `osc-get-comod`'s and
/// `osc-set-new`'s input.
#[test]
fn script_states_follow_the_record_and_the_running_arena() {
    let cases = load("owner-scripts");
    let input = |id: &str| {
        cases
            .iter()
            .find(|c| c["id"] == id)
            .map(|c| c["input"].clone())
            .expect("case")
    };
    let set = |i: &mut Value, live: bool, state: &str| {
        for a in i["zone"]["arenas"].as_array_mut().expect("arenas") {
            if a["name"] == "skyhall" {
                a["live"] = live.into();
            }
        }
        for r in i["records"].as_array_mut().expect("records") {
            if r["name"] == "skyhall" {
                r["state"] = state.into();
            }
        }
    };
    for (live, state, want) in [
        (true, "active", "running"),
        (false, "active", "stopped"),
        (true, "suspended", "stopped"),
    ] {
        let mut i = input("osc-list");
        set(&mut i, live, state);
        let got = owner_answer(&i);
        assert_eq!(
            got["frames"][0]["ok"]["scripts"][0]["state"], want,
            "list, live {live}, {state}: {got}"
        );
        assert_eq!(got["after"]["scripts"]["scripts"][0]["state"], want);
        let mut i = input("osc-get-comod");
        // as the owner: a co-mod reads only an active record's scripts
        i["request"]["binding"] = "b_nova".into();
        set(&mut i, live, state);
        let got = owner_answer(&i);
        assert_eq!(got["frames"][0]["ok"]["script"]["state"], want, "get");
    }
    // a write's own answer, on an active arena that is not running
    let mut i = input("osc-set-new");
    set(&mut i, false, "active");
    let got = owner_answer(&i);
    assert_eq!(
        got["frames"][0]["ok"]["script"]["state"], "stopped",
        "{got}"
    );
}

/// zone-link 0.27.0, owner scripts: the script ops' `answer` cases,
/// `transfer_arena`'s, those of `OwnerSettings = all` (its
/// `set_arena_settings` and `arena_content` ones), and `get_settings`'
/// (keys named for a password, a secret or a token left out). Not here:
/// the `owner_script` cases, which run scripts, the two feature cases,
/// whose op clears a module's section first, which need a features store
/// (`module_section_clear_vectors` in zonelink_features_vectors runs
/// them), and `oall-setting-text`, which expects
/// `forbidden` for a key outside the owner settings alphabet where the
/// spec's text says `bad_request` (subspace-extensions#520;
/// `locked_settings_stay_refused` in owner_settings_all checks a locked
/// section with a key inside it).
#[test]
fn owner_script_vectors() {
    let cases = load("owner-scripts");
    assert_eq!(cases.len(), 109);
    let mut ran = 0;
    let mut failed = Vec::new();
    for c in cases.iter().filter(|c| c["op"] == "answer") {
        let i = &c["input"];
        let op = i["request"]["op"].as_str().unwrap_or_default();
        let got = if op.contains("script") {
            owner_answer(i)
        } else if op == "transfer_arena" {
            transfer_answer(i)
        } else if op == "get_settings" {
            zone_answer(i)
        } else if (op == "set_arena_settings" || op == "arena_content")
            && c["id"] != "oall-setting-text"
        {
            owner_answer(i)
        } else {
            continue;
        };
        ran += 1;
        let mut c = c.clone();
        not_yet_offered(&mut c["expect"]);
        if !matches(&c, &Ok(got.clone())) {
            failed.push(format!(
                "{}\n  got: {got}\n  want: {}",
                c["id"], c["expect"]
            ));
        }
    }
    assert!(
        failed.is_empty(),
        "{} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
    assert_eq!(ran, 62 + 1 + 28 + 1);
}

#[test]
fn answer_vectors() {
    let cases = load("answer");
    // 29, and since 0.43.0 six for `zonelink_arenas` reads
    assert_eq!(cases.len(), 29 + 6);
    // the cases that model a features store run in zonelink_features_vectors
    for c in cases.iter().filter(|c| c["input"].get("server").is_none()) {
        check(c, Ok(zone_answer(&c["input"])));
    }
}

/// The `res` frame of an `answer` case the zone's own ops answer
/// (`ops::answer`, with the case's zone as its view).
fn zone_answer(i: &Value) -> Value {
    let software: Software =
        serde_json::from_value(i["zone"]["software"].clone()).expect("software");
    let scopes: Vec<String> = serde_json::from_value(i["scopes"].clone()).expect("scopes");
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
    let mut res = ops::answer(
        &mut Model(i),
        &software,
        &scopes,
        in_flight,
        &id,
        &op,
        &binding,
        &args,
    );
    // the harness blanks free-text messages (spec: harness operations)
    if let Frame::Res { error: Some(e), .. } = &mut res {
        e.message.clear();
    }
    serde_json::to_value(res).expect("value")
}

fn req(i: &Value) -> (String, String, String, serde_json::Map<String, Value>) {
    let Frame::Req {
        id,
        op,
        binding,
        args,
    } = proto::parse_frame(&i["request"].to_string(), proto::MAX_FRAME).expect("req")
    else {
        panic!("not a req");
    };
    (id, op, binding, args)
}

fn blank(f: &mut Frame) {
    if let Frame::Res { error: Some(e), .. } = f {
        e.message.clear();
        // zone-link 0.27.0: a compile_failed error's messages differ from
        // engine to engine, and the harness writes them as ""
        if let Some(Value::Array(list)) = e.extra.get_mut("errors") {
            for x in list {
                if let Some(m) = x.get_mut("message") {
                    *m = "".into();
                }
            }
        }
    }
}

/// The arena ownership vectors (zone-link 0.3.0 and 0.3.1): frames,
/// catching up, and every `answer` case but the owners' feature ops, which
/// run against a features store in `zonelink_features_vectors`; since
/// zone-link 0.20.1 `adopt_arena`'s too.
#[test]
fn arena_vectors() {
    let mut cases = load("arenas");
    assert_eq!(cases.len(), 281);
    // zone-link 0.8.0, Owner pack ids: the set_arena_pack cases (the
    // feature one runs in zonelink_features_vectors)
    let owner_packs = load("owner-packs");
    assert_eq!(owner_packs.len(), 4);
    cases.extend(owner_packs);
    // zone-link 0.20.1, adopt_arena
    let adopt = load("adopt");
    assert_eq!(adopt.len(), 17);
    cases.extend(adopt);
    // zone-link 0.21.0, arena limits
    let limits = load("limits");
    assert_eq!(limits.len(), 52);
    cases.extend(limits);
    // zone-link 0.25.0, zone arenas: the owner writes and arena_content
    // here, the control ops through the controls harness, and the owner
    // feature ops (with `installed`) in zonelink_features_vectors
    let zone_arenas = load("zone-arenas");
    assert_eq!(zone_arenas.len(), 15);
    cases.extend(zone_arenas);
    // zone-link 0.29.0, Feature graphics: the two owner-write cases (names
    // beginning zlgfx- in add_arena_file and remove_arena_file); the rest
    // run against a features store
    let graphics: Vec<Value> = load("graphics")
        .into_iter()
        .filter(|c| c["input"].get("known").is_some())
        .map(|mut c| {
            not_yet_offered(&mut c["expect"]);
            c
        })
        .collect();
    assert_eq!(graphics.len(), 2);
    cases.extend(graphics);
    let mut ran = 0;
    let mut failed: Vec<String> = Vec::new();
    let mut check = |c: &Value, got: Result<Value, &str>| {
        if !matches(c, &got) {
            failed.push(format!(
                "{}\n  got: {}\n  want: {}",
                c["id"],
                match &got {
                    Ok(v) => v.to_string(),
                    Err(e) => format!("error {e}"),
                },
                c["expect"]
            ));
        }
    };
    for c in &cases {
        let i = &c["input"];
        match c["op"].as_str().expect("op") {
            "parse_frame" => {
                let max = i["max_bytes"]
                    .as_u64()
                    .map_or(proto::MAX_FRAME, |n| n as usize);
                let got = proto::parse_frame(i["text"].as_str().expect("text"), max)
                    .map(|f| serde_json::to_value(f).expect("value"))
                    .map_err(proto::FrameError::code);
                check(c, got);
            }
            "catch_up" => {
                let got = arenas::catch_up(&book(i), i["ready"].as_str().expect("ready"))
                    .map(|frames| json!({ "frames": frames }))
                    .map_err(proto::FrameError::code);
                check(c, got);
            }
            _ if i.get("installed").is_some()
                || (i.get("fetch").is_some()
                    && !writes::OPS.contains(&i["request"]["op"].as_str().unwrap_or_default())) =>
            {
                continue;
            }
            _ if writes::OPS.contains(&i["request"]["op"].as_str().unwrap_or_default()) => {
                check(c, Ok(owner_answer(i)));
            }
            // the control ops (zone-link 0.16.0), as arena_control_vectors
            // runs them: zone-arenas.json has two
            _ if controls::OPS.contains(&i["request"]["op"].as_str().unwrap_or_default()) => {
                check(c, Ok(control_answer(i)));
            }
            _ => {
                let (id, op, binding, args) = req(i);
                let scopes: Vec<String> =
                    serde_json::from_value(i["scopes"].clone()).expect("scopes");
                let in_flight = i["in_flight"].as_u64().unwrap_or(0) as usize;
                if !arenas::OPS.contains(&op.as_str()) && ops::all_ops().contains(&op.as_str()) {
                    // a read op, zone_info with the policy
                    let software: Software =
                        serde_json::from_value(i["zone"]["software"].clone()).expect("software");
                    let mut res = ops::answer(
                        &mut Model(i),
                        &software,
                        &scopes,
                        in_flight,
                        &id,
                        &op,
                        &binding,
                        &args,
                    );
                    blank(&mut res);
                    check(c, Ok(serde_json::to_value(res).expect("value")));
                } else {
                    let mut b = book(i);
                    let answer = arenas::answer(
                        &mut b,
                        &mut Model(i),
                        &policy(i),
                        &scopes,
                        in_flight,
                        &id,
                        &op,
                        &binding,
                        &args,
                    );
                    let mut res = answer.res;
                    blank(&mut res);
                    if !arenas::OPS.contains(&op.as_str()) {
                        // not implemented (the owner writes): the res alone
                        check(c, Ok(serde_json::to_value(res).expect("value")));
                    } else {
                        let mut frames = vec![serde_json::to_value(res).expect("value")];
                        frames.extend(
                            answer
                                .events
                                .iter()
                                .map(|e| serde_json::to_value(b.frame(e)).expect("value")),
                        );
                        let records: Vec<&Record> = b.records.values().collect();
                        let mut got = json!({
                            "frames": frames,
                            "after": { "records": records, "events": answer.events },
                        });
                        // zone-link 0.21.0: set_arena_limit's limits afterwards
                        if op == "set_arena_limit" {
                            got["after"]["limits"] = b.limits_list();
                        }
                        check(c, Ok(got));
                    }
                }
            }
        }
        ran += 1;
    }
    assert!(
        failed.is_empty(),
        "{} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
    assert_eq!(
        ran,
        281 + 4 + 17 + 52 + 15 + 2 - 12 - 1 - 2,
        "the owners' feature ops run elsewhere"
    );
}

/// zone-link 0.41.0, the zone arenas' audit log: every case but its
/// `after.zone_audit`, which the owner model has no part in (the live zone
/// writes it; `zone_arenas.rs` checks it for these four requests), and
/// `after.content`'s `npc_pack`, a part of the page this server's
/// `arena_content` does not build yet (`set_arena_npc_pack`), as
/// `zonelink_features_vectors` compares the dry-run cases.
#[test]
fn zone_arena_audit_vectors() {
    let cases = load("zone-arenas-audit");
    assert_eq!(cases.len(), 4);
    let mut failed: Vec<String> = Vec::new();
    for c in &cases {
        assert_eq!(c["op"], "answer");
        let i = &c["input"];
        assert!(
            writes::OPS.contains(&i["request"]["op"].as_str().unwrap_or_default()),
            "{} is an owner write",
            c["id"]
        );
        let mut want = c["expect"]["ok"].clone();
        let after = want
            .get_mut("after")
            .and_then(Value::as_object_mut)
            .expect("after");
        assert!(
            after.remove("zone_audit").is_some(),
            "{} has zone_audit",
            c["id"]
        );
        if let Some(content) = after.get_mut("content").and_then(Value::as_object_mut) {
            assert_eq!(content.remove("npc_pack"), Some(Value::Null), "{}", c["id"]);
        }
        let got = owner_answer(i);
        if got != want {
            failed.push(format!("{}\n  got: {got}\n  want: {want}", c["id"]));
        }
    }
    assert!(
        failed.is_empty(),
        "{} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

// ---- the bot ops (zone-link 0.6.0) ---------------------------------------------

/// A case's zone as the bot ops see it; after a `set_bots`, the arena it
/// changed as the change left it.
struct BotModel<'a> {
    m: Model<'a>,
    begun: BTreeMap<String, Vec<u64>>,
    after: Option<Applied>,
}

impl<'a> BotModel<'a> {
    fn new(i: &'a Value) -> Self {
        let begun =
            serde_json::from_value(i.get("begun").cloned().unwrap_or(json!({}))).expect("begun");
        BotModel {
            m: Model(i),
            begun,
            after: None,
        }
    }

    fn live(&self) -> Vec<&'a Value> {
        let i = self.m.0;
        i["zone"]["arenas"]
            .as_array()
            .expect("arenas")
            .iter()
            .filter(|a| a["live"].as_bool() == Some(true))
            .collect()
    }
}

impl ArenaWorld for BotModel<'_> {
    fn binding(&mut self, id: &str) -> Option<String> {
        ArenaWorld::binding(&mut self.m, id)
    }
    fn has_global_cap(&mut self, player: &str, cap: &str) -> bool {
        self.m.has_global_cap(player, cap)
    }
    fn has_arena_cap(&mut self, player: &str, arena: &str, cap: &str) -> bool {
        self.m.has_arena_cap(player, arena, cap)
    }
    fn arenas(&mut self) -> Vec<String> {
        ArenaWorld::arenas(&mut self.m)
    }
    fn occupied(&mut self, arena: &str) -> bool {
        self.m.occupied(arena)
    }
    fn knows(&mut self, name: &str) -> bool {
        self.m.knows(name)
    }
    fn now(&mut self) -> u64 {
        self.m.now()
    }
    fn begun(&mut self, arena: &str) -> Vec<u64> {
        self.begun.get(arena).cloned().unwrap_or_default()
    }
    fn begin(&mut self, arena: &str, at: u64) {
        self.begun.entry(arena.to_owned()).or_default().push(at);
    }
}

impl BotWorld for BotModel<'_> {
    fn serves_bots(&mut self) -> bool {
        self.m.0.get("bots").is_some()
    }
    fn bot_limits(&mut self, arena: &str) -> BotLimits {
        let b = &self.m.0["bots"];
        // since 0.11.0 and 0.12.0 the zone's skill and senses, which an
        // arena's own replace
        let own = |k: &str| {
            self.m
                .arena(arena)
                .and_then(|a| a.get(k))
                .or_else(|| b.get(k))
                .cloned()
        };
        let skills: Skills = own("skill")
            .map(|v| serde_json::from_value(v).expect("skill"))
            .unwrap_or_default();
        let senses = own("senses").map_or_else(SensesPolicy::default, |v| {
            let p: SensesPolicy = serde_json::from_value(v).expect("senses");
            SensesPolicy::new(p.default, p.machine)
        });
        BotLimits {
            arena: b["arena_limit"].as_u64().expect("arena_limit") as u8,
            zone: b["zone_limit"].as_u64().expect("zone_limit") as u16,
            player: b["player_limit"].as_u64().map(|n| n as u16),
            skills,
            senses,
        }
    }
    fn bot_arena(&mut self, arena: &str) -> Option<BotArena> {
        let a = self.m.arena(arena)?;
        if a["live"].as_bool() != Some(true) {
            return None;
        }
        let get = |k: &str, d: Value| a.get(k).cloned().unwrap_or(d);
        let mut out = BotArena {
            bots: serde_json::from_value(get("bots", json!([]))).expect("bots"),
            matches: serde_json::from_value(get("matches", json!([]))).expect("matches"),
            pilots: get("pilots", json!({}))
                .as_object()
                .expect("pilots")
                .iter()
                .map(|(t, n)| (t.parse().expect("team"), n.as_u64().expect("n") as u32))
                .collect(),
            regions: serde_json::from_value(get("regions", json!([]))).expect("regions"),
            spectator_team: self.m.0["bots"]["spectator_team"]
                .as_u64()
                .expect("spectator_team") as u16,
        };
        if let Some(after) = self.after.as_ref().filter(|x| x.arena == arena) {
            out.bots.clone_from(&after.bots);
            out.matches.clone_from(&after.matches);
        }
        Some(out)
    }
    fn zone_bots(&mut self) -> Vec<(String, String, String)> {
        let mut out = Vec::new();
        for a in self.live() {
            let name = a["name"].as_str().expect("name").to_ascii_lowercase();
            let bots: Vec<BotEntry> = match self.after.as_ref().filter(|x| x.arena == name) {
                Some(after) => after.bots.clone(),
                None => serde_json::from_value(a.get("bots").cloned().unwrap_or(json!([])))
                    .expect("bots"),
            };
            out.extend(bots.into_iter().map(|b| (name.clone(), b.name, b.by)));
        }
        out
    }
    fn name_known(&mut self, name: &str) -> bool {
        self.m.knows(name)
    }
    fn apply(&mut self, applied: &Applied) -> Result<(), ErrorObj> {
        self.after = Some(applied.clone());
        Ok(())
    }
}

/// A bot op as the harness runs it: `{"frames", "after": {"records",
/// "events", "bots"}}`.
fn bots_answer(i: &Value) -> Value {
    let (id, op, binding, args) = req(i);
    let scopes: Vec<String> = serde_json::from_value(i["scopes"].clone()).expect("scopes");
    let in_flight = i["in_flight"].as_u64().unwrap_or(0) as usize;
    let changes = i["arena_changes"].as_bool() == Some(true);
    let mut b = book(i);
    let policy = owner_policy(i);
    let mut w = BotModel::new(i);
    let a = botops::answer(
        &b, &mut w, &policy, &scopes, in_flight, &id, &op, &binding, &args,
    );
    let mut res = a.res;
    let early = matches!(
        &res,
        Frame::Res { error: Some(e), .. } if ["unknown_op", "scope_denied", "unknown_binding", "bad_request", "not_found"].contains(&e.code.as_str())
    );
    blank(&mut res);
    if i.get("bots").is_none() {
        // a zone that does not serve the Bots pack: the res alone
        return serde_json::to_value(&res).expect("value");
    }
    let now = w.now();
    let events: Vec<arenas::Event> = a
        .change
        .and_then(|(arena, player, what)| botops::changed_event(&mut b, &arena, &player, what, now))
        .into_iter()
        .collect();
    let mut frames = vec![serde_json::to_value(&res).expect("value")];
    frames.extend(
        events
            .iter()
            .filter(|e| changes || !e.is_change())
            .map(|e| serde_json::to_value(b.frame(e)).expect("value")),
    );
    let bots = if early {
        Value::Null
    } else {
        let name = args["name"].as_str().expect("name").to_ascii_lowercase();
        let player = ArenaWorld::binding(&mut w, &binding)
            .expect("binding")
            .to_ascii_lowercase();
        botops::list_now(&mut w, &name, &player)
    };
    let records: Vec<&Record> = b.records.values().collect();
    json!({
        "frames": frames,
        "after": { "records": records, "events": events, "bots": bots },
    })
}

#[test]
fn bots_vectors() {
    let cases = load("bots");
    assert_eq!(cases.len(), 139);
    let mut ran = 0;
    let mut failed = Vec::new();
    for c in &cases {
        let i = &c["input"];
        let got = match c["op"].as_str().expect("op") {
            "parse_frame" => {
                proto::parse_frame(i["text"].as_str().expect("text"), proto::MAX_FRAME)
                    .map(|f| serde_json::to_value(f).expect("value"))
                    .map_err(proto::FrameError::code)
            }
            _ if i["request"]["op"] == "zone_info" => {
                let (id, op, binding, args) = req(i);
                let scopes: Vec<String> =
                    serde_json::from_value(i["scopes"].clone()).expect("scopes");
                let software: Software =
                    serde_json::from_value(i["zone"]["software"].clone()).expect("software");
                let mut res = ops::answer(
                    &mut Model(i),
                    &software,
                    &scopes,
                    0,
                    &id,
                    &op,
                    &binding,
                    &args,
                );
                blank(&mut res);
                Ok(serde_json::to_value(res).expect("value"))
            }
            _ => Ok(bots_answer(i)),
        };
        if !matches(c, &got) {
            failed.push(format!(
                "{}\n  got: {}\n  want: {}",
                c["id"],
                match &got {
                    Ok(v) => v.to_string(),
                    Err(e) => format!("error {e}"),
                },
                c["expect"]
            ));
        }
        ran += 1;
    }
    assert!(
        failed.is_empty(),
        "{} of {ran} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
    assert_eq!(ran, 139);
}

// ---- co-moderators (zone-link 0.10.0) ------------------------------------------

/// An arena op as the harness runs it on a zone that counts the per-minute
/// limit: `{"frames", "after": {"records", "events"}}`, `changed` frames only
/// when the site reads them.
fn arena_answer(i: &Value) -> Value {
    arena_run(i).0
}

/// [`arena_answer`], with the book afterwards.
fn arena_run(i: &Value) -> (Value, Book) {
    let (id, op, binding, args) = req(i);
    let scopes: Vec<String> = serde_json::from_value(i["scopes"].clone()).expect("scopes");
    let in_flight = i["in_flight"].as_u64().unwrap_or(0) as usize;
    let changes = i["arena_changes"].as_bool() == Some(true);
    let mut b = book(i);
    let mut w = OwnerModel::new(i);
    let answer = arenas::answer(
        &mut b,
        &mut w,
        &policy(i),
        &scopes,
        in_flight,
        &id,
        &op,
        &binding,
        &args,
    );
    let mut res = answer.res;
    blank(&mut res);
    let mut frames = vec![serde_json::to_value(res).expect("value")];
    frames.extend(
        answer
            .events
            .iter()
            .filter(|e| changes || !e.is_change())
            .map(|e| serde_json::to_value(b.frame(e)).expect("value")),
    );
    let records: Vec<&Record> = b.records.values().collect();
    let v = json!({
        "frames": frames,
        "after": { "records": records, "events": answer.events },
    });
    (v, b)
}

/// The co-moderator vectors: the two ops, the ops a co-mod may and may not
/// use, `transfer_arena` and `list_my_arenas` with co-mods, and `comods` in
/// `arena_event`'s record. The feature settings case runs in
/// `zonelink_features_vectors`.
/// Owner settings for editors (zone-link 0.14.0): bool and choice, the
/// operator's label, help and group, and `set_arena_settings`' dry run.
#[test]
fn owner_settings_vectors() {
    owner_settings_cases(load("owner-settings"), 25);
}

#[test]
fn owner_settings_keys_vectors() {
    // zone-link 0.31.0: OwnerSettings over several keys
    let mut cases = load("owner-settings-keys");
    for c in &mut cases {
        not_yet_offered(&mut c["expect"]);
        // this file is newer than 0.28.0: its zone_info lists my_rights and
        // the script policy, which the runner leaves out of what it got
        c["expect"] = before_my_rights(&c["expect"]);
    }
    owner_settings_cases(cases, 10);
}

/// Takes out of an expected answer from a zone-link file newer than this
/// server what it doesn't offer yet, so the rest is compared whole:
/// `arena_content`'s `npc_pack` and the `set_arena_npc_pack` op (NPC
/// packs over the link), and `zone_info`'s `owner_look_text` (owner
/// looks).
fn not_yet_offered(v: &mut Value) {
    match v {
        Value::Object(o) => {
            if o.contains_key("pending_map") {
                o.remove("npc_pack");
            }
            if o.contains_key("features_max") {
                o.remove("owner_look_text");
            }
            if o.contains_key("protocol")
                && let Some(ops) = o.get_mut("ops").and_then(Value::as_array_mut)
            {
                ops.retain(|op| op.as_str() != Some("set_arena_npc_pack"));
            }
            o.values_mut().for_each(not_yet_offered);
        }
        Value::Array(a) => a.iter_mut().for_each(not_yet_offered),
        _ => {}
    }
}

/// Owner timers (zone-link 0.32.0): both ops, who may use them,
/// `TimersMax`, every rule of a timer, and `zone_info`'s `timers_max` and
/// ops; and (0.36.0) the white-space rule for a label and an action's text.
#[test]
fn arena_timer_vectors() {
    let mut cases = load("arena-timers");
    for c in &mut cases {
        // this file is newer than 0.28.0: its zone_info lists my_rights and
        // the script policy, which the runner leaves out of what it got
        not_yet_offered(&mut c["expect"]);
        c["expect"] = before_my_rights(&c["expect"]);
    }
    owner_settings_cases(cases, 56);
    owner_settings_cases(load("arena-timers-blank"), 5);
}

/// Runs owner settings `cases`, `count` of them.
fn owner_settings_cases(cases: Vec<Value>, count: usize) {
    assert_eq!(cases.len(), count);
    let mut failed = Vec::new();
    for c in &cases {
        let i = &c["input"];
        let op = i["request"]["op"].as_str().unwrap_or_default();
        let got = if op == "zone_info" {
            // zone_info with the owner policy, as arena_vectors answers it
            let (id, op, binding, args) = req(i);
            let scopes: Vec<String> = serde_json::from_value(i["scopes"].clone()).expect("scopes");
            let software: Software =
                serde_json::from_value(i["zone"]["software"].clone()).expect("software");
            let mut res = ops::answer(
                &mut Model(i),
                &software,
                &scopes,
                0,
                &id,
                &op,
                &binding,
                &args,
            );
            blank(&mut res);
            serde_json::to_value(res).expect("value")
        } else {
            owner_answer(i)
        };
        if !matches(c, &Ok(got.clone())) {
            failed.push(format!(
                "{}\n  got: {got}\n  want: {}",
                c["id"], c["expect"]
            ));
        }
    }
    assert!(
        failed.is_empty(),
        "{} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

#[test]
fn comod_vectors() {
    let cases = load("comods");
    assert_eq!(cases.len(), 52);
    let mut ran = 0;
    let mut failed = Vec::new();
    for c in &cases {
        let i = &c["input"];
        let op = i["request"]["op"].as_str().unwrap_or_default();
        let got = match c["op"].as_str().expect("op") {
            "parse_frame" => {
                proto::parse_frame(i["text"].as_str().expect("text"), proto::MAX_FRAME)
                    .map(|f| serde_json::to_value(f).expect("value"))
                    .map_err(proto::FrameError::code)
            }
            _ if i.get("installed").is_some() => continue,
            _ if writes::OPS.contains(&op) => Ok(owner_answer(i)),
            _ if botops::OPS.contains(&op) => Ok(bots_answer(i)),
            _ => Ok(arena_answer(i)),
        };
        if !matches(c, &got) {
            failed.push(format!(
                "{}\n  got: {}\n  want: {}",
                c["id"],
                match &got {
                    Ok(v) => v.to_string(),
                    Err(e) => format!("error {e}"),
                },
                c["expect"]
            ));
        }
        ran += 1;
    }
    assert!(
        failed.is_empty(),
        "{} of {ran} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
    assert_eq!(ran, 52 - 1, "the feature settings case runs elsewhere");
}

/// A control op as the harness runs it (zone-link 0.16.0):
/// `{"frames", "after": {"records", "events", "controls"}}`, `controls`
/// what `arena_controls` would answer afterwards, or `null` after an error
/// of steps 1 to 5 of authorizing.
fn control_answer(i: &Value) -> Value {
    let (mut v, b) = arena_run(i);
    let early = [
        "unknown_op",
        "scope_denied",
        "unknown_binding",
        "bad_request",
        "not_found",
    ];
    let code = v["frames"][0]["error"]["code"].as_str().unwrap_or_default();
    v["after"]["controls"] = if early.contains(&code) {
        Value::Null
    } else {
        let name = i["request"]["args"]["name"]
            .as_str()
            .expect("name")
            .to_ascii_lowercase();
        b.controls(&name).shown(&name)
    };
    v
}

/// The arena control vectors (zone-link 0.16.0): the five ops, who may use
/// them, `OwnerControls` and the limits, and `list_arenas` leaving out
/// hidden and invite-only arenas.
#[test]
fn arena_control_vectors() {
    let cases = load("arena-controls");
    assert_eq!(cases.len(), 67);
    let mut failed = Vec::new();
    for c in &cases {
        let i = &c["input"];
        let op = i["request"]["op"].as_str().unwrap_or_default();
        let got = if controls::OPS.contains(&op) {
            control_answer(i)
        } else {
            let (id, op, binding, args) = req(i);
            let scopes: Vec<String> = serde_json::from_value(i["scopes"].clone()).expect("scopes");
            let software: Software =
                serde_json::from_value(i["zone"]["software"].clone()).expect("software");
            let mut res = ops::answer(
                &mut Model(i),
                &software,
                &scopes,
                0,
                &id,
                &op,
                &binding,
                &args,
            );
            blank(&mut res);
            serde_json::to_value(res).expect("value")
        };
        if !matches(c, &Ok(got.clone())) {
            failed.push(format!(
                "{}\n  got: {got}\n  want: {}",
                c["id"], c["expect"]
            ));
        }
    }
    assert!(
        failed.is_empty(),
        "{} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

/// The discard vectors (zone-link 0.40.0): an arena's owner archives their
/// own arena where `OwnerControls` has `discard`, `archive_arena`'s
/// `move_players`, the rate of an owner's discard and revive, and
/// `zone_info`'s `owner_controls` listing `discard`. The live zone's
/// `close` sends the players out, as for a suspended arena; this model
/// only decides.
#[test]
fn arena_discard_vectors() {
    let mut cases = load("arena-discard");
    assert_eq!(cases.len(), 27);
    for c in &mut cases {
        // this file is newer than 0.28.0: its zone_info case lists
        // my_rights and the script policy, which the runner leaves out, and
        // members this server doesn't offer yet
        not_yet_offered(&mut c["expect"]);
        c["expect"] = before_my_rights(&c["expect"]);
    }
    let mut failed = Vec::new();
    for c in &cases {
        assert_eq!(c["op"], "answer");
        let i = &c["input"];
        let op = i["request"]["op"].as_str().unwrap_or_default();
        let got = if arenas::OPS.contains(&op) {
            arena_run(i).0
        } else {
            let (id, op, binding, args) = req(i);
            let scopes: Vec<String> = serde_json::from_value(i["scopes"].clone()).expect("scopes");
            let software: Software =
                serde_json::from_value(i["zone"]["software"].clone()).expect("software");
            let mut res = ops::answer(
                &mut Model(i),
                &software,
                &scopes,
                0,
                &id,
                &op,
                &binding,
                &args,
            );
            blank(&mut res);
            serde_json::to_value(res).expect("value")
        };
        if !matches(c, &Ok(got.clone())) {
            failed.push(format!(
                "{}\n  got: {got}\n  want: {}",
                c["id"], c["expect"]
            ));
        }
    }
    assert!(
        failed.is_empty(),
        "{} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

/// A `my_rights` case's groups (zone-link 0.28.0): `group_defs` and the
/// binding's player's `staff`, as the `rights` harness op takes them. As the
/// live zone (0.28.1), the staff list's entry is the one for the arena's base
/// name, and one under a name that is not its own base name never counts.
struct Defs<'a>(&'a Value);

impl Rights for Defs<'_> {
    fn zone_group(&mut self, _player: &str) -> String {
        self.0["staff"]["global"]
            .as_str()
            .unwrap_or("default")
            .to_owned()
    }
    fn staff_group(&mut self, _player: &str, arena: &str) -> Option<String> {
        let base = oss_server::arena::basename(arena);
        self.0["staff"]["arenas"][base.as_str()]
            .as_str()
            .map(str::to_owned)
    }
    fn staff_arenas(&mut self, _player: &str) -> Vec<String> {
        self.0["staff"]["arenas"]
            .as_object()
            .map(|a| {
                a.keys()
                    .filter(|k| oss_server::arena::basename(k) == **k)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }
    fn group_has(&mut self, group: &str, cap: &str) -> bool {
        self.0["group_defs"][group]["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|x| x.as_str() == Some(cap)))
    }
    fn level(&mut self, group: &str) -> Level {
        match group {
            rights::OWNER_GROUP => Level::Smod,
            rights::COMOD_GROUP => Level::Mod,
            _ => self.0["group_defs"][group]["level"]
                .as_str()
                .and_then(Level::parse)
                .unwrap_or(Level::Default),
        }
    }
}

/// A `my_rights` `answer` case's answer.
fn my_rights_answer(i: &Value) -> Value {
    let (id, op, binding, args) = req(i);
    let scopes: Vec<String> = serde_json::from_value(i["scopes"].clone()).expect("scopes");
    let software: Software =
        serde_json::from_value(i["zone"]["software"].clone()).expect("software");
    let mut res = ops::answer(
        &mut Model(i),
        &software,
        &scopes,
        0,
        &id,
        &op,
        &binding,
        &args,
    );
    blank(&mut res);
    serde_json::to_value(res).expect("value")
}

/// A `my_rights` answer with each arena entry's `staff` left out: the spec
/// compares the answers in a file written before 0.34.0 without it.
fn before_staff(mut v: Value) -> Value {
    if let Some(arenas) = v
        .get_mut("ok")
        .and_then(|o| o.get_mut("arenas"))
        .and_then(Value::as_array_mut)
    {
        for a in arenas {
            if let Some(o) = a.as_object_mut() {
                o.remove("staff");
            }
        }
    }
    v
}

/// zone-link 0.34.0: the `answer` case of `my-rights-staff.json`, a
/// `my_rights` answer whose entries give their staff line on its own (its
/// `rights` and `may` cases run in `zonelink_staff_levels`).
#[test]
fn my_rights_staff_answer_vector() {
    let cases = load("my-rights-staff");
    assert_eq!(cases.len(), 10);
    let mut ran = 0;
    for c in cases.iter().filter(|c| c["op"] == "answer") {
        ran += 1;
        let got = my_rights_answer(&c["input"]);
        assert!(
            matches(c, &Ok(got.clone())),
            "{}: got {got}\n  want: {}",
            c["id"],
            c["expect"]
        );
    }
    assert_eq!(ran, 1);
}

/// zone-link 0.28.0 staff levels: the `answer` cases of `staff-levels.json`
/// (its `rights` and `may` cases run in `zonelink_staff_levels`, and the
/// one with a features store in `zonelink_features_vectors`):
/// `my_rights`, and owner ops that staff use at their level in an arena
/// or zone-wide.
#[test]
fn staff_level_answer_vectors() {
    let cases = load("staff-levels");
    assert_eq!(cases.len(), 1003);
    let mut ran = 0;
    let mut failed = Vec::new();
    for c in cases
        .iter()
        .filter(|c| c["op"] == "answer" && c["input"].get("server").is_none())
    {
        let i = &c["input"];
        let op = i["request"]["op"].as_str().unwrap_or_default();
        let got = match op {
            // a file written before 0.34.0: compared without `staff`
            "my_rights" => before_staff(my_rights_answer(i)),
            "set_arena_map" | "set_arena_settings" | "set_arena_script" => owner_answer(i),
            "add_arena_comod" => arena_answer(i),
            "set_arena_privacy" => control_answer(i),
            "set_bots" => bots_answer(i),
            other => panic!("no harness for {other}"),
        };
        ran += 1;
        if !matches(c, &Ok(got.clone())) {
            failed.push(format!("{}: got {got}", c["id"]));
        }
    }
    assert_eq!(ran, 12);
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
