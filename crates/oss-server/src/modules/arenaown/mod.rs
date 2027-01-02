//! `arenaown`: arenas that players own (zone-link 0.3.0 and 0.3.1, scope
//! `arenas`). Players ask for arenas through a linked site; this module
//! keeps the records and the arena log, makes an arena from its template
//! when its record becomes active, gives the owner group `arenaowner` in
//! their arena, keeps everyone out of suspended and archived arenas, and
//! archives arenas nobody has entered for `ArchiveAfterDays`. The protocol
//! side is [`crate::modules::zonelink::arenas`]; the link sends its ops here.
//!
//! `global.conf`:
//!
//! ```text
//! [Arenas]
//! Mode = auto              ; auto or approve
//! PerPlayer = 1            ; records one player may own (not declined)
//! PerDay = 5               ; requests in any 24 hours, from everyone
//! Templates = default      ; folders in zone/arena-templates; the first is the default
//! ArchiveAfterDays = 30    ; 0 never archives
//! Reserved =               ; names nobody may request, besides the built-in ones
//! OwnerControls =          ; arena controls allowed: privacy, restart, messages, discard
//! InvitesMax = 50          ; invite list size, 0-1000
//! MessagesMax = 5          ; timed messages per arena, 0-16
//! MessageMinSecs = 300     ; shortest time between sendings, 60-86400
//! RestartsPerHour = 4      ; restarts begun per arena per hour, 0-60
//! ```
//!
//! The records and the whole log are kept in `data/arenas.json`; what the
//! zone has seen of players, in `data/arenas-seen.json`.

pub mod controls;
pub mod owner;
pub mod owner_cmd;
pub mod settings_cmd;
mod timers;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::mpsc;

use crate::module::{Module, ModuleError};
use crate::modules::arenaman::{self, GoRequest};
use crate::modules::capman::Capabilities;
use crate::modules::core::{Action, PlayerAction};
use crate::modules::zonelink::arenas::{
    self, ArenaWorld, Book, Event, Kind, Policy, Record, State,
};
use crate::modules::zonelink::controls as controls_spec;
use crate::modules::zonelink::proto::{ErrorObj, Frame};
use crate::modules::zonelink::writes::{self, Begun, Fetched, OwnerPolicy, Plan};
use crate::player::{Player, PlayerId, PlayerStatus};
use crate::registry::{Owner, Scope};
use crate::time::Ticks;
use crate::zone::Zone;

/// Where the records, the log and what the zone remembers of players live.
const STATE_FILE: &str = "data/arenas.json";
/// Where templates live.
const TEMPLATES: &str = "arena-templates";
/// The arena players are sent to when theirs closes.
const DEFAULT_ARENA: &str = "0";
/// How often the zone looks for arenas to archive and saves what it saw,
/// in ticks (one minute).
const SWEEP: u64 = 6000;
/// How often arenas with a pending map are looked at, in ticks.
const PENDING_CHECK: u64 = 100;

/// The records and the log: written durably, on the game thread, after
/// each change (a few a day; never trimmed).
#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    records: Vec<Record>,
    log: Vec<Event>,
    /// Since zone-link 0.16.0, the arenas' controls.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    controls: BTreeMap<String, crate::modules::zonelink::controls::Controls>,
    /// Since zone-link 0.21.0, the players' own limits.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    limits: BTreeMap<String, u32>,
}

/// What the zone has seen of players, kept apart from the records: when
/// each owned arena was last entered, and the players that have logged in
/// (for `transfer_arena`), with when they last did. Written off the game
/// thread, once a minute at most, only when it changed. A damaged file is
/// only a warning: it holds no decisions.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Seen {
    #[serde(default)]
    entered: BTreeMap<String, u64>,
    #[serde(default)]
    known: BTreeMap<String, u64>,
}

/// The most player names `Seen` keeps; the ones not seen for longest go
/// first.
pub const MAX_KNOWN: usize = 100_000;

impl Seen {
    fn login(&mut self, name: String, at: u64) {
        self.known.insert(name, at);
        if self.known.len() > MAX_KNOWN {
            let mut by_age: Vec<(u64, String)> =
                self.known.iter().map(|(n, t)| (*t, n.clone())).collect();
            by_age.sort();
            for (_, n) in by_age.into_iter().take(self.known.len() - MAX_KNOWN) {
                self.known.remove(&n);
            }
        }
    }
}

/// A site's connection that gets the arena log as it grows.
struct Sub {
    id: u64,
    tx: mpsc::UnboundedSender<Frame>,
    /// The highest `seq` sent on it.
    last: u64,
    /// The site reads `changed` events (`ready.arena_changes`).
    changes: bool,
}

/// Writes [`Seen`] on its own thread, the newest copy only; finishes the
/// last write when dropped.
struct SeenWriter {
    tx: Option<std::sync::mpsc::Sender<Vec<u8>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SeenWriter {
    fn start(path: PathBuf) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let thread = std::thread::Builder::new()
            .name("arenaown-seen".into())
            .spawn(move || {
                while let Ok(mut bytes) = rx.recv() {
                    while let Ok(newer) = rx.try_recv() {
                        bytes = newer;
                    }
                    if let Err(e) = write_durably(&path, &bytes) {
                        tracing::warn!(target: "arenaown", file = %path.display(), "can't save what the zone has seen of players: {e}");
                    }
                }
            })
            .ok();
        Self {
            tx: Some(tx),
            thread,
        }
    }

    fn write(&self, bytes: Vec<u8>) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(bytes);
        }
    }
}

impl Drop for SeenWriter {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The module's state, a zone resource.
pub struct ArenaOwn {
    book: Book,
    seen: Seen,
    file: Option<PathBuf>,
    seen_writer: Option<SeenWriter>,
    /// `seen` changed since it was last written.
    seen_dirty: bool,
    subs: Vec<Sub>,
    next_sub: u64,
    /// When owner writes were begun, by arena, within the last minute.
    begun: BTreeMap<String, Vec<u64>>,
    /// Arenas with a map waiting for them to empty.
    pending: BTreeSet<String>,
    /// The arena controls' restarts, messages due and warnings.
    running: controls::Running,
}

impl ArenaOwn {
    /// The records and the log.
    pub fn book(&self) -> &Book {
        &self.book
    }

    fn save_book(&self) {
        let Some(p) = &self.file else { return };
        let saved = Saved {
            records: self.book.records.values().cloned().collect(),
            log: self.book.log.clone(),
            controls: self.book.controls.clone(),
            limits: self.book.limits.clone(),
        };
        let written = serde_json::to_vec(&saved)
            .map_err(std::io::Error::other)
            .and_then(|b| write_durably(p, &b));
        if let Err(e) = written {
            tracing::error!(target: "arenaown", file = %p.display(), "can't save the arena records: {e}");
        }
    }

    fn save_seen(&mut self) {
        self.seen_dirty = false;
        // only owned arenas' times are worth keeping
        let book = &self.book;
        self.seen
            .entered
            .retain(|a, _| book.records.contains_key(a));
        if let (Some(w), Ok(b)) = (&self.seen_writer, serde_json::to_vec(&self.seen)) {
            w.write(b);
        }
    }
}

fn write_durably(p: &Path, bytes: &[u8]) -> std::io::Result<()> {
    crate::modules::features::store::write_durably(p, bytes)
}

fn seen_path(p: &Path) -> PathBuf {
    p.with_file_name("arenas-seen.json")
}

fn load_file(p: &Path) -> Result<Saved, String> {
    match std::fs::read(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Saved::default()),
        Err(e) => Err(e.to_string()),
        Ok(bytes) => {
            let s: Saved = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            let ordered = s.log.windows(2).all(|w| w[1].seq == w[0].seq + 1)
                && s.log.first().is_none_or(|e| e.seq == 1);
            if !ordered || !s.records.iter().all(Record::valid) || !s.log.iter().all(Event::valid) {
                return Err("records or the log are damaged".into());
            }
            Ok(s)
        }
    }
}

fn load_seen(p: &Path) -> Seen {
    match std::fs::read(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Seen::default(),
        Err(e) => {
            tracing::warn!(target: "arenaown", file = %p.display(), "can't read what the zone has seen of players: {e}; starting afresh");
            Seen::default()
        }
        Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
            tracing::warn!(target: "arenaown", file = %p.display(), "what the zone has seen of players is damaged: {e}; starting afresh");
            Seen::default()
        }),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A zone resource that fixes the time the arena ops read, in seconds:
/// for tests and the conformance vectors.
pub struct FixedNow(pub u64);

fn now_in(zone: &Zone) -> u64 {
    zone.res.get::<FixedNow>().map_or_else(now, |n| n.0)
}

/// Sets when owner writes were begun for the arena (the per-minute limit's
/// count): for tests and the conformance vectors.
pub fn set_begun(zone: &mut Zone, arena: &str, times: Vec<u64>) {
    if let Some(s) = zone.res.get_mut::<ArenaOwn>() {
        s.begun.insert(arena.to_owned(), times);
    }
}

/// When owner writes, owner feature ops and `set_bots` were begun for the
/// arena within the last minute; `None` when the zone doesn't run arenaown.
pub fn begun_times(zone: &Zone, arena: &str) -> Option<Vec<u64>> {
    let s = zone.res.get::<ArenaOwn>()?;
    Some(s.begun.get(arena).cloned().unwrap_or_default())
}

/// Notes that one was begun for the arena at `at`; false when the zone
/// doesn't run arenaown.
pub fn note_begun(zone: &mut Zone, arena: &str, at: u64) -> bool {
    let Some(s) = zone.res.get_mut::<ArenaOwn>() else {
        return false;
    };
    let times = s.begun.entry(arena.to_owned()).or_default();
    times.retain(|&t| t + 60 > at);
    times.push(at);
    true
}

/// Takes the book out for a pure step (empty without arenaown); give it
/// back with [`put_book`].
pub fn take_book(zone: &mut Zone) -> Book {
    zone.res
        .get_mut::<ArenaOwn>()
        .map(|s| std::mem::take(&mut s.book))
        .unwrap_or_default()
}

/// Gives back the book [`take_book`] took.
pub fn put_book(zone: &mut Zone, book: Book) {
    if let Some(s) = zone.res.get_mut::<ArenaOwn>() {
        s.book = book;
    }
}

/// The current time as the arena ops see it, in seconds.
pub fn now_secs(zone: &Zone) -> u64 {
    now_in(zone)
}

// ---- the zone-arena audit log (zone-link 0.25.0) ------------------------------

/// The zone's local log of the ops on its zone arenas, beside the feature
/// ops' audit log, one JSON object a line. Nothing over the link removes
/// or changes it.
pub const ZONE_ARENA_LOG: &str = "data/zone-arenas.log";

/// One line of [`ZONE_ARENA_LOG`]: an op that named a zone arena and
/// reached the `forbidden` check (step 7 of Authorizing a request), done or
/// refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZoneArenaAudit {
    /// Seconds since the Unix epoch.
    pub time: u64,
    /// The zone-link binding.
    pub binding: String,
    /// Its player's name, when the binding has one.
    pub player: Option<String>,
    pub op: String,
    /// The arena, in lower case.
    pub arena: String,
    /// `done` or the error code.
    pub result: String,
}

/// The errors of steps 1 to 5 of Authorizing a request: an op refused
/// with one of these never reached the `forbidden` check.
const BEFORE_FORBIDDEN: &[&str] = &[
    "unknown_op",
    "scope_denied",
    "unknown_binding",
    "bad_request",
    "not_found",
];

/// Whether `name` (lower case) is a zone arena now: it exists and has no
/// record but declined ones.
pub fn is_zone_arena(zone: &mut Zone, name: &str) -> bool {
    let book = take_book(zone);
    let none = BTreeMap::new();
    let zone_arena = matches!(
        arenas::target(
            &book,
            &mut World {
                zone,
                bindings: &none
            },
            name
        ),
        Some(arenas::Target::Zone)
    );
    put_book(zone, book);
    zone_arena
}

/// Appends a line to the zone-arena audit log and flushes it; a failure is
/// logged, the op's answer stands.
fn append_zone_audit(zone: &Zone, line: &ZoneArenaAudit) {
    let Some(dir) = &zone.dir else {
        return;
    };
    let path = dir.root().join(ZONE_ARENA_LOG);
    let written = (|| -> std::io::Result<()> {
        use std::io::Write;
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        let mut text = serde_json::to_vec(line).map_err(std::io::Error::other)?;
        text.push(b'\n');
        f.write_all(&text)?;
        f.sync_all()
    })();
    if let Err(e) = written {
        tracing::error!(target: "arenaown", arena = %line.arena, op = %line.op, "can't write the zone-arena audit log: {e}");
    }
}

/// Keeps an op from the link that named an arena in `args["name"]` in the
/// zone-arena audit log, when that arena is a zone arena and the op reached
/// the `forbidden` check: `error` is its error code, `None` when it was
/// done. The owner writes, `arena_content`, the control ops and the owner
/// feature ops call this once each, with their outcome.
pub fn audit_zone_arena(
    zone: &mut Zone,
    bindings: &BTreeMap<String, String>,
    binding: &str,
    op: &str,
    args: &Map<String, Value>,
    error: Option<&str>,
) {
    if error.is_some_and(|e| BEFORE_FORBIDDEN.contains(&e)) {
        return;
    }
    let Some(arena) = args
        .get("name")
        .and_then(Value::as_str)
        .and_then(arenas::arena_name)
    else {
        return;
    };
    if !is_zone_arena(zone, &arena) {
        return;
    }
    let line = ZoneArenaAudit {
        time: now_in(zone),
        binding: binding.to_owned(),
        player: bindings.get(binding).cloned(),
        op: op.to_owned(),
        arena,
        result: error.unwrap_or("done").to_owned(),
    };
    append_zone_audit(zone, &line);
}

/// The zone-arena audit log, oldest first; lines that don't parse are
/// skipped.
pub fn read_zone_audit(zone: &Zone) -> Vec<ZoneArenaAudit> {
    let Some(dir) = &zone.dir else {
        return Vec::new();
    };
    std::fs::read_to_string(dir.root().join(ZONE_ARENA_LOG))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// The error code of a `res`, `None` when it is `ok`.
fn res_code(f: &Frame) -> Option<String> {
    match f {
        Frame::Res { error: Some(e), .. } => Some(e.code.clone()),
        _ => None,
    }
}

/// What owners may write (`[Arenas]`, zone-link 0.4.0), with the words for
/// each owner setting (`[OwnerSettingText]`, 0.14.0), and warnings for
/// values and entries the zone ignores.
pub fn owner_policy(zone: &Zone) -> (OwnerPolicy, Vec<String>) {
    let g = zone.cfg.global();
    let (mut policy, mut warn) =
        OwnerPolicy::from_settings(|k| g.get("Arenas", k).map(str::to_owned));
    // zone-link 0.31.0: OwnerSettings1, numbers above 16, and any other
    // OwnerSettings<n> the zone never reads, whatever its number
    warn.extend(writes::unread_owner_settings_keys(g.iter().filter_map(
        |(k, _)| {
            let (section, key) = k.split_once(':')?;
            section.eq_ignore_ascii_case("Arenas").then_some(key)
        },
    )));
    let text = g.iter().filter_map(|(k, v)| {
        let (section, key) = k.split_once(':')?;
        section
            .eq_ignore_ascii_case("OwnerSettingText")
            .then_some((key, v))
    });
    warn.extend(policy.read_text(text));
    // zone-link 0.27.0: the zone's own modules lock their sections in every
    // arena, so what names one is dropped, and the operator told
    let loaded: Vec<&str> = zone.modules.loaded().collect();
    warn.extend(policy.drop_module_sections(&loaded));
    (policy, warn)
}

/// The policy in `[Arenas]`, and warnings for values that aren't valid.
pub fn policy(zone: &Zone) -> (Policy, Vec<String>) {
    let g = zone.cfg.global();
    Policy::from_settings(|k| g.get("Arenas", k).map(str::to_owned))
}

/// Whether `player` owns the arena of base name `arena`, with an active
/// record.
pub fn owns_active(zone: &Zone, player: &str, arena: &str) -> bool {
    let Some(s) = zone.res.get::<ArenaOwn>() else {
        return false;
    };
    let arena = arena.to_ascii_lowercase();
    s.book
        .records
        .get(&arena)
        .is_some_and(|r| r.state == State::Active && r.owner.eq_ignore_ascii_case(player))
}

/// Whether `player` is a co-moderator of the arena of base name `arena`,
/// with an active record (zone-link 0.10.0).
pub fn helps_active(zone: &Zone, player: &str, arena: &str) -> bool {
    let Some(s) = zone.res.get::<ArenaOwn>() else {
        return false;
    };
    s.book
        .records
        .get(&arena.to_ascii_lowercase())
        .is_some_and(|r| r.comod_active(player))
}

/// Whether the arena of base name `arena` has a record: it is an owner
/// arena, in any state.
pub fn has_record(zone: &Zone, arena: &str) -> bool {
    zone.res
        .get::<ArenaOwn>()
        .is_some_and(|s| s.book.records.contains_key(&arena.to_ascii_lowercase()))
}

/// Whether the arena of base name `arena` has a record that is not
/// declined: an owner's arena, not a zone arena (zone-link 0.25.0).
pub fn has_standing_record(zone: &Zone, arena: &str) -> bool {
    zone.res.get::<ArenaOwn>().is_some_and(|s| {
        s.book
            .records
            .get(&arena.to_ascii_lowercase())
            .is_some_and(|r| r.state != State::Declined)
    })
}

/// Whether the arena `name` (lower case) exists: running now, or with a
/// configuration folder, which for a public arena (a name of digits only)
/// is the public arenas' own folder.
fn exists_now(zone: &Zone, name: &str) -> bool {
    if zone
        .arenas
        .iter()
        .any(|a| a.name.eq_ignore_ascii_case(name))
    {
        return true;
    }
    let base = owner::base_of(name);
    zone.dir.as_ref().is_some_and(|d| {
        crate::config::search::is_valid_path(&base) && d.root().join("arenas").join(&base).is_dir()
    })
}

/// Whether `player` owns any arena with an active record.
pub fn owns_any_active(zone: &Zone, player: &str) -> bool {
    zone.res.get::<ArenaOwn>().is_some_and(|s| {
        s.book
            .records
            .values()
            .any(|r| r.state == State::Active && r.owner.eq_ignore_ascii_case(player))
    })
}

/// Whether nobody may enter the arena of base name `arena`: its record is
/// suspended or archived.
pub fn is_closed(zone: &Zone, arena: &str) -> bool {
    zone.res.get::<ArenaOwn>().is_some_and(|s| {
        s.book
            .records
            .get(&arena.to_ascii_lowercase())
            .is_some_and(|r| matches!(r.state, State::Suspended | State::Archived))
    })
}

/// Records naming an owner or co-moderator with a space at either end of
/// the name (oss-server#348), one warning per name: a login name is trimmed
/// (oss-server#336), so no player matches it. A warning names the arena and
/// the role, never the name, with the step that fixes the record.
pub fn padded_name_warnings(zone: &Zone) -> Vec<String> {
    let Some(s) = zone.res.get::<ArenaOwn>() else {
        return Vec::new();
    };
    let padded = |n: &str| n.trim() != n;
    let mut warnings = Vec::new();
    for r in s.book.records.values() {
        if padded(&r.owner) {
            warnings.push(format!(
                "the record for {} names an owner with a space at the start or end of the \
                 name, which no login matches since names are trimmed: run ?arenaowner {} \
                 <player> with the name as the player types it",
                r.name, r.name
            ));
        }
        for _ in r.comods.iter().flatten().filter(|c| padded(c)) {
            warnings.push(format!(
                "the record for {} names a co-moderator with a space at the start or end of \
                 the name, which no login matches since names are trimmed: the owner removes \
                 it with remove_arena_comod and adds the name again with add_arena_comod",
                r.name
            ));
        }
    }
    warnings
}

/// One warning for each `conf/staff.conf` entry that grants `arenaowner` or
/// `arenacomod` with no record behind it: a player put in either group in a
/// section, and a `[GroupPasswords]` entry for either group (oss-server#339).
/// Such a player acts as an owner in game, but no record names them, so a
/// linked site shows them as staff and refuses their owner writes. A
/// warning names the section and the group only, never a player or a
/// password, and says how to bring the arena into the book.
pub fn staff_conf_warnings(zone: &mut Zone) -> Vec<String> {
    let Some(staff) = zone.cfg.open(None, "staff.conf").ok() else {
        return Vec::new();
    };
    let owner_group = |g: &str| {
        [arenas::OWNER_GROUP, arenas::COMOD_GROUP]
            .into_iter()
            .find(|o| o.eq_ignore_ascii_case(g.trim()))
    };
    let mut warnings = Vec::new();
    for (key, value) in staff.iter() {
        let Some((section, name)) = key.rsplit_once(':') else {
            continue;
        };
        if section.eq_ignore_ascii_case("GroupPasswords") {
            if let Some(g) = owner_group(name) {
                warnings.push(format!(
                    "staff.conf [GroupPasswords] has a password for {g}: whoever types it \
                     (?grplogin) gets {g} with no record behind it; \
                     remove the entry and give arenas owners with ?arenaowner; \
                     see docs/arenaown.md"
                ));
            }
            continue;
        }
        let Some(g) = owner_group(value) else {
            continue;
        };
        let global = section.eq_ignore_ascii_case(super::capman::GLOBAL_SECTION);
        let fix = if global && g == arenas::OWNER_GROUP {
            "for each arena they should own, run ?arenaowner <arena> <player>, \
             then remove the line"
                .to_owned()
        } else if global {
            "each arena's owner names co-moderators with add_arena_comod; \
             remove the line"
                .to_owned()
        } else if has_record(zone, section) {
            "the book already has a record for this arena: remove the line, \
             and use transfer_arena or add_arena_comod if the record should change"
                .to_owned()
        } else if g == arenas::OWNER_GROUP {
            format!("run ?arenaowner {section} <player>, then remove the line")
        } else {
            format!(
                "give the arena an owner with ?arenaowner {section} <player>, \
                 who names co-moderators with add_arena_comod, then remove the line"
            )
        };
        warnings.push(format!(
            "staff.conf [{section}] puts a player in {g} with rights no record names \
             (a linked site doesn't show them as its owner): {fix}; \
             see docs/arenaown.md"
        ));
    }
    warnings.sort();
    warnings
}

// ---- the zone, as the arena ops see it ---------------------------------------

/// The live zone as the arena ops see it (and the bot ops, which add to
/// it).
pub(crate) struct World<'a> {
    pub(crate) zone: &'a mut Zone,
    pub(crate) bindings: &'a BTreeMap<String, String>,
}

impl ArenaWorld for World<'_> {
    fn binding(&mut self, id: &str) -> Option<String> {
        self.bindings.get(id).cloned()
    }

    fn has_global_cap(&mut self, player: &str, cap: &str) -> bool {
        self.zone
            .iface::<dyn Capabilities>()
            .is_some_and(|cm| cm.has_capability_by_name(self.zone, player, cap))
    }

    fn has_arena_cap(&mut self, player: &str, arena: &str, cap: &str) -> bool {
        // the record's group only in its own arena, not in numbered copies.
        // The arena and bot ops take the book out while they decide, so a
        // record's group reaches them only as its grant (`rights::granted`,
        // its own arena only), and this adds the zone-wide and staff list
        // groups.
        let Some(cm) = self.zone.iface::<dyn Capabilities>() else {
            return false;
        };
        let base = crate::arena::basename(arena);
        cm.has_link_capability(self.zone, player, &base, arena, cap)
    }

    fn arenas(&mut self) -> Vec<String> {
        let mut out: BTreeSet<String> = self
            .zone
            .arenas
            .iter()
            .map(|a| a.name.to_ascii_lowercase())
            .collect();
        out.extend(arena_dirs(self.zone));
        out.into_iter().collect()
    }

    fn exists(&mut self, arena: &str) -> bool {
        self.arenas().iter().any(|a| a == arena) || exists_now(self.zone, arena)
    }

    fn occupied(&mut self, arena: &str) -> bool {
        let ids: Vec<_> = self
            .zone
            .arenas
            .iter()
            .filter(|a| a.basename.eq_ignore_ascii_case(arena))
            .map(|a| a.id)
            .collect();
        self.zone.players.iter().any(|p| in_or_entering(p, &ids))
    }

    fn knows(&mut self, name: &str) -> bool {
        self.zone
            .res
            .get::<ArenaOwn>()
            .is_some_and(|s| s.seen.known.contains_key(name))
            || self.bindings.values().any(|b| b.eq_ignore_ascii_case(name))
            || self
                .zone
                .players
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case(name))
    }

    fn now(&mut self) -> u64 {
        now_in(self.zone)
    }

    fn begun(&mut self, arena: &str) -> Vec<u64> {
        begun_times(self.zone, arena).unwrap_or_default()
    }

    fn begin(&mut self, arena: &str, at: u64) {
        note_begun(self.zone, arena, at);
    }

    fn create(&mut self, record: &Record) -> Result<(), String> {
        let Some(dir) = &self.zone.dir else {
            return Ok(());
        };
        let made = copy_template(dir.root(), &record.template, &record.name);
        forget_arena_dirs(self.zone);
        made
    }

    fn close(&mut self, name: &str) {
        send_out(self.zone, name);
    }

    fn arena_live(&mut self, arena: &str) -> bool {
        controls::is_live(self.zone, arena)
    }

    fn disable_scripts(&mut self, arena: &str) -> Result<(), String> {
        owner::disable_scripts(self.zone, arena)
    }

    fn restarts(&mut self, arena: &str) -> Vec<u64> {
        self.zone
            .res
            .get::<ArenaOwn>()
            .and_then(|s| s.running.restarts.get(arena).cloned())
            .unwrap_or_default()
    }

    fn begin_restart(&mut self, arena: &str, at: u64) {
        if let Some(s) = self.zone.res.get_mut::<ArenaOwn>() {
            let times = s.running.restarts.entry(arena.to_owned()).or_default();
            times.retain(|&t| t + controls_spec::RESTART_WINDOW > at);
            times.push(at);
        }
    }

    fn restart(&mut self, arena: &str) -> Result<(), ErrorObj> {
        if controls::restart(self.zone, arena) {
            Ok(())
        } else {
            Err(ErrorObj::new(
                "internal",
                "The arena couldn't restart; try again later.",
            ))
        }
    }

    fn controls_changed(
        &mut self,
        arena: &str,
        old: &controls_spec::Controls,
        new: &controls_spec::Controls,
    ) {
        if let Some(s) = self.zone.res.get_mut::<ArenaOwn>() {
            s.running
                .changes
                .push((arena.to_owned(), old.clone(), new.clone()));
        }
    }
}

/// Sets when `restart_arena` ops were begun for the arena (the hourly
/// limit's count): for tests and the conformance vectors.
pub fn set_restarts(zone: &mut Zone, arena: &str, times: Vec<u64>) {
    if let Some(s) = zone.res.get_mut::<ArenaOwn>() {
        s.running.restarts.insert(arena.to_owned(), times);
    }
}

/// The folders under `arenas/` as last read, in lower case, and when: the
/// arena read ops ask for them on the game thread for every request, so one
/// read serves for [`ARENA_DIRS_TICKS`], or until this module makes an arena.
#[derive(Default)]
struct ArenaDirs(Option<(Ticks, Vec<String>)>);

/// How long a read of `arenas/` serves: a second of host time.
const ARENA_DIRS_TICKS: u64 = 100;

/// The zone's arena folders, read at most once a second.
fn arena_dirs(zone: &mut Zone) -> Vec<String> {
    let now = zone.now();
    if let Some((at, names)) = &zone.res.get_or_default::<ArenaDirs>().0
        && now.0 < at.0 + ARENA_DIRS_TICKS
    {
        return names.clone();
    }
    let mut names = Vec::new();
    if let Some(dir) = &zone.dir
        && let Ok(rd) = std::fs::read_dir(dir.root().join("arenas"))
    {
        for e in rd.flatten() {
            if e.path().is_dir() {
                names.push(e.file_name().to_string_lossy().to_ascii_lowercase());
            }
        }
    }
    zone.res.get_or_default::<ArenaDirs>().0 = Some((now, names.clone()));
    names
}

/// The next read of `arenas/` reads the folder again.
fn forget_arena_dirs(zone: &mut Zone) {
    zone.res.get_or_default::<ArenaDirs>().0 = None;
}

/// Copies `zone/arena-templates/<template>/` to `arenas/<name>/`, through a
/// temporary folder so a half-made arena never appears.
fn copy_template(root: &Path, template: &str, name: &str) -> Result<(), String> {
    let from = root.join(TEMPLATES).join(template);
    if !from.is_dir() {
        return Err(format!("there is no template {template}"));
    }
    let to = root.join("arenas").join(name);
    if to.exists() {
        return Err(format!("arenas/{name} already exists"));
    }
    let tmp = root.join("arenas").join(format!(".{name}.making"));
    let _ = std::fs::remove_dir_all(&tmp);
    if let Err(e) = copy_dir(&from, &tmp) {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e.to_string());
    }
    std::fs::rename(&tmp, &to).map_err(|e| {
        let _ = std::fs::remove_dir_all(&tmp);
        e.to_string()
    })
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let t = e.file_type()?;
        if t.is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()))?;
        } else if t.is_file() {
            std::fs::copy(e.path(), to.join(e.file_name()))?;
        }
    }
    Ok(())
}

/// Whether `p` is in one of the arenas `ids` or on their way into one:
/// asked for it and waiting to go in, or partway in, past its pre-enter
/// check (oss-server#706). A player leaving the zone is neither.
fn in_or_entering(p: &Player, ids: &[crate::arena::ArenaId]) -> bool {
    let among = |a: Option<crate::arena::ArenaId>| a.is_some_and(|a| ids.contains(&a));
    let here = matches!(
        p.status,
        PlayerStatus::DoFreqAndArenaSync
            | PlayerStatus::WaitArenaSync1
            | PlayerStatus::ArenaRespAndCbs
            | PlayerStatus::Playing
    );
    let leaving_zone = matches!(
        p.status,
        PlayerStatus::LeavingZone | PlayerStatus::WaitGlobalSync2 | PlayerStatus::TimeWait
    );
    (among(p.arena) && here) || (among(p.new_arena) && !leaving_zone)
}

/// Sends everyone in the arena of base name `arena` to the default arena.
/// A player on their way in is kept out by the pre-enter check, or, if
/// they were already past it, sent out once they are in (oss-server#706).
fn send_out(zone: &mut Zone, arena: &str) {
    let ids: Vec<_> = zone
        .arenas
        .iter()
        .filter(|a| a.basename.eq_ignore_ascii_case(arena))
        .map(|a| a.id)
        .collect();
    let here: Vec<PlayerId> = ids
        .into_iter()
        .flat_map(|id| zone.players.in_arena(id).map(|p| p.id).collect::<Vec<_>>())
        .collect();
    for p in here {
        send_one_out(zone, p, arena);
    }
}

/// Sends `p` to the default arena, telling them the arena `arena` closed.
fn send_one_out(zone: &mut Zone, p: PlayerId, arena: &str) {
    let Some(req) = zone.players.get(p).map(|x| GoRequest {
        name: DEFAULT_ARENA.to_owned(),
        ship: x.ship,
        resolution: x.resolution,
        want_all_lvz: x.want_all_lvz,
        accept_audio: x.accept_audio,
        obscenity_filter: x.obscenity_filter,
    }) else {
        return;
    };
    tell(zone, p, &format!("Arena {arena} has closed."));
    arenaman::go(zone, p, req);
}

fn tell(zone: &mut Zone, p: PlayerId, text: &str) {
    if let Some(chat) = zone.iface::<dyn crate::modules::chat::Chat>() {
        chat.send_message(zone, p, text);
    }
}

fn arena_message(zone: &mut Zone, arena: crate::arena::ArenaId, text: &str) {
    if let Some(chat) = zone.iface::<dyn crate::modules::chat::Chat>() {
        chat.send_arena_message(zone, arena, text);
    }
}

/// Keeps players out of a suspended or archived arena: sends them to
/// another arena that is open, as `arenaperm` does, or out of the zone when
/// there is none.
fn on_pre_enter(zone: &mut Zone, player: PlayerId, arena: crate::arena::ArenaId) {
    let Some(base) = zone.arenas.get(arena).map(|a| a.basename.clone()) else {
        return;
    };
    if !is_closed(zone, &base) {
        controls::refuse(zone, player, arena, &base);
        return;
    }
    tell(zone, player, &format!("Arena {base} is closed."));
    tracing::info!(target: "arenaown", arena = %base, pid = player.0, "kept out of a closed arena");
    keep_out(zone, player, arena);
}

/// Whether `player` may stay in the arena of base name `base` as far as
/// arena ownership goes: it is not suspended or archived, and not invite
/// only to them.
pub fn open_to(zone: &mut Zone, player: PlayerId, base: &str) -> bool {
    !is_closed(zone, base) && controls::may_be_in(zone, player, base)
}

/// Whether a player refused one arena may be sent to `arena` instead: the
/// one rule every module that sends a refused player elsewhere follows
/// (`arenaown`, `arenaperm` and the required packs of `extension`). The
/// arena must be [`open_to`] them; where `arenaperm` runs, its
/// `General:NeedCap` must be one they have; and they must have its
/// required packs. Sending them where any one of those refuses them would
/// only send them on again, or leave them where they may not be
/// (oss-server#724, #729, #732). The caller checks that `arena` is running.
pub fn may_stay(zone: &mut Zone, player: PlayerId, arena: crate::arena::ArenaId) -> bool {
    let Some(base) = zone.arenas.get(arena).map(|a| a.basename.clone()) else {
        return false;
    };
    open_to(zone, player, &base)
        && (!zone.modules.is_loaded("arenaperm")
            || crate::modules::arenaperm::has_permission(zone, player, arena))
        && crate::modules::extension::packs_ok(zone, player, arena)
}

/// Sends a player who may not enter `arena` to another arena they may stay
/// in ([`may_stay`]), as `arenaperm` does, or out of the zone when there is
/// none: a public arena first, then any other. The caller logs why.
fn keep_out(zone: &mut Zone, player: PlayerId, arena: crate::arena::ArenaId) {
    let base = zone
        .arenas
        .get(arena)
        .map(|a| a.basename.clone())
        .unwrap_or_default();
    let mut open: Vec<(crate::arena::ArenaId, String)> = zone
        .arenas
        .iter()
        .filter(|a| a.id != arena && a.status == crate::arena::ArenaStatus::Running)
        .map(|a| (a.id, a.basename.clone()))
        .collect();
    open.sort_by_key(|(_, b)| b != DEFAULT_ARENA && b != "(public)");
    let other = open
        .into_iter()
        .find(|(id, _)| may_stay(zone, player, *id))
        .map(|(id, _)| id);
    match other {
        Some(o) => {
            let to = zone
                .arenas
                .get(o)
                .map(|a| a.name.clone())
                .unwrap_or_default();
            if let Some(p) = zone.players.get_mut(player) {
                p.arena = Some(o);
            }
            tracing::info!(target: "arenaown", arena = %base, %to, pid = player.0, "sent to another arena");
        }
        None => {
            tracing::warn!(target: "arenaown", arena = %base, pid = player.0, "no open arena to send them to: disconnecting them");
            crate::modules::core::kick(zone, player);
        }
    }
}

// ---- the link's side -----------------------------------------------------------

/// Answers an arena op from the link on the game thread: its `res`, and the
/// events it appended, which the caller sends after the `res` with
/// [`publish`]. A zone without this module refuses the scope.
#[allow(clippy::too_many_arguments)]
pub fn answer(
    zone: &mut Zone,
    bindings: &BTreeMap<String, String>,
    scopes: &[String],
    in_flight: usize,
    id: &str,
    op: &str,
    binding: &str,
    args: &Map<String, Value>,
) -> (Frame, Vec<Event>) {
    let Some(state) = zone.res.get_mut::<ArenaOwn>() else {
        let code = if arenas::answers(op) {
            "scope_denied"
        } else {
            "unknown_op"
        };
        return (
            Frame::Res {
                id: id.to_owned(),
                ok: None,
                error: Some(ErrorObj::new(code, "This zone does not run arenaown.")),
            },
            Vec::new(),
        );
    };
    let mut book = std::mem::take(&mut state.book);
    let limits_before = book.limits.clone();
    let (policy, _) = policy(zone);
    let a = arenas::answer(
        &mut book,
        &mut World { zone, bindings },
        &policy,
        scopes,
        in_flight,
        id,
        op,
        binding,
        args,
    );
    if let Some(s) = zone.res.get_mut::<ArenaOwn>() {
        // a player's own limit (0.21.0) changes no record and logs nothing
        let limits_changed = book.limits != limits_before;
        s.book = book;
        if !a.events.is_empty() || limits_changed {
            s.save_book();
        }
    }
    regroup(zone, &a.events);
    controls::carry_out(zone);
    // a control op on a zone arena (0.25.0)
    if controls_spec::OPS.contains(&op) {
        let code = res_code(&a.res);
        audit_zone_arena(zone, bindings, binding, op, args, code.as_deref());
    }
    (a.res, a.events)
}

/// Step 1 of an owner write, or all of `arena_content`, on the game
/// thread: see [`writes::begin`]. With it, for a write that fetches, the
/// folder its file is staged in ([`owner::stage_dir`]).
#[allow(clippy::too_many_arguments)]
pub fn begin_write(
    zone: &mut Zone,
    bindings: &BTreeMap<String, String>,
    scopes: &[String],
    in_flight: usize,
    id: &str,
    op: &str,
    binding: &str,
    args: &Map<String, Value>,
) -> (Begun, Option<PathBuf>) {
    let Some(state) = zone.res.get_mut::<ArenaOwn>() else {
        let code = if writes::OPS.contains(&op) {
            "scope_denied"
        } else {
            "unknown_op"
        };
        return (
            Begun::Done(Frame::Res {
                id: id.to_owned(),
                ok: None,
                error: Some(ErrorObj::new(code, "This zone does not run arenaown.")),
            }),
            None,
        );
    };
    let book = std::mem::take(&mut state.book);
    let (policy, _) = owner_policy(zone);
    let begun = writes::begin(
        &book,
        &mut owner::Live {
            w: World { zone, bindings },
            staged: None,
        },
        &policy,
        scopes,
        in_flight,
        id,
        op,
        binding,
        args,
    );
    if let Some(s) = zone.res.get_mut::<ArenaOwn>() {
        s.book = book;
    }
    let dir = match &begun {
        // only a write that fetches needs its folder now; the rest of what
        // a write makes waits until it is put in place (finish_write)
        Begun::Go(plan) => plan
            .fetch
            .as_ref()
            .and_then(|_| owner::stage_dir(zone, &plan.arena)),
        Begun::Done(res) => {
            // answered at once: a refusal, arena_content or a dry run; a
            // write that goes on is kept when it ends (finish_write). A dry
            // run changes nothing and goes in no audit log, answered or
            // refused
            let dry_run = args.get("dry_run") == Some(&Value::Bool(true));
            if !dry_run {
                let code = res_code(res);
                audit_zone_arena(zone, bindings, binding, op, args, code.as_deref());
            }
            None
        }
    };
    (begun, dir)
}

/// An owner feature op (zone-link 0.5.0) up to step 2 of carrying it out,
/// on the game thread: see [`writes::begin_feature`]. A zone without this
/// module refuses the scope.
#[allow(clippy::too_many_arguments)]
pub fn begin_feature(
    zone: &mut Zone,
    bindings: &BTreeMap<String, String>,
    scopes: &[String],
    (in_flight, changing): (usize, bool),
    op: &str,
    binding: &str,
    args: &Map<String, Value>,
) -> Result<writes::FeatureBegun, ErrorObj> {
    let Some(state) = zone.res.get_mut::<ArenaOwn>() else {
        let mut e = ErrorObj::new("scope_denied", "This zone does not run arenaown.");
        e.extra.insert("stage".into(), Value::Null);
        e.extra.insert("rolled_back".into(), false.into());
        return Err(e);
    };
    let book = std::mem::take(&mut state.book);
    let (policy, _) = owner_policy(zone);
    let g = zone.cfg.global();
    let (listed, _) = crate::modules::zonelink::arenas::owner_may(g.get("Features", "OwnerMay"));
    let (list, _) = crate::modules::zonelink::arenas::owner_list(g.get("Features", "OwnerList"));
    let begun = writes::begin_feature(
        &book,
        &mut owner::Live {
            w: World { zone, bindings },
            staged: None,
        },
        &policy,
        (listed, &list),
        scopes,
        (in_flight, changing),
        op,
        binding,
        args,
    );
    if let Some(s) = zone.res.get_mut::<ArenaOwn>() {
        s.book = book;
    }
    begun
}

/// `arena_content`'s answer for `arena` now, as a site that may read it
/// gets it.
pub fn content_now(zone: &mut Zone, arena: &str) -> Value {
    let (policy, _) = owner_policy(zone);
    let c = owner::content(zone, arena);
    let features = crate::modules::features::ops::owner_entries(zone, arena)
        .iter()
        .map(|(r, st)| crate::modules::zonelink::features::owner_entry(r, arena, st))
        .collect();
    writes::content_json(&policy, arena, c.as_ref(), features)
}

/// The records, by name, and the log.
pub fn book(zone: &Zone) -> Option<&Book> {
    zone.res.get::<ArenaOwn>().map(ArenaOwn::book)
}

/// Whether the owner feature op `op` may still change `arena` in its turn
/// (step 1 again).
pub fn feature_open(zone: &Zone, op: &str, arena: &str) -> bool {
    let Some(s) = zone.res.get::<ArenaOwn>() else {
        return false;
    };
    match s.book.records.get(arena) {
        Some(r) if r.state != State::Declined => writes::feature_open(op, r.state),
        // a zone arena (0.25.0) while it exists, a declined record's
        // arena that doesn't as before
        r => {
            if exists_now(zone, arena) {
                true
            } else {
                r.is_some_and(|r| writes::feature_open(op, r.state))
            }
        }
    }
}

/// Appends the `changed` event of an owner feature op that succeeded, by
/// `player`; gives it, for [`publish`] after the `res`.
pub fn feature_changed(zone: &mut Zone, arena: &str, player: &str, change: Value) -> Vec<Event> {
    let at = now_in(zone);
    let Some(s) = zone.res.get_mut::<ArenaOwn>() else {
        return Vec::new();
    };
    // a zone arena (0.25.0) has no record, so no event
    let Some(owner) = s
        .book
        .records
        .get(arena)
        .filter(|r| r.state != State::Declined)
        .map(|r| r.owner.clone())
    else {
        return Vec::new();
    };
    let seq = s.book.log.last().map_or(1, |e| e.seq + 1);
    let event = Event {
        seq,
        at,
        arena: arena.to_owned(),
        kind: Kind::Changed,
        owner,
        by: Some(player.to_owned()),
        reason: None,
        change: Some(change),
    };
    s.book.log.push(event.clone());
    s.save_book();
    vec![event]
}

/// A settings write from inside the zone, by the authenticated player
/// `player`: see [`writes::set_settings`]. The change goes into the arena
/// log and to subscribed sites as a site write's does.
pub fn set_settings(
    zone: &mut Zone,
    arena: &str,
    player: &str,
    changes: &[(String, String, Option<String>)],
) -> Result<writes::SettingsWritten, ErrorObj> {
    let Some(state) = zone.res.get_mut::<ArenaOwn>() else {
        return Err(ErrorObj::new(
            "scope_denied",
            "This zone does not run arenaown.",
        ));
    };
    let mut book = std::mem::take(&mut state.book);
    let (policy, _) = owner_policy(zone);
    let none = BTreeMap::new();
    let r = writes::set_settings(
        &mut book,
        &mut owner::Live {
            w: World {
                zone,
                bindings: &none,
            },
            staged: None,
        },
        &policy,
        arena,
        player,
        changes,
    );
    if let Some(s) = zone.res.get_mut::<ArenaOwn>() {
        s.book = book;
        if r.is_ok() {
            s.save_book();
        }
    }
    if let Ok(w) = &r {
        publish(zone, std::slice::from_ref(&w.event));
    }
    r
}

/// Whether `player` may write the owner settings of the arena `arena`: see
/// [`writes::may_set_settings`].
pub fn may_set_settings(zone: &mut Zone, arena: &str, player: &str) -> Result<(), ErrorObj> {
    let Some(state) = zone.res.get_mut::<ArenaOwn>() else {
        return Err(ErrorObj::new(
            "scope_denied",
            "This zone does not run arenaown.",
        ));
    };
    let book = std::mem::take(&mut state.book);
    let (policy, _) = owner_policy(zone);
    let none = BTreeMap::new();
    let r = writes::may_set_settings(
        &book,
        &mut owner::Live {
            w: World {
                zone,
                bindings: &none,
            },
            staged: None,
        },
        &policy,
        &arena.to_ascii_lowercase(),
        &player.to_ascii_lowercase(),
    );
    if let Some(s) = zone.res.get_mut::<ArenaOwn>() {
        s.book = book;
    }
    r
}

/// Step 3 of an owner write, in its turn on the game thread: see
/// [`writes::finish`]. `staged` is the fetched file, written to the
/// arena's folder; it is removed if the write doesn't take it.
pub fn finish_write(
    zone: &mut Zone,
    bindings: &BTreeMap<String, String>,
    plan: &Plan,
    fetched: Fetched,
    staged: Option<PathBuf>,
) -> (Frame, Vec<Event>) {
    let (policy, _) = owner_policy(zone);
    let Some(state) = zone.res.get_mut::<ArenaOwn>() else {
        if let Some(p) = staged {
            let _ = std::fs::remove_file(p);
        }
        return (
            Frame::Res {
                id: plan.id.clone(),
                ok: None,
                error: Some(ErrorObj::new(
                    "internal",
                    "This zone stopped running arenaown.",
                )),
            },
            Vec::new(),
        );
    };
    let mut book = std::mem::take(&mut state.book);
    let mut live = owner::Live {
        w: World { zone, bindings },
        staged,
    };
    let a = writes::finish(&mut book, &mut live, &policy, plan, fetched);
    if let Some(p) = live.staged.take() {
        let _ = std::fs::remove_file(p);
    }
    let timers_set = plan.op == "set_arena_timers" && res_code(&a.res).is_none();
    // a zone arena's write (0.25.0), kept with how it ended
    if plan.is_zone_arena() {
        let line = ZoneArenaAudit {
            time: now_in(zone),
            binding: plan.binding().to_owned(),
            player: bindings.get(plan.binding()).cloned(),
            op: plan.op.clone(),
            arena: plan.arena.clone(),
            result: res_code(&a.res).unwrap_or_else(|| "done".to_owned()),
        };
        append_zone_audit(zone, &line);
    }
    if let Some(s) = zone.res.get_mut::<ArenaOwn>() {
        s.book = book;
        if !a.events.is_empty() {
            s.save_book();
        }
    }
    // the new timers take over in the live arena, from `set` (0.32.0)
    if timers_set {
        timers::replaced(zone, &plan.arena);
    }
    (a.res, a.events)
}

/// Works the group out again for everyone in the arenas these events
/// changed: an owner who lost an arena loses `arenaowner` there, and one
/// who gained it (or got it back) gets it, without leaving; the same for
/// co-moderators and `arenacomod`.
fn regroup(zone: &mut Zone, events: &[Event]) {
    let changed: BTreeSet<&str> = events.iter().map(|e| e.arena.as_str()).collect();
    if changed.is_empty() {
        return;
    }
    let ids: Vec<_> = zone
        .arenas
        .iter()
        .filter(|a| changed.contains(a.basename.to_ascii_lowercase().as_str()))
        .map(|a| a.id)
        .collect();
    let players: Vec<PlayerId> = ids
        .into_iter()
        .flat_map(|id| zone.players.in_arena(id).map(|p| p.id).collect::<Vec<_>>())
        .collect();
    for p in players {
        crate::modules::capman::regroup(zone, p);
    }
}

/// Sends each event as an `arena_event` on every subscribed connection that
/// hasn't had it.
pub fn publish(zone: &mut Zone, events: &[Event]) {
    let Some(s) = zone.res.get_mut::<ArenaOwn>() else {
        return;
    };
    let ArenaOwn { book, subs, .. } = s;
    subs.retain_mut(|sub| {
        for e in events {
            if e.seq <= sub.last || (e.is_change() && !sub.changes) {
                continue;
            }
            if sub.tx.send(book.frame(e)).is_err() {
                return false;
            }
            sub.last = e.seq;
        }
        true
    });
}

/// A connection that became ready: catches it up after `after` (at most
/// [`arenas::MAX_CATCH_UP`] events) and gives it every later event. In one
/// step on the game thread, so no event is missed or sent twice. Gives the
/// subscription's id, or `None` without this module.
pub fn subscribe(
    zone: &mut Zone,
    tx: mpsc::UnboundedSender<Frame>,
    after: Option<u64>,
    changes: bool,
) -> Option<u64> {
    let s = zone.res.get_mut::<ArenaOwn>()?;
    // a site ahead of this zone's log (a restored store) still gets what
    // comes next
    let newest = s.book.log.last().map_or(0, |e| e.seq);
    let mut last = after.unwrap_or(0).min(newest);
    if let Some(after) = after {
        for f in s.book.catch_up(after, changes) {
            if let Frame::ArenaEvent { event, .. } = &f {
                last = last.max(event.seq);
            }
            let _ = tx.send(f);
        }
    }
    s.next_sub += 1;
    let id = s.next_sub;
    s.subs.push(Sub {
        id,
        tx,
        last,
        changes,
    });
    Some(id)
}

/// The connection of a subscription ended.
pub fn unsubscribe(zone: &mut Zone, id: u64) {
    if let Some(s) = zone.res.get_mut::<ArenaOwn>() {
        s.subs.retain(|sub| sub.id != id);
    }
}

// ---- archiving ---------------------------------------------------------------

/// Archives every active arena that has been empty and unentered for
/// `ArchiveAfterDays`, as the zone (`by` null), and saves what changed.
pub fn sweep(zone: &mut Zone, at: u64) {
    let (policy, _) = policy(zone);
    let Some(s) = zone.res.get::<ArenaOwn>() else {
        return;
    };
    let mut due = Vec::new();
    if policy.archive_after_days > 0 {
        let limit = u64::from(policy.archive_after_days) * 86_400;
        for r in s.book.records.values().filter(|r| r.state == State::Active) {
            let since = s
                .book
                .log
                .iter()
                .rev()
                .find(|e| e.arena == r.name && matches!(e.kind, Kind::Created | Kind::Revived))
                .map_or(0, |e| e.at)
                .max(s.seen.entered.get(&r.name).copied().unwrap_or(0));
            if at.saturating_sub(since) >= limit {
                due.push(r.name.clone());
            }
        }
    }
    let mut events = Vec::new();
    for name in due {
        if (World {
            zone,
            bindings: &BTreeMap::new(),
        })
        .occupied(&name)
        {
            continue;
        }
        let Some(s) = zone.res.get_mut::<ArenaOwn>() else {
            return;
        };
        if let Some(e) = s.book.archive_by_zone(&name, at) {
            tracing::info!(target: "arenaown", arena = %name, "archived: nobody entered it for ArchiveAfterDays");
            events.push(e);
        }
    }
    if let Some(s) = zone.res.get_mut::<ArenaOwn>() {
        if !events.is_empty() {
            s.save_book();
        }
        if s.seen_dirty {
            s.save_seen();
        }
    }
    regroup(zone, &events);
    publish(zone, &events);
}

/// The `arenaown` module.
pub struct ArenaOwnModule;

impl Module for ArenaOwnModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        let (_, warnings) = policy(zone);
        for w in warnings {
            tracing::warn!(target: "arenaown", "{w}");
        }
        let file = zone.dir.as_ref().map(|d| d.root().join(STATE_FILE));
        let saved = match &file {
            None => Saved::default(),
            Some(p) => load_file(p).map_err(|e| ModuleError::Failed {
                module: "arenaown".into(),
                reason: format!("{}: {e}; fix or move it", p.display()),
            })?,
        };
        let seen = file
            .as_deref()
            .map(|p| load_seen(&seen_path(p)))
            .unwrap_or_default();
        let seen_writer = file.as_deref().map(|p| SeenWriter::start(seen_path(p)));
        zone.res.insert(ArenaOwn {
            book: Book {
                records: saved
                    .records
                    .into_iter()
                    .map(|r| (r.name.clone(), r))
                    .collect(),
                log: saved.log,
                controls: saved.controls,
                limits: saved.limits,
            },
            seen,
            file,
            seen_writer,
            seen_dirty: false,
            subs: Vec::new(),
            next_sub: 0,
            begun: BTreeMap::new(),
            pending: BTreeSet::new(),
            running: controls::Running::default(),
        });
        let (_, warnings) = owner_policy(zone);
        for w in warnings {
            tracing::warn!(target: "arenaown", "{w}");
        }
        // owners and co-moderators no login can match any more
        for w in padded_name_warnings(zone) {
            tracing::warn!(target: "arenaown", "{w}");
        }
        // owner groups in staff.conf that no record is behind
        for w in staff_conf_warnings(zone) {
            tracing::warn!(target: "arenaown", "{w}");
        }
        let mut names: Vec<String> = zone
            .res
            .get::<ArenaOwn>()
            .map(|s| s.book.records.keys().cloned().collect())
            .unwrap_or_default();
        // zone arenas' folders too, which staff may have written (0.25.0)
        for d in arena_dirs(zone) {
            if !names.contains(&d) {
                names.push(d);
            }
        }
        // staging files of writes the zone stopped in the middle of
        for n in &names {
            if let Some(d) = owner::stage_dir(zone, n) {
                owner::clear_staged(&d);
            }
        }
        let waiting: BTreeSet<String> = names
            .into_iter()
            .filter(|n| {
                owner::arena_dir(zone, n).is_some_and(|d| owner::load(&d).pending_map.is_some())
            })
            .collect();
        if let Some(s) = zone.res.get_mut::<ArenaOwn>() {
            s.pending = waiting;
        }
        // a pending map goes in once its arena is empty
        zone.set_timer(me, PENDING_CHECK, PENDING_CHECK, |z| {
            for name in owner::pending(z) {
                if owner::apply_pending(z, &name)
                    && let Some(s) = z.res.get_mut::<ArenaOwn>()
                {
                    s.pending.remove(&name);
                }
            }
            true
        });
        zone.on::<PlayerAction>(me, Scope::Global, move |z, ev| match ev.action {
            Action::PreEnterArena => {
                if let Some(a) = ev.arena {
                    on_pre_enter(z, ev.player, a);
                }
            }
            Action::EnterArena => {
                let base = ev
                    .arena
                    .and_then(|a| z.arenas.get(a))
                    .map(|a| a.basename.to_ascii_lowercase());
                // Closed while they were entering, or made invite only (or
                // they were taken off its list) so that they may no longer be
                // in it, after the pre-enter check let them through
                // (oss-server#706, #724): out again on the next tick, once
                // every module has seen them enter.
                if let (Some(a), Some(b)) = (ev.arena, &base)
                    && (is_closed(z, b) || !controls::may_be_in(z, ev.player, b))
                {
                    let (p, b) = (ev.player, b.clone());
                    z.set_timer(me, 1, 0, move |z| {
                        if !z.players.get(p).is_some_and(|x| x.is_playing_in(a)) {
                            return false;
                        }
                        if is_closed(z, &b) {
                            send_one_out(z, p, &b);
                        } else if !controls::may_be_in(z, p, &b) {
                            controls::send_uninvited_out(z, p, &b);
                        }
                        false
                    });
                    return;
                }
                if let (Some(a), Some(p)) = (ev.arena, z.players.get_mut(ev.player)) {
                    p.ext.insert(controls::LastArena(a));
                }
                if let Some(b) = &base {
                    controls::greet(z, ev.player, b);
                }
                if let Some(b) = base
                    && let Some(s) = z.res.get_mut::<ArenaOwn>()
                    && s.book.records.contains_key(&b)
                {
                    s.seen.entered.insert(b, now());
                    s.seen_dirty = true;
                }
            }
            Action::Connect => {
                let name = z
                    .players
                    .get(ev.player)
                    .filter(|p| p.authenticated)
                    .map(|p| p.name.to_ascii_lowercase());
                if let Some(n) = name
                    && let Some(s) = z.res.get_mut::<ArenaOwn>()
                {
                    s.seen.login(n, now());
                    s.seen_dirty = true;
                }
            }
            _ => {}
        });
        zone.set_timer(me, SWEEP, SWEEP, |z| {
            sweep(z, now());
            true
        });
        // restarts set for later, their warnings and timed messages
        zone.set_timer(me, controls::CHECK, controls::CHECK, |z| {
            controls::check(z);
            true
        });
        // owner timers (zone-link 0.32.0): each live arena's run from
        // `set` when it loads, and stop with it
        let running: Vec<crate::arena::ArenaId> = zone
            .arenas
            .iter()
            .filter(|a| a.status == crate::arena::ArenaStatus::Running)
            .map(|a| a.id)
            .collect();
        for a in running {
            timers::loaded(zone, a);
        }
        zone.on::<crate::modules::arenaman::ArenaAction>(me, Scope::Global, |z, ev| {
            use crate::modules::arenaman::ArenaActionKind;
            match ev.action {
                ArenaActionKind::Create => timers::loaded(z, ev.arena),
                ArenaActionKind::Destroy => timers::stopped(z, ev.arena),
                _ => {}
            }
        });
        zone.on::<PlayerAction>(me, Scope::Global, |z, ev| match (ev.action, ev.arena) {
            (Action::EnterArena, Some(a)) => timers::entered(z, ev.player, a),
            (Action::LeaveArena, a) => timers::left(z, ev.player, a),
            _ => {}
        });
        zone.on::<crate::modules::flagcore::FlagResetDone>(me, Scope::Global, |z, ev| {
            timers::flag_game_ended(z, ev.arena, ev.freq);
        });
        zone.on::<crate::modules::balls::Goal>(me, Scope::Global, |z, ev| {
            timers::goal(z, ev.arena);
        });
        zone.set_timer(me, timers::CHECK, timers::CHECK, |z| {
            timers::check(z);
            true
        });
        zone.add_command(
            me,
            "ownerset",
            None,
            Some(settings_cmd::HELP),
            settings_cmd::c_ownerset,
        );
        // since zone-link 0.20.0: staff give an arena an owner in game
        zone.add_command(
            me,
            "arenaowner",
            None,
            Some(owner_cmd::HELP),
            owner_cmd::c_arenaowner,
        );
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        if let Some(mut s) = zone.res.remove::<ArenaOwn>() {
            s.save_book();
            s.save_seen();
            // dropping the writer finishes the write
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_players_seen_are_bounded_and_the_oldest_go_first() {
        let mut seen = Seen::default();
        for i in 0..MAX_KNOWN as u64 {
            seen.known.insert(format!("p{i}"), 1000 + i);
        }
        seen.login("p0".into(), 5000);
        seen.login("newcomer".into(), 6000);
        assert_eq!(seen.known.len(), MAX_KNOWN);
        assert!(seen.known.contains_key("p0"), "seen again, so kept");
        assert!(!seen.known.contains_key("p1"), "the oldest went");
        assert!(seen.known.contains_key("newcomer"));
    }
}
