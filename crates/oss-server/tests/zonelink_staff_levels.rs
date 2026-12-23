//! zone-link 0.28.0 staff levels and scopes (0.28.1: staff list entries by
//! base name): the `rights` and `may` harness
//! ops of `staff-levels.json` against [`zonelink::rights`]. Its `answer`
//! cases run in `zonelink_vectors`.

use oss_server::modules::zonelink::arenas::{Book, Record};
use oss_server::modules::zonelink::rights::{self, ByGroups, Level, Rights, Switches};
use serde_json::{Value, json};

fn load() -> Vec<Value> {
    let v: Value = serde_json::from_str(include_str!(
        "vectors/extensions/zone-link/staff-levels.json"
    ))
    .expect("json");
    v["cases"].as_array().expect("cases").clone()
}

/// A harness input's groups.
struct Model<'a>(&'a Value);

impl Rights for Model<'_> {
    fn zone_group(&mut self, _player: &str) -> String {
        self.0["staff"]["global"]
            .as_str()
            .unwrap_or("default")
            .to_owned()
    }
    // zone-link 0.28.1, as the live zone: the entry for the arena's base
    // name; an entry under a name that is not its own base name never counts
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

fn book(i: &Value) -> Book {
    let records: Vec<Record> =
        serde_json::from_value(i.get("records").cloned().unwrap_or(json!([]))).expect("records");
    Book {
        records: records.into_iter().map(|r| (r.name.clone(), r)).collect(),
        ..Book::default()
    }
}

fn switches(i: &Value) -> Switches {
    let p = &i["policy"];
    let text = |k: &str| p[k].as_str().unwrap_or_default().to_owned();
    Switches {
        writes: rights::words(&text("owner_writes")),
        controls: rights::words(&text("owner_controls")),
        scripts: p["owner_scripts"].as_str() == Some("on"),
        owner_may_listed: i["owner_may"].as_str() == Some("listed"),
        owner_list: i["owner_list"]
            .as_array()
            .map(|l| {
                l.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
    }
}

fn run(c: &Value) -> Value {
    let i = &c["input"];
    let player = i["player"].as_str().expect("player").to_ascii_lowercase();
    let b = book(i);
    match c["op"].as_str().expect("op") {
        "rights" => json!({ "ok": rights::rights(&mut Model(i), &b, &player) }),
        "may" => {
            let args = i["args"].as_object().cloned().unwrap_or_default();
            let op = i["op"].as_str().expect("op");
            let mut m = Model(i);
            let mut caps = ByGroups {
                rights: &mut m,
                book: &b,
            };
            match rights::may(&mut caps, &b, &switches(i), op, &args, &player) {
                Some(v) => json!({ "ok": { "answer": v.name() } }),
                None => json!({ "error": "malformed" }),
            }
        }
        other => panic!("not a rights or may case: {other}"),
    }
}

#[test]
fn staff_level_rights_and_may_vectors() {
    let cases = load();
    assert_eq!(cases.len(), 1003);
    let mut failed = Vec::new();
    let mut ran = 0;
    for c in cases.iter().filter(|c| c["op"] != "answer") {
        ran += 1;
        let got = run(c);
        if got != c["expect"] {
            failed.push(format!(
                "{}: expected {} got {}",
                c["id"].as_str().unwrap_or("?"),
                c["expect"],
                got
            ));
        }
    }
    assert_eq!(ran, 990);
    assert!(
        failed.is_empty(),
        "{} of {ran} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}
