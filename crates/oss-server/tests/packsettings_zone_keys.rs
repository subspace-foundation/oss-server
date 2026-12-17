//! The pack-settings zone-key vectors (`apply_write` with zone keys, 0.2.0;
//! a pack's look as `look.` keys, 0.4.0), vendored from subspace-extensions,
//! run against [`packsettings::apply_zone_write`], each look setting's room
//! [`look::Setting::room`].

use oss_proto::ext::settings::{Status, Store};
use serde_json::{Value, json};

use oss_server::modules::features::bundle::PackChoice;
use oss_server::modules::look::{self, Kind};
use oss_server::modules::packsettings;

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn status(s: Status) -> &'static str {
    match s {
        Status::Ok => "ok",
        Status::Stale => "stale",
        Status::TooLarge => "too_large",
        Status::Denied => "denied",
        Status::Busy => "busy",
        Status::Invalid => "invalid",
        Status::Unavailable => "unavailable",
    }
}

fn run(i: &Value) -> Value {
    let mut store = Store {
        revision: i["settings"]["revision"].as_u64().expect("revision") as u32,
        entries: i["settings"]["entries"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|e| {
                (
                    e["key"].as_str().expect("key").to_owned(),
                    unhex(e["value_hex"].as_str().expect("value")),
                )
            })
            .collect(),
    };
    let w = &i["write"];
    // a key alone is a layout choice; since 0.3.0 `{ key, type, max }` too
    let choices: Vec<(String, usize)> = i["choices"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            let (key, choice) = match c.as_str() {
                Some(k) => (k, PackChoice::Layout),
                None => {
                    let k = c["key"].as_str().expect("key");
                    match c["type"].as_str().expect("type") {
                        "point" => (k, PackChoice::Point),
                        "path" => {
                            let max = c["max"].as_u64().unwrap_or(64) as usize;
                            (k, PackChoice::Path { min: 2, max })
                        }
                        t => panic!("choice type {t}"),
                    }
                }
            };
            (
                format!("{}{key}", packsettings::ZONE_PREFIX),
                choice.room(key),
            )
        })
        .chain(i["look"].as_array().into_iter().flatten().map(|l| {
            let s = look_setting(l);
            (s.store_key(), s.room())
        }))
        .collect();
    let s = packsettings::apply_zone_write(
        &mut store,
        w["epoch"].as_u64().expect("epoch") as u32,
        i["epoch"].as_u64().expect("epoch") as u32,
        w["base"].as_u64().expect("base") as u32,
        &unhex(w["list_hex"].as_str().expect("list")),
        i["may_write"].as_bool().expect("may_write"),
        &choices,
    );
    json!({
        "status": status(s),
        "revision": store.revision,
        "entries": store.entries.iter().map(|(k, v)| json!({"key": k, "value_hex": hex(v)})).collect::<Vec<_>>(),
    })
}

/// A look setting as a case gives it: its key, type, and the members its
/// room depends on (`per_team`, a text's `max`).
fn look_setting(l: &Value) -> look::Setting {
    let kind = match l["type"].as_str().expect("type") {
        "color" => Kind::Color { palette: None },
        "text" => Kind::Text {
            max: l["max"].as_u64().unwrap_or(32) as usize,
            tokens: Vec::new(),
        },
        "number" => Kind::Number {
            min: 0.0,
            max: 1.0,
            step: None,
            unit: None,
        },
        "bool" => Kind::Bool,
        "anchor" => Kind::Anchor,
        "variant" => Kind::Variant { from: "set".into() },
        t => panic!("look type {t}"),
    };
    look::Setting {
        key: l["key"].as_str().expect("key").into(),
        kind,
        name: String::new(),
        group: None,
        help: None,
        player: false,
        per_team: l["per_team"].as_u64().map(|n| n as usize),
        default: look::Value::Bool(false),
        show_if: None,
    }
}

#[test]
fn zone_key_vectors() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/vectors/extensions/pack-settings/zone-keys.json"
    ))
    .expect("zone-keys.json");
    let file: Value = serde_json::from_str(&text).expect("json");
    let cases = file["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 37);
    let mut failed = Vec::new();
    for c in cases {
        assert_eq!(c["op"], "apply_write");
        let got = run(&c["input"]);
        if got != c["expect"]["ok"] {
            eprintln!("FAIL {}\n got: {got}\nwant: {}", c["id"], c["expect"]["ok"]);
            failed.push(c["id"].clone());
        }
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
}
