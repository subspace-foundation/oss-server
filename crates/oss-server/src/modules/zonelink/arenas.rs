//! Arena ownership (zone-link 0.3.0 and 0.3.1, scope `arenas`): the policy,
//! requestable names, records, the public arena log, the arena ops (since
//! 0.10.0 with co-moderators, since 0.20.0 `adopt_arena`, since 0.21.0
//! `create_arena` and the players' own limits) and catching a site up after `ready`. Pure: the zone's side of it comes
//! through [`ArenaWorld`], so the conformance vectors drive the same code
//! with a model zone. `modules::arenaown` keeps the records and log and
//! carries out what they mean in the zone.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};

use super::proto::{ErrorObj, Frame};

/// The ops only staff use (`zonelink_arenas`). A connection gives them
/// their own [`MAX_IN_FLIGHT`](super::ops::MAX_IN_FLIGHT) slots.
pub const STAFF_OPS: &[&str] = &[
    "approve_arena",
    "decline_arena",
    "suspend_arena",
    "archive_arena",
    "revive_arena",
    "transfer_arena",
    "adopt_arena",
    "create_arena",
    "set_arena_limit",
    "list_arena_limits",
];

/// The arena ops, in the order of the spec's headings.
pub const OPS: &[&str] = &[
    "request_arena",
    "arena_status",
    "list_my_arenas",
    "arena_log",
    "approve_arena",
    "decline_arena",
    "suspend_arena",
    "archive_arena",
    "revive_arena",
    "transfer_arena",
    "adopt_arena",
    "create_arena",
    "set_arena_limit",
    "list_arena_limits",
    "add_arena_comod",
    "remove_arena_comod",
];

/// The scope of the arena ops.
pub const SCOPE: &str = "arenas";
/// Lets a player's global group use the staff arena ops.
pub const CAP_ARENAS: &str = "zonelink_arenas";
/// The group an active arena's owner gets in that arena.
pub const OWNER_GROUP: &str = "arenaowner";
/// The group an active arena's co-moderators get in that arena (0.10.0).
pub const COMOD_GROUP: &str = "arenacomod";
/// The highest `CoModsMax`, and the most co-moderators a record lists.
pub const MAX_COMODS: usize = 16;
/// Names nobody may request, whatever the policy says.
pub const BUILT_IN_RESERVED: &[&str] = &[
    "admin", "help", "mod", "pub", "public", "staff", "sysop", "zone",
];
/// Most events `arena_log` returns at once.
pub const MAX_LOG_PAGE: usize = 200;
/// Most events a site is caught up with after `ready`.
pub const MAX_CATCH_UP: usize = 2000;
/// A `PerDay` window, in seconds.
const DAY: u64 = 86_400;
/// The highest limit of a player's own (`set_arena_limit`, 0.21.0).
pub const MAX_PER_PLAYER: u64 = 65_535;

// ---- names -----------------------------------------------------------------

/// An arena name: 1–15 of `A–Z a–z 0–9 -`, lower-cased.
pub fn arena_name(s: &str) -> Option<String> {
    ((1..=15).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .then(|| s.to_ascii_lowercase())
}

/// Whether `s` is a requestable name: an arena name in lower case that
/// starts with a letter, ends in neither a digit nor `-`, and has no `--`.
pub fn is_requestable(s: &str) -> bool {
    let b = s.as_bytes();
    arena_name(s).as_deref() == Some(s)
        && b.first().is_some_and(u8::is_ascii_lowercase)
        && b.last().is_some_and(|c| !c.is_ascii_digit() && *c != b'-')
        && !s.contains("--")
}

/// A name's skeleton: trailing digits removed, then every `-`, then `0` →
/// `o`, `1` and `i` → `l`, `5` → `s`. Names with equal skeletons could be
/// taken for each other.
pub fn skeleton(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    lower
        .trim_end_matches(|c: char| c.is_ascii_digit())
        .chars()
        .filter(|&c| c != '-')
        .map(|c| match c {
            '0' => 'o',
            '1' | 'i' => 'l',
            '5' => 's',
            c => c,
        })
        .collect()
}

/// A player name as the arena log writes it: 1–24 characters, no control
/// character and no upper-case `A`–`Z`.
fn is_log_name(s: &str) -> bool {
    super::proto::is_name(s) && !s.bytes().any(|b| b.is_ascii_uppercase())
}

/// A pitch or reason: 1–120 characters, none a control character.
pub fn is_line(s: &str) -> bool {
    (1..=120).contains(&s.chars().count()) && !s.chars().any(char::is_control)
}

fn is_short(s: &str) -> bool {
    (1..=120).contains(&s.chars().count())
}

// ---- policy ----------------------------------------------------------------

/// How requests are decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A request that passes every check is approved at once.
    Auto,
    /// Every request waits for staff.
    Approve,
}

/// The zone's arena policy (`[Arenas]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// `Mode`.
    pub mode: Mode,
    /// `PerPlayer`: most records one player owns, not counting declined ones.
    pub per_player: u32,
    /// `PerDay`: most requests in any 24 hours, from everyone.
    pub per_day: u32,
    /// `Templates`, the default first.
    pub templates: Vec<String>,
    /// `ArchiveAfterDays`; 0 never archives.
    pub archive_after_days: u32,
    /// `Reserved`, besides [`BUILT_IN_RESERVED`].
    pub reserved: Vec<String>,
    /// `CoModsMax` (0.10.0): the most co-moderators one arena may have.
    pub comods_max: u32,
    /// `WritesPerMinute`, which `add_arena_comod` counts towards with the
    /// owner writes; [`OwnerPolicy`](super::writes::OwnerPolicy) reads and
    /// warns about it.
    pub writes_per_minute: u32,
    /// Since 0.16.0, `OwnerControls` and the control limits.
    pub controls: super::controls::ControlPolicy,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            mode: Mode::Auto,
            per_player: 1,
            per_day: 5,
            templates: vec!["default".into()],
            archive_after_days: 30,
            reserved: Vec::new(),
            comods_max: 5,
            writes_per_minute: 20,
            controls: super::controls::ControlPolicy::default(),
        }
    }
}

impl Policy {
    /// The policy from the settings' text (`get(key)`), with a warning for
    /// each value that isn't valid and is replaced by its default.
    pub fn from_settings(get: impl Fn(&str) -> Option<String>) -> (Self, Vec<String>) {
        let d = Self::default();
        let mut warn = Vec::new();
        let mode = match get("Mode") {
            None => d.mode,
            Some(m) if m.trim().eq_ignore_ascii_case("auto") => Mode::Auto,
            Some(m) if m.trim().eq_ignore_ascii_case("approve") => Mode::Approve,
            Some(m) => {
                warn.push(format!(
                    "Arenas:Mode {m:?} is not auto or approve: using approve"
                ));
                Mode::Approve
            }
        };
        let mut num = |key: &str, default: u32| match get(key) {
            None => default,
            Some(v) => match v.trim().parse::<u32>() {
                Ok(n) if n <= 65535 => n,
                _ => {
                    warn.push(format!(
                        "Arenas:{key} {v:?} is not a whole number from 0 to 65535: using {default}"
                    ));
                    default
                }
            },
        };
        let per_player = num("PerPlayer", d.per_player);
        let per_day = num("PerDay", d.per_day);
        let archive_after_days = num("ArchiveAfterDays", d.archive_after_days);
        let comods_max = match get("CoModsMax") {
            None => d.comods_max,
            Some(v) => match v.trim().parse::<u32>() {
                Ok(n) if n as usize <= MAX_COMODS => n,
                _ => {
                    warn.push(format!(
                        "Arenas:CoModsMax {v:?} is not a whole number from 0 to {MAX_COMODS}: using {}",
                        d.comods_max
                    ));
                    d.comods_max
                }
            },
        };
        // its warning is the owner policy's
        let writes_per_minute = get("WritesPerMinute")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|&n| n <= 65535)
            .unwrap_or(d.writes_per_minute);
        let mut names = |key: &str, default: &[String]| match get(key) {
            None => default.to_vec(),
            Some(v) => {
                let mut out: Vec<String> = Vec::new();
                for n in v.split(',').map(str::trim).filter(|n| !n.is_empty()) {
                    if is_requestable(n) {
                        if !out.iter().any(|o| o == n) {
                            out.push(n.to_owned());
                        }
                    } else {
                        warn.push(format!(
                            "Arenas:{key} entry {n:?} is not a requestable name: ignored"
                        ));
                    }
                }
                out
            }
        };
        let templates = names("Templates", &d.templates);
        let reserved = names("Reserved", &[]);
        let controls = super::controls::ControlPolicy::from_settings(&get, &mut warn);
        (
            Self {
                mode,
                per_player,
                per_day,
                templates,
                archive_after_days,
                reserved,
                comods_max,
                writes_per_minute,
                controls,
            },
            warn,
        )
    }

    /// `zone_info`'s `arenas` member, with what `OwnerMay` (`listed` or
    /// not) and `OwnerList` are in effect.
    pub fn report(&self, owner_listed: bool, owner_list: &[String]) -> Value {
        let mut list: Vec<&String> = if owner_listed {
            owner_list.iter().collect()
        } else {
            Vec::new()
        };
        list.sort();
        list.dedup();
        let mut out = json!({
            "mode": if self.mode == Mode::Auto { "auto" } else { "approve" },
            "per_player": self.per_player,
            "per_day": self.per_day,
            "archive_after_days": self.archive_after_days,
            "templates": self.templates,
            "owner_may": if owner_listed { "listed" } else { "none" },
            "owner_list": list,
            "comods_max": self.comods_max,
        });
        self.controls.report(&mut out);
        out
    }
}

/// `[Features] OwnerMay` as the zone reads it: whether it is `listed`,
/// and a warning for a value it doesn't know (`any` is reserved, and like
/// any other value is `none`).
pub fn owner_may(value: Option<&str>) -> (bool, Option<String>) {
    match value.map(|v| v.trim().to_ascii_lowercase()) {
        None => (false, None),
        Some(v) if v.is_empty() || v == "none" => (false, None),
        Some(v) if v == "listed" => (true, None),
        Some(v) if v == "any" => (
            false,
            Some("[Features] OwnerMay any is reserved for a later version: treated as none".into()),
        ),
        Some(v) => (
            false,
            Some(format!(
                "[Features] OwnerMay {v:?} is not none or listed: treated as none"
            )),
        ),
    }
}

/// `[Features] OwnerList` as the zone reads it: the feature ids, and a
/// warning for each entry that isn't one.
pub fn owner_list(value: Option<&str>) -> (Vec<String>, Vec<String>) {
    let mut ids = Vec::new();
    let mut warn = Vec::new();
    for e in value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        if crate::modules::features::ops::check_id(e).is_ok() {
            if !ids.iter().any(|i| i == e) {
                ids.push(e.to_owned());
            }
        } else {
            warn.push(format!(
                "[Features] OwnerList entry {e:?} is not a feature id: ignored"
            ));
        }
    }
    (ids, warn)
}

// ---- records and the log -----------------------------------------------------

/// A record's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(missing_docs)]
pub enum State {
    Requested,
    Active,
    Declined,
    Suspended,
    Archived,
}

/// What an event says happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(missing_docs)]
pub enum Kind {
    Requested,
    Approved,
    Declined,
    Created,
    Suspended,
    Archived,
    Revived,
    Transferred,
    /// Since 0.4.0: an owner write.
    Changed,
}

/// `Option` that must be present, as `null` or a value.
fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    Option::deserialize(d)
}

/// The zone's record of one owned arena.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The arena's name, a requestable name.
    pub name: String,
    /// The owner's name, in lower case.
    pub owner: String,
    /// Its state.
    pub state: State,
    /// The template it was made from.
    pub template: String,
    /// The owner's one-line description.
    pub pitch: String,
    /// The reason of the last decline or suspension, while declined or
    /// suspended.
    #[serde(deserialize_with = "nullable")]
    pub reason: Option<String>,
    /// Since 0.10.0: the co-moderators, in lower case, in the order they
    /// were added; `None` (left out) when there are none, never empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comods: Option<Vec<String>>,
}

impl Record {
    /// Whether every member is in range (`arena_event`'s `record`).
    pub fn valid(&self) -> bool {
        let comods_ok = self.comods.as_ref().is_none_or(|c| {
            (1..=MAX_COMODS).contains(&c.len())
                && c.iter().all(|n| is_log_name(n))
                && c.iter().enumerate().all(|(i, n)| !c[..i].contains(n))
        });
        is_requestable(&self.name)
            && is_log_name(&self.owner)
            && is_requestable(&self.template)
            && is_line(&self.pitch)
            && self.reason.as_deref().is_none_or(is_short)
            && comods_ok
    }

    /// The co-moderators, in lower case.
    pub fn comods(&self) -> &[String] {
        self.comods.as_deref().unwrap_or_default()
    }

    /// Whether `player` (any case) is one of the co-moderators.
    pub fn is_comod(&self, player: &str) -> bool {
        self.comods().iter().any(|c| c.eq_ignore_ascii_case(player))
    }

    /// Whether `player` (any case) is a co-moderator and the record is
    /// active: the only state a co-moderator's rights hold in.
    pub fn comod_active(&self, player: &str) -> bool {
        self.state == State::Active && self.is_comod(player)
    }
}

/// One event of the arena log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// 1 for the zone's first event, then one more each.
    pub seq: u64,
    /// When, in seconds since 1970-01-01 UTC.
    pub at: u64,
    /// The record's name.
    pub arena: String,
    /// What happened.
    pub kind: Kind,
    /// The record's owner after the event.
    pub owner: String,
    /// Whose request caused it, or `None` when the zone did it on its own.
    #[serde(deserialize_with = "nullable")]
    pub by: Option<String>,
    /// For `declined` and `suspended`, the public reason.
    #[serde(deserialize_with = "nullable")]
    pub reason: Option<String>,
    /// Since 0.4.0, for `changed` only: what the owner write changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<Value>,
}

/// What this zone's `changed` events say they changed.
pub const CHANGES: &[&str] = &[
    "settings",
    "map",
    "file_added",
    "file_removed",
    "pack",
    "feature_installed",
    "feature_settings",
    "feature_removed",
    "bots",
    "comods",
    "privacy",
    "restart",
    "restarted",
    "messages",
];

/// A `changed` event's `what`: since 0.6.0 open, any string of 1–32
/// characters, each `a`–`z`, `0`–`9` or `_`, so a reader takes kinds a
/// newer zone adds.
pub fn valid_what(w: &str) -> bool {
    (1..=32).contains(&w.len())
        && w.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

impl Event {
    /// Whether every member is in range (`arena_event`'s `event`).
    pub fn valid(&self) -> bool {
        let change_ok = match (self.kind, &self.change) {
            (Kind::Changed, Some(Value::Object(c))) => c
                .get("what")
                .and_then(Value::as_str)
                .is_some_and(valid_what),
            (Kind::Changed, _) => false,
            _ => true,
        };
        self.seq >= 1
            && is_requestable(&self.arena)
            && is_log_name(&self.owner)
            && self.by.as_deref().is_none_or(is_log_name)
            && self.reason.as_deref().is_none_or(is_short)
            && change_ok
    }

    /// Whether it is a `changed` event, which goes only to sites that read
    /// them.
    pub fn is_change(&self) -> bool {
        self.kind == Kind::Changed
    }
}

/// The records and the log.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Book {
    /// Records by name.
    pub records: BTreeMap<String, Record>,
    /// Every event, oldest first.
    pub log: Vec<Event>,
    /// Since 0.16.0, the arenas' controls by name; an arena with none has
    /// those of a new arena.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub controls: BTreeMap<String, super::controls::Controls>,
    /// Since 0.21.0, the players' own limits (`set_arena_limit`), by name
    /// in lower case; each replaces `PerPlayer` for that player.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub limits: BTreeMap<String, u32>,
}

/// What an owner write, `arena_content`, an owner feature op or a control
/// op names (zone-link 0.25.0).
#[derive(Debug, Clone, Copy)]
pub enum Target<'b> {
    /// An arena with a record: an active one, any other that is not
    /// declined, or a declined one when the arena doesn't exist.
    Record(&'b Record),
    /// A zone arena: one that exists and has no record but declined ones,
    /// which only staff run.
    Zone,
}

/// The arena `name` as the ops that take a zone arena see it; `None` when
/// it neither has a record nor exists (`not_found`, at step 5).
pub fn target<'b>(book: &'b Book, world: &mut dyn ArenaWorld, name: &str) -> Option<Target<'b>> {
    if let Some(r) = book.owner_record(name) {
        return Some(Target::Record(r));
    }
    let record = book.records.get(name);
    if world.exists(name) {
        return Some(Target::Zone);
    }
    record.map(Target::Record)
}

impl Book {
    /// The arena `name`'s record when it has an owner's record: one that is
    /// not declined. An existing arena without one is a zone arena
    /// ([`target`]), which only staff run.
    pub fn owner_record(&self, name: &str) -> Option<&Record> {
        self.records
            .get(name)
            .filter(|r| r.state != State::Declined)
    }

    /// `player`'s (lower case) limit (0.21.0): `None` for staff, who have
    /// none; otherwise their own limit, or else `PerPlayer`.
    pub fn limit(&self, world: &mut dyn ArenaWorld, policy: &Policy, player: &str) -> Option<u32> {
        if world.has_global_cap(player, CAP_ARENAS) {
            return None;
        }
        Some(
            self.limits
                .get(player)
                .copied()
                .unwrap_or(policy.per_player),
        )
    }

    /// The players' own limits as `list_arena_limits` gives them: sorted
    /// by name.
    pub fn limits_list(&self) -> Value {
        let list: Vec<Value> = self
            .limits
            .iter()
            .map(|(p, n)| json!({ "player": p, "per_player": n }))
            .collect();
        Value::Array(list)
    }

    /// The `arena_event` frame for `e`, with its arena's record as it is now.
    pub fn frame(&self, e: &Event) -> Frame {
        Frame::ArenaEvent {
            event: e.clone(),
            record: self.records.get(&e.arena).cloned(),
        }
    }

    /// Records `player` (lower case) owns that are not declined.
    pub fn owned(&self, player: &str) -> usize {
        self.records
            .values()
            .filter(|r| r.owner == player && r.state != State::Declined)
            .count()
    }

    /// Whether `name` is taken: its skeleton is that of an arena that
    /// exists, or of a record that isn't declined (other than `except`).
    fn taken(&self, name: &str, arenas: &[String], except: Option<&str>) -> bool {
        let s = skeleton(name);
        arenas.iter().any(|a| skeleton(a) == s)
            || self.records.values().any(|r| {
                r.state != State::Declined
                    && Some(r.name.as_str()) != except
                    && skeleton(&r.name) == s
            })
    }

    fn append(&mut self, at: u64, name: &str, kind: Kind, by: Option<&str>, reason: Option<&str>) {
        let seq = self.log.last().map_or(1, |e| e.seq + 1);
        let owner = self
            .records
            .get(name)
            .map(|r| r.owner.clone())
            .unwrap_or_default();
        self.log.push(Event {
            seq,
            at,
            arena: name.to_owned(),
            kind,
            owner,
            by: by.map(str::to_owned),
            reason: reason.map(str::to_owned),
            change: None,
        });
    }

    /// Appends a `changed` event by `by` with `change`.
    pub(super) fn append_change(&mut self, at: u64, name: &str, by: &str, change: Value) {
        self.append(at, name, Kind::Changed, Some(by), None);
        if let Some(e) = self.log.last_mut() {
            e.change = Some(change);
        }
    }

    /// Appends a `changed` event the zone made on its own (`by` null).
    pub(super) fn append_by_zone(&mut self, at: u64, name: &str, change: Value) {
        self.append(at, name, Kind::Changed, None, None);
        if let Some(e) = self.log.last_mut() {
            e.change = Some(change);
        }
    }

    /// Archives an active arena as the zone (`by` null), for
    /// `ArchiveAfterDays`; gives the event.
    pub fn archive_by_zone(&mut self, name: &str, at: u64) -> Option<Event> {
        let r = self.records.get_mut(name)?;
        if r.state != State::Active {
            return None;
        }
        r.state = State::Archived;
        self.append(at, name, Kind::Archived, None, None);
        self.drop_stopped_restarts();
        self.log.last().cloned()
    }

    /// The frames that catch a site up after a `ready` with `after`: an
    /// `arena_event` for each event with a greater `seq`, oldest first, at
    /// most the first [`MAX_CATCH_UP`].
    /// `changed` events are among them only `with_changes`.
    pub fn catch_up(&self, after: u64, with_changes: bool) -> Vec<Frame> {
        let start = self.log.partition_point(|e| e.seq <= after);
        self.log[start..]
            .iter()
            .filter(|e| with_changes || !e.is_change())
            .take(MAX_CATCH_UP)
            .map(|e| self.frame(e))
            .collect()
    }
}

/// Whether `name` (a requestable name) is reserved by the policy.
fn reserved(policy: &Policy, name: &str) -> bool {
    let s = skeleton(name);
    BUILT_IN_RESERVED
        .iter()
        .copied()
        .chain(policy.reserved.iter().map(String::as_str))
        .any(|r| skeleton(r) == s)
}

// ---- the zone ----------------------------------------------------------------

/// What the arena ops need from the zone.
pub trait ArenaWorld {
    /// The player name of a binding.
    fn binding(&mut self, id: &str) -> Option<String>;
    /// Whether `player`'s global group has `cap`.
    fn has_global_cap(&mut self, player: &str, cap: &str) -> bool;
    /// Since zone-link 0.28.0: whether any of `player`'s groups that count
    /// in `arena` (lower case) has `cap`: the zone-wide group, the staff
    /// list's group for the arena, and an `active` record's group there.
    /// A world that knows no arena groups answers with the global group.
    fn has_arena_cap(&mut self, player: &str, arena: &str, cap: &str) -> bool {
        let _ = arena;
        self.has_global_cap(player, cap)
    }
    /// Every arena that exists (a configuration folder or running), lower case.
    fn arenas(&mut self) -> Vec<String>;
    /// Whether `arena` (lower case) exists: a configuration folder for it,
    /// or it is running now. Since zone-link 0.25.0 the owner writes,
    /// `arena_content`, the owner feature ops and the control ops take such
    /// an arena with no record, a zone arena.
    fn exists(&mut self, arena: &str) -> bool {
        self.arenas().iter().any(|a| a == arena)
    }
    /// Whether players are in `arena`.
    fn occupied(&mut self, arena: &str) -> bool;
    /// Whether the zone knows a player of this name (lower case): one who
    /// has logged in to it.
    fn knows(&mut self, name: &str) -> bool;
    /// Seconds since 1970-01-01 UTC.
    fn now(&mut self) -> u64;
    /// When owner writes, owner feature ops, `set_bots` and
    /// `add_arena_comod` were begun for the arena (`WritesPerMinute`), in
    /// seconds.
    fn begun(&mut self, arena: &str) -> Vec<u64>;
    /// One was begun for the arena now.
    fn begin(&mut self, arena: &str, at: u64);
    /// Makes the arena of a record that becomes active from its template.
    fn create(&mut self, record: &Record) -> Result<(), String> {
        let _ = record;
        Ok(())
    }
    /// The arena stops being open (suspended or archived): players in it
    /// are sent elsewhere.
    fn close(&mut self, name: &str) {
        let _ = name;
    }
    /// Since 0.16.0: whether the arena is live.
    fn arena_live(&mut self, arena: &str) -> bool {
        let _ = arena;
        false
    }
    /// When `restart_arena` ops were begun for the arena
    /// (`RestartsPerHour`), in seconds.
    fn restarts(&mut self, arena: &str) -> Vec<u64> {
        let _ = arena;
        Vec::new()
    }
    /// A `restart_arena` was begun for the arena now.
    fn begin_restart(&mut self, arena: &str, at: u64) {
        let _ = (arena, at);
    }
    /// Restarts the live arena now; an error leaves it as it was.
    fn restart(&mut self, arena: &str) -> Result<(), ErrorObj> {
        let _ = arena;
        Ok(())
    }
    /// A control op changed the arena's controls from `old` to `new`: the
    /// zone carries out what that means (players sent out, messages).
    fn controls_changed(
        &mut self,
        arena: &str,
        old: &super::controls::Controls,
        new: &super::controls::Controls,
    ) {
        let _ = (arena, old, new);
    }
    /// Since 0.27.0: `transfer_arena` disables every owner script of the
    /// arena, keeping their data, so its new owner sees what they do
    /// before any runs again. An error refuses the transfer.
    fn disable_scripts(&mut self, arena: &str) -> Result<(), String> {
        let _ = arena;
        Ok(())
    }
}

// ---- answering ---------------------------------------------------------------

/// What an arena op did: its `res`, and the events it appended.
pub struct Answer {
    /// The `res` frame.
    pub res: Frame,
    /// Events appended, oldest first; their frames follow the `res`.
    pub events: Vec<Event>,
}

/// The args an op takes: (name, required).
fn takes(op: &str) -> &'static [(&'static str, bool)] {
    match op {
        "request_arena" => &[("name", true), ("pitch", true), ("template", false)],
        "arena_status" | "approve_arena" | "revive_arena" => &[("name", true)],
        // since 0.40.0 `move_players`
        "archive_arena" => &[("name", true), ("move_players", false)],
        "list_my_arenas" => &[],
        "arena_log" => &[("name", false), ("after", false), ("with_changes", false)],
        "decline_arena" | "suspend_arena" => &[("name", true), ("reason", true)],
        "transfer_arena" => &[("name", true), ("to", true)],
        "adopt_arena" => &[("name", true), ("to", true), ("pitch", false)],
        "create_arena" => &[
            ("name", true),
            ("to", false),
            ("pitch", false),
            ("template", false),
        ],
        "set_arena_limit" => &[("player", true), ("per_player", true)],
        "list_arena_limits" => &[],
        "add_arena_comod" | "remove_arena_comod" => &[("name", true), ("player", true)],
        _ => &[],
    }
}

struct Args {
    name: Option<String>,
    pitch: Option<String>,
    template: Option<String>,
    reason: Option<String>,
    to: Option<String>,
    player: Option<String>,
    after: u64,
    with_changes: bool,
    /// `set_arena_limit`'s `per_player`: `None` for `null`.
    per_player: Option<u32>,
    /// `archive_arena`'s `move_players` (since 0.40.0): `false` when absent.
    move_players: bool,
}

fn parse_args(op: &str, policy: &Policy, args: &Map<String, Value>) -> Option<Args> {
    let spec = takes(op);
    if args.keys().any(|k| !spec.iter().any(|(n, _)| n == k)) {
        return None;
    }
    if spec.iter().any(|(n, req)| *req && !args.contains_key(*n)) {
        return None;
    }
    let s = |k: &str| args.get(k).map(|v| v.as_str().map(str::to_owned));
    let name = match s("name") {
        None => None,
        Some(v) => Some(arena_name(&v?)?),
    };
    let line = |k: &str| match s(k) {
        None => Some(None),
        Some(v) => {
            let v = v?;
            is_line(&v).then_some(Some(v))
        }
    };
    let pitch = line("pitch")?;
    let reason = line("reason")?;
    let name_arg = |k: &str| match s(k) {
        None => Some(None),
        Some(v) => {
            let v = v?;
            super::proto::is_name(&v).then_some(Some(v))
        }
    };
    let to = name_arg("to")?;
    let player = name_arg("player")?;
    let template = match s("template") {
        None if matches!(op, "request_arena" | "create_arena") => {
            Some(policy.templates.first()?.clone())
        }
        None => None,
        Some(v) => {
            let v = v?;
            policy.templates.contains(&v).then_some(())?;
            Some(v)
        }
    };
    let after = match args.get("after") {
        None => 0,
        Some(v) => v.as_u64()?,
    };
    let with_changes = match args.get("with_changes") {
        None => false,
        Some(v) => v.as_bool()?,
    };
    let per_player = match args.get("per_player") {
        None | Some(Value::Null) => None,
        Some(v) => Some(u32::try_from(v.as_u64().filter(|n| *n <= MAX_PER_PLAYER)?).ok()?),
    };
    // a boolean; anything else, `null` included, is bad_request
    let move_players = match args.get("move_players") {
        None => false,
        Some(v) => v.as_bool()?,
    };
    Some(Args {
        name,
        pitch,
        template,
        reason,
        to,
        player,
        after,
        with_changes,
        per_player,
        move_players,
    })
}

/// Since 0.40.0, the rate of an owner's discard and revive: whether one may
/// begin now, sharing the arena's `WritesPerMinute` count with the owner
/// writes. One that passes is begun, whether it then succeeds or fails.
fn owner_rate(world: &mut dyn ArenaWorld, policy: &Policy, name: &str, now: u64) -> bool {
    let recent = world
        .begun(name)
        .into_iter()
        .filter(|&t| t + 60 > now)
        .count();
    if recent >= policy.writes_per_minute as usize {
        return false;
    }
    world.begin(name, now);
    true
}

/// The `limit_reached` answer of [`owner_rate`].
fn owner_rate_fail(id: &str) -> Answer {
    limit_fail(
        id,
        "Too many changes to this arena in a minute; try again soon.",
        "per_minute",
    )
}

/// A `limit_reached` answer for the policy limit `which`.
fn limit_fail(id: &str, msg: &str, which: &str) -> Answer {
    let mut e = ErrorObj::new("limit_reached", msg);
    e.extra.insert("limit".into(), which.into());
    Answer {
        res: Frame::Res {
            id: id.to_owned(),
            ok: None,
            error: Some(e),
        },
        events: Vec::new(),
    }
}

/// Answers one arena op, in the spec's order of checks, changing `book` as
/// the states table says. The caller sends the `res`, then an
/// [`arena_event`](Book::frame) for each event.
#[allow(clippy::too_many_arguments)]
pub fn answer(
    book: &mut Book,
    world: &mut dyn ArenaWorld,
    policy: &Policy,
    scopes: &[String],
    in_flight: usize,
    id: &str,
    op: &str,
    binding: &str,
    args: &Map<String, Value>,
) -> Answer {
    let fail = |code: &str, msg: &str| Answer {
        res: Frame::Res {
            id: id.to_owned(),
            ok: None,
            error: Some(ErrorObj::new(code, msg)),
        },
        events: Vec::new(),
    };
    if super::controls::OPS.contains(&op) {
        return super::controls::answer(
            book,
            world,
            &policy.controls,
            policy.writes_per_minute,
            scopes,
            in_flight,
            id,
            op,
            binding,
            args,
        );
    }
    if !OPS.contains(&op) {
        return fail("unknown_op", "This zone does not offer that operation.");
    }
    if !scopes.iter().any(|s| s == SCOPE) {
        return fail("scope_denied", "This zone does not allow arena requests.");
    }
    let Some(player) = world.binding(binding) else {
        return fail("unknown_binding", "This zone has no such binding.");
    };
    let player = player.to_ascii_lowercase();
    let Some(a) = parse_args(op, policy, args) else {
        return fail(
            "bad_request",
            "Those arguments aren't right for this operation.",
        );
    };
    let name = a.name.clone().unwrap_or_default();
    // adopt_arena (0.20.0) needs the arena to exist, not a record
    if op == "adopt_arena" {
        if !world.arenas().contains(&name) {
            return fail("not_found", "No arena of that name exists.");
        }
    } else if !matches!(op, "request_arena" | "create_arena")
        && a.name.is_some()
        && !book.records.contains_key(&name)
    {
        return fail("not_found", "No arena of that name has a record.");
    }
    let is_staff = matches!(
        op,
        "approve_arena"
            | "decline_arena"
            | "suspend_arena"
            | "transfer_arena"
            | "adopt_arena"
            | "create_arena"
            | "set_arena_limit"
            | "list_arena_limits"
    );
    if is_staff && !world.has_global_cap(&player, CAP_ARENAS) {
        return fail("forbidden", "Only the zone's staff may do that.");
    }
    if matches!(op, "add_arena_comod" | "remove_arena_comod") {
        // since 0.28.0 `arena_comods` in the arena's scope (the owner's
        // record grant, or a group there), or zone-wide `zonelink_arenas`;
        // a co-mod may still remove themself
        let named = a.player.as_deref().unwrap_or_default();
        let may = super::rights::allows(world, book, op, &name, &player)
            || (op == "remove_arena_comod" && named.trim().eq_ignore_ascii_case(&player));
        if !may {
            return fail(
                "forbidden",
                "Only the arena's owner or staff may change its co-moderators.",
            );
        }
    }
    // an owner's discard and revive: the op is the owner's when the
    // player's global group lacks zonelink_arenas
    let by_owner = matches!(op, "archive_arena" | "revive_arena")
        && !world.has_global_cap(&player, CAP_ARENAS);
    if op == "revive_arena" && by_owner {
        let r = &book.records[&name];
        if !(r.owner == player && r.state == State::Archived) {
            return fail("forbidden", "Only the zone's staff may revive this arena.");
        }
    }
    // since 0.40.0 the owner of a record that isn't declined may discard it
    // where OwnerControls has discard; co-moderators never may
    if op == "archive_arena" && by_owner {
        let r = &book.records[&name];
        if !(policy.controls.allows("discard") && r.owner == player && r.state != State::Declined) {
            return fail(
                "forbidden",
                "Only the zone's staff, or the arena's owner where the zone allows it, may close this arena.",
            );
        }
    }
    if in_flight >= super::ops::MAX_IN_FLIGHT {
        return fail("busy", "Too many requests at once; try again.");
    }
    let now = world.now();
    let start = book.log.len();
    let record = |book: &Book, name: &str| json!({ "arena": book.records[name] });
    let ok = match op {
        "request_arena" => {
            if !is_requestable(&name) || reserved(policy, &name) {
                return fail("name_refused", "That name can't be requested here.");
            }
            let arenas = world.arenas();
            if book.taken(&name, &arenas, None) {
                return fail("name_taken", "That name, or one too like it, is taken.");
            }
            let limit = |which: &str| {
                let mut e = ErrorObj::new("limit_reached", "A limit on new arenas is reached.");
                e.extra.insert("limit".into(), which.into());
                Answer {
                    res: Frame::Res {
                        id: id.to_owned(),
                        ok: None,
                        error: Some(e),
                    },
                    events: Vec::new(),
                }
            };
            // 3. the limits, which bind players and not staff (0.21.0); a
            // staff request doesn't count towards PerDay, staff as they
            // are now
            if let Some(most) = book.limit(world, policy, &player) {
                if book.owned(&player) >= most as usize {
                    return limit("per_player");
                }
                let today = book
                    .log
                    .iter()
                    .filter(|e| e.kind == Kind::Requested && e.at > now.saturating_sub(DAY))
                    .filter(|e| {
                        e.by.as_deref()
                            .is_none_or(|by| !world.has_global_cap(by, CAP_ARENAS))
                    })
                    .count();
                if today >= policy.per_day as usize {
                    return limit("per_day");
                }
            }
            let r = Record {
                name: name.clone(),
                owner: player.clone(),
                state: State::Requested,
                template: a.template.clone().unwrap_or_default(),
                pitch: a.pitch.clone().unwrap_or_default(),
                reason: None,
                comods: None,
            };
            if policy.mode == Mode::Auto {
                let active = Record {
                    state: State::Active,
                    ..r.clone()
                };
                if let Err(e) = world.create(&active) {
                    return fail("internal", &format!("The arena couldn't be made: {e}"));
                }
                book.records.insert(name.clone(), active);
                book.append(now, &name, Kind::Requested, Some(&player), None);
                book.append(now, &name, Kind::Approved, None, None);
                book.append(now, &name, Kind::Created, None, None);
            } else {
                book.records.insert(name.clone(), r);
                book.append(now, &name, Kind::Requested, Some(&player), None);
            }
            record(book, &name)
        }
        "arena_status" => record(book, &name),
        "list_my_arenas" => {
            let mine: Vec<&Record> = book
                .records
                .values()
                .filter(|r| r.owner == player)
                .collect();
            let helping: Vec<&Record> = book
                .records
                .values()
                .filter(|r| r.is_comod(&player))
                .collect();
            // 0.21.0: the player's limit, null for staff
            let per_player = book.limit(world, policy, &player);
            if helping.is_empty() {
                json!({ "arenas": mine, "per_player": per_player })
            } else {
                json!({ "arenas": mine, "helping": helping, "per_player": per_player })
            }
        }
        "arena_log" => {
            let events: Vec<&Event> = book
                .log
                .iter()
                .filter(|e| e.seq > a.after && a.name.as_ref().is_none_or(|n| e.arena == *n))
                .filter(|e| a.with_changes || !e.is_change())
                .take(MAX_LOG_PAGE)
                .collect();
            json!({ "events": events })
        }
        "approve_arena" | "decline_arena" => {
            if book.records[&name].state != State::Requested {
                return fail("wrong_state", "That arena isn't waiting for a decision.");
            }
            if op == "approve_arena" {
                let arenas = world.arenas();
                if book.taken(&name, &arenas, Some(&name)) {
                    return fail("name_taken", "That name became taken while it waited.");
                }
                let active = Record {
                    state: State::Active,
                    ..book.records[&name].clone()
                };
                if let Err(e) = world.create(&active) {
                    return fail("internal", &format!("The arena couldn't be made: {e}"));
                }
                book.records.insert(name.clone(), active);
                book.append(now, &name, Kind::Approved, Some(&player), None);
                book.append(now, &name, Kind::Created, None, None);
            } else {
                let r = book.records.get_mut(&name).expect("record");
                r.state = State::Declined;
                r.reason = a.reason.clone();
                book.append(
                    now,
                    &name,
                    Kind::Declined,
                    Some(&player),
                    a.reason.as_deref(),
                );
            }
            record(book, &name)
        }
        "suspend_arena" => {
            if !matches!(book.records[&name].state, State::Active | State::Archived) {
                return fail(
                    "wrong_state",
                    "Only an active or archived arena can be suspended.",
                );
            }
            let r = book.records.get_mut(&name).expect("record");
            r.state = State::Suspended;
            r.reason = a.reason.clone();
            book.append(
                now,
                &name,
                Kind::Suspended,
                Some(&player),
                a.reason.as_deref(),
            );
            world.close(&name);
            record(book, &name)
        }
        "archive_arena" => {
            if book.records[&name].state != State::Active {
                return fail("wrong_state", "Only an active arena can be archived.");
            }
            if by_owner && !owner_rate(world, policy, &name, now) {
                return owner_rate_fail(id);
            }
            // since 0.40.0 `move_players` sends them to the default arena,
            // as `close` does for a suspended arena
            if !a.move_players && world.occupied(&name) {
                return fail("occupied", "Players are in that arena.");
            }
            book.records.get_mut(&name).expect("record").state = State::Archived;
            book.append(now, &name, Kind::Archived, Some(&player), None);
            world.close(&name);
            record(book, &name)
        }
        "revive_arena" => {
            if !matches!(
                book.records[&name].state,
                State::Suspended | State::Archived
            ) {
                return fail(
                    "wrong_state",
                    "Only a suspended or archived arena can be revived.",
                );
            }
            if by_owner && !owner_rate(world, policy, &name, now) {
                return owner_rate_fail(id);
            }
            let r = book.records.get_mut(&name).expect("record");
            r.state = State::Active;
            r.reason = None;
            book.append(now, &name, Kind::Revived, Some(&player), None);
            record(book, &name)
        }
        "add_arena_comod" => {
            let who = a
                .player
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let r = &book.records[&name];
            // 1. the record is active
            if r.state != State::Active {
                return fail(
                    "wrong_state",
                    "Only an active arena can gain co-moderators.",
                );
            }
            // 2. the per-minute limit, shared with the owner writes; begun
            // once it passes
            let recent = world
                .begun(&name)
                .into_iter()
                .filter(|&t| t + 60 > now)
                .count();
            if recent >= policy.writes_per_minute as usize {
                return limit_fail(
                    id,
                    "Too many changes to this arena in a minute; try again soon.",
                    "per_minute",
                );
            }
            world.begin(&name, now);
            // 3. not the owner nor a co-moderator already
            if r.owner == who || r.is_comod(&who) {
                return fail(
                    "wrong_state",
                    "They already own or help look after this arena.",
                );
            }
            // 4. a player the zone knows
            if !world.knows(&who) {
                return fail("unknown_player", "This zone knows no player of that name.");
            }
            // 5. room for one more
            if r.comods().iter().filter(|n| n.trim() != who).count() >= policy.comods_max as usize {
                return limit_fail(
                    id,
                    "This arena has as many co-moderators as it may.",
                    "comods",
                );
            }
            let r = book.records.get_mut(&name).expect("record");
            let c = r.comods.get_or_insert_with(Vec::new);
            // a name saved with a space at either end (before logins were
            // trimmed, oss-server#336) gives way to the name as it is now
            c.retain(|n| n.trim() != who);
            c.push(who.clone());
            book.append_change(
                now,
                &name,
                &player,
                json!({ "what": "comods", "added": who }),
            );
            record(book, &name)
        }
        "remove_arena_comod" => {
            let who = a
                .player
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let r = &book.records[&name];
            if !matches!(r.state, State::Active | State::Suspended | State::Archived) {
                return fail(
                    "wrong_state",
                    "That arena's co-moderators can't be changed now.",
                );
            }
            // the name as typed also removes one saved with a space at
            // either end, which no login matches any more (oss-server#348)
            if !r.comods().iter().any(|c| c.trim() == who) {
                return fail("not_comod", "They aren't a co-moderator of this arena.");
            }
            let r = book.records.get_mut(&name).expect("record");
            if let Some(c) = &mut r.comods {
                c.retain(|n| n.trim() != who);
                if c.is_empty() {
                    r.comods = None;
                }
            }
            book.append_change(
                now,
                &name,
                &player,
                json!({ "what": "comods", "removed": who }),
            );
            record(book, &name)
        }
        "adopt_arena" => {
            // 1. a requestable name, not reserved: records and frames carry
            // only those (0.20.1), and a public arena's name is only digits
            if !is_requestable(&name) || reserved(policy, &name) {
                return fail("name_refused", "That arena can't be given an owner.");
            }
            // 2. no record but a declined one: an owned arena changes
            // owner with transfer_arena
            if book.owner_record(&name).is_some() {
                return fail(
                    "wrong_state",
                    "That arena has an owner's record already: transfer it instead.",
                );
            }
            // 3. a player the zone knows; PerPlayer is not checked, as
            // staff give the arena on purpose
            let to = a.to.clone().unwrap_or_default().to_ascii_lowercase();
            if !world.knows(&to) {
                return fail("unknown_player", "This zone knows no player of that name.");
            }
            book.records.insert(
                name.clone(),
                Record {
                    name: name.clone(),
                    owner: String::new(),
                    state: State::Active,
                    // not made from a template: the arena's own name (0.20.1)
                    template: name.clone(),
                    pitch: a.pitch.clone().unwrap_or_else(|| name.clone()),
                    reason: None,
                    comods: None,
                },
            );
            hand_over(book, now, &name, &to, &player);
            record(book, &name)
        }
        "create_arena" => {
            // 1. and 2. the name, as for request_arena
            if !is_requestable(&name) || reserved(policy, &name) {
                return fail("name_refused", "That name can't be used here.");
            }
            let arenas = world.arenas();
            if book.taken(&name, &arenas, None) {
                return fail("name_taken", "That name, or one too like it, is taken.");
            }
            // 3. a player the zone knows (the staff player by default)
            let to =
                a.to.as_deref()
                    .map_or_else(|| player.clone(), |t| t.trim().to_ascii_lowercase());
            if !world.knows(&to) {
                return fail("unknown_player", "This zone knows no player of that name.");
            }
            // no limit and no Mode: active at once, logged as an auto request
            let active = Record {
                name: name.clone(),
                owner: to,
                state: State::Active,
                template: a.template.clone().unwrap_or_default(),
                pitch: a.pitch.clone().unwrap_or_else(|| name.clone()),
                reason: None,
                comods: None,
            };
            if let Err(e) = world.create(&active) {
                return fail("internal", &format!("The arena couldn't be made: {e}"));
            }
            book.records.insert(name.clone(), active);
            book.append(now, &name, Kind::Requested, Some(&player), None);
            book.append(now, &name, Kind::Approved, Some(&player), None);
            book.append(now, &name, Kind::Created, None, None);
            record(book, &name)
        }
        "set_arena_limit" => {
            let who = a
                .player
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if !world.knows(&who) {
                return fail("unknown_player", "This zone knows no player of that name.");
            }
            match a.per_player {
                Some(n) => book.limits.insert(who.clone(), n),
                None => book.limits.remove(&who),
            };
            json!({ "player": who, "per_player": a.per_player })
        }
        "list_arena_limits" => json!({ "limits": book.limits_list() }),
        _ => {
            // transfer_arena
            let to =
                a.to.as_deref()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
            let r = &book.records[&name];
            if r.state == State::Requested || r.state == State::Declined || r.owner == to {
                return fail("wrong_state", "That arena can't be transferred to them.");
            }
            // 0.21.0: no limit, as staff move the arena on purpose
            if !world.knows(&to) {
                return fail("unknown_player", "This zone knows no player of that name.");
            }
            // 0.27.0: the scripts first, so a transfer never leaves them
            // enabled for the new owner
            if world.disable_scripts(&name).is_err() {
                return fail(
                    "internal",
                    "The arena's scripts couldn't be disabled, so it was not transferred.",
                );
            }
            hand_over(book, now, &name, &to, &player);
            record(book, &name)
        }
    };
    book.drop_stopped_restarts();
    Answer {
        res: Frame::Res {
            id: id.to_owned(),
            ok: match ok {
                Value::Object(m) => Some(m),
                _ => Some(Map::new()),
            },
            error: None,
        },
        events: book.log[start..].to_vec(),
    }
}

/// Gives the record `name` to `to` (lower case), as `transfer_arena` and
/// `adopt_arena` both do: since 0.10.0 the co-moderators go with the old
/// owner, as the new owner names their own; one `transferred` event, by
/// `by`.
fn hand_over(book: &mut Book, now: u64, name: &str, to: &str, by: &str) {
    let r = book.records.get_mut(name).expect("record");
    r.owner = to.to_owned();
    r.comods = None;
    book.append(now, name, Kind::Transferred, Some(by), None);
}

/// Whether the arena module answers `op`: an arena op or (0.16.0) a
/// control op.
pub fn answers(op: &str) -> bool {
    OPS.contains(&op) || super::controls::OPS.contains(&op)
}

/// What a zone sends after `ready_text`: the caught-up frames, or the
/// error `parse_frame` gives the `ready` (the harness op `catch_up`).
pub fn catch_up(book: &Book, ready_text: &str) -> Result<Vec<Frame>, super::proto::FrameError> {
    match super::proto::parse_frame(ready_text, super::proto::MAX_FRAME)? {
        Frame::Ready {
            arena_after: Some(after),
            arena_changes,
            ..
        } => Ok(book.catch_up(after, arena_changes == Some(true))),
        _ => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skeletons_and_requestable_names() {
        assert_eq!(skeleton("p-ub"), "pub");
        assert_eq!(skeleton("adm1n"), "admln");
        assert_eq!(skeleton("admin"), "admln");
        assert_eq!(skeleton("duel7"), "duel");
        assert_eq!(skeleton("5ky0"), "sky");
        assert!(is_requestable("duel-x"));
        for bad in [
            "Duel",
            "duel7",
            "duel-",
            "du--el",
            "7duel",
            "-duel",
            "",
            "averyveryverylong",
        ] {
            assert!(!is_requestable(bad), "{bad}");
        }
    }

    #[test]
    fn a_bad_policy_value_is_its_default_with_a_warning() {
        let (p, warn) = Policy::from_settings(|k| match k {
            "Mode" => Some("maybe".into()),
            "PerDay" => Some("70000".into()),
            "Templates" => Some("race, Bad1, default".into()),
            _ => None,
        });
        assert_eq!(p.mode, Mode::Approve);
        assert_eq!(p.per_day, 5);
        assert_eq!(p.templates, ["race", "default"]);
        assert_eq!(warn.len(), 3, "{warn:?}");
    }

    #[test]
    fn comods_max_is_0_to_16() {
        let max = |v: &str| {
            let v = v.to_owned();
            Policy::from_settings(move |k| (k == "CoModsMax").then(|| v.clone()))
        };
        assert_eq!(max("16").0.comods_max, 16);
        assert_eq!(max("0").0.comods_max, 0);
        let (p, warn) = max("17");
        assert_eq!((p.comods_max, warn.len()), (5, 1));
        assert_eq!(Policy::default().comods_max, 5);
    }
}
