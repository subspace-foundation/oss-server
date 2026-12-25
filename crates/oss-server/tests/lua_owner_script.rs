//! zone-link's owner scripts: an owner script's global table has none of
//! the globals zone-link leaves out (`require`, `timer`, `settings`,
//! `wallet`, `items`, `ledger`, `pstore`, `mm`, `npc`, `rpg`, `quest`,
//! `grants`, `server.send` and `server.send_large`), whatever the zone's
//! `[Grants] ScriptKinds` lists. A module that is not an owner script keeps
//! them. It also has zone-link's other owner-script rules: no `ext.data`,
//! only public chat, `config` by section and key, an arena's message limit
//! and sound spacing, and no points added where other arenas share them.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use oss_sandbox::{Limits, Value};
use oss_server::config::{ConfigFile, MemSource};
use oss_server::lua::api::{Out, OwnerLimits, PlayerInfo, Shared};
use oss_server::lua::engine::{Engine, Step};
use oss_server::lua::grants::{GrantItem, GrantView};
use oss_server::lua::host::points_shared;
use oss_server::runtime::ServerBuilder;

/// Every global zone-link says an owner script has not, with the members
/// of `server` it leaves out.
const ABSENT: [&str; 14] = [
    "require",
    "timer",
    "settings",
    "wallet",
    "items",
    "ledger",
    "pstore",
    "mm",
    "npc",
    "rpg",
    "quest",
    "grants",
    "server.send",
    "server.send_large",
];

/// The type of each of [`ABSENT`] as a module loaded with `owner_script`
/// sees it, with `ScriptKinds = banner` and a banner to give.
fn types(owner_script: bool) -> BTreeMap<&'static str, String> {
    let mut s = Shared::default();
    s.owner_script = owner_script;
    let mut grants = GrantView {
        script_kinds: ["banner".to_owned()].into_iter().collect(),
        ..GrantView::default()
    };
    grants.items.insert(
        "banner".to_owned(),
        vec![GrantItem {
            id: 1,
            name: "example.banners/lanternkeeper".to_owned(),
            by_key: true,
        }],
    );
    s.grants = Rc::new(RefCell::new(grants));
    let source = ABSENT
        .iter()
        .map(|g| match g.split_once('.') {
            Some((t, m)) => format!("type({t}) == 'table' and type({t}.{m}) or 'nil'"),
            None => format!("type({g})"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!("return {source}");
    let (_engine, step) = Engine::load(
        source.as_bytes(),
        BTreeMap::new(),
        Rc::new(RefCell::new(s)),
        Limits::default(),
        0,
    );
    let values = step.result.expect("the module loads");
    ABSENT
        .iter()
        .zip(values)
        .map(|(g, v)| match v {
            Value::String(t) => (*g, String::from_utf8(t).expect("utf-8")),
            other => panic!("{g}: {other:?}"),
        })
        .collect()
}

#[test]
fn an_owner_script_has_none_of_the_globals_zone_link_leaves_out() {
    let types = types(true);
    let present: Vec<_> = types.iter().filter(|(_, t)| *t != "nil").collect();
    assert!(present.is_empty(), "an owner script has {present:?}");
    assert_eq!(types["grants"], "nil");
}

/// The other globals of an owner script are there: `server` keeps what
/// zone-link lists, `store`, `on` and the sandbox's base.
#[test]
fn an_owner_script_keeps_the_rest() {
    let mut s = Shared::default();
    s.owner_script = true;
    let source = "return type(on), type(store), type(server), type(server.message), \
                  type(server.arena_message), type(server.players), type(string), type(_G)";
    let (_engine, step) = Engine::load(
        source.as_bytes(),
        BTreeMap::new(),
        Rc::new(RefCell::new(s)),
        Limits::default(),
        0,
    );
    let values = step.result.expect("the module loads");
    let want = [
        "function", "table", "table", "function", "function", "function", "table", "table",
    ];
    let got: Vec<String> = values
        .into_iter()
        .map(|v| match v {
            Value::String(t) => String::from_utf8(t).expect("utf-8"),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(got, want);
}

/// A module that is not an owner script keeps `grants` and the rest (`mm`
/// only for a module that asks for matchmaking), so the test above checks
/// the owner script's table, not a host without them.
#[test]
fn a_module_that_is_not_an_owner_script_keeps_them() {
    let types = types(false);
    for g in [
        "require",
        "timer",
        "settings",
        "wallet",
        "items",
        "ledger",
        "pstore",
        "grants",
        "server.send",
        "server.send_large",
    ] {
        assert_ne!(types[g], "nil", "{g}");
    }
}

/// zone-link's "What a script may call": the globals an owner script's
/// table starts with, exactly. The base is the sandbox's without `require`.
const OWNER_GLOBALS: [&str; 28] = [
    "_G",
    "assert",
    "balls",
    "command",
    "config",
    "error",
    "flags",
    "hud",
    "ipairs",
    "map",
    "math",
    "next",
    "on",
    "pairs",
    "pcall",
    "player",
    "print",
    "score",
    "select",
    "server",
    "setmetatable",
    "store",
    "string",
    "table",
    "tonumber",
    "tostring",
    "type",
    "xpcall",
];

/// The members of an owner script's `server`, exactly.
const OWNER_SERVER: [&str; 7] = [
    "arena",
    "arena_message",
    "message",
    "now",
    "player",
    "players",
    "prize_arena",
];

/// Every global name and every member of `server`, each list sorted and
/// joined with spaces.
const LIST_GLOBALS: &str = "local g = {} for k in pairs(_G) do g[#g + 1] = k end table.sort(g) \
     local m = {} for k in pairs(server) do m[#m + 1] = k end table.sort(m) \
     return table.concat(g, ' '), table.concat(m, ' ')";

/// What [`LIST_GLOBALS`] returned, as two lists.
fn lists(step: oss_server::lua::engine::Step) -> (Vec<String>, Vec<String>) {
    let values = step.result.expect("the module runs");
    let mut out = values.into_iter().map(|v| match v {
        Value::String(t) => String::from_utf8(t)
            .expect("utf-8")
            .split(' ')
            .map(str::to_owned)
            .collect(),
        other => panic!("{other:?}"),
    });
    (out.next().expect("globals"), out.next().expect("server"))
}

/// An owner script with every grant kind a zone might list for scripts.
fn owner_shared() -> Rc<RefCell<Shared>> {
    let mut s = Shared::default();
    s.owner_script = true;
    s.grants = Rc::new(RefCell::new(GrantView {
        script_kinds: ["banner", "skin", "title"]
            .map(str::to_owned)
            .into_iter()
            .collect(),
        ..GrantView::default()
    }));
    Rc::new(RefCell::new(s))
}

/// The removal is a deny list, so this compares the whole table with
/// zone-link's list: a global added to the server's API later fails here
/// until zone-link lists it for owner scripts or it is left out for them.
#[test]
fn an_owner_script_s_globals_are_exactly_zone_link_s_list() {
    let (_engine, step) = Engine::load(
        LIST_GLOBALS.as_bytes(),
        BTreeMap::new(),
        owner_shared(),
        Limits::default(),
        0,
    );
    let (globals, server) = lists(step);
    assert_eq!(globals, OWNER_GLOBALS);
    assert_eq!(server, OWNER_SERVER);
}

/// A reload builds a new global table: it is an owner script's too.
#[test]
fn a_reloaded_owner_script_has_the_same_globals() {
    let (mut engine, step) = Engine::load(
        b"return 1",
        BTreeMap::new(),
        owner_shared(),
        Limits::default(),
        0,
    );
    step.result.expect("the first version loads");
    let step = engine.reload(LIST_GLOBALS.as_bytes(), BTreeMap::new(), 1000);
    let (globals, server) = lists(step);
    assert_eq!(globals, OWNER_GLOBALS);
    assert_eq!(server, OWNER_SERVER);
}

// ---- zone-link's owner-script rules beyond the globals (#568) ----

/// A player in the arena, as the host describes one.
fn here(pid: u16) -> PlayerInfo {
    PlayerInfo {
        pid,
        name: format!("p{pid}"),
        ship: 0,
        freq: 0,
        x: 0,
        y: 0,
        alive: true,
        flags: 0,
        points: 0,
        bot: false,
        npc: None,
    }
}

/// An owner script's shared data with player 1 in the arena, sharing
/// `limits` with the arena's other scripts.
fn arena_script(limits: &Rc<RefCell<OwnerLimits>>) -> Rc<RefCell<Shared>> {
    let sh = owner_shared();
    {
        let mut s = sh.borrow_mut();
        s.players = vec![here(1)];
        s.owner_limits = limits.clone();
    }
    sh
}

/// Loads `source` with `sh` at host time `now_ms`.
fn run(source: &str, sh: Rc<RefCell<Shared>>, now_ms: u64) -> Step {
    let (_engine, step) = Engine::load(
        source.as_bytes(),
        BTreeMap::new(),
        sh,
        Limits::default(),
        now_ms,
    );
    step
}

/// The values a step returned, as booleans.
fn booleans(step: &Step) -> Vec<bool> {
    match &step.result {
        Ok(values) => values
            .iter()
            .map(|v| match v {
                Value::Bool(b) => *b,
                other => panic!("not a boolean: {other:?}"),
            })
            .collect(),
        Err(f) => panic!("the call failed: {f:?}"),
    }
}

/// The failure's message, for a step that failed.
fn failure(step: &Step) -> String {
    match &step.result {
        Err(f) => format!("{f:?}"),
        Ok(v) => panic!("the call did not fail: {v:?}"),
    }
}

#[test]
fn an_owner_script_cannot_register_ext_data() {
    let step = run("on('ext.data', function() end)", owner_shared(), 0);
    assert!(
        failure(&step).contains("unknown event 'ext.data'"),
        "{:?}",
        step.result
    );
    // a module that is not an owner script still can
    let step = run(
        "on('ext.data', function() end) return true",
        Rc::new(RefCell::new(Shared::default())),
        0,
    );
    assert_eq!(booleans(&step), [true]);
}

#[test]
fn only_public_chat_reaches_an_owner_script() {
    let source = "on('chat.message', function(p, kind, text) print(kind) end)";
    let chat = |kind: &str| [Value::Nil, Value::str(kind), Value::str("hi"), Value::Nil];
    let prints = |owner: bool| {
        let sh = Rc::new(RefCell::new(Shared::default()));
        sh.borrow_mut().owner_script = owner;
        let (mut engine, step) =
            Engine::load(source.as_bytes(), BTreeMap::new(), sh, Limits::default(), 0);
        step.result.expect("loads");
        ["public", "team", "freq"]
            .into_iter()
            .flat_map(|k| engine.fire("chat.message", &chat(k), 1).effects)
            .filter_map(|o| match o {
                Out::Print(s) => Some(s),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(prints(true), ["public"]);
    assert_eq!(prints(false), ["public", "team", "freq"]);
}

#[test]
fn an_owner_script_reads_settings_by_section_and_key() {
    let sh = owner_shared();
    sh.borrow_mut().arena_settings = [
        (
            ("misc".to_owned(), "greeting".to_owned()),
            "hello".to_owned(),
        ),
        (
            ("ship1".to_owned(), "initialspeed".to_owned()),
            "2000".to_owned(),
        ),
    ]
    .into_iter()
    .collect();
    let step = run(
        "return config.get('Misc', 'Greeting'), config.get('Misc', 'Nothing'), \
         config.int('SHIP1', 'InitialSpeed', 7), config.int('Ship1', 'Missing', 7), \
         config.int('Misc', 'Greeting', 7)",
        sh.clone(),
        0,
    );
    assert_eq!(
        step.result.expect("reads"),
        [
            Value::str("hello"),
            Value::Nil,
            Value::Number(2000.0),
            Value::Number(7.0),
            Value::Number(7.0),
        ]
    );
    // the module's one-key form, and names outside the alphabet, are errors
    for bad in [
        "config.get('Greeting')",
        "config.int('Greeting', 1)",
        "config.get('Misc', 'Gr eeting')",
        "config.get('', 'Greeting')",
        &format!("config.get('Misc', '{}')", "k".repeat(65)),
        "config.int('Misc', 'Greeting', 'x')",
    ] {
        let step = run(bad, sh.clone(), 0);
        failure(&step);
    }
}

#[test]
fn an_arena_s_owner_scripts_send_five_messages_a_second_together() {
    let limits = Rc::new(RefCell::new(OwnerLimits::default()));
    let three = "return server.message(1, 'a'), server.arena_message('b'), server.message(1, 'c')";
    // two scripts of one arena in the same second: the sixth message is over
    let first = run(three, arena_script(&limits), 1000);
    assert_eq!(booleans(&first), [true, true, true]);
    assert_eq!(first.effects.len(), 3);
    let second = run(three, arena_script(&limits), 1999);
    assert_eq!(booleans(&second), [true, true, false]);
    assert_eq!(
        second.effects,
        [
            Out::Message {
                to: 1,
                text: "a".to_owned()
            },
            Out::ArenaMessage {
                text: "b".to_owned(),
                sound: 0
            },
        ]
    );
    // the next whole second starts again
    let third = run(three, arena_script(&limits), 2000);
    assert_eq!(booleans(&third), [true, true, true]);
}

#[test]
fn a_message_to_a_player_not_in_the_arena_is_false_and_counts_for_nothing() {
    let limits = Rc::new(RefCell::new(OwnerLimits::default()));
    let step = run(
        "local r = {} for i = 1, 10 do r[#r + 1] = server.message(2, 'x') end \
         for i = 1, 5 do r[#r + 1] = server.message(1, 'y') end return table.unpack(r)",
        arena_script(&limits),
        0,
    );
    let got = booleans(&step);
    assert_eq!(got[..10], [false; 10]);
    assert_eq!(got[10..], [true; 5]);
    // arguments are checked first: a bad one is still an error
    failure(&run("server.message(1, 5)", arena_script(&limits), 0));
}

#[test]
fn an_arena_message_plays_a_sound_once_in_ten_seconds() {
    let limits = Rc::new(RefCell::new(OwnerLimits::default()));
    let sound = |now: u64| {
        let step = run(
            "return server.arena_message('x', 3)",
            arena_script(&limits),
            now,
        );
        assert_eq!(booleans(&step), [true], "sent at {now}");
        match step.effects.as_slice() {
            [Out::ArenaMessage { sound, .. }] => *sound,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(sound(0), 3);
    assert_eq!(sound(9_999), 0, "sent without its sound");
    assert_eq!(sound(10_000), 3);
    // a module that is not an owner script keeps every sound, and gets nil
    let step = run(
        "return server.arena_message('x', 3), server.arena_message('y', 3)",
        Rc::new(RefCell::new(Shared::default())),
        0,
    );
    assert_eq!(step.result.expect("sends"), [Value::Nil, Value::Nil]);
    assert!(
        step.effects
            .iter()
            .all(|o| matches!(o, Out::ArenaMessage { sound: 3, .. }))
    );
}

#[test]
fn an_owner_script_adds_no_points_where_they_are_shared() {
    let score = "return score.add(1, 10), score.add(2, 10)";
    let sh = owner_shared();
    sh.borrow_mut().players = vec![here(1)];
    sh.borrow_mut().points_shared = true;
    let step = run(score, sh, 0);
    assert_eq!(booleans(&step), [false, false]);
    assert!(step.effects.is_empty(), "{:?}", step.effects);
    // its own points are added as before
    let sh = owner_shared();
    sh.borrow_mut().players = vec![here(1)];
    let step = run(score, sh, 0);
    assert_eq!(booleans(&step), [true, false]);
    assert_eq!(step.effects, [Out::Score { pid: 1, points: 10 }]);
    // and a module that is not an owner script adds shared points
    let sh = Rc::new(RefCell::new(Shared::default()));
    sh.borrow_mut().players = vec![here(1)];
    sh.borrow_mut().points_shared = true;
    assert_eq!(booleans(&run(score, sh, 0)), [true, false]);
}

/// The host's rule for shared points, as persist keys them: an arena shares
/// its points when another arena of the zone has its `General:ScoreGroup`,
/// or, with none, its base name.
#[test]
fn points_are_shared_where_persist_keeps_them_together() {
    let src = MemSource::new([
        ("conf/global.conf", String::new()),
        (
            "conf/passwd.conf",
            "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_owned(),
        ),
        ("conf/groupdef.conf", "[default]\n".to_owned()),
        ("conf/staff.conf", String::new()),
        ("arenas/(default)/arena.conf", String::new()),
    ]);
    let mut zone = ServerBuilder::with_source(src).build_zone().expect("zone");
    let mut arena = |name: &str, group: Option<&str>| {
        let id = zone.arenas.create(name);
        let text = group.map_or_else(String::new, |g| format!("[General]\nScoreGroup = {g}\n"));
        if let Some(a) = zone.arenas.get_mut(id) {
            a.cfg = Arc::new(ConfigFile::from_text(&text));
        }
        id
    };
    let duel = arena("duel", None);
    let duel2 = arena("duel2", None);
    let league_a = arena("ctf", Some("league"));
    let league_b = arena("hockey", Some("league"));
    let own = arena("race", Some("solo"));
    let alone = arena("alone", None);
    // a ScoreGroup that is another arena's base name shares with it
    let by_name = arena("pub", Some("duel"));
    let shared = |id| points_shared(&zone, id);
    assert!(shared(duel) && shared(duel2), "same base name");
    assert!(shared(league_a) && shared(league_b), "same ScoreGroup");
    assert!(shared(by_name), "a ScoreGroup that is duel's base name");
    assert!(!shared(own), "a ScoreGroup no other arena has");
    assert!(!shared(alone), "a base name no other arena has");
}
