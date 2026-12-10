//! The built-in `team_versus` game mode, for 1v1 up to 4v4 (any number of
//! teams the queue makes).
//!
//! - **Lives:** every player starts with the queue's `Lives` (`[Queue.<name>]
//!   Lives`, default 3; 0 for no limit). Each death in the match costs one.
//!   A player with none left is out: they are put in spectator, and taking a
//!   ship again puts them straight back there.
//! - **Score:** a kill of an enemy in the match scores a point for the
//!   killer's team. A team kill scores nothing but still costs a life. Kills
//!   from or of players outside the match don't count.
//! - **Last team standing:** when only one team has a player with lives
//!   left, it wins (`decided`, rated).
//! - **Time limit:** if the queue's time limit runs out first, the team with
//!   the highest score wins (`time_limit`, rated). Level scores at the top
//!   are a draw, which isn't rated.
//! - **Substitutes** take over the lives left in the slot they fill.
//!
//! With `Lives = 0` and no time limit, no one is put out and time never runs
//! out, so such a match ends only by a forfeit (or staff).
//!
//! The mode reports through the interface every mode uses:
//! [`lifecycle::set_score`], [`lifecycle::set_lives`] and
//! [`lifecycle::finish`].

use std::collections::HashMap;
use std::sync::Arc;

use super::lifecycle;
use super::{EndReason, MatchId, MatchInfo, Mode};
use crate::modules::arenaman;
use crate::modules::game::{Kill, ShipFreqChange, set_ship_and_freq};
use crate::player::{PlayerId, Ship};
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

/// The mode's name, as a queue's `Mode` gives it.
pub const NAME: &str = "team_versus";
/// Lives each player starts with when the queue doesn't say.
pub const DEFAULT_LIVES: u8 = 3;

/// One match as the mode keeps it. Players are keyed by their lowercased
/// name, which a substitute takes over.
#[derive(Debug, Clone, Default)]
struct Game {
    /// Each player's team frequency.
    team: HashMap<String, u16>,
    /// Lives left; `None` for no limit.
    lives: HashMap<String, Option<u8>>,
    /// Each team's score, in team order.
    scores: Vec<(u16, u16)>,
    /// The lives each player started with.
    start: Option<u8>,
}

impl Game {
    /// The teams with a player who still has lives.
    fn standing(&self) -> Vec<u16> {
        let mut out: Vec<u16> = Vec::new();
        for &(freq, _) in &self.scores {
            let alive = self
                .team
                .iter()
                .any(|(n, &f)| f == freq && self.lives.get(n).copied().flatten() != Some(0));
            if alive {
                out.push(freq);
            }
        }
        out
    }

    /// The single highest score's team, if no other team has as many.
    fn leader(&self) -> Option<u16> {
        let best = self.scores.iter().map(|&(_, s)| s).max()?;
        let mut top = self.scores.iter().filter(|&&(_, s)| s == best);
        let first = top.next()?;
        top.next().is_none().then_some(first.0)
    }
}

#[derive(Default)]
struct Games(HashMap<MatchId, Game>);

fn games(zone: &mut Zone) -> &mut HashMap<MatchId, Game> {
    &mut zone.res.get_or_default::<Games>().0
}

fn key(name: &str) -> String {
    name.to_ascii_lowercase()
}

fn name_of(zone: &Zone, p: PlayerId) -> Option<String> {
    zone.players.get(p).map(|x| key(&x.name))
}

/// The queue's `Lives`: `None` for no limit.
fn start_lives(zone: &Zone, queue: &str) -> Option<u8> {
    let v = zone
        .cfg
        .global()
        .get_int(&format!("Queue.{queue}"), "Lives", i32::from(DEFAULT_LIVES));
    match v {
        0 => None,
        1..=254 => Some(v as u8),
        _ => {
            tracing::warn!(target: "matchmaking", queue, lives = v, "Lives must be 0-254; using {DEFAULT_LIVES}");
            Some(DEFAULT_LIVES)
        }
    }
}

fn to_spec(zone: &mut Zone, p: PlayerId) {
    let freq = zone
        .players
        .get(p)
        .and_then(|x| x.arena)
        .and_then(|a| zone.arenas.get(a))
        .map(arenaman::spec_freq);
    if let Some(f) = freq {
        set_ship_and_freq(zone, p, Ship::SPEC, f);
    }
}

fn tell(zone: &mut Zone, p: PlayerId, text: &str) {
    crate::modules::chat::message(zone, p, text);
}

fn on_kill(zone: &mut Zone, ev: &Kill) {
    let Some(id) = lifecycle::match_of(zone, ev.killed) else {
        return;
    };
    if lifecycle::match_of(zone, ev.killer) != Some(id) {
        return;
    }
    let (Some(killer), Some(killed)) = (name_of(zone, ev.killer), name_of(zone, ev.killed)) else {
        return;
    };
    let Some(g) = games(zone).get_mut(&id) else {
        return;
    };
    let (Some(&kt), Some(&dt)) = (g.team.get(&killer), g.team.get(&killed)) else {
        return;
    };
    if g.lives.get(&killed).copied().flatten() == Some(0) {
        return;
    }
    let mut score = None;
    if kt != dt
        && let Some(e) = g.scores.iter_mut().find(|(f, _)| *f == kt)
    {
        e.1 = e.1.saturating_add(1);
        score = Some((kt, e.1));
    }
    let left = g.lives.get(&killed).copied().flatten().map(|l| l - 1);
    g.lives.insert(killed, left);
    let standing = g.standing();
    if let Some((freq, s)) = score {
        lifecycle::set_score(zone, id, freq, s);
    }
    if left.is_some() {
        lifecycle::set_lives(zone, id, ev.killed, left);
    }
    if left == Some(0) {
        tell(
            zone,
            ev.killed,
            "You're out of lives: watch the rest from spectator.",
        );
        to_spec(zone, ev.killed);
        if let [winner] = standing[..] {
            lifecycle::finish(zone, id, Some(winner), EndReason::Decided);
        }
    }
}

/// An out player who takes a ship again is put back in spectator.
fn on_ship(zone: &mut Zone, ev: &ShipFreqChange) {
    if ev.ship.is_spec() {
        return;
    }
    let Some(id) = lifecycle::match_of(zone, ev.player) else {
        return;
    };
    let Some(name) = name_of(zone, ev.player) else {
        return;
    };
    let out = games(zone)
        .get(&id)
        .is_some_and(|g| g.lives.get(&name).copied().flatten() == Some(0));
    if out {
        tell(zone, ev.player, "You're out of lives until the match ends.");
        to_spec(zone, ev.player);
    }
}

struct TeamVersus;

impl Mode for TeamVersus {
    fn start(&self, zone: &mut Zone, m: &MatchInfo) {
        let lives = start_lives(zone, &m.queue);
        let mut g = Game {
            start: lives,
            ..Game::default()
        };
        let mut players = Vec::new();
        for t in &m.teams {
            g.scores.push((t.freq, 0));
            for &p in &t.players {
                if let Some(n) = name_of(zone, p) {
                    g.team.insert(n.clone(), t.freq);
                    g.lives.insert(n, lives);
                    players.push(p);
                }
            }
        }
        games(zone).insert(m.id, g);
        for t in &m.teams {
            lifecycle::set_score(zone, m.id, t.freq, 0);
        }
        for p in players {
            lifecycle::set_lives(zone, m.id, p, lives);
        }
    }

    fn subbed(&self, zone: &mut Zone, id: MatchId, freq: u16, replaced: &str, player: PlayerId) {
        let Some(name) = name_of(zone, player) else {
            return;
        };
        let Some(g) = games(zone).get_mut(&id) else {
            return;
        };
        let old = key(replaced);
        g.team.remove(&old);
        // the lives left in the slot; a slot the mode didn't know starts full
        let lives = g.lives.remove(&old).unwrap_or(g.start);
        g.team.insert(name.clone(), freq);
        g.lives.insert(name, lives);
        lifecycle::set_lives(zone, id, player, lives);
    }

    fn time_up(&self, zone: &mut Zone, id: MatchId) {
        let leader = games(zone).get(&id).and_then(Game::leader);
        if let Some(w) = leader {
            lifecycle::finish(zone, id, Some(w), EndReason::TimeLimit);
        }
        // level at the top: the module ends it as a draw that isn't rated
    }

    fn decided(&self, zone: &mut Zone, id: MatchId) -> bool {
        games(zone)
            .get(&id)
            .is_some_and(|g| g.standing().len() <= 1)
    }

    fn ended(&self, zone: &mut Zone, id: MatchId) {
        games(zone).remove(&id);
    }
}

/// Registers the mode and its event handlers.
pub(crate) fn install(zone: &mut Zone, me: Owner) {
    super::register_mode(zone, NAME, Arc::new(TeamVersus));
    zone.on::<Kill>(me, Scope::Global, on_kill);
    zone.on::<ShipFreqChange>(me, Scope::Global, on_ship);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game(scores: &[(u16, u16)], players: &[(&str, u16, Option<u8>)]) -> Game {
        Game {
            team: players.iter().map(|&(n, f, _)| (n.into(), f)).collect(),
            lives: players.iter().map(|&(n, _, l)| (n.into(), l)).collect(),
            scores: scores.to_vec(),
            start: None,
        }
    }

    #[test]
    fn the_leader_needs_a_score_no_one_else_has() {
        assert_eq!(game(&[(100, 3), (101, 1)], &[]).leader(), Some(100));
        assert_eq!(game(&[(100, 2), (101, 2)], &[]).leader(), None);
        assert_eq!(
            game(&[(100, 2), (101, 2), (102, 5)], &[]).leader(),
            Some(102)
        );
    }

    #[test]
    fn a_team_stands_while_one_player_has_lives() {
        let g = game(
            &[(100, 0), (101, 0)],
            &[
                ("a", 100, Some(0)),
                ("b", 100, Some(1)),
                ("c", 101, Some(0)),
                ("d", 101, Some(0)),
            ],
        );
        assert_eq!(g.standing(), vec![100]);
        let unlimited = game(&[(100, 0), (101, 0)], &[("a", 100, None), ("c", 101, None)]);
        assert_eq!(unlimited.standing(), vec![100, 101]);
    }
}
