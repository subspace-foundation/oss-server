//! zone-link's owner scripts: an owner script's global table has none of
//! the globals zone-link leaves out (`require`, `timer`, `settings`,
//! `wallet`, `items`, `ledger`, `pstore`, `mm`, `npc`, `rpg`, `quest`,
//! `grants`, `server.send` and `server.send_large`), whatever the zone's
//! `[Grants] ScriptKinds` lists. A module that is not an owner script keeps
//! them. It also has zone-link's other owner-script rules: no `ext.data`,
//! only public chat, `config` by section and key, an arena's message limit
//! and sound spacing, and no points added where other arenas share them.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::s2c::ChatBody;
use oss_proto::wire::FixedStr;
use oss_sandbox::{Limits, Value};
use oss_server::lua::api::{Out, OwnerLimits, PlayerInfo, Shared};
use oss_server::lua::engine::{Engine, Step};
use oss_server::lua::grants::{GrantItem, GrantView};
use oss_server::lua::host::{self, points_shared, points_shared_in};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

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
    .collect::<std::collections::BTreeMap<_, _>>()
    .into();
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
    // a module that is not an owner script keeps every sound, and its
    // message calls return no value at all, as before
    let step = run(
        "return select('#', server.arena_message('x', 3)), \
         select('#', server.arena_message('y', 3)), select('#', server.message(1, 'z'))",
        Rc::new(RefCell::new(Shared::default())),
        0,
    );
    assert_eq!(
        step.result.expect("sends"),
        [Value::Number(0.0), Value::Number(0.0), Value::Number(0.0)]
    );
    assert_eq!(
        step.effects
            .iter()
            .filter(|o| matches!(o, Out::ArenaMessage { sound: 3, .. }))
            .count(),
        2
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

/// An arena's points are shared when its `General:ScoreGroup` is set to
/// anything but its own base name, whether or not another arena of that
/// group is running; its numbered copies sharing the base name are not.
#[test]
fn points_are_shared_when_the_score_group_is_not_the_base_name() {
    assert!(points_shared("ctf", Some("league")));
    assert!(
        points_shared("pub", Some("duel")),
        "another arena's base name"
    );
    assert!(
        points_shared("duel", Some("")),
        "an empty group is still one"
    );
    assert!(!points_shared("duel", None), "no ScoreGroup");
    assert!(
        !points_shared("duel2", None),
        "a numbered copy, no ScoreGroup"
    );
    assert!(!points_shared("race", Some("race")), "its own base name");
    assert!(!points_shared("race3", Some("race")), "its own base name");
}

/// An arena's points are shared too when an arena of another base name has
/// the same group: one that names this arena's base name as its
/// `ScoreGroup`, or one with the same `ScoreGroup`.
#[test]
fn points_are_shared_when_another_arena_has_the_same_group() {
    let groups = |list: &[(&str, &[&str])]| {
        list.iter()
            .map(|(g, bases)| {
                (
                    (*g).to_owned(),
                    bases
                        .iter()
                        .map(|b| (*b).to_owned())
                        .collect::<BTreeSet<_>>(),
                )
            })
            .collect::<HashMap<_, _>>()
    };
    let alone = groups(&[("duel", &["duel"]), ("race", &["race"])]);
    assert!(!points_shared_in("duel", None, &alone));
    assert!(!points_shared_in("duel2", None, &alone), "a numbered copy");
    assert!(!points_shared_in("race", Some("race"), &alone));
    let named = groups(&[("duel", &["duel", "other"])]);
    assert!(
        points_shared_in("duel", None, &named),
        "another arena names duel as its group"
    );
    assert!(points_shared_in("duel3", None, &named), "and its copies");
    assert!(
        points_shared_in("duel", Some("duel"), &named),
        "its own group set to its base name"
    );
    let league = groups(&[("league", &["ctf", "pub"])]);
    assert!(points_shared_in("ctf", Some("league"), &league));
    assert!(
        points_shared_in("ctf", Some("league"), &HashMap::new()),
        "its own group is enough"
    );
}

/// A `false` for shared points counts towards no quota: the arena's 100
/// actions a second are all still there.
#[test]
fn shared_points_leave_the_action_quota_alone() {
    let sh = owner_shared();
    sh.borrow_mut().players = vec![here(1)];
    sh.borrow_mut().points_shared = true;
    let step = run(
        "local shared, prizes = 0, 0 \
         for i = 1, 150 do if not score.add(1, 1) then shared = shared + 1 end end \
         for i = 1, 100 do if player.prize(1, 1, 1) then prizes = prizes + 1 end end \
         return shared, prizes, player.prize(1, 1, 1)",
        sh,
        0,
    );
    assert_eq!(
        step.result.expect("runs"),
        [
            Value::Number(150.0),
            Value::Number(100.0),
            Value::Bool(false)
        ]
    );
}

// ---- the host fills an owner script's shared points and settings ----

/// On public chat, prints what `score.add` gives, a setting, and the
/// arena's `ScoreGroup`, its `[Lua] Modules`, a key holding `password` and
/// its own module's section, as the owner script reads them: the last four
/// are locked.
const PROBE: &str = "on('chat.message', function(p, kind, text)\n\
  print(tostring(score.add(p.pid, 5)) .. ' ' .. tostring(config.get('Misc', 'Greeting'))\n\
    .. ' ' .. tostring(config.get('General', 'ScoreGroup'))\n\
    .. ' ' .. tostring(config.get('Lua', 'Modules'))\n\
    .. ' ' .. tostring(config.get('Misc', 'RoomPassword'))\n\
    .. ' ' .. tostring(config.int('Probe', 'Level', -1)))\n\
end)\n";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A zone whose default arena runs module `probe`, with `general` in its
/// `[General]` section.
fn probe_zone(general: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "oss-owner-script-{}-{nanos}-{n}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let arena = format!(
        "[Lua]\nModules = probe\n[General]\n{general}\n[Misc]\nGreeting = hello\n\
         RoomPassword = invented\n[Probe]\nLevel = 3\n"
    );
    let files: [(&str, &[u8]); 6] = [
        ("conf/global.conf", b"[Chat]\nMessageReliable = 1\n"),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", b"[default]\n"),
        ("conf/staff.conf", b""),
        ("arenas/(default)/arena.conf", arena.as_bytes()),
        ("lua/probe/main.lua", b"-- reloaded as an owner script\n"),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

struct H {
    zone: Zone,
    t: u64,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "lua"]);
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        Self { zone, t: 0 }
    }

    fn tick(&mut self, n: u64) {
        for _ in 0..n {
            self.t += 1;
            self.zone.set_now(Ticks(self.t));
            oss_server::timers::run_due(&mut self.zone);
        }
    }

    /// A player logs in and enters the default arena, which starts its
    /// modules.
    fn join(&mut self, name: &str) -> PlayerId {
        let p = core_mod::new_connection(&mut self.zone, ClientKind::Vie, None).expect("slot");
        let mut buf = Vec::new();
        Login {
            kind: c2s::kind::LOGIN,
            flags: 0,
            name: FixedStr::new(name.as_bytes()),
            password: FixedStr::new(b"x"),
            machine_id: 1,
            connect_type: 4,
            timezone_bias: 0,
            unknown1: 0,
            client_version: 134,
            field444: 444,
            bound_ip: 0,
            permission_id: 1,
            server_ip: 0,
            bound_port: 0,
            redirect_id: 0,
            using_proxy: 0,
            unused: 0,
            cont_id: None,
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(10);
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        p
    }

    /// `p` says `text` in public chat.
    fn say(&mut self, p: PlayerId, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(3);
    }
}

/// What the probe prints when its arena has `general` in `[General]` and
/// the module runs as an owner script, the arena's only player saying hi.
fn probe(general: &str) -> String {
    let dir = probe_zone(general);
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot");
    let arena = h
        .zone
        .players
        .get(p)
        .and_then(|x| x.arena)
        .expect("in an arena");
    assert!(
        host::reload_as_owner_script(&mut h.zone, arena, "probe", PROBE),
        "{:?}",
        host::module_log(&h.zone, arena, "probe")
    );
    h.say(p, "hi");
    let log = host::module_log(&h.zone, arena, "probe");
    log.last().map(|l| l.text.clone()).unwrap_or_default()
}

/// The host fills an owner script's shared points from the arena's own
/// `ScoreGroup`, with no other arena of the group running (the sibling
/// closed), and its settings from the arena's configuration, every locked
/// setting missing.
#[test]
fn the_host_fills_an_owner_script_s_points_and_settings() {
    assert_eq!(probe("ScoreGroup = league"), "false hello nil nil nil -1");
    assert_eq!(probe("ScoreGroupX = 1"), "true hello nil nil nil -1");
}
