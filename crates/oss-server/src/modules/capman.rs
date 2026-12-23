//! `capman`: groups and capabilities (ASSS `capman.c`).
//!
//! A player's group comes from `conf/staff.conf`, but only for authenticated
//! players; everyone else is in `default`. In an arena there are two
//! candidates: the arena's group (the staff list's section for the arena's
//! base name, else `arenaowner` or `arenacomod` from an owned arena's record)
//! and the zone-wide group (`(global)`). The higher one wins: the zone-wide
//! group when it has `higher_than_<arena group>`, else the arena's, so a zone
//! sysop who owns an arena stays sysop there. A group has a capability if
//! `conf/groupdef.conf` lists it in the group's section.

use crate::arena::ArenaId;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Event, Owner, Scope};
use crate::zone::Zone;

use super::core::{Action, NewPlayer, PlayerAction};

/// The default group.
pub const DEFAULT_GROUP: &str = "default";
/// `staff.conf` section for zone-wide groups (ASSS `AG_GLOBAL`).
pub const GLOBAL_SECTION: &str = "(global)";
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
    /// Does the player's current group have `cap`?
    fn has_capability(&self, zone: &mut Zone, player: PlayerId, cap: &str) -> bool;
    /// Would the player have `cap` in `arena`?
    fn has_capability_in_arena(
        &self,
        zone: &mut Zone,
        player: PlayerId,
        arena: ArenaId,
        cap: &str,
    ) -> bool;
    /// Does the global group of `name` have `cap`?
    fn has_capability_by_name(&self, zone: &mut Zone, name: &str, cap: &str) -> bool;
    /// Would `name` have `cap` in arenas with base name `arena_base` (the
    /// higher of their group there and their zone-wide group)? Needs no player to be connected. The default ignores the arena.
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
    /// Is `a` in a group higher than `b`'s (`higher_than_<group>`)?
    fn higher_than(&self, zone: &mut Zone, a: PlayerId, b: PlayerId) -> bool;
}

/// Group management (ASSS `Igroupman`).
pub trait Groups: Send + Sync {
    /// The player's current group.
    fn group(&self, zone: &Zone, player: PlayerId) -> String;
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
    /// Moves the player back to `default`, permanently.
    fn remove_group(&self, zone: &mut Zone, player: PlayerId, info: &str);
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

#[derive(Debug, Clone)]
struct GroupData {
    group: String,
    source: Source,
}

impl Default for GroupData {
    fn default() -> Self {
        Self {
            group: "none".to_owned(),
            source: Source::Default,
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

/// ASSS `update_group`.
fn compute_group(zone: &mut Zone, player: PlayerId, arena: Option<ArenaId>) -> GroupData {
    let Some(p) = zone.players.get(player) else {
        return GroupData::default();
    };
    if !p.authenticated {
        return GroupData {
            group: DEFAULT_GROUP.to_owned(),
            source: Source::Default,
        };
    }
    let name = p.name.clone();
    let base = arena
        .and_then(|a| zone.arenas.get(a))
        .map(|a| a.basename.clone());
    let in_arena = base
        .as_deref()
        .and_then(|b| arena_group(zone, &name, b))
        .map(|(group, source)| GroupData { group, source });
    let global = global_group(zone, &name).map(|group| GroupData {
        group,
        source: Source::Global,
    });
    higher_of(zone, global, in_arena).unwrap_or_else(|| GroupData {
        group: DEFAULT_GROUP.to_owned(),
        source: Source::Default,
    })
}

/// `name`'s group in arenas with base name `base`: the staff list's section
/// for them, else the owner group of an owned arena's active record, else its
/// co-moderator group (zone-link 0.10.0).
fn arena_group(zone: &mut Zone, name: &str, base: &str) -> Option<(String, Source)> {
    let staff = files(zone).1;
    if let Some(g) = staff.as_ref().and_then(|s| s.get(base, name)) {
        return Some((g.to_owned(), Source::Arena));
    }
    if super::arenaown::owns_active(zone, name, base) {
        return Some((
            super::zonelink::arenas::OWNER_GROUP.to_owned(),
            Source::Owner,
        ));
    }
    if super::arenaown::helps_active(zone, name, base) {
        return Some((
            super::zonelink::arenas::COMOD_GROUP.to_owned(),
            Source::Owner,
        ));
    }
    None
}

/// `name`'s zone-wide group from the staff list's `(global)` section.
fn global_group(zone: &mut Zone, name: &str) -> Option<String> {
    files(zone)
        .1
        .and_then(|s| s.get(GLOBAL_SECTION, name).map(str::to_owned))
}

/// The higher of a zone-wide group and an arena group: the zone-wide one
/// when its group has `higher_than_<arena group>`, else the arena's.
fn higher_of(
    zone: &mut Zone,
    global: Option<GroupData>,
    in_arena: Option<GroupData>,
) -> Option<GroupData> {
    match (global, in_arena) {
        (Some(g), Some(a)) => {
            if group_has(zone, &g.group, &format!("higher_than_{}", a.group)) {
                Some(g)
            } else {
                Some(a)
            }
        }
        (g, a) => g.or(a),
    }
}

fn group_has(zone: &mut Zone, group: &str, cap: &str) -> bool {
    files(zone).0.is_some_and(|g| g.get(group, cap).is_some())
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

/// [`store`], raising [`GroupChanged`] if the group is not the one it was.
fn change(zone: &mut Zone, player: PlayerId, g: GroupData) {
    let changed = current(zone, player).group != g.group;
    store(zone, player, g);
    if changed {
        zone.fire(&GroupChanged { player });
    }
}

/// The capman implementation.
pub struct CapMan;

impl Capabilities for CapMan {
    fn has_capability(&self, zone: &mut Zone, player: PlayerId, cap: &str) -> bool {
        let g = current(zone, player).group;
        group_has(zone, &g, cap)
    }

    fn has_capability_in_arena(
        &self,
        zone: &mut Zone,
        player: PlayerId,
        arena: ArenaId,
        cap: &str,
    ) -> bool {
        let g = compute_group(zone, player, Some(arena)).group;
        group_has(zone, &g, cap)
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
        let in_arena =
            arena_group(zone, name, arena_base).map(|(group, source)| GroupData { group, source });
        let global = global_group(zone, name).map(|group| GroupData {
            group,
            source: Source::Global,
        });
        let group =
            higher_of(zone, global, in_arena).map_or_else(|| DEFAULT_GROUP.to_owned(), |g| g.group);
        group_has(zone, &group, cap)
    }

    fn higher_than(&self, zone: &mut Zone, a: PlayerId, b: PlayerId) -> bool {
        let bg = current(zone, b).group;
        self.has_capability(zone, a, &format!("higher_than_{bg}"))
    }
}

impl Groups for CapMan {
    fn group(&self, zone: &Zone, player: PlayerId) -> String {
        current(zone, player).group
    }

    fn set_temp_group(&self, zone: &mut Zone, player: PlayerId, group: &str) {
        change(
            zone,
            player,
            GroupData {
                group: group.to_owned(),
                source: Source::Temp,
            },
        );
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
        let mut g = current(zone, player);
        g.group = group.to_owned();
        let section = if global {
            g.source = Source::Global;
            Some(GLOBAL_SECTION.to_owned())
        } else if let Some(b) = base {
            g.source = Source::Arena;
            Some(b)
        } else {
            None
        };
        change(zone, player, g);
        if let (Some(sec), Some(staff)) = (section, files(zone).1) {
            zone.cfg.set(&staff, &sec, &name, group, Some(info), true);
        }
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
        let old = current(zone, player);
        change(
            zone,
            player,
            GroupData {
                group: DEFAULT_GROUP.to_owned(),
                source: old.source,
            },
        );
        let section = match old.source {
            Source::Global => Some(GLOBAL_SECTION.to_owned()),
            Source::Arena => Some(base),
            Source::Default | Source::Temp | Source::Owner => None,
        };
        if let (Some(sec), Some(staff)) = (section, files(zone).1) {
            zone.cfg
                .set(&staff, &sec, &name, DEFAULT_GROUP, Some(info), true);
        }
    }

    fn check_group_password(&self, zone: &mut Zone, group: &str, password: &str) -> bool {
        files(zone)
            .1
            .and_then(|s| s.get("GroupPasswords", group).map(|pw| pw == password))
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
