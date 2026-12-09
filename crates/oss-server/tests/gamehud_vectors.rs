//! The game HUD codec (spec page `game-hud` 0.2.0) against the spec's
//! vectors.

use oss_server::lua::hud::{
    self, Clock, HudError, Marker, MarkerKind, Message, Motion, Phase, State, Style, Track,
};
use serde_json::{Value, json};

const MESSAGES: &str = include_str!("vectors/extensions/game-hud/messages.json");
const MARKERS: &str = include_str!("vectors/extensions/game-hud/markers.json");

const KINDS: [(MarkerKind, &str); 3] = [
    (MarkerKind::Object, "object"),
    (MarkerKind::Zone, "zone"),
    (MarkerKind::Waypoint, "waypoint"),
];
const MOTIONS: [(Motion, &str); 4] = [
    (Motion::Idle, "idle"),
    (Motion::Moving, "moving"),
    (Motion::Contested, "contested"),
    (Motion::Returning, "returning"),
];

fn motion_name(m: Motion) -> &'static str {
    MOTIONS.iter().find(|x| x.0 == m).expect("motion").1
}

fn u16_of(v: &Value) -> u16 {
    u16::try_from(v.as_u64().expect("number")).unwrap_or(u16::MAX)
}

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
        Message::Marker { id, marker: None } => {
            json!({ "msg": "marker", "id": id, "kind": "remove" })
        }
        Message::Marker {
            id,
            marker: Some(m),
        } => json!({
            "msg": "marker", "id": id,
            "kind": KINDS.iter().find(|k| k.0 == m.kind).expect("kind").1,
            "freq": opt(m.freq), "x": m.x, "y": m.y, "state": motion_name(m.state), "radius": m.radius,
        }),
        Message::Track(None) => json!({ "msg": "track", "state": "none" }),
        Message::Track(Some(t)) => json!({
            "msg": "track", "progress": t.progress, "freq": opt(t.freq), "state": motion_name(t.state),
            "pushers": t.pushers, "reached": t.reached, "stops": t.stops,
        }),
    }
}

fn freq(v: &Value) -> Option<u16> {
    v.as_u64().map(|f| u16::try_from(f).expect("freq"))
}

/// The message a vector encodes; a field no message can hold (an unknown
/// state, an id past 255) is malformed.
fn from_json(v: &Value) -> Result<Message, HudError> {
    let motion = |v: &Value| {
        MOTIONS
            .iter()
            .find(|m| m.1 == v)
            .map(|m| m.0)
            .ok_or(HudError::Malformed)
    };
    Ok(match v["msg"].as_str().expect("msg") {
        "marker" => {
            let id =
                u8::try_from(v["id"].as_u64().expect("id")).map_err(|_| HudError::Malformed)?;
            if v["kind"] == "remove" {
                Message::Marker { id, marker: None }
            } else {
                Message::Marker {
                    id,
                    marker: Some(Marker {
                        kind: KINDS
                            .iter()
                            .find(|k| k.1 == v["kind"])
                            .ok_or(HudError::Malformed)?
                            .0,
                        freq: freq(&v["freq"]),
                        x: u16_of(&v["x"]),
                        y: u16_of(&v["y"]),
                        state: motion(&v["state"])?,
                        radius: u16_of(&v["radius"]),
                    }),
                }
            }
        }
        "track" if v["state"] == "none" => Message::Track(None),
        "track" => Message::Track(Some(Track {
            progress: u16_of(&v["progress"]),
            freq: freq(&v["freq"]),
            state: motion(&v["state"])?,
            pushers: u8::try_from(v["pushers"].as_u64().expect("pushers"))
                .map_err(|_| HudError::Malformed)?,
            reached: u8::try_from(v["reached"].as_u64().expect("reached"))
                .map_err(|_| HudError::Malformed)?,
            stops: v["stops"]
                .as_array()
                .expect("stops")
                .iter()
                .map(u16_of)
                .collect(),
        })),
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
    })
}

fn result<T>(r: Result<T, HudError>, ok: impl FnOnce(T) -> Value) -> Value {
    match r {
        Ok(v) => json!({ "ok": ok(v) }),
        Err(e) => json!({ "error": e.code() }),
    }
}

#[test]
fn game_hud_messages() {
    check(MESSAGES, 64);
}

#[test]
fn game_hud_markers() {
    check(MARKERS, 45);
}

fn check(file: &str, count: usize) {
    let doc: Value = serde_json::from_str(file).expect("json");
    let cases = doc["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), count);
    for c in cases {
        let got = match c["op"].as_str().expect("op") {
            "decode" => result(
                hud::decode(&unhex(c["input"]["payload_hex"].as_str().expect("hex"))),
                |m| to_json(&m),
            ),
            "encode" => result(
                from_json(&c["input"]["message"]).and_then(|m| m.encode()),
                |b| json!({ "payload_hex": hex(&b) }),
            ),
            op => panic!("unknown op {op}"),
        };
        assert_eq!(got, c["expect"], "{}", c["id"]);
    }
}
