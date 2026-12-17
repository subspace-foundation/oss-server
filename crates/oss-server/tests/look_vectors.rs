//! The pack-format look vectors (`load_look` and `read_look_value`,
//! vendored in `tests/vectors/extensions/`) against
//! `oss_server::modules::look`, and the look's serde form against each
//! `load_look` result.

use std::path::PathBuf;

use oss_server::modules::look::{self, Kind, Look, Setting, Value as LookValue};
use serde_json::{Value, json};

fn vectors(name: &str) -> Vec<Value> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/extensions");
    let text = std::fs::read_to_string(dir.join("pack-format").join(name)).expect("vectors");
    let doc: Value = serde_json::from_str(&text).expect("json");
    doc["cases"].as_array().expect("cases").clone()
}

/// Every number as a float, so `2` and `2.0` compare equal: the vectors
/// write a number's whole values either way.
fn floats(v: &Value) -> Value {
    match v {
        Value::Number(n) => json!(n.as_f64().expect("number")),
        Value::Array(a) => Value::Array(a.iter().map(floats).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, v)| (k.clone(), floats(v))).collect()),
        _ => v.clone(),
    }
}

fn value_json(v: &LookValue) -> Value {
    match v {
        LookValue::Color(s) | LookValue::Text(s) | LookValue::Id(s) => json!(s),
        LookValue::Int(i) | LookValue::Volume(i) => json!(i),
        LookValue::Number(x) | LookValue::Scale(x) => json!(x),
        LookValue::Bool(b) => json!(b),
        LookValue::Anchor(a) => json!({ "anchor": a.anchor, "dx": a.dx, "dy": a.dy }),
        LookValue::Teams(v) => Value::Array(v.iter().map(value_json).collect()),
    }
}

fn setting_json(s: &Setting) -> Value {
    let mut o = json!({
        "key": s.key,
        "type": s.kind.name(),
        "name": s.name,
        "group": s.group,
        "help": s.help,
        "player": s.player,
        "per_team": s.per_team,
        "default": value_json(&s.default),
        "show_if": s.show_if.as_ref().map(|i| json!({ "key": i.key, "equals": value_json(&i.equals) })),
    });
    let range = match &s.kind {
        Kind::Color { palette } => json!({ "palette": palette }),
        Kind::Text { max, tokens } => json!({ "max": max, "tokens": tokens }),
        Kind::Int {
            min,
            max,
            step,
            unit,
        } => json!({ "min": min, "max": max, "step": step, "unit": unit }),
        Kind::Number {
            min,
            max,
            step,
            unit,
        } => json!({ "min": min, "max": max, "step": step, "unit": unit }),
        Kind::Choice { choices } => json!({
            "choices": choices.iter().map(|c| json!({ "id": c.id, "name": c.name })).collect::<Vec<_>>(),
        }),
        Kind::Variant { from } => json!({ "from": from }),
        Kind::Scale { min, max } => json!({ "min": min, "max": max }),
        Kind::Bool | Kind::Anchor | Kind::Volume => json!({}),
    };
    for (k, v) in range.as_object().expect("object") {
        o[k] = v.clone();
    }
    o
}

fn look_json(l: &Look) -> Value {
    json!({
        "variants": l.variants.iter().map(|v| json!({
            "set": v.set, "id": v.id, "name": v.name, "description": v.description,
            "dir": v.dir, "preview": v.preview,
        })).collect::<Vec<_>>(),
        "settings": l.settings.iter().map(setting_json).collect::<Vec<_>>(),
        "problems": l.problems.iter().map(|p| json!({
            "code": p.code, "where": p.at, "message": p.message,
        })).collect::<Vec<_>>(),
    })
}

/// A JSON value as an inline TOML value, leaving out null fields (absent
/// in a manifest).
fn toml_of(v: &Value) -> String {
    match v {
        Value::Object(o) => {
            let kv: Vec<String> = o
                .iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| {
                    format!(
                        "{} = {}",
                        serde_json::to_string(k).expect("key"),
                        toml_of(v)
                    )
                })
                .collect();
            format!("{{ {} }}", kv.join(", "))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(toml_of).collect::<Vec<_>>().join(", ")),
        // JSON's string escapes and numbers are TOML's too.
        Value::String(_) | Value::Number(_) | Value::Bool(_) => v.to_string(),
        Value::Null => panic!("no null inside a list"),
    }
}

/// The look of a manifest whose `variant` and `setting` are these JSON
/// values (`null` for an absent table), read from its text.
fn load(variant: &Value, setting: &Value, files: &[&str]) -> Look {
    let mut text = String::new();
    for (k, v) in [("variant", variant), ("setting", setting)] {
        if !v.is_null() {
            text += &format!("{k} = {}\n", toml_of(v));
        }
    }
    Look::from_text(&text, files).expect("manifest TOML")
}

#[test]
fn look_vectors() {
    let cases = vectors("look.json");
    assert_eq!(cases.len(), 88, "look.json case count");
    for c in &cases {
        let id = c["id"].as_str().expect("id");
        assert_eq!(c["op"], "load_look", "{id}");
        let input = &c["input"];
        let files: Vec<&str> = input["files"]
            .as_array()
            .expect("files")
            .iter()
            .map(|f| f.as_str().expect("path"))
            .collect();
        let l = load(&input["variant"], &input["setting"], &files);
        assert_eq!(
            floats(&look_json(&l)),
            floats(&c["expect"]["ok"]),
            "case {id}"
        );
        // serde gives the same form, without `problems`, and reads it back.
        let mut want = c["expect"]["ok"].clone();
        want.as_object_mut().expect("ok").remove("problems");
        let ser = serde_json::to_value(&l).expect("serialize");
        assert_eq!(floats(&ser), floats(&want), "case {id}: serialize");
        let back: Look = serde_json::from_value(ser.clone()).expect("deserialize");
        assert_eq!(
            serde_json::to_value(&back).expect("serialize again"),
            ser,
            "case {id}: serialize, deserialize, serialize"
        );
        assert_eq!(back.variants, l.variants, "case {id}: variants back");
        assert_eq!(back.settings, l.settings, "case {id}: settings back");
    }
}

#[test]
fn look_value_vectors() {
    let cases = vectors("look-values.json");
    assert_eq!(cases.len(), 39, "look-values.json case count");
    for c in &cases {
        let id = c["id"].as_str().expect("id");
        assert_eq!(c["op"], "read_look_value", "{id}");
        let input = &c["input"];
        // The setting and variants as `load_look` gives them, loaded again
        // from a manifest, with a file in each variant's folder.
        let variants = input["variants"].as_array().expect("variants");
        let mut files: Vec<String> = Vec::new();
        for v in variants {
            files.push(format!("{}/a.png", v["dir"].as_str().expect("dir")));
            if let Some(p) = v["preview"].as_str() {
                files.push(p.to_string());
            }
        }
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let variant = if variants.is_empty() {
            Value::Null
        } else {
            input["variants"].clone()
        };
        let l = load(&variant, &json!([input["setting"]]), &files);
        assert!(l.problems.is_empty(), "case {id}: {:?}", l.problems);
        assert_eq!(
            floats(&setting_json(&l.settings[0])),
            floats(&input["setting"]),
            "case {id}: setting reloaded"
        );
        let got = look::read_value(
            &l.settings[0],
            &l.variants,
            input["text"].as_str().expect("text"),
        );
        assert_eq!(
            floats(&json!({ "value": got.as_ref().map(value_json) })),
            floats(&c["expect"]["ok"]),
            "case {id}"
        );
        // A value read back from its text form is the same value.
        if let Some(v) = &got {
            assert_eq!(
                look::read_value(&l.settings[0], &l.variants, &look::text_form(v)).as_ref(),
                Some(v),
                "case {id}: text form"
            );
        }
    }
}
