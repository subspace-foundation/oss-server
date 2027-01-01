//! The `lua-server-api` conformance vectors (the `run` operation with the
//! `server` profile), and the `lua-sandbox` vectors (the `common` profile)
//! under the server profile, run against `oss_server::lua`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use oss_sandbox::{Limits, Value};
use oss_server::lua::api::{
    BallView, FlagView, Level, NpcAct, Out, PlayerInfo, RecordRole, Shared, Standing, Target,
};
use oss_server::lua::engine::{Engine, Step, chat_kind};
use oss_server::lua::grants::{GrantItem, GrantView};
use oss_server::lua::ledger::{Access, Book, Cap, Purse};
use oss_server::lua::map::Region;
use oss_server::lua::matchmaking::{MatchStart, MmEvent};
use oss_server::lua::npc::{
    self, AtOnce, LootRoll, LootRoller, NpcInfo, NpcView, RollRefused, RpgPlayer,
};
use oss_server::lua::settings::{self, SettingsError};
use serde_json::{Value as Json, json};

const API: &str = include_str!("vectors/extensions/lua-server-api/api.json");
const STAFF_LEVELS: &str = include_str!("vectors/extensions/lua-server-api/staff-levels.json");
const GAME_EVENTS: &str = include_str!("vectors/extensions/lua-server-api/game-events.json");
const GAME_MODES: &str = include_str!("vectors/extensions/lua-server-api/game-modes.json");
const API_0_4: &str = include_str!("vectors/extensions/lua-server-api/api-0-4.json");
const API_0_5: &str = include_str!("vectors/extensions/lua-server-api/api-0-5.json");
const API_0_6: &str = include_str!("vectors/extensions/lua-server-api/api-0-6.json");
const API_0_7: &str = include_str!("vectors/extensions/lua-server-api/api-0-7.json");
const SETTINGS: &str = include_str!("vectors/extensions/lua-server-api/settings.json");
const MATCHMAKING: &str = include_str!("vectors/extensions/lua-server-api/matchmaking.json");
/// Copied unchanged from subspace-extensions at commit
/// `cd73289d385b557ccd316e006d39bc3e75300acd` (lua-server-api 0.11.1).
const GRANTS: &str = include_str!("vectors/extensions/lua-server-api/grants.json");
const GRANTS_FAILED: &str = include_str!("vectors/extensions/lua-server-api/grants-failed.json");
/// Copied unchanged from subspace-extensions at commit
/// `2cdd6eece1024ab245f1a47ed4fc309f76b97ec0` (lua-server-api 0.17.1).
const NPC: &str = include_str!("vectors/extensions/lua-server-api/npc.json");
const SANDBOX: [(&str, &str, usize); 5] = [
    (
        "globals",
        include_str!("vectors/extensions/lua-sandbox/globals.json"),
        42,
    ),
    (
        "language",
        include_str!("vectors/extensions/lua-sandbox/language.json"),
        25,
    ),
    (
        "lifecycle",
        include_str!("vectors/extensions/lua-sandbox/lifecycle.json"),
        27,
    ),
    (
        "limits",
        include_str!("vectors/extensions/lua-sandbox/limits.json"),
        44,
    ),
    (
        "require",
        include_str!("vectors/extensions/lua-sandbox/require.json"),
        13,
    ),
];

/// Host time only: the wall-clock backstop (SHOULDs on the real clock) is
/// off. The instruction budgets stay on.
fn limits() -> Limits {
    Limits {
        wall_per_second: None,
        call_time: None,
        ..Limits::default()
    }
}

fn hex_decode(h: &str) -> Vec<u8> {
    (0..h.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap())
        .collect()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn to_value(j: &Json) -> Value {
    match j {
        Json::Null => Value::Nil,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => Value::Number(n.as_f64().unwrap()),
        Json::String(s) => Value::str(s),
        Json::Array(a) => Value::Array(a.iter().map(to_value).collect()),
        Json::Object(o) => {
            if let Some(Json::String(h)) = o.get("bytes_hex") {
                return Value::String(hex_decode(h));
            }
            Value::Object(o.iter().map(|(k, v)| (k.clone(), to_value(v))).collect())
        }
    }
}

fn to_json(v: &Value) -> Json {
    match v {
        Value::Nil => Json::Null,
        Value::Bool(b) => json!(b),
        Value::Number(n) => json!(n),
        Value::String(s) => json!(String::from_utf8_lossy(s)),
        Value::Array(a) => Json::Array(a.iter().map(to_json).collect()),
        Value::Object(o) => Json::Object(o.iter().map(|(k, v)| (k.clone(), to_json(v))).collect()),
    }
}

fn out_json(o: &Out) -> Json {
    match o {
        Out::Print(l) => json!({ "print": l }),
        Out::Send { to, payload } => {
            let to = match to {
                Target::Player(p) => json!(p),
                Target::Arena => json!("arena"),
            };
            json!({ "send": { "to": to, "payload_hex": hex(payload) } })
        }
        Out::SendLarge { to, payload } => {
            use sha2::Digest;
            let to = match to {
                Target::Player(p) => json!(p),
                Target::Arena => json!("arena"),
            };
            json!({ "send_large": {
                "to": to, "len": payload.len(), "sha256_hex": hex(&sha2::Sha256::digest(payload)),
            } })
        }
        Out::Message { to, text } => json!({ "message": { "to": to, "text": text } }),
        Out::ArenaMessage { text, sound: 0 } => json!({ "arena_message": text }),
        Out::ArenaMessage { text, sound } => {
            json!({ "arena_message": { "text": text, "sound": sound } })
        }
        Out::SettingWarning { key, problem } => {
            json!({ "setting_warning": { "key": key, "problem": problem } })
        }
        Out::HandlerError(c) => json!({ "handler_error": c.as_str() }),
        Out::SetFreq { pid, freq } => json!({ "set_freq": { "pid": pid, "freq": freq } }),
        Out::SetShip { pid, ship } => json!({ "set_ship": { "pid": pid, "ship": ship } }),
        Out::Warp { pid, x, y } => json!({ "warp": { "pid": pid, "x": x, "y": y } }),
        Out::Reset(pid) => json!({ "reset": pid }),
        Out::Prize {
            to,
            prize,
            count,
            freq,
        } => {
            let to = to.map_or(json!("arena"), |p| json!(p));
            json!({ "prize": { "to": to, "prize": prize, "count": count, "freq": freq } })
        }
        Out::Score { pid, points } => json!({ "score": { "pid": pid, "points": points } }),
        Out::FlagsTake(n) => json!({ "flags_take": n }),
        Out::FlagPlace { id, x, y, freq } => {
            json!({ "flag_place": { "id": id, "x": x, "y": y, "freq": freq } })
        }
        Out::FlagGive { id, pid } => json!({ "flag_give": { "id": id, "pid": pid } }),
        Out::FlagRemove(id) => json!({ "flag_remove": id }),
        Out::BallPlace { id, x, y } => json!({ "ball_place": { "id": id, "x": x, "y": y } }),
        Out::CommandAdd(name) => json!({ "command_add": name }),
        Out::CommandDenied { to, name } => json!({ "command_denied": { "to": to, "name": name } }),
        Out::Hud(payload) | Out::HudMark { payload, .. } => json!({ "hud": hex(payload) }),
        Out::HudState(state) => json!({ "hud": hex(&state.encode()) }),
        Out::MmScore { id, freq, score } => {
            json!({ "mm_score": { "id": id, "freq": freq, "score": score } })
        }
        Out::MmLives { id, pid, lives } => {
            json!({ "mm_lives": { "id": id, "pid": pid, "lives": lives } })
        }
        Out::MmEnd {
            id,
            winner,
            reason,
            rated,
        } => json!({ "mm_end": { "id": id, "winner": winner, "reason": reason, "rated": rated } }),
        Out::Wallet {
            pid,
            money,
            exp,
            reason,
            notice,
            txn,
        } => {
            let mut w = json!({
                "pid": pid, "money": money, "exp": exp, "reason": reason,
                "notice": notice.as_ref().map(|n| json!({ "kind": n.kind, "text": n.text })),
            });
            if let Some(t) = txn {
                w["txn"] = json!(t);
            }
            json!({ "wallet": w })
        }
        Out::Item {
            pid,
            key,
            ship,
            delta,
            count,
            reason,
            txn,
        } => {
            let mut i = json!({
                "pid": pid, "key": key, "ship": ship, "delta": delta, "count": count, "reason": reason,
            });
            if let Some(t) = txn {
                i["txn"] = json!(t);
            }
            json!({ "item": i })
        }
        Out::GrantGive {
            pid,
            kind,
            item,
            reason,
            ..
        } => json!({ "grant_give": { "pid": pid, "kind": kind, "item": item, "reason": reason } }),
        Out::GrantTake {
            pid,
            kind,
            item,
            reason,
            ..
        } => json!({ "grant_take": { "pid": pid, "kind": kind, "item": item, "reason": reason } }),
        Out::NpcSpawn {
            handle,
            id,
            pid,
            x,
            y,
            params,
            group,
        } => {
            let params: serde_json::Map<String, Json> =
                params.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
            json!({ "npc_spawn": { "handle": handle, "id": id, "pid": pid, "x": x, "y": y,
                "params": params, "group": group } })
        }
        Out::NpcSpawner {
            number,
            id,
            region,
            max_alive,
            respawn_s,
            group_size,
            params,
        } => {
            let params: serde_json::Map<String, Json> =
                params.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
            json!({ "spawner": { "number": number, "id": id, "region": region,
                "max_alive": max_alive, "respawn_s": respawn_s, "group_size": group_size,
                "params": params } })
        }
        Out::NpcSpawnerStop { number } => json!({ "spawner_stop": number }),
        Out::NpcAction { handle, act, .. } => {
            let mut m = serde_json::Map::new();
            m.insert("handle".into(), json!(handle));
            match act {
                NpcAct::Signal(name) => {
                    m.insert("do".into(), json!("signal"));
                    m.insert("name".into(), json!(name));
                }
                NpcAct::Heal(amount) => {
                    m.insert("do".into(), json!("heal"));
                    m.insert("amount".into(), json!(amount));
                }
                NpcAct::Despawn => {
                    m.insert("do".into(), json!("despawn"));
                }
                NpcAct::SetState(state) => {
                    m.insert("do".into(), json!("set_state"));
                    m.insert("state".into(), json!(state));
                }
                NpcAct::Say(text) => {
                    m.insert("do".into(), json!("say"));
                    m.insert("text".into(), json!(text));
                }
                NpcAct::UseSkill { skill, pid } => {
                    m.insert("do".into(), json!("use_skill"));
                    m.insert("skill".into(), json!(skill));
                    m.insert("pid".into(), json!(pid));
                }
                NpcAct::MoveTo { x, y } => {
                    m.insert("do".into(), json!("move_to"));
                    m.insert("x".into(), json!(x));
                    m.insert("y".into(), json!(y));
                }
                NpcAct::SetEncounterOpen(open) => {
                    m.insert("do".into(), json!("set_encounter_open"));
                    m.insert("open".into(), json!(open));
                }
                NpcAct::Damage { amount, pid } => {
                    m.insert("do".into(), json!("damage"));
                    m.insert("amount".into(), json!(amount));
                    m.insert("pid".into(), json!(pid));
                }
            }
            json!({ "npc_action": m })
        }
        Out::NpcLoot {
            pid, table, row, ..
        } => json!({ "loot": {
            "pid": pid,
            "table": table,
            "kind": row.kind,
            "amount": row.amount,
            "item": row.item,
            "roll": row.roll,
            "need": row.need,
            "won": row.won,
        } }),
        Out::RpgGrant {
            pid,
            xp,
            reason,
            total,
        } => json!({ "rpg_grant": { "pid": pid, "xp": xp, "reason": reason, "total": total } }),
        Out::RpgFlag { pid, name, on } => {
            json!({ "rpg_flag": { "pid": pid, "name": name, "on": on } })
        }
    }
}

fn step_json(s: &Step) -> Json {
    match &s.result {
        Ok(values) => json!({
            "values": values.iter().map(to_json).collect::<Vec<_>>(),
            "effects": s.effects.iter().map(out_json).collect::<Vec<_>>(),
        }),
        Err(f) => json!({ "error": f.class.as_str() }),
    }
}

/// JSON equality with numbers compared by value.
fn same(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Number(x), Json::Number(y)) => x.as_f64() == y.as_f64(),
        (Json::Array(x), Json::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same(a, b))
        }
        (Json::Object(x), Json::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
        }
        _ => a == b,
    }
}

fn opt_u16(j: &Json) -> Option<u16> {
    j.as_u64().map(|n| n as u16)
}

fn player(j: &Json) -> PlayerInfo {
    PlayerInfo {
        pid: j["pid"].as_u64().unwrap() as u16,
        name: j["name"].as_str().unwrap().to_owned(),
        ship: j["ship"].as_u64().unwrap() as u8,
        freq: j["freq"].as_u64().unwrap() as u16,
        x: opt_u16(&j["x"]).unwrap_or(0),
        y: opt_u16(&j["y"]).unwrap_or(0),
        alive: j["alive"].as_bool().unwrap_or(true),
        flags: opt_u16(&j["flags"]).unwrap_or(0),
        points: j["points"].as_i64().unwrap_or(0),
        bot: j["bot"].as_bool().unwrap_or(false),
        npc: None,
    }
}

/// A step's argument; a player table (one with a `pid`) reaches the module
/// as the host builds it, so `bot` defaults to false (0.6.0).
fn arg(j: &Json) -> Value {
    if j.get("pid").is_some() && j.get("name").is_some() {
        player(j).value()
    } else {
        to_value(j)
    }
}

/// The test host's staff (0.12.0, `record_arena` 0.13.0): `host.groups` and each player's
/// `group`, `arena_group` and `record`, and `host.owner_script`.
fn staff(host: &Json, s: &mut Shared) {
    let groups = host["groups"].as_object().cloned().unwrap_or_default();
    // 0.13.0: the record counts when it names the arena or its base name
    let arena = host["arena"].as_str().unwrap_or("test");
    let record_arena = host["record_arena"].as_str().unwrap_or(arena);
    let record_counts = record_arena == arena || record_arena == oss_server::arena::basename(arena);
    for p in host["players"].as_array().into_iter().flatten() {
        let record = match p["record"].as_str() {
            Some("owner") => Some(RecordRole::Owner),
            Some("comod") => Some(RecordRole::Comod),
            Some(other) => panic!("record {other}"),
            None => None,
        }
        .filter(|_| record_counts);
        // since 0.12.1 `host.staff` may give the arena group instead, by
        // the entry for the arena's base name
        let pid = p["pid"].as_u64().unwrap().to_string();
        let base = oss_server::arena::basename(arena);
        let from_staff = host["staff"][base.as_str()][pid.as_str()].as_str();
        let standing = Standing::new(
            p["group"].as_str().unwrap_or("default"),
            p["arena_group"].as_str().or(from_staff),
            record,
        );
        s.staff
            .players
            .insert(p["pid"].as_u64().unwrap() as u16, standing);
    }
    let levels: BTreeMap<String, Level> = groups
        .iter()
        .filter_map(|(g, d)| Some((g.clone(), Level::parse(d["level"].as_str()?)?)))
        .collect();
    s.staff.level_of = Some(Rc::new(move |g: &str| match g {
        "mod" | "arenacomod" => Level::Mod,
        "smod" | "arenaowner" => Level::Smod,
        "sysop" => Level::Sysop,
        _ => levels.get(g).copied().unwrap_or(Level::Default),
    }));
    let caps: BTreeMap<String, Vec<String>> = groups
        .iter()
        .map(|(g, d)| {
            let caps = d["caps"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c.as_str().map(str::to_owned))
                .collect();
            (g.clone(), caps)
        })
        .collect();
    s.staff.group_has = Some(Rc::new(move |g: &str, cap: &str| {
        caps.get(g).is_some_and(|c| c.iter().any(|x| x == cap))
    }));
    s.owner_script = host["owner_script"].as_bool().unwrap_or(false);
}

fn shared(host: &Json) -> Rc<RefCell<Shared>> {
    let mut s = Shared::default();
    s.players = host["players"]
        .as_array()
        .map(|a| a.iter().map(player).collect())
        .unwrap_or_default();
    staff(host, &mut s);
    s.arena = host["arena"].as_str().unwrap_or("test").to_owned();
    s.flags = host["flags"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|f| FlagView {
                    id: f["id"].as_u64().unwrap() as u16,
                    pos: opt_u16(&f["x"]).zip(opt_u16(&f["y"])),
                    freq: opt_u16(&f["freq"]),
                    carrier: opt_u16(&f["carrier"]),
                })
                .collect()
        })
        .unwrap_or_default();
    s.balls = host["balls"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|b| BallView {
                    id: b["id"].as_u64().unwrap() as u16,
                    x: opt_u16(&b["x"]).unwrap_or(0),
                    y: opt_u16(&b["y"]).unwrap_or(0),
                    carrier: opt_u16(&b["carrier"]),
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some(c) = host["config"].as_object() {
        s.config = c
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
            .collect();
    }
    s.taken_commands = host["commands"]
        .as_array()
        .map(|a| a.iter().map(|c| c.as_str().unwrap().to_owned()).collect())
        .unwrap_or_default();
    s.flags_taken = host["flags_taken"].as_bool().unwrap_or(false);
    if let Some(r) = host["regions"].as_object() {
        s.regions = Rc::new(
            r.iter()
                .map(|(name, tiles)| {
                    let mut b = oss_formats::RegionBitmap::new();
                    for t in tiles.as_array().unwrap() {
                        b.set(
                            t[0].as_u64().unwrap() as u32,
                            t[1].as_u64().unwrap() as u32,
                            true,
                        );
                    }
                    (name.clone(), Region::new(b))
                })
                .collect(),
        );
    }
    ledger(host, &mut s);
    // the test zone runs matchmaking when `host.matchmaking` is there (0.8.0)
    if let Some(m) = host["matchmaking"].as_object() {
        s.mm.granted = !m.get("withheld").and_then(Json::as_bool).unwrap_or(false);
        s.mm.taken = m
            .get("taken")
            .and_then(Json::as_array)
            .map(|a| a.iter().map(|t| t.as_str().unwrap().to_owned()).collect())
            .unwrap_or_default();
    }
    s.grants = Rc::new(RefCell::new(grant_view(host, &s.players)));
    if let Some(store) = host["store"].as_object() {
        s.store = store
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
            .collect();
    }
    Rc::new(RefCell::new(s))
}

/// The test zone's grant store (0.11.0), `host.grants`: `items` (kind → the
/// items' full names, numbered from 1 in order), `script_kinds`, and `held`
/// (pid → `<kind>:<item>`), kept under the player's name as the zone keeps
/// it. With `write_fails` (0.15.0) the store cannot write: the view keeps
/// its table in a database that has none, so every give or take that would
/// change something fails.
fn grant_view(host: &Json, players: &[PlayerInfo]) -> GrantView {
    let g = &host["grants"];
    let strings = |j: &Json| -> Vec<String> {
        j.as_array()
            .into_iter()
            .flatten()
            .map(|s| s.as_str().unwrap().to_owned())
            .collect()
    };
    let mut view = GrantView {
        script_kinds: strings(&g["script_kinds"]).into_iter().collect(),
        ..GrantView::default()
    };
    if g["write_fails"].as_bool().unwrap_or(false) {
        let db = rusqlite::Connection::open_in_memory().expect("database");
        view.db = Some(std::sync::Arc::new(std::sync::Mutex::new(db)));
    }
    for (kind, names) in g["items"].as_object().into_iter().flatten() {
        let items = strings(names)
            .into_iter()
            .zip(1..)
            .map(|(name, id)| GrantItem {
                id,
                name,
                // a bare key is matched against the banner ids
                by_key: kind == "banner",
            })
            .collect();
        view.items.insert(kind.clone(), items);
    }
    for (pid, held) in g["held"].as_object().into_iter().flatten() {
        let pid: u16 = pid.parse().unwrap();
        let name = players.iter().find(|p| p.pid == pid).unwrap().name.clone();
        for entry in strings(held) {
            let (kind, item) = entry.split_once(':').unwrap();
            let id = view.find(kind, item).unwrap().id;
            view.held
                .entry(oss_server::modules::grants::name_key(&name))
                .or_default()
                .insert((kind.to_owned(), id));
        }
    }
    view
}

/// The test ledger (0.5.0): `ledger`, `pstore` and `store_mode`.
fn ledger(host: &Json, s: &mut Shared) {
    s.module = "test".to_owned();
    s.store_none = host["store_mode"].as_str() == Some("none");
    if let Some(ps) = host["pstore"].as_object() {
        let mut p = s.pstore.borrow_mut();
        for (name, kv) in ps {
            p.data.insert(
                name.to_ascii_lowercase(),
                kv.as_object()
                    .unwrap()
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.as_bytes().to_vec(),
                            v.as_str().unwrap().as_bytes().to_vec(),
                        )
                    })
                    .collect(),
            );
        }
    }
    let l = &host["ledger"];
    if !l.is_object() {
        return;
    }
    let n = |j: &Json, d: u32| j.as_u64().map_or(d, |v| v as u32);
    s.access = l["access"].as_object().map(|a| Access {
        earn_per_player_hour: n(&a["earn_per_player_hour"], 0),
        spend_per_player_hour: n(&a["spend_per_player_hour"], 0),
        items: a["items"]
            .as_array()
            .map(|i| i.iter().map(|k| k.as_str().unwrap().to_owned()).collect())
            .unwrap_or_default(),
        items_per_player_hour: n(&a["items_per_player_hour"], 0),
    });
    let c = Cap::default();
    s.here = l["here"].as_bool().unwrap_or(true);
    s.cap = Cap {
        money: n(&l["cap"]["money"], c.money),
        exp: n(&l["cap"]["exp"], c.exp),
        items: n(&l["cap"]["items"], c.items),
    };
    let mut book = Book {
        fail: l["fail"].as_bool().unwrap_or(false),
        catalog: l["catalog"]
            .as_object()
            .map(|o| {
                o.iter()
                    .map(|(k, v)| (k.clone(), v.as_u64().unwrap() as u16))
                    .collect()
            })
            .unwrap_or_default(),
        ids: l["ids"]
            .as_object()
            .map(|o| {
                o.iter()
                    .map(|(k, v)| (k.clone(), v.as_u64().unwrap() as u16))
                    .collect()
            })
            .unwrap_or_default(),
        ..Book::default()
    };
    for (pid, w) in l["wallets"].as_object().into_iter().flatten() {
        let pid: u16 = pid.parse().unwrap();
        let Some(p) = s.players.iter().find(|p| p.pid == pid) else {
            continue;
        };
        let mut purse = Purse {
            name: p.name.to_ascii_lowercase(),
            money: w["money"].as_u64().unwrap() as u32,
            exp: w["exp"].as_u64().unwrap() as u32,
            ..Purse::default()
        };
        for (hull, items) in w["items"].as_object().into_iter().flatten() {
            let hull: usize = hull.parse().unwrap();
            for (k, c) in items.as_object().unwrap() {
                purse.hulls[hull].insert(k.clone(), c.as_u64().unwrap() as u16);
            }
        }
        book.purses.insert(pid, purse);
    }
    s.ledger = Some(Rc::new(RefCell::new(book)));
}

fn game(engine: &mut Engine, kind: &str, d: &Json, now: u64) -> Step {
    match kind {
        "kill" => engine.fire(
            "player.kill",
            &[
                arg(&d["killer"]),
                arg(&d["killed"]),
                to_value(&d["bounty"]),
                to_value(&d["flags"]),
            ],
            now,
        ),
        "chat" => match chat_kind(d["kind"].as_str().unwrap()) {
            Some(k) => engine.fire(
                "chat.message",
                &[
                    arg(&d["from"]),
                    Value::str(k),
                    to_value(&d["text"]),
                    to_value(&d["freq"]),
                ],
                now,
            ),
            None => Step {
                result: Ok(Vec::new()),
                effects: Vec::new(),
            },
        },
        "flag_touch" => engine.flag_touch(arg(&d["player"]), to_value(&d["flag"]), now),
        "flag_win" => engine.flag_win(
            d["freq"].as_u64().unwrap() as u16,
            d["points"].as_i64().unwrap(),
            now,
        ),
        "command" => engine.command(
            d["name"].as_str().unwrap(),
            arg(&d["from"]),
            d["args"].as_str().unwrap(),
            now,
        ),
        "match_start" => engine.mm_start(
            &MatchStart {
                id: d["id"].as_u64().unwrap() as u32,
                ty: d["type"].as_str().unwrap().to_owned(),
                arena: d["arena"].as_str().unwrap().to_owned(),
                time_limit: d["time_limit"].as_u64(),
                teams: d["teams"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| {
                        let players = t["players"].as_array().unwrap();
                        (
                            t["freq"].as_u64().unwrap() as u16,
                            players.iter().map(|p| p.as_u64().unwrap() as u16).collect(),
                        )
                    })
                    .collect(),
            },
            now,
        ),
        "match_cancel" => engine.mm_zone_end(id(d), None, "cancelled", now),
        k if k.starts_with("match_") => {
            let n = |key: &str| d[key].as_u64().unwrap() as u16;
            let name = |key: &str| d[key].as_str().unwrap().to_owned();
            let ev = match k {
                "match_return" => MmEvent::Return(n("pid")),
                "match_lagout" => MmEvent::Lagout(n("freq"), name("name")),
                "match_slot_open" => MmEvent::SlotOpen(n("freq"), name("name")),
                "match_sub" => MmEvent::Sub {
                    freq: n("freq"),
                    replaced: name("replaced"),
                    pid: n("pid"),
                },
                "match_tick" => MmEvent::Tick,
                "match_time_up" => MmEvent::TimeUp,
                "match_decided" => MmEvent::Decided,
                k => panic!("game step {k}"),
            };
            engine.mm_event(id(d), &ev, now)
        }
        // the engine's side of NPCs (0.10.0): `npc.on` waits for the NPC
        // module's hook tap (oss-server#561), so a step only ends the NPC
        // of a `death` or `despawn`
        "npc" => {
            let handle = d["handle"].as_u64().unwrap() as u32;
            if matches!(d["event"].as_str(), Some("death" | "despawn")) {
                let sh = engine.shared().clone();
                let view = sh.borrow().npc.clone();
                if let Some(view) = view {
                    let pid = view.borrow_mut().handle_mut(handle).and_then(|h| {
                        h.alive = false;
                        h.pid
                    });
                    sh.borrow_mut().players.retain(|p| Some(p.pid) != pid);
                }
            }
            engine.fire("npc.none", &[], now)
        }
        "level_up" => engine.fire(
            npc::LEVEL_UP,
            &[to_value(&d["pid"]), to_value(&d["level"])],
            now,
        ),
        k => panic!("game step {k}"),
    }
}

/// The ids of a test pack NPC's member `key`.
fn ids(npc: &Json, key: &str) -> BTreeSet<String> {
    npc[key]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| s.as_str().unwrap().to_owned())
        .collect()
}

/// The test zone's NPC engine (lua-server-api 0.10.0) as module `manifest`
/// sees it: `None` for a zone without one (no `npc` member), or a module
/// it doesn't admit.
fn npc_view(host: &Json, manifest: Option<&str>) -> Option<NpcView> {
    let n = host.get("npc")?;
    let fields = settings::npc_fields(manifest?).ok()?;
    if !fields.npc && fields.npcs.is_empty() || n["admitted"] == json!(false) {
        return None;
    }
    let id = settings::parse_manifest_any_api(manifest?).ok()?.id;
    let own = n["own"].as_str().map_or(id, str::to_owned);
    let usable: BTreeSet<String> = std::iter::once(own.clone()).chain(fields.npcs).collect();
    let mut view = NpcView {
        own,
        access: fields.npc_access.into_iter().collect(),
        ..NpcView::default()
    };
    let mut stats = BTreeMap::new();
    for (pack, p) in n["packs"].as_object().into_iter().flatten() {
        if !usable.contains(pack) {
            continue;
        }
        for (id, npc) in p["npcs"].as_object().into_iter().flatten() {
            let full = format!("{pack}/{id}");
            let params = npc["params"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| s.as_str().unwrap().to_owned())
                .collect();
            let name = npc["name"].as_str().unwrap_or(id).to_owned();
            let info = NpcInfo {
                name,
                params,
                states: ids(npc, "states"),
                skills: ids(npc, "skills"),
                background: ids(npc, "background"),
                encounter: npc["encounter"] == json!(true),
            };
            view.defs.insert(full.clone(), info);
            let hp = npc["hp"].as_i64().unwrap_or(0);
            let first = npc["initial"].as_str().unwrap_or_default().to_owned();
            stats.insert(full, (hp, first));
        }
        // a point `[x, y]`, or since 0.17.0 an area `{ "area": [x, y] }`
        for (place, at) in p["places"].as_object().into_iter().flatten() {
            let name = format!("{pack}/{place}");
            let at = match at.get("area") {
                Some(c) => {
                    view.areas.insert(name.clone());
                    c
                }
                None => at,
            };
            let at = (opt_u16(&at[0]).unwrap(), opt_u16(&at[1]).unwrap());
            view.places.insert(name, at);
        }
    }
    for (pid, p) in n["players"].as_object().into_iter().flatten() {
        let flags = p["flags"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| f.as_str().unwrap().to_owned())
            .collect();
        view.rpg.insert(
            pid.parse().unwrap(),
            RpgPlayer {
                xp: p["xp"].as_u64().unwrap_or(0),
                level: p["level"].as_i64().unwrap_or(1),
                flags,
            },
        );
    }
    view.usable = usable;
    if let Some(limit) = n["spawner_limit"].as_u64() {
        view.spawners.borrow_mut().limit = limit as usize;
    }
    view.at_once = Some(AtOnce {
        next_pid: 100,
        limit: n["limit"].as_u64().unwrap_or(24) as usize,
        stats,
        late: n["late_spawn"] == json!(true),
        unmade: Vec::new(),
    });
    view.roller = Some(Rc::new(TestRoller::of(n, &view.usable)));
    Some(view)
}

/// A table's drops: kind, amount, item and chance.
type Drops = Vec<(String, i64, Option<String>, i64)>;

/// The test host's loot rolls (lua-server-api 0.18.0): each pack's `loot`
/// tables, `<pack_id>/<id>` → its drops (kind, amount, item, chance), and
/// the draws `rolls` gives, taken one a drop in order: a drop is won when
/// its draw is at most its chance. `busy` answers every roll as made from
/// inside an engine call.
#[derive(Debug, Default)]
struct TestRoller {
    tables: BTreeMap<String, Drops>,
    rolls: RefCell<std::collections::VecDeque<i64>>,
    busy: bool,
}

impl TestRoller {
    fn of(n: &Json, usable: &BTreeSet<String>) -> Self {
        let mut tables = BTreeMap::new();
        for (pack, p) in n["packs"].as_object().into_iter().flatten() {
            if !usable.contains(pack) {
                continue;
            }
            for (id, drops) in p["loot"].as_object().into_iter().flatten() {
                let drops = drops
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|d| {
                        (
                            d["kind"].as_str().unwrap().to_owned(),
                            d["amount"].as_i64().unwrap(),
                            d["item"].as_str().map(str::to_owned),
                            d["chance"].as_i64().unwrap(),
                        )
                    })
                    .collect();
                tables.insert(format!("{pack}/{id}"), drops);
            }
        }
        let rolls = n["rolls"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| r.as_i64().unwrap())
            .collect();
        TestRoller {
            tables,
            rolls: RefCell::new(rolls),
            busy: n["busy"] == json!(true),
        }
    }
}

impl LootRoller for TestRoller {
    fn roll(&self, table: &str, _pid: u16) -> Result<Vec<LootRoll>, RollRefused> {
        if self.busy {
            return Err(RollRefused::Busy);
        }
        let drops = self.tables.get(table).ok_or(RollRefused::Unknown)?;
        let mut rolls = self.rolls.borrow_mut();
        Ok(drops
            .iter()
            .map(|(kind, amount, item, chance)| {
                let roll = rolls.pop_front().expect("a roll for each drop");
                LootRoll {
                    kind: kind.clone(),
                    amount: *amount,
                    item: item.clone(),
                    roll,
                    need: *chance,
                    won: roll <= *chance,
                }
            })
            .collect())
    }
}

/// With `late_spawn` (0.16.0): the last run's spawns are made, and their
/// NPCs' players join the arena, before the next step.
fn settle(engine: &Engine) {
    let sh = engine.shared().clone();
    let view = sh.borrow().npc.clone();
    let Some(view) = view else { return };
    let made = view.borrow_mut().settle();
    for (_, pid, name, id, (x, y)) in made {
        sh.borrow_mut().players.push(PlayerInfo {
            pid,
            name,
            ship: 0,
            freq: 9999,
            x,
            y,
            bot: true,
            npc: Some(id),
            ..PlayerInfo::default()
        });
    }
}

/// A match step's match id.
fn id(d: &Json) -> u32 {
    d["id"].as_u64().unwrap() as u32
}

/// Runs a `run` case; a manifest's `api` is checked against this server's
/// unless `any_api`.
fn run_api(input: &Json, any_api: bool) -> Json {
    // The sandbox's own vectors (`common`) hold for every profile.
    assert!(matches!(
        input["profile"].as_str(),
        Some("server" | "common")
    ));
    let source = match (&input["source"], &input["source_file"]) {
        (Json::String(s), _) => s.as_bytes().to_vec(),
        (_, Json::String(f)) => std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/vectors/extensions/fixtures")
                .join(f),
        )
        .unwrap(),
        _ => panic!("no source"),
    };
    let source = source.as_slice();
    let files: BTreeMap<String, Vec<u8>> = input["files"]
        .as_object()
        .map(|o| {
            o.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().as_bytes().to_vec()))
                .collect()
        })
        .unwrap_or_default();
    let text = input["host"]["manifest"].as_str();
    let manifest = text.map(if any_api {
        settings::parse_manifest_any_api
    } else {
        settings::parse_manifest
    });
    let shared = shared(&input["host"]);
    shared.borrow_mut().npc = npc_view(&input["host"], text).map(|v| Rc::new(RefCell::new(v)));
    let (mut engine, load) =
        Engine::load_with(source, files.clone(), shared, limits(), 0, manifest);
    let mut now = 0;
    let mut steps = Vec::new();
    for step in input["steps"].as_array().cloned().unwrap_or_default() {
        if let Some(t) = step["at_ms"].as_u64() {
            now = t;
        }
        settle(&engine);
        let out = if let Some(name) = step["event"].as_str() {
            let args: Vec<Value> = step["args"]
                .as_array()
                .map(|a| a.iter().map(arg).collect())
                .unwrap_or_default();
            engine.fire(name, &args, now)
        } else if let Some(name) = step["call"].as_str() {
            let args: Vec<Value> = step["args"]
                .as_array()
                .map(|a| a.iter().map(to_value).collect())
                .unwrap_or_default();
            engine.call(name, &args, now)
        } else if let Some(t) = step["advance_to_ms"].as_u64() {
            now = t;
            engine.advance_to(t)
        } else if let Some(src) = step["reload"].as_str() {
            engine.reload(src.as_bytes(), files.clone(), now)
        } else if let Some(kind) = step["game"].as_str() {
            game(&mut engine, kind, &step["data"], now)
        } else {
            panic!("unknown step {step}");
        };
        steps.push(step_json(&out));
    }
    json!({ "load": step_json(&load), "steps": steps })
}

fn parse_settings(input: &Json) -> Result<Json, SettingsError> {
    let config = input["config"]
        .as_object()
        .map(|o| {
            o.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                .collect()
        })
        .unwrap_or_default();
    let regions = input["regions"]
        .as_array()
        .map(|a| a.iter().map(|r| r.as_str().unwrap().to_owned()).collect())
        .unwrap_or_default();
    let read = settings::parse_settings(input["manifest"].as_str().unwrap(), &config, &regions)?;
    Ok(json!({
        "values": read.values.iter().map(|(k, v)| (k.clone(), to_json(v))).collect::<serde_json::Map<_, _>>(),
        "warnings": read.warnings.iter().map(|(k, p)| json!({ "key": k, "problem": p })).collect::<Vec<_>>(),
    }))
}

/// Cases that assume another API version than this server's:
/// `run-bad-manifest` names API 0.9.0 as newer than the host's, from before
/// lua-server-api 0.9.0 (owners' rectangle regions), which this server
/// implements; `api-newer-patch` takes `api = "0.13.1"` as no newer, which
/// holds for a 0.13 host. This server has 0.11.0's grants and 0.13.0's
/// staff level calls but only part of 0.10.0's NPCs, so its manifests stay
/// at API 0.9.0 (`settings::API`; `npc.json` runs with the API unchecked,
/// [`server_npc_vectors`]); [`a_newer_patch_of_this_servers_api_is_accepted`]
/// checks the same rule at that version.
const STALE_API: &[&str] = &["run-bad-manifest", "api-newer-patch"];

/// `api-newer-patch` at this server's own API: a newer patch is accepted.
#[test]
fn a_newer_patch_of_this_servers_api_is_accepted() {
    let (maj, min, patch) = settings::API;
    let manifest = format!(
        "id = \"testmode\"\nname = \"Test mode\"\nversion = \"1.2.3\"\napi = \"{maj}.{min}.{}\"\n",
        patch + 1
    );
    let got = parse_settings(&json!({ "manifest": manifest })).expect("accepted");
    assert_eq!(got, json!({ "values": {}, "warnings": [] }));
    let manifest = format!(
        "id = \"testmode\"\nname = \"Test mode\"\nversion = \"1.2.3\"\napi = \"{maj}.{}.0\"\n",
        min + 1
    );
    let err = parse_settings(&json!({ "manifest": manifest })).expect_err("newer minor");
    assert_eq!(err.code(), "bad_manifest");
}

fn check(name: &str, text: &str, count: usize) {
    check_with(name, text, count, &[], false);
}

/// [`check`], leaving out the cases `skip` names (each with the issue it
/// waits on), and with manifests' `api` unchecked when `any_api`.
fn check_with(name: &str, text: &str, count: usize, skip: &[(&str, &str)], any_api: bool) {
    let file: Json = serde_json::from_str(text).unwrap();
    let cases = file["cases"].as_array().unwrap();
    assert_eq!(cases.len(), count, "{name}: case count");
    for (id, _) in skip {
        assert!(
            cases.iter().any(|c| c["id"] == *id),
            "{name}: skipped case {id} is not in the file"
        );
    }
    let mut failures = Vec::new();
    for case in cases {
        let id = case["id"].as_str().unwrap_or_default();
        if STALE_API.contains(&id) || skip.iter().any(|(s, _)| *s == id) {
            continue;
        }
        let (got, want) = if case["op"] == "parse_settings" {
            let got = match parse_settings(&case["input"]) {
                Ok(v) => json!({ "ok": v }),
                Err(e) => json!({ "error": e.code() }),
            };
            (got, case["expect"].clone())
        } else {
            (
                run_api(&case["input"], any_api),
                case["expect"]["ok"].clone(),
            )
        };
        let want = &want;
        if !same(&got, want) {
            failures.push(format!(
                "{name}/{}\n  want {want}\n  got  {got}",
                case["id"].as_str().unwrap()
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} failing:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn server_api_vectors() {
    check("api", API, 27);
}

#[test]
fn server_game_event_vectors() {
    check("game-events", GAME_EVENTS, 6);
}

#[test]
fn server_game_mode_vectors() {
    check("game-modes", GAME_MODES, 95);
}

#[test]
fn server_api_0_4_vectors() {
    check("api-0-4", API_0_4, 57);
}

#[test]
fn server_api_0_5_vectors() {
    check("api-0-5", API_0_5, 57);
}

#[test]
fn server_api_0_6_vectors() {
    check("api-0-6", API_0_6, 8);
}

#[test]
fn server_api_0_7_vectors() {
    check("api-0-7", API_0_7, 55);
}

#[test]
fn server_matchmaking_vectors() {
    check("matchmaking", MATCHMAKING, 81);
}

#[test]
fn server_grants_vectors() {
    check("grants", GRANTS, 18);
}

/// The `npc.json` cases that wait on work after oss-server#549, each with
/// its issue: the NPC module's hook tap (callbacks, hooks, the spawn
/// queue's grants and group clears) and `quest`.
const NPC_LATER: &[(&str, &str)] = &[
    ("npc-tables", "oss-server#550: quest"),
    ("spawn-full-and-queue", "oss-server#561: the queue's grants"),
    ("group-cleared", "oss-server#561: on_group_cleared"),
    ("handle-pending", "oss-server#561: the queue's grants"),
    ("hook-death", "oss-server#561: npc.on"),
    ("hook-damaged-body", "oss-server#561: npc.on"),
    ("hook-talk-redirect", "oss-server#561: npc.on"),
    ("callback-condition", "oss-server#561: script callbacks"),
    (
        "callback-condition-fails",
        "oss-server#561: script callbacks",
    ),
    (
        "callback-condition-acts",
        "oss-server#561: script callbacks",
    ),
    (
        "callback-quest-condition",
        "oss-server#561: script callbacks",
    ),
    ("callback-behaviour", "oss-server#561: script callbacks"),
    ("callback-pattern", "oss-server#561: script callbacks"),
    ("callback-step-acts", "oss-server#561: script callbacks"),
    (
        "callback-condition-100ms",
        "oss-server#561: script callbacks",
    ),
    ("callback-limit", "oss-server#561: script callbacks"),
    ("quest-start-and-state", "oss-server#550: quest"),
    ("quest-world-signal", "oss-server#550: quest"),
    ("quest-standing", "oss-server#550: quest"),
    ("quest-standing-other-pack", "oss-server#550: quest"),
    ("quest-needs-access", "oss-server#550: quest"),
    ("quest-on", "oss-server#550: quest"),
    ("quota", "oss-server#550: quest.fire"),
];

/// A roll that finds its world busy (one made from inside an engine call)
/// is a runtime error naming the reason: no panic, no refusal, nothing paid.
#[test]
fn a_roll_that_finds_the_world_busy_is_a_runtime_error() {
    let cases: Json = serde_json::from_str(NPC).unwrap();
    let case = cases["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "roll-loot")
        .expect("the roll-loot case");
    let mut input = case["input"].clone();
    input["host"]["npc"]["busy"] = json!(true);
    input["source"] = json!(
        "local ok, e = pcall(npc.roll_loot, 'cache', { pid = 1 })\n\
         return ok, tostring(e):find('the NPC world is busy', 1, true) ~= nil"
    );
    let out = run_api(&input, true);
    assert_eq!(out["load"]["values"], json!([false, true]), "{out}");
    assert_eq!(out["load"]["effects"], json!([]), "nothing to pay: {out}");
}

/// lua-server-api 0.10.0's NPC cases this server runs. Their manifests
/// name API 0.10.0, newer than this server's (`settings::API`) until the
/// rest of 0.10.0 lands (oss-server#550 and #561), so they are
/// parsed with `settings::parse_manifest_any_api`, as a feature bundle's
/// module manifest is; the zone checks `api` when the module loads.
#[test]
fn server_npc_vectors() {
    check_with("npc", NPC, 65, NPC_LATER, true);
}

#[test]
fn server_grants_failed_vectors() {
    check("grants-failed", GRANTS_FAILED, 6);
}

#[test]
fn server_staff_level_vectors() {
    check("staff-levels", STAFF_LEVELS, 35);
}

#[test]
fn server_settings_vectors() {
    check("settings", SETTINGS, 101);
}

/// A runaway handler's requests to the zone are dropped; its prints stay.
#[test]
fn a_runaway_handler_does_nothing_in_the_zone() {
    let (mut engine, load) = Engine::load(
        b"on('player.kill', function() print('a') server.arena_message('x') while true do end end)",
        BTreeMap::new(),
        shared(&json!({})),
        limits(),
        0,
    );
    assert!(load.result.is_ok(), "{:?}", load.result);
    let step = engine.fire("player.kill", &[Value::Number(1.0), Value::Number(2.0)], 0);
    assert_eq!(
        step.effects,
        vec![
            Out::Print("a".into()),
            Out::HandlerError(oss_sandbox::ErrorClass::Budget)
        ]
    );
}

#[test]
fn sandbox_vectors_under_the_server_profile() {
    for (name, text, count) in SANDBOX {
        check(name, text, count);
    }
}
