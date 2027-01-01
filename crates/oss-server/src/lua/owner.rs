//! What an arena's owner scripts share when the zone runs them (zone-link's
//! owner scripts, oss-server#312): one per-second budget, one saved-data
//! store, overruns counted by the host, and the shedding that stops owner
//! scripts first when the zone can't keep up. The host
//! ([`super::host`]) loads, stops and calls the scripts; this module holds
//! the bookkeeping, which touches nothing of the zone, and the writer that
//! keeps their `scripts.json` off the game thread ([`write_later`]).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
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

/// What an arena's owner scripts must have cost in the last second, in
/// instructions or in wall-clock time, for the zone to stop them when it
/// can't keep up: a tenth of their budget. Scripts that cost less are not
/// what holds the zone up, and a stall alone never fails them.
pub const SHED_MIN_INSTRUCTIONS: u64 = INSTRUCTIONS_PER_SECOND / 10;
/// See [`SHED_MIN_INSTRUCTIONS`].
pub const SHED_MIN_WALL: Duration = Duration::from_millis(20);

/// How many game ticks the zone may lose in any one second ([`PACE_WINDOW`]
/// ticks), while owner scripts run, before it stops the owner scripts of
/// the arena that cost the most (each failed). The zone's tick is 10 ms, so
/// this is the game running 100 ms late in a second: a zone at nine tenths
/// of its speed or less, or one that stalls for 100 ms at once.
pub const SHED_TICKS: u64 = 10;

/// The ticks [`SHED_TICKS`] counts lost ticks over: one second.
pub const PACE_WINDOW: u64 = 100;

/// The limits one owner script is loaded under: the zone's own for a
/// module, with [`MEMORY`] as its memory cap, no per-second budget of its
/// own, since its arena's scripts share one ([`Second`]), and its load held
/// to a call's time, not the longer time a module's load has.
pub fn limits(zone: Limits) -> Limits {
    Limits {
        memory: MEMORY,
        instructions_per_second: None,
        wall_per_second: None,
        load_time: None,
        ..zone
    }
}

/// An arena's saved data as its scripts share it: one store, at most `max`
/// bytes (every key and value added up), kept in the arena's
/// `scripts.json`.
#[derive(Debug, Default)]
pub struct Store {
    data: BTreeMap<String, String>,
    /// The bytes `data` holds, kept as it changes.
    bytes: u64,
    /// `ScriptStoreMaxBytes`.
    pub max: u64,
    /// Set when `data` changed since it was last written.
    pub dirty: bool,
}

fn entry_bytes(key: &str, value: &str) -> u64 {
    (key.len() + value.len()) as u64
}

impl Store {
    /// A store holding `data`, at most `max` bytes.
    pub fn new(data: BTreeMap<String, String>, max: u64) -> Self {
        let mut s = Self {
            max,
            ..Self::default()
        };
        s.replace(data);
        s
    }

    /// The data, by key.
    pub fn data(&self) -> &BTreeMap<String, String> {
        &self.data
    }

    /// The value of `key`.
    pub fn get(&self, key: &str) -> Option<&String> {
        self.data.get(key)
    }

    /// The store holds `data` now, as read again from its file: not a
    /// change of its own to write.
    pub fn replace(&mut self, data: BTreeMap<String, String>) {
        self.bytes = data.iter().map(|(k, v)| entry_bytes(k, v)).sum();
        self.data = data;
        self.dirty = false;
    }

    /// The bytes the store holds.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Sets `key` to `value`, or removes it for `None`: `false`, changing
    /// nothing, when that grows the store past its `max`. A change that
    /// doesn't grow it is always made, so scripts can clean up a store that
    /// is over a `max` lowered since.
    pub fn set(&mut self, key: String, value: Option<String>) -> bool {
        let old = self.data.get(&key).map_or(0, |v| entry_bytes(&key, v));
        let new = value.as_ref().map_or(0, |v| entry_bytes(&key, v));
        let after = self.bytes.saturating_sub(old).saturating_add(new);
        if new > old && after > self.max {
            return false;
        }
        match value {
            Some(v) => self.data.insert(key, v),
            None => self.data.remove(&key),
        };
        self.bytes = after;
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
    /// What the second before `second` cost, when the count went on into
    /// `second` from it.
    before: (u64, Duration),
}

impl Second {
    /// Counts a call of `script` at `now_ms` that cost `instructions` and
    /// `wall`. When it takes the arena's scripts over either budget for the
    /// first time in that second, returns every script that ran in it: each
    /// has an overrun. A call that ran no instruction (an event the script
    /// has no handler for) is not the script running. A new second starts
    /// the count again.
    pub fn count(
        &mut self,
        now_ms: u64,
        script: &str,
        instructions: u64,
        wall: Duration,
    ) -> Option<Vec<String>> {
        let second = now_ms / 1000;
        if second > self.second {
            let before = if second == self.second + 1 {
                (self.instructions, self.wall)
            } else {
                (0, Duration::ZERO)
            };
            *self = Self {
                second,
                before,
                ..Self::default()
            };
        }
        if instructions == 0 {
            return None;
        }
        self.instructions += instructions;
        self.wall += wall;
        if !self.ran.contains(script) {
            self.ran.insert(script.to_owned());
        }
        if self.over
            || (self.instructions <= INSTRUCTIONS_PER_SECOND && self.wall <= WALL_PER_SECOND)
        {
            return None;
        }
        self.over = true;
        Some(self.ran.iter().cloned().collect())
    }

    /// The wall-clock time the arena's scripts took in the second of
    /// `now_ms` or the one before it, what shedding compares arenas by:
    /// nothing for a second longer ago.
    pub fn wall(&self, now_ms: u64) -> Duration {
        self.cost(now_ms).1
    }

    /// The instructions and wall-clock time the arena's scripts took in the
    /// second of `now_ms` or the one before it: nothing for a second
    /// longer ago.
    pub fn cost(&self, now_ms: u64) -> (u64, Duration) {
        let now = now_ms / 1000;
        if now == self.second {
            // this second, or the one before if it cost more
            let (i, w) = self.before;
            (self.instructions.max(i), self.wall.max(w))
        } else if now == self.second + 1 {
            (self.instructions, self.wall)
        } else {
            (0, Duration::ZERO)
        }
    }

    /// Whether the arena's scripts cost enough in the second of `now_ms`
    /// or the one before it to be stopped when the zone can't keep up.
    pub fn sheddable(&self, now_ms: u64) -> bool {
        let (i, w) = self.cost(now_ms);
        i >= SHED_MIN_INSTRUCTIONS || w >= SHED_MIN_WALL
    }
}

/// The overruns of an arena's scripts in the sandbox's window, of every
/// kind together (a call over its budget, memory or time, and a second
/// over the arena's budget): a script with [`OVERRUNS_TO_DISABLE`] of them
/// in [`OVERRUN_WINDOW_MS`] has failed, as the sandbox disables a module.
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

/// Whether the zone keeps up: the game ticks it lost lately.
#[derive(Debug, Default)]
pub struct Pace {
    last: Option<u64>,
    /// The ticks at which the host's tick came late, and how many it lost
    /// then, within the last [`PACE_WINDOW`] ticks.
    lost: VecDeque<(u64, u64)>,
}

impl Pace {
    /// The host's tick ran at zone tick `now`. `true` when the zone has now
    /// lost [`SHED_TICKS`] ticks in the last [`PACE_WINDOW`] (a tick that
    /// comes `n` ticks after the last has lost `n - 1`): the count starts
    /// again, so the next shed waits as long. A late timer runs again at
    /// the same tick to catch up, and that counts as nothing.
    pub fn tick(&mut self, now: u64) -> bool {
        if self.last.is_some_and(|l| now <= l) {
            return false;
        }
        let lost = self.last.map_or(0, |l| now - l - 1);
        self.last = Some(now);
        while self
            .lost
            .front()
            .is_some_and(|&(t, _)| now.saturating_sub(t) >= PACE_WINDOW)
        {
            self.lost.pop_front();
        }
        if lost == 0 {
            return false;
        }
        self.lost.push_back((now, lost));
        if self.lost.iter().map(|&(_, n)| n).sum::<u64>() < SHED_TICKS {
            return false;
        }
        self.lost.clear();
        true
    }
}

/// The writes of owner scripts' files waiting, and how the last went.
#[derive(Default)]
struct Writes {
    /// The newest owner scripts to write to each folder.
    queue: BTreeMap<PathBuf, crate::modules::zonelink::scripts::Scripts>,
    /// The folders being written now: by the writer's thread, or by a
    /// [`write_now`] on its own.
    busy: BTreeSet<PathBuf>,
    /// The folders whose last write failed, and why.
    failed: BTreeMap<PathBuf, String>,
    /// The writer's thread could not be started: writes are made on the
    /// thread that asks for them.
    no_thread: bool,
}

/// Takes `dir` out of the folders being written when dropped, a write that
/// panicked included, so nothing waits for it for ever; a write that
/// panicked is recorded as failed, so its changes are written again.
struct Busy<'a>(&'a Writer, PathBuf);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        let mut g = lock(self.0);
        g.busy.remove(&self.1);
        if std::thread::panicking() {
            g.failed
                .insert(self.1.clone(), "the write panicked".to_owned());
        }
        drop(g);
        self.0.1.notify_all();
    }
}

type Writer = Arc<(Mutex<Writes>, Condvar)>;

fn lock(w: &Writer) -> std::sync::MutexGuard<'_, Writes> {
    w.0.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The zone's writer of owner scripts' files: one thread, started at the
/// first write.
fn writer() -> &'static Writer {
    static WRITER: OnceLock<Writer> = OnceLock::new();
    WRITER.get_or_init(|| {
        let w: Writer = Arc::default();
        let run = w.clone();
        let started = std::thread::Builder::new()
            .name("owner-scripts".into())
            .spawn(move || write_loop(&run));
        if let Err(e) = started {
            tracing::error!(target: "lua", "can't start the owner scripts' writer: {e}");
            lock(&w).no_thread = true;
        }
        w
    })
}

/// Marks the writer's thread gone if it ends by a panic, so writes are
/// made on the thread that asks for them from then on.
struct Gone<'a>(&'a Writer);

impl Drop for Gone<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            lock(self.0).no_thread = true;
        }
    }
}

fn write_loop(w: &Writer) {
    let _gone = Gone(w);
    loop {
        // taken from the queue and marked busy at once, so a write is never
        // neither waiting nor under way; a folder being written now waits
        let (dir, scripts) = {
            let mut g = lock(w);
            loop {
                let free = g.queue.keys().find(|d| !g.busy.contains(*d)).cloned();
                if let Some(dir) = free
                    && let Some(scripts) = g.queue.remove(&dir)
                {
                    g.busy.insert(dir.clone());
                    break (dir, scripts);
                }
                g =
                    w.1.wait(g)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let busy = Busy(w, dir.clone());
        let result = crate::modules::arenaown::owner::write_scripts_in(&dir, &scripts);
        {
            let mut g = lock(w);
            match result {
                Ok(()) => {
                    g.failed.remove(&dir);
                }
                Err(e) => {
                    g.failed.insert(dir, e);
                }
            }
        }
        drop(busy);
    }
}

/// Writes `scripts` to `dir`'s `scripts.json` off the game thread, in place
/// of any write to it still waiting. If it fails, [`take_failed`] says so.
pub fn write_later(dir: PathBuf, scripts: crate::modules::zonelink::scripts::Scripts) {
    let w = writer();
    if lock(w).no_thread {
        // the failure is kept, for take_failed, as for the thread's writes
        let _ = write_now(&dir, Some(scripts));
        return;
    }
    lock(w).queue.insert(dir, scripts);
    w.1.notify_all();
}

/// Writes `dir`'s `scripts.json` now, on this thread, once no write to it
/// is under way: with `scripts`, or else with the write to it still
/// waiting, if any. After this the file holds the newest owner scripts
/// given for it, unless it returns an error. With nothing to write, the
/// error is the last write's, if it failed and [`take_failed`] has not
/// told it yet.
pub fn write_now(
    dir: &Path,
    scripts: Option<crate::modules::zonelink::scripts::Scripts>,
) -> Result<(), String> {
    let w = writer();
    let mut g = lock(w);
    while g.busy.contains(dir) {
        g =
            w.1.wait(g)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    let waiting = g.queue.remove(dir);
    let Some(scripts) = scripts.or(waiting) else {
        // nothing to write: the last write's failure, if it failed
        return match g.failed.get(dir) {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        };
    };
    g.busy.insert(dir.to_path_buf());
    drop(g);
    let busy = Busy(w, dir.to_path_buf());
    let result = crate::modules::arenaown::owner::write_scripts_in(dir, &scripts);
    {
        let mut g = lock(w);
        match &result {
            Ok(()) => {
                g.failed.remove(dir);
            }
            Err(e) => {
                g.failed.insert(dir.to_path_buf(), e.clone());
            }
        }
    }
    drop(busy);
    result
}

/// Whether a write of `dir`'s `scripts.json` waits or is under way.
pub fn pending(dir: &Path) -> bool {
    let g = lock(writer());
    g.queue.contains_key(dir) || g.busy.contains(dir)
}

/// How long the zone waits to write a folder's `scripts.json` in the
/// background again after `failures` writes of it in a row failed: a
/// second, doubled for each further failure, up to [`RETRY_MAX_MS`].
pub fn retry_delay_ms(failures: u32) -> u64 {
    let doubled = 1000u64 << failures.saturating_sub(1).min(6);
    doubled.min(RETRY_MAX_MS)
}

/// The longest wait between background writes of a folder whose writes
/// keep failing, and how often its failure is logged while they do.
pub const RETRY_MAX_MS: u64 = 60_000;

/// Why the last write of `dir`'s `scripts.json` failed, once: its owner
/// scripts are to be written again whole.
pub fn take_failed(dir: &Path) -> Option<String> {
    lock(writer()).failed.remove(dir)
}

/// Waits until no write of owner scripts waits or is under way. For tests
/// that read a `scripts.json` themselves.
#[doc(hidden)]
pub fn settle() {
    let w = writer();
    let mut g = lock(w);
    while !g.queue.is_empty() || !g.busy.is_empty() {
        g =
            w.1.wait(g)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        let mut s = Store::new(BTreeMap::new(), 10);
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
    fn a_store_over_a_lowered_max_may_still_shrink() {
        let data = BTreeMap::from([
            ("a".to_owned(), "12345".to_owned()),
            ("b".to_owned(), "12345".to_owned()),
        ]);
        let mut s = Store::new(data, 4);
        assert_eq!(s.bytes(), 12);
        assert!(!s.dirty, "as read, not changed");
        assert!(!s.set("c".into(), Some("1".into())), "growing");
        assert!(s.set("a".into(), Some("1".into())), "shrinking");
        assert!(s.set("b".into(), None), "a delete");
        assert_eq!(s.bytes(), 2);
        assert!(!s.set("a".into(), Some("12345".into())), "past max again");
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
        // a call that ran nothing is not running
        assert_eq!(s.count(2050, "idle", 0, ms), None);
        assert_eq!(
            s.count(2100, "c", 1, Duration::from_millis(300)),
            Some(vec!["c".to_owned()])
        );
        assert_eq!(s.wall(2900), Duration::from_millis(301));
        assert_eq!(s.wall(3500), Duration::from_millis(301));
        assert_eq!(s.wall(4000), Duration::ZERO, "long ago");
    }

    #[test]
    fn what_the_scripts_cost_covers_this_second_and_the_one_before() {
        let mut s = Second::default();
        let _ = s.count(500, "a", SHED_MIN_INSTRUCTIONS, Duration::ZERO);
        assert!(s.sheddable(900));
        // a call that ran nothing, in the next second, forgets nothing
        let _ = s.count(1100, "a", 0, Duration::ZERO);
        assert_eq!(s.cost(1100), (SHED_MIN_INSTRUCTIONS, Duration::ZERO));
        assert!(s.sheddable(1100));
        // the second after that holds only the one before
        assert!(!s.sheddable(2100));
        let _ = s.count(2100, "a", 1, Duration::ZERO);
        assert_eq!(s.cost(2100), (1, Duration::ZERO));
        // a second skipped forgets it
        let _ = s.count(4100, "a", 1, Duration::ZERO);
        assert_eq!(s.cost(4100), (1, Duration::ZERO));
        assert_eq!(s.cost(6100), (0, Duration::ZERO));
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
    fn the_zone_sheds_after_losing_ticks_in_a_second() {
        let mut p = Pace::default();
        let mut t = 100;
        assert!(!p.tick(t));
        // a slow tick, then one on time, over and over: a third of the
        // ticks lost, never two in a row
        for _ in 0..SHED_TICKS - 1 {
            t += 2;
            assert!(!p.tick(t));
            // the same tick again (a timer catching up) changes nothing
            assert!(!p.tick(t));
            t += 1;
            assert!(!p.tick(t));
        }
        t += 2;
        assert!(p.tick(t), "ten ticks lost within a second");
        // a shed starts the count again
        t += 2;
        assert!(!p.tick(t));
    }

    #[test]
    fn the_zone_sheds_at_one_long_stall() {
        let mut p = Pace::default();
        assert!(!p.tick(0));
        assert!(!p.tick(SHED_TICKS), "nine ticks lost");
        assert!(p.tick(2 * SHED_TICKS + 1), "and ten more at once");
    }

    #[test]
    fn ticks_lost_longer_ago_than_a_second_are_forgotten() {
        let mut p = Pace::default();
        let mut t = 0;
        assert!(!p.tick(t));
        // one tick lost every 20: five a second, never ten
        for _ in 0..50 {
            for _ in 0..19 {
                t += 1;
                assert!(!p.tick(t));
            }
            t += 2;
            assert!(!p.tick(t));
        }
    }

    #[test]
    fn a_write_now_replaces_one_waiting_and_a_failure_is_told_once() {
        let root = std::env::temp_dir().join(format!("owner-writes-{}", std::process::id()));
        let dir = root.join("a");
        std::fs::create_dir_all(&dir).expect("dir");
        let mut s = crate::modules::zonelink::scripts::Scripts::default();
        s.note(1, "game", "first");
        write_later(dir.clone(), s.clone());
        s.note(2, "game", "second");
        write_now(&dir, Some(s)).expect("write");
        settle();
        let kept = crate::modules::arenaown::owner::load_scripts(&dir).expect("read");
        assert_eq!(
            kept.log.len(),
            2,
            "the newest, never the older one after it"
        );
        assert_eq!(take_failed(&dir), None);
        // a folder that can't be made: a file stands where it would be
        let blocked = root.join("file");
        std::fs::write(&blocked, b"x").expect("file");
        let inside = blocked.join("b");
        write_later(
            inside.clone(),
            crate::modules::zonelink::scripts::Scripts::default(),
        );
        settle();
        // with nothing to write, a write now says the last one failed
        assert!(write_now(&inside, None).is_err());
        assert!(take_failed(&inside).is_some());
        assert_eq!(take_failed(&inside), None, "told once");
        assert!(!pending(&inside));
        assert_eq!(
            (1..=9).map(retry_delay_ms).collect::<Vec<_>>(),
            [1000, 2000, 4000, 8000, 16000, 32000, 60000, 60000, 60000]
        );
        assert_eq!(retry_delay_ms(u32::MAX), RETRY_MAX_MS);
        // with nothing given, waiting or failed, nothing is written
        assert!(write_now(&inside, None).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }
}
