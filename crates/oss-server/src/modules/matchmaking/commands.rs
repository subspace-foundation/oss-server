//! The chat commands: how classic clients, and anyone without the pack, use
//! matchmaking. Each runs the same function a pack's request does.

use super::board;
use super::group::{self, GroupOp};
use super::queue::{self, say, st};
use super::{MatchId, Outcome, lifecycle};
use crate::commands::Invocation;
use crate::modules::capman::Capabilities;
use crate::registry::Owner;
use crate::zone::Zone;

fn reply(zone: &mut Zone, inv: &Invocation<'_>, out: Outcome) {
    if !out.message.is_empty() {
        say(zone, inv.sender, &out.message);
    }
}

fn arena_name(zone: &Zone, inv: &Invocation<'_>) -> Option<String> {
    inv.arena
        .and_then(|a| zone.arenas.get(a))
        .map(|a| a.name.clone())
}

fn c_next(zone: &mut Zone, inv: &Invocation<'_>) {
    let args = inv.params.trim();
    if args.is_empty() {
        // the queue played in this arena, as SubspaceServer's ?next does
        let here = arena_name(zone, inv).unwrap_or_default();
        let q = st(zone)
            .queues
            .iter()
            .find(|q| q.arena.eq_ignore_ascii_case(&here))
            .map(|q| q.name.clone());
        match q {
            Some(q) => {
                let out = queue::join(zone, inv.sender, &q);
                reply(zone, inv, out);
            }
            None => {
                let list: Vec<String> = st(zone).queues.iter().map(|q| q.name.clone()).collect();
                let text = if list.is_empty() {
                    "This zone has no matchmaking queues.".to_owned()
                } else {
                    format!(
                        "Usage: ?next <queue>[,<queue>...]. Queues: {}.",
                        list.join(", ")
                    )
                };
                say(zone, inv.sender, &text);
            }
        }
        return;
    }
    for name in args.split([',', ' ']).filter(|n| !n.is_empty()) {
        let out = queue::join(zone, inv.sender, name);
        reply(zone, inv, out);
    }
}

fn c_cancel(zone: &mut Zone, inv: &Invocation<'_>) {
    let args = inv.params.trim();
    let out = queue::leave(zone, inv.sender, (!args.is_empty()).then_some(args));
    reply(zone, inv, out);
}

fn c_group(zone: &mut Zone, inv: &Invocation<'_>) {
    let mut words = inv.params.split_whitespace();
    let verb = words.next().unwrap_or("").to_ascii_lowercase();
    let rest = words.collect::<Vec<_>>().join(" ");
    let op = match verb.as_str() {
        "invite" => GroupOp::Invite,
        "accept" => GroupOp::Accept,
        "decline" => GroupOp::Decline,
        "leave" => GroupOp::Leave,
        "disband" => GroupOp::Disband,
        "" => {
            let v = group::view(zone, inv.sender);
            let mut text = if v.members.is_empty() {
                "You aren't in a group.".to_owned()
            } else {
                format!("Your group: {} (leader first).", v.members.join(", "))
            };
            if let Some(from) = v.invite_from {
                text.push_str(&format!(" Invite waiting from {from}."));
            }
            say(zone, inv.sender, &text);
            return;
        }
        _ => {
            say(
                zone,
                inv.sender,
                "Usage: ?group [invite <name> | accept <name> | decline <name> | leave | disband]",
            );
            return;
        }
    };
    if matches!(op, GroupOp::Invite | GroupOp::Accept | GroupOp::Decline) && rest.is_empty() {
        say(zone, inv.sender, &format!("Usage: ?group {verb} <name>"));
        return;
    }
    let out = group::op(zone, inv.sender, op, &rest);
    reply(zone, inv, out);
}

fn c_ready(zone: &mut Zone, inv: &Invocation<'_>) {
    let arg = inv.params.trim().to_ascii_lowercase();
    let want = match arg.as_str() {
        "" => {
            // a toggle, as typed: ready unless already ready
            let id = lifecycle::match_of(zone, inv.sender);
            let ready = id
                .and_then(|id| lifecycle::view(zone, id))
                .and_then(|v| {
                    let name = zone
                        .players
                        .get(inv.sender)
                        .map(|p| p.name.clone())
                        .unwrap_or_default();
                    v.teams
                        .iter()
                        .flat_map(|t| t.slots.iter())
                        .find(|s| s.name.eq_ignore_ascii_case(&name))
                        .map(|s| s.ready)
                })
                .unwrap_or(false);
            !ready
        }
        "on" | "yes" | "1" => true,
        "off" | "no" | "0" => false,
        _ => {
            say(zone, inv.sender, "Usage: ?ready [on|off]");
            return;
        }
    };
    let out = lifecycle::set_ready(zone, inv.sender, want);
    reply(zone, inv, out);
}

fn c_return(zone: &mut Zone, inv: &Invocation<'_>) {
    let out = lifecycle::ret(zone, inv.sender);
    reply(zone, inv, out);
}

fn c_sub(zone: &mut Zone, inv: &Invocation<'_>) {
    let only: Option<MatchId> = inv.params.trim().parse().ok();
    let out = lifecycle::sub(zone, inv.sender, only);
    reply(zone, inv, out);
}

fn c_requestsub(zone: &mut Zone, inv: &Invocation<'_>) {
    let out = lifecycle::request_sub(zone, inv.sender);
    reply(zone, inv, out);
}

fn c_duelstats(zone: &mut Zone, inv: &Invocation<'_>) {
    let asked = inv.params.trim();
    let name = if asked.is_empty() {
        zone.players
            .get(inv.sender)
            .map(|p| p.name.clone())
            .unwrap_or_default()
    } else {
        asked.to_owned()
    };
    let text = match super::ratings(zone).duel_stats(zone, &name) {
        Some(d) => duel_stats_text(&d),
        None => format!("{name} has played no rated duels."),
    };
    say(zone, inv.sender, &text);
}

/// Wins-losses, with draws when there are any: `12-5` or `12-5-2`.
fn record(d: &super::DuelStats) -> String {
    if d.draws > 0 {
        format!("{}-{}-{}", d.wins, d.losses, d.draws)
    } else {
        format!("{}-{}", d.wins, d.losses)
    }
}

fn rating_text(d: &super::DuelStats) -> String {
    match d.rating {
        Some(r) => format!("rating {r}"),
        None => format!(
            "rating shown after {} more rated duel{}",
            d.placement_left,
            if d.placement_left == 1 { "" } else { "s" }
        ),
    }
}

/// The line each player gets after a rated duel: `Duel: rating 1520
/// (+14), 12-5`.
pub(crate) fn duel_line(d: &super::DuelStats, change: i16) -> String {
    let rating = match d.rating {
        Some(r) => format!("rating {r} ({change:+})"),
        None => rating_text(d),
    };
    format!("Duel: {rating}, {}", record(d))
}

/// `?duelstats`.
pub(crate) fn duel_stats_text(d: &super::DuelStats) -> String {
    let rating = match d.rating {
        Some(r) => format!("rating {r} +/-{}", d.uncertainty),
        None => rating_text(d),
    };
    let best = d
        .best_rating
        .map_or(String::new(), |b| format!(" (best {b})"));
    format!(
        "{}: {} rated duel{}, {}, {} kills, {} deaths; {rating}{best}; streak {} (best {}).",
        d.name,
        d.played,
        if d.played == 1 { "" } else { "s" },
        record(d),
        d.kills,
        d.deaths,
        d.streak,
        d.best_streak
    )
}

fn c_mm(zone: &mut Zone, inv: &Invocation<'_>) {
    let admin = zone
        .iface::<dyn Capabilities>()
        .is_some_and(|c| c.has_capability(zone, inv.sender, super::CAP_ADMIN));
    let params = inv.params.trim();
    let (first, rest) = params
        .split_once(char::is_whitespace)
        .map_or((params, ""), |(a, b)| (a, b.trim()));
    // the leaderboard and ranks are for everyone
    if first.eq_ignore_ascii_case("top") {
        board::top(zone, inv.sender, rest);
        return;
    }
    if first.eq_ignore_ascii_case("rating") {
        board::rating(zone, inv.sender, rest, admin);
        return;
    }
    if !admin {
        say(
            zone,
            inv.sender,
            "Usage: ?mm top <group> [page] | rating [name] [group]. The rest of ?mm is for matchmaking staff (the matchmaking_admin capability).",
        );
        return;
    }
    let mut words = rest.split_whitespace();
    match (!first.is_empty())
        .then(|| first.to_ascii_lowercase())
        .as_deref()
    {
        Some("queues") | None => {
            let lines: Vec<String> = {
                let s = st(zone);
                s.queues
                    .iter()
                    .zip(&s.waiting)
                    .enumerate()
                    .map(|(i, (q, w))| {
                        let playing = s.matches.values().filter(|m| m.queue_index() == i).count();
                        format!(
                            "{}: {}x{} in {}, mode {}, {} searching, {} match(es)",
                            q.name,
                            q.teams,
                            q.size,
                            q.arena,
                            q.mode,
                            w.iter().map(|e| e.players.len()).sum::<usize>(),
                            playing
                        )
                    })
                    .collect()
            };
            if lines.is_empty() {
                say(zone, inv.sender, "No matchmaking queues are configured.");
            }
            for l in lines {
                say(zone, inv.sender, &l);
            }
        }
        Some("cancel") => match words.next().and_then(|w| w.parse::<MatchId>().ok()) {
            Some(id) if lifecycle::cancel(zone, id) => {
                say(zone, inv.sender, &format!("Match {id} cancelled."));
            }
            Some(id) => say(zone, inv.sender, &format!("No match {id}.")),
            None => say(zone, inv.sender, "Usage: ?mm cancel <match>"),
        },
        Some(other) => match super::mm_command(zone, other) {
            Some(f) => f(zone, inv.sender, rest),
            None => {
                let mut usage = vec![
                    "queues".to_owned(),
                    "cancel <match>".to_owned(),
                    "top <group> [page]".to_owned(),
                    "rating [name] [group]".to_owned(),
                ];
                for (name, args) in super::mm_usages(zone) {
                    usage.push(if args.is_empty() {
                        name
                    } else {
                        format!("{name} {args}")
                    });
                }
                let text = format!("Usage: ?mm [{}]", usage.join(" | "));
                say(zone, inv.sender, &text);
            }
        },
    }
}

/// A command's handler.
type Handler = fn(&mut Zone, &Invocation<'_>);

pub(crate) fn install(zone: &mut Zone, me: Owner) {
    let help = |args: &str, what: &str| {
        format!("Module: matchmaking\nTargets: none\nArgs: {args}\n{what}\n")
    };
    let cmds: [(&str, String, Handler); 9] = [
        (
            "next",
            help(
                "[<queue>[,<queue>...]]",
                "Searches for a match in the queues named, or in this arena's queue.",
            ),
            c_next,
        ),
        (
            "cancel",
            help(
                "[<queue>]",
                "Stops searching, in one queue or in all of them.",
            ),
            c_cancel,
        ),
        (
            "group",
            help(
                "[invite <name> | accept <name> | decline <name> | leave | disband]",
                "Manages a premade group, which searches and plays as one team.",
            ),
            c_group,
        ),
        (
            "ready",
            help(
                "[on|off]",
                "Says you are ready in your match's ready check.",
            ),
            c_ready,
        ),
        (
            "return",
            help("none", "Takes your slot back after lagging out of a match."),
            c_return,
        ),
        (
            "sub",
            help("[<match>]", "Takes an open slot in a match in this arena."),
            c_sub,
        ),
        (
            "requestsub",
            help("none", "Opens your slot in your match for a substitute."),
            c_requestsub,
        ),
        (
            "duelstats",
            help(
                "[<name>]",
                "Shows a player's rated duel record, or yours: duels, wins, losses, draws, kills, deaths, rating and streak.",
            ),
            c_duelstats,
        ),
        (
            "mm",
            help(
                "[top <group> [page] | rating [name] [group] | queues | cancel <match>]",
                "Everyone: a rating group's leaderboard this season, or a player's rating and rank. Staff: also the queues and matches, or cancels a match.",
            ),
            c_mm,
        ),
    ];
    for (name, text, f) in cmds {
        zone.add_command(me, name, None, Some(&text), f);
    }
}
