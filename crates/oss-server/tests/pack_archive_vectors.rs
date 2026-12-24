//! The pack-format conformance vectors (`validate_archive` and
//! `validate_manifest`, vendored in `tests/vectors/extensions/`) against
//! `oss_server::modules::pack_archive`.

use std::path::PathBuf;

use oss_server::modules::pack_archive::{self, CheckedPack, Manifest, PackError};
use serde_json::{Value, json};

fn vectors(name: &str) -> (Vec<Value>, PathBuf) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/extensions");
    let text = std::fs::read_to_string(dir.join("pack-format").join(name)).expect("vectors");
    let doc: Value = serde_json::from_str(&text).expect("json");
    (
        doc["cases"].as_array().expect("cases").clone(),
        dir.join("fixtures"),
    )
}

fn manifest_json(m: &Manifest) -> Value {
    json!({
        "pack_id": m.pack_id,
        "version": m.version,
        "api_version": m.api_version,
        "name": m.name,
        "description": m.description,
        "authors": m.authors,
        "license": m.license,
        "homepage": m.homepage,
        "entry": m.entry,
        "min_ext_protocol": m.min_ext_protocol,
        "requires": m.requires,
        "conflicts": m.conflicts,
        "cosmetic": m.cosmetic,
        "files": m.files,
    })
}

fn invalid(e: &PackError) -> Value {
    json!({ "valid": false, "code": e.code, "where": e.at, "message": e.message })
}

fn level(input: &Value, key: &str) -> u8 {
    input
        .get(key)
        .and_then(Value::as_u64)
        .map_or(1, |n| n as u8)
}

#[test]
fn archive_vectors() {
    let (cases, fixtures) = vectors("archive.json");
    assert_eq!(cases.len(), 36, "archive.json case count");
    for c in &cases {
        let id = c["id"].as_str().expect("id");
        assert_eq!(c["op"], "validate_archive", "{id}");
        let input = &c["input"];
        let bytes = std::fs::read(fixtures.join(input["archive_file"].as_str().expect("file")))
            .expect("fixture");
        let got = match pack_archive::check_archive(
            &bytes,
            level(input, "api_version"),
            level(input, "ext_protocol"),
        ) {
            Ok(CheckedPack {
                archive_sha256,
                content_hash,
                manifest,
                entry,
            }) => json!({
                "valid": true,
                "archive_sha256_hex": pack_archive::hex(&archive_sha256),
                "content_hash_hex": pack_archive::hex(&content_hash),
                "entry": entry,
                "manifest": manifest_json(&manifest),
            }),
            Err(e) => invalid(&e),
        };
        assert_eq!(got, c["expect"]["ok"], "case {id}");
    }
}

#[test]
fn manifest_vectors() {
    let (cases, _) = vectors("manifest.json");
    assert_eq!(cases.len(), 37, "manifest.json case count");
    for c in &cases {
        let id = c["id"].as_str().expect("id");
        assert_eq!(c["op"], "validate_manifest", "{id}");
        let input = &c["input"];
        let got = match pack_archive::check_manifest(
            input["manifest_toml"].as_str().expect("text"),
            level(input, "api_version"),
            level(input, "ext_protocol"),
        ) {
            Ok(m) => json!({ "valid": true, "manifest": manifest_json(&m) }),
            Err(e) => invalid(&e),
        };
        assert_eq!(got, c["expect"]["ok"], "case {id}");
    }
}

/// `load_layouts` (pack-format 0.4.0): the `layout` value as JSON, turned
/// into the TOML value a manifest would give.
#[test]
fn layout_vectors() {
    let (cases, _) = vectors("layouts.json");
    assert_eq!(cases.len(), 24, "layouts.json case count");
    for c in &cases {
        let id = c["id"].as_str().expect("id");
        assert_eq!(c["op"], "load_layouts", "{id}");
        let value = &c["input"]["layout"];
        let toml_value: Option<toml::Value> =
            (!value.is_null()).then(|| toml::Value::try_from(value).expect("toml value"));
        let got = match pack_archive::load_layouts(toml_value.as_ref()) {
            Ok(list) => json!({
                "layouts": list.iter().map(|l| json!({
                    "id": l.id, "name": l.name, "description": l.description,
                })).collect::<Vec<_>>(),
                "problem": null,
            }),
            Err(e) => json!({
                "layouts": [],
                "problem": { "code": e.code, "where": e.at, "message": e.message },
            }),
        };
        assert_eq!(got, c["expect"]["ok"], "case {id}");
    }
}

/// `verify_pack_signature` (pack-format 0.15.0): a detached pack signature
/// over the named archive's SHA-256, against the case's trusted keys.
/// `pack-format/signature.json` is copied unchanged from subspace-extensions
/// at commit `6bb95e324fe95395177fedd867f9525a3deb2a0e`; the archives it
/// names are the ones already in `fixtures/pack-format/`.
#[test]
fn signature_vectors() {
    let (cases, fixtures) = vectors("signature.json");
    assert_eq!(cases.len(), 17, "signature.json case count");
    for c in &cases {
        let id = c["id"].as_str().expect("id");
        assert_eq!(c["op"], "verify_pack_signature", "{id}");
        let input = &c["input"];
        let bytes = std::fs::read(fixtures.join(input["archive_file"].as_str().expect("file")))
            .expect("fixture");
        // trusted keys may be written in either case
        let keys: Vec<[u8; 32]> = input["keys"]
            .as_array()
            .expect("keys")
            .iter()
            .map(|k| {
                let k = k.as_str().expect("key").to_ascii_lowercase();
                let v: Vec<u8> = (0..32)
                    .map(|i| u8::from_str_radix(&k[2 * i..2 * i + 2], 16).expect("hex"))
                    .collect();
                v.try_into().expect("32 bytes")
            })
            .collect();
        let got = match pack_archive::verify_pack_signature(
            &pack_archive::sha256(&bytes),
            input["signature"].as_str().expect("signature"),
            &keys,
        ) {
            Ok(s) => json!({ "valid": true, "key": pack_archive::hex(&s.key) }),
            Err(e) => invalid(&e),
        };
        assert_eq!(got, c["expect"]["ok"], "case {id}");
    }
}
