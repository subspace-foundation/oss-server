//! The feature-bundle conformance vectors (`parse_feature`, `check_feature`,
//! `verify_signature`, `resolve` and `migrate`, vendored in
//! `tests/vectors/extensions/`) against `oss_server::modules::features::bundle`.
//!
//! Pack-only bundles (feature-bundle 0.3.0) are not taken yet (oss-server
//! issue 185): their cases are skipped by name, [`PACK_ONLY`].

use std::collections::BTreeMap;
use std::path::PathBuf;

use oss_server::modules::features::bundle::{self, Feature, OwnerNum, Problem, ZoneView};
use oss_server::modules::pack_archive;
use serde_json::{Value, json};

/// The cases of a pack-only bundle, a feature-bundle 0.3.0 addition this
/// zone does not take yet: it still refuses a bundle with no module and no
/// native server half (`no_server_half`, with the 0.2.0 message).
const PACK_ONLY: &[&str] = &[
    // manifest.json and archive.json
    "pack-only",
    "no-server-half",
    // owner.json: a pack-only bundle's [owner] settings
    "owner-pack-only-settings",
];

/// A vector that contradicts TOML itself, skipped until the spec fixes it:
/// its `owner = "yes"` comes after `[requires]`, so TOML reads it as
/// `requires.owner` (`unknown_key`), not a top-level `owner`.
const MISWRITTEN: &[&str] = &["owner-not-table"];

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
    })
}

/// Records a case whose result differs, so one run lists every one.
fn check(bad: &mut Vec<String>, id: &str, got: &Value, want: &Value) {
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

/// Runs a file's `parse_feature` and `check_feature` cases, skipping the
/// pack-only ones; returns how many it skipped.
fn run_bundle_cases(name: &str, count: usize) -> usize {
    let (cases, fixtures) = vectors(name);
    assert_eq!(cases.len(), count, "{name} case count");
    let mut bad = Vec::new();
    let mut skipped = 0;
    for c in &cases {
        let id = c["id"].as_str().expect("id");
        if PACK_ONLY.contains(&id) {
            skipped += 1;
            continue;
        }
        if MISWRITTEN.contains(&id) {
            continue;
        }
        let got = match c["op"].as_str().expect("op") {
            "parse_feature" => parse_case(c),
            "check_feature" => check_case(c, &fixtures),
            op => panic!("{id}: op {op}"),
        };
        check(&mut bad, id, &got, &c["expect"]["ok"]);
    }
    report(&bad);
    skipped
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
    run_bundle_cases("owner.json", 24);
}

#[test]
fn every_pack_only_case_is_named_once() {
    // pack-only is in both manifest.json and archive.json
    let mut named = 0;
    for (f, n) in [("manifest.json", 57), ("archive.json", 41), ("owner.json", 24)] {
        named += run_bundle_cases(f, n);
    }
    assert_eq!(named, PACK_ONLY.len() + 1);
}

fn check_case(c: &Value, fixtures: &std::path::Path) -> Value {
    {
        let input = &c["input"];
        let mut bytes = std::fs::read(fixtures.join(input["archive_file"].as_str().expect("file")))
            .expect("fixture");
        if let Some(n) = input.get("append_zeros").and_then(Value::as_u64) {
            bytes.resize(bytes.len() + n as usize, 0);
        }
        let got = match bundle::check_feature(&bytes) {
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
                })),
            }),
            Err(e) => invalid(&e),
        };
        got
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
