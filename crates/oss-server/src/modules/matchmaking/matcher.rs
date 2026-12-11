//! How teams are picked, and the ratings they are picked by.
//!
//! [`RatingMatcher`], installed when the module loads, takes the
//! longest-waiting entries (solo players and groups) that fill every team,
//! then splits them into teams so the gap between the strongest and weakest
//! team's average rating is as small as it can be, keeping each group on
//! one team. It makes the match only if that gap is within the allowed gap,
//! which widens with the oldest entry's wait. Its estimate of the wait is
//! the average of the last [`RECENT_WAITS`] waits in the queue, and none
//! until there is one. [`FirstCome`] ignores ratings.
//!
//! [`StoredRatings`], installed with it, are OpenSkill ratings
//! (`oss_mm::rating`), updated when a rated match ends and kept in the
//! matchmaking store (`oss_mm::store`, normally `data/matchmaking.db`).
//! The store is read once at start; after that the game loop works from
//! memory and hands every write to the store's own thread, a match and its
//! players' ratings as one batch (one transaction). A write that finds the
//! store's queue full is kept and handed over again each second; at most
//! [`MAX_PENDING`] are kept, and past that the oldest is dropped, with a
//! warning at most once a minute. Loading the module again hands the old
//! load's writes to the store before reading it.
//!
//! - **Displayed rating:** 500-based, at least 100, shown once a player has
//!   played [`PLACEMENT_MATCHES`] matches in the season. A player with none
//!   to show counts as 500 when teams are balanced.
//! - **Decay:** a player's uncertainty grows with the time since their last
//!   rated match, which lowers the displayed rating; the mean stays.
//! - **Seasons:** off unless a rating group is listed in `MonthlySeasons`,
//!   which starts a new season each month (UTC). Staff start one by hand
//!   with `?mm season new <group>`. A new season keeps each player's mean,
//!   raises their uncertainty and restarts their placement.
//! - **Substitutes:** each slot counts once in its team's strength, as the
//!   time-weighted mix of the players who held it: a player who played a
//!   share `s` of the match counts as `s` of their mean and `s` of their
//!   variance, so their change is scaled by `s` ([`update`]). A player who
//!   played under 1% of it keeps their rating.
//!
//! Settings, in `[Matchmaking]`:
//!
//! | Key | Default | Meaning |
//! |---|---|---|
//! | `Database` | `data/matchmaking.db` | The store, relative to the zone. |
//! | `RatingGap` | `100` | The largest gap in average displayed rating between teams, at first. |
//! | `RatingGapPerSecond` | `2` | How much the allowed gap widens for each second the oldest entry has waited. |
//! | `MonthlySeasons` | (none) | Rating groups that start a new season each month. |
//!
//! Staff commands (with the `matchmaking_admin` capability):
//! `?mm rating <name> [group]` shows a player's rating; `?mm season new
//! <group>` starts a new season.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use oss_mm::rating::{self, Model, PLACEMENT_MATCHES, Rating, Seasons};
use oss_mm::store::{
    DuelStats as StoredDuel, Failure, Hold, MatchPlayer, MatchRecord, MemoryStore, PlayerRating,
    Refused, Snapshot, SqliteStore, Store, Write, Writer,
};

use super::queue::{say, st};
use super::{DuelStats, EndReason, MatchResult, Matcher, RatingChange, Ratings, Waiting};
use crate::player::PlayerId;
use crate::registry::Owner;
use crate::time::{TICKS_PER_SECOND, Ticks};
use crate::zone::Zone;

/// How many recent waits the estimate averages.
pub const RECENT_WAITS: usize = 10;

/// [`split`] searches at most this many steps; past that, the best found
/// so far is used.
const SEARCH_STEPS: usize = 100_000;

/// The steps [`RatingMatcher`] may search in one tick, across every pick
/// of every queue: about a millisecond.
pub const TICK_STEPS: usize = 20_000;

/// Each queue's share of [`TICK_STEPS`], whatever order the queues are
/// picked in, so a queue that never matches can't keep the rest from
/// matching. A pick that finds its queue's share spent makes no match this
/// tick and is tried again on the next.
pub const QUEUE_STEPS: usize = TICK_STEPS / super::queue::MAX_QUEUES;

/// The rating a player with none to show counts as.
const UNRATED: f64 = rating::DISPLAY_BASE;

/// A player who played less than this share of a match keeps their rating.
pub const MIN_SHARE: f64 = 0.01;

/// Writes kept while the store's queue is full, at most; past that the
/// oldest is dropped, with a warning.
pub const MAX_PENDING: usize = 100_000;

/// Seconds between warnings that the store is behind.
const WARN_EVERY: u64 = 60;

/// Seconds of holds read at start: the window leaving holds escalate in.
pub(crate) const HOLD_WINDOW: u64 = 24 * 3600;

// ---- the matchers ----------------------------------------------------------

/// Picks the longest-waiting entries that fill every team, split to
/// minimise the rating gap, within a gap that widens with waiting.
pub struct RatingMatcher {
    /// The largest gap in average displayed rating between the strongest
    /// and weakest team, before anyone has waited.
    pub gap: f64,
    /// How much the allowed gap widens each second the oldest entry waits.
    pub gap_per_second: f64,
    waits: Mutex<HashMap<String, VecDeque<u32>>>,
    /// The tick, and the search steps each queue (lowercase) used in it.
    used: Mutex<(Ticks, HashMap<String, usize>)>,
    /// Each queue's (lowercase) search of its leading candidates, carried
    /// over from tick to tick until those candidates change or match.
    paused: Mutex<HashMap<String, Paused>>,
}

/// A queue's search, kept between ticks.
struct Paused {
    /// The candidates it splits, exactly: each entry's start, players and
    /// rating sum. A search is resumed only for the same candidates, so it
    /// never pairs an entry that has left.
    of: Vec<(Ticks, Vec<PlayerId>, u64)>,
    search: Search,
}

impl RatingMatcher {
    /// A matcher with these gaps.
    pub fn new(gap: f64, gap_per_second: f64) -> Self {
        Self {
            gap,
            gap_per_second,
            waits: Mutex::default(),
            used: Mutex::new((Ticks(u64::MAX), HashMap::new())),
            paused: Mutex::default(),
        }
    }

    /// Search steps used in tick `now` so far, by every queue.
    pub fn steps_used(&self, now: Ticks) -> usize {
        let used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        if used.0 == now {
            used.1.values().sum()
        } else {
            0
        }
    }
}

impl Default for RatingMatcher {
    fn default() -> Self {
        Self::new(100.0, 2.0)
    }
}

fn wait_secs(now: Ticks, since: Ticks) -> u64 {
    now.0.saturating_sub(since.0) / TICKS_PER_SECOND
}

impl Matcher for RatingMatcher {
    fn pick(
        &self,
        now: Ticks,
        queue: &str,
        teams: usize,
        size: usize,
        waiting: &[Waiting],
        ratings: &[Vec<Option<u16>>],
    ) -> Option<Vec<Vec<usize>>> {
        if teams == 0 || size == 0 {
            return None;
        }
        let need = teams * size;
        let mut order: Vec<usize> = (0..waiting.len()).collect();
        order.sort_by_key(|&i| waiting[i].since);
        let entry = |i: usize| {
            let sum: f64 = (0..waiting[i].players.len())
                .map(|k| {
                    ratings
                        .get(i)
                        .and_then(|r| r.get(k).copied().flatten())
                        .map_or(UNRATED, f64::from)
                })
                .sum();
            (waiting[i].players.len(), sum)
        };
        // this queue's share of this tick's search budget, shared by its
        // picks in it, and never past the whole budget
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        if used.0 != now {
            *used = (now, HashMap::new());
        }
        let total: usize = used.1.values().sum();
        let key = queue.to_ascii_lowercase();
        let mine = used.1.get(&key).copied().unwrap_or(0);
        let mut budget = QUEUE_STEPS
            .saturating_sub(mine)
            .min(TICK_STEPS.saturating_sub(total));
        let start = budget;
        let mut paused = self.paused.lock().unwrap_or_else(|e| e.into_inner());
        let mut carried = paused.remove(&key);
        let result = (|| {
            // the longest-waiting entries that fill every team exactly
            let mut cands: Vec<usize> = Vec::new();
            let mut total = 0;
            for &i in &order {
                let n = waiting[i].players.len();
                if n == 0 || n > size || total + n > need {
                    continue;
                }
                cands.push(i);
                total += n;
                if total == need {
                    let es: Vec<(usize, f64)> = cands.iter().map(|&i| entry(i)).collect();
                    let of: Vec<(Ticks, Vec<PlayerId>, u64)> = cands
                        .iter()
                        .zip(&es)
                        .map(|(&i, e)| {
                            (waiting[i].since, waiting[i].players.clone(), e.1.to_bits())
                        })
                        .collect();
                    // the same candidates as last tick: go on from there
                    let mut search = match carried.take() {
                        Some(p) if p.of == of => p.search,
                        _ => Search::new(es, teams, size),
                    };
                    let exhausted = search.run(&mut budget);
                    if search.best.is_some() || exhausted {
                        let best = search.best.clone();
                        paused.insert(key.clone(), Paused { of, search });
                        // out of steps before any split: try again next tick
                        return best.map(|b| (cands, b));
                    }
                    // these sizes can't fill the teams: try the next entry
                    cands.pop();
                    total -= n;
                }
            }
            None
        })();
        *used.1.entry(key.clone()).or_default() += start - budget;
        drop(used);
        let (cands, (assign, gap)) = result?;
        let oldest = cands.iter().map(|&i| waiting[i].since).min()?;
        let allowed = self.gap + self.gap_per_second * wait_secs(now, oldest) as f64;
        if gap > allowed + 1e-9 {
            return None;
        }
        // matched: these candidates are leaving the queue
        paused.remove(&key);
        drop(paused);
        let mut waits = self.waits.lock().unwrap_or_else(|e| e.into_inner());
        let recent = waits.entry(queue.to_ascii_lowercase()).or_default();
        for &i in &cands {
            recent.push_back(wait_secs(now, waiting[i].since).min(u64::from(u32::MAX)) as u32);
            while recent.len() > RECENT_WAITS {
                recent.pop_front();
            }
        }
        let mut out = vec![Vec::new(); teams];
        for (k, &t) in assign.iter().enumerate() {
            out[t].push(cands[k]);
        }
        Some(out)
    }

    fn estimate(
        &self,
        _now: Ticks,
        queue: &str,
        _teams: usize,
        _size: usize,
        _waiting: &[Waiting],
    ) -> Option<u32> {
        let waits = self.waits.lock().unwrap_or_else(|e| e.into_inner());
        let recent = waits.get(&queue.to_ascii_lowercase())?;
        if recent.is_empty() {
            return None;
        }
        let sum: u64 = recent.iter().map(|&w| u64::from(w)).sum();
        Some((sum as f64 / recent.len() as f64).round() as u32)
    }
}

/// The best split of `entries` (each a size and a rating sum) into `teams`
/// teams of exactly `size` players, keeping each entry whole: each entry's
/// team, and the gap between the highest and lowest team average. `None`
/// when the sizes can't fill the teams.
pub fn split(entries: &[(usize, f64)], teams: usize, size: usize) -> Option<(Vec<usize>, f64)> {
    let mut budget = SEARCH_STEPS;
    let mut s = Search::new(entries.to_vec(), teams, size);
    s.run(&mut budget);
    s.best
}

/// A search for the best split, depth first, that can stop when its steps
/// run out and go on later from where it stopped: its stack is data, not
/// calls. One step is one node visited.
struct Search {
    entries: Vec<(usize, f64)>,
    /// Entries in the order they are placed: largest first, as they
    /// constrain the most.
    order: Vec<usize>,
    size: usize,
    fill: Vec<usize>,
    sums: Vec<f64>,
    assign: Vec<usize>,
    best: Option<(Vec<usize>, f64)>,
    /// One frame per entry placed so far.
    stack: Vec<Frame>,
    /// Whether the next step visits a new node (at depth `stack.len()`).
    enter: bool,
    /// Whether every split has been tried, or a gap of 0 found.
    finished: bool,
}

/// The teams one entry may go in, in the order tried.
struct Frame {
    teams: Vec<usize>,
    next: usize,
    tried_empty: bool,
    /// The team it is in now, while the search is below it.
    placed: Option<usize>,
}

impl Search {
    fn new(entries: Vec<(usize, f64)>, teams: usize, size: usize) -> Self {
        let possible = teams > 0 && entries.iter().map(|e| e.0).sum::<usize>() == teams * size;
        let mut order: Vec<usize> = (0..entries.len()).collect();
        order.sort_by(|&a, &b| {
            entries[b]
                .0
                .cmp(&entries[a].0)
                .then(entries[b].1.total_cmp(&entries[a].1))
        });
        Self {
            assign: vec![0; entries.len()],
            entries,
            order,
            size,
            fill: vec![0; teams],
            sums: vec![0.0; teams],
            best: None,
            stack: Vec::new(),
            enter: possible,
            finished: !possible,
        }
    }

    /// Searches on, spending at most `budget` steps. Whether it stopped
    /// for want of steps (`false` when it has finished).
    fn run(&mut self, budget: &mut usize) -> bool {
        while !self.finished {
            if self.enter {
                if *budget == 0 {
                    return true;
                }
                *budget -= 1;
                self.enter = false;
                if self.stack.len() == self.order.len() {
                    self.leaf();
                    continue;
                }
                // teams with the lowest sum first, so a good split comes early
                let mut teams: Vec<usize> = (0..self.fill.len()).collect();
                teams.sort_by(|&a, &b| self.sums[a].total_cmp(&self.sums[b]));
                self.stack.push(Frame {
                    teams,
                    next: 0,
                    tried_empty: false,
                    placed: None,
                });
            }
            let k = self.stack.len() - 1;
            let (n, sum) = self.entries[self.order[k]];
            let f = &mut self.stack[k];
            if let Some(t) = f.placed.take() {
                self.fill[t] -= n;
                self.sums[t] -= sum;
            }
            let mut chosen = None;
            while f.next < f.teams.len() {
                let t = f.teams[f.next];
                f.next += 1;
                if self.fill[t] + n > self.size {
                    continue;
                }
                if self.fill[t] == 0 {
                    // empty teams are alike: try one
                    if f.tried_empty {
                        continue;
                    }
                    f.tried_empty = true;
                }
                chosen = Some(t);
                break;
            }
            match chosen {
                Some(t) => {
                    f.placed = Some(t);
                    self.fill[t] += n;
                    self.sums[t] += sum;
                    self.assign[self.order[k]] = t;
                    self.enter = true;
                }
                None => {
                    self.stack.pop();
                    if self.stack.is_empty() {
                        self.finished = true;
                    }
                }
            }
        }
        false
    }

    /// Every entry is placed: keep the split if it is the best yet.
    fn leaf(&mut self) {
        let hi = self.sums.iter().copied().fold(f64::MIN, f64::max);
        let lo = self.sums.iter().copied().fold(f64::MAX, f64::min);
        let gap = (hi - lo) / self.size as f64;
        if self.best.as_ref().is_none_or(|(_, g)| gap < *g) {
            self.best = Some((self.assign.clone(), gap));
        }
        if gap == 0.0 {
            self.finished = true;
        }
        if self.stack.is_empty() {
            self.finished = true;
        }
    }
}

/// First come, first served: entries in the order they started searching,
/// each on the first team it fits, skipping one that fits nowhere.
pub struct FirstCome;

impl Matcher for FirstCome {
    fn pick(
        &self,
        _now: Ticks,
        _queue: &str,
        teams: usize,
        size: usize,
        waiting: &[Waiting],
        _ratings: &[Vec<Option<u16>>],
    ) -> Option<Vec<Vec<usize>>> {
        if teams == 0 || size == 0 {
            return None;
        }
        let mut order: Vec<usize> = (0..waiting.len()).collect();
        order.sort_by_key(|&i| waiting[i].since);
        let mut picked: Vec<Vec<usize>> = vec![Vec::new(); teams];
        let mut filled = vec![0usize; teams];
        for i in order {
            let n = waiting[i].players.len();
            if let Some(t) = (0..teams).find(|&t| filled[t] + n <= size) {
                picked[t].push(i);
                filled[t] += n;
                if filled.iter().all(|&f| f == size) {
                    return Some(picked);
                }
            }
        }
        None
    }
}

// ---- the ratings and the store ---------------------------------------------

/// What matchmaking keeps, in memory, with the store's writer: a zone
/// resource.
pub(crate) struct Book {
    writer: Option<Writer>,
    /// Writes the store's queue had no room for, oldest first.
    pending: VecDeque<Write>,
    /// Writes dropped because `pending` was full, since the last warning.
    dropped: u64,
    /// When the last warning about the store being behind was given.
    warned: Option<u64>,
    /// Ratings by (lower-case name, group), each in the season it was
    /// last played in.
    ratings: HashMap<(String, String), PlayerRating>,
    /// Holds by lower-case name, from the last [`HOLD_WINDOW`] seconds.
    pub(crate) holds: HashMap<String, Vec<Hold>>,
    manual: HashMap<String, u32>,
    /// Duel records by lower-case name.
    duels: HashMap<String, StoredDuel>,
    monthly: Vec<String>,
    next_match: u64,
    model: Model,
    /// The Unix time at a tick, so times follow the zone's clock.
    clock: (u64, Ticks),
}

impl Default for Book {
    fn default() -> Self {
        Self {
            writer: None,
            pending: VecDeque::new(),
            dropped: 0,
            warned: None,
            ratings: HashMap::new(),
            holds: HashMap::new(),
            manual: HashMap::new(),
            duels: HashMap::new(),
            monthly: Vec::new(),
            next_match: 1,
            model: Model::default(),
            clock: (wall_unix(), Ticks(0)),
        }
    }
}

impl Book {
    fn seasons(&self, group: &str) -> Seasons {
        if self.monthly.iter().any(|g| g.eq_ignore_ascii_case(group)) {
            Seasons::Monthly
        } else {
            Seasons::None
        }
    }

    fn season(&self, group: &str, now: u64) -> String {
        let manual = self.manual.get(group).copied().unwrap_or(0);
        self.seasons(group).season_at(now, manual)
    }

    /// The player's rating row for this season: carried over from an
    /// earlier season (mean kept, uncertainty raised, placement again), or
    /// new.
    fn current(&self, key: &str, group: &str, now: u64) -> PlayerRating {
        let season = self.season(group, now);
        match self.ratings.get(&(key.to_owned(), group.to_owned())) {
            Some(r) if r.season == season => r.clone(),
            Some(r) => PlayerRating {
                season,
                rating: self.model.new_season(r.rating),
                games: 0,
                ..r.clone()
            },
            None => PlayerRating {
                player: key.to_owned(),
                group: group.to_owned(),
                season,
                rating: self.model.rating(),
                games: 0,
                last_played: 0,
            },
        }
    }

    /// The rating with decay since the last rated match.
    fn decayed(&self, r: &PlayerRating, now: u64) -> Rating {
        if r.last_played == 0 {
            r.rating
        } else {
            self.model
                .decay(r.rating, now.saturating_sub(r.last_played))
        }
    }
}

fn wall_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub(crate) fn book(zone: &mut Zone) -> &mut Book {
    zone.res.get_or_default::<Book>()
}

/// The Unix time now, by the zone's clock.
pub(crate) fn unix(zone: &mut Zone) -> u64 {
    let now = zone.now();
    let (base, at) = book(zone).clock;
    base + now.0.saturating_sub(at.0) / TICKS_PER_SECOND
}

/// Sets the Unix time now, for tests and tools: seasons, decay and holds
/// follow it, and the zone's ticks carry it on.
pub fn set_clock(zone: &mut Zone, unix_now: u64) {
    let now = zone.now();
    book(zone).clock = (unix_now, now);
}

/// Hands a write to the store, after any still waiting for room.
pub(crate) fn submit(zone: &mut Zone, w: Write) {
    let now = unix(zone);
    let b = book(zone);
    if b.pending.len() >= MAX_PENDING {
        b.pending.pop_front();
        b.dropped += 1;
    }
    b.pending.push_back(w);
    flush_book(b, now);
}

/// Hands waiting writes to the store while its queue has room.
fn flush(zone: &mut Zone) {
    let now = unix(zone);
    flush_book(book(zone), now);
}

fn flush_book(b: &mut Book, now: u64) {
    let Some(writer) = b.writer.as_ref() else {
        return;
    };
    while let Some(w) = b.pending.pop_front() {
        match writer.write(w) {
            Ok(()) => {}
            Err(Refused::Full(w)) => {
                b.pending.push_front(*w);
                break;
            }
            Err(Refused::Invalid(w, e)) => {
                tracing::error!(target: "matchmaking", what = w.what(), error = %e, "write not stored");
            }
        }
    }
    let behind = !b.pending.is_empty() || b.dropped > 0;
    if behind && b.warned.is_none_or(|t| now >= t + WARN_EVERY) {
        b.warned = Some(now);
        tracing::warn!(
            target: "matchmaking",
            waiting = b.pending.len(),
            dropped = b.dropped,
            "the matchmaking store is behind: writes wait (the oldest are dropped past {MAX_PENDING})"
        );
        b.dropped = 0;
    }
}

/// Writes waiting for room in the store's queue.
pub fn pending_writes(zone: &mut Zone) -> usize {
    book(zone).pending.len()
}

/// Hands waiting writes to the store, then (waiting up to `timeout` for
/// everything before it to be stored) runs `f` on it: for tests and tools.
pub fn with_store<T: Send + 'static>(
    zone: &mut Zone,
    timeout: std::time::Duration,
    f: impl FnOnce(&mut dyn Store) -> T + Send + 'static,
) -> Option<T> {
    flush(zone);
    book(zone).writer.as_ref()?.read(timeout, f).ok()
}

/// Uses `store` from now on, with `capacity` writes of room: for tests.
/// What the old one had queued is stored first.
pub fn use_store(zone: &mut Zone, store: Box<dyn Store>, capacity: usize) {
    let limits = oss_mm::store::Limits {
        capacity,
        ..Default::default()
    };
    let w = Writer::spawn_with(store, Box::new(report), limits);
    book(zone).writer = Some(w);
}

fn report(f: &Failure<'_>) {
    if f.dropped {
        tracing::error!(target: "matchmaking", what = f.what, error = %f.error, attempt = f.attempt,
            "matchmaking store: write dropped");
    } else {
        tracing::warn!(target: "matchmaking", what = f.what, error = %f.error, attempt = f.attempt,
            "matchmaking store: write failed; retrying");
    }
}

/// Ends a book: hands its writer what it has room for, lets the writer
/// store its queue (dropping it waits for that, up to the writer's
/// shutdown limit), and returns the writes still waiting.
fn retire(zone: &Zone, mut old: Book) -> Vec<Write> {
    let now = zone.now();
    let at = old.clock.0 + now.0.saturating_sub(old.clock.1.0) / TICKS_PER_SECOND;
    flush_book(&mut old, at);
    let left = std::mem::take(&mut old.pending);
    drop(old);
    left.into()
}

/// When the module unloads: ends the book, so its writer thread stops and
/// the store's file is closed, and stores the writes that were still
/// waiting straight in the store.
pub(crate) fn uninstall(zone: &mut Zone) {
    let Some(old) = zone.res.remove::<Book>() else {
        return;
    };
    let left = retire(zone, old);
    if left.is_empty() {
        return;
    }
    match open_store(zone) {
        Some(mut store) => apply(store.as_mut(), left),
        None => tracing::error!(target: "matchmaking", writes = left.len(),
            "the module unloaded with writes waiting, and the store can't be opened: they are not stored"),
    }
}

/// Whether the module's ratings store is open in the zone: for tests.
pub fn store_open(zone: &Zone) -> bool {
    zone.res.get::<Book>().is_some()
}

/// The zone's store: SQLite in the zone's directory, or, for a zone with
/// none, memory. `None` when the file can't be opened (logged).
fn open_store(zone: &Zone) -> Option<Box<dyn Store>> {
    let Some(d) = zone.dir.as_ref() else {
        return Some(Box::new(MemoryStore::new()));
    };
    let rel = zone
        .cfg
        .global()
        .get("Matchmaking", "Database")
        .unwrap_or("data/matchmaking.db")
        .to_owned();
    let path = d.root().join(rel);
    match SqliteStore::open(&path) {
        Ok(s) => Some(Box::new(s)),
        Err(e) => {
            tracing::error!(target: "matchmaking", path = %path.display(), error = %e,
                "can't open the matchmaking store; ratings and holds are kept in memory only");
            None
        }
    }
}

fn apply(store: &mut dyn Store, writes: Vec<Write>) {
    for w in writes {
        if let Err(e) = w.apply(store) {
            tracing::error!(target: "matchmaking", what = w.what(), error = %e, "write not stored");
        }
    }
}

/// Opens the store, applies `leftover` (writes an earlier load of the
/// module never handed over), and reads what the game loop needs.
fn open(zone: &Zone, now: u64, leftover: Vec<Write>) -> (Box<dyn Store>, Snapshot) {
    let since = now.saturating_sub(HOLD_WINDOW);
    let Some(mut store) = open_store(zone) else {
        return (Box::new(MemoryStore::new()), Snapshot::default());
    };
    apply(store.as_mut(), leftover);
    match store.snapshot(since) {
        Ok(snap) => (store, snap),
        Err(e) => {
            // writing to a store whose ratings weren't read would replace them
            tracing::error!(target: "matchmaking", error = %e,
                "can't read the matchmaking store; ratings and holds are kept in memory only");
            (Box::new(MemoryStore::new()), Snapshot::default())
        }
    }
}

/// Ratings from `oss_mm`, kept in the matchmaking store.
pub struct StoredRatings;

impl Ratings for StoredRatings {
    fn rating(&self, zone: &mut Zone, name: &str, group: &str) -> Option<u16> {
        let now = unix(zone);
        let b = book(zone);
        let r = b.current(&name.to_ascii_lowercase(), group, now);
        rating::display(b.decayed(&r, now), r.games)
    }

    fn record(&self, zone: &mut Zone, result: &MatchResult) -> Vec<RatingChange> {
        let now = unix(zone);
        let kind = st(zone)
            .queues
            .iter()
            .find(|q| q.name.eq_ignore_ascii_case(&result.queue))
            .map_or_else(
                || "?".to_owned(),
                |q| vec![q.size.to_string(); q.teams].join("v"),
            );
        let b = book(zone);
        let id = b.next_match;
        b.next_match += 1;
        let group = &result.rating_group;
        let total = result.ticks;
        // each player: key, row, rating now (decayed), share of the match
        let teams: Vec<Vec<(String, PlayerRating, Rating, f64)>> = result
            .teams
            .iter()
            .map(|(_, ps)| {
                ps.iter()
                    .map(|p| {
                        let key = p.name.to_ascii_lowercase();
                        let row = b.current(&key, group, now);
                        let r = b.decayed(&row, now);
                        let share = if total == 0 {
                            1.0
                        } else {
                            (p.ticks as f64 / total as f64).clamp(0.0, 1.0)
                        };
                        (key, row, r, share)
                    })
                    .collect()
            })
            .collect();
        let ranks: Vec<f64> = match result
            .winner
            .filter(|w| result.teams.iter().any(|(f, _)| f == w))
        {
            Some(w) => result
                .teams
                .iter()
                .map(|(f, _)| if *f == w { 0.0 } else { 1.0 })
                .collect(),
            None => vec![0.0; result.teams.len()],
        };
        let after = if result.rated {
            let input: Vec<Vec<(f64, Rating)>> = teams
                .iter()
                .map(|t| t.iter().map(|(_, _, r, s)| (*s, *r)).collect())
                .collect();
            update(&b.model, &input, &ranks)
        } else {
            None
        };
        if result.rated && after.is_none() {
            tracing::warn!(target: "matchmaking", queue = result.queue,
                "match not rated: a team had nobody who played");
        }
        let mut changes = Vec::new();
        let mut writes = Vec::new();
        let mut players = Vec::new();
        for (t, team) in teams.iter().enumerate() {
            let (freq, played) = &result.teams[t];
            for (k, (key, row, before, share)) in team.iter().enumerate() {
                let new = after
                    .as_ref()
                    .map(|a| a[t][k])
                    .filter(|_| *share >= MIN_SHARE);
                if let Some(new) = new {
                    let games = row.games + 1;
                    let next = PlayerRating {
                        rating: new,
                        games,
                        last_played: now,
                        ..row.clone()
                    };
                    let change = match rating::display(new, games) {
                        Some(shown) => i32::from(shown) - i32::from(rating::shown(*before)),
                        None => 0,
                    };
                    changes.push((
                        played[k].name.clone(),
                        *freq,
                        change.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
                    ));
                    writes.push(Write::Rating(next.clone()));
                    b.ratings.insert((key.clone(), group.clone()), next);
                }
                players.push(MatchPlayer {
                    player: key.clone(),
                    team: t.min(255) as u8,
                    seconds: (played[k].ticks / TICKS_PER_SECOND).min(u64::from(u32::MAX)) as u32,
                    before: *before,
                    after: new.unwrap_or(*before),
                });
            }
        }
        let winner = result
            .winner
            .and_then(|w| result.teams.iter().position(|(f, _)| *f == w))
            .map(|t| t.min(255) as u8);
        let record = MatchRecord {
            id,
            queue: result.queue.clone(),
            kind,
            start: now.saturating_sub(total / TICKS_PER_SECOND),
            end: now,
            winner,
            reason: reason_name(result.reason, result.rated).to_owned(),
            players,
        };
        // a rated duel: each player's record, with the match
        if result.mode == super::DUEL_MODE && result.rated && after.is_some() {
            for (t, (freq, played)) in result.teams.iter().enumerate() {
                for (k, p) in played.iter().enumerate() {
                    let key = teams[t][k].0.clone();
                    let outcome = match result.winner {
                        None => Outcome::Draw,
                        Some(w) if w == *freq => Outcome::Win,
                        Some(_) => Outcome::Loss,
                    };
                    let rating = b
                        .ratings
                        .get(&(key.clone(), group.clone()))
                        .and_then(|r| rating::display(r.rating, r.games));
                    let mut d = b.duels.get(&key).cloned().unwrap_or_else(|| StoredDuel {
                        player: key.clone(),
                        ..StoredDuel::default()
                    });
                    add_duel(&mut d, group, outcome, p.kills, p.deaths, rating);
                    writes.push(Write::DuelStats(d.clone()));
                    b.duels.insert(key, d);
                }
            }
        }
        writes.insert(0, Write::Match(record));
        submit(zone, Write::Batch(writes));
        changes
    }

    fn duel_stats(&self, zone: &mut Zone, name: &str) -> Option<DuelStats> {
        let now = unix(zone);
        let b = book(zone);
        let key = name.to_ascii_lowercase();
        let d = b.duels.get(&key)?.clone();
        let row = b.current(&key, &d.group, now);
        let r = b.decayed(&row, now);
        Some(DuelStats {
            name: name.to_owned(),
            played: d.played,
            wins: d.wins,
            losses: d.losses,
            draws: d.draws,
            kills: d.kills,
            deaths: d.deaths,
            rating: rating::display(r, row.games),
            uncertainty: (rating::DISPLAY_SCALE * r.sigma)
                .round()
                .clamp(0.0, f64::from(u16::MAX)) as u16,
            best_rating: d.best_rating,
            streak: d.streak,
            best_streak: d.best_streak,
            placement_left: PLACEMENT_MATCHES.saturating_sub(row.games),
        })
    }
}

/// How a duel went for one player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Win,
    Loss,
    Draw,
}

/// Adds one rated duel to a player's record: `rating` is their displayed
/// rating after it, `None` while placing. A win extends the streak; a loss
/// or a draw ends it.
pub fn add_duel(
    d: &mut StoredDuel,
    group: &str,
    outcome: Outcome,
    kills: u32,
    deaths: u32,
    rating: Option<u16>,
) {
    d.group = group.to_owned();
    d.played = d.played.saturating_add(1);
    d.kills = d.kills.saturating_add(kills);
    d.deaths = d.deaths.saturating_add(deaths);
    match outcome {
        Outcome::Win => {
            d.wins = d.wins.saturating_add(1);
            d.streak = d.streak.saturating_add(1);
            d.best_streak = d.best_streak.max(d.streak);
        }
        Outcome::Loss => {
            d.losses = d.losses.saturating_add(1);
            d.streak = 0;
        }
        Outcome::Draw => {
            d.draws = d.draws.saturating_add(1);
            d.streak = 0;
        }
    }
    if let Some(r) = rating {
        d.best_rating = Some(d.best_rating.map_or(r, |b| b.max(r)));
    }
}

fn reason_name(r: EndReason, rated: bool) -> &'static str {
    match (r, rated) {
        (EndReason::Decided, _) => "decided",
        (EndReason::TimeLimit, true) => "time_limit",
        (EndReason::TimeLimit, false) => "time_limit_unrated",
        (EndReason::Forfeit, _) => "forfeit",
        (EndReason::Cancelled, _) => "cancelled",
    }
}

/// Each player's rating after a match: teams of (share of the match,
/// rating now), ranks as for `Model::rate`.
///
/// Each slot counts once in its team: a player counts as `share` of their
/// mean and of their variance, so a slot two players shared counts as the
/// time-weighted mix of them, and each one's change is scaled by their
/// share. Tau is added to each player first, as `Model::rate` does. A
/// player under [`MIN_SHARE`] keeps their rating. `None` when a team has
/// nobody over it, or the ratings can't be rated.
pub fn update(
    model: &Model,
    teams: &[Vec<(f64, Rating)>],
    ranks: &[f64],
) -> Option<Vec<Vec<Rating>>> {
    let no_tau = Model { tau: 0.0, ..*model };
    let grow = |r: Rating| Rating {
        mu: r.mu,
        sigma: (r.sigma * r.sigma + model.tau * model.tau).sqrt(),
    };
    let mut synth = Vec::new();
    let mut index = Vec::new();
    for team in teams {
        let (mut s, mut idx) = (Vec::new(), Vec::new());
        for (j, &(share, r)) in team.iter().enumerate() {
            if share >= MIN_SHARE {
                let g = grow(r);
                s.push(Rating {
                    mu: share * g.mu,
                    sigma: share.sqrt() * g.sigma,
                });
                idx.push(j);
            }
        }
        if s.is_empty() {
            return None;
        }
        synth.push(s);
        index.push(idx);
    }
    let out = no_tau.rate(&synth, ranks).ok()?;
    let mut result: Vec<Vec<Rating>> = teams
        .iter()
        .map(|t| t.iter().map(|&(_, r)| r).collect())
        .collect();
    for (t, idx) in index.iter().enumerate() {
        for (k, &j) in idx.iter().enumerate() {
            let (share, r) = teams[t][j];
            let g = grow(r);
            let o = out[t][k];
            result[t][j] = Rating {
                mu: g.mu + (o.mu - share * g.mu),
                sigma: g.sigma * (o.sigma / (share.sqrt() * g.sigma)),
            };
        }
    }
    Some(result)
}

// ---- staff commands --------------------------------------------------------

fn rating_groups(zone: &mut Zone) -> Vec<String> {
    let mut gs: Vec<String> = Vec::new();
    for q in &st(zone).queues {
        if !gs.iter().any(|g| g.eq_ignore_ascii_case(&q.rating_group)) {
            gs.push(q.rating_group.clone());
        }
    }
    gs
}

fn mm_rating(zone: &mut Zone, sender: PlayerId, args: &str) {
    let mut words = args.split_whitespace();
    let Some(name) = words.next() else {
        say(zone, sender, "Usage: ?mm rating <name> [group]");
        return;
    };
    let groups = match words.next() {
        // a queue's group, however it is typed
        Some(g) => vec![
            rating_groups(zone)
                .into_iter()
                .find(|q| q.eq_ignore_ascii_case(g))
                .unwrap_or_else(|| g.to_owned()),
        ],
        None => rating_groups(zone),
    };
    if groups.is_empty() {
        say(zone, sender, "This zone has no rating groups.");
        return;
    }
    let now = unix(zone);
    let key = name.to_ascii_lowercase();
    let lines: Vec<String> = {
        let b = book(zone);
        groups
            .iter()
            .map(|g| {
                let row = b.current(&key, g, now);
                let r = b.decayed(&row, now);
                let shown = match rating::display(r, row.games) {
                    Some(d) => d.to_string(),
                    None => format!("placement, {} of {PLACEMENT_MATCHES}", row.games),
                };
                format!(
                    "{name} in {g} (season {}): {shown}; mu {:.2}, sigma {:.2}, {} game(s)",
                    row.season, r.mu, r.sigma, row.games
                )
            })
            .collect()
    };
    for l in lines {
        say(zone, sender, &l);
    }
}

fn mm_season(zone: &mut Zone, sender: PlayerId, args: &str) {
    let mut words = args.split_whitespace();
    let (Some(verb), Some(group)) = (words.next(), words.next()) else {
        say(zone, sender, "Usage: ?mm season new <group>");
        return;
    };
    if !verb.eq_ignore_ascii_case("new") {
        say(zone, sender, "Usage: ?mm season new <group>");
        return;
    }
    let Some(group) = rating_groups(zone)
        .into_iter()
        .find(|g| g.eq_ignore_ascii_case(group))
    else {
        say(
            zone,
            sender,
            &format!("No queue uses the rating group {group}."),
        );
        return;
    };
    let now = unix(zone);
    let (n, season) = {
        let b = book(zone);
        let n = b.manual.get(&group).copied().unwrap_or(0) + 1;
        b.manual.insert(group.clone(), n);
        (n, b.season(&group, now))
    };
    submit(zone, Write::ManualSeason(group.clone(), n));
    say(
        zone,
        sender,
        &format!("{group} is now in season {season}. Ratings carry their mean into it."),
    );
}

/// Installs the rating matcher, the stored ratings and their commands.
pub(crate) fn install(zone: &mut Zone, me: Owner) {
    let g = zone.cfg.global();
    let gap = g.get_int("Matchmaking", "RatingGap", 100).max(0);
    let per_second = g.get_int("Matchmaking", "RatingGapPerSecond", 2).max(0);
    let monthly: Vec<String> = g
        .get("Matchmaking", "MonthlySeasons")
        .unwrap_or("")
        .split([',', ' ', '\t'])
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    super::set_matcher(
        zone,
        Arc::new(RatingMatcher::new(f64::from(gap), f64::from(per_second))),
    );
    // an earlier load's book, if `uninstall` didn't end it: its writes
    // are handed over first, so the snapshot below sees every one
    let leftover = zone
        .res
        .remove::<Book>()
        .map_or_else(Vec::new, |old| retire(zone, old));
    let now_unix = wall_unix();
    let (store, snap) = open(zone, now_unix, leftover);
    let mut book = Book {
        monthly,
        next_match: snap.next_match_id.max(1),
        clock: (now_unix, zone.now()),
        ..Book::default()
    };
    for r in snap.ratings {
        book.ratings.insert((r.player.clone(), r.group.clone()), r);
    }
    for h in snap.holds {
        book.holds.entry(h.player.clone()).or_default().push(h);
    }
    book.manual = snap.manual_seasons.into_iter().collect();
    for d in snap.duel_stats {
        book.duels.insert(d.player.clone(), d);
    }
    book.writer = Some(Writer::spawn(store, Box::new(report)));
    zone.res.insert(book);
    super::set_ratings(zone, Arc::new(StoredRatings));
    super::register_mm_command(zone, "rating", "<name> [group]", Arc::new(mm_rating));
    super::register_mm_command(zone, "season", "new <group>", Arc::new(mm_season));
    let now = zone.now();
    zone.timers.add(
        me,
        now,
        TICKS_PER_SECOND,
        TICKS_PER_SECOND,
        Arc::new(|z: &mut Zone| {
            if z.res.get::<Book>().is_some() {
                flush(z);
            }
            true
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solos(ids: &[u16]) -> Vec<Waiting> {
        ids.iter()
            .map(|&i| Waiting {
                players: vec![PlayerId(i)],
                since: Ticks(u64::from(i)),
            })
            .collect()
    }

    fn paused_players(m: &RatingMatcher, queue: &str) -> Option<Vec<PlayerId>> {
        let p = m.paused.lock().unwrap();
        p.get(queue)
            .map(|p| p.of.iter().flat_map(|(_, ps, _)| ps.clone()).collect())
    }

    #[test]
    fn a_paused_search_belongs_to_its_candidates_only() {
        let m = RatingMatcher::new(0.0, 0.0);
        let r: Vec<Vec<Option<u16>>> = [1000u16, 1100, 1300, 1700]
            .iter()
            .map(|&r| vec![Some(r)])
            .collect();
        let a = solos(&[1, 2, 3, 4]);
        assert_eq!(m.pick(Ticks(0), "q", 2, 2, &a, &r), None);
        let ids = |v: &[u16]| v.iter().map(|&i| PlayerId(i)).collect::<Vec<_>>();
        assert_eq!(paused_players(&m, "q"), Some(ids(&[1, 2, 3, 4])));
        // player 3 leaves; 5 comes: the old search is gone, not resumed
        let b = solos(&[1, 2, 4, 5]);
        assert_eq!(m.pick(Ticks(1), "q", 2, 2, &b, &r), None);
        assert_eq!(paused_players(&m, "q"), Some(ids(&[1, 2, 4, 5])));
        // a match ends it
        let wide = RatingMatcher::new(1000.0, 0.0);
        assert!(wide.pick(Ticks(2), "q", 2, 2, &b, &r).is_some());
        assert_eq!(paused_players(&wide, "q"), None);
    }

    #[test]
    fn a_search_in_many_small_budgets_finds_what_one_large_one_does() {
        let es: Vec<(usize, f64)> = [752.0, 1926.0, 1875.0, 1829.0, 330.0, 953.0, 1927.0, 499.0]
            .iter()
            .enumerate()
            .map(|(i, &r)| (1 + i % 2, r))
            .collect();
        let whole = split(&es, 2, 6).expect("a split");
        let mut s = Search::new(es, 2, 6);
        let mut slices = 0;
        loop {
            let mut budget = 7;
            if !s.run(&mut budget) {
                break;
            }
            slices += 1;
        }
        assert!(slices > 1);
        assert_eq!(s.best, Some(whole));
    }
}
