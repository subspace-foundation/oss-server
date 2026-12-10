//! The pack-settings 0.2.0 zone-key vectors (`apply_write` with zone keys),
//! vendored from subspace-extensions, run against
//! [`packsettings::apply_zone_write`].

use oss_proto::ext::settings::{Status, Store};
use serde_json::{Value, json};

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
    let choices: Vec<String> = i["choices"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| c.as_str().expect("choice").to_owned())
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

#[test]
fn zone_key_vectors() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/vectors/extensions/pack-settings/zone-keys.json"
    ))
    .expect("zone-keys.json");
    let file: Value = serde_json::from_str(&text).expect("json");
    let cases = file["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 14);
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
