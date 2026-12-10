//! `[ZoneLink] PlayUrl` (zone-link 0.7.0): `zone_info`'s `play_url`, in
//! every scope when valid and left out when not, checked by the spec's
//! rules (the `join_link` vectors, vendored in
//! `vectors/extensions/zone-link/join.json`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::zonelink::live::LiveZone;
use oss_server::modules::zonelink::{ops, play_url, proto};
use oss_server::runtime::ServerBuilder;
use serde_json::{Map, Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// The link the `join_link` harness op gives: `null` for a `play_url` that
/// is missing, not a string or invalid.
fn join(info: &Value, arena: &str) -> Value {
    info.get("play_url")
        .and_then(Value::as_str)
        .and_then(|u| proto::join_link(u, arena))
        .map_or(Value::Null, Value::from)
}

#[test]
fn join_link_vectors() {
    let v: Value =
        serde_json::from_str(include_str!("vectors/extensions/zone-link/join.json")).expect("json");
    assert_eq!(v["spec"], "zone-link");
    let cases = v["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 25);
    let mut failed = Vec::new();
    for c in cases {
        assert_eq!(c["op"], "join_link");
        let i = &c["input"];
        let got = json!({ "url": join(&i["info"], i["arena"].as_str().expect("arena")) });
        if got != c["expect"]["ok"] {
            failed.push(format!(
                "{}: got {got}, want {}",
                c["id"], c["expect"]["ok"]
            ));
        }
        // the zone sends a play_url only when the site would take it
        if let Some(u) = i["info"]["play_url"].as_str() {
            let sent = play_url(Some(u)).ok().flatten();
            let taken = !c["expect"]["ok"]["url"].is_null();
            if sent.is_some() != taken {
                failed.push(format!("{}: the zone would send {sent:?}", c["id"]));
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// `zone_info` from a zone whose `global.conf` has `[ZoneLink] PlayUrl` as
/// `line` (none when `None`), in scope `scopes`.
fn zone_info(line: Option<&str>, scopes: &[&str]) -> Map<String, Value> {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-playurl-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let global = format!(
        "[Directory]\nName = Invented Zone\n[ZoneLink]\n{}",
        line.map(|l| format!("PlayUrl = {l}\n")).unwrap_or_default()
    );
    for (p, data) in [
        ("conf/global.conf", global.as_str()),
        ("conf/passwd.conf", "[General]\nAllowUnknown = yes\n"),
        ("conf/groupdef.conf", "[default]\n"),
        ("conf/staff.conf", ""),
        ("arenas/(default)/arena.conf", "[Misc]\nA = 1\n"),
    ] {
        let p = dir.join(p);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    let mut zone = ServerBuilder::new(&dir)
        .modules(DEFAULT_MODULES.iter().copied())
        .build_zone()
        .expect("zone");
    let bindings = BTreeMap::from([("b_pilot".to_owned(), "Pilot".to_owned())]);
    let software = proto::Software {
        name: "oss-server".into(),
        version: "0".into(),
    };
    let scopes: Vec<String> = scopes.iter().map(|s| (*s).to_owned()).collect();
    let res = ops::answer(
        &mut LiveZone {
            zone: &mut zone,
            bindings: &bindings,
        },
        &software,
        &scopes,
        0,
        "1",
        "zone_info",
        "b_pilot",
        &Map::new(),
    );
    let _ = std::fs::remove_dir_all(&dir);
    let res = serde_json::to_value(res).expect("res");
    res["ok"]
        .as_object()
        .cloned()
        .unwrap_or_else(|| panic!("{res}"))
}

#[test]
fn zone_info_has_a_valid_play_url_in_every_scope() {
    for scopes in [&["read"][..], &["read", "features"], &["read", "arenas"]] {
        let info = zone_info(Some("https://play.example.org/zone?z=1"), scopes);
        assert_eq!(
            info["play_url"], "https://play.example.org/zone?z=1",
            "{scopes:?}"
        );
    }
}

#[test]
fn zone_info_leaves_out_an_invalid_or_missing_play_url() {
    for line in [
        None,
        Some(""),
        Some("http://play.example.org/zone"),
        Some("https://user@play.example.org/zone"),
        Some("https://play.example.org/zone#top"),
        Some("https://play.example.org:0443/zone"),
    ] {
        let info = zone_info(line, &["read"]);
        assert!(info.get("play_url").is_none(), "{line:?}: {info:?}");
        assert_eq!(info["name"], "Invented Zone");
    }
}

#[test]
fn an_invalid_play_url_is_told_to_the_operator() {
    assert_eq!(play_url(None), Ok(None));
    assert_eq!(play_url(Some("  ")), Ok(None));
    assert_eq!(
        play_url(Some(" https://play.example.org ")),
        Ok(Some("https://play.example.org".into()))
    );
    let e = play_url(Some("https://play_example.org")).expect_err("invalid");
    assert!(e.contains("PlayUrl"), "{e}");
}
