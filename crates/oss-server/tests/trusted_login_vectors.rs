//! The zone-link spec's trusted-login vectors (`trusted_login`, zone-link
//! 0.38.0, "Token logins through a biller"), vendored in
//! `vectors/extensions/zone-link/trusted-login.json`, run against
//! [`billing_ssc::trusted_login`], which builds every user login the zone
//! sends its biller.

use oss_proto::billing::{ServerToBiller, UserLogin};
use oss_proto::wire::FixedStr;
use oss_server::modules::billing_ssc::{self, TRUSTED_LOGIN_MARKER};
use serde_json::{Value, json};

fn cases() -> Vec<Value> {
    let v: Value = serde_json::from_str(include_str!(
        "vectors/extensions/zone-link/trusted-login.json"
    ))
    .expect("json");
    assert_eq!(v["spec"], "zone-link");
    v["cases"].as_array().expect("cases").clone()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[test]
fn trusted_login_vectors() {
    let cases = cases();
    assert_eq!(cases.len(), 11);
    for c in &cases {
        let id = c["id"].as_str().unwrap_or("?");
        assert_eq!(c["op"], "trusted_login", "zone-link case {id}");
        let i = &c["input"];
        let login = unhex(i["login_hex"].as_str().expect("login_hex"));
        let passed = i["token_passed"].as_bool().expect("token_passed");
        let got = billing_ssc::trusted_login(&login, passed)
            .map(|b| json!({ "login_hex": hex(&b) }))
            .ok_or("malformed");
        match (&c["expect"]["ok"], &c["expect"]["error"]) {
            (Value::Null, Value::String(e)) => {
                assert_eq!(got.err(), Some(e.as_str()), "zone-link case {id}");
            }
            (ok, _) => assert_eq!(got.as_ref().ok(), Some(ok), "zone-link case {id}"),
        }
    }
}

/// The marker's bytes are where oss-proto's `timezone_high` is: the zone
/// builds its login with oss-proto, and the biller reads the marker there.
#[test]
fn the_marker_is_oss_protos_timezone_high() {
    let login = UserLogin {
        make_new: 1,
        ip: [127, 0, 0, 1],
        name: FixedStr::new(b"kite flyer"),
        password: FixedStr::new(b"lantern-42"),
        connection_id: 7,
        machine_id: 0x1234_abcd,
        timezone: -300,
        timezone_high: 0xFFFF,
        unknown: 0,
        sysop: 0,
        client_version: 134,
        extra: Vec::new(),
    };
    let bytes = ServerToBiller::UserLogin(login).to_bytes();
    let sent = billing_ssc::trusted_login(&bytes, true).expect("a user login");
    match ServerToBiller::decode(&sent).expect("decodes") {
        ServerToBiller::UserLogin(l) => {
            assert_eq!(l.timezone_high, TRUSTED_LOGIN_MARKER);
            assert_eq!(l.timezone, -300);
            assert_eq!(l.make_new, 0);
            assert!(l.password.as_bytes().is_empty());
            assert_eq!(l.name.as_bytes(), b"kite flyer");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(oss_biller::TRUSTED_LOGIN_MARKER, TRUSTED_LOGIN_MARKER);
}
