//! `capman`: groups and capabilities (ASSS `capman.c`).
//!
//! A player's groups come from `conf/staff.conf`, but only for authenticated
//! players; everyone else is in `default`. In an arena up to three groups
//! count (zone-link 0.28.0, "Staff levels"): the zone-wide group
//! (`(global)`), the staff list's group for the arena's base name, and
//! `arenaowner` or `arenacomod` from an owned arena's active record. No group
//! takes away what another gives: a capability holds when any of them has it
//! (`conf/groupdef.conf` lists it in the group's section), so a zone sysop
//! who owns an arena keeps every sysop capability there and still has the
//! owner's. The one group a player is reported in ([`Groups::group`]) is the
//! highest of them: the zone-wide group when it ranks at least as high as
//! each of the others, else the staff list's when it ranks at least as high
//! as the record's, else the record's. A group ranks at least as high as
//! another when it is the same group or has `higher_than_<other>`.
//! `?setgroup -t` replaces them all for the session.

use crate::arena::ArenaId;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Event, Owner, Scope};
use crate::zone::Zone;

use super::core::{Action, NewPlayer, PlayerAction};
use super::zonelink::rights::Level;

/// The default group.
pub const DEFAULT_GROUP: &str = "default";
/// `staff.conf` section for zone-wide groups (ASSS `AG_GLOBAL`).
pub const GLOBAL_SECTION: &str = "(global)";
/// `staff.conf` section of group passwords (`?grplogin`).
pub const PASSWORDS_SECTION: &str = "GroupPasswords";
/// Sees private frequencies; also marks staff in the login response.
pub const CAP_SEE_PRIV_FREQ: &str = "seeprivfreq";
/// May send sound messages.
pub const CAP_SOUND_MESSAGES: &str = "sendsoundmessages";
/// May send staff chat.
pub const CAP_SEND_MOD_CHAT: &str = "sendmodchat";
/// Receives staff chat.
pub const CAP_MOD_CHAT: &str = "seemodchat";
/// May look into private arenas (`#name`).
pub const CAP_SEE_PRIV_ARENA: &str = "seeprivarena";

/// Capability checks (ASSS `Icapman`).
pub trait Capabilities: Send + Sync {
    /// Does `cap` hold for the player in the arena they are in: does a
    /// group that counts for them have it, or does the arena's `active`
    /// record grant it to them as its owner or a co-mod ([`holds`])?
    fn has_capability(&self, zone: &mut Zone, player: PlayerId, cap: &str) -> bool;
    /// Would `cap` hold for the player in `arena` ([`holds`])?
    fn has_capability_in_arena(
        &self,
        zone: &mut Zone,
        player: PlayerId,
        arena: ArenaId,
        cap: &str,
    ) -> bool;
    /// Does the global group of `name` have `cap`?
    fn has_capability_by_name(&self, zone: &mut Zone, name: &str, cap: &str) -> bool;
    /// Would `name` have `cap` in arenas with base name `arena_base`: does
    /// any group that counts for them there (zone-wide, the staff list's
    /// for the arena, an owned arena's record) have it, or does that record
    /// grant it ([`holds`])? Needs no player to be connected. The default
    /// ignores the arena.
    fn has_capability_by_name_in_arena(
        &self,
        zone: &mut Zone,
        name: &str,
        arena_base: &str,
        cap: &str,
    ) -> bool {
        let _ = arena_base;
        self.has_capability_by_name(zone, name, cap)
    }
    /// Over the zone link (zone-link 0.28.0): would `name` have `cap` in
    /// exactly the arena `arena` (lower case, base name `arena_base`)? As
    /// [`Capabilities::has_capability_by_name_in_arena`], except that an
    /// owned arena's record counts only in its own arena, not in numbered
    /// copies of it, and only by its group (the link's own rules add the
    /// record's grant); a staff list line for the base name covers them
    /// all.
    /// The link's checks ask this, so an implementation of its own is used.
    /// The default asks [`Capabilities::has_capability_by_name_in_arena`]
    /// with `arena_base` alone and ignores `arena`, so an implementation
    /// that counts arena records, or wraps capman, must override it.
    fn has_link_capability(
        &self,
        zone: &mut Zone,
        name: &str,
        arena_base: &str,
        arena: &str,
        cap: &str,
    ) -> bool {
        let _ = arena;
        self.has_capability_by_name_in_arena(zone, name, arena_base, cap)
    }
    /// Does `a` outrank `b`: have `higher_than_<group>` for every group that
    /// counts for `b`, not only the one `b` is reported in?
    fn higher_than(&self, zone: &mut Zone, a: PlayerId, b: PlayerId) -> bool;
}

/// Group management (ASSS `Igroupman`).
pub trait Groups: Send + Sync {
    /// The player's current group: the one they are reported in.
    fn group(&self, zone: &Zone, player: PlayerId) -> String;
    /// Every group that counts for the player where they are, the reported
    /// one among them.
    fn groups(&self, zone: &Zone, player: PlayerId) -> Vec<String> {
        vec![self.group(zone, player)]
    }
    /// Sets the group for this session only.
    fn set_temp_group(&self, zone: &mut Zone, player: PlayerId, group: &str);
    /// Sets the group permanently (globally or for the player's arena).
    fn set_perm_group(
        &self,
        zone: &mut Zone,
        player: PlayerId,
        group: &str,
        global: bool,
        info: &str,
    );
    /// Takes away the group the player is reported in, permanently; any
    /// other group that counts for them stays (`default` when none does).
    fn remove_group(&self, zone: &mut Zone, player: PlayerId, info: &str);
    /// Whether the group the player is reported in is the one an owned
    /// arena's record gives them there, which [`Groups::remove_group`] drops
    /// only until they next enter the arena. The default: never.
    fn group_from_record(&self, zone: &Zone, player: PlayerId) -> bool {
        let _ = (zone, player);
        false
    }
    /// Checks a group password from `staff.conf` `[GroupPasswords]`.
    fn check_group_password(&self, zone: &mut Zone, group: &str, password: &str) -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Source {
    #[default]
    Default,
    Global,
    Arena,
    Temp,
    /// The owner or a co-moderator of the arena's active record (`arenaown`).
    Owner,
}

/// A player's groups: the one they are reported in (`group`, from
/// `source`) and every group that counts for their capabilities
/// (`counted`, highest-priority first: zone-wide, staff list for the arena,
/// record), the reported one among them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GroupData {
    group: String,
    source: Source,
    counted: Vec<(String, Source)>,
}

impl Default for GroupData {
    fn default() -> Self {
        Self::only("none", Source::Default)
    }
}

impl GroupData {
    /// One group, which is all that counts.
    fn only(group: &str, source: Source) -> Self {
        Self {
            group: group.to_owned(),
            source,
            counted: vec![(group.to_owned(), source)],
        }
    }
}

fn files(
    zone: &mut Zone,
) -> (
    Option<std::sync::Arc<crate::config::ConfigFile>>,
    Option<std::sync::Arc<crate::config::ConfigFile>>,
) {
    (
        zone.cfg.open(None, "groupdef.conf").ok(),
        zone.cfg.open(None, "staff.conf").ok(),
    )
}

/// ASSS `update_group`, with every group that counts kept.
fn compute_group(zone: &mut Zone, player: PlayerId, arena: Option<ArenaId>) -> GroupData {
    let Some(p) = zone.players.get(player) else {
        return GroupData::default();
    };
    if !p.authenticated {
        return GroupData::only(DEFAULT_GROUP, Source::Default);
    }
    let name = p.name.clone();
    let base = arena
        .and_then(|a| zone.arenas.get(a))
        .map(|a| a.basename.clone());
    let counted = counted_groups(zone, &name, base.as_deref(), base.as_deref());
    from_counted(zone, counted)
}

/// The groups that count for `name`, in arenas with base name `base` if
/// given, highest-priority first: their zone-wide group, the staff list's
/// group for the arena, and the group an owned arena's active record gives
/// them there (`arenaowner` for its owner, else `arenacomod` for a
/// co-moderator, zone-link 0.10.0).
///
/// `record` names the arena whose record gives the owner's or co-mod's
/// group: in the game the base name, so numbered copies of an owned arena
/// share it; over the zone link the arena's exact name, as zone-link's
/// records do.
fn counted_groups(
    zone: &mut Zone,
    name: &str,
    base: Option<&str>,
    record: Option<&str>,
) -> Vec<(String, Source)> {
    let staff = files(zone).1;
    let mut counted = Vec::new();
    if let Some(g) = staff.as_ref().and_then(|s| s.get(GLOBAL_SECTION, name)) {
        counted.push((g.to_owned(), Source::Global));
    }
    let Some(base) = base else {
        return counted;
    };
    // zone-link 0.28.0: in an arena the zone-wide group counts too, and
    // without a staff line it is `default`
    if counted.is_empty() {
        counted.push((DEFAULT_GROUP.to_owned(), Source::Default));
    }
    if let Some(g) = staff.as_ref().and_then(|s| s.get(base, name)) {
        counted.push((g.to_owned(), Source::Arena));
    }
    let record = record.unwrap_or(base);
    if super::arenaown::owns_active(zone, name, record) {
        counted.push((
            super::zonelink::arenas::OWNER_GROUP.to_owned(),
            Source::Owner,
        ));
    } else if super::arenaown::helps_active(zone, name, record) {
        counted.push((
            super::zonelink::arenas::COMOD_GROUP.to_owned(),
            Source::Owner,
        ));
    }
    counted
}

/// Whether `a` ranks at least as high as `b`: the same group, or one with
/// `higher_than_<b>`.
fn at_least(zone: &mut Zone, a: &str, b: &str) -> bool {
    a == b || group_has(zone, a, &format!("higher_than_{b}"))
}

/// The groups that count, with the one reported picked from them: the
/// first that ranks at least as high as every one after it (the last
/// otherwise), or `default` when none counts.
fn from_counted(zone: &mut Zone, counted: Vec<(String, Source)>) -> GroupData {
    if counted.is_empty() {
        return GroupData::only(DEFAULT_GROUP, Source::Default);
    }
    let mut pick = counted.len() - 1;
    for (i, (g, _)) in counted.iter().enumerate() {
        if counted[i + 1..]
            .iter()
            .all(|(other, _)| at_least(zone, g, other))
        {
            pick = i;
            break;
        }
    }
    let (group, source) = counted[pick].clone();
    GroupData {
        group,
        source,
        counted,
    }
}

/// Whether `cap` holds for a player whose groups that count are `g` and
/// whose place in the arena's `active` record is `record` ([`holds`]).
fn player_has(zone: &mut Zone, g: &GroupData, record: Option<RecordRole>, cap: &str) -> bool {
    let defs = files(zone).0;
    holds(
        g.counted.iter().map(|(group, _)| group.as_str()),
        record,
        cap,
        &|group, cap| defs.as_ref().is_some_and(|f| f.get(group, cap).is_some()),
    )
}

/// A player's place in the `active` record of an arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordRole {
    /// Its owner: `arenaowner`, ranked `smod`.
    Owner,
    /// One of its co-mods: `arenacomod`, ranked `mod`.
    Comod,
}

impl RecordRole {
    /// The level the record gives: `smod` to its owner, `mod` to a co-mod.
    pub fn level(self) -> Level {
        match self {
            RecordRole::Owner => Level::Smod,
            RecordRole::Comod => Level::Mod,
        }
    }

    /// Whether the record grants `cap`: the `smod` arena capabilities to its
    /// owner and the `mod` ones to a co-mod, as zone link's rights have them
    /// ([`grant_caps`](super::zonelink::rights::grant_caps)), whatever the
    /// group definitions say.
    pub fn grants(self, cap: &str) -> bool {
        super::zonelink::rights::grant_caps(self == RecordRole::Owner, self == RecordRole::Comod)
            .contains(&cap)
    }
}

/// In the game: whether `cap` holds for a player with `groups` (the groups
/// that count for them) and place `record` in the arena's `active` record:
/// a group has it, or the record grants it. The grant goes with the
/// player, not a group, so it holds under a session group (`?grplogin`,
/// `?setgroup -t`) and after `?rmgroup` too. Lua's `player.has` uses this
/// rule as well.
pub fn holds<'a>(
    groups: impl IntoIterator<Item = &'a str>,
    record: Option<RecordRole>,
    cap: &str,
    group_has: &dyn Fn(&str, &str) -> bool,
) -> bool {
    groups.into_iter().any(|g| group_has(g, cap)) || record.is_some_and(|r| r.grants(cap))
}

/// In the game: `name`'s place in the `active` record of arenas with base
/// name `base`, so numbered copies share their base name's owner and
/// co-mods.
fn record_by_name(zone: &Zone, name: &str, base: &str) -> Option<RecordRole> {
    if super::arenaown::owns_active(zone, name, base) {
        Some(RecordRole::Owner)
    } else if super::arenaown::helps_active(zone, name, base) {
        Some(RecordRole::Comod)
    } else {
        None
    }
}

/// In the game: `player`'s place in the `active` record covering `arena`
/// (by its base name), or the arena they are in when `arena` is `None`.
/// A player who has not logged in with a known password has none.
pub fn record_of(zone: &Zone, player: PlayerId, arena: Option<ArenaId>) -> Option<RecordRole> {
    let p = zone.players.get(player)?;
    if !p.authenticated {
        return None;
    }
    let base = zone.arenas.get(arena.or(p.arena)?)?.basename.clone();
    record_by_name(zone, &p.name, &base)
}

/// In the game: `player`'s staff level in the arena they are in, the
/// highest of their groups' that count and their record's
/// ([`RecordRole::level`]).
pub fn level_now(zone: &mut Zone, player: PlayerId) -> Level {
    let record = record_of(zone, player, None);
    let groups = current(zone, player).counted;
    groups
        .iter()
        .map(|(g, _)| level_of(zone, g))
        .chain(record.map(RecordRole::level))
        .max()
        .unwrap_or(Level::Default)
}

fn group_has(zone: &mut Zone, group: &str, cap: &str) -> bool {
    files(zone).0.is_some_and(|g| g.get(group, cap).is_some())
}

/// Over the zone link (zone-link 0.28.0): whether any of `name`'s groups
/// that count in arena `arena` (lower case) has `cap`: their zone-wide
/// group, the staff list's group for arenas of base name `base`, and the
/// group the record of exactly `arena` gives them. Unlike in the game, the
/// owner of `duel` has no owner's group in `duel2` over the link.
pub fn has_link_capability(
    zone: &mut Zone,
    name: &str,
    base: &str,
    arena: &str,
    cap: &str,
) -> bool {
    let counted = counted_groups(zone, name, Some(base), Some(arena));
    counted.iter().any(|(g, _)| group_has(zone, g, cap))
}

/// Whether `group`'s definition has `cap`.
pub fn group_has_cap(zone: &mut Zone, group: &str, cap: &str) -> bool {
    group_has(zone, group, cap)
}

/// The zone-wide group the staff list gives `name`, or `default`.
pub fn zone_group_of(zone: &mut Zone, name: &str) -> String {
    files(zone)
        .1
        .and_then(|s| s.get(GLOBAL_SECTION, name).map(str::to_owned))
        .unwrap_or_else(|| DEFAULT_GROUP.to_owned())
}

/// The group the staff list gives `name` in arenas with base name `base`.
pub fn staff_group_of(zone: &mut Zone, name: &str, base: &str) -> Option<String> {
    files(zone)
        .1
        .and_then(|s| s.get(base, name).map(str::to_owned))
}

/// The base names of the arenas where the staff list gives `name` a
/// group, lower case.
pub fn staff_arenas_of(zone: &mut Zone, name: &str) -> Vec<String> {
    let Some(staff) = files(zone).1 else {
        return Vec::new();
    };
    let mut out: Vec<String> = staff
        .iter()
        .filter_map(|(k, _)| {
            let (section, who) = k.split_once(':')?;
            let section = section.to_ascii_lowercase();
            // [GroupPasswords] holds group names, not players; an entry
            // under a name that is not its own base name (`duel2`, `0`)
            // never counts (zone-link 0.28.1), so it is not listed
            (who.eq_ignore_ascii_case(name)
                && section != GLOBAL_SECTION.to_ascii_lowercase()
                && section != PASSWORDS_SECTION.to_ascii_lowercase()
                && crate::arena::basename(&section) == section)
                .then_some(section)
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// A group's staff level (zone-link 0.28.0): the built-in groups as named
/// (`god` and any other group above `sysop` rank as `sysop`), `arenaowner`
/// as `smod` and `arenacomod` as `mod` whatever their definitions say; a
/// group of the zone's own ranks one level above the highest built-in
/// group it has `higher_than_<group>` for, and `default` with none.
pub fn level_of(zone: &mut Zone, group: &str) -> Level {
    let groupdef = files(zone).0;
    level_by(group, &|cap| {
        groupdef
            .as_ref()
            .is_some_and(|g| g.get(group, cap).is_some())
    })
}

/// [`level_of`], with `has(cap)` saying whether `group`'s definition has
/// `cap` (for a caller holding the group definitions, such as the Lua
/// host's snapshot of them).
pub fn level_by(group: &str, has: &dyn Fn(&str) -> bool) -> Level {
    let g = group.to_ascii_lowercase();
    match g.as_str() {
        DEFAULT_GROUP => return Level::Default,
        "mod" => return Level::Mod,
        "smod" => return Level::Smod,
        "sysop" => return Level::Sysop,
        super::zonelink::arenas::OWNER_GROUP => return Level::Smod,
        super::zonelink::arenas::COMOD_GROUP => return Level::Mod,
        _ => {}
    }
    let above = |b: &str| has(&format!("higher_than_{b}"));
    if above("sysop") || above("smod") {
        Level::Sysop
    } else if above("mod") {
        Level::Smod
    } else if above(DEFAULT_GROUP) {
        Level::Mod
    } else {
        Level::Default
    }
}

/// Where a group that counts for a player comes from ([`counted_groups_of`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Counted {
    /// Their zone-wide group (`default` without a staff line).
    ZoneWide,
    /// The staff list's entry for the arena's base name.
    Arena,
    /// A group for this session alone (`?grplogin`, `?setgroup -t`), which
    /// replaces every other.
    Session,
    /// The arena's `active` record (by base name, so numbered copies too):
    /// its owner's group.
    Owner,
    /// The same, a co-moderator's group.
    Comod,
}

/// The groups that count for `player`'s capabilities in the arena they are
/// in, as capman holds them: zone-wide, the staff list's base-name entry and
/// the active record's group, or a session group alone. A player who has
/// not logged in with a known password has `default` alone.
pub fn counted_groups_of(zone: &Zone, player: PlayerId) -> Vec<(String, Counted)> {
    current(zone, player)
        .counted
        .into_iter()
        .map(|(g, s)| {
            let from = match s {
                Source::Default | Source::Global => Counted::ZoneWide,
                Source::Arena => Counted::Arena,
                Source::Temp => Counted::Session,
                Source::Owner if g == super::zonelink::arenas::OWNER_GROUP => Counted::Owner,
                Source::Owner => Counted::Comod,
            };
            (g, from)
        })
        .collect()
}

/// Whether a group that counts for `player` zone-wide, or for the session,
/// has `cap`. A group from one arena's section of the staff list, or from an
/// owned arena's record, covers that arena only, so the forms of a staff
/// command that reach past the arena (a group written to the zone-wide
/// section or set for the session, `?setgroup -a` and `-t`) ask this rather
/// than [`Capabilities::has_capability`].
pub fn zone_wide_has_cap(zone: &mut Zone, player: PlayerId, cap: &str) -> bool {
    counted_groups_of(zone, player)
        .into_iter()
        .filter(|(_, c)| matches!(c, Counted::ZoneWide | Counted::Session))
        .any(|(g, _)| group_has(zone, &g, cap))
}

/// Whether the group `player` is reported in counts zone-wide: it is their
/// staff list group for the whole zone, or a group for the session alone.
/// `default` without a staff line is not: taking it away writes nothing.
pub fn reported_group_is_zone_wide(zone: &Zone, player: PlayerId) -> bool {
    matches!(current(zone, player).source, Source::Global | Source::Temp)
}

fn current(zone: &Zone, player: PlayerId) -> GroupData {
    zone.players
        .get(player)
        .and_then(|p| p.ext.get::<GroupData>().cloned())
        .unwrap_or_default()
}

fn store(zone: &mut Zone, player: PlayerId, g: GroupData) {
    if let Some(p) = zone.players.get_mut(player) {
        p.ext.insert(g);
    }
}

/// A player's group changed while they were on: `?setgroup`, `?rmgroup`,
/// `?grplogin`, or entering an arena whose staff list puts them in another
/// group. Not raised at login or logout. Modules that give staff something
/// (ship skins, for one) check again here.
#[derive(Debug, Clone, Copy)]
pub struct GroupChanged {
    /// The player.
    pub player: PlayerId,
}

impl Event for GroupChanged {}

/// Works `player`'s group out again in the arena they are in, as entering
/// it would, unless it was set for this session (`?setgroup`). For a change
/// that alters the answer without the player moving: an owned arena
/// transferred, suspended or revived.
pub fn regroup(zone: &mut Zone, player: PlayerId) {
    if current(zone, player).source == Source::Temp {
        return;
    }
    let arena = zone.players.get(player).and_then(|p| p.arena);
    let g = compute_group(zone, player, arena);
    change(zone, player, g);
}

/// [`store`], raising [`GroupChanged`] if the groups are not the ones they
/// were.
fn change(zone: &mut Zone, player: PlayerId, g: GroupData) {
    let changed = current(zone, player) != g;
    store(zone, player, g);
    if changed {
        zone.fire(&GroupChanged { player });
    }
}

/// Where a source's group goes in [`GroupData::counted`].
fn order(s: Source) -> u8 {
    match s {
        Source::Temp | Source::Default | Source::Global => 0,
        Source::Arena => 1,
        Source::Owner => 2,
    }
}

/// The capman implementation.
pub struct CapMan;

impl Capabilities for CapMan {
    fn has_capability(&self, zone: &mut Zone, player: PlayerId, cap: &str) -> bool {
        let g = current(zone, player);
        let record = record_of(zone, player, None);
        player_has(zone, &g, record, cap)
    }

    fn has_capability_in_arena(
        &self,
        zone: &mut Zone,
        player: PlayerId,
        arena: ArenaId,
        cap: &str,
    ) -> bool {
        let g = compute_group(zone, player, Some(arena));
        let record = record_of(zone, player, Some(arena));
        player_has(zone, &g, record, cap)
    }

    fn has_capability_by_name(&self, zone: &mut Zone, name: &str, cap: &str) -> bool {
        let group = files(zone)
            .1
            .and_then(|s| s.get(GLOBAL_SECTION, name).map(str::to_owned))
            .unwrap_or_else(|| DEFAULT_GROUP.to_owned());
        group_has(zone, &group, cap)
    }

    fn has_capability_by_name_in_arena(
        &self,
        zone: &mut Zone,
        name: &str,
        arena_base: &str,
        cap: &str,
    ) -> bool {
        let counted = counted_groups(zone, name, Some(arena_base), Some(arena_base));
        let g = from_counted(zone, counted);
        let record = record_by_name(zone, name, arena_base);
        player_has(zone, &g, record, cap)
    }

    fn has_link_capability(
        &self,
        zone: &mut Zone,
        name: &str,
        arena_base: &str,
        arena: &str,
        cap: &str,
    ) -> bool {
        has_link_capability(zone, name, arena_base, arena, cap)
    }

    fn higher_than(&self, zone: &mut Zone, a: PlayerId, b: PlayerId) -> bool {
        // every group of b's, so a group of b's that the reported one
        // doesn't outrank still guards them
        let theirs = current(zone, b).counted;
        theirs
            .iter()
            .all(|(g, _)| self.has_capability(zone, a, &format!("higher_than_{g}")))
    }
}

impl Groups for CapMan {
    fn group(&self, zone: &Zone, player: PlayerId) -> String {
        current(zone, player).group
    }

    fn group_from_record(&self, zone: &Zone, player: PlayerId) -> bool {
        current(zone, player).source == Source::Owner
    }

    fn groups(&self, zone: &Zone, player: PlayerId) -> Vec<String> {
        current(zone, player)
            .counted
            .into_iter()
            .map(|(g, _)| g)
            .collect()
    }

    fn set_temp_group(&self, zone: &mut Zone, player: PlayerId, group: &str) {
        change(zone, player, GroupData::only(group, Source::Temp));
    }

    fn set_perm_group(
        &self,
        zone: &mut Zone,
        player: PlayerId,
        group: &str,
        global: bool,
        info: &str,
    ) {
        let Some(p) = zone.players.get(player) else {
            return;
        };
        let name = p.name.clone();
        let base = p
            .arena
            .and_then(|a| zone.arenas.get(a))
            .map(|a| a.basename.clone());
        let (source, section) = if global {
            (Source::Global, Some(GLOBAL_SECTION.to_owned()))
        } else if let Some(b) = base {
            (Source::Arena, Some(b))
        } else {
            (Source::Temp, None)
        };
        // the new group takes the place of the one from the same source
        let old = current(zone, player);
        let mut counted: Vec<(String, Source)> = if old.source == Source::Temp {
            Vec::new()
        } else {
            old.counted
                .into_iter()
                .filter(|(_, s)| *s != source)
                .collect()
        };
        let at = counted
            .iter()
            .position(|(_, s)| order(*s) > order(source))
            .unwrap_or(counted.len());
        counted.insert(at, (group.to_owned(), source));
        // the staff list first, so GroupChanged's listeners read the new line
        if let (Some(sec), Some(staff)) = (section, files(zone).1) {
            zone.cfg.set(&staff, &sec, &name, group, Some(info), true);
        }
        let g = from_counted(zone, counted);
        change(zone, player, g);
    }

    fn remove_group(&self, zone: &mut Zone, player: PlayerId, info: &str) {
        let Some(p) = zone.players.get(player) else {
            return;
        };
        let Some(arena) = p.arena else { return };
        let name = p.name.clone();
        let base = zone
            .arenas
            .get(arena)
            .map(|a| a.basename.clone())
            .unwrap_or_default();
        // the reported group goes; any other that counts stays
        let old = current(zone, player);
        let counted = old
            .counted
            .iter()
            .filter(|(_, s)| *s != old.source)
            .cloned()
            .collect();
        let section = match old.source {
            Source::Global => Some(GLOBAL_SECTION.to_owned()),
            Source::Arena => Some(base),
            Source::Default | Source::Temp | Source::Owner => None,
        };
        // the staff list first, so GroupChanged's listeners read the new line
        if let (Some(sec), Some(staff)) = (section, files(zone).1) {
            zone.cfg
                .set(&staff, &sec, &name, DEFAULT_GROUP, Some(info), true);
        }
        let g = from_counted(zone, counted);
        change(zone, player, g);
    }

    fn check_group_password(&self, zone: &mut Zone, group: &str, password: &str) -> bool {
        files(zone)
            .1
            .and_then(|s| s.get(PASSWORDS_SECTION, group).map(|pw| pw == password))
            .unwrap_or(false)
    }
}

/// The `capman` module.
pub struct CapManModule;

impl Module for CapManModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        let cm = std::sync::Arc::new(CapMan);
        zone.reg
            .provide::<dyn Capabilities>(me, Scope::Global, cm.clone());
        zone.reg.provide::<dyn Groups>(me, Scope::Global, cm);
        zone.on::<NewPlayer>(me, Scope::Global, |z, ev| {
            if ev.created {
                store(z, ev.player, GroupData::default());
            }
        });
        zone.on::<PlayerAction>(me, Scope::Global, |z, ev| match ev.action {
            Action::PreEnterArena => {
                let g = compute_group(z, ev.player, ev.arena);
                tracing::debug!(target: "capman", pid = ev.player.0, group = %g.group, "assigned group (arena)");
                change(z, ev.player, g);
            }
            Action::Connect => {
                let g = compute_group(z, ev.player, None);
                store(z, ev.player, g);
            }
            Action::Disconnect | Action::LeaveArena => {
                store(z, ev.player, GroupData::default());
            }
            Action::EnterArena => {}
        });
        Ok(())
    }
}
