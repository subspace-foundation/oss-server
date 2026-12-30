//! What an arena's owner scripts share when the zone runs them (zone-link's
//! owner scripts, oss-server#312): one per-second budget, one saved-data
//! store, overruns counted by the host, and the shedding that stops owner
//! scripts first when the zone can't keep up. The host
//! ([`super::host`]) loads, stops and calls the scripts; this module holds
//! the bookkeeping, which touches nothing of the zone.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use oss_sandbox::{Limits, OVERRUN_WINDOW_MS, OVERRUNS_TO_DISABLE};

use crate::modules::zonelink::scripts::MAX_SCRIPTS;

/// The memory cap of one owner script: twice one script's cap (the
/// sandbox's), shared out between the most scripts an arena keeps, so an
/// arena's scripts together never hold more than twice one script's cap,
/// however many run and whenever they start. Each still has more than the
/// 1 MiB the sandbox must let a script hold.
pub const MEMORY: usize = 2 * (8 << 20) / MAX_SCRIPTS;

const _: () = assert!(MEMORY >= 1 << 20, "each owner script may hold 1 MiB");

/// Instructions an arena's scripts may run together in one second of host
/// time: one script's budget (the sandbox's).
pub const INSTRUCTIONS_PER_SECOND: u64 = 1_000_000;

/// The wall-clock backstop for an arena's scripts together in one second of
/// host time: one script's (the sandbox's).
pub const WALL_PER_SECOND: Duration = Duration::from_millis(200);

/// How many game ticks in a row the zone may fall behind, while owner
/// scripts run, before it stops the owner scripts of the arena that cost
/// the most (each failed). The zone's tick is 10 ms, so this is 100 ms of
/// the game running late.
pub const SHED_TICKS: u32 = 10;

/// The limits one owner script is loaded under: the zone's own for a
/// module, with [`MEMORY`] as its memory cap and no per-second budget of
/// its own, since its arena's scripts share one ([`Second`]).
pub fn limits(zone: Limits) -> Limits {
    Limits {
        memory: MEMORY,
        instructions_per_second: None,
        wall_per_second: None,
        ..zone
    }
}

/// An arena's saved data as its scripts share it: one store, at most `max`
/// bytes (every key and value added up), kept in the arena's
/// `scripts.json`.
#[derive(Debug, Default)]
pub struct Store {
    pub data: BTreeMap<String, String>,
    /// `ScriptStoreMaxBytes`.
    pub max: u64,
    /// Set when `data` changed since it was last written.
    pub dirty: bool,
}

impl Store {
    /// The bytes the store holds.
    pub fn bytes(&self) -> u64 {
        self.data
            .iter()
            .map(|(k, v)| (k.len() + v.len()) as u64)
            .sum()
    }

    /// Sets `key` to `value`, or removes it for `None`: `false`, changing
    /// nothing, when the store would go over its `max`.
    pub fn set(&mut self, key: String, value: Option<String>) -> bool {
        let old = self
            .data
            .get(&key)
            .map_or(0, |v| (key.len() + v.len()) as u64);
        let new = value.as_ref().map_or(0, |v| (key.len() + v.len()) as u64);
        if self.bytes() - old + new > self.max {
            return false;
        }
        match value {
            Some(v) => self.data.insert(key, v),
            None => self.data.remove(&key),
        };
        self.dirty = true;
        true
    }
}

/// One second of an arena's scripts' work, and which of them ran in it.
#[derive(Debug, Default)]
pub struct Second {
    second: u64,
    instructions: u64,
    wall: Duration,
    ran: BTreeSet<String>,
    over: bool,
}

impl Second {
    /// Counts a call of `script` at `now_ms` that cost `instructions` and
    /// `wall`. When it takes the arena's scripts over either budget for the
    /// first time in that second, returns every script that ran in it: each
    /// has an overrun. A new second starts the count again.
    pub fn count(
        &mut self,
        now_ms: u64,
        script: &str,
        instructions: u64,
        wall: Duration,
    ) -> Option<Vec<String>> {
        let second = now_ms / 1000;
        if second > self.second {
            *self = Self {
                second,
                ..Self::default()
            };
        }
        self.instructions += instructions;
        self.wall += wall;
        self.ran.insert(script.to_owned());
        if self.over
            || (self.instructions <= INSTRUCTIONS_PER_SECOND && self.wall <= WALL_PER_SECOND)
        {
            return None;
        }
        self.over = true;
        Some(self.ran.iter().cloned().collect())
    }

    /// The wall-clock time the arena's scripts took in the second counted
    /// last: what shedding compares arenas by.
    pub fn wall(&self) -> Duration {
        self.wall
    }
}

/// The overruns of an arena's scripts in the sandbox's window: a script
/// with [`OVERRUNS_TO_DISABLE`] of them in [`OVERRUN_WINDOW_MS`] has
/// failed, as the sandbox disables a module.
#[derive(Debug, Default)]
pub struct Overruns(BTreeMap<String, VecDeque<u64>>);

impl Overruns {
    /// Records an overrun of `script` at `now_ms`: `true` when that makes
    /// it fail.
    pub fn record(&mut self, script: &str, now_ms: u64) -> bool {
        let list = self.0.entry(script.to_owned()).or_default();
        while list
            .front()
            .is_some_and(|&t| now_ms.saturating_sub(t) >= OVERRUN_WINDOW_MS)
        {
            list.pop_front();
        }
        list.push_back(now_ms);
        list.len() >= OVERRUNS_TO_DISABLE
    }

    /// `script` starts again with a clean record.
    pub fn forget(&mut self, script: &str) {
        self.0.remove(script);
    }
}

/// Whether the zone keeps up: the game ticks it fell behind in a row.
#[derive(Debug, Default)]
pub struct Pace {
    last: Option<u64>,
    behind: u32,
}

impl Pace {
    /// The host's tick ran at zone tick `now`. `true` when the zone has now
    /// fallen behind in [`SHED_TICKS`] ticks in a row (a tick that skips one
    /// or more is one the zone fell behind in): the count starts again, so
    /// the next shed waits as long. A late timer runs again at the same
    /// tick to catch up, and that counts as nothing.
    pub fn tick(&mut self, now: u64) -> bool {
        if self.last.is_some_and(|l| now <= l) {
            return false;
        }
        let behind = self.last.is_some_and(|l| now > l + 1);
        self.last = Some(now);
        if !behind {
            self.behind = 0;
            return false;
        }
        self.behind += 1;
        if self.behind < SHED_TICKS {
            return false;
        }
        self.behind = 0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eight_scripts_hold_no_more_than_twice_one_script() {
        assert_eq!(MEMORY * MAX_SCRIPTS, 2 * Limits::default().memory);
        let l = limits(Limits::default());
        assert_eq!(l.memory, MEMORY);
        assert_eq!(l.instructions_per_second, None);
        assert_eq!(l.wall_per_second, None);
        assert_eq!(
            (INSTRUCTIONS_PER_SECOND, Some(WALL_PER_SECOND)),
            (
                Limits::default().instructions_per_second.unwrap_or(0),
                Limits::default().wall_per_second
            )
        );
    }

    #[test]
    fn the_store_refuses_a_set_over_its_size() {
        let mut s = Store {
            max: 10,
            ..Store::default()
        };
        assert!(s.set("ab".into(), Some("cdef".into())));
        assert_eq!(s.bytes(), 6);
        assert!(!s.set("gh".into(), Some("ijk".into())));
        assert_eq!(s.bytes(), 6);
        // replacing a value counts the old one out
        assert!(s.set("ab".into(), Some("cdefghij".into())));
        assert!(s.set("ab".into(), None));
        assert_eq!(s.bytes(), 0);
        assert!(s.dirty);
    }

    #[test]
    fn going_over_the_second_is_an_overrun_of_every_script_that_ran_once() {
        let mut s = Second::default();
        let ms = Duration::from_millis(1);
        assert_eq!(s.count(1000, "game", 600_000, ms), None);
        assert_eq!(
            s.count(1500, "b", 500_000, ms),
            Some(vec!["b".to_owned(), "game".to_owned()])
        );
        // only once in a second
        assert_eq!(s.count(1600, "c", 900_000, ms), None);
        // a new second starts again
        assert_eq!(s.count(2000, "c", 900_000, ms), None);
        assert_eq!(
            s.count(2100, "c", 1, Duration::from_millis(300)),
            Some(vec!["c".to_owned()])
        );
    }

    #[test]
    fn three_overruns_in_the_window_fail_a_script() {
        let mut o = Overruns::default();
        assert!(!o.record("game", 0));
        assert!(!o.record("game", 1000));
        // the first has left the window
        assert!(!o.record("game", OVERRUN_WINDOW_MS + 500));
        assert!(o.record("game", OVERRUN_WINDOW_MS + 600));
        o.forget("game");
        assert!(!o.record("game", OVERRUN_WINDOW_MS + 700));
    }

    #[test]
    fn the_zone_sheds_after_ticks_behind_in_a_row() {
        let mut p = Pace::default();
        let mut t = 100;
        assert!(!p.tick(t));
        for _ in 0..SHED_TICKS - 1 {
            t += 2;
            assert!(!p.tick(t));
        }
        // the same tick again (a timer catching up) changes nothing
        assert!(!p.tick(t));
        // a tick on time starts the count again
        t += 1;
        assert!(!p.tick(t));
        for _ in 0..SHED_TICKS - 1 {
            t += 3;
            assert!(!p.tick(t));
        }
        t += 3;
        assert!(p.tick(t));
        // and so does a shed
        t += 3;
        assert!(!p.tick(t));
    }
}
