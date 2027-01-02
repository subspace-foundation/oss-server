//! Staff levels and scopes (zone-link 0.28.0): which capability each link
//! op needs, in which scope, with the record grants and the operator's
//! switches ([`may`]), and what `my_rights` reports ([`rights`]).
//!
//! A player's groups in an arena are their zone-wide group, the staff
//! list's group for the arena, and the group an `active` record gives them
//! there (`arenaowner`, `arenacomod`); a capability holds in the arena's
//! scope when any of them has it, or a record grant gives it. The
//! `zonelink_*` capabilities other than `zonelink_arena` count only in the
//! zone-wide group. Pure: the zone and the conformance harness supply the
//! groups through [`Rights`].

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use super::arenas::{ArenaWorld, Book, State};

/// Reads every arena of the zone for a read op naming no arena.
pub const CAP_ZONE: &str = "zonelink_zone";
/// Reads one arena.
pub const CAP_ARENA: &str = "zonelink_arena";
/// Links the zone, in the game.
pub const CAP_LINK: &str = "zonelink_link";
/// The feature ops.
pub const CAP_FEATURES: &str = "zonelink_features";
/// The staff ops, and the owner ops in every arena.
pub const CAP_ARENAS: &str = "zonelink_arenas";

/// The `mod` arena capabilities.
pub const MOD_CAPS: [&str; 3] = ["arena_bots", "arena_controls", "arena_settings"];
/// The `smod` arena capabilities: the `mod` ones and five more.
pub const SMOD_CAPS: [&str; 8] = [
    "arena_bots",
    "arena_comods",
    "arena_controls",
    "arena_features",
    "arena_privacy",
    "arena_scripts",
    "arena_settings",
    "arena_upload",
];
/// The capabilities that count only in the zone-wide group.
pub const ZONE_ONLY: [&str; 4] = [CAP_ZONE, CAP_LINK, CAP_FEATURES, CAP_ARENAS];
/// Every capability this spec names, in byte order.
pub const PAGE_CAPS: [&str; 13] = [
    "arena_bots",
    "arena_comods",
    "arena_controls",
    "arena_features",
    "arena_privacy",
    "arena_scripts",
    "arena_settings",
    "arena_upload",
    CAP_ARENA,
    CAP_ARENAS,
    CAP_FEATURES,
    CAP_LINK,
    CAP_ZONE,
];

/// The owner's and the co-moderators' groups.
pub const OWNER_GROUP: &str = "arenaowner";
/// The co-moderators' group.
pub const COMOD_GROUP: &str = "arenacomod";

/// A staff level, lowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Every player.
    Default,
    /// Moderators.
    Mod,
    /// Super moderators.
    Smod,
    /// The zone's operators.
    Sysop,
}

impl Level {
    /// The level's name.
    pub fn name(self) -> &'static str {
        match self {
            Level::Default => "default",
            Level::Mod => "mod",
            Level::Smod => "smod",
            Level::Sysop => "sysop",
        }
    }

    /// A level by name.
    pub fn parse(s: &str) -> Option<Level> {
        match s {
            "default" => Some(Level::Default),
            "mod" => Some(Level::Mod),
            "smod" => Some(Level::Smod),
            "sysop" => Some(Level::Sysop),
            _ => None,
        }
    }
}

/// Where a player's group in an arena comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum From {
    /// The zone-wide group.
    Zone,
    /// The staff list's entry for the arena.
    Staff,
    /// The arena's record: its owner.
    Owner,
    /// The arena's record: one of its co-mods.
    Comod,
}

impl From {
    fn name(self) -> &'static str {
        match self {
            From::Zone => "zone",
            From::Staff => "staff",
            From::Owner => "owner",
            From::Comod => "comod",
        }
    }
}

/// What [`may`] asks of a player's groups.
pub trait Caps {
    /// Whether the player's zone-wide group has `cap`.
    fn zone_has(&mut self, player: &str, cap: &str) -> bool;
    /// Whether any of the player's groups that count in `arena` has `cap`:
    /// the zone-wide group, the staff list's group for the arena, and the
    /// group an `active` record gives them there ([`groups`]). Record
    /// grants are not groups: [`holds`] adds them.
    fn arena_has(&mut self, player: &str, arena: &str, cap: &str) -> bool;
    /// Whether `arena` exists ([`ArenaWorld::exists`]): there a declined
    /// record grants nothing, since the arena is a zone arena.
    fn arena_exists(&mut self, arena: &str) -> bool;
}

/// A player's groups by name, for `my_rights`.
pub trait Rights {
    /// The player's zone-wide group (`default` when the staff list has
    /// none).
    fn zone_group(&mut self, player: &str) -> String;
    /// The staff list's group for the player in `arena`, if any.
    fn staff_group(&mut self, player: &str, arena: &str) -> Option<String>;
    /// Every arena where the staff list gives the player a group.
    fn staff_arenas(&mut self, player: &str) -> Vec<String>;
    /// Whether `group` has `cap`.
    fn group_has(&mut self, group: &str, cap: &str) -> bool;
    /// `group`'s level: `arenaowner` ranks as `smod` and `arenacomod` as
    /// `mod` whatever the zone says.
    fn level(&mut self, group: &str) -> Level;
}

/// The groups that count for `player` in `arena`, highest priority first:
/// zone-wide, the staff list's, the record's (only while it is `active`).
pub fn groups<R: Rights + ?Sized>(
    r: &mut R,
    book: &Book,
    player: &str,
    arena: &str,
) -> Vec<(String, From)> {
    let mut out = vec![(r.zone_group(player), From::Zone)];
    if let Some(g) = r.staff_group(player, arena) {
        out.push((g, From::Staff));
    }
    if let Some(rec) = book.records.get(arena)
        && rec.state == State::Active
    {
        if rec.owner == player {
            out.push((OWNER_GROUP.to_owned(), From::Owner));
        } else if rec.is_comod(player) {
            out.push((COMOD_GROUP.to_owned(), From::Comod));
        }
    }
    out
}

/// The arena capabilities a record grants: the `smod` ones to its owner,
/// the `mod` ones to its co-mods, while it is `active`.
pub fn grant_caps(owner_active: bool, comod_active: bool) -> &'static [&'static str] {
    if owner_active {
        &SMOD_CAPS
    } else if comod_active {
        &MOD_CAPS
    } else {
        &[]
    }
}

/// The arena capabilities a record grants `player` in its arena: the
/// `smod` ones to its owner (`active_only`: only while it is `active`), the
/// `mod` ones to its co-mods while it is `active`. A declined record grants
/// nothing on an arena that `exists`: that arena is a zone arena
/// ([`Book::owner_record`]). On one that doesn't, its owner still reaches
/// the op's own state check.
fn granted(
    book: &Book,
    player: &str,
    arena: &str,
    active_only: bool,
    exists: bool,
) -> &'static [&'static str] {
    match book.records.get(arena) {
        Some(rec)
            if rec.owner == player
                && (rec.state == State::Active || !active_only)
                && !(exists && rec.state == State::Declined) =>
        {
            &SMOD_CAPS
        }
        Some(rec) if rec.comod_active(player) => &MOD_CAPS,
        _ => &[],
    }
}

/// Whether `cap` holds for `player` in `arena`'s scope: in the zone-wide
/// group only for [`ZONE_ONLY`] capabilities, else in any group that
/// counts there (zone-wide, the staff list's, an `active` record's) or by
/// a record grant (`active_only`: an owner's grant only while the record
/// is `active`).
pub fn holds(
    r: &mut dyn Caps,
    book: &Book,
    player: &str,
    arena: &str,
    cap: &str,
    active_only: bool,
) -> bool {
    if ZONE_ONLY.contains(&cap) {
        return r.zone_has(player, cap);
    }
    let exists = r.arena_exists(arena);
    granted(book, player, arena, active_only, exists).contains(&cap)
        || r.arena_has(player, arena, cap)
}

/// [`Caps`] of an [`ArenaWorld`]: the zone's own capability checks, the
/// zone-wide-only capabilities from the global group alone.
pub struct Via<'a, W: ArenaWorld + ?Sized>(pub &'a mut W);

impl<W: ArenaWorld + ?Sized> Caps for Via<'_, W> {
    fn zone_has(&mut self, player: &str, cap: &str) -> bool {
        self.0.has_global_cap(player, cap)
    }
    fn arena_has(&mut self, player: &str, arena: &str, cap: &str) -> bool {
        if ZONE_ONLY.contains(&cap) {
            return self.0.has_global_cap(player, cap);
        }
        self.0.has_arena_cap(player, arena, cap)
    }
    fn arena_exists(&mut self, arena: &str) -> bool {
        self.0.exists(arena)
    }
}

/// Whether `player` (lower case) may send `op` naming `arena` by their
/// groups and the record grants ([`may_caps`]), the operator's switches
/// left to the op. Not for the feature ops, whose owner answer needs
/// `OwnerMay`.
pub fn allows<W: ArenaWorld + ?Sized>(
    world: &mut W,
    book: &Book,
    op: &str,
    arena: &str,
    player: &str,
) -> bool {
    let mut args = Map::new();
    let key = if matches!(op, "get_settings" | "get_map" | "list_files") {
        "arena"
    } else {
        "name"
    };
    args.insert(key.into(), arena.into());
    may_caps(&mut Via(world), book, false, op, &args, player) == Some(Verdict::Allowed)
}

/// [`Caps`] from a player's groups by name, for a world that knows them
/// ([`Rights`]) and the records.
pub struct ByGroups<'a, R: Rights + ?Sized> {
    /// The groups.
    pub rights: &'a mut R,
    /// The records.
    pub book: &'a Book,
}

impl<R: Rights + ?Sized> Caps for ByGroups<'_, R> {
    fn zone_has(&mut self, player: &str, cap: &str) -> bool {
        let g = self.rights.zone_group(player);
        self.rights.group_has(&g, cap)
    }
    fn arena_has(&mut self, player: &str, arena: &str, cap: &str) -> bool {
        groups(self.rights, self.book, player, arena)
            .iter()
            .any(|(g, _)| self.rights.group_has(g, cap))
    }
    /// The arena taken as existing, as [`may`] takes it.
    fn arena_exists(&mut self, _arena: &str) -> bool {
        true
    }
}

/// The operator's switches that bind the arena ops.
#[derive(Debug, Clone, Default)]
pub struct Switches {
    /// `[Arenas] OwnerWrites`: `settings`, `map`, `files`, `pack`, `npcs`,
    /// `bots`, `scripts`.
    pub writes: BTreeSet<String>,
    /// `[Arenas] OwnerControls`: `restart`, `messages`, `privacy`, and
    /// since zone-link 0.40.0 `discard`.
    pub controls: BTreeSet<String>,
    /// `OwnerScripts` is `on` (see [`Switches::scripts_on`]).
    pub scripts: bool,
    /// `[Features] OwnerMay` is `listed`.
    pub owner_may_listed: bool,
    /// `[Features] OwnerList`.
    pub owner_list: Vec<String>,
}

impl Switches {
    /// Owner scripts are on: `OwnerScripts` is `on` and `OwnerWrites`
    /// names `scripts`.
    pub fn scripts_on(&self) -> bool {
        self.scripts && self.writes.contains("scripts")
    }
}

/// Words of a comma-separated switch, lower case.
pub fn words(text: &str) -> BTreeSet<String> {
    text.split(',')
        .map(|w| w.trim().to_ascii_lowercase())
        .filter(|w| !w.is_empty())
        .collect()
}

/// What step 7 of Authorizing a request answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The request goes on.
    Allowed,
    /// `forbidden`.
    Forbidden,
    /// `owner_route_removed`: an owner sent a feature op.
    OwnerRouteRemoved,
}

impl Verdict {
    /// The harness's name for it.
    pub fn name(self) -> &'static str {
        match self {
            Verdict::Allowed => "allowed",
            Verdict::Forbidden => "forbidden",
            Verdict::OwnerRouteRemoved => "owner_route_removed",
        }
    }

    fn of(b: bool) -> Verdict {
        if b {
            Verdict::Allowed
        } else {
            Verdict::Forbidden
        }
    }
}

/// The ops that need only a binding.
const OPEN_OPS: [&str; 6] = [
    "request_arena",
    "arena_status",
    "list_my_arenas",
    "arena_log",
    "my_rights",
    "zone_info",
];
/// The staff ops: `zonelink_arenas` zone-wide.
const STAFF_OPS: [&str; 9] = [
    "approve_arena",
    "decline_arena",
    "suspend_arena",
    "archive_arena",
    "transfer_arena",
    "adopt_arena",
    "create_arena",
    "set_arena_limit",
    "list_arena_limits",
];
/// The feature ops that change features, or check one.
const FEATURE_OPS: [&str; 5] = [
    "install_feature",
    "update_feature",
    "configure_feature",
    "remove_feature",
    "check_feature",
];
/// The read-only feature ops: also `zonelink_zone` zone-wide.
const FEATURE_READS: [&str; 3] = ["list_features", "feature_log", "list_zone_packs"];

/// Whether `op` is a request op of this spec.
pub fn known_op(op: &str) -> bool {
    OPEN_OPS.contains(&op)
        || STAFF_OPS.contains(&op)
        || FEATURE_OPS.contains(&op)
        || FEATURE_READS.contains(&op)
        || matches!(
            op,
            "list_arenas"
                | "get_settings"
                | "get_map"
                | "list_files"
                | "configure_zone_pack"
                | "revive_arena"
                | "add_arena_comod"
                | "remove_arena_comod"
                | "arena_content"
                | "list_arena_scripts"
                | "get_arena_script"
                | "arena_script_log"
                | "set_arena_settings"
                | "set_arena_map"
                | "add_arena_file"
                | "remove_arena_file"
                | "set_arena_pack"
                | "set_arena_npc_pack"
                | "set_arena_script"
                | "remove_arena_script"
                | "set_arena_script_enabled"
                | "wipe_arena_script_data"
                | "get_arena_timers"
                | "set_arena_timers"
                | "install_arena_feature"
                | "set_arena_feature_settings"
                | "set_arena_feature_graphics"
                | "arena_zone_packs"
                | "set_arena_zone_pack"
                | "remove_arena_feature"
                | "arena_controls"
                | "restart_arena"
                | "cancel_restart"
                | "set_arena_messages"
                | "set_arena_privacy"
                | "list_bots"
                | "set_bots"
        )
}

/// An argument as text, trimmed and lower case.
fn text(args: &Map<String, Value>, k: &str) -> String {
    args.get(k)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

/// The arena an op names: `arena` for the read ops, else `name`.
pub fn arena_of(op: &str, args: &Map<String, Value>) -> String {
    if matches!(op, "get_settings" | "get_map" | "list_files") {
        text(args, "arena")
    } else {
        text(args, "name")
    }
}

/// Step 7 of Authorizing a request, `forbidden`, by Who may use each op:
/// whether `player` (lower case) may send `op` with `args`, the arguments
/// taken as valid and the arena as existing. `None` for an op this spec
/// does not have. [`may_caps`], then [`switches_allow`].
pub fn may(
    r: &mut dyn Caps,
    book: &Book,
    sw: &Switches,
    op: &str,
    args: &Map<String, Value>,
    player: &str,
) -> Option<Verdict> {
    let v = may_caps(r, book, sw.owner_may_listed, op, args, player)?;
    if v == Verdict::Allowed && !switches_allow(r, sw, op, args, player) {
        return Some(Verdict::Forbidden);
    }
    Some(v)
}

/// The capability column of Who may use each op, with its "also" column
/// and the record grants, but not the operator's switches: whether the
/// player's groups let them send `op`. `owner_may_listed` is whether
/// `[Features] OwnerMay` is `listed`, which turns an owner's feature op
/// into [`Verdict::OwnerRouteRemoved`]. `None` for an op this spec does
/// not have.
pub fn may_caps(
    r: &mut dyn Caps,
    book: &Book,
    owner_may_listed: bool,
    op: &str,
    args: &Map<String, Value>,
    player: &str,
) -> Option<Verdict> {
    if !known_op(op) {
        return None;
    }
    let arena = arena_of(op, args);
    let staff = r.zone_has(player, CAP_ARENAS);
    let features = r.zone_has(player, CAP_FEATURES);
    let cap = |r: &mut dyn Caps, c: &str, active_only: bool| {
        holds(r, book, player, &arena, c, active_only)
    };
    let v = match op {
        o if OPEN_OPS.contains(&o) || o == "list_arenas" => Verdict::Allowed,
        // since 0.40.0 the owner of a record that isn't declined, where
        // OwnerControls has discard (switches_allow); before the staff ops
        "archive_arena" => Verdict::of(
            staff
                || book
                    .records
                    .get(&arena)
                    .is_some_and(|rec| rec.owner == player && rec.state != State::Declined),
        ),
        o if STAFF_OPS.contains(&o) => Verdict::of(staff),
        o if FEATURE_READS.contains(&o) => Verdict::of(features || r.zone_has(player, CAP_ZONE)),
        "configure_zone_pack" => Verdict::of(features),
        o if FEATURE_OPS.contains(&o) => {
            if features {
                Verdict::Allowed
            } else if owner_may_listed
                && book
                    .records
                    .values()
                    .any(|rec| rec.owner == player && rec.state == State::Active)
            {
                Verdict::OwnerRouteRemoved
            } else {
                Verdict::Forbidden
            }
        }
        // since 0.43.0 also `zonelink_arenas` zone-wide
        "get_settings" | "get_map" | "list_files" => Verdict::of(
            cap(r, "arena_settings", true)
                || cap(r, CAP_ARENA, true)
                || r.zone_has(player, CAP_ZONE)
                || staff,
        ),
        "arena_content" | "list_arena_scripts" | "get_arena_script" | "arena_script_log"
        | "set_arena_settings" | "get_arena_timers" | "set_arena_timers" => {
            Verdict::of(cap(r, "arena_settings", false) || staff)
        }
        // zone-link 0.29.0: picks with the same rights as the settings
        "set_arena_feature_settings" | "set_arena_feature_graphics" => {
            Verdict::of(cap(r, "arena_settings", false) || features)
        }
        // zone-link 0.41.0: also zonelink_arenas zone-wide, except on a zone
        // arena (no record, or only a declined one), where only
        // zonelink_features or the capability there will do
        "arena_zone_packs" | "set_arena_zone_pack" => Verdict::of(
            cap(r, "arena_settings", false)
                || features
                || (staff && book.owner_record(&arena).is_some()),
        ),
        "set_arena_map" | "add_arena_file" | "remove_arena_file" | "set_arena_pack"
        | "set_arena_npc_pack" => Verdict::of(cap(r, "arena_upload", false) || staff),
        "set_arena_script"
        | "remove_arena_script"
        | "set_arena_script_enabled"
        | "wipe_arena_script_data" => Verdict::of(cap(r, "arena_scripts", false) || staff),
        "install_arena_feature" => Verdict::of(cap(r, "arena_features", false) || features),
        "remove_arena_feature" => Verdict::of(cap(r, "arena_features", false) || staff || features),
        "arena_controls" | "restart_arena" | "cancel_restart" | "set_arena_messages" => {
            Verdict::of(cap(r, "arena_controls", false) || staff)
        }
        "set_arena_privacy" => Verdict::of(cap(r, "arena_privacy", false) || staff),
        "list_bots" | "set_bots" => Verdict::of(cap(r, "arena_bots", true) || staff),
        "add_arena_comod" => Verdict::of(cap(r, "arena_comods", false) || staff),
        "remove_arena_comod" => {
            Verdict::of(cap(r, "arena_comods", false) || staff || text(args, "player") == player)
        }
        "revive_arena" => Verdict::of(
            staff
                || book
                    .records
                    .get(&arena)
                    .is_some_and(|rec| rec.owner == player && rec.state == State::Archived),
        ),
        _ => Verdict::Forbidden,
    };
    Some(v)
}

/// The switches column of Who may use each op: whether the operator's
/// switches let anyone send `op` with `args`. `set_bots` skips
/// `OwnerWrites` when the player's zone-wide group has `arena_bots` or
/// `zonelink_arenas`.
pub fn switches_allow(
    r: &mut dyn Caps,
    sw: &Switches,
    op: &str,
    args: &Map<String, Value>,
    player: &str,
) -> bool {
    let write = |k: &str| sw.writes.contains(k);
    let control = |k: &str| sw.controls.contains(k);
    let listed = || {
        let id = text(args, "id");
        sw.owner_may_listed && sw.owner_list.iter().any(|l| l.eq_ignore_ascii_case(&id))
    };
    match op {
        "set_arena_settings" => write("settings"),
        "set_arena_map" => write("map"),
        "add_arena_file" | "remove_arena_file" => write("files"),
        "set_arena_pack" => write("pack"),
        "set_arena_npc_pack" => write("npcs"),
        "set_arena_timers" => write("timers"),
        "set_arena_script" => sw.scripts_on(),
        "set_arena_script_enabled" => {
            args.get("enabled").and_then(Value::as_bool) != Some(true) || sw.scripts_on()
        }
        "install_arena_feature" | "set_arena_feature_settings" | "set_arena_feature_graphics" => {
            listed()
        }
        "set_arena_zone_pack" => write("look"),
        "restart_arena" | "cancel_restart" => control("restart"),
        "set_arena_messages" => control("messages"),
        "set_arena_privacy" => control("privacy"),
        // the owner's discard; staff archive whatever OwnerControls holds
        "archive_arena" => control("discard") || r.zone_has(player, CAP_ARENAS),
        "set_bots" => {
            write("bots") || r.zone_has(player, CAP_ARENAS) || r.zone_has(player, "arena_bots")
        }
        _ => true,
    }
}

/// The capabilities of this spec that `group` has, in byte order.
fn page_caps<R: Rights + ?Sized>(r: &mut R, group: &str) -> Vec<&'static str> {
    PAGE_CAPS
        .into_iter()
        .filter(|c| r.group_has(group, c))
        .collect()
}

/// The highest-ranked of the groups that count, by level: the zone-wide
/// one when it ranks at least as high as the others, else the staff
/// list's when it ranks at least as high as the record's, else the
/// record's.
pub fn effective<R: Rights + ?Sized>(r: &mut R, groups: &[(String, From)]) -> (String, From) {
    let levels: Vec<Level> = groups.iter().map(|(g, _)| r.level(g)).collect();
    for (i, g) in groups.iter().enumerate() {
        if levels[i + 1..].iter().all(|l| levels[i] >= *l) {
            return g.clone();
        }
    }
    groups
        .last()
        .cloned()
        .unwrap_or(("default".to_owned(), From::Zone))
}

/// What `my_rights` answers for `player` (lower case). Each arena entry
/// merges every group that counts there into `group`, `from` and
/// `capabilities`, and since 0.34.0 also gives the staff list's line for the
/// arena on its own in `staff` (its group, level and arena capabilities, or
/// `null`): a numbered copy that has no entry of its own holds `zone`'s
/// capabilities and `staff`'s.
pub fn rights<R: Rights + ?Sized>(r: &mut R, book: &Book, player: &str) -> Value {
    let zone = r.zone_group(player);
    let zone_level = r.level(&zone);
    let zone_caps = page_caps(r, &zone);
    let mut names: BTreeSet<String> = r.staff_arenas(player).into_iter().collect();
    for rec in book.records.values() {
        // an arena group: an `active` record's; or a record they own
        let mine =
            (rec.owner == player && rec.state != State::Declined) || rec.comod_active(player);
        if mine {
            names.insert(rec.name.clone());
        }
    }
    let mut arenas = Vec::new();
    for name in names {
        let gs = groups(r, book, player, &name);
        let (group, from) = effective(r, &gs);
        let level = r.level(&group);
        let rec = book.records.get(&name);
        let record = rec
            .filter(|rec| rec.owner == player || rec.is_comod(player))
            .map(|rec| serde_json::to_value(rec.state).unwrap_or(Value::Null))
            .unwrap_or(Value::Null);
        let caps: Vec<&str> = PAGE_CAPS
            .into_iter()
            .filter(|c| {
                if ZONE_ONLY.contains(c) {
                    zone_caps.contains(c)
                } else {
                    let active = rec.is_some_and(|rec| rec.state == State::Active);
                    // an active record: `exists` changes nothing
                    (active && granted(book, player, &name, true, true).contains(c))
                        || gs.iter().any(|(g, _)| r.group_has(g, c))
                }
            })
            .collect();
        // since 0.34.0 the staff list's line on its own, so a site can tell
        // what holds in a numbered copy that has no entry of its own, where
        // the base arena's record does not count
        let staff = match r.staff_group(player, &name) {
            Some(g) => {
                let level = r.level(&g);
                let caps: Vec<&str> = page_caps(r, &g)
                    .into_iter()
                    .filter(|c| !ZONE_ONLY.contains(c))
                    .collect();
                json!({ "group": g, "level": level.name(), "capabilities": caps })
            }
            None => Value::Null,
        };
        arenas.push(json!({
            "arena": name,
            "group": group,
            "level": level.name(),
            "from": from.name(),
            "record": record,
            "staff": staff,
            "capabilities": caps,
        }));
    }
    json!({
        "zone": { "group": zone, "level": zone_level.name(), "capabilities": zone_caps },
        "arenas": arenas,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::zonelink::arenas::Record;

    /// Groups as a test gives them: `zonelink_arenas` zone-wide for the
    /// names in `staff`, nothing else.
    struct Staff(&'static [&'static str]);

    impl Caps for Staff {
        fn zone_has(&mut self, player: &str, cap: &str) -> bool {
            cap == CAP_ARENAS && self.0.contains(&player)
        }
        fn arena_has(&mut self, _player: &str, _arena: &str, _cap: &str) -> bool {
            false
        }
        fn arena_exists(&mut self, _arena: &str) -> bool {
            true
        }
    }

    fn book(owner: &str, state: &str) -> Book {
        let r: Record = serde_json::from_value(json!({
            "name": "skyhall", "owner": owner, "state": state,
            "template": "default", "pitch": "Open sky.", "reason": null,
        }))
        .expect("record");
        let mut b = Book::default();
        b.records.insert(r.name.clone(), r);
        b
    }

    fn switches(controls: &str) -> Switches {
        Switches {
            controls: words(controls),
            ..Switches::default()
        }
    }

    fn archive(b: &Book, sw: &Switches, player: &str) -> Verdict {
        let mut args = Map::new();
        args.insert("name".into(), "skyhall".into());
        may(
            &mut Staff(&["zone mod"]),
            b,
            sw,
            "archive_arena",
            &args,
            player,
        )
        .expect("known op")
    }

    /// zone-link 0.40.0, Who may use the arena ops: the owner of a record
    /// that isn't declined may archive it where OwnerControls has discard;
    /// staff may whatever it holds; no one else.
    #[test]
    fn the_owner_discards_where_the_zone_allows_it() {
        let on = switches("privacy, discard");
        let off = switches("privacy, restart, messages");
        let active = book("nova pilot", "active");
        assert_eq!(archive(&active, &on, "nova pilot"), Verdict::Allowed);
        assert_eq!(archive(&active, &off, "nova pilot"), Verdict::Forbidden);
        assert_eq!(archive(&active, &on, "gale runner"), Verdict::Forbidden);
        assert_eq!(archive(&active, &off, "zone mod"), Verdict::Allowed);
        // the state is checked after: wrong_state, not forbidden
        let suspended = book("nova pilot", "suspended");
        assert_eq!(archive(&suspended, &on, "nova pilot"), Verdict::Allowed);
        // a declined record has freed its name
        let declined = book("nova pilot", "declined");
        assert_eq!(archive(&declined, &on, "nova pilot"), Verdict::Forbidden);
        assert_eq!(archive(&declined, &on, "zone mod"), Verdict::Allowed);
    }
}
