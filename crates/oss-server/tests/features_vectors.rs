//! The feature-bundle conformance vectors (`parse_feature`, `check_feature`,
//! `pack_signature`, `verify_signature`, `resolve` and `migrate`, vendored in
//! `tests/vectors/extensions/`) against `oss_server::modules::features::bundle`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use oss_server::modules::features::bundle::{
    self, Feature, OwnerNum, PackChoice, Problem, ZoneView,
};
use oss_server::modules::pack_archive;
use serde_json::{Value, json};

fn vectors(name: &str) -> (Vec<Value>, PathBuf) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/extensions");
    let text = std::fs::read_to_string(dir.join("feature-bundle").join(name)).expect("vectors");
    let doc: Value = serde_json::from_str(&text).expect("json");
    (
        doc["cases"].as_array().expect("cases").clone(),
        dir.join("fixtures"),
    )
}

fn feature_json(f: &Feature) -> Value {
    let migrate: serde_json::Map<String, Value> = f
        .migrate
        .iter()
        .map(|(v, m)| {
            let rename: serde_json::Map<String, Value> = m
                .rename
                .iter()
                .map(|(a, b)| (a.clone(), json!(b)))
                .collect();
            (v.clone(), json!({ "rename": rename, "drop": m.drop }))
        })
        .collect();
    json!({
        "id": f.id,
        "version": f.version,
        "name": f.name,
        "summary": f.summary,
        "license": f.license,
        "authors": f.authors,
        "homepage": f.homepage,
        "module": f.module,
        "pack": f.pack.as_ref().map(|p| json!({
            "id": p.id, "version": p.version, "sha256": p.sha256, "cosmetic": p.cosmetic,
        })),
        "requires": {
            "server_api": f.requires.server_api,
            "client_api": f.requires.client_api,
            "server": f.requires.server,
            "features": f.requires.features,
        },
        "uses": {
            "ledger": f.uses.ledger.as_ref().map(|l| json!({
                "earn_per_player_hour": l.earn_per_player_hour,
                "spend_per_player_hour": l.spend_per_player_hour,
                "items": l.items,
                "items_per_player_hour": l.items_per_player_hour,
            })),
            "store": f.uses.store,
            "scope": f.uses.scope,
            "banners": f.uses.banners,
        },
        "migrate": migrate,
        "owner": f.owner.as_ref().map(|o| {
            let settings: serde_json::Map<String, Value> = o
                .settings
                .iter()
                .map(|(k, l)| {
                    let mut e = serde_json::Map::new();
                    let num = |n: OwnerNum| match n {
                        OwnerNum::Int(i) => json!(i),
                        OwnerNum::Float(x) => json!(x),
                    };
                    if let Some(n) = l.min {
                        e.insert("min".into(), num(n));
                    }
                    if let Some(n) = l.max {
                        e.insert("max".into(), num(n));
                    }
                    if let Some(c) = &l.choices {
                        e.insert("choices".into(), json!(c));
                    }
                    (k.clone(), Value::Object(e))
                })
                .collect();
            json!({ "settings": settings })
        }),
        "pack_settings": f.pack_settings.iter().map(|(k, c)| {
            let e = match c {
                PackChoice::Layout => json!({ "type": c.kind(), "from": c.source() }),
                PackChoice::Point => json!({ "type": c.kind() }),
                PackChoice::Path { min, max } => json!({ "type": c.kind(), "min": min, "max": max }),
            };
            (k.clone(), e)
        }).collect::<serde_json::Map<String, Value>>(),
        "kind": f.kind,
        "graphics_slots": f.graphics_slots.iter().map(|g| json!({
            "id": g.id,
            "label": g.label,
            "hint": g.hint,
            "sheet": g.sheet,
            "object": g.object,
            "max_width": g.max_width,
            "max_height": g.max_height,
            "stock": g.stock,
        })).collect::<Vec<_>>(),
    })
}

/// Results written before feature-bundle 0.5.0 lack `pack_settings` and the
/// pack's `layouts`, which then compare as `{}` and `[]`; those written
/// before 0.9.0 lack `kind`, `uses.banners` and `npc_pack`, which compare as
/// `null`, `[]` and `null`; those written before 0.12.0 lack
/// `graphics_slots`, which compares as `[]`.
fn as_written_for(got: &Value, want: &Value) -> Value {
    let mut got = got.clone();
    if let Some(f) = want.get("feature") {
        if f.get("graphics_slots").is_none()
            && got["feature"]["graphics_slots"] == json!([])
            && let Some(g) = got["feature"].as_object_mut()
        {
            g.remove("graphics_slots");
        }
        if f.get("kind").is_none()
            && got["feature"]["kind"].is_null()
            && let Some(g) = got["feature"].as_object_mut()
        {
            g.remove("kind");
        }
        if f.get("uses").is_some_and(|u| u.get("banners").is_none())
            && got["feature"]["uses"]["banners"] == json!([])
            && let Some(u) = got["feature"]["uses"].as_object_mut()
        {
            u.remove("banners");
        }
    }
    if want.get("valid") == Some(&json!(true))
        && want.get("npc_pack").is_none()
        && got.get("npc_pack") == Some(&Value::Null)
        && let Some(g) = got.as_object_mut()
    {
        g.remove("npc_pack");
    }
    if want
        .get("feature")
        .is_some_and(|f| f.get("pack_settings").is_none())
        && got["feature"]["pack_settings"] == json!({})
        && let Some(f) = got["feature"].as_object_mut()
    {
        f.remove("pack_settings");
    }
    if want
        .get("pack")
        .is_some_and(|p| p.is_object() && p.get("layouts").is_none())
        && got["pack"]["layouts"] == json!([])
        && let Some(p) = got["pack"].as_object_mut()
    {
        p.remove("layouts");
    }
    got
}

/// Records a case whose result differs, so one run lists every one.
fn check(bad: &mut Vec<String>, id: &str, got: &Value, want: &Value) {
    let got = &as_written_for(got, want);
    if got != want {
        bad.push(format!("case {id}:\n  got  {got}\n  want {want}"));
    }
}

fn report(bad: &[String]) {
    assert!(
        bad.is_empty(),
        "{} cases differ:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

fn invalid(e: &Problem) -> Value {
    let mut v = json!({ "valid": false, "code": e.code, "where": e.at, "message": e.message });
    if let Some(inner) = e.inner {
        v["inner"] = json!(inner);
    }
    v
}

fn parse(input: &Value) -> Feature {
    bundle::parse_feature(input["feature_toml"].as_str().expect("toml")).expect("valid toml")
}

fn parse_case(c: &Value) -> Value {
    match bundle::parse_feature(c["input"]["feature_toml"].as_str().expect("toml")) {
        Ok(f) => json!({ "valid": true, "feature": feature_json(&f) }),
        Err(e) => invalid(&e),
    }
}

/// Runs a file's `parse_feature` and `check_feature` cases.
fn run_bundle_cases(name: &str, count: usize) {
    run_bundle_cases_except(name, count, &[]);
}

/// [`run_bundle_cases`], leaving out the cases `skip` names (id, and the
/// issue that will run it), each of which must exist.
fn run_bundle_cases_except(name: &str, count: usize, skip: &[(&str, &str)]) {
    let (cases, fixtures) = vectors(name);
    assert_eq!(cases.len(), count, "{name} case count");
    for (id, _) in skip {
        assert!(
            cases.iter().any(|c| c["id"] == *id),
            "{name}: no case {id} to skip"
        );
    }
    let mut bad = Vec::new();
    for c in &cases {
        let id = c["id"].as_str().expect("id");
        if skip.iter().any(|(s, _)| *s == id) {
            continue;
        }
        let got = match c["op"].as_str().expect("op") {
            "parse_feature" => parse_case(c),
            "check_feature" => check_case(c, &fixtures),
            "pack_signature" => pack_signature_case(c, &fixtures),
            op => panic!("{id}: op {op}"),
        };
        check(&mut bad, id, &got, &c["expect"]["ok"]);
    }
    report(&bad);
}

#[test]
fn manifest_vectors() {
    run_bundle_cases("manifest.json", 57);
}

#[test]
fn archive_vectors() {
    run_bundle_cases("archive.json", 41);
}

#[test]
fn owner_vectors() {
    run_bundle_cases("owner.json", 25);
}

#[test]
fn pack_settings_vectors() {
    run_bundle_cases("pack-settings.json", 51);
}

#[test]
fn look_vectors() {
    run_bundle_cases("look.json", 11);
}

#[test]
fn npc_vectors() {
    run_bundle_cases("npc.json", 30);
}

/// feature-bundle 0.13.0: the pack's signature carried in the bundle, its
/// layout checks, and what a zone keeps of it.
#[test]
fn pack_signature_vectors() {
    run_bundle_cases("pack-signature.json", 25);
}

/// feature-bundle 0.12.0 (vectors 0.12.1): graphics slots, the stock
/// pictures in `graphics/`, and their header checks. Two cases expect
/// slots their own fixtures' manifests don't have (subspace-extensions#446).
#[test]
fn graphics_vectors() {
    run_bundle_cases_except(
        "graphics.json",
        75,
        &[
            ("png-exactly-24", "subspace-extensions#446"),
            ("bmp-header-huge", "subspace-extensions#446"),
        ],
    );
}

/// What a zone keeps of a valid bundle's pack signature: the file's text,
/// or the code of the problem that kept it out.
fn pack_signature_case(c: &Value, fixtures: &std::path::Path) -> Value {
    let file = c["input"]["archive_file"].as_str().expect("file");
    let bytes = std::fs::read(fixtures.join(file)).expect("fixture");
    let b = bundle::check_feature(&bytes).expect("a valid bundle");
    let kept = bundle::pack_signature(&b);
    json!({
        "signature": kept.signature,
        "problem": kept.problem.map(|e| e.code),
    })
}

fn check_case(c: &Value, fixtures: &std::path::Path) -> Value {
    {
        let input = &c["input"];
        let mut bytes = std::fs::read(fixtures.join(input["archive_file"].as_str().expect("file")))
            .expect("fixture");
        if let Some(n) = input.get("append_zeros").and_then(Value::as_u64) {
            bytes.resize(bytes.len() + n as usize, 0);
        }
        match bundle::check_feature(&bytes) {
            Ok(b) => json!({
                "valid": true,
                "archive_sha256_hex": pack_archive::hex(&b.archive_sha256),
                "feature": feature_json(&b.feature),
                "module": b.module.as_ref().map(|m| json!({
                    "id": m.manifest.id, "version": m.manifest.version, "api": m.manifest.api,
                })),
                "pack": b.pack.as_ref().map(|p| json!({
                    "path": p.path,
                    "archive_sha256_hex": pack_archive::hex(&p.checked.archive_sha256),
                    "content_hash_hex": pack_archive::hex(&p.checked.content_hash),
                    "layouts": p.checked.manifest.layouts.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(),
                })),
                "npc_pack": b.npc_pack.as_ref().map(|n| json!({
                    "npcs": n.npcs, "quests": n.quests, "hooks": n.hooks,
                })),
            }),
            Err(e) => invalid(&e),
        }
    }
}

#[test]
fn signature_vectors() {
    let (cases, fixtures) = vectors("signature.json");
    assert_eq!(cases.len(), 14, "signature.json case count");
    let mut bad = Vec::new();
    for c in &cases {
        let id = c["id"].as_str().expect("id");
        assert_eq!(c["op"], "verify_signature", "{id}");
        let input = &c["input"];
        let bytes = std::fs::read(fixtures.join(input["archive_file"].as_str().expect("file")))
            .expect("fixture");
        let keys: Vec<[u8; 32]> = input["keys"]
            .as_array()
            .expect("keys")
            .iter()
            .map(|k| bundle::parse_key(k.as_str().expect("key")).expect("trusted key"))
            .collect();
        let got = match bundle::verify_signature(
            &pack_archive::sha256(&bytes),
            input["signature"].as_str().expect("signature"),
            &keys,
        ) {
            Ok(k) => json!({ "valid": true, "key": pack_archive::hex(&k) }),
            Err(e) => invalid(&e),
        };
        check(&mut bad, id, &got, &c["expect"]["ok"]);
    }
    report(&bad);
}

fn zone_view(z: &Value) -> ZoneView {
    let api = bundle::version_parts(z["server_api"].as_str().expect("api")).expect("api");
    ZoneView {
        server_api: api,
        capabilities: z["capabilities"]
            .as_object()
            .expect("caps")
            .iter()
            .map(|(k, v)| (k.clone(), v.as_u64().expect("n") as u32))
            .collect(),
        features: z["features"]
            .as_object()
            .expect("features")
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().expect("v").to_string()))
            .collect(),
        modules: z["modules"]
            .as_object()
            .expect("modules")
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().map(str::to_string)))
            .collect(),
    }
}

#[test]
fn resolve_vectors() {
    let (cases, _) = vectors("resolve.json");
    assert_eq!(cases.len(), 23, "resolve.json case count");
    let mut bad = Vec::new();
    for c in &cases {
        let id = c["id"].as_str().expect("id");
        assert_eq!(c["op"], "resolve", "{id}");
        let input = &c["input"];
        let unmet = bundle::resolve(
            &parse(input),
            input["module_id"].as_str(),
            input["module_api"].as_str(),
            &zone_view(&input["zone"]),
            input["scope"].as_str().expect("scope"),
        );
        let unmet: Vec<Value> = unmet
            .iter()
            .map(|u| json!({ "kind": u.kind, "name": u.name, "need": u.need, "have": u.have }))
            .collect();
        let got = json!({ "runnable": unmet.is_empty(), "unmet": unmet });
        check(&mut bad, id, &got, &c["expect"]["ok"]);
    }
    report(&bad);
}

#[test]
fn migrate_vectors() {
    let (cases, _) = vectors("migrate.json");
    assert_eq!(cases.len(), 11, "migrate.json case count");
    let mut bad = Vec::new();
    for c in &cases {
        let id = c["id"].as_str().expect("id");
        assert_eq!(c["op"], "migrate", "{id}");
        let input = &c["input"];
        let settings: BTreeMap<String, String> = input["settings"]
            .as_object()
            .expect("settings")
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().expect("v").to_string()))
            .collect();
        let m = bundle::migrate(
            &parse(input),
            input["from_version"].as_str().expect("from"),
            &settings,
        );
        let renamed: Vec<Value> = m
            .renamed
            .iter()
            .map(|(a, b)| json!({ "from": a, "to": b }))
            .collect();
        let got = json!({
            "settings": m.settings, "renamed": renamed, "dropped": m.dropped, "conflicts": m.conflicts,
        });
        check(&mut bad, id, &got, &c["expect"]["ok"]);
    }
    report(&bad);
}
