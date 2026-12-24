//! zone-link's owner scripts: an owner script's global table has none of
//! the globals zone-link leaves out (`require`, `timer`, `settings`,
//! `wallet`, `items`, `ledger`, `pstore`, `mm`, `npc`, `rpg`, `quest`,
//! `grants`, `server.send` and `server.send_large`), whatever the zone's
//! `[Grants] ScriptKinds` lists. A module that is not an owner script keeps
//! them.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use oss_sandbox::{Limits, Value};
use oss_server::lua::api::Shared;
use oss_server::lua::engine::Engine;
use oss_server::lua::grants::{GrantItem, GrantView};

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
