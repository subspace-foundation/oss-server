//! `?ownerset`: an owned arena's owner settings in game (oss-server#322).
//!
//! In the arena they are in, a player with `cmd_ownerset` who may change
//! the arena's owner settings from the site (its owner, an active
//! co-moderator, since zone-link 0.28.0 anyone with `arena_settings` in that
//! arena, or staff with `zonelink_arenas`) lists and changes the settings
//! the zone opens to owners (`[Arenas] OwnerSettings`), through the same
//! checks as a site's `set_arena_settings` ([`super::set_settings`]):
//!
//! - `?ownerset` lists each owner setting with its value, marking the ones
//!   the owner set; with `OwnerSettings = all` (zone-link 0.27.0) that is
//!   each typed entry and each other setting the owner set, then a line
//!   saying any other setting that is not locked may be set too;
//! - `?ownerset <section>:<key> <value>` sets one;
//! - `?ownerset <section>:<key> -` removes the owner's value, so the arena
//!   takes its template's value again.
//!
//! Only authenticated players are ever owners. Typing it needs
//! `cmd_ownerset`, which the default configuration gives the owner and
//! co-moderator groups (both apply only in their own arena) and sysops.

use crate::modules::chat::message;
use crate::modules::zonelink::writes::ArenaOwnerSettings;
use crate::zone::Zone;
use crate::{commands::Invocation, player::PlayerId};

/// The command's help, in the form `?help` and command discovery read.
pub const HELP: &str = "Module: arenaown\nTargets: none\nArgs: [<section>:<key> <value>|-]\n\
Lists or changes the owner settings of the arena you own or co-moderate. \
A value of - removes yours, so the arena takes its template's again.\n";

/// What `?ownerset` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    List,
    /// (section, key, value or `None` to remove).
    Set(String, String, Option<String>),
}

/// Reads the command's parameters, or says how to use it.
pub fn parse(params: &str) -> Result<Ask, &'static str> {
    let params = params.trim();
    if params.is_empty() {
        return Ok(Ask::List);
    }
    let (setting, value) = params
        .split_once(char::is_whitespace)
        .unwrap_or((params, ""));
    let value = value.trim();
    let Some((section, key)) = setting.split_once(':') else {
        return Err("Use ?ownerset <section>:<key> <value>, or - to remove yours.");
    };
    if section.is_empty() || key.is_empty() || value.is_empty() {
        return Err("Use ?ownerset <section>:<key> <value>, or - to remove yours.");
    }
    let value = (value != "-").then(|| value.to_owned());
    Ok(Ask::Set(section.to_owned(), key.to_owned(), value))
}

/// The line `?ownerset` ends its list with when every setting that is not
/// locked is an owner setting (`OwnerSettings = all`, and the arena's
/// modules are known).
pub const ALL_LINE: &str =
    "Any other setting that is not locked may be set too: ?ownerset <section>:<key> <value>.";

/// The line `?ownerset` adds in place of [`ALL_LINE`] with `all` while the
/// zone can't say which modules the arena runs, so it opens nothing there
/// for that moment.
pub const WAIT_LINE: &str =
    "The arena's other settings can't be set just now: try again in a moment.";

/// The lines `?ownerset` lists: each typed owner setting, its value and
/// whether the owner set it; with `all`, then each other setting the owner
/// set, and [`ALL_LINE`].
pub fn list_lines(
    owned: &ArenaOwnerSettings<'_>,
    all: bool,
    now: impl Fn(&str, &str) -> Option<String>,
    mine: &[(String, String, String)],
) -> Vec<String> {
    let typed = owned.typed();
    // all, when the zone can't say now which modules the arena runs
    let waiting = !all && owned.all_configured();
    if typed.is_empty() && !all {
        let only = if waiting {
            WAIT_LINE
        } else {
            "This zone opens no settings to arena owners."
        };
        return vec![only.to_owned()];
    }
    let is_mine = |section: &str, key: &str| {
        mine.iter()
            .any(|(ms, mk, _)| ms.eq_ignore_ascii_case(section) && mk.eq_ignore_ascii_case(key))
    };
    let line = |section: &str, key: &str, set: bool| {
        let v = now(section, key).unwrap_or_else(|| "(unset)".to_owned());
        format!(
            "{section}:{key} = {v}{}",
            if set { "  (yours)" } else { "" }
        )
    };
    let mut lines: Vec<String> = typed
        .iter()
        .map(|s| line(&s.section, &s.key, is_mine(&s.section, &s.key)))
        .collect();
    if all {
        for (ms, mk, _) in mine {
            if typed
                .iter()
                .any(|t| t.section.eq_ignore_ascii_case(ms) && t.key.eq_ignore_ascii_case(mk))
            {
                continue;
            }
            if let Some(s) = owned.setting(ms, mk) {
                lines.push(line(&s.section, &s.key, true));
            }
        }
        lines.push(ALL_LINE.to_owned());
    }
    if waiting {
        lines.push(WAIT_LINE.to_owned());
    }
    lines
}

/// The reply to a change that went through.
pub fn done_line(section: &str, key: &str, value: Option<&str>, before: Option<&str>) -> String {
    let was = before.map_or_else(|| "the template's".to_owned(), |b| format!("yours, {b}"));
    match value {
        Some(v) => format!("{section}:{key} is now {v} (was {was})."),
        None => format!("{section}:{key} takes the arena template's value again (was {was})."),
    }
}

/// `?ownerset`.
pub fn c_ownerset(zone: &mut Zone, inv: &Invocation<'_>) {
    let reply = |zone: &mut Zone, text: &str| message(zone, inv.sender, text);
    let Some(arena) = inv
        .arena
        .and_then(|a| zone.arenas.get(a))
        .map(|a| a.basename.clone())
    else {
        return;
    };
    let Some(player) = authenticated_name(zone, inv.sender) else {
        reply(
            zone,
            "Only a logged-in owner can change an arena's settings.",
        );
        return;
    };
    let ask = match parse(inv.params) {
        Ok(a) => a,
        Err(how) => {
            reply(zone, how);
            return;
        }
    };
    if let Err(e) = super::may_set_settings(zone, &arena, &player) {
        reply(zone, &e.message);
        return;
    }
    match ask {
        Ask::List => {
            let (policy, _) = super::owner_policy(zone);
            let mine = super::owner::arena_dir(zone, &arena.to_ascii_lowercase())
                .map(|d| super::owner::load(&d).settings)
                .unwrap_or_default();
            let content = super::owner::settings_content(zone, &arena.to_ascii_lowercase());
            let owned = ArenaOwnerSettings::new(&policy, content.as_ref());
            let cfg = zone.cfg.open_arena(&arena).ok();
            let lines = list_lines(
                &owned,
                owned.all_open(),
                |s, k| cfg.as_ref().and_then(|c| c.get(s, k)).map(str::to_owned),
                &mine,
            );
            for l in lines {
                reply(zone, &l);
            }
        }
        Ask::Set(section, key, value) => {
            match super::set_settings(zone, &arena, &player, &[(section, key, value.clone())]) {
                Ok(w) => {
                    let (s, k, before) = &w.before[0];
                    reply(zone, &done_line(s, k, value.as_deref(), before.as_deref()));
                }
                Err(e) => reply(zone, &e.message),
            }
        }
    }
}

/// The player's name when they are authenticated.
fn authenticated_name(zone: &Zone, p: PlayerId) -> Option<String> {
    zone.players
        .get(p)
        .filter(|p| p.authenticated)
        .map(|p| p.name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_list_set_and_remove() {
        assert_eq!(parse("  "), Ok(Ask::List));
        assert_eq!(
            parse("Misc:GreetMessage  Hello there"),
            Ok(Ask::Set(
                "Misc".into(),
                "GreetMessage".into(),
                Some("Hello there".into())
            ))
        );
        assert_eq!(
            parse("Warbird:BombSpeed -"),
            Ok(Ask::Set("Warbird".into(), "BombSpeed".into(), None))
        );
        for bad in ["Warbird:BombSpeed", "BombSpeed 5", ":x 1", "x: 1"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn replies_say_what_it_was() {
        assert_eq!(
            done_line("Warbird", "BombSpeed", Some("2400"), Some("2000")),
            "Warbird:BombSpeed is now 2400 (was yours, 2000)."
        );
        assert_eq!(
            done_line("Warbird", "BombSpeed", None, Some("2400")),
            "Warbird:BombSpeed takes the arena template's value again (was yours, 2400)."
        );
        assert_eq!(
            done_line("Warbird", "BombSpeed", Some("2400"), None),
            "Warbird:BombSpeed is now 2400 (was the template's)."
        );
    }

    #[test]
    fn the_list_marks_the_owners_values() {
        use crate::modules::zonelink::writes::{Content, LockModules, OwnerPolicy};
        let (p, _) = OwnerPolicy::from_settings(|k| {
            (k == "OwnerSettings")
                .then(|| "Misc:GreetMessage text 40, Ship1:InitialSpeed int 0 5000".to_owned())
        });
        let c = Content {
            lock_modules: Some(LockModules {
                modules: vec!["ctf".to_owned()],
                complete: true,
            }),
            ..Content::default()
        };
        let mine = vec![(
            "misc".to_owned(),
            "greetmessage".to_owned(),
            "Hi".to_owned(),
        )];
        let now = |s: &str, _: &str| s.eq_ignore_ascii_case("misc").then(|| "Hi".to_owned());
        let owned = ArenaOwnerSettings::new(&p, Some(&c));
        assert_eq!(
            list_lines(&owned, false, now, &mine),
            [
                "Misc:GreetMessage = Hi  (yours)",
                "Ship1:InitialSpeed = (unset)"
            ]
        );
        let (none, _) = OwnerPolicy::from_settings(|_| None);
        let owned = ArenaOwnerSettings::new(&none, Some(&c));
        assert_eq!(
            list_lines(&owned, false, now, &[]),
            ["This zone opens no settings to arena owners."]
        );
        // with all: the typed entries, the owner's others, not a locked
        // one, and the line that says the rest may be set
        let (all, _) = OwnerPolicy::from_settings(|k| {
            (k == "OwnerSettings").then(|| "all, Ship1:InitialSpeed int 0 5000".to_owned())
        });
        let owned = ArenaOwnerSettings::new(&all, Some(&c));
        let mine = vec![
            (
                "misc".to_owned(),
                "greetmessage".to_owned(),
                "Hi".to_owned(),
            ),
            ("ctf".to_owned(), "teams".to_owned(), "2".to_owned()),
        ];
        assert_eq!(
            list_lines(&owned, true, now, &mine),
            [
                "Ship1:InitialSpeed = (unset)",
                "misc:greetmessage = Hi  (yours)",
                ALL_LINE,
            ]
        );
        // all, while the zone can't say which modules the arena runs: the
        // typed entries, and a line that says the rest must wait
        assert_eq!(
            list_lines(&owned, false, now, &mine),
            ["Ship1:InitialSpeed = (unset)", WAIT_LINE]
        );
        let (bare, _) =
            OwnerPolicy::from_settings(|k| (k == "OwnerSettings").then(|| "all".to_owned()));
        let owned = ArenaOwnerSettings::new(&bare, Some(&c));
        assert_eq!(list_lines(&owned, false, now, &[]), [WAIT_LINE]);
    }
}
