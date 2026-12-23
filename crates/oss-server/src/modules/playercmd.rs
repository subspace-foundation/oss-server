//! `playercmd`: everyday player commands (part of ASSS `playercmd.c`):
//! `?go`, `?help`, `?version` and `?sheep`, plus `?serverkey`, which is this
//! server's own. `?help section:key` answers as ASSS's `help` module does,
//! from the `cfghelp` module's data.

use crate::commands::Invocation;
use crate::module::{Module, ModuleError};
use crate::player::Ship;
use crate::registry::Owner;
use crate::zone::Zone;

use super::arenaman::{GoRequest, go};
use super::chat::{message, wrapped_message};

fn c_go(zone: &mut Zone, inv: &Invocation<'_>) {
    let Some(p) = zone.players.get(inv.sender) else {
        return;
    };
    let name = if inv.params.is_empty() {
        "0".to_owned()
    } else {
        inv.params.to_owned()
    };
    let req = GoRequest {
        name,
        ship: Ship::SPEC,
        resolution: p.resolution,
        want_all_lvz: p.want_all_lvz,
        accept_audio: p.accept_audio,
        obscenity_filter: p.obscenity_filter,
    };
    go(zone, inv.sender, req);
}

/// ASSS `help.c`'s answer for a topic with a colon: `:` lists the sections,
/// `section:` its keys, and `section:key` describes the setting.
fn setting_help(zone: &mut Zone, p: crate::player::PlayerId, topic: &str) {
    let Some(ch) = zone.iface::<dyn super::cfghelp::CfgHelp>() else {
        message(zone, p, "Config file settings help isn't loaded.");
        return;
    };
    let (sec, key) = topic.split_once(':').unwrap_or((topic, ""));
    if sec.is_empty() {
        message(zone, p, "Known config file sections:");
        wrapped_message(zone, p, ch.all_section_names());
        return;
    }
    let Some(sh) = ch.find_section(sec) else {
        message(
            zone,
            p,
            &format!("I don't know anything about section {sec}."),
        );
        return;
    };
    if key.is_empty() {
        message(zone, p, &format!("Known keys in section {sec}:"));
        wrapped_message(zone, p, &sh.all_key_names);
        return;
    }
    let Some(kh) = ch.find_key(sh, key) else {
        message(zone, p, &format!("I don't know anything about key {key}."));
        return;
    };
    message(zone, p, &format!("Help on setting {}:{}", sh.name, kh.name));
    if let Some(m) = kh.module {
        message(zone, p, &format!("  Requires module: {m}"));
    }
    message(zone, p, &format!("  Location: {}", kh.loc));
    message(zone, p, &format!("  Type: {}", kh.ty));
    if let Some(r) = kh.range {
        message(zone, p, &format!("  Range: {r}"));
    }
    if let Some(d) = kh.default {
        message(zone, p, &format!("  Default: {d}"));
    }
    wrapped_message(zone, p, kh.help);
}

fn c_help(zone: &mut Zone, inv: &Invocation<'_>) {
    let topic = inv.params.trim_start_matches(['?', '*']);
    let topic = if topic.is_empty() { "help" } else { topic };
    if topic.contains(':') {
        setting_help(zone, inv.sender, topic);
        return;
    }
    // a command a gate hides from the player (a Lua module's command
    // `level`) is one they are not told of
    let arena = zone.players.get(inv.sender).and_then(|p| p.arena);
    let hidden = zone
        .commands
        .gates_for(topic, arena)
        .is_some_and(|gates| !gates.iter().any(|g| g(zone, inv.sender)));
    let help = if hidden {
        None
    } else {
        zone.commands.help(topic)
    };
    match help {
        Some(text) => {
            message(zone, inv.sender, &format!("Help on '?{topic}':"));
            for line in text.lines() {
                message(zone, inv.sender, &format!("  {line}"));
            }
        }
        None => message(
            zone,
            inv.sender,
            &format!("Sorry, I don't know anything about ?{topic}"),
        ),
    }
}

/// ASSS `?sheep`: `Misc:SheepMessage`, with sound 24, to the sender.
fn c_sheep(zone: &mut Zone, inv: &Invocation<'_>) {
    let crate::commands::Target::Arena(a) = inv.target else {
        return;
    };
    let text = zone
        .arenas
        .get(a)
        .and_then(|x| x.cfg.get("Misc", "SheepMessage").map(str::to_owned))
        .unwrap_or_else(|| "Sheep successfully cloned -- hello Dolly".to_owned());
    if let Some(c) = zone.iface::<dyn super::chat::Chat>() {
        c.send_any_message(
            zone,
            &[inv.sender],
            oss_proto::common::chat_type::ARENA,
            24,
            -1,
            &text,
        );
    }
}

fn c_serverkey(zone: &mut Zone, inv: &Invocation<'_>) {
    let key = zone
        .res
        .get::<crate::opensec::ServerPublicKey>()
        .map(|k| k.hex());
    let cipher = zone
        .players
        .get(inv.sender)
        .and_then(|p| p.cipher)
        .unwrap_or("none");
    let text = match key {
        Some(k) => format!("OpenSec server key: {k}"),
        None => "OpenSec is off on this server.".to_owned(),
    };
    message(zone, inv.sender, &text);
    message(zone, inv.sender, &format!("Your connection: {cipher}"));
}

fn c_version(zone: &mut Zone, inv: &Invocation<'_>) {
    message(
        zone,
        inv.sender,
        &format!("Open SubSpace server {}", env!("CARGO_PKG_VERSION")),
    );
}

/// The `playercmd` module.
pub struct PlayerCmdModule;

impl Module for PlayerCmdModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.add_command(
            me,
            "go",
            None,
            Some("Module: playercmd\nTargets: none\nArgs: [<arena name>]\nMoves you to the named arena, or a public one.\n"),
            c_go,
        );
        zone.add_command(
            me,
            "help",
            None,
            Some("Module: playercmd\nTargets: none\nArgs: <command name> | <setting name (section:key)>\nDisplays help on a command or config file setting. Use 'section:'\nto list known keys in that section. Use ':' to list known section\nnames.\n"),
            c_help,
        );
        zone.add_command(
            me,
            "version",
            None,
            Some("Module: playercmd\nTargets: none\nArgs: none\nShows the server version.\n"),
            c_version,
        );
        zone.add_command(me, "sheep", None, None, c_sheep);
        zone.add_command(
            me,
            "serverkey",
            None,
            Some(
                "Module: playercmd
Targets: none
Args: none
Shows the server's OpenSec public key, for pinning, and your connection's encryption.
",
            ),
            c_serverkey,
        );
        Ok(())
    }
}
