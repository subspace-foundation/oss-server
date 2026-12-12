//! The game HUD codec (spec page `game-hud` 0.3.0) against the spec's
//! vectors.

use oss_server::lua::hud::{
    self, Attitude, Choice, Clock, Dialog, DialogOption, Goal, Hit, HitKind, HudError, Loot,
    LootKind, LootRow, Marker, MarkerKind, Message, Motion, Phase, Pick, Progress, Quest,
    QuestTimer, Reason, Shape, State, Style, Telegraph, Track, Unit, UnitMarker, unit_flags,
};
use serde_json::{Value, json};

const MESSAGES: &str = include_str!("vectors/extensions/game-hud/messages.json");
const MARKERS: &str = include_str!("vectors/extensions/game-hud/markers.json");
const NPC: &str = include_str!("vectors/extensions/game-hud/npc.json");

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
const STYLES: [(Style, &str); 5] = [
    (Style::Info, "info"),
    (Style::Win, "win"),
    (Style::Alert, "alert"),
    (Style::Boss, "boss"),
    (Style::Quest, "quest"),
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
        m => npc_to_json(m),
    }
}

fn s(b: &[u8]) -> Value {
    Value::from(String::from_utf8(b.to_vec()).expect("utf-8"))
}

fn opt_s(b: Option<&Vec<u8>>) -> Value {
    b.map_or(Value::Null, |b| s(b))
}

/// A 0.3.0 message as the spec's operations show it.
fn npc_to_json(m: &Message) -> Value {
    match m {
        Message::Unit { id, unit: None } => json!({ "msg": "unit", "id": id, "op": "remove" }),
        Message::Unit { id, unit: Some(u) } => json!({
            "msg": "unit", "id": id, "op": "set", "pid": opt(u.pid), "x": u.x, "y": u.y,
            "prominence": u.prominence, "attitude": u.attitude.name(), "level": u.level,
            "marker": u.marker.name(),
            "flags": unit_flags::NAMES.iter().enumerate().filter(|(i, _)| u.flags & (1 << i) != 0)
                .map(|(_, n)| *n).collect::<Vec<_>>(),
            "hp": u.hp, "hp_max": u.hp_max, "phase": u.phase, "phases": u.phases,
            "enrage_s": opt(u.enrage_s), "notches": u.notches, "name": s(&u.name), "title": s(&u.title),
        }),
        Message::Hit(h) => json!({
            "msg": "hit", "unit": h.unit, "part": h.part, "kind": h.kind.name(),
            "amount": h.amount, "x": h.x, "y": h.y,
        }),
        Message::Telegraph {
            id,
            telegraph: None,
        } => {
            json!({ "msg": "telegraph", "id": id, "shape": "cancel" })
        }
        Message::Telegraph {
            id,
            telegraph: Some(t),
        } => json!({
            "msg": "telegraph", "id": id, "shape": t.shape.name(), "safe": t.safe,
            "unit": opt(t.unit), "x": t.x, "y": t.y, "rotation": t.rotation, "size": t.size,
            "size2": t.size2, "ms": t.ms, "hold_ms": t.hold_ms,
        }),
        Message::Progress(p) => json!({
            "msg": "progress", "track": s(&p.track), "level": p.level, "xp": p.xp,
            "xp_next": p.xp_next, "gain": p.gain, "reason": p.reason.name(), "level_up": p.level_up,
        }),
        Message::Loot(l) => json!({
            "msg": "loot", "unit": opt(l.unit), "share": l.share, "name": s(&l.name),
            "rows": l.rows.iter().map(|r| json!({
                "kind": r.kind.name(), "amount": r.amount, "item": opt_s(r.item.as_ref()),
                "roll": r.roll.map_or(Value::Null, |x| x.0.into()),
                "need": r.roll.map_or(Value::Null, |x| x.1.into()),
                "won": r.won,
            })).collect::<Vec<_>>(),
        }),
        Message::Dialog { unit, dialog: None } => {
            json!({ "msg": "dialog", "unit": unit, "op": "close" })
        }
        Message::Dialog {
            unit,
            dialog: Some(d),
        } => json!({
            "msg": "dialog", "unit": unit, "node": d.node, "text": s(&d.text),
            "options": d.options.iter().map(|o| json!({
                "text": s(&o.text), "enabled": o.enabled, "reason": opt_s(o.reason.as_ref()),
            })).collect::<Vec<_>>(),
        }),
        Message::Pick(p) => match p.choice {
            Choice::Open => json!({ "msg": "dialog_pick", "unit": p.unit, "action": "open" }),
            Choice::Close => json!({
                "msg": "dialog_pick", "unit": p.unit, "node": opt(p.node), "action": "close",
            }),
            Choice::Option(o) => json!({
                "msg": "dialog_pick", "unit": p.unit, "node": opt(p.node), "action": "pick", "option": o,
            }),
        },
        Message::Quest(None) => json!({ "msg": "quest", "op": "clear" }),
        Message::Quest(Some(q)) => json!({
            "msg": "quest", "op": "set", "name": s(&q.name), "stage": s(&q.stage),
            "goals": q.goals.iter().map(|g| json!({
                "text": opt_s(g.text.as_ref()), "done": g.done, "hidden": g.hidden,
                "optional": g.optional,
                "count": g.count.map_or(Value::Null, |c| c.0.into()),
                "of": g.count.map_or(Value::Null, |c| c.1.into()),
            })).collect::<Vec<_>>(),
            "timers": q.timers.iter().map(|t| json!({
                "ms": t.ms, "running": t.running, "up": t.up, "label": s(&t.label),
            })).collect::<Vec<_>>(),
        }),
        Message::Title { pid, title } => json!({
            "msg": "title", "pid": pid, "title": opt_s(title.as_ref()),
        }),
        _ => unreachable!("earlier messages are shown above"),
    }
}

/// A number that must fit `T`, else the message is malformed.
fn num<T: TryFrom<u64>>(v: &Value) -> Result<T, HudError> {
    T::try_from(v.as_u64().ok_or(HudError::Malformed)?).map_err(|_| HudError::Malformed)
}

/// A field that is `null` for none, else a number that must fit and not
/// be the "none" value itself.
fn none_or(v: &Value) -> Result<Option<u16>, HudError> {
    if v.is_null() {
        return Ok(None);
    }
    let n: u16 = num(v)?;
    if n == hud::NONE {
        return Err(HudError::Malformed);
    }
    Ok(Some(n))
}

fn bytes(v: &Value) -> Result<Vec<u8>, HudError> {
    Ok(v.as_str().ok_or(HudError::Malformed)?.as_bytes().to_vec())
}

/// A text that is `null` for none; an empty string is refused, since it
/// wouldn't decode back to itself.
fn opt_bytes(v: &Value) -> Result<Option<Vec<u8>>, HudError> {
    if v.is_null() {
        return Ok(None);
    }
    let b = bytes(v)?;
    if b.is_empty() {
        return Err(HudError::Malformed);
    }
    Ok(Some(b))
}

fn named<T: Copy>(v: &Value, parse: fn(&str) -> Option<T>) -> Result<T, HudError> {
    parse(v.as_str().ok_or(HudError::Malformed)?).ok_or(HudError::Malformed)
}

fn list(v: &Value) -> Result<&Vec<Value>, HudError> {
    v.as_array().ok_or(HudError::Malformed)
}

fn flag(v: &Value) -> Result<bool, HudError> {
    v.as_bool().ok_or(HudError::Malformed)
}

/// The 0.3.0 message a vector encodes.
fn npc_from_json(v: &Value) -> Result<Message, HudError> {
    Ok(match v["msg"].as_str().expect("msg") {
        "unit" if v["op"] == "remove" => Message::Unit {
            id: num(&v["id"])?,
            unit: None,
        },
        "unit" => {
            // flags in the table's order, each known
            let mut flags = 0u8;
            let mut last = None;
            for f in list(&v["flags"])? {
                let i = unit_flags::NAMES
                    .iter()
                    .position(|n| *n == f)
                    .ok_or(HudError::Malformed)?;
                if last.is_some_and(|l| l >= i) {
                    return Err(HudError::Malformed);
                }
                last = Some(i);
                flags |= 1 << i;
            }
            Message::Unit {
                id: num(&v["id"])?,
                unit: Some(Unit {
                    pid: none_or(&v["pid"])?,
                    x: num(&v["x"])?,
                    y: num(&v["y"])?,
                    prominence: num(&v["prominence"])?,
                    attitude: named(&v["attitude"], Attitude::parse)?,
                    level: num(&v["level"])?,
                    marker: named(&v["marker"], UnitMarker::parse)?,
                    flags,
                    hp: num(&v["hp"])?,
                    hp_max: num(&v["hp_max"])?,
                    phase: num(&v["phase"])?,
                    phases: num(&v["phases"])?,
                    enrage_s: none_or(&v["enrage_s"])?,
                    notches: list(&v["notches"])?
                        .iter()
                        .map(num)
                        .collect::<Result<_, _>>()?,
                    name: bytes(&v["name"])?,
                    title: bytes(&v["title"])?,
                }),
            }
        }
        "hit" => Message::Hit(Hit {
            unit: num(&v["unit"])?,
            part: num(&v["part"])?,
            kind: named(&v["kind"], HitKind::parse)?,
            amount: num(&v["amount"])?,
            x: num(&v["x"])?,
            y: num(&v["y"])?,
        }),
        "telegraph" if v["shape"] == "cancel" => Message::Telegraph {
            id: num(&v["id"])?,
            telegraph: None,
        },
        "telegraph" => Message::Telegraph {
            id: num(&v["id"])?,
            telegraph: Some(Telegraph {
                shape: named(&v["shape"], Shape::parse)?,
                safe: flag(&v["safe"])?,
                unit: none_or(&v["unit"])?,
                x: num(&v["x"])?,
                y: num(&v["y"])?,
                rotation: num(&v["rotation"])?,
                size: num(&v["size"])?,
                size2: num(&v["size2"])?,
                ms: num(&v["ms"])?,
                hold_ms: num(&v["hold_ms"])?,
            }),
        },
        "progress" => Message::Progress(Progress {
            track: bytes(&v["track"])?,
            level: num(&v["level"])?,
            xp: num(&v["xp"])?,
            xp_next: num(&v["xp_next"])?,
            gain: num(&v["gain"])?,
            reason: named(&v["reason"], Reason::parse)?,
            level_up: flag(&v["level_up"])?,
        }),
        "loot" => Message::Loot(Loot {
            unit: none_or(&v["unit"])?,
            share: num(&v["share"])?,
            name: bytes(&v["name"])?,
            rows: list(&v["rows"])?
                .iter()
                .map(|r| {
                    let roll = match (r["roll"].is_null(), r["need"].is_null()) {
                        (true, true) => None,
                        (false, false) => Some((num(&r["roll"])?, num(&r["need"])?)),
                        _ => return Err(HudError::Malformed),
                    };
                    Ok(LootRow {
                        kind: named(&r["kind"], LootKind::parse)?,
                        amount: num(&r["amount"])?,
                        item: opt_bytes(&r["item"])?,
                        roll,
                        won: flag(&r["won"])?,
                    })
                })
                .collect::<Result<_, _>>()?,
        }),
        "dialog" if v["op"] == "close" => Message::Dialog {
            unit: num(&v["unit"])?,
            dialog: None,
        },
        "dialog" => Message::Dialog {
            unit: num(&v["unit"])?,
            dialog: Some(Dialog {
                node: num(&v["node"])?,
                text: bytes(&v["text"])?,
                options: list(&v["options"])?
                    .iter()
                    .map(|o| {
                        Ok(DialogOption {
                            text: bytes(&o["text"])?,
                            enabled: flag(&o["enabled"])?,
                            reason: opt_bytes(&o["reason"])?,
                        })
                    })
                    .collect::<Result<_, _>>()?,
            }),
        },
        "dialog_pick" => {
            let choice = match v["action"].as_str() {
                Some("open") => Choice::Open,
                Some("close") => Choice::Close,
                Some("pick") => Choice::Option(num(&v["option"])?),
                _ => return Err(HudError::Malformed),
            };
            Message::Pick(Pick {
                unit: num(&v["unit"])?,
                node: none_or(&v["node"])?,
                choice,
            })
        }
        "quest" if v["op"] == "clear" => Message::Quest(None),
        "quest" => Message::Quest(Some(Quest {
            name: bytes(&v["name"])?,
            stage: bytes(&v["stage"])?,
            goals: list(&v["goals"])?
                .iter()
                .map(|g| {
                    let count = match (g["count"].is_null(), g["of"].is_null()) {
                        (true, true) => None,
                        (false, false) => Some((num(&g["count"])?, num(&g["of"])?)),
                        _ => return Err(HudError::Malformed),
                    };
                    Ok(Goal {
                        text: opt_bytes(&g["text"])?,
                        done: flag(&g["done"])?,
                        hidden: flag(&g["hidden"])?,
                        optional: flag(&g["optional"])?,
                        count,
                    })
                })
                .collect::<Result<_, _>>()?,
            timers: list(&v["timers"])?
                .iter()
                .map(|t| {
                    Ok(QuestTimer {
                        ms: num(&t["ms"])?,
                        running: flag(&t["running"])?,
                        up: flag(&t["up"])?,
                        label: bytes(&t["label"])?,
                    })
                })
                .collect::<Result<_, _>>()?,
        })),
        "title" => Message::Title {
            pid: num(&v["pid"])?,
            title: opt_bytes(&v["title"])?,
        },
        m => panic!("unknown msg {m}"),
    })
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
            style: STYLES
                .iter()
                .find(|s| s.1 == v["style"])
                .ok_or(HudError::Malformed)?
                .0,
            freq: freq(&v["freq"]),
            ms: v["ms"].as_u64().expect("ms") as u16,
            text: v["text"].as_str().expect("text").as_bytes().to_vec(),
        },
        "point" => Message::Point {
            freq: freq(&v["freq"]).expect("freq"),
            delta: v["delta"].as_i64().expect("delta") as i16,
            pid: freq(&v["pid"]),
        },
        _ => npc_from_json(v)?,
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
    check(MARKERS, 44);
}

#[test]
fn game_hud_npc() {
    check(NPC, 192);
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
