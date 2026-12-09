//! `streaks`: kills in a row, announced to the arena at set counts, with a
//! bonus paid into the `items` wallet.
//!
//! Attach it to an arena (`Modules:AttachModules`). It does nothing until
//! that arena sets `Thresholds`. Settings are read from the arena's
//! `[Streaks]` section at each kill, so a change applies at once:
//!
//! ```ini
//! [Streaks]
//! Thresholds = 5 10 15 25   ; kill counts that announce and pay; empty = off
//! Money = 50 100 150 250    ; the bonus at each threshold, in the same order
//! Exp = 5 10 15 25          ; (a missing entry is 0; negative takes away)
//! Repeat = 0                ; past the last threshold, again every this many
//! EndAnnounce = 0           ; announce who ends a streak of at least this many
//! MinPlayers = 2            ; players in ships needed for a kill to count
//! ```
//!
//! `Thresholds` may be in any order; entries that are not positive numbers
//! are ignored, and a repeated one counts once. The n-th `Money` and `Exp`
//! entries go with the n-th `Thresholds` entry; entries that are not numbers
//! count as 0.
//!
//! **Counting.** A kill adds one to the killer's streak when the victim is a
//! real player (not fake) on another frequency, and at least `MinPlayers`
//! real players are in ships in the arena. A streak ends, back to 0, when its
//! owner dies, leaves the arena or goes to spectator. Streaks are not stored:
//! a reconnect starts from 0.
//!
//! **Bonus.** Reaching a threshold announces "`<name>` is on a `<n>`-kill
//! streak!" to the arena and pays that threshold's bonus through
//! [`items::reward_wallets`]: one ledger row with reason `streak`, and for a
//! shop pack holder a `REWARD` (reason `kill`, text "`<n>`-kill streak")
//! before the `INVENTORY`. Past the last threshold, with `Repeat` set, every
//! `Repeat` kills more announce and pay the last threshold's bonus again. In
//! an arena where `items` does not run, streaks are announced and nothing is
//! paid.

use crate::arena::ArenaId;
use crate::module::{Module, ModuleError};
use crate::player::{ClientKind, PlayerId, PlayerStatus};
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

use oss_proto::ext::shop::reason;

use super::chat::Chat;
use super::core::{Action, PlayerAction};
use super::game::{KillAnnounced, ShipFreqChange};
use super::items::{self, Notice};

/// Default `Streaks:MinPlayers`.
pub const DEFAULT_MIN_PLAYERS: i32 = 2;

/// An arena's `[Streaks]` settings.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Settings {
    /// Kill counts that announce and pay, ascending, without repeats.
    pub thresholds: Vec<u32>,
    /// The money paid at each threshold, in the same order.
    pub money: Vec<i64>,
    /// The experience paid at each threshold, in the same order.
    pub exp: Vec<i64>,
    /// Past the last threshold, announce and pay again every this many kills
    /// (0: never).
    pub repeat: u32,
    /// Announce who ends a streak of at least this many kills (0: never).
    pub end_announce: u32,
    /// Real players in ships needed for a kill to count.
    pub min_players: i32,
}

/// The entries of a list setting, split on spaces and commas.
fn entries(v: &str) -> impl Iterator<Item = &str> {
    v.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
}

impl Settings {
    /// Reads the settings from `[Streaks]` values (`get` returns a key's raw
    /// value, if set).
    pub fn parse(get: impl Fn(&str) -> Option<String>) -> Self {
        let raw_thresholds = get("Thresholds").unwrap_or_default();
        // (position in the list, threshold): the n-th Money and Exp entries
        // go with the n-th Thresholds entry, even if that one is junk.
        let raw: Vec<(usize, u32)> = entries(&raw_thresholds)
            .enumerate()
            .filter_map(|(i, s)| s.parse::<u32>().ok().map(|n| (i, n)))
            .filter(|&(_, n)| n > 0)
            .collect();
        let bonus = |key: &str| -> Vec<i64> {
            let v = get(key).unwrap_or_default();
            entries(&v).map(|s| s.parse::<i64>().unwrap_or(0)).collect()
        };
        let (money, exp) = (bonus("Money"), bonus("Exp"));
        // Sort the thresholds, keeping each one's bonus with it.
        let mut rows: Vec<(u32, i64, i64)> = raw
            .iter()
            .map(|&(i, t)| {
                (
                    t,
                    money.get(i).copied().unwrap_or(0),
                    exp.get(i).copied().unwrap_or(0),
                )
            })
            .collect();
        rows.sort_by_key(|r| r.0);
        rows.dedup_by_key(|r| r.0);
        let num = |key: &str, default: i32| {
            get(key)
                .and_then(|v| v.trim().parse::<i32>().ok())
                .unwrap_or(default)
        };
        Self {
            thresholds: rows.iter().map(|r| r.0).collect(),
            money: rows.iter().map(|r| r.1).collect(),
            exp: rows.iter().map(|r| r.2).collect(),
            repeat: u32::try_from(num("Repeat", 0)).unwrap_or(0),
            end_announce: u32::try_from(num("EndAnnounce", 0)).unwrap_or(0),
            min_players: num("MinPlayers", DEFAULT_MIN_PLAYERS),
        }
    }

    /// Which threshold's bonus a streak of `count` kills reaches now, if any
    /// (its index): a threshold itself, or a repeat past the last one.
    pub fn reached(&self, count: u32) -> Option<usize> {
        if let Some(i) = self.thresholds.iter().position(|&t| t == count) {
            return Some(i);
        }
        let last = *self.thresholds.last()?;
        (self.repeat > 0 && count > last && (count - last).is_multiple_of(self.repeat))
            .then(|| self.thresholds.len() - 1)
    }
}

/// An arena's settings.
pub fn settings(zone: &Zone, arena: ArenaId) -> Settings {
    zone.arenas.get(arena).map_or_else(Settings::default, |a| {
        Settings::parse(|k| a.cfg.get("Streaks", k).map(str::to_owned))
    })
}

/// A player's current streak.
#[derive(Default)]
struct Streak(u32);

/// A player's current streak (0 if none).
pub fn streak(zone: &Zone, player: PlayerId) -> u32 {
    zone.players
        .get(player)
        .and_then(|p| p.ext.get::<Streak>())
        .map_or(0, |s| s.0)
}

fn set_streak(zone: &mut Zone, player: PlayerId, n: u32) {
    if let Some(p) = zone.players.get_mut(player) {
        if n == 0 {
            p.ext.remove::<Streak>();
        } else {
            p.ext.insert(Streak(n));
        }
    }
}

fn is_fake(zone: &Zone, p: PlayerId) -> bool {
    zone.players
        .get(p)
        .is_none_or(|p| p.kind == ClientKind::Fake)
}

fn name_of(zone: &Zone, p: PlayerId) -> String {
    zone.players
        .get(p)
        .map_or_else(|| "?".to_string(), |p| p.name.clone())
}

fn in_ships(zone: &Zone, arena: ArenaId) -> usize {
    zone.players
        .iter()
        .filter(|p| {
            p.status == PlayerStatus::Playing
                && p.arena == Some(arena)
                && !p.ship.is_spec()
                && p.kind != ClientKind::Fake
        })
        .count()
}

fn announce(zone: &mut Zone, arena: ArenaId, text: &str) {
    if let Some(c) = zone.iface::<dyn Chat>() {
        c.send_arena_message(zone, arena, text);
    }
}

fn on_kill(zone: &mut Zone, ev: &KillAnnounced) {
    let s = settings(zone, ev.arena);
    if s.thresholds.is_empty() {
        return;
    }
    // The victim's streak ends, whether or not the kill counts.
    let ended = streak(zone, ev.killed);
    set_streak(zone, ev.killed, 0);
    if s.end_announce > 0 && ended >= s.end_announce && ev.killer != ev.killed {
        let text = format!(
            "{} ended {}'s {ended}-kill streak.",
            name_of(zone, ev.killer),
            name_of(zone, ev.killed)
        );
        announce(zone, ev.arena, &text);
    }
    let freqs = (
        zone.players.get(ev.killer).map(|p| p.freq),
        zone.players.get(ev.killed).map(|p| p.freq),
    );
    let counts = ev.killer != ev.killed
        && !is_fake(zone, ev.killed)
        && !is_fake(zone, ev.killer)
        && matches!(freqs, (Some(k), Some(d)) if k != d)
        && i64::try_from(in_ships(zone, ev.arena)).unwrap_or(i64::MAX) >= i64::from(s.min_players);
    if !counts {
        return;
    }
    let n = streak(zone, ev.killer).saturating_add(1);
    set_streak(zone, ev.killer, n);
    let Some(i) = s.reached(n) else {
        return;
    };
    let text = format!("{} is on a {n}-kill streak!", name_of(zone, ev.killer));
    announce(zone, ev.arena, &text);
    let (money, exp) = (s.money[i], s.exp[i]);
    if (money != 0 || exp != 0) && items::runs_in(zone, ev.arena) {
        let notice = Notice::new(reason::KILL, format!("{n}-kill streak"));
        items::reward_wallets(zone, &[(ev.killer, money, exp)], "streak", &notice);
    }
}

fn on_action(zone: &mut Zone, ev: &PlayerAction) {
    if ev.action == Action::LeaveArena {
        set_streak(zone, ev.player, 0);
    }
}

fn on_ship_change(zone: &mut Zone, ev: &ShipFreqChange) {
    if ev.ship.is_spec() {
        set_streak(zone, ev.player, 0);
    }
}

/// The `streaks` module.
pub struct StreaksModule;

impl Module for StreaksModule {
    fn load(&self, _zone: &mut Zone, _me: Owner) -> Result<(), ModuleError> {
        Ok(())
    }

    fn attach(&self, zone: &mut Zone, me: Owner, arena: ArenaId) -> Result<(), ModuleError> {
        let scope = Scope::Arena(arena);
        zone.on::<KillAnnounced>(me, scope, on_kill);
        zone.on::<PlayerAction>(me, scope, on_action);
        zone.on::<ShipFreqChange>(me, scope, on_ship_change);
        Ok(())
    }

    fn detach(&self, zone: &mut Zone, _me: Owner, arena: ArenaId) {
        let here: Vec<PlayerId> = zone
            .players
            .iter()
            .filter(|p| p.arena == Some(arena))
            .map(|p| p.id)
            .collect();
        for p in here {
            set_streak(zone, p, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(pairs: &[(&str, &str)]) -> Settings {
        Settings::parse(|k| {
            pairs
                .iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| (*v).to_string())
        })
    }

    #[test]
    fn nothing_set_is_off() {
        let s = parse(&[]);
        assert!(s.thresholds.is_empty());
        assert_eq!(s.reached(5), None);
        assert_eq!(s.min_players, DEFAULT_MIN_PLAYERS);
    }

    #[test]
    fn thresholds_are_sorted_with_their_bonuses_and_junk_is_ignored() {
        let s = parse(&[
            ("Thresholds", "10, 5 junk 0 -3 25 5"),
            ("Money", "100 50 x 250"),
            ("Exp", "1"),
        ]);
        // By position: 10 -> (100, 1), 5 -> (50, 0), 25 (the sixth entry)
        // has no Money entry; the second 5 is dropped.
        assert_eq!(s.thresholds, vec![5, 10, 25]);
        assert_eq!(s.money, vec![50, 100, 0]);
        assert_eq!(s.exp, vec![0, 1, 0]);
    }

    #[test]
    fn short_bonus_lists_pay_zero_for_the_rest() {
        let s = parse(&[("Thresholds", "3 6 9"), ("Money", "30")]);
        assert_eq!(s.money, vec![30, 0, 0]);
        assert_eq!(s.exp, vec![0, 0, 0]);
    }

    #[test]
    fn repeats_follow_the_last_threshold() {
        let s = parse(&[("Thresholds", "3 5"), ("Repeat", "4")]);
        let hits: Vec<(u32, usize)> = (1..=14)
            .filter_map(|n| s.reached(n).map(|i| (n, i)))
            .collect();
        assert_eq!(hits, vec![(3, 0), (5, 1), (9, 1), (13, 1)]);
        let s = parse(&[("Thresholds", "3 5"), ("Repeat", "-2")]);
        assert_eq!(s.repeat, 0);
        assert_eq!(s.reached(9), None);
    }
}
