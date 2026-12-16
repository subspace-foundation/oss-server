//! `?arenaowner <arena> <player>`: staff give an arena an owner in game
//! (oss-server#333, zone-link 0.20.1).
//!
//! For an arena with an owner's record it is the site's `transfer_arena`;
//! for one without (an arena from the zone's own configuration) it is
//! `adopt_arena`. Either goes through the same code as the site's op
//! ([`super::answer`]): the same checks, the record, one `transferred`
//! event in the public arena log, the owner groups worked out again, and
//! the event sent to every linked site.
//!
//! Typing it needs `cmd_arenaowner`, which the default configuration gives
//! sysops; the op itself needs `zonelink_arenas` in the player's global
//! group, as a site's does. Only a logged-in player may use it, since the
//! log names who did it.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::commands::Invocation;
use crate::modules::chat::message;
use crate::modules::zonelink::arenas::{self, State};
use crate::modules::zonelink::proto::Frame;
use crate::zone::Zone;

/// The command's help, in the form `?help` and command discovery read.
pub const HELP: &str = "Module: arenaown\nTargets: none\nArgs: <arena> <player>\n\
Gives an arena an owner: transfers an owned arena, or gives an arena from the zone's \
configuration its first owner. The owner gets arenaowner there.\n";

/// What `?arenaowner` was asked: (arena, player).
pub fn parse(params: &str) -> Result<(String, String), &'static str> {
    const HOW: &str = "Use ?arenaowner <arena> <player>.";
    let params = params.trim();
    let (arena, player) = params.split_once(char::is_whitespace).ok_or(HOW)?;
    let player = player.trim();
    if arena.is_empty() || player.is_empty() {
        return Err(HOW);
    }
    Ok((arena.to_owned(), player.to_owned()))
}

/// The op for `arena` (lower case): `transfer_arena` when it has a record
/// that is not declined, else `adopt_arena`.
pub fn op_for(book: &arenas::Book, arena: &str) -> &'static str {
    match book.records.get(arena) {
        Some(r) if r.state != State::Declined => "transfer_arena",
        _ => "adopt_arena",
    }
}

/// The reply, in words, to what the op answered.
pub fn reply_line(op: &str, arena: &str, to: &str, res: &Frame) -> String {
    let Frame::Res { ok, error, .. } = res else {
        return "The zone could not do that.".to_owned();
    };
    if let Some(e) = error {
        return match e.code.as_str() {
            "not_found" => format!("There is no arena called {arena}."),
            "forbidden" => "Only staff with zonelink_arenas may give arenas owners.".to_owned(),
            "name_refused" => format!(
                "{arena} can't have an owner: it is public or reserved, or its name isn't one \
                 players could ask for (rename its folder first)."
            ),
            "wrong_state" if op == "transfer_arena" => {
                format!(
                    "{arena} can't go to {to} now: it is waiting for a decision, or is theirs already."
                )
            }
            "unknown_player" => format!("{to} has never logged in to this zone."),
            "limit_reached" => format!("{to} owns as many arenas as they may."),
            "bad_request" => "Use ?arenaowner <arena> <player>.".to_owned(),
            _ => e.message.clone(),
        };
    }
    let owner = ok
        .as_ref()
        .and_then(|m| m.get("arena"))
        .and_then(|a| a.get("owner"))
        .and_then(Value::as_str)
        .unwrap_or(to);
    if op == "adopt_arena" {
        format!("{arena} now belongs to {owner}: its first owner.")
    } else {
        format!("{arena} now belongs to {owner}.")
    }
}

/// `?arenaowner`.
pub fn c_arenaowner(zone: &mut Zone, inv: &Invocation<'_>) {
    let reply = |zone: &mut Zone, text: &str| message(zone, inv.sender, text);
    let Some(by) = zone
        .players
        .get(inv.sender)
        .filter(|p| p.authenticated)
        .map(|p| p.name.clone())
    else {
        reply(zone, "Only a logged-in player can give arenas owners.");
        return;
    };
    let (arena, to) = match parse(inv.params) {
        Ok(a) => a,
        Err(how) => {
            reply(zone, how);
            return;
        }
    };
    let Some(state) = zone.res.get::<super::ArenaOwn>() else {
        return;
    };
    let name = arena.to_ascii_lowercase();
    let op = op_for(&state.book, &name);
    let mut args = Map::new();
    args.insert("name".into(), json!(arena));
    args.insert("to".into(), json!(to));
    // the command's own binding: the sender, as a site's binding names its player
    let bindings = BTreeMap::from([("cmd".to_owned(), by)]);
    let scopes = [arenas::SCOPE.to_owned()];
    let (res, events) = super::answer(zone, &bindings, &scopes, 0, "cmd", op, "cmd", &args);
    super::publish(zone, &events);
    let line = reply_line(op, &name, &to, &res);
    reply(zone, &line);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_arena_and_player() {
        assert_eq!(
            parse("duel  Nova Pilot "),
            Ok(("duel".into(), "Nova Pilot".into()))
        );
        assert!(parse("").is_err());
        assert!(parse("duel").is_err());
    }
}
