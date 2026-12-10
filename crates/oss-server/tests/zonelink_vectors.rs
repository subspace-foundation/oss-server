//! The zone-link spec's conformance vectors (`parse_frame`, `normalize_code`,
//! `auth_proof`, `answer`), vendored in `vectors/extensions/zone-link/`.

use oss_server::modules::zonelink::ops::{self, ArenaSummary, FileData, MapFile, ZoneView};
use oss_server::modules::zonelink::proto::{self, Frame, Software};
use serde_json::{Value, json};

fn load(name: &str) -> Vec<Value> {
    let text = match name {
        "frames" => include_str!("vectors/extensions/zone-link/frames.json"),
        "codes" => include_str!("vectors/extensions/zone-link/codes.json"),
        "proof" => include_str!("vectors/extensions/zone-link/proof.json"),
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

impl ZoneView for Model<'_> {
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
