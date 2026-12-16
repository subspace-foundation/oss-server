//! Owner records saved under a name with a space at either end
//! (oss-server#348). Login names are trimmed since oss-server#336, so no
//! player matches such a name. On load, `arenaown` logs one warning per
//! padded owner or co-moderator, naming the arena and the role only, with
//! the step that fixes the record.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown;
use oss_server::runtime::ServerBuilder;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;

static NEXT: AtomicU64 = AtomicU64::new(0);

const GLOBAL: &[u8] = b"[Directory]\nName = Invented Zone\n";

const GROUPS: &[u8] = b"[default]\ncmd_go\n[arenaowner]\ncmd_go\n[arenacomod]\ncmd_go\n\
[sysop]\ncmd_go\nzonelink_arenas\ncmd_arenaowner\n";

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(dir: &Path, p: &str, data: &[u8]) {
    let p = dir.join(p);
    std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    std::fs::write(p, data).expect("write");
}

/// A zone folder with `staff` as its staff list. `duel` has a record when
/// `with_duel` is set, written as the zone saved it.
fn zone_dir(staff: &[u8], with_duel: Option<&str>) -> Dir {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("arenaown-padded-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let w = |p: &str, data: &[u8]| write(&dir, p, data);
    w("conf/global.conf", GLOBAL);
    w("conf/groupdef.conf", GROUPS);
    w("conf/staff.conf", staff);
    w(
        "conf/passwd.conf",
        b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
    );
    w("arenas/(default)/arena.conf", b"[Lua]\nModules =\n");
    w("arenas/base/arena.conf", b"[Lua]\nModules =\n");
    w("arena-templates/default/arena.conf", b"[Lua]\nModules =\n");
    if let Some(saved) = with_duel {
        w("data/arenas.json", saved.as_bytes());
    }
    Dir(dir)
}

fn build(dir: &Path) -> Zone {
    ServerBuilder::new(dir)
        .modules(DEFAULT_MODULES.iter().copied().chain(["arenaown"]))
        .build_zone()
        .expect("zone")
}

struct Capture(Arc<Mutex<Vec<String>>>);

struct Message(String);

impl tracing::field::Visit for Message {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: tracing::Subscriber> Layer<S> for Capture {
    fn on_event(&self, ev: &tracing::Event<'_>, _: Context<'_, S>) {
        if ev.metadata().target() != "arenaown" || *ev.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut m = Message(String::new());
        ev.record(&mut m);
        if let Ok(mut lines) = self.0.lock() {
            lines.push(m.0);
        }
    }
}

/// Builds the zone, collecting the `arenaown` warnings logged meanwhile.
fn load_logged(dir: &Path) -> (Zone, Vec<String>) {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let sub = tracing_subscriber::registry().with(Capture(Arc::clone(&sink)));
    let zone = tracing::subscriber::with_default(sub, || build(dir));
    let lines = sink.lock().map(|g| g.clone()).unwrap_or_default();
    (zone, lines)
}

/// A record for `duel`, owned by someone else, as `request_arena` makes one.
fn duel_record() -> String {
    let dir = zone_dir(b"[(global)]\nzone op = sysop\n", None);
    let mut zone = build(&dir.0);
    let bindings: std::collections::BTreeMap<String, String> =
        [("b_g".to_owned(), "Grace".to_owned())]
            .into_iter()
            .collect();
    let args: Map<String, Value> =
        serde_json::from_value(json!({"name": "duel", "pitch": "a place to duel"})).expect("args");
    let scopes = ["read".to_owned(), "arenas".to_owned()];
    let (res, _) = arenaown::answer(
        &mut zone,
        &bindings,
        &scopes,
        0,
        "r1",
        "request_arena",
        "b_g",
        &args,
    );
    let res = serde_json::to_value(res).expect("res");
    assert!(res["error"].is_null(), "{res}");
    drop(zone);
    std::fs::read_to_string(dir.0.join("data/arenas.json")).expect("saved book")
}

/// The record for `duel` with its owner and co-moderators replaced.
fn with_names(owner: &str, comods: &[&str]) -> String {
    let mut v: Value = serde_json::from_str(&duel_record()).expect("book");
    let r = &mut v["records"][0];
    assert_eq!(r["name"], "duel");
    r["owner"] = json!(owner);
    r["comods"] = json!(comods);
    v.to_string()
}

fn padded_lines(lines: &[String]) -> Vec<&String> {
    lines
        .iter()
        .filter(|l| l.starts_with("the record for"))
        .collect()
}

#[test]
fn a_padded_owner_and_co_moderator_are_warned_about_by_arena_only() {
    let dir = zone_dir(
        b"[(global)]\nzone op = sysop\n",
        Some(&with_names("nova ", &["dave ", "erin", " frank"])),
    );
    let (zone, lines) = load_logged(&dir.0);
    assert!(
        arenaown::has_record(&zone, "duel"),
        "the record still loads"
    );
    let got = padded_lines(&lines);
    assert_eq!(got.len(), 3, "{lines:#?}");
    // the same lines the function gives
    assert_eq!(
        got.iter().map(|l| l.as_str()).collect::<Vec<_>>(),
        arenaown::padded_name_warnings(&zone)
    );
    assert!(got[0].contains("duel") && got[0].contains("an owner"));
    assert!(got[0].contains("?arenaowner duel <player>"), "{}", got[0]);
    for l in &got[1..] {
        assert!(l.contains("duel") && l.contains("a co-moderator"), "{l}");
        assert!(l.contains("remove_arena_comod") && l.contains("add_arena_comod"));
    }
    for l in &got {
        for name in ["nova", "dave", "erin", "frank"] {
            assert!(!l.contains(name), "a warning shows {name:?}: {l}");
        }
    }
}

#[test]
fn trimmed_names_give_no_warning() {
    let dir = zone_dir(
        b"[(global)]\nzone op = sysop\n",
        Some(&with_names("nova", &["dave", "erin"])),
    );
    let (zone, lines) = load_logged(&dir.0);
    assert!(padded_lines(&lines).is_empty(), "{lines:#?}");
    assert!(arenaown::padded_name_warnings(&zone).is_empty());
}
