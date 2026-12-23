//! `cmdlist`: command discovery (spec page `commands` 0.1.0).
//!
//! A client granted `commands` asks with `CMD_LIST_REQ` and is sent a
//! `CMD_LIST` of the commands its player may use now: those registered for
//! every arena or for the player's arena, that `cmdman` would run for it.
//! `cmd_<name>` lets it type the command in public (targets `none` and
//! `arena`), `privcmd_<name>` send it to a player or a team (`player`,
//! `team`). The fields come from the command's help ([`CommandInfo`]); a
//! command whose help names no targets is listed for public chat only, so not
//! at all to a player who holds only its `privcmd_<name>`.
//!
//! Each player who has asked is checked once a second. When their arena,
//! their group or the registered commands changed, the list is built again,
//! and if it differs its revision goes up and `CMD_LIST_CHANGED` is sent. So
//! a client hears of a change within a second, and at most once a second.
//!
//! While this module is loaded the `extension` module grants `commands`;
//! load it after `extension` and `cmdman`.

use std::collections::BTreeMap;
use std::sync::Arc;

use oss_proto::ext::Message;
use oss_proto::ext::commands::{
    self, CmdList, CommandEntry, MAX_ARGS, MAX_BODY, MAX_CATEGORY, MAX_COUNT, MAX_HELP,
    MAX_SUMMARY, targets,
};

use crate::arena::ArenaId;
use crate::commands::CommandInfo;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::time::TICKS_PER_SECOND;
use crate::zone::Zone;

use super::capman::Groups;
use super::cmdman;
use super::extension::{self, CommandDiscovery, CommandListRequest};

/// The targets of a command typed in public chat (`cmd_<name>`).
pub const PUBLIC_WAYS: u8 = targets::NONE | targets::ARENA;
/// The targets of a command sent to a player or a team (`privcmd_<name>`).
pub const PRIVATE_WAYS: u8 = targets::PLAYER | targets::TEAM;

/// What a player's list was built from: when this changes, it is built again.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Key {
    arena: Option<ArenaId>,
    group: String,
    generation: u64,
    /// What each gated command's gate says of the player now, in order.
    gates: Vec<bool>,
}

/// A player's list, kept once the client has asked for it.
#[derive(Debug, Default)]
struct PlayerList {
    revision: u32,
    commands: Vec<CommandEntry>,
    key: Option<Key>,
}

/// The list `player` would be sent now, sorted by name.
pub fn list_for(zone: &mut Zone, player: PlayerId) -> Vec<CommandEntry> {
    let arena = zone.players.get(player).and_then(|p| p.arena);
    // Every handler cmdman runs for the name in this arena: one command.
    let mut by_name: BTreeMap<String, Vec<(bool, Arc<CommandInfo>)>> = BTreeMap::new();
    let mut gates: BTreeMap<String, Vec<crate::commands::CommandGate>> = BTreeMap::new();
    let mut ungated: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for (name, c) in zone.commands.iter() {
        if c.arena.is_none() || c.arena == arena {
            by_name
                .entry(name.to_owned())
                .or_default()
                .push((c.arena.is_some(), c.info.clone()));
            match &c.gate {
                Some(g) => gates.entry(name.to_owned()).or_default().push(g.clone()),
                None => {
                    ungated.insert(name.to_owned());
                }
            }
        }
    }
    let mut list = Vec::new();
    for (name, mut handlers) in by_name {
        if !commands::is_valid_name(&name) {
            continue;
        }
        // a command only gated handlers give is listed if one passes
        if !ungated.contains(&name)
            && !gates
                .get(&name)
                .is_some_and(|gs| gs.iter().any(|g| g(zone, player)))
        {
            continue;
        }
        let mut allowed = 0;
        if cmdman::allowed(zone, player, &name, "cmd", None) {
            allowed |= PUBLIC_WAYS;
        }
        if cmdman::allowed(zone, player, &name, "privcmd", None) {
            allowed |= PRIVATE_WAYS;
        }
        if allowed == 0 {
            continue;
        }
        // The arena's own handler describes the command first.
        handlers.sort_by_key(|(for_arena, _)| !for_arena);
        let declared = handlers
            .iter()
            .fold(0, |t, (_, i)| t | (i.targets & targets::KNOWN));
        let targets = if declared == 0 {
            allowed & targets::NONE
        } else {
            declared & allowed
        };
        if targets == 0 {
            continue;
        }
        let info = handlers
            .iter()
            .map(|(_, i)| i)
            .find(|i| !i.summary.is_empty())
            .unwrap_or(&handlers[0].1);
        list.push(CommandEntry {
            name,
            targets,
            category: clean(&info.category, MAX_CATEGORY, false),
            args: clean(&info.args, MAX_ARGS, false),
            summary: clean(&info.summary, MAX_SUMMARY, false),
            help: clean(&info.help, MAX_HELP, true),
        });
    }
    fit(list)
}

/// Text as the page allows it: control characters dropped (tabs as spaces,
/// `\n` kept where `newlines`), trimmed, and cut to `max` bytes on a
/// character boundary.
pub fn clean(text: &str, max: usize, newlines: bool) -> String {
    let mut out = String::with_capacity(text.len().min(max));
    for c in text.chars() {
        let c = match c {
            '\t' => ' ',
            '\n' if newlines => '\n',
            c if c <= '\u{1f}' || c == '\u{7f}' => continue,
            c => c,
        };
        out.push(c);
    }
    let mut s = out.trim().to_owned();
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s = s.trim_end().to_owned();
    }
    s
}

fn entry_size(e: &CommandEntry) -> usize {
    1 + e.name.len()
        + 1
        + 1
        + e.category.len()
        + 1
        + e.args.len()
        + 1
        + e.summary.len()
        + 2
        + e.help.len()
}

/// Fits a list into one body: past [`MAX_COUNT`] entries are left out; if it
/// is over [`MAX_BODY`], help is dropped, longest first (the summary stays,
/// and `?help` still has it), then the last entries.
pub fn fit(mut list: Vec<CommandEntry>) -> Vec<CommandEntry> {
    list.truncate(MAX_COUNT);
    let mut size = 7 + list.iter().map(entry_size).sum::<usize>();
    if size > MAX_BODY {
        let mut order: Vec<usize> = (0..list.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(list[i].help.len()));
        for i in order {
            if size <= MAX_BODY {
                break;
            }
            size -= list[i].help.len();
            list[i].help.clear();
        }
    }
    while size > MAX_BODY {
        let Some(e) = list.pop() else { break };
        size -= entry_size(&e);
    }
    list
}

fn key_of(zone: &mut Zone, player: PlayerId) -> Key {
    let arena = zone.players.get(player).and_then(|p| p.arena);
    let mut named: Vec<(String, crate::commands::CommandGate)> = zone
        .commands
        .iter()
        .filter(|(_, c)| c.arena.is_none() || c.arena == arena)
        .filter_map(|(n, c)| c.gate.clone().map(|g| (n.to_owned(), g)))
        .collect();
    named.sort_by(|a, b| a.0.cmp(&b.0));
    let gates = named.into_iter().map(|(_, g)| g(zone, player)).collect();
    Key {
        arena,
        group: zone
            .iface::<dyn Groups>()
            .map(|g| g.group(zone, player))
            .unwrap_or_default(),
        generation: zone.commands.generation(),
        gates,
    }
}

/// Builds the player's list and records it; true (and a new revision) if it
/// changed. The player must hold a [`PlayerList`].
fn refresh(zone: &mut Zone, player: PlayerId, key: Key) -> bool {
    let list = list_for(zone, player);
    let Some(pl) = zone
        .players
        .get_mut(player)
        .and_then(|p| p.ext.get_mut::<PlayerList>())
    else {
        return false;
    };
    pl.key = Some(key);
    if pl.revision != 0 && pl.commands == list {
        return false;
    }
    pl.commands = list;
    pl.revision = pl.revision.checked_add(1).unwrap_or(1);
    true
}

fn on_request(zone: &mut Zone, player: PlayerId, held: u32) {
    let Some(p) = zone.players.get_mut(player) else {
        return;
    };
    if p.ext.get::<PlayerList>().is_none() {
        p.ext.insert(PlayerList::default());
    }
    let key = key_of(zone, player);
    let stale = zone
        .players
        .get(player)
        .and_then(|p| p.ext.get::<PlayerList>())
        .is_some_and(|pl| pl.key.as_ref() != Some(&key));
    if stale {
        refresh(zone, player, key);
    }
    let Some(pl) = zone
        .players
        .get(player)
        .and_then(|p| p.ext.get::<PlayerList>())
    else {
        return;
    };
    let answer: CmdList = commands::answer(held, pl.revision, &pl.commands);
    let mut body = Vec::new();
    if let Err(e) = answer.encode(&mut body) {
        tracing::warn!(target: "cmdlist", pid = player.0, "CMD_LIST can't be encoded: {e}");
        return;
    }
    if extension::send_control(zone, player, Message::CmdList(body)) {
        tracing::debug!(target: "cmdlist", pid = player.0, revision = answer.revision, unchanged = answer.unchanged, commands = answer.commands.len(), "CMD_LIST");
    }
}

/// Checks every player who has asked for the list, sending
/// `CMD_LIST_CHANGED` to those whose list changed. Runs once a second.
pub fn check_changes(zone: &mut Zone) {
    let asked: Vec<PlayerId> = zone
        .players
        .ids()
        .into_iter()
        .filter(|&id| {
            zone.players
                .get(id)
                .is_some_and(|p| p.ext.get::<PlayerList>().is_some())
        })
        .collect();
    for player in asked {
        let key = key_of(zone, player);
        let same = zone
            .players
            .get(player)
            .and_then(|p| p.ext.get::<PlayerList>())
            .is_some_and(|pl| pl.key.as_ref() == Some(&key));
        if same || !refresh(zone, player, key) {
            continue;
        }
        let Some(revision) = zone
            .players
            .get(player)
            .and_then(|p| p.ext.get::<PlayerList>())
            .map(|pl| pl.revision)
        else {
            continue;
        };
        let Ok(body) = commands::encode_changed(revision) else {
            continue;
        };
        extension::send_control(zone, player, Message::CmdListChanged(body));
        tracing::debug!(target: "cmdlist", pid = player.0, revision, "CMD_LIST_CHANGED");
    }
}

/// The `cmdlist` module.
pub struct CmdListModule;

impl Module for CmdListModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.res.insert(CommandDiscovery);
        zone.on::<CommandListRequest>(me, Scope::Global, |z, ev| on_request(z, ev.player, ev.held));
        zone.set_timer(me, TICKS_PER_SECOND, TICKS_PER_SECOND, |z| {
            check_changes(z);
            true
        });
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        zone.res.remove::<CommandDiscovery>();
        for id in zone.players.ids() {
            if let Some(p) = zone.players.get_mut(id) {
                p.ext.remove::<PlayerList>();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, help: usize) -> CommandEntry {
        CommandEntry {
            name: name.into(),
            targets: targets::NONE,
            summary: "s".into(),
            help: "h".repeat(help),
            ..Default::default()
        }
    }

    #[test]
    fn clean_keeps_what_the_page_allows() {
        assert_eq!(clean(" a\tb\u{1b}[1m\r\nc ", 100, true), "a b[1m\nc");
        assert_eq!(clean("a\nb", 100, false), "ab");
        assert_eq!(clean(&"é".repeat(100), 160, false).len(), 160);
        assert_eq!(clean(&"é".repeat(100), 161, false).len(), 160);
    }

    #[test]
    fn fit_drops_help_then_entries() {
        let many: Vec<CommandEntry> = (0..200)
            .map(|i| entry(&format!("c{i:03}"), MAX_HELP))
            .collect();
        let fitted = fit(many);
        assert_eq!(fitted.len(), 200);
        assert!(fitted.iter().any(|e| !e.help.is_empty()));
        let mut body = Vec::new();
        CmdList {
            revision: 1,
            unchanged: false,
            commands: fitted,
        }
        .encode(&mut body)
        .unwrap();
        assert!(body.len() <= MAX_BODY);

        let long = |n: usize| "x".repeat(n);
        let huge: Vec<CommandEntry> = (0..MAX_COUNT)
            .map(|i| CommandEntry {
                name: format!("{}{i:04}", long(28)),
                targets: targets::NONE,
                category: long(MAX_CATEGORY),
                args: long(MAX_ARGS),
                summary: long(MAX_SUMMARY),
                help: "h".into(),
            })
            .collect();
        let fitted = fit(huge);
        assert!(fitted.len() < MAX_COUNT && !fitted.is_empty());
        assert!(fitted.iter().all(|e| e.help.is_empty()));
        let mut body = Vec::new();
        CmdList {
            revision: 1,
            unchanged: false,
            commands: fitted,
        }
        .encode(&mut body)
        .unwrap();
        assert!(body.len() <= MAX_BODY);
    }
}
