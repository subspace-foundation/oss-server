//! `grants`: things a zone gives players to keep, by name (ship skins, name
//! effects, titles...), stored for every module that needs them.
//!
//! A grant is a **kind** (a short lower-case word such as `skin`) and an
//! **id** (1 to 2^32 − 1) given to a player name, with who gave it, why and
//! when. Grants live in the `persist` module's database (table `grants`), so
//! they last across restarts, arenas and logins. This module only stores
//! them; what a grant does is up to the module that registered its kind:
//!
//! - a module calls [`register_kind`] when it loads, with functions that turn
//!   what staff type into an id, name an id, and hear when an online
//!   player's grants of that kind change;
//! - it reads a player's grants with [`held`] (online, cached at login) or
//!   [`held_by_name`] (anyone, from the database);
//! - anything, staff or another module (an event, a score reward, later a
//!   site account), gives and takes them with [`grant`] and [`revoke`];
//! - a Lua module does with `grants.give`, `grants.take` and `grants.has`
//!   ([`crate::lua::grants`]), for the kinds global.conf's `[Grants]
//!   ScriptKinds` lists, naming items as the kind's [`Kind::list`] does;
//!   it writes with [`store`] and [`unstore`], then [`stored`] tells the
//!   rest.
//!
//! Staff commands, for any registered kind:
//!
//! - `?grant <kind> <name>:<item> [reason]` gives one (`cmd_grant`);
//! - `?revoke <kind> <name>:<item>` takes it back (`cmd_revoke`);
//! - `?grants <name> [kind]` lists a name's grants (`cmd_grants`).
//!
//! `<item>` is whatever the kind accepts: an id, or a name it knows. To
//! revoke, an id the name holds in the table is enough, even one the kind no
//! longer knows (a skin taken out of the settings, say). Load this module
//! after `persist`, and before the modules that register kinds.
//!
//! **Grants are kept by player name**, the same way scores and staff groups
//! are. Whoever logs in under a name has its grants, so they are only as safe
//! as the zone's logins: a zone that lets anyone log in under any name (a
//! shared zone password, or `AllowUnknown` with no `[Users]` list) cannot keep
//! an earned grant for the player who earned it. Zones that give grants worth
//! keeping should authenticate names, with `[Users]` or a user database server
//! (`[Billing]`, such as `oss-biller`), so that a name belongs to one player.

use std::collections::BTreeMap;

use rusqlite::{Connection, params};

use crate::commands::Invocation;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

use super::chat::message;
use super::core::{Action, PlayerAction};
use super::persist;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS grants (
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    id INTEGER NOT NULL,
    granted_by TEXT NOT NULL,
    reason TEXT NOT NULL,
    granted_at INTEGER NOT NULL,
    PRIMARY KEY (name, kind, id)
);
";

/// Longest kind, in bytes.
pub const KIND_MAX: usize = 16;

/// Longest reason kept, in characters.
pub const REASON_MAX: usize = 120;

/// Longest player name, in characters.
const NAME_MAX: usize = 23;

/// What a module that owns a kind of grant tells this one.
#[derive(Clone, Copy)]
pub struct Kind {
    /// The module that registered it; its registration goes when it unloads.
    pub owner: Owner,
    /// The id staff mean by `text` (an id, or a name the kind knows), if any.
    pub find: fn(&Zone, &str) -> Option<u32>,
    /// A name for id `id` in lists, if it is one the kind knows.
    pub describe: fn(&Zone, u32) -> Option<String>,
    /// Every item the kind knows now (each id `describe` names), with the
    /// name a Lua module gives it in `grants` calls (see [`Listed`]).
    pub list: fn(&Zone) -> Vec<Listed>,
    /// Called after online `player` was given (`true`) or lost (`false`)
    /// grant `id` of this kind.
    pub changed: fn(&mut Zone, PlayerId, u32, bool),
}

/// One item of a kind as [`Kind::list`] gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// Its id.
    pub id: u32,
    /// Its name in a Lua module's `grants` calls: `<pack>/<local id>` for
    /// what a pack brings (a banner pack's banner, a `rewards.toml` row),
    /// otherwise the name `?grants` shows (a skin or name effect from the
    /// zone's settings).
    pub name: String,
    /// The bare `<key>` of `name` may stand for it where only one item has
    /// that key: a banner pack's banners only.
    pub by_key: bool,
}

impl Listed {
    /// An item named in full only.
    pub fn named(id: u32, name: String) -> Self {
        Self {
            id,
            name,
            by_key: false,
        }
    }
}

/// The registered kinds (a zone resource): each kind's registrations, the
/// latest last, which is the one asked.
#[derive(Default)]
struct Kinds(BTreeMap<String, Vec<Kind>>);

/// An online player's grants, by kind, read at login and kept up to date.
#[derive(Debug, Default, Clone)]
struct Held(BTreeMap<String, Vec<u32>>);

/// Why a grant or revocation was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantError {
    /// The module is not loaded, or the database is unavailable.
    Unavailable,
    /// No module registered that kind.
    NoSuchKind,
    /// The kind doesn't know that id.
    NoSuchItem,
    /// Not a name a player could have.
    BadName,
}

/// Whether `kind` can be a kind: 1–[`KIND_MAX`] lower-case letters, digits,
/// `-` or `_`.
pub fn valid_kind(kind: &str) -> bool {
    (1..=KIND_MAX).contains(&kind.len())
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Whether staff could have typed `name` for a player.
pub fn valid_name(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty() && n.chars().count() <= NAME_MAX && !n.contains(':')
}

fn key(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

/// The form of a player name grants are stored under: the same for every
/// spelling of the name in case and surrounding spaces.
pub fn name_key(name: &str) -> String {
    key(name)
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Registers `kind` over any earlier registration of it, which answers
/// again once this one's module unloads (a module registering again
/// replaces its own). Fails if this module is not loaded or the kind is
/// not a [`valid_kind`].
pub fn register_kind(zone: &mut Zone, kind: &str, k: Kind) -> Result<(), GrantError> {
    if !valid_kind(kind) {
        return Err(GrantError::NoSuchKind);
    }
    let regs = zone
        .res
        .get_mut::<Kinds>()
        .ok_or(GrantError::Unavailable)?
        .0
        .entry(kind.to_owned())
        .or_default();
    regs.retain(|r| r.owner != k.owner);
    regs.push(k);
    Ok(())
}

/// Removes every kind `owner` registered.
pub fn unregister_kinds(zone: &mut Zone, owner: Owner) {
    if let Some(k) = zone.res.get_mut::<Kinds>() {
        k.0.retain(|_, regs| {
            regs.retain(|r| r.owner != owner);
            !regs.is_empty()
        });
    }
}

/// The id of `kind` that `text` names (an id, or a name or reference the
/// kind knows), as the module that registered the kind finds it: what
/// `?grant` would give for `text`. `None` for an unknown kind or text.
pub fn find(zone: &Zone, kind: &str, text: &str) -> Option<u32> {
    let k = kind_entry(zone, kind).ok()?;
    (k.find)(zone, text)
}

/// Every item of `kind` the zone knows now, as the module that registered
/// the kind lists them (see [`Kind::list`]). Empty for an unknown kind.
pub fn items(zone: &Zone, kind: &str) -> Vec<Listed> {
    kind_entry(zone, kind).map_or_else(|_| Vec::new(), |k| (k.list)(zone))
}

fn kind_entry(zone: &Zone, kind: &str) -> Result<Kind, GrantError> {
    let kinds = zone.res.get::<Kinds>().ok_or(GrantError::Unavailable)?;
    kinds
        .0
        .get(kind)
        .and_then(|regs| regs.last())
        .copied()
        .ok_or(GrantError::NoSuchKind)
}

fn read(db: &Connection, name: &str) -> rusqlite::Result<BTreeMap<String, Vec<u32>>> {
    let mut st = db.prepare("SELECT kind, id FROM grants WHERE name = ?1 ORDER BY kind, id")?;
    let rows = st.query_map(params![name], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })?;
    let mut out: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for (kind, id) in rows.filter_map(Result::ok) {
        if let Ok(id) = u32::try_from(id) {
            out.entry(kind).or_default().push(id);
        }
    }
    Ok(out)
}

/// The online player called `name`, if any.
fn online(zone: &Zone, name: &str) -> Option<PlayerId> {
    zone.players.ids().into_iter().find(|&id| {
        zone.players
            .get(id)
            .is_some_and(|p| p.name.eq_ignore_ascii_case(name.trim()))
    })
}

/// Online `player`'s grants of `kind`, in ascending id.
pub fn held(zone: &Zone, player: PlayerId, kind: &str) -> Vec<u32> {
    zone.players
        .get(player)
        .and_then(|p| p.ext.get::<Held>())
        .and_then(|h| h.0.get(kind).cloned())
        .unwrap_or_default()
}

/// The grants of `kind` stored for `name`, in ascending id.
pub fn held_by_name(zone: &Zone, name: &str, kind: &str) -> Result<Vec<u32>, GrantError> {
    let all = persist::with_db(zone, |db| read(db, &key(name)))
        .ok_or(GrantError::Unavailable)?
        .map_err(|_| GrantError::Unavailable)?;
    Ok(all.get(kind).cloned().unwrap_or_default())
}

/// Gives grant `id` of `kind` to the player called `name`, by `by` for
/// `reason`, and stores it. `Ok(false)` if they had it already. The kind's
/// module hears of it if the player is online.
pub fn grant(
    zone: &mut Zone,
    kind: &str,
    name: &str,
    id: u32,
    by: &str,
    reason: &str,
) -> Result<bool, GrantError> {
    let k = kind_entry(zone, kind)?;
    if id == 0 || (k.describe)(zone, id).is_none() {
        return Err(GrantError::NoSuchItem);
    }
    if !valid_name(name) {
        return Err(GrantError::BadName);
    }
    let added = persist::with_db(zone, |db| store(db, kind, name, id, by, reason))
        .ok_or(GrantError::Unavailable)?
        .map_err(|_| GrantError::Unavailable)?;
    if added {
        changed(zone, k, kind, name, id, true);
    }
    Ok(added)
}

/// Writes grant `id` of `kind` for the player called `name` into the
/// grant store's table, by `by` for `reason`, and logs it: [`grant`]'s
/// write, for a caller that holds the database and not the zone (a Lua
/// module's `grants.give`). `Ok(false)` if the name had it already. The
/// caller checks the kind, id and name first, and calls [`stored`] once it
/// has the zone again.
pub fn store(
    db: &Connection,
    kind: &str,
    name: &str,
    id: u32,
    by: &str,
    reason: &str,
) -> rusqlite::Result<bool> {
    let who = key(name);
    let reason: String = reason.trim().chars().take(REASON_MAX).collect();
    let added = db.execute(
        "INSERT OR IGNORE INTO grants (name, kind, id, granted_by, reason, granted_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![who, kind, id, by, reason, unix_now()],
    )? > 0;
    tracing::info!(target: "grants", name = %who, kind, id, by, %reason, added, "grant");
    Ok(added)
}

/// Removes grant `id` of `kind` from the player called `name` in the grant
/// store's table, and logs it: [`revoke`]'s write, as [`store`] is
/// [`grant`]'s. `Ok(false)` if the name had no such grant.
pub fn unstore(db: &Connection, kind: &str, name: &str, id: u32) -> rusqlite::Result<bool> {
    let who = key(name);
    let removed = db.execute(
        "DELETE FROM grants WHERE name = ?1 AND kind = ?2 AND id = ?3",
        params![who, kind, id],
    )? > 0;
    tracing::info!(target: "grants", name = %who, kind, id, removed, "revoke");
    Ok(removed)
}

/// What follows a change [`store`] (`given`) or [`unstore`] wrote: an
/// online player's cached grants are brought up to date and the kind's
/// module hears of it, as after [`grant`] or [`revoke`].
pub fn stored(zone: &mut Zone, kind: &str, name: &str, id: u32, given: bool) {
    if let Ok(k) = kind_entry(zone, kind) {
        changed(zone, k, kind, name, id, given);
    }
}

fn changed(zone: &mut Zone, k: Kind, kind: &str, name: &str, id: u32, given: bool) {
    let Some(p) = online(zone, name) else {
        return;
    };
    if let Some(h) = zone
        .players
        .get_mut(p)
        .and_then(|p| p.ext.get_mut::<Held>())
    {
        let ids = h.0.entry(kind.to_owned()).or_default();
        if given {
            ids.push(id);
            ids.sort_unstable();
            ids.dedup();
        } else {
            ids.retain(|&x| x != id);
        }
    }
    (k.changed)(zone, p, id, given);
}

/// Takes grant `id` of `kind` back from the player called `name`.
/// `Ok(false)` if they had no such grant. The kind's module hears of it if
/// the player is online.
pub fn revoke(zone: &mut Zone, kind: &str, name: &str, id: u32) -> Result<bool, GrantError> {
    let k = kind_entry(zone, kind)?;
    if !valid_name(name) {
        return Err(GrantError::BadName);
    }
    let removed = persist::with_db(zone, |db| unstore(db, kind, name, id))
        .ok_or(GrantError::Unavailable)?
        .map_err(|_| GrantError::Unavailable)?;
    if removed {
        changed(zone, k, kind, name, id, false);
    }
    Ok(removed)
}

/// Reads a player's grants into the cache. Done at login (before the
/// modules that register kinds hear of it, as this module loads first).
fn on_connect(zone: &mut Zone, player: PlayerId) {
    let Some(name) = zone.players.get(player).map(|p| key(&p.name)) else {
        return;
    };
    let held = match persist::with_db(zone, |db| read(db, &name)) {
        Some(Ok(h)) => h,
        Some(Err(e)) => {
            tracing::warn!(target: "grants", %name, error = %e, "reading grants; none held");
            BTreeMap::new()
        }
        None => return,
    };
    if let Some(p) = zone.players.get_mut(player) {
        p.ext.insert(Held(held));
    }
}

/// `<kind> <name>:<item>` and the rest of the line. With `stored`, an item
/// the kind doesn't know may still be an id `name` holds in the table.
fn parse<'a>(
    zone: &Zone,
    params: &'a str,
    stored: bool,
) -> Result<(String, &'a str, u32, &'a str), String> {
    let usage = || "Usage: <kind> <player name>:<item> [reason]".to_owned();
    let (kind, rest) = params.trim().split_once(' ').ok_or_else(usage)?;
    let kind = kind.to_ascii_lowercase();
    let k = kind_entry(zone, &kind).map_err(|_| {
        let kinds: Vec<String> = zone
            .res
            .get::<Kinds>()
            .map(|k| k.0.keys().cloned().collect())
            .unwrap_or_default();
        format!("No such kind. Kinds: {}", kinds.join(", "))
    })?;
    let (name, rest) = rest.split_once(':').ok_or_else(usage)?;
    let rest = rest.trim_start();
    let (item, reason) = rest.split_once(' ').unwrap_or((rest, ""));
    let (name, item) = (name.trim(), item.trim());
    let held = || {
        let id = item.parse::<u32>().ok()?;
        held_by_name(zone, name, &kind)
            .ok()?
            .contains(&id)
            .then_some(id)
    };
    let id = (k.find)(zone, item)
        .or_else(|| stored.then(held).flatten())
        .ok_or_else(|| format!("No {kind} called {item}."))?;
    Ok((kind, name, id, reason.trim()))
}

fn c_grant(zone: &mut Zone, inv: &Invocation<'_>) {
    let me = inv.sender;
    let text = match parse(zone, inv.params, false) {
        Err(e) => e,
        Ok((kind, name, id, reason)) => {
            let by = zone
                .players
                .get(me)
                .map(|p| p.name.clone())
                .unwrap_or_default();
            match grant(zone, &kind, name, id, &by, reason) {
                Ok(true) => format!("Granted {kind} {id} to {name}."),
                Ok(false) => format!("{name} already has {kind} {id}."),
                Err(GrantError::BadName) => "That is not a player name.".to_owned(),
                Err(_) => "Grants are not available right now.".to_owned(),
            }
        }
    };
    message(zone, me, &text);
}

fn c_revoke(zone: &mut Zone, inv: &Invocation<'_>) {
    let me = inv.sender;
    let text = match parse(zone, inv.params, true) {
        Err(e) => e,
        Ok((kind, name, id, _)) => match revoke(zone, &kind, name, id) {
            Ok(true) => format!("Took {kind} {id} back from {name}."),
            Ok(false) => format!("{name} has no {kind} {id}."),
            Err(GrantError::BadName) => "That is not a player name.".to_owned(),
            Err(_) => "Grants are not available right now.".to_owned(),
        },
    };
    message(zone, me, &text);
}

fn c_grants(zone: &mut Zone, inv: &Invocation<'_>) {
    let me = inv.sender;
    let mut words = inv.params.split_whitespace();
    let (Some(name), only) = (words.next(), words.next().map(str::to_ascii_lowercase)) else {
        message(zone, me, "Usage: ?grants <player name> [kind]");
        return;
    };
    if !valid_name(name) {
        message(zone, me, "That is not a player name.");
        return;
    }
    let Some(Ok(all)) = persist::with_db(zone, |db| read(db, &key(name))) else {
        message(zone, me, "Grants are not available right now.");
        return;
    };
    let parts: Vec<String> = all
        .iter()
        .filter(|(kind, _)| only.as_ref().is_none_or(|o| o == *kind))
        .map(|(kind, ids)| {
            let names: Vec<String> = ids
                .iter()
                .map(|&id| {
                    match kind_entry(zone, kind)
                        .ok()
                        .and_then(|k| (k.describe)(zone, id))
                    {
                        Some(n) => format!("{n} ({id})"),
                        None => id.to_string(),
                    }
                })
                .collect();
            format!("{kind}: {}", names.join(", "))
        })
        .collect();
    let text = if parts.is_empty() {
        format!("{name} has no grants.")
    } else {
        format!("{name} has {}", parts.join("; "))
    };
    message(zone, me, &text);
}

/// The `grants` module. Load it after `persist`.
pub struct GrantsModule;

impl Module for GrantsModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        let failed = |reason: String| ModuleError::Failed {
            module: "grants".into(),
            reason,
        };
        match persist::with_db(zone, |db| db.execute_batch(SCHEMA)) {
            Some(Ok(())) => {}
            Some(Err(e)) => return Err(failed(format!("creating the table: {e}"))),
            None => return Err(failed("load persist first".into())),
        }
        zone.res.insert(Kinds::default());
        zone.on::<PlayerAction>(me, Scope::Global, |z, ev| match ev.action {
            Action::Connect => on_connect(z, ev.player),
            Action::Disconnect => {
                if let Some(p) = z.players.get_mut(ev.player) {
                    p.ext.remove::<Held>();
                }
            }
            _ => {}
        });
        zone.add_command(
            me,
            "grant",
            None,
            Some("Module: grants\nTargets: none\nArgs: <kind> <player name>:<item> [reason]\nGives a player something to keep, such as a ship skin (kind skin).\n"),
            c_grant,
        );
        zone.add_command(
            me,
            "revoke",
            None,
            Some("Module: grants\nTargets: none\nArgs: <kind> <player name>:<item>\nTakes back something given with ?grant. An id the player holds works even if the item is gone from the settings.\n"),
            c_revoke,
        );
        zone.add_command(
            me,
            "grants",
            None,
            Some("Module: grants\nTargets: none\nArgs: <player name> [kind]\nLists what a player was given with ?grant.\n"),
            c_grants,
        );
        for id in zone.players.ids() {
            on_connect(zone, id);
        }
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        for id in zone.players.ids() {
            if let Some(p) = zone.players.get_mut(id) {
                p.ext.remove::<Held>();
            }
        }
        zone.res.remove::<Kinds>();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_and_names() {
        for good in ["skin", "name-effect", "title_2"] {
            assert!(valid_kind(good), "{good}");
        }
        for bad in ["", "Skin", "a b", "x".repeat(17).as_str(), "é"] {
            assert!(!valid_kind(bad), "{bad}");
        }
        assert!(valid_name("Ace") && valid_name(" a b "));
        assert!(!valid_name("") && !valid_name("a:b") && !valid_name(&"x".repeat(24)));
    }

    #[test]
    fn find_asks_the_kind_that_registered() {
        let cfg = crate::config::ConfigManager::new(crate::config::MemSource::new([(
            "conf/global.conf",
            "",
        )]))
        .expect("cfg");
        let mut zone = Zone::new(cfg, crate::module::ModuleCatalog::default());
        assert_eq!(find(&zone, "banner", "regalia/laurel"), None, "not loaded");
        zone.res.insert(Kinds::default());
        let kind = Kind {
            owner: Owner(7),
            find: |_, text| (text == "regalia/laurel").then_some(12),
            describe: |_, _| None,
            list: |_| Vec::new(),
            changed: |_, _, _, _| {},
        };
        register_kind(&mut zone, "banner", kind).expect("registered");
        assert_eq!(find(&zone, "banner", "regalia/laurel"), Some(12));
        assert_eq!(find(&zone, "banner", "regalia/crown"), None);
        assert_eq!(find(&zone, "title", "regalia/laurel"), None, "another kind");
        unregister_kinds(&mut zone, Owner(7));
        assert_eq!(
            find(&zone, "banner", "regalia/laurel"),
            None,
            "its module gone"
        );
    }

    #[test]
    fn a_kind_registered_twice_falls_back_to_the_earlier_when_the_later_unloads() {
        let cfg = crate::config::ConfigManager::new(crate::config::MemSource::new([(
            "conf/global.conf",
            "",
        )]))
        .expect("cfg");
        let mut zone = Zone::new(cfg, crate::module::ModuleCatalog::default());
        zone.res.insert(Kinds::default());
        let kind = |owner, find: fn(&Zone, &str) -> Option<u32>| Kind {
            owner: Owner(owner),
            find,
            describe: |_, _| None,
            list: |_| Vec::new(),
            changed: |_, _, _, _| {},
        };
        register_kind(&mut zone, "banner", kind(1, |_, _| Some(1))).expect("first");
        register_kind(&mut zone, "banner", kind(2, |_, _| Some(2))).expect("second");
        assert_eq!(find(&zone, "banner", "x"), Some(2), "the latest");
        // the first registering again replaces its own, on top
        register_kind(&mut zone, "banner", kind(1, |_, _| Some(3))).expect("again");
        assert_eq!(find(&zone, "banner", "x"), Some(3));
        unregister_kinds(&mut zone, Owner(1));
        assert_eq!(
            find(&zone, "banner", "x"),
            Some(2),
            "the other still loaded"
        );
        unregister_kinds(&mut zone, Owner(2));
        assert_eq!(find(&zone, "banner", "x"), None);
        assert!(zone.res.get::<Kinds>().expect("kinds").0.is_empty());
    }
}
