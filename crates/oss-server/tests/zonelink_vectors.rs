//! The zone-link spec's conformance vectors (`parse_frame`, `normalize_code`,
//! `auth_proof`, `answer`), vendored in `vectors/extensions/zone-link/`.

use oss_server::modules::zonelink::arenas::{self, ArenaWorld, Book, Policy, Record};
use oss_server::modules::zonelink::ops::{self, ArenaSummary, FileData, MapFile, ZoneView};
use oss_server::modules::zonelink::proto::{self, Frame, Software};
use serde_json::{Value, json};

fn load(name: &str) -> Vec<Value> {
    let text = match name {
        "frames" => include_str!("vectors/extensions/zone-link/frames.json"),
        "codes" => include_str!("vectors/extensions/zone-link/codes.json"),
        "proof" => include_str!("vectors/extensions/zone-link/proof.json"),
        "arenas" => include_str!("vectors/extensions/zone-link/arenas.json"),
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

/// Whether `got` is what case `c` expects.
fn matches(c: &Value, got: &Result<Value, &str>) -> bool {
    match (&c["expect"]["ok"], &c["expect"]["error"]) {
        (Value::Null, Value::String(e)) => got.as_ref().err() == Some(&e.as_str()),
        (ok, _) => got.as_ref().ok() == Some(ok),
    }
}

fn check(c: &Value, got: Result<Value, &str>) {
    let id = c["id"].as_str().unwrap_or("?");
    match (&c["expect"]["ok"], &c["expect"]["error"]) {
        (Value::Null, Value::String(e)) => {
            assert_eq!(got.err(), Some(e.as_str()), "zone-link case {id}");
        }
        (ok, _) => assert_eq!(got.as_ref().ok(), Some(ok), "zone-link case {id}"),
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

/// The policy a case gives, each member defaulting as the spec says.
fn policy(i: &Value) -> Policy {
    let p = &i["policy"];
    let get = |k: &str| -> Option<String> {
        let v = &p[k];
        match v {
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
    };
    let (policy, _) = Policy::from_settings(|key| match key {
        "Mode" => get("mode"),
        "PerPlayer" => get("per_player"),
        "PerDay" => get("per_day"),
        "Templates" => get("templates"),
        "ArchiveAfterDays" => get("archive_after_days"),
        "Reserved" => get("reserved"),
        _ => None,
    });
    policy
}

fn book(i: &Value) -> Book {
    let records: Vec<Record> =
        serde_json::from_value(i.get("records").cloned().unwrap_or(json!([]))).expect("records");
    Book {
        records: records.into_iter().map(|r| (r.name.clone(), r)).collect(),
        log: serde_json::from_value(i.get("log").cloned().unwrap_or(json!([]))).expect("log"),
    }
}

impl ArenaWorld for Model<'_> {
    fn binding(&mut self, id: &str) -> Option<String> {
        ZoneView::binding(self, id)
    }
    fn has_global_cap(&mut self, player: &str, cap: &str) -> bool {
        self.has_cap(player, None, cap)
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
}

impl ZoneView for Model<'_> {
    fn arena_policy(&mut self) -> Option<Value> {
        let i = self.0;
        let (listed, _) = arenas::owner_may(i["owner_may"].as_str());
        let list: Vec<&str> = i["owner_list"]
            .as_array()
            .map(|l| l.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let (ids, _) = arenas::owner_list(Some(&list.join(",")));
        Some(policy(i).report(listed, &ids))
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
    fn has_cap(&mut self, player: &str, arena: Option<&str>, cap: &str) -> bool {
        let g = &self.0["groups"][player.to_ascii_lowercase()];
        let caps = match arena {
            Some(a) if !g["arenas"][a].is_null() => &g["arenas"][a],
            _ => &g["global"],
        };
        caps.as_array()
            .is_some_and(|c| c.iter().any(|x| x.as_str() == Some(cap)))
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
        self.arena(arena).expect("arena")["level_files"]
            .as_array()
            .expect("level_files")
            .iter()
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

#[test]
fn answer_vectors() {
    let cases = load("answer");
    assert_eq!(cases.len(), 29);
    // the cases that model a features store run in zonelink_features_vectors
    for c in cases.iter().filter(|c| c["input"].get("server").is_none()) {
        let i = &c["input"];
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
        check(c, Ok(serde_json::to_value(res).expect("value")));
    }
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
    }
}

/// The arena ownership vectors (zone-link 0.3.0 and 0.3.1): frames,
/// catching up, and every `answer` case but the owners' feature ops, which
/// run against a features store in `zonelink_features_vectors`.
#[test]
fn arena_vectors() {
    let cases = load("arenas");
    assert_eq!(cases.len(), 161);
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
            _ if i.get("installed").is_some() || i.get("fetch").is_some() => continue,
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
                        let got = json!({
                            "frames": frames,
                            "after": { "records": records, "events": answer.events },
                        });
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
    assert_eq!(ran, 161 - 12, "the owners' feature ops run elsewhere");
}
