//! Showing staff levels (zone-link 0.37.0, "Showing staff levels") to
//! extension clients in `STAFF_LEVELS` (extension-packet 0.18.0), which tag
//! the zone's staff `M`, `S` or `Z` in their player lists.
//!
//! The operator turns it on in `global.conf`:
//!
//! ```ini
//! [Staff]
//! ShowLevels = smod
//! ```
//!
//! `ShowLevels` is the lowest level shown: `none` (the default), `mod`,
//! `smod` or `sysop`, compared without regard to case. Any other value is
//! `none`, and a warning says so.
//!
//! The level shown is the player's **zone-wide** level: the level of the
//! group the staff list gives them for every arena (`[(global)]` in
//! `staff.conf`), `default` without one or before they log in with a known
//! password. A group that counts in one arena only never shows, not even
//! there: the staff list's entry for an arena, and an arena's owner and
//! co-mods (`arenaowner`, `arenacomod`). A level below `ShowLevels` is sent
//! as none (0).
//!
//! The `extension` module grants `staff_levels` to every client that offers
//! it and loads this part with it. While `ShowLevels` is not `none`, a
//! granted player gets a full list on each arena entry (every player in the
//! arena with a level above 0), then an update when a player with a level
//! above 0 enters, and when a player's level changes: through the staff list
//! (`?setgroup`, `?rmgroup`, the group capman works out on arena entry), or
//! through `global.conf` (`ShowLevels`, or a group's definition). Every
//! frame is a reliable datagram within the session's frame limit, never a
//! sized transfer, so an update never overtakes the full list before it; a
//! list too long for one frame goes as a full first part and updates for
//! the rest. When `ShowLevels` becomes `none`, each granted player in an
//! arena gets one last empty full list, and then nothing until it is turned
//! on again. Nothing is ever sent to a player without the grant.

use oss_proto::ext::{StaffEntry, split_staff_levels, staff_level};

use crate::arena::ArenaId;
use crate::config::ConfigFile;
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

use super::arenaman::GlobalConfChanged;
use super::capman::{self, Counted, GroupChanged};
use super::core::{Action, PlayerAction};
use super::extension::{self, StaffLevelsGranted};
use super::zonelink::rights::{COMOD_GROUP, Level, OWNER_GROUP};

/// The `[Staff]` key.
pub const SECTION: &str = "Staff";
/// The `ShowLevels` key.
pub const KEY: &str = "ShowLevels";

/// `ShowLevels` as configured: the lowest level shown, `None` for `none`,
/// and whether the text was one of the four values (absent counts as
/// `none`, which is one).
pub fn parse_show_levels(text: Option<&str>) -> (Option<Level>, bool) {
    let Some(text) = text else {
        return (None, true);
    };
    match text.trim().to_ascii_lowercase().as_str() {
        "none" => (None, true),
        "mod" => (Some(Level::Mod), true),
        "smod" => (Some(Level::Smod), true),
        "sysop" => (Some(Level::Sysop), true),
        _ => (None, false),
    }
}

/// The level a zone sends for a player whose zone-wide level is
/// `zone_level`, with `ShowLevels` at `show` (`None` for `none`): 0 none,
/// 1 mod, 2 smod, 3 sysop.
pub fn shown_level(zone_level: Level, show: Option<Level>) -> u8 {
    match show {
        Some(min) if zone_level >= min => wire(zone_level),
        _ => staff_level::NONE,
    }
}

fn wire(level: Level) -> u8 {
    match level {
        Level::Default => staff_level::NONE,
        Level::Mod => staff_level::MOD,
        Level::Smod => staff_level::SMOD,
        Level::Sysop => staff_level::SYSOP,
    }
}

/// The zone-wide level of zone-wide group `group`, with `level(group)` its
/// staff level as capman ranks groups. `arenaowner` and `arenacomod` are
/// arena groups and rank as `default` here, whatever names them.
pub fn zone_wide_level(group: &str, level: impl FnOnce(&str) -> Level) -> Level {
    if group.eq_ignore_ascii_case(OWNER_GROUP) || group.eq_ignore_ascii_case(COMOD_GROUP) {
        Level::Default
    } else {
        level(group)
    }
}

/// A zone resource: `ShowLevels` as last read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shown(Option<Level>);

/// On a player who has entered their arena: the level the zone shows for
/// them now (0 when `ShowLevels` is `none`). Inserted on arena entry,
/// removed when they leave it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entered(u8);

fn read_show(cfg: &ConfigFile) -> Option<Level> {
    let text = cfg.get(SECTION, KEY);
    let (show, known) = parse_show_levels(text);
    if !known {
        tracing::warn!(
            target: "stafflevels",
            value = text.unwrap_or_default(),
            "[Staff] ShowLevels is not none, mod, smod or sysop: showing no staff levels"
        );
    }
    show
}

fn show(zone: &Zone) -> Option<Level> {
    zone.res.get::<Shown>().and_then(|s| s.0)
}

/// `player`'s level as the zone shows it now.
fn level_now(zone: &mut Zone, player: PlayerId) -> u8 {
    let Some(show) = show(zone) else {
        return staff_level::NONE;
    };
    let Some(name) = zone
        .players
        .get(player)
        .filter(|p| p.authenticated)
        .map(|p| p.name.clone())
    else {
        return staff_level::NONE;
    };
    // capman's zone-wide group: it is up to date when GroupChanged fires,
    // before `?setgroup` has written the staff list. A session group
    // (`?grplogin`, `?setgroup -t`) stands in for every other there, and
    // counts for nothing here: the staff list's zone-wide group is shown.
    // (`default` may stand beside the staff list's group: the higher counts.)
    let mut groups: Vec<String> = capman::counted_groups_of(zone, player)
        .into_iter()
        .filter(|(_, from)| *from == Counted::ZoneWide)
        .map(|(g, _)| g)
        .collect();
    if groups.is_empty() {
        groups.push(capman::zone_group_of(zone, &name));
    }
    let level = groups
        .iter()
        .map(|g| zone_wide_level(g, |g| capman::level_of(zone, g)))
        .max()
        .unwrap_or(Level::Default);
    shown_level(level, Some(show))
}

/// The players who have entered `arena`, with the level shown for each.
fn entered(zone: &Zone, arena: ArenaId) -> Vec<(PlayerId, u8)> {
    zone.players
        .iter()
        .filter(|p| p.arena == Some(arena))
        .filter_map(|p| p.ext.get::<Entered>().map(|e| (p.id, e.0)))
        .collect()
}

fn granted(zone: &Zone, player: PlayerId) -> bool {
    zone.players
        .get(player)
        .is_some_and(|p| p.ext.get::<StaffLevelsGranted>().is_some())
}

/// Sends `entries` to `player` in `STAFF_LEVELS` frames within its frame
/// limit, if it holds the grant: a full list when `full`, else updates.
fn send(zone: &mut Zone, player: PlayerId, entries: &[StaffEntry], full: bool) {
    if !granted(zone, player) {
        return;
    }
    let limit = extension::frame_limit(zone, player);
    match split_staff_levels(entries, full, limit) {
        Ok(frames) => {
            for f in frames {
                extension::send_control_datagram(zone, player, f.message);
            }
        }
        Err(e) => {
            tracing::warn!(target: "stafflevels", pid = player.0, "STAFF_LEVELS not sent: {e}");
        }
    }
}

fn entry(player: PlayerId, level: u8) -> StaffEntry {
    StaffEntry {
        pid: player.0,
        level,
    }
}

/// A full list of `arena`'s shown staff to `player`.
fn send_full(zone: &mut Zone, player: PlayerId, arena: ArenaId) {
    let list: Vec<StaffEntry> = entered(zone, arena)
        .into_iter()
        .filter(|&(_, level)| level != staff_level::NONE)
        .map(|(p, level)| entry(p, level))
        .collect();
    send(zone, player, &list, true);
}

/// `player`'s level, as one update, to everyone who has entered `arena`.
fn tell_arena(zone: &mut Zone, arena: ArenaId, player: PlayerId, level: u8) {
    for (to, _) in entered(zone, arena) {
        send(zone, to, &[entry(player, level)], false);
    }
}

fn set_entered(zone: &mut Zone, player: PlayerId, level: u8) {
    if let Some(p) = zone.players.get_mut(player) {
        p.ext.insert(Entered(level));
    }
}

fn on_enter(zone: &mut Zone, player: PlayerId, arena: ArenaId) {
    let level = level_now(zone, player);
    set_entered(zone, player, level);
    if show(zone).is_none() {
        return;
    }
    send_full(zone, player, arena);
    if level != staff_level::NONE {
        for (to, _) in entered(zone, arena) {
            if to != player {
                send(zone, to, &[entry(player, level)], false);
            }
        }
    }
}

/// Works `player`'s level out again and tells their arena if it changed.
fn recheck(zone: &mut Zone, player: PlayerId) {
    let Some((arena, before)) = zone
        .players
        .get(player)
        .and_then(|p| Some((p.arena?, p.ext.get::<Entered>()?.0)))
    else {
        return; // not in an arena yet: entry sends the list
    };
    let level = level_now(zone, player);
    if level != before {
        set_entered(zone, player, level);
        if show(zone).is_some() {
            tell_arena(zone, arena, player, level);
        }
    }
}

/// `global.conf` changed: `ShowLevels` or a group's rank may have.
fn on_global(zone: &mut Zone) {
    let before = show(zone);
    let now = read_show(zone.cfg.global());
    zone.res.insert(Shown(now));
    let players: Vec<PlayerId> = zone
        .players
        .iter()
        .filter(|p| p.ext.get::<Entered>().is_some())
        .map(|p| p.id)
        .collect();
    if before == now {
        for p in players {
            recheck(zone, p);
        }
        return;
    }
    for &p in &players {
        let level = level_now(zone, p);
        set_entered(zone, p, level);
    }
    for p in players {
        let Some(arena) = zone.players.get(p).and_then(|x| x.arena) else {
            continue;
        };
        if now.is_some() {
            send_full(zone, p, arena);
        } else if before.is_some() {
            // the last list: empty, so no tag stays
            send(zone, p, &[], true);
        }
    }
}

/// Starts showing staff levels: called by the `extension` module's load.
pub fn load(zone: &mut Zone, me: Owner) {
    let show = read_show(zone.cfg.global());
    zone.res.insert(Shown(show));
    zone.on::<PlayerAction>(me, Scope::Global, |z, ev| match (ev.action, ev.arena) {
        (Action::EnterArena, Some(arena)) => on_enter(z, ev.player, arena),
        (Action::LeaveArena | Action::Disconnect, _) => {
            if let Some(p) = z.players.get_mut(ev.player) {
                p.ext.remove::<Entered>();
            }
        }
        _ => {}
    });
    zone.on::<GroupChanged>(me, Scope::Global, |z, ev| recheck(z, ev.player));
    zone.on::<GlobalConfChanged>(me, Scope::Global, |z, _| on_global(z));
}

/// Stops: called by the `extension` module's unload.
pub fn unload(zone: &mut Zone) {
    zone.res.remove::<Shown>();
    for id in zone.players.ids() {
        if let Some(p) = zone.players.get_mut(id) {
            p.ext.remove::<Entered>();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_levels_values() {
        assert_eq!(parse_show_levels(None), (None, true));
        assert_eq!(parse_show_levels(Some("none")), (None, true));
        assert_eq!(parse_show_levels(Some("MOD")), (Some(Level::Mod), true));
        assert_eq!(parse_show_levels(Some(" Smod ")), (Some(Level::Smod), true));
        assert_eq!(parse_show_levels(Some("sysop")), (Some(Level::Sysop), true));
        assert_eq!(parse_show_levels(Some("default")), (None, false));
        assert_eq!(parse_show_levels(Some("all")), (None, false));
    }

    #[test]
    fn levels_below_show_levels_are_none() {
        assert_eq!(shown_level(Level::Sysop, None), 0);
        assert_eq!(shown_level(Level::Mod, Some(Level::Mod)), 1);
        assert_eq!(shown_level(Level::Mod, Some(Level::Smod)), 0);
        assert_eq!(shown_level(Level::Smod, Some(Level::Smod)), 2);
        assert_eq!(shown_level(Level::Sysop, Some(Level::Mod)), 3);
        assert_eq!(shown_level(Level::Default, Some(Level::Mod)), 0);
    }

    #[test]
    fn record_groups_never_show() {
        assert_eq!(
            zone_wide_level("arenaowner", |_| Level::Smod),
            Level::Default
        );
        assert_eq!(
            zone_wide_level("ArenaComod", |_| Level::Mod),
            Level::Default
        );
        assert_eq!(zone_wide_level("sysop", |_| Level::Sysop), Level::Sysop);
    }
}
