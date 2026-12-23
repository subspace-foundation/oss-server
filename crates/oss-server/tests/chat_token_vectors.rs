//! The zone-link spec's chat-token vectors (`chat_token`,
//! `check_chat_token`, zone-link 0.26.0), vendored in
//! `vectors/extensions/zone-link/chat-token.json`.

use std::collections::{BTreeMap, HashSet};

use oss_server::modules::zonelink::chat_token;
use oss_server::modules::zonelink::proto::unhex32;
use serde_json::{Value, json};

fn cases() -> Vec<Value> {
    let v: Value =
        serde_json::from_str(include_str!("vectors/extensions/zone-link/chat-token.json"))
            .expect("json");
    assert_eq!(v["spec"], "zone-link");
    v["cases"].as_array().expect("cases").clone()
}

fn text<'a>(i: &'a Value, k: &str) -> &'a str {
    i[k].as_str().unwrap_or_else(|| panic!("{k}"))
}

#[test]
fn chat_token_vectors() {
    let cases = cases();
    assert_eq!(cases.len(), 37);
    let mut made = 0;
    let mut checked = 0;
    for c in &cases {
        let id = c["id"].as_str().unwrap_or("?");
        let i = &c["input"];
        let secret = unhex32(text(i, "secret")).expect("secret");
        let got: Result<Value, &str> = match c["op"].as_str() {
            Some("chat_token") => {
                made += 1;
                Ok(json!({"token": chat_token::make(
                    &secret,
                    text(i, "binding"),
                    text(i, "name"),
                    i["expires"].as_u64().expect("expires"),
                    text(i, "nonce"),
                )}))
            }
            Some("check_chat_token") => {
                checked += 1;
                let bindings: BTreeMap<String, String> = i["bindings"]
                    .as_object()
                    .expect("bindings")
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_str().expect("name").to_owned()))
                    .collect();
                let used: HashSet<String> = i["used"]
                    .as_array()
                    .expect("used")
                    .iter()
                    .map(|n| n.as_str().expect("nonce").to_owned())
                    .collect();
                chat_token::check(
                    &secret,
                    &bindings,
                    text(i, "name"),
                    text(i, "token"),
                    i["now"].as_u64().expect("now"),
                    i["started"].as_u64().expect("started"),
                    &used,
                )
                .map(
                    |a| json!({"binding": a.binding, "nonce": a.nonce, "keep_until": a.keep_until}),
                )
                .map_err(chat_token::TokenError::code)
            }
            other => panic!("zone-link case {id}: op {other:?}"),
        };
        match (&c["expect"]["ok"], &c["expect"]["error"]) {
            (Value::Null, Value::String(e)) => {
                assert_eq!(got.err(), Some(e.as_str()), "zone-link case {id}");
            }
            (ok, _) => assert_eq!(got.as_ref().ok(), Some(ok), "zone-link case {id}"),
        }
    }
    assert_eq!((made, checked), (4, 33));
}
