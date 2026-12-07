//! The game HUD codec (spec page `game-hud` 0.1.0) against the spec's
//! vectors.

use oss_server::lua::hud::{self, Clock, HudError, Message, Phase, State, Style};
use serde_json::{Value, json};

const MESSAGES: &str = include_str!("vectors/extensions/game-hud/messages.json");

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

const PHASES: [(Phase, &str); 4] = [
    (Phase::None, "none"),
    (Phase::Warmup, "warmup"),
    (Phase::Playing, "playing"),
    (Phase::Over, "over"),
];
const STYLES: [(Style, &str); 3] = [
    (Style::Info, "info"),
    (Style::Win, "win"),
    (Style::Alert, "alert"),
];

fn opt(v: Option<u16>) -> Value {
    v.map_or(Value::Null, Value::from)
}

fn to_json(m: &Message) -> Value {
    match m {
        Message::State(s) => json!({
            "msg": "state",
            "phase": PHASES.iter().find(|p| p.0 == s.phase).expect("phase").1,
            "round": s.round,
            "timer": s.clock.map_or(Value::Null, |c| json!({ "ms": c.ms, "running": c.running, "up": c.up })),
            "objective": String::from_utf8(s.objective.clone()).expect("utf-8"),
            "scores": s.scores.iter().map(|&(freq, score)| json!({ "freq": freq, "score": score })).collect::<Vec<_>>(),
        }),
        Message::Banner {
            style,
            freq,
            ms,
            text,
        } => json!({
            "msg": "banner",
            "style": STYLES.iter().find(|s| s.0 == *style).expect("style").1,
            "freq": opt(*freq),
            "ms": ms,
            "text": String::from_utf8(text.clone()).expect("utf-8"),
        }),
        Message::Point { freq, delta, pid } => json!({
            "msg": "point", "freq": freq, "delta": delta, "pid": opt(*pid),
        }),
    }
}

fn freq(v: &Value) -> Option<u16> {
    v.as_u64().map(|f| u16::try_from(f).expect("freq"))
}

fn from_json(v: &Value) -> Message {
    match v["msg"].as_str().expect("msg") {
        "state" => Message::State(State {
            phase: PHASES.iter().find(|p| p.1 == v["phase"]).expect("phase").0,
            round: v["round"].as_u64().expect("round") as u16,
            clock: (!v["timer"].is_null()).then(|| Clock {
                ms: v["timer"]["ms"].as_u64().expect("ms") as u32,
                running: v["timer"]["running"].as_bool().expect("running"),
                up: v["timer"]["up"].as_bool().expect("up"),
            }),
            objective: v["objective"]
                .as_str()
                .expect("objective")
                .as_bytes()
                .to_vec(),
            scores: v["scores"]
                .as_array()
                .expect("scores")
                .iter()
                .map(|r| {
                    (
                        freq(&r["freq"]).expect("freq"),
                        r["score"].as_i64().expect("score") as i32,
                    )
                })
                .collect(),
        }),
        "banner" => Message::Banner {
            style: STYLES.iter().find(|s| s.1 == v["style"]).expect("style").0,
            freq: freq(&v["freq"]),
            ms: v["ms"].as_u64().expect("ms") as u16,
            text: v["text"].as_str().expect("text").as_bytes().to_vec(),
        },
        "point" => Message::Point {
            freq: freq(&v["freq"]).expect("freq"),
            delta: v["delta"].as_i64().expect("delta") as i16,
            pid: freq(&v["pid"]),
        },
        m => panic!("unknown msg {m}"),
    }
}

fn result<T>(r: Result<T, HudError>, ok: impl FnOnce(T) -> Value) -> Value {
    match r {
        Ok(v) => json!({ "ok": ok(v) }),
        Err(e) => json!({ "error": e.code() }),
    }
}

#[test]
fn game_hud_messages() {
    let doc: Value = serde_json::from_str(MESSAGES).expect("json");
    let cases = doc["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 64);
    for c in cases {
        let got = match c["op"].as_str().expect("op") {
            "decode" => result(
                hud::decode(&unhex(c["input"]["payload_hex"].as_str().expect("hex"))),
                |m| to_json(&m),
            ),
            "encode" => result(
                from_json(&c["input"]["message"]).encode(),
                |b| json!({ "payload_hex": hex(&b) }),
            ),
            op => panic!("unknown op {op}"),
        };
        assert_eq!(got, c["expect"], "{}", c["id"]);
    }
}
