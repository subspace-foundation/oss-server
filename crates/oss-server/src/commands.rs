//! The command table (`?command` and `*command`), ASSS `cmdman`'s registry.
//!
//! Modules register handlers by name, globally or for an arena they're
//! attached to. Parsing chat into commands, targets and capability checks are
//! done by the `cmdman` module; this is only the table.

use std::collections::HashMap;
use std::sync::Arc;

use crate::arena::ArenaId;
use crate::player::PlayerId;
use crate::registry::Owner;
use crate::zone::Zone;

/// Who a command was aimed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// Typed in public chat: the sender's arena.
    Arena(ArenaId),
    /// Typed in a team message to a frequency.
    Freq(ArenaId, u16),
    /// Typed in a private message to a player.
    Player(PlayerId),
    /// No target (e.g. from the console or a remote admin).
    None,
}

/// One command invocation.
#[derive(Debug, Clone)]
pub struct Invocation<'a> {
    /// Command name, lowercased.
    pub name: &'a str,
    /// Everything after the name (leading spaces removed).
    pub params: &'a str,
    /// Who typed it.
    pub sender: PlayerId,
    /// Arena the sender is in.
    pub arena: Option<ArenaId>,
    /// What it was aimed at.
    pub target: Target,
}

/// A command handler.
pub type CommandFn = Arc<dyn Fn(&mut Zone, &Invocation<'_>) + Send + Sync>;

/// Whether a player may see a command in command discovery, beyond the
/// `cmd_`/`privcmd_` capabilities (a Lua module's command `level`).
pub type CommandGate = Arc<dyn Fn(&mut Zone, PlayerId) -> bool + Send + Sync>;

/// What a command's help says about it, in the fields of command discovery
/// (spec page `commands`): read from the ASSS-style help text a module gives
/// when registering it ([`CommandInfo::from_help`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandInfo {
    /// The `Module:` line: the module it belongs to.
    pub category: String,
    /// The `Targets:` line as `oss_proto::ext::commands::targets` bits (`freq`
    /// is a team); 0 when the help doesn't say.
    pub targets: u8,
    /// The `Args:` line, empty for `none`.
    pub args: String,
    /// The description's first line.
    pub summary: String,
    /// The whole description, empty when it says no more than the summary.
    pub help: String,
}

impl CommandInfo {
    /// Reads ASSS-style help: leading `Module:`, `Targets:` and `Args:` lines
    /// (any of them, in any order), then the description.
    pub fn from_help(help: Option<&str>) -> Self {
        use oss_proto::ext::commands::targets;
        let mut info = Self::default();
        let Some(text) = help else {
            return info;
        };
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let mut rest = text.as_str();
        loop {
            let (line, tail) = rest.split_once('\n').unwrap_or((rest, ""));
            let Some((key, value)) = line.split_once(':') else {
                break;
            };
            let value = value.trim();
            match key.trim().to_ascii_lowercase().as_str() {
                "module" => info.category = value.to_owned(),
                "args" => {
                    info.args = if value.eq_ignore_ascii_case("none") {
                        String::new()
                    } else {
                        value.to_owned()
                    }
                }
                "targets" => {
                    for word in value.split(|c: char| !c.is_ascii_alphabetic()) {
                        info.targets |= match word.to_ascii_lowercase().as_str() {
                            "none" => targets::NONE,
                            "player" => targets::PLAYER,
                            "freq" | "team" => targets::TEAM,
                            "arena" => targets::ARENA,
                            _ => 0,
                        };
                    }
                }
                _ => break,
            }
            rest = tail;
        }
        let description = rest.trim();
        let summary = description.lines().next().unwrap_or("").trim();
        info.summary = summary.to_owned();
        info.help = if description == summary {
            String::new()
        } else {
            description.to_owned()
        };
        info
    }
}

/// A registered command.
#[derive(Clone)]
pub struct Command {
    /// Registering module.
    pub owner: Owner,
    /// Arena it is limited to, if any.
    pub arena: Option<ArenaId>,
    /// The handler.
    pub handler: CommandFn,
    /// Help text for `?help`.
    pub help: Option<Arc<str>>,
    /// The help, read into command discovery's fields.
    pub info: Arc<CommandInfo>,
    /// Who command discovery lists it to, when not everyone it allows.
    pub gate: Option<CommandGate>,
}

/// All registered commands.
#[derive(Default)]
pub struct Commands {
    map: HashMap<String, Vec<Command>>,
    default: Option<(Owner, CommandFn)>,
    generation: u64,
}

impl Commands {
    /// Registers `name` (case-insensitive).
    pub fn add(
        &mut self,
        owner: Owner,
        name: &str,
        arena: Option<ArenaId>,
        help: Option<&str>,
        handler: CommandFn,
    ) {
        self.add_gated(owner, name, arena, help, handler, None);
    }

    /// [`add`](Self::add), listed in command discovery only to the players
    /// `gate` passes (when given).
    pub fn add_gated(
        &mut self,
        owner: Owner,
        name: &str,
        arena: Option<ArenaId>,
        help: Option<&str>,
        handler: CommandFn,
        gate: Option<CommandGate>,
    ) {
        self.map
            .entry(name.to_ascii_lowercase())
            .or_default()
            .push(Command {
                owner,
                arena,
                handler,
                help: help.map(Arc::from),
                info: Arc::new(CommandInfo::from_help(help)),
                gate,
            });
        self.generation += 1;
    }

    /// Handlers registered, for every name and arena.
    fn len(&self) -> usize {
        self.map.values().map(Vec::len).sum()
    }

    /// Goes up whenever a command is added or removed.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Every registered command, by name (lowercased), for every arena.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Command)> {
        self.map
            .iter()
            .flat_map(|(name, v)| v.iter().map(move |c| (name.as_str(), c)))
    }

    /// Handlers that apply to `name` for a player in `arena`: global ones and
    /// those registered for that arena.
    pub fn lookup(&self, name: &str, arena: Option<ArenaId>) -> Vec<Command> {
        self.map
            .get(&name.to_ascii_lowercase())
            .map(|v| {
                v.iter()
                    .filter(|c| c.arena.is_none() || c.arena == arena)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The gates that decide whether a player in `arena` is told of command
    /// `name` (command discovery, `?help`): `None` when no gate applies (a
    /// handler that applies there is ungated, or none has a gate), else the
    /// gates of the handlers that apply there, one of which must pass.
    pub fn gates_for(&self, name: &str, arena: Option<ArenaId>) -> Option<Vec<CommandGate>> {
        let all = self.map.get(&name.to_ascii_lowercase())?;
        if all.iter().all(|c| c.gate.is_none()) {
            return None;
        }
        let here: Vec<&Command> = all
            .iter()
            .filter(|c| c.arena.is_none() || c.arena == arena)
            .collect();
        if here.iter().any(|c| c.gate.is_none()) {
            return None;
        }
        Some(here.iter().filter_map(|c| c.gate.clone()).collect())
    }

    /// Help text for `name`, if any handler provided one.
    pub fn help(&self, name: &str) -> Option<Arc<str>> {
        self.map
            .get(&name.to_ascii_lowercase())?
            .iter()
            .find_map(|c| c.help.clone())
    }

    /// Sets the handler for commands nobody registered and for lines starting
    /// with a backslash (ASSS `AddCommand(NULL, ...)`; the billing module
    /// forwards these to the biller). Its [`Invocation::params`] is the whole
    /// line without the `?` or backslash.
    pub fn set_default(&mut self, owner: Owner, handler: CommandFn) {
        self.default = Some((owner, handler));
    }

    /// The default handler, if one is set.
    pub fn default_handler(&self) -> Option<CommandFn> {
        self.default.as_ref().map(|(_, f)| f.clone())
    }

    /// Registered command names.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.map.keys().map(String::as_str)
    }

    /// Removes everything `owner` registered.
    pub fn remove_owner(&mut self, owner: Owner) {
        if self.default.as_ref().is_some_and(|(o, _)| *o == owner) {
            self.default = None;
        }
        let before = self.len();
        for v in self.map.values_mut() {
            v.retain(|c| c.owner != owner);
        }
        self.map.retain(|_, v| !v.is_empty());
        if self.len() != before {
            self.generation += 1;
        }
    }

    /// Removes what `owner` registered for `arena`.
    pub fn remove_owner_in_arena(&mut self, owner: Owner, arena: ArenaId) {
        let before = self.len();
        for v in self.map.values_mut() {
            v.retain(|c| !(c.owner == owner && c.arena == Some(arena)));
        }
        self.map.retain(|_, v| !v.is_empty());
        if self.len() != before {
            self.generation += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oss_proto::ext::commands::targets;

    #[test]
    fn reads_asss_help() {
        let i = CommandInfo::from_help(Some(
            "Module: auth_ban\nTargets: player or freq\nArgs: [-i] <reason>\nBans the player.\nAnd kicks them.\n",
        ));
        assert_eq!(i.category, "auth_ban");
        assert_eq!(i.targets, targets::PLAYER | targets::TEAM);
        assert_eq!(i.args, "[-i] <reason>");
        assert_eq!(i.summary, "Bans the player.");
        assert_eq!(i.help, "Bans the player.\nAnd kicks them.");

        let i = CommandInfo::from_help(Some("Targets: none\nArgs: none\nLists the bans.\n"));
        assert_eq!(
            (i.targets, i.args.as_str(), i.help.as_str()),
            (targets::NONE, "", "")
        );
        assert_eq!(i.summary, "Lists the bans.");

        let i = CommandInfo::from_help(Some("Just text: with a colon.\nMore."));
        assert_eq!(
            (i.targets, i.summary.as_str()),
            (0, "Just text: with a colon.")
        );
        assert_eq!(CommandInfo::from_help(None), CommandInfo::default());
    }

    #[test]
    fn generation_moves_on_add_and_remove() {
        let mut c = Commands::default();
        let g = c.generation();
        c.add(Owner(1), "Find", None, None, Arc::new(|_, _| {}));
        assert!(c.generation() > g);
        assert_eq!(c.iter().map(|(n, _)| n).collect::<Vec<_>>(), ["find"]);
        let g = c.generation();
        c.remove_owner(Owner(1));
        assert!(c.generation() > g);
        assert_eq!(c.iter().count(), 0);
        // Removing nothing changes nothing.
        let g = c.generation();
        c.remove_owner(Owner(2));
        c.remove_owner_in_arena(Owner(2), ArenaId(0));
        assert_eq!(c.generation(), g);
    }
}
