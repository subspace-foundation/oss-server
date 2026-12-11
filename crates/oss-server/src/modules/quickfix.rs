//! `quickfix`: `?quickfix` / `?getsettings` and the settings-change packet
//! (ASSS `core/quickfix.c`).
//!
//! `?quickfix [<limiting text>]` sends the player a `server.set` file (S2C
//! `0x10`) listing the arena's settings that `cfghelp` describes as arena
//! settings, one `section:key:value:min:max:help` line each, ended by CR LF.
//! A key whose section or name contains the limiting text (ignoring case)
//! is listed; without it all are. ASSS's `All` section stands for each ship's
//! section in turn. Continuum shows the file as its settings editor, and
//! oss-client's editor reads the same file. Changes come back as C2S `0x1D`:
//! NUL-terminated `section:key:value` strings, each set permanently on the
//! arena's config, unless an earlier `__pragma:perm:0` made the following
//! ones temporary. Both need the `changesettings` capability.
//!
//! Differences from ASSS:
//!
//! - the file is sent from memory, not written to `tmp/` first, so ASSS's
//!   "can't create temporary file" error can't happen;
//! - `__pragma:flush:1` does nothing: oss-server writes a permanent setting
//!   to disk when it is set, so nothing waits to be flushed;
//! - the note written above a permanent setting is `set by <name> with
//!   ?quickfix at <unix seconds>`, as `?set` writes it here, where ASSS
//!   writes the local date.

use crate::commands::Invocation;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::Owner;
use crate::zone::Zone;

use oss_proto::Packet;
use oss_proto::c2s::{self, SettingChange};

use super::capman::Capabilities;
use super::cfghelp::{CfgHelp, SectionHelp};
use super::chat::message;

/// The capability both need (ASSS `CAP_CHANGESETTINGS`).
pub const CAP_CHANGESETTINGS: &str = "changesettings";

const NOT_AUTHORIZED: &str = "You are not authorized to view or change settings in this arena.";

const SHIP_SECTIONS: [&str; 8] = [
    "Warbird",
    "Javelin",
    "Spider",
    "Leviathan",
    "Terrier",
    "Weasel",
    "Lancaster",
    "Shark",
];

const QUICKFIX_HELP: &str = "Module: quickfix\nTargets: none\nArgs: <limiting text>\nLets you quickly change arena settings. This will display some list of\nsettings with their current values and allow you to change them. The\nargument to this command can be used to limit the list of settings\ndisplayed. (With no arguments, equivalent to ?getsettings in subgame.)\n";

/// ASSS's `delimcpy`: up to `len - 1` characters of `s` before `delim` (the
/// rest up to it are skipped), and what follows the delimiter, or None if
/// there's none.
fn delimcpy(s: &str, len: usize, delim: char) -> (String, Option<&str>) {
    let (head, rest) = match s.find(delim) {
        Some(i) => (&s[..i], Some(&s[i + delim.len_utf8()..])),
        None => (s, None),
    };
    (head.chars().take(len - 1).collect(), rest)
}

fn contains_ignore_case(hay: &str, needle: &str) -> bool {
    hay.to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

/// ASSS's `try_section`: the lines for `sh`'s arena keys, read from section
/// `secname` of the arena's config.
fn try_section(
    out: &mut String,
    limit: Option<&str>,
    sh: &SectionHelp,
    cfg: &crate::config::ConfigFile,
    secname: &str,
) {
    let secgood = limit.is_none_or(|l| contains_ignore_case(secname, l));
    for kh in &sh.keys {
        let keygood = limit.is_none_or(|l| contains_ignore_case(kh.name, l));
        if (secgood || keygood) && kh.loc == "Arena" {
            let val = cfg.get(secname, kh.name).unwrap_or("<unset>");
            let (min, max) = match kh.range {
                Some(r) => {
                    let (min, max) = delimcpy(r, 16, '-');
                    (min, max.unwrap_or(""))
                }
                None => (String::new(), ""),
            };
            out.push_str(&format!(
                "{secname}:{}:{val}:{min}:{max}:{}\r\n",
                kh.name, kh.help
            ));
        }
    }
}

/// The `server.set` text for an arena's config, limited by `limit`.
pub fn server_set(
    help: &dyn CfgHelp,
    cfg: &crate::config::ConfigFile,
    limit: Option<&str>,
) -> String {
    let mut out = String::new();
    for sh in help.sections() {
        if sh.name == "All" {
            for ship in SHIP_SECTIONS {
                try_section(&mut out, limit, sh, cfg, ship);
            }
        } else {
            try_section(&mut out, limit, sh, cfg, sh.name);
        }
    }
    out
}

fn may_change(zone: &mut Zone, p: PlayerId) -> bool {
    zone.iface::<dyn Capabilities>()
        .is_some_and(|c| c.has_capability(zone, p, CAP_CHANGESETTINGS))
}

fn c_quickfix(zone: &mut Zone, inv: &Invocation<'_>) {
    if !may_change(zone, inv.sender) {
        message(zone, inv.sender, NOT_AUTHORIZED);
        return;
    }
    let Some(arena) = zone.players.get(inv.sender).and_then(|p| p.arena) else {
        return;
    };
    let Some(cfg) = zone.arenas.get(arena).map(|a| a.cfg.clone()) else {
        return;
    };
    let Some(help) = zone.iface::<dyn CfgHelp>() else {
        return;
    };
    let limit = (!inv.params.is_empty()).then_some(inv.params);
    let text = server_set(help.as_ref(), &cfg, limit);
    if text.is_empty() {
        message(zone, inv.sender, "No settings matched your query.");
        return;
    }
    message(zone, inv.sender, "Sending settings...");
    let data = crate::config::to_latin1(&text);
    super::filetrans::send_bytes(zone, inv.sender, &data, "server.set");
}

/// C's `atoi`.
fn atoi(s: &str) -> i64 {
    let s = s.trim_start();
    let (neg, s) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let v = s.bytes().take_while(u8::is_ascii_digit).fold(0i64, |v, d| {
        v.saturating_mul(10).saturating_add(i64::from(d - b'0'))
    });
    if neg { -v } else { v }
}

fn set_by(zone: &Zone, p: PlayerId) -> String {
    let name = zone
        .players
        .get(p)
        .map(|x| x.name.clone())
        .unwrap_or_default();
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("set by {name} with ?quickfix at {unix}")
}

/// ASSS's `p_settingchange` (C2S `0x1D`).
fn on_setting_change(zone: &mut Zone, p: PlayerId, pkt: &[u8]) {
    let Some(arena) = zone.players.get(p).and_then(|x| x.arena) else {
        return;
    };
    if !may_change(zone, p) {
        message(zone, p, NOT_AUTHORIZED);
        return;
    }
    let Ok(change) = SettingChange::decode(pkt) else {
        return;
    };
    let info = set_by(zone, p);
    let mut permanent = true;
    for entry in &change.entries {
        let entry = crate::config::latin1(entry);
        let bad = || {
            tracing::warn!(target: "quickfix", pid = p.0, "malicious: badly formatted setting change");
        };
        let (sec, Some(rest)) = delimcpy(&entry, 64, ':') else {
            bad();
            return;
        };
        let (key, Some(value)) = delimcpy(rest, 64, ':') else {
            bad();
            return;
        };
        if sec == "__pragma" {
            if key == "perm" {
                // __pragma:perm:0 makes the following changes temporary
                permanent = atoi(value) != 0;
            }
            // __pragma:flush: permanent settings are already on disk
            continue;
        }
        let Some(old) = zone.arenas.get(arena).map(|a| a.cfg.clone()) else {
            return;
        };
        let name = zone
            .players
            .get(p)
            .map(|x| x.name.clone())
            .unwrap_or_default();
        tracing::info!(target: "quickfix", player = %name, "setting {sec}:{key} = {value}");
        let new = zone
            .cfg
            .set(&old, &sec, &key, value, Some(&info), permanent);
        super::arenaman::config_updated(zone, &old, &new);
    }
}

/// The `quickfix` module.
pub struct QuickfixModule;

impl Module for QuickfixModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        for needs in ["cfghelp", "capman"] {
            let present = match needs {
                "cfghelp" => zone.iface::<dyn CfgHelp>().is_some(),
                _ => zone.iface::<dyn Capabilities>().is_some(),
            };
            if !present {
                return Err(ModuleError::Missing {
                    module: "quickfix".into(),
                    needs: needs.into(),
                });
            }
        }
        zone.on_packet(me, c2s::kind::SETTING_CHANGE, on_setting_change);
        zone.add_command(me, "quickfix", None, Some(QUICKFIX_HELP), c_quickfix);
        zone.add_command(me, "getsettings", None, Some(QUICKFIX_HELP), c_quickfix);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delimcpy_is_cs() {
        assert_eq!(delimcpy("a:b:c", 64, ':'), ("a".into(), Some("b:c")));
        assert_eq!(delimcpy("abc", 64, ':'), ("abc".into(), None));
        assert_eq!(delimcpy("abcdef:x", 4, ':'), ("abc".into(), Some("x")));
        assert_eq!(delimcpy("0-255", 16, '-'), ("0".into(), Some("255")));
        assert_eq!(delimcpy("-1-5", 16, '-'), (String::new(), Some("1-5")));
    }

    #[test]
    fn atoi_is_cs() {
        assert_eq!(atoi("0"), 0);
        assert_eq!(atoi(" 1"), 1);
        assert_eq!(atoi("-2x"), -2);
        assert_eq!(atoi("x"), 0);
    }
}
