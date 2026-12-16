//! Owner groups in `staff.conf` that no record is behind (oss-server#339):
//! a player put in `arenaowner` or `arenacomod` in a section, and a
//! `[GroupPasswords]` entry for either group. On load, `arenaown` logs one
//! warning per entry, naming the section and the group only, never a
//! player or a password, with the step that brings the arena into the
//! book.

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

/// Serialises this file's tests. `tracing` caches, per log call site,
/// whether anyone listens; a test loading a zone with no subscriber can
/// store "nobody" for a call site at the moment another test's capturing
/// subscriber is being registered, and that test then misses its lines
/// (seen in CI: 1 of 3, then 0 of 3, warnings captured). One test at a time
/// leaves no such moment.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

const GLOBAL: &[u8] = b"[Directory]\nName = Invented Zone\n";

const GROUPS: &[u8] = b"[default]\ncmd_go\n[arenaowner]\ncmd_go\n[arenacomod]\ncmd_go\n\
[sysop]\ncmd_go\nzonelink_arenas\ncmd_arenaowner\n";

/// Player names and passwords the warnings must never show.
const SECRETS: [&str; 6] = [
    "Carol Keeper",
    "Dave Helper",
    "Erin Everywhere",
    "Frank Duelist",
    "ownerpass-a1",
    "comodpass-b2",
];

/// An owner line and a co-moderator line in `base`, an arena from the
/// configuration; an owner line in `(global)`; an owner line in `duel`,
/// which has a record; a staff line that isn't an owner group; and a
/// `[GroupPasswords]` entry for each owner group and one for another group.
const STAFF: &[u8] = b"[(global)]\nzone op = sysop\nErin Everywhere = ArenaOwner\n\
[base]\nCarol Keeper = arenaowner\nDave Helper = arenacomod\nplain mod = mod\n\
[duel]\nFrank Duelist = arenaowner\n\
[GroupPasswords]\narenaowner = ownerpass-a1\narenacomod = comodpass-b2\nmod = modpass-c3\n";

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
    let dir = std::env::temp_dir().join(format!("arenaown-staffconf-{}-{n}", std::process::id()));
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

fn staff_lines(lines: &[String]) -> Vec<&String> {
    lines
        .iter()
        .filter(|l| l.starts_with("staff.conf"))
        .collect()
}

fn assert_no_secrets(lines: &[&String]) {
    for l in lines {
        for s in SECRETS {
            assert!(
                !l.to_ascii_lowercase().contains(&s.to_ascii_lowercase()),
                "a warning shows {s:?}: {l}"
            );
        }
    }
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

#[test]
fn each_owner_group_entry_is_warned_about_by_arena_and_group_only() {
    let _serial = serial();
    let saved = duel_record();
    let dir = zone_dir(STAFF, Some(&saved));
    let (mut zone, lines) = load_logged(&dir.0);
    assert!(arenaown::has_record(&zone, "duel"));
    let direct = arenaown::staff_conf_warnings(&mut zone);
    let got: Vec<&String> = direct.iter().collect();
    assert_eq!(got.len(), 6, "{got:#?}");
    assert_no_secrets(&got);
    // each of them was logged at load
    for w in &got {
        assert!(
            staff_lines(&lines).contains(w),
            "not logged: {w}\n{lines:#?}"
        );
    }
    let has = |needle: &[&str]| got.iter().any(|l| needle.iter().all(|n| l.contains(n)));
    // an arena from the configuration: adopt it
    assert!(
        has(&["[base]", "arenaowner", "?arenaowner base <player>"]),
        "{got:#?}"
    );
    assert!(
        has(&[
            "[base]",
            "arenacomod",
            "?arenaowner base <player>",
            "add_arena_comod"
        ]),
        "{got:#?}"
    );
    // an arena with a record: the line only adds an owner the book doesn't name
    assert!(
        has(&["[duel]", "arenaowner", "already has a record"]),
        "{got:#?}"
    );
    // the zone-wide section, whatever the group's spelling
    assert!(
        has(&["[(global)]", "arenaowner", "?arenaowner <arena> <player>"]),
        "{got:#?}"
    );
    // a password for each owner group, not for other groups
    assert!(
        has(&["[GroupPasswords]", "for arenaowner", "remove the entry"]),
        "{got:#?}"
    );
    assert!(
        has(&["[GroupPasswords]", "for arenacomod", "remove the entry"]),
        "{got:#?}"
    );
    assert!(!got.iter().any(|l| l.contains("for mod:")), "{got:#?}");
}

#[test]
fn a_staff_list_without_owner_groups_gives_no_warning() {
    let _serial = serial();
    let dir = zone_dir(
        b"[(global)]\nzone op = sysop\n[base]\nplain mod = mod\n[GroupPasswords]\nmod = modpass-c3\n",
        None,
    );
    let (mut zone, lines) = load_logged(&dir.0);
    assert!(staff_lines(&lines).is_empty(), "{lines:#?}");
    assert!(arenaown::staff_conf_warnings(&mut zone).is_empty());
}
