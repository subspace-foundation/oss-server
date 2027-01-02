//! `OwnerSettings = all` (zone-link 0.27.0, "Every setting") in a real
//! zone: every setting of an owned arena that is not locked is an owner
//! setting, a typed entry keeping its type and any other being
//! `text 1024`. A site's `set_arena_settings` and `arena_content`, the
//! zone's own writes and `?ownerset` all follow it.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, DropBrick, GoArena, Login};
use oss_proto::s2c::{self, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::commands::{Invocation, Target};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown::{self, settings_cmd};
use oss_server::modules::core as core_mod;
use oss_server::modules::zonelink::writes::Begun;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// The template every owned arena starts from: settings in an order no
/// sort would give, a module's section, a secret and the locked sections.
const TEMPLATE: &str = "[Misc]\nGreetMessage = Hello.\nLevelFiles = base.lvz\n\
[Ship1]\nInitialSpeed = 2000\n\
[Kill]\nBountyIncreaseForKill = 4\n\
[Chat]\nFloodLimit = 10\n\
[Misc]\nSpectatorPassword = hidden\n\
[Lua]\nModules =\n\
[Flag]\nFlagDropOnDeath = 1\n";

struct T {
    zone: Zone,
    dir: PathBuf,
    bindings: BTreeMap<String, String>,
    n: u32,
    lo: Loopback,
    t: u64,
}

impl Drop for T {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn write(dir: &std::path::Path, p: &str, data: &[u8]) {
    let p = dir.join(p);
    std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    std::fs::write(p, data).expect("write");
}

impl T {
    /// A zone whose `[Arenas]` gets `arenas` after `OwnerWrites`, with
    /// `duel` requested by Alice.
    fn new(arenas: &str) -> T {
        T::with_template(arenas, TEMPLATE)
    }

    /// As [`T::new`], with `template` as the owned arenas' template.
    fn with_template(arenas: &str, template: &str) -> T {
        T::build(arenas, template, &[])
    }

    /// As [`T::with_template`], the zone running the `extra` modules too.
    fn build(arenas: &str, template: &str, extra: &[&'static str]) -> T {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("owner-settings-all-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = |p: &str, data: &[u8]| write(&dir, p, data);
        w(
            "conf/global.conf",
            format!(
                "[Directory]\nName = Invented Zone\n[Arenas]\nOwnerWrites = settings\n{arenas}\n"
            )
            .as_bytes(),
        );
        w(
            "conf/groupdef.conf",
            b"[default]\ncmd_go\n[arenaowner]\ncmd_go\n[sysop]\ncmd_go\nzonelink_arenas\n",
        );
        w("conf/staff.conf", b"[(global)]\nzone op = sysop\n");
        w(
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        );
        w("arenas/(default)/arena.conf", b"[Lua]\nModules =\n");
        w("arena-templates/default/arena.conf", template.as_bytes());
        let zone = ServerBuilder::new(&dir)
            .modules(
                DEFAULT_MODULES
                    .iter()
                    .copied()
                    .chain(["arenaown"])
                    .chain(extra.iter().copied()),
            )
            .build_zone()
            .expect("zone");
        let bindings = [("b_op", "Zone Op"), ("b_alice", "Alice")]
            .into_iter()
            .map(|(b, n)| (b.to_owned(), n.to_owned()))
            .collect();
        let mut t = T {
            zone,
            dir,
            bindings,
            n: 0,
            lo: Loopback::default(),
            t: 0,
        };
        let res = t.send(
            "b_alice",
            "request_arena",
            json!({"name": "duel", "pitch": "a place to duel"}),
        );
        assert!(res["error"].is_null(), "{res}");
        t
    }

    /// A request as the link runs it; a settings write fetches nothing.
    fn send(&mut self, binding: &str, op: &str, args: Value) -> Value {
        self.n += 1;
        let args: Map<String, Value> = serde_json::from_value(args).expect("args");
        let scopes = ["read".to_owned(), "arenas".to_owned()];
        let id = format!("w{}", self.n);
        if op == "request_arena" {
            let (res, _) = arenaown::answer(
                &mut self.zone,
                &self.bindings,
                &scopes,
                0,
                &id,
                op,
                binding,
                &args,
            );
            return serde_json::to_value(res).expect("res");
        }
        let (begun, _) = arenaown::begin_write(
            &mut self.zone,
            &self.bindings,
            &scopes,
            0,
            &id,
            op,
            binding,
            &args,
        );
        let plan = match begun {
            Begun::Done(res) => return serde_json::to_value(res).expect("res"),
            Begun::Go(plan) => plan,
        };
        assert!(plan.fetch.is_none(), "{op} fetches nothing");
        let (res, events) =
            arenaown::finish_write(&mut self.zone, &self.bindings, &plan, Ok(None), None);
        arenaown::publish(&mut self.zone, &events);
        serde_json::to_value(res).expect("res")
    }

    fn set(&mut self, changes: Value) -> Value {
        self.send(
            "b_alice",
            "set_arena_settings",
            json!({"name": "duel", "changes": changes}),
        )
    }

    fn code(&mut self, changes: Value) -> String {
        let res = self.set(changes);
        res["error"]["code"]
            .as_str()
            .unwrap_or_else(|| panic!("refused: {res}"))
            .to_owned()
    }

    /// `arena_content`'s settings, each `section:key` with its type's
    /// name.
    fn listed(&mut self) -> Vec<Value> {
        let res = self.send("b_alice", "arena_content", json!({"name": "duel"}));
        assert!(res["error"].is_null(), "{res}");
        res["ok"]["settings"].as_array().expect("settings").clone()
    }

    fn names(&mut self) -> Vec<String> {
        self.listed()
            .iter()
            .map(|s| {
                format!(
                    "{}:{}",
                    s["section"].as_str().expect("s"),
                    s["key"].as_str().expect("k")
                )
            })
            .collect()
    }

    fn setting(&mut self, section: &str, key: &str) -> Option<String> {
        let cfg = self.zone.cfg.open_arena("duel").expect("cfg");
        cfg.get(section, key).map(str::to_owned)
    }
}

fn one(section: &str, key: &str, value: Option<&str>) -> Value {
    json!([{"section": section, "key": key, "value": value}])
}

#[test]
fn with_all_every_setting_not_locked_is_listed_in_the_configurations_order() {
    let mut t = T::new("OwnerSettings = all");
    assert_eq!(
        t.names(),
        [
            "Misc:GreetMessage",
            "Ship1:InitialSpeed",
            "Kill:BountyIncreaseForKill",
            "Flag:FlagDropOnDeath",
        ],
        "not LevelFiles, a module's section, a secret or Lua"
    );
    let first = &t.listed()[0];
    assert_eq!(
        first["type"],
        json!({"type": "text", "max": 1024}),
        "{first}"
    );
    assert_eq!(first["value"], "Hello.");
    assert!(first.get("label").is_none(), "{first}");
}

#[test]
fn without_all_nothing_changes() {
    let mut t = T::new("OwnerSettings = Ship1:InitialSpeed int 0 5000");
    assert_eq!(t.names(), ["Ship1:InitialSpeed"]);
    assert_eq!(t.code(one("Misc", "GreetMessage", Some("Hi"))), "forbidden");
}

#[test]
fn a_typed_entry_keeps_its_type_and_comes_first() {
    let mut t =
        T::new("OwnerSettings = all, Flag:FlagDropOnDeath bool, Ship1:InitialSpeed int 0 5000");
    let listed = t.listed();
    let names: Vec<String> = listed
        .iter()
        .map(|s| {
            format!(
                "{}:{}",
                s["section"].as_str().expect("s"),
                s["key"].as_str().expect("k")
            )
        })
        .collect();
    assert_eq!(
        names,
        [
            "Flag:FlagDropOnDeath",
            "Ship1:InitialSpeed",
            "Misc:GreetMessage",
            "Kill:BountyIncreaseForKill",
        ]
    );
    assert_eq!(listed[0]["type"], json!({"type": "bool"}));
    assert_eq!(
        t.code(one("Ship1", "InitialSpeed", Some("9999"))),
        "bad_value",
        "the typed entry's range"
    );
    assert_eq!(
        t.code(one("Flag", "FlagDropOnDeath", Some("yes"))),
        "bad_value"
    );
    let res = t.set(one("Ship1", "InitialSpeed", Some("4000")));
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(t.setting("Ship1", "InitialSpeed").as_deref(), Some("4000"));
}

#[test]
fn any_other_setting_is_text_of_at_most_1024_without_control_characters() {
    let mut t = T::new("OwnerSettings = all");
    let res = t.set(one("Kill", "BountyIncreaseForKill", Some("not a number")));
    assert!(res["error"].is_null(), "text: {res}");
    assert_eq!(
        t.setting("Kill", "BountyIncreaseForKill").as_deref(),
        Some("not a number")
    );
    assert_eq!(
        t.code(one("Misc", "GreetMessage", Some("a\u{7}b"))),
        "bad_value"
    );
    let long = "x".repeat(1024);
    let res = t.set(one("Misc", "GreetMessage", Some(&long)));
    assert!(res["error"].is_null(), "1024 fits: {res}");
    assert_eq!(
        t.code(one("Misc", "GreetMessage", Some(&"x".repeat(1025)))),
        "bad_request",
        "longer than any value may be"
    );
}

#[test]
fn locked_settings_stay_refused() {
    let mut t = T::new("OwnerSettings = all");
    for (section, key) in [
        ("Lua", "Modules"),
        ("General", "Map"),
        ("Misc", "LevelFiles"),
        ("Misc", "SpectatorPassword"),
        ("Arenas", "OwnerWrites"),
        ("OwnerSettingText", "Anything"),
        ("ZoneLink", "Url"),
        ("Chat", "FloodLimit"),
        ("Ledger", "MoneyPerCall"),
        ("ledger", "ItemsPerCall"),
    ] {
        assert_eq!(
            t.code(one(section, key, Some("1"))),
            "forbidden",
            "{section}:{key}"
        );
    }
    assert_eq!(t.setting("Chat", "FloodLimit").as_deref(), Some("10"));
    // a section or key outside the alphabet is bad_request (step 4), so a
    // `Ledger.<module>` section can't be named by a write at all
    assert_eq!(
        t.code(one("Misc", "Greet.Message", Some("x"))),
        "bad_request"
    );
    assert_eq!(
        t.code(one("Ledger.shop", "EarnPerPlayerHour", Some("1"))),
        "bad_request"
    );
}

#[test]
fn results_keep_the_configurations_spelling_and_a_new_setting_goes_last() {
    let mut t = T::new("OwnerSettings = all");
    let res = t.set(one("misc", "GREETMESSAGE", Some("Hi")));
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(
        res["ok"]["settings"],
        json!([{"section": "Misc", "key": "GreetMessage", "value": "Hi"}])
    );
    let res = t.set(one("Soccer", "NewRule", Some("3")));
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(
        res["ok"]["settings"],
        json!([{"section": "Soccer", "key": "NewRule", "value": "3"}]),
        "as the change wrote it"
    );
    let names = t.names();
    assert_eq!(
        names.last().map(String::as_str),
        Some("Soccer:NewRule"),
        "{names:?}"
    );
    // a dry run checks the same way
    let res = t.send(
        "b_alice",
        "set_arena_settings",
        json!({"name": "duel", "dry_run": true, "changes": [
            {"section": "kill", "key": "bountyincreaseforkill", "value": "5"},
            {"section": "Chat", "key": "FloodLimit", "value": "5"},
        ]}),
    );
    assert_eq!(
        res["ok"]["changes"],
        json!([{"section": "Kill", "key": "BountyIncreaseForKill", "from": "4", "to": "5"}]),
        "{res}"
    );
    assert_eq!(
        res["ok"]["refused"],
        json!([{"section": "Chat", "key": "FloodLimit", "code": "forbidden"}]),
        "{res}"
    );
}

#[test]
fn owner_setting_text_may_name_any_setting_all_opens() {
    let mut t = T::new(
        "OwnerSettings = all\n\
         [OwnerSettingText]\n\
         Kill.BountyIncreaseForKill.Label = Bounty per kill\n\
         Kill.BountyIncreaseForKill.Group = Scoring",
    );
    let listed = t.listed();
    let kill = listed
        .iter()
        .find(|s| s["key"] == "BountyIncreaseForKill")
        .expect("listed");
    assert_eq!(kill["label"], "Bounty per kill", "{kill}");
    assert_eq!(kill["group"], "Scoring", "{kill}");
    let (_, warn) = arenaown::owner_policy(&t.zone);
    assert!(warn.is_empty(), "{warn:?}");
}

#[test]
fn all_is_read_only_first() {
    let t = T::new("OwnerSettings = Ship1:InitialSpeed int 0 5000, all");
    let (p, warn) = arenaown::owner_policy(&t.zone);
    assert!(!p.settings_all);
    assert!(
        warn.iter()
            .any(|w| w.contains("entry \"all\": all is read only as the first word")),
        "{warn:?}"
    );
    // with OwnerSettings empty, OwnerSettings2's first entry is not first
    let t = T::new("OwnerSettings =\nOwnerSettings2 = all, Ship1:InitialSpeed int 0 5000");
    let (p, warn) = arenaown::owner_policy(&t.zone);
    assert!(!p.settings_all, "{warn:?}");
    assert_eq!(p.settings.len(), 1, "the rest is read");
    assert!(
        warn.iter()
            .any(|w| w.contains("OwnerSettings2 entry \"all\": all is read only")),
        "{warn:?}"
    );
    let t = T::new("OwnerSettings = ALL");
    let (p, warn) = arenaown::owner_policy(&t.zone);
    assert!(p.settings_all, "any case");
    assert!(warn.is_empty(), "{warn:?}");
}

/// A typed entry for a section named after one of the zone's own modules
/// (`chat` here) is locked in every arena: the policy drops it, so
/// `zone_info` never offers it, and the operator is told.
#[test]
fn a_typed_entry_for_a_zone_modules_section_is_dropped_and_reported() {
    let t = T::new(
        "OwnerSettings = chat:MessageReliable int 0 1, Misc:GreetMessage text 40\n\
         [OwnerSettingText]\n\
         Chat.FloodLimit.Label = Flood limit\n\
         Misc.GreetMessage.Label = Greeting",
    );
    let (p, warn) = arenaown::owner_policy(&t.zone);
    let typed: Vec<_> = p
        .settings
        .iter()
        .map(|s| format!("{}:{}", s.section, s.key))
        .collect();
    assert_eq!(typed, ["Misc:GreetMessage"]);
    assert!(
        warn.iter()
            .any(|w| w.contains("chat:MessageReliable") && w.contains("zone's module chat")),
        "{warn:?}"
    );
    let mut into = json!({});
    p.report(&mut into);
    let offered: Vec<_> = into["owner_settings"]
        .as_array()
        .expect("owner_settings")
        .iter()
        .map(|s| s["key"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(offered, ["GreetMessage"]);
    // owner setting text under all is dropped for such a section the same
    let t = T::new(
        "OwnerSettings = all\n\
         [OwnerSettingText]\n\
         Chat.FloodLimit.Label = Flood limit\n\
         Misc.GreetMessage.Label = Greeting",
    );
    let (p, warn) = arenaown::owner_policy(&t.zone);
    assert!(
        warn.iter()
            .any(|w| w.starts_with("OwnerSettingText for Chat.FloodLimit")),
        "{warn:?}"
    );
    let text: Vec<_> = p.all_text.iter().map(|s| s.key.as_str()).collect();
    assert_eq!(text, ["GreetMessage"]);
}

/// A value is written to `owner.conf` as one line, which the configuration
/// reader joins to the next when it ends in `\\`. A value ending in one is
/// `bad_value`, for a typed text entry as for one `all` opens, so no value
/// swallows the line after it. `owner.conf` is Latin-1, one byte a
/// character, so no value the link takes comes near the reader's 4095-byte
/// line.
#[test]
fn a_value_reads_back_as_one_setting_or_is_refused() {
    let mut t = T::new("OwnerSettings = all, Misc:Motd text 1024");
    // the map line comes after the owner's settings in owner.conf
    let before = t.setting("General", "Map");
    assert_eq!(
        t.code(one("Misc", "Motd", Some("c:\\"))),
        "bad_value",
        "typed"
    );
    assert_eq!(
        t.code(one("Misc", "GreetMessage", Some("c:\\"))),
        "bad_value"
    );
    let res = t.set(one("Misc", "Motd", Some("a\\b = c")));
    assert!(res["error"].is_null(), "a backslash and = inside: {res}");
    assert_eq!(t.setting("Misc", "Motd").as_deref(), Some("a\\b = c"));
    // the longest value, every character escaped, is one line
    let long = "=\\".repeat(511) + "ab";
    let res = t.set(one("Misc", "GreetMessage", Some(&long)));
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(
        t.setting("Misc", "GreetMessage").as_deref(),
        Some(long.as_str())
    );
    // characters of four UTF-8 bytes are one Latin-1 byte each in
    // owner.conf: no line is cut short, and nothing more is read
    let wide = format!("{}\n[Lua]", "\u{1D11E}".repeat(1017));
    assert_eq!(
        t.code(one("Misc", "GreetMessage", Some(&wide))),
        "bad_value"
    );
    let wide = format!("{}[Lua]", "\u{1D11E}".repeat(1019));
    let res = t.set(one("Misc", "GreetMessage", Some(&wide)));
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(
        t.setting("Misc", "GreetMessage").as_deref(),
        Some(format!("{}[Lua]", "?".repeat(1019)).as_str())
    );
    assert_eq!(t.setting("Lua", "Modules").as_deref(), Some(""));
    assert_eq!(t.setting("General", "Map"), before);
    // the dry run says the same
    let res = t.send(
        "b_alice",
        "set_arena_settings",
        json!({"name": "duel", "dry_run": true, "changes": one("Misc", "Motd", Some("c:\\"))}),
    );
    assert_eq!(res["ok"]["refused"][0]["code"], "bad_value", "{res}");
}

#[test]
fn the_zones_own_writes_and_ownerset_follow_all() {
    let mut t = T::new("OwnerSettings = all");
    arenaown::set_settings(
        &mut t.zone,
        "Duel",
        "Alice",
        &[(
            "kill".into(),
            "bountyincreaseforkill".into(),
            Some("7".into()),
        )],
    )
    .expect("written");
    assert_eq!(
        t.setting("Kill", "BountyIncreaseForKill").as_deref(),
        Some("7")
    );
    let refused = arenaown::set_settings(
        &mut t.zone,
        "Duel",
        "Alice",
        &[("Chat".into(), "FloodLimit".into(), Some("1".into()))],
    )
    .expect_err("locked");
    assert_eq!(refused.code, "forbidden");

    let alice = join(&mut t, "Alice");
    ownerset(&mut t, alice, "Flag:FlagDropOnDeath 0");
    assert_eq!(t.setting("Flag", "FlagDropOnDeath").as_deref(), Some("0"));
    said_to(&mut t, alice);
    ownerset(&mut t, alice, "");
    let said = said_to(&mut t, alice);
    assert_eq!(
        said,
        [
            "Kill:BountyIncreaseForKill = 7  (yours)",
            "Flag:FlagDropOnDeath = 0  (yours)",
            settings_cmd::ALL_LINE,
        ],
        "{said:?}"
    );
}

fn tick(t: &mut T) {
    t.t += 1;
    t.zone.set_now(Ticks(t.t));
    oss_server::timers::run_due(&mut t.zone);
    t.lo.collect(&mut t.zone);
}

/// `name` logs in, is taken as authenticated, and enters `duel`.
fn join(t: &mut T, name: &str) -> PlayerId {
    join_in(t, name, 8)
}

/// As [`join`], in `ship` (0 a Warbird, 8 a spectator).
fn join_in(t: &mut T, name: &str, ship: u8) -> PlayerId {
    let p = core_mod::new_connection(&mut t.zone, ClientKind::Vie, None).expect("slot");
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
    t.zone.handle_packet(p, &buf);
    for _ in 0..10 {
        tick(t);
    }
    let mut buf = Vec::new();
    GoArena {
        ship,
        x_res: 1024,
        y_res: 768,
        arena_type: c2s::arena_type::NAMED,
        arena: FixedStr::new(b"duel"),
        ..Default::default()
    }
    .encode(&mut buf);
    t.zone.handle_packet(p, &buf);
    for _ in 0..30 {
        tick(t);
    }
    if let Some(pl) = t.zone.players.get_mut(p) {
        pl.authenticated = true;
    }
    p
}

fn ownerset(t: &mut T, p: PlayerId, params: &str) {
    let arena = t.zone.players.get(p).and_then(|p| p.arena);
    assert!(arena.is_some(), "in duel");
    settings_cmd::c_ownerset(
        &mut t.zone,
        &Invocation {
            name: "ownerset",
            params,
            sender: p,
            arena,
            target: Target::None,
        },
    );
    tick(t);
}

/// The chat lines `p` was sent since the last call.
fn said_to(t: &mut T, p: PlayerId) -> Vec<String> {
    t.lo.take(p)
        .into_iter()
        .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
        .map(|(d, _)| {
            let c = S2CChat::decode(&d).expect("chat").0;
            String::from_utf8_lossy(&c.text).into_owned()
        })
        .collect()
}

#[test]
fn a_lua_module_the_arena_names_locks_its_section() {
    let template = TEMPLATE.replace(
        "[Lua]\nModules =\n",
        "[Lua]\nModules = duelrules\n[DuelRules]\nRounds = 3\n",
    );
    let mut t = T::with_template("OwnerSettings = all", &template);
    assert!(
        !t.names().iter().any(|n| n.starts_with("DuelRules:")),
        "{:?}",
        t.names()
    );
    assert_eq!(t.code(one("duelrules", "Rounds", Some("9"))), "forbidden");
    assert_eq!(t.setting("DuelRules", "Rounds").as_deref(), Some("3"));
}

#[test]
fn a_section_and_key_the_configuration_would_cut_short_is_refused() {
    let mut t = T::new("OwnerSettings = all");
    // Section:Key of 62 bytes is kept whole; 63 would not be, with the
    // space before the `=` it is written with
    let ok = "k".repeat(62 - "Misc:".len());
    let res = t.set(one("Misc", &ok, Some("1")));
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(t.setting("Misc", &ok).as_deref(), Some("1"));
    let long = "k".repeat(63 - "Misc:".len());
    assert_eq!(t.code(one("Misc", &long, Some("1"))), "forbidden");
    // a typed entry as long is ignored, and the operator told
    let t = T::new(&format!(
        "OwnerSettings = all, Misc:{long} int 0 9, Misc:{ok} int 0 9"
    ));
    let (p, warn) = arenaown::owner_policy(&t.zone);
    let typed: Vec<_> = p.settings.iter().map(|s| s.key.clone()).collect();
    assert_eq!(typed, std::slice::from_ref(&ok));
    assert!(
        warn.iter()
            .any(|w| w.contains(&long) && w.contains("longer than 62")),
        "{warn:?}"
    );
}

#[test]
fn an_owner_holds_at_most_so_many_values_by_all() {
    use oss_server::modules::zonelink::writes::ALL_SET_MAX;
    let mut t =
        T::new("OwnerSettings = all, Ship1:InitialSpeed int 0 5000\nWritesPerMinute = 65535");
    let batch = |from: usize, n: usize| -> Value {
        (from..from + n)
            .map(|i| json!({"section": "Cap", "key": format!("K{i}"), "value": "v"}))
            .collect()
    };
    let mut held = 0;
    while held < ALL_SET_MAX {
        let n = (ALL_SET_MAX - held).min(64);
        let res = t.set(batch(held, n));
        assert!(res["error"].is_null(), "at {held}: {res}");
        held += n;
    }
    let res = t.set(batch(held, 1));
    assert_eq!(res["error"]["code"], "limit_reached", "{res}");
    assert_eq!(res["error"]["limit"], "settings", "{res}");
    assert_eq!(t.setting("Cap", &format!("K{held}")), None);
    // a typed entry, a change to one held, and a removal still go through
    let res = t.set(one("Ship1", "InitialSpeed", Some("10")));
    assert!(res["error"].is_null(), "typed: {res}");
    let res = t.set(one("Cap", "K0", Some("w")));
    assert!(res["error"].is_null(), "changed: {res}");
    let res = t.set(json!([
        {"section": "Cap", "key": "K1", "value": null},
        {"section": "Cap", "key": "New", "value": "v"},
    ]));
    assert!(res["error"].is_null(), "one out, one in: {res}");
    // the zone's own writes count the same
    let refused = arenaown::set_settings(
        &mut t.zone,
        "Duel",
        "Alice",
        &[("Cap".into(), "Another".into(), Some("v".into()))],
    )
    .expect_err("past the limit");
    assert_eq!(refused.code, "limit_reached");
}

/// An owner past the limit (the operator dropped a typed entry they had a
/// value for) may still change or remove what they hold: only a write that
/// takes the count up past it is refused.
#[test]
fn an_owner_past_the_limit_still_changes_and_removes() {
    use oss_server::modules::zonelink::writes::ALL_SET_MAX;
    let mut t = T::new("OwnerSettings = all, Cap:Typed text 9\nWritesPerMinute = 65535");
    let res = t.set(one("Cap", "Typed", Some("t")));
    assert!(res["error"].is_null(), "{res}");
    let mut held = 0;
    while held < ALL_SET_MAX {
        let n = (ALL_SET_MAX - held).min(64);
        let batch: Value = (held..held + n)
            .map(|i| json!({"section": "Cap", "key": format!("K{i}"), "value": "v"}))
            .collect();
        let res = t.set(batch);
        assert!(res["error"].is_null(), "at {held}: {res}");
        held += n;
    }
    // the operator drops the typed entry: Cap:Typed is now one all opens
    let conf = t.dir.join("conf/global.conf");
    let text = std::fs::read_to_string(&conf).expect("global.conf");
    std::fs::write(&conf, text.replace(", Cap:Typed text 9", "")).expect("write");
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    std::fs::File::options()
        .write(true)
        .open(&conf)
        .and_then(|f| f.set_modified(later))
        .expect("mtime");
    t.zone.cfg.reload_changed();
    let (p, _) = arenaown::owner_policy(&t.zone);
    assert!(p.settings.is_empty(), "the typed entry is gone");
    // 1025 held: a change and a removal go through, an addition doesn't
    let res = t.set(one("Cap", "K3", Some("w")));
    assert!(res["error"].is_null(), "change: {res}");
    let res = t.set(one("Cap", "Typed", Some("u")));
    assert!(
        res["error"].is_null(),
        "change the one that was typed: {res}"
    );
    assert_eq!(t.code(one("Cap", "New", Some("v"))), "limit_reached");
    let res = t.set(one("Cap", "K4", None));
    assert!(res["error"].is_null(), "remove: {res}");
    // 1024 held: at the limit, still no addition
    assert_eq!(t.code(one("Cap", "New", Some("v"))), "limit_reached");
    let res = t.set(json!([
        {"section": "Cap", "key": "K5", "value": null},
        {"section": "Cap", "key": "New", "value": "v"},
    ]));
    assert!(res["error"].is_null(), "one out, one in: {res}");
}

/// `Brick:BrickSpan` is a setting an owner may write with `all`, and an
/// extreme one (the largest integer) drops a brick no longer than the map,
/// in every brick mode, where the sums on it once overflowed.
#[test]
fn an_owner_written_extreme_brick_span_drops_bricks_within_the_map() {
    let mut t = T::new("OwnerSettings = all");
    let res = t.set(one("Brick", "BrickSpan", Some("2147483647")));
    assert!(res["error"].is_null(), "{res}");
    let p = join_in(&mut t, "Bob", 0);
    let arena = t
        .zone
        .players
        .get(p)
        .and_then(|pl| pl.arena)
        .expect("in duel");
    for (n, mode) in ["BRICK_CAGE", "BRICK_VIE", "BRICK_AHEAD", "BRICK_LATERAL"]
        .into_iter()
        .enumerate()
    {
        let res = t.set(one("Brick", "BrickMode", Some(mode)));
        assert!(res["error"].is_null(), "{mode}: {res}");
        let before = oss_server::modules::bricks::live_bricks(&t.zone, arena).len();
        let mut buf = Vec::new();
        let at = 100 + 200 * i16::try_from(n).expect("small");
        DropBrick { x: at, y: at }.encode(&mut buf);
        t.zone.handle_packet(p, &buf);
        tick(&mut t);
        let live = oss_server::modules::bricks::live_bricks(&t.zone, arena);
        assert!(live.len() > before, "{mode}: a brick was dropped");
        for b in live {
            for c in [b.x1, b.y1, b.x2, b.y2] {
                assert!((0..1024).contains(&i32::from(c)), "{mode}: {b:?}");
            }
        }
    }
}

/// The limit on values by `all` is checked again when a write finishes:
/// two writes that each add one, begun together one short of the limit,
/// both pass when they begin, and the second is refused when it finishes.
#[test]
fn the_limit_is_exact_for_writes_in_flight_together() {
    use oss_server::modules::zonelink::writes::ALL_SET_MAX;
    let mut t = T::new("OwnerSettings = all\nWritesPerMinute = 65535");
    let mut held = 0;
    while held < ALL_SET_MAX - 1 {
        let n = (ALL_SET_MAX - 1 - held).min(64);
        let batch: Value = (held..held + n)
            .map(|i| json!({"section": "Cap", "key": format!("K{i}"), "value": "v"}))
            .collect();
        let res = t.set(batch);
        assert!(res["error"].is_null(), "at {held}: {res}");
        held += n;
    }
    let scopes = ["read".to_owned(), "arenas".to_owned()];
    let mut plans = Vec::new();
    for key in ["A", "B"] {
        let args: Map<String, Value> = serde_json::from_value(json!({
            "name": "duel",
            "changes": [{"section": "Cap", "key": key, "value": "v"}],
        }))
        .expect("args");
        let (begun, _) = arenaown::begin_write(
            &mut t.zone,
            &t.bindings,
            &scopes,
            plans.len(),
            &format!("w-{key}"),
            "set_arena_settings",
            "b_alice",
            &args,
        );
        match begun {
            Begun::Go(plan) => plans.push(plan),
            Begun::Done(res) => panic!("{key} refused when it began: {res:?}"),
        }
    }
    let mut codes = Vec::new();
    for plan in &plans {
        let (res, events) = arenaown::finish_write(&mut t.zone, &t.bindings, plan, Ok(None), None);
        arenaown::publish(&mut t.zone, &events);
        let res = serde_json::to_value(res).expect("res");
        codes.push(res["error"]["code"].as_str().map(str::to_owned));
        if let Some(limit) = res["error"]["limit"].as_str() {
            assert_eq!(limit, "settings", "{res}");
        }
    }
    assert_eq!(codes, [None, Some("limit_reached".to_owned())]);
    assert_eq!(t.setting("Cap", "A").as_deref(), Some("v"));
    assert_eq!(t.setting("Cap", "B"), None);
}

/// `Brick:BrickTime` at the largest integer keeps every brick of a drop:
/// a cage's later sides start a tick or more after now, and none of them
/// counts as expired when the next drops come.
#[test]
fn an_owner_written_extreme_brick_time_keeps_every_brick() {
    let mut t = T::new("OwnerSettings = all");
    for (k, v) in [("BrickTime", "2147483647"), ("BrickMode", "BRICK_CAGE")] {
        let res = t.set(one("Brick", k, Some(v)));
        assert!(res["error"].is_null(), "{k}: {res}");
    }
    let p = join_in(&mut t, "Bob", 0);
    let arena = t
        .zone
        .players
        .get(p)
        .and_then(|pl| pl.arena)
        .expect("in duel");
    // the third drop's expiry comes after the first two cages' last bricks
    for at in [100, 300, 500] {
        let mut buf = Vec::new();
        DropBrick { x: at, y: at }.encode(&mut buf);
        t.zone.handle_packet(p, &buf);
    }
    tick(&mut t);
    let live = oss_server::modules::bricks::live_bricks(&t.zone, arena);
    assert_eq!(live.len(), 12, "the three cages' four sides: {live:?}");
}

/// A module named in an owned arena by hand, whose section its owner wrote
/// into while the module did not run there, starts with a warning naming
/// the keys, for the operator (zone-link 0.27.0, Locked settings;
/// oss-server#714). Without such keys it starts without one.
#[test]
fn a_module_named_by_hand_over_owner_keys_tells_the_operator() {
    for owner_wrote in [true, false] {
        let mut t = T::build("OwnerSettings = all", TEMPLATE, &["lua"]);
        write(&t.dir, "lua/tagrules/main.lua", b"-- nothing to do\n");
        if owner_wrote {
            let res = t.set(one("TagRules", "Rounds", Some("9")));
            assert!(res["error"].is_null(), "{res}");
        }
        // staff name the module in the arena by hand
        let conf = t.dir.join("arenas/duel/arena.conf");
        let text = std::fs::read_to_string(&conf).expect("arena.conf");
        assert!(text.contains("[Lua]\nModules =\n"), "{text}");
        let text = text.replace("[Lua]\nModules =\n", "[Lua]\nModules = tagrules\n");
        std::fs::write(&conf, text).expect("arena.conf");
        oss_server::modules::arenaman::reload_config(&mut t.zone);
        let (_, log) = with_logs(|| join(&mut t, "Bob"));
        let warned: Vec<&Line> = log
            .iter()
            .filter(|l| l.target == "lua" && l.field("module") == Some("\"tagrules\""))
            .filter(|l| l.message.contains("owner set keys in its section"))
            .collect();
        if owner_wrote {
            assert_eq!(warned.len(), 1, "{log:?}");
            assert_eq!(warned[0].field("arena"), Some("duel"));
            assert_eq!(warned[0].field("keys"), Some("Rounds"));
        } else {
            assert!(warned.is_empty(), "{log:?}");
        }
    }
}

/// A settings write that began while a module's section was open, and
/// comes to its turn after the arena was given the module (as an op that
/// adds it does, clearing the section), is refused then: its value would
/// reach the module (zone-link 0.27.0; oss-server#714).
#[test]
fn a_write_in_flight_into_a_section_locked_since_is_refused() {
    let mut t = T::new("OwnerSettings = all");
    let args: Map<String, Value> = serde_json::from_value(json!({
        "name": "duel",
        "changes": one("TagRules", "Rounds", Some("9")),
    }))
    .expect("args");
    let scopes = ["read".to_owned(), "arenas".to_owned()];
    let (begun, _) = arenaown::begin_write(
        &mut t.zone,
        &t.bindings,
        &scopes,
        0,
        "w-late",
        "set_arena_settings",
        "b_alice",
        &args,
    );
    let Begun::Go(plan) = begun else {
        panic!("the write is taken while the section is open");
    };
    // the module is named in the arena before the write's turn
    let conf = t.dir.join("arenas/duel/arena.conf");
    let text = std::fs::read_to_string(&conf).expect("arena.conf");
    assert!(text.contains("[Lua]\nModules =\n"), "{text}");
    let text = text.replace("[Lua]\nModules =\n", "[Lua]\nModules = tagrules\n");
    std::fs::write(&conf, text).expect("arena.conf");
    oss_server::modules::arenaman::reload_config(&mut t.zone);
    let (res, _) = arenaown::finish_write(&mut t.zone, &t.bindings, &plan, Ok(None), None);
    let res = serde_json::to_value(res).expect("res");
    assert_eq!(res["error"]["code"], "forbidden", "{res}");
    assert_eq!(t.setting("TagRules", "Rounds"), None);
    let owner = arenaown::owner::section_keys(&t.zone, "duel", "TagRules");
    assert!(owner.is_empty(), "{owner:?}");
}

/// While a feature op holds the arena owner's files in its journal (an
/// op that clears a module's section there, whose rollback would put them
/// back), nothing else writes them, so the rollback can't lose a write: a
/// site's write and an in-zone one (`?ownerset`, the assistant) are
/// refused `busy`, and a pending map waits. Once the op is over each goes
/// through (oss-server#714).
#[test]
fn an_owner_write_waits_for_a_feature_op_holding_the_owner_files() {
    use oss_server::modules::features::{ops as fops, store};
    let mut t = T::build("OwnerSettings = all", TEMPLATE, &["features"]);
    // a map waiting for the arena to empty
    write(
        &t.dir,
        "arenas/duel/owner/pending/next.lvl",
        b"invented map",
    );
    let state = std::fs::read(t.dir.join("arenas/duel/owner.json")).unwrap_or_default();
    let mut state: Value = serde_json::from_slice(&state).unwrap_or_else(|_| json!({}));
    state["pending_map"] = json!({"name": "next.lvl", "size": 12, "sha256": "00"});
    write(
        &t.dir,
        "arenas/duel/owner.json",
        state.to_string().as_bytes(),
    );
    let p = fops::paths(&t.zone);
    let journal = store::Journal {
        op: "install_arena_feature".into(),
        id: "example.invented".into(),
        snapshot: vec![store::Saved {
            path: t.dir.join("arenas").join("duel").join("owner.json"),
            old: None,
        }],
        live: Vec::new(),
        added_dirs: Vec::new(),
        added_archive: None,
        stores: Vec::new(),
        modules: Vec::new(),
    };
    store::write_journal(&p, &journal).expect("journal");
    let greet = |v: &str| {
        vec![(
            "Misc".to_owned(),
            "GreetMessage".to_owned(),
            Some(v.to_owned()),
        )]
    };
    let res = t.set(one("Misc", "GreetMessage", Some("Hi")));
    assert_eq!(res["error"]["code"], "busy", "{res}");
    let in_zone = arenaown::set_settings(&mut t.zone, "duel", "Alice", &greet("Yo"));
    assert_eq!(in_zone.err().map(|e| e.code).as_deref(), Some("busy"));
    assert!(!arenaown::owner::apply_pending(&mut t.zone, "duel"));
    assert!(t.dir.join("arenas/duel/owner/pending/next.lvl").is_file());
    assert_eq!(t.setting("Misc", "GreetMessage").as_deref(), Some("Hello."));
    std::fs::remove_file(p.journal()).expect("journal gone");
    let res = t.set(one("Misc", "GreetMessage", Some("Hi")));
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(t.setting("Misc", "GreetMessage").as_deref(), Some("Hi"));
    let in_zone = arenaown::set_settings(&mut t.zone, "duel", "Alice", &greet("Yo"));
    assert!(in_zone.is_ok(), "{:?}", in_zone.err());
    assert_eq!(t.setting("Misc", "GreetMessage").as_deref(), Some("Yo"));
    assert!(arenaown::owner::apply_pending(&mut t.zone, "duel"));
    assert!(t.dir.join("arenas/duel/owner/next.lvl").is_file());
}

/// One captured `tracing` event.
#[derive(Clone, Debug)]
struct Line {
    target: String,
    message: String,
    fields: Vec<(String, String)>,
}

impl Line {
    fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Default)]
struct Rec {
    message: String,
    fields: Vec<(String, String)>,
}

impl Visit for Rec {
    fn record_debug(&mut self, f: &Field, v: &dyn std::fmt::Debug) {
        if f.name() == "message" {
            self.message = format!("{v:?}");
        } else {
            self.fields.push((f.name().to_owned(), format!("{v:?}")));
        }
    }
}

thread_local! {
    /// The lines this thread is capturing, while [`with_logs`] runs.
    static SINK: std::cell::RefCell<Option<Vec<Line>>> = const { std::cell::RefCell::new(None) };
}

/// A `tracing` layer that keeps each event in its thread's [`SINK`].
struct Capture;

impl<S: tracing::Subscriber> Layer<S> for Capture {
    fn on_event(&self, ev: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut r = Rec::default();
        ev.record(&mut r);
        SINK.with(|s| {
            if let Some(lines) = s.borrow_mut().as_mut() {
                lines.push(Line {
                    target: ev.metadata().target().to_owned(),
                    message: r.message,
                    fields: r.fields,
                });
            }
        });
    }
}

/// Runs `f` with every `tracing` event on this thread captured. One global
/// subscriber serves the whole binary, so no test's callsites are cached as
/// unwanted while another runs.
fn with_logs<R>(f: impl FnOnce() -> R) -> (R, Vec<Line>) {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ =
            tracing::subscriber::set_global_default(tracing_subscriber::registry().with(Capture));
    });
    SINK.with(|s| *s.borrow_mut() = Some(Vec::new()));
    let out = f();
    let lines = SINK.with(|s| s.borrow_mut().take()).unwrap_or_default();
    (out, lines)
}
