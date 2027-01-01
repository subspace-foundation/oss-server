// The choice of entries in `RatingMatcher` (the preference order, patience
// and the levels of `Picking`) uses ideas and code from Match Engine by
// Reclamation Labs (https://github.com/reclamation-labs/match-engine),
// under the MIT License:
//
// MIT License
//
// Copyright (c) 2026 Reclamation Labs LLC
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! How teams are picked, and the ratings they are picked by.
//!
//! [`RatingMatcher`], installed when the module loads, chooses from every
//! entry waiting (solo players and groups) a set that fills every team, and
//! splits it into teams so the gap between the strongest and weakest team's
//! average rating is as small as it can be, keeping each group on one team.
//! A match is made only if that gap is within the allowed gap, which widens
//! with the wait of the match's longest-waiting entry. Of the matches within
//! their allowed gap it prefers, in order:
//!
//! 1. those that use more of the queue (with teams of a fixed size, every
//!    match uses as many players, so this never decides);
//! 2. the longest wait: the match whose longest-waiting entry waited
//!    longest;
//! 3. the smallest gap; and of matches as good, the one with the
//!    longer-waiting entries.
//!
//! **Patience:** an entry that has waited `PatienceSeconds` is out of
//! patience, and its wait outranks every other preference: the match picked
//! holds the entries out of patience that it can, the longest-waiting
//! first, so nobody at the front is passed over for ever. An entry behind
//! one that can't be matched, or a group that doesn't fit, no longer waits
//! for it.
//!
//! The module picks once a second, and each pick searches at most
//! [`QUEUE_STEPS`] steps (and [`TICK_STEPS`] across every queue), going on
//! where the last one stopped. A search works on a snapshot of the queue:
//! a player who joins waits for it to finish (at most [`SNAPSHOT_STEPS`],
//! about 10 seconds, when it has taken that long), and one who leaves is
//! forgotten by it, which goes on. It goes through the matches by their
//! longest-waiting entry, and a level it can't finish within its share of
//! [`PICK_STEPS`] (the first about 2.5 seconds, each after it half what is
//! left of about 5) is left for the next, so one hopeless entry costs a
//! few seconds, not the queue. A search keeps the rule it started with: an
//! entry that runs out of patience during one counts from the next search.
//! Its estimate of the wait is the average of the last [`RECENT_WAITS`]
//! waits in the queue, and none until there is one. [`FirstCome`] ignores
//! ratings.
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
//! | `RatingGapPerSecond` | `2` | How much the allowed gap widens for each second a match's longest-waiting entry has waited. |
//! | `PatienceSeconds` | `120` | Seconds after which an entry is out of patience (0 to 3600; 0 puts every entry's wait first). |
//! | `MonthlySeasons` | (none) | Rating groups that start a new season each month. |
//!
//! Staff start a new season with `?mm season new <group>` (with the
//! `matchmaking_admin` capability). Leaderboards and ranks, and `?mm
//! rating`, are in [`board`](super::board), which reads the ratings here.

use std::collections::{HashMap, HashSet, VecDeque};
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

/// Seconds an entry waits before it is out of patience, by default.
pub const PATIENCE_SECONDS: u64 = 120;

/// The most `PatienceSeconds` may be.
pub const MAX_PATIENCE_SECONDS: u64 = 3600;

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

/// Picks, from every entry waiting, the match the preference order puts
/// first, split to minimise the rating gap, within a gap that widens with
/// waiting (see the module docs).
pub struct RatingMatcher {
    /// The largest gap in average displayed rating between the strongest
    /// and weakest team, before anyone has waited.
    pub gap: f64,
    /// How much the allowed gap widens each second the match's longest-waiting
    /// entry has waited.
    pub gap_per_second: f64,
    /// Seconds after which an entry is out of patience: it goes in the next
    /// match that can include it, ahead of every other preference.
    pub patience_secs: u64,
    waits: Mutex<HashMap<String, VecDeque<u32>>>,
    /// The tick, and the search steps each queue (lowercase) used in it.
    used: Mutex<(Ticks, HashMap<String, usize>)>,
    /// Each queue's (lowercase) search of its entries, carried over from
    /// tick to tick until those entries change or match.
    paused: Mutex<HashMap<String, Paused>>,
}

/// A queue's search, kept between ticks.
struct Paused {
    /// The entries it chooses from, exactly, longest-waiting first: each
    /// entry's start, players and rating sum: a snapshot of the queue. A
    /// search goes on only while every entry of its snapshot is still
    /// waiting with the same rating, so it never picks an entry that has
    /// left; one that joins waits for the next search.
    of: Vec<(Ticks, Vec<PlayerId>, u64)>,
    /// The teams and their size it fills.
    shape: (usize, usize),
    search: Picking,
}

impl Paused {
    fn new(
        of: Vec<(Ticks, Vec<PlayerId>, u64)>,
        shape: (usize, usize),
        entries: Vec<(usize, f64)>,
        rule: Rule,
    ) -> Self {
        Self {
            of,
            shape,
            search: Picking::new(entries, shape.0, shape.1, rule),
        }
    }
}

impl RatingMatcher {
    /// A matcher with these gaps, and [`PATIENCE_SECONDS`] of patience.
    pub fn new(gap: f64, gap_per_second: f64) -> Self {
        Self {
            gap,
            gap_per_second,
            patience_secs: PATIENCE_SECONDS,
            waits: Mutex::default(),
            used: Mutex::new((Ticks(u64::MAX), HashMap::new())),
            paused: Mutex::default(),
        }
    }

    /// The same matcher with `secs` of patience, at most
    /// [`MAX_PATIENCE_SECONDS`].
    pub fn with_patience(mut self, secs: u64) -> Self {
        self.patience_secs = secs.min(MAX_PATIENCE_SECONDS);
        self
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

    /// The rule for entries that have waited these seconds, longest first.
    fn rule(&self, waits: impl Iterator<Item = u64>) -> Rule {
        let mut allowed = Vec::new();
        let mut patient = 0;
        for w in waits {
            if w >= self.patience_secs && patient == allowed.len() {
                patient += 1;
            }
            allowed.push(self.gap + self.gap_per_second * w as f64);
        }
        Rule { allowed, patient }
    }

    /// The match this matcher picks from `entries`, given longest-waiting
    /// first, searching to the end whatever the steps: the entries
    /// (positions in `entries`), each one's team, and the gap. The `bool`
    /// says whether the search finished every level it looked at, so the
    /// answer is the best there is (`false` only for a search so large that
    /// a level's share of [`PICK_STEPS`] ran out).
    pub fn choose(&self, entries: &[Entry], teams: usize, size: usize) -> (Option<Choice>, bool) {
        if teams == 0 || size == 0 {
            return (None, true);
        }
        let pool: Vec<usize> = (0..entries.len())
            .filter(|&i| (1..=size).contains(&entries[i].players))
            .collect();
        let rule = self.rule(pool.iter().map(|&i| entries[i].wait_secs));
        let es = pool
            .iter()
            .map(|&i| (entries[i].players, entries[i].sum))
            .collect();
        let mut search = Picking::new(es, teams, size, rule);
        let mut budget = usize::MAX;
        search.run(&mut budget);
        let choice = search.found().map(|f| Choice {
            entries: f.chosen.iter().map(|&p| pool[p]).collect(),
            teams: f.assign.clone(),
            gap: f.gap,
        });
        (choice, !search.unproven)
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

/// One entry as [`RatingMatcher::choose`] sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Entry {
    /// Its players.
    pub players: usize,
    /// The sum of their ratings.
    pub sum: f64,
    /// The seconds it has waited.
    pub wait_secs: u64,
}

/// A match [`RatingMatcher::choose`] picked.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    /// The entries, as positions in its input, longest-waiting first.
    pub entries: Vec<usize>,
    /// Each entry's team, in the same order.
    pub teams: Vec<usize>,
    /// The gap between the highest and lowest team average.
    pub gap: f64,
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
        // every entry that fits a team, longest-waiting first
        let mut pool: Vec<usize> = (0..waiting.len())
            .filter(|&i| (1..=size).contains(&waiting[i].players.len()))
            .collect();
        pool.sort_by_key(|&i| waiting[i].since);
        let sum = |i: usize| -> f64 {
            (0..waiting[i].players.len())
                .map(|k| {
                    ratings
                        .get(i)
                        .and_then(|r| r.get(k).copied().flatten())
                        .map_or(UNRATED, f64::from)
                })
                .sum()
        };
        let es: Vec<(usize, f64)> = pool
            .iter()
            .map(|&i| (waiting[i].players.len(), sum(i)))
            .collect();
        let of: Vec<(Ticks, Vec<PlayerId>, u64)> = pool
            .iter()
            .zip(&es)
            .map(|(&i, e)| (waiting[i].since, waiting[i].players.clone(), e.1.to_bits()))
            .collect();
        let rule = self.rule(pool.iter().map(|&i| wait_secs(now, waiting[i].since)));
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
        // the same entries as last tick: go on from there, unless that
        // search found nothing and the longer waits since could change it
        let patience = self.patience_secs;
        let mut grown = false;
        let mut p = match paused.remove(&key) {
            Some(mut p) if p.shape == (teams, size) => {
                // an entry of the search's snapshot that has left (or whose
                // rating changed) is forgotten by the search, which goes on
                let here: HashSet<&(Ticks, Vec<PlayerId>, u64)> = of.iter().collect();
                for k in 0..p.of.len() {
                    if !p.search.gone[k] && !here.contains(&p.of[k]) {
                        p.search.forget(k);
                    }
                }
                let live = p.search.gone.iter().filter(|g| !**g).count();
                grown = of.len() > live;
                // it goes on unless it is done (a search with the newcomers,
                // or again if the longer waits could change its answer), or
                // has kept newcomers or entries out of patience waiting long
                // enough
                let patient_now =
                    p.of.iter()
                        .take_while(|e| wait_secs(now, e.0) >= patience)
                        .count();
                let redo = live == 0
                    || if p.search.done() {
                        grown || live < p.of.len() || p.search.reopens(&rule)
                    } else {
                        p.search.spent >= SNAPSHOT_STEPS
                            && (grown || patient_now > p.search.rule.patient)
                    };
                if redo {
                    grown = false;
                    Paused::new(of.clone(), (teams, size), es.clone(), rule.clone())
                } else {
                    p
                }
            }
            _ => Paused::new(of.clone(), (teams, size), es.clone(), rule.clone()),
        };
        p.search.run(&mut budget);
        // a snapshot done without a match gives way to the queue as it is
        if p.search.done() && p.search.found().is_none() && grown {
            p = Paused::new(of.clone(), (teams, size), es, rule);
            p.search.run(&mut budget);
        }
        *used.1.entry(key.clone()).or_default() += start - budget;
        drop(used);
        let Some(found) = p.search.found() else {
            paused.insert(key, p);
            return None;
        };
        // matched: these entries are leaving the queue (the snapshot's
        // entries are all still waiting, as checked above)
        let index: HashMap<&(Ticks, Vec<PlayerId>, u64), usize> =
            of.iter().zip(&pool).map(|(e, &i)| (e, i)).collect();
        let picked: Option<Vec<usize>> = found
            .chosen
            .iter()
            .map(|&k| index.get(&p.of[k]).copied())
            .collect();
        let picked = picked?;
        let assign = found.assign.clone();
        drop(paused);
        let mut waits = self.waits.lock().unwrap_or_else(|e| e.into_inner());
        let recent = waits.entry(key).or_default();
        for &i in &picked {
            recent.push_back(wait_secs(now, waiting[i].since).min(u64::from(u32::MAX)) as u32);
            while recent.len() > RECENT_WAITS {
                recent.pop_front();
            }
        }
        let mut out = vec![Vec::new(); teams];
        for (k, &t) in assign.iter().enumerate() {
            out[t].push(picked[k]);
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

// ---- choosing the entries ------------------------------------------------------
//
// The preference order and the levels below port the idea of Match Engine's
// complete search (`search.rs`: matches walked by their longest-waiting unit,
// with the units out of patience first), by Reclamation Labs, MIT licence;
// see the notice at the top of this file.

/// The steps a pick's search may spend on its levels before it settles for
/// the best match it has found: a level (the matches of one longest-waiting
/// entry) may spend half of what is left of this, and the last level that
/// can fill the teams all of it. A queue gets [`QUEUE_STEPS`] a second (the
/// module picks once a second), so this is 5 seconds of its searching, and
/// the first level's share 2.5 seconds.
pub const PICK_STEPS: usize = 5 * QUEUE_STEPS;

/// A level's share of [`PICK_STEPS`] is never less than this (a tenth of a
/// second's steps).
const MIN_LEVEL_STEPS: usize = QUEUE_STEPS / 10;

/// After this many steps (10 seconds of a queue's searching) a search in
/// progress gives way to one of the queue as it is now, if entries have
/// joined or run out of patience since it started; until then they wait
/// for it to finish.
pub const SNAPSHOT_STEPS: usize = 2 * PICK_STEPS;

/// In a level with more than one set of entries to split, each split may
/// take this share of the level's steps; past that its best so far counts.
const SPLITS_A_LEVEL: usize = 8;

/// What a match is judged by, fixed when its search starts: how wide a gap
/// each entry allows as the longest-waiting entry of a match, and who is out
/// of patience.
#[derive(Debug, Clone, PartialEq)]
struct Rule {
    /// The allowed gap for a match whose longest-waiting entry is at each
    /// position (longest-waiting first).
    allowed: Vec<f64>,
    /// How many of the longest-waiting entries are out of patience.
    patient: usize,
}

/// The best match of a level so far.
#[derive(Debug, Clone)]
struct Found {
    /// Its entries' positions, longest-waiting first.
    chosen: Vec<usize>,
    /// Each entry's team.
    assign: Vec<usize>,
    gap: f64,
    /// Which of the entries out of patience after the level's first it
    /// holds, in order.
    patience: Vec<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    /// The next level: matches whose longest-waiting entry is the next one.
    Level,
    /// Choosing the next set of entries in the level.
    Down,
    /// Taking back the last entry chosen, to try the sets without it.
    Back,
    /// Splitting a set of entries that fills the teams.
    Split,
    Done,
}

/// The search for a queue's match, which can stop when its steps run out and
/// go on later from where it stopped.
///
/// The preference order puts first the matches whose longest-waiting entry
/// waited longest, so the search goes through levels: level `f` holds the
/// matches whose longest-waiting entry is entry `f` (entries in the order
/// they started waiting). The first level with a match within its allowed
/// gap holds the match picked. In a level it goes through the sets of later
/// entries that fill the teams with entry `f`, those with the longer-waiting
/// entries first, and splits each with [`Search`]. It keeps the set whose
/// entries out of patience come first (while entry `f` is one), then the
/// smallest gap, then the first found. A level that can't finish within its
/// share of [`PICK_STEPS`] is left for the next, with what it found if it
/// found anything.
struct Picking {
    /// Each entry's players and rating sum, longest-waiting first.
    entries: Vec<(usize, f64)>,
    teams: usize,
    size: usize,
    need: usize,
    rule: Rule,
    phase: Phase,
    level: usize,
    /// Whether each entry may be in a match of this level: an entry whose
    /// rating alone puts every match with it past the allowed gap may not.
    /// (In a level whose entries only just fill the teams, every entry may.)
    eligible: Vec<bool>,
    /// The players of the eligible entries from each position on.
    left: Vec<usize>,
    /// The players of all entries from each position on.
    all_left: Vec<usize>,
    /// The entries after the level's first, each taken or left out, in order.
    stack: Vec<(usize, bool)>,
    players: usize,
    next: usize,
    split: Option<Search>,
    best: Option<Found>,
    /// Every match of this level within its allowed gap, in the order found,
    /// so a best that loses an entry gives way to the best of the rest.
    found: Vec<Found>,
    spent: usize,
    level_from: usize,
    level_steps: usize,
    /// The steps the split of one set may take, and those it has taken.
    split_steps: usize,
    split_spent: usize,
    /// No later level can fill the teams.
    last: bool,
    /// The level's share is spent and it has found nothing: the first match
    /// it finds now is picked.
    settle: bool,
    /// Per level: the smallest gap that was past the allowed gap (or the
    /// least gap an ineligible entry could make). A level left unfinished
    /// has minus infinity.
    reopen: Vec<f64>,
    /// A level was left unfinished.
    unproven: bool,
    /// Entries of the snapshot that have left since, never picked.
    gone: Vec<bool>,
}

impl Picking {
    fn new(entries: Vec<(usize, f64)>, teams: usize, size: usize, rule: Rule) -> Self {
        let mut all_left = vec![0; entries.len() + 1];
        for k in (0..entries.len()).rev() {
            all_left[k] = all_left[k + 1] + entries[k].0;
        }
        Self {
            teams,
            size,
            need: teams * size,
            phase: Phase::Level,
            level: 0,
            eligible: vec![false; entries.len()],
            left: vec![0; entries.len() + 1],
            all_left,
            stack: Vec::new(),
            players: 0,
            next: 0,
            split: None,
            best: None,
            found: Vec::new(),
            spent: 0,
            level_from: 0,
            level_steps: 0,
            split_steps: 0,
            split_spent: 0,
            last: false,
            settle: false,
            reopen: vec![f64::INFINITY; entries.len()],
            unproven: false,
            gone: vec![false; entries.len()],
            entries,
            rule,
        }
    }

    fn done(&self) -> bool {
        self.phase == Phase::Done
    }

    /// The match picked, once the search is done.
    fn found(&self) -> Option<&Found> {
        if self.done() {
            self.best.as_ref()
        } else {
            None
        }
    }

    /// Whether a search that found nothing should start again under `rule`:
    /// it changed, and some level now allows a gap it turned down.
    fn reopens(&self, rule: &Rule) -> bool {
        *rule != self.rule
            && rule
                .allowed
                .iter()
                .zip(&self.reopen)
                .any(|(&a, &r)| a + 1e-9 >= r)
    }

    /// Entry `k` has left the queue (or its rating changed): it is never
    /// picked, and the search goes on where it was. A best match or a split
    /// holding it is dropped, and the sets holding it are passed over.
    fn forget(&mut self, k: usize) {
        if self.gone[k] {
            return;
        }
        self.gone[k] = true;
        self.eligible[k] = false;
        let n = self.entries[k].0;
        for left in self.all_left.iter_mut().take(k + 1) {
            *left -= n;
        }
        let m = self.entries.len();
        for j in (self.level.min(m)..m).rev() {
            self.left[j] = self.left[j + 1]
                + if self.eligible[j] {
                    self.entries[j].0
                } else {
                    0
                };
        }
        self.found.retain(|m| !m.chosen.contains(&k));
        if self.best.as_ref().is_some_and(|b| b.chosen.contains(&k)) {
            self.best = None;
            for m in &self.found {
                if Self::better(m, self.best.as_ref()) {
                    self.best = Some(m.clone());
                }
            }
        }
        if matches!(self.phase, Phase::Level | Phase::Done) || k < self.level {
            return;
        }
        if k == self.level {
            // every set of this level holds it: the level is over
            self.split = None;
            self.stack.clear();
            self.phase = Phase::Back;
        } else if self.stack.iter().any(|&(j, t)| j == k && t) {
            // the set being built holds it: on to the sets without it
            self.split = None;
            while let Some((j, t)) = self.stack.pop() {
                if t {
                    self.players -= self.entries[j].0;
                }
                if j == k {
                    break;
                }
            }
            self.stack.push((k, false));
            self.next = k + 1;
            self.phase = Phase::Down;
        }
    }

    /// The least gap any match holding entry `k` can have, from the other
    /// entries' averages `lo..=hi`.
    fn bound(&self, k: usize, lo: f64, hi: f64) -> f64 {
        let (n, sum) = self.entries[k];
        let size = self.size as f64;
        let rest = (self.size - n) as f64;
        // its team against a team of the strongest others, and of the weakest
        let over = sum + rest * lo - size * hi;
        let under = size * lo - sum - rest * hi;
        over.max(under).max(0.0) / size
    }

    /// Sets up level `self.level`; false when no level is left.
    fn start_level(&mut self) -> bool {
        let f = self.level;
        let m = self.entries.len();
        if f >= m || self.all_left[f] < self.need {
            return false;
        }
        self.reopen[f] = f64::INFINITY;
        let allowed = self.rule.allowed[f];
        // the two highest and lowest averages from f on, so each entry's
        // bound leaves itself out
        let avg = |k: usize| self.entries[k].1 / self.entries[k].0 as f64;
        let (mut hi, mut lo) = ([f64::MIN; 2], [f64::MAX; 2]);
        for k in f..m {
            let a = avg(k);
            if a > hi[0] {
                hi = [a, hi[0]];
            } else if a > hi[1] {
                hi[1] = a;
            }
            if a < lo[0] {
                lo = [a, lo[0]];
            } else if a < lo[1] {
                lo[1] = a;
            }
        }
        for k in f..m {
            let a = avg(k);
            let h = if a == hi[0] { hi[1] } else { hi[0] };
            let l = if a == lo[0] { lo[1] } else { lo[0] };
            // a level with one set to split gets its exact gap from the split
            let bound = if self.teams < 2 || h == f64::MIN || self.all_left[f] == self.need {
                0.0
            } else {
                self.bound(k, l, h)
            };
            self.eligible[k] = !self.gone[k] && bound <= allowed + 1e-6;
            if !self.gone[k] && !self.eligible[k] {
                self.reopen[f] = self.reopen[f].min(bound);
            }
        }
        self.left[m] = 0;
        for k in (f..m).rev() {
            self.left[k] = self.left[k + 1]
                + if self.eligible[k] {
                    self.entries[k].0
                } else {
                    0
                };
        }
        self.stack.clear();
        self.split = None;
        self.found.clear();
        self.players = self.entries[f].0;
        self.next = f + 1;
        self.last = self.all_left[f + 1] < self.need;
        let rest = PICK_STEPS.saturating_sub(self.spent);
        self.level_steps = if self.last { rest } else { rest / 2 }.max(MIN_LEVEL_STEPS);
        self.level_from = self.spent;
        // one set: its split may take the share; more: each split an eighth,
        // so a level tries more than its first set
        self.split_steps = if self.all_left[f] == self.need {
            usize::MAX
        } else {
            self.level_steps / SPLITS_A_LEVEL
        };
        self.settle = false;
        true
    }

    /// The level is over: the search is done if it found a match, else it
    /// goes on to the next level.
    fn end_level(&mut self) {
        if self.best.is_some() {
            self.phase = Phase::Done;
        } else {
            self.level += 1;
            self.phase = Phase::Level;
        }
    }

    /// The level's share is spent: pick what it found, or leave it for the
    /// next level, or (the last level) settle for the first match found,
    /// going on to the next set after a split (`in_split`).
    fn out_of_steps(&mut self, in_split: bool) {
        if self.best.is_some() {
            self.phase = Phase::Done;
        } else if !self.last {
            self.unproven = true;
            self.reopen[self.level] = f64::NEG_INFINITY;
            self.level += 1;
            self.phase = Phase::Level;
        } else {
            self.unproven = true;
            self.reopen[self.level] = f64::NEG_INFINITY;
            self.settle = true;
            self.level_steps = usize::MAX;
            if in_split {
                self.phase = Phase::Back;
            }
        }
    }

    fn share_spent(&self) -> bool {
        self.spent - self.level_from >= self.level_steps
    }

    /// Searches on, spending at most `budget` steps. Whether it stopped
    /// for want of steps (`false` when it is done).
    fn run(&mut self, budget: &mut usize) -> bool {
        loop {
            match self.phase {
                Phase::Done => return false,
                Phase::Level => {
                    let m = self.entries.len();
                    // a level's set-up looks at each entry from it on: a
                    // step for every four, at most 64
                    let cost = (1 + m.saturating_sub(self.level) / 4).min(64);
                    if *budget < cost {
                        return true;
                    }
                    *budget -= cost;
                    self.spent += cost;
                    if !self.start_level() {
                        self.phase = Phase::Done;
                    } else if !self.eligible[self.level] {
                        self.level += 1;
                    } else if self.players == self.need {
                        self.phase = Phase::Split;
                    } else {
                        self.phase = Phase::Down;
                    }
                }
                Phase::Down => {
                    if self.share_spent() {
                        self.out_of_steps(false);
                        continue;
                    }
                    if *budget == 0 {
                        return true;
                    }
                    *budget -= 1;
                    self.spent += 1;
                    let k = self.next;
                    if k >= self.entries.len() || self.players + self.left[k] < self.need {
                        self.phase = Phase::Back;
                        continue;
                    }
                    let n = self.entries[k].0;
                    let take = self.eligible[k] && self.players + n <= self.need;
                    self.stack.push((k, take));
                    self.next = k + 1;
                    if take {
                        self.players += n;
                        if self.players == self.need {
                            self.phase = Phase::Split;
                        }
                    }
                }
                Phase::Back => {
                    self.phase = Phase::Down;
                    loop {
                        match self.stack.pop() {
                            Some((k, true)) => {
                                self.players -= self.entries[k].0;
                                self.stack.push((k, false));
                                self.next = k + 1;
                                break;
                            }
                            Some((_, false)) => {}
                            None => {
                                self.end_level();
                                break;
                            }
                        }
                    }
                }
                Phase::Split => {
                    if self.share_spent() {
                        let f = self.level;
                        let within = |s: &Search| {
                            s.best
                                .as_ref()
                                .is_some_and(|b| b.1 <= self.rule.allowed[f] + 1e-9)
                        };
                        if self.last
                            && self.best.is_none()
                            && !self.split.as_ref().is_some_and(within)
                        {
                            // the last level settles: this split goes on
                            self.out_of_steps(false);
                        } else {
                            self.evaluate();
                            self.out_of_steps(true);
                        }
                        continue;
                    }
                    if self.split.is_none() {
                        let patience = self.patience();
                        if let Some(b) = &self.best {
                            // sets come with those out of patience first:
                            // none later can hold more of them, nor beat a
                            // gap of 0 with as many
                            if patience < b.patience || (patience == b.patience && b.gap == 0.0) {
                                self.end_level();
                                continue;
                            }
                        }
                        let chosen = self.chosen();
                        let es = chosen.iter().map(|&k| self.entries[k]).collect();
                        self.split = Some(Search::new(es, self.teams, self.size));
                        self.split_spent = 0;
                    }
                    let share = self.level_steps - (self.spent - self.level_from);
                    let mine = self.split_steps.saturating_sub(self.split_spent);
                    let mut steps = (*budget).min(share).min(mine);
                    let before = steps;
                    let Some(split) = self.split.as_mut() else {
                        continue;
                    };
                    let stopped = split.run(&mut steps);
                    let used = before - steps;
                    *budget -= used;
                    self.spent += used;
                    self.split_spent += used;
                    if stopped {
                        if self.share_spent() {
                            continue;
                        }
                        if self.split_spent < self.split_steps {
                            return true;
                        }
                        // this split's steps are spent: its best so far
                    }
                    self.evaluate();
                    if self.settle && self.best.is_some() {
                        self.phase = Phase::Done;
                    } else {
                        self.phase = Phase::Back;
                    }
                }
            }
        }
    }

    /// Takes the split's best (so far, if it didn't finish) as a match of
    /// the level, if it is within the allowed gap and better than the best.
    fn evaluate(&mut self) {
        let Some(split) = self.split.take() else {
            return;
        };
        let f = self.level;
        if !split.finished {
            self.unproven = true;
            self.reopen[f] = f64::NEG_INFINITY;
        }
        let Some((assign, gap)) = split.best else {
            return;
        };
        if gap > self.rule.allowed[f] + 1e-9 {
            self.reopen[f] = self.reopen[f].min(gap);
            return;
        }
        let m = Found {
            chosen: self.chosen(),
            assign,
            gap,
            patience: self.patience(),
        };
        if Self::better(&m, self.best.as_ref()) {
            self.best = Some(m.clone());
        }
        self.found.push(m);
    }

    /// Whether `m` beats `best`: it holds more entries out of patience, or
    /// as many with a smaller gap (of matches as good, the first found).
    fn better(m: &Found, best: Option<&Found>) -> bool {
        best.is_none_or(|b| m.patience > b.patience || (m.patience == b.patience && m.gap < b.gap))
    }

    /// Which entries out of patience after the level's first the set taken
    /// holds, in order.
    fn patience(&self) -> Vec<bool> {
        (self.level + 1..self.rule.patient.max(self.level + 1))
            .map(|p| self.stack.iter().any(|&(k, t)| t && k == p))
            .collect()
    }

    /// The level's first entry and the entries taken after it.
    fn chosen(&self) -> Vec<usize> {
        std::iter::once(self.level)
            .chain(self.stack.iter().filter(|&&(_, t)| t).map(|&(k, _)| k))
            .collect()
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
    /// Ratings by (lower-case name, lower-case group), each in the season
    /// it was last played in: one per player and group however queues spell
    /// the group.
    ratings: HashMap<(String, String), PlayerRating>,
    /// Holds by lower-case name, from the last [`HOLD_WINDOW`] seconds.
    pub(crate) holds: HashMap<String, Vec<Hold>>,
    /// Manual season counts by lower-case group.
    manual: HashMap<String, u32>,
    /// Duel records by lower-case name.
    duels: HashMap<String, StoredDuel>,
    monthly: Vec<String>,
    next_match: u64,
    model: Model,
    /// Bumped whenever a rating or a season changes, so a leaderboard knows
    /// to rank again.
    changes: u64,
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
            changes: 0,
            clock: (wall_unix(), Ticks(0)),
        }
    }
}

impl Book {
    /// The key a group is kept under: its name in lower case, so queues
    /// that spell it differently share its ratings and seasons.
    fn group_key(group: &str) -> String {
        group.to_ascii_lowercase()
    }

    fn seasons(&self, group: &str) -> Seasons {
        if self.monthly.iter().any(|g| g.eq_ignore_ascii_case(group)) {
            Seasons::Monthly
        } else {
            Seasons::None
        }
    }

    /// The group's season now.
    pub(crate) fn season(&self, group: &str, now: u64) -> String {
        let manual = self
            .manual
            .get(&Self::group_key(group))
            .copied()
            .unwrap_or(0);
        self.seasons(group).season_at(now, manual)
    }

    /// The player's rating row for this season: carried over from an
    /// earlier season (mean kept, uncertainty raised, placement and record
    /// again), or new.
    pub(crate) fn current(&self, key: &str, group: &str, now: u64) -> PlayerRating {
        let season = self.season(group, now);
        match self.ratings.get(&(key.to_owned(), Self::group_key(group))) {
            Some(r) if r.season == season => r.clone(),
            Some(r) => PlayerRating {
                season,
                rating: self.model.new_season(r.rating),
                games: 0,
                wins: 0,
                losses: 0,
                draws: 0,
                ..r.clone()
            },
            None => PlayerRating {
                player: key.to_owned(),
                group: group.to_owned(),
                season,
                rating: self.model.rating(),
                games: 0,
                last_played: 0,
                name: String::new(),
                wins: 0,
                losses: 0,
                draws: 0,
            },
        }
    }

    /// The rating with decay since the last rated match.
    pub(crate) fn decayed(&self, r: &PlayerRating, now: u64) -> Rating {
        if r.last_played == 0 {
            r.rating
        } else {
            self.model
                .decay(r.rating, now.saturating_sub(r.last_played))
        }
    }
}

impl Book {
    /// Every rating row of `group` (as a queue names it, case ignored), each
    /// in the season it was last played in: read-only, for leaderboards.
    pub(crate) fn rows<'a>(&'a self, group: &'a str) -> impl Iterator<Item = &'a PlayerRating> {
        let g = Self::group_key(group);
        self.ratings
            .iter()
            .filter(move |((_, k), _)| *k == g)
            .map(|(_, r)| r)
    }

    /// Goes up whenever a rating or a season changes.
    pub(crate) fn changes(&self) -> u64 {
        self.changes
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
        let won = result
            .winner
            .filter(|w| result.teams.iter().any(|(f, _)| f == w));
        for (t, team) in teams.iter().enumerate() {
            let (freq, played) = &result.teams[t];
            let outcome = match won {
                None => Outcome::Draw,
                Some(w) if w == *freq => Outcome::Win,
                Some(_) => Outcome::Loss,
            };
            for (k, (key, row, before, share)) in team.iter().enumerate() {
                let new = after
                    .as_ref()
                    .map(|a| a[t][k])
                    .filter(|_| *share >= MIN_SHARE);
                if let Some(new) = new {
                    let games = row.games + 1;
                    let [wins, losses, draws] = match outcome {
                        Outcome::Win => [1, 0, 0],
                        Outcome::Loss => [0, 1, 0],
                        Outcome::Draw => [0, 0, 1],
                    };
                    let next = PlayerRating {
                        rating: new,
                        games,
                        last_played: now,
                        name: played[k].name.clone(),
                        wins: row.wins.saturating_add(wins),
                        losses: row.losses.saturating_add(losses),
                        draws: row.draws.saturating_add(draws),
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
                    b.ratings
                        .insert((key.clone(), Book::group_key(group)), next);
                    b.changes += 1;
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
                        .get(&(key.clone(), Book::group_key(group)))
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

/// Every queue's rating group, once each, as the first queue names it.
pub(crate) fn rating_groups(zone: &mut Zone) -> Vec<String> {
    let mut gs: Vec<String> = Vec::new();
    for q in &st(zone).queues {
        if !gs.iter().any(|g| g.eq_ignore_ascii_case(&q.rating_group)) {
            gs.push(q.rating_group.clone());
        }
    }
    gs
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
        let n = b.manual.get(&Book::group_key(&group)).copied().unwrap_or(0) + 1;
        b.manual.insert(Book::group_key(&group), n);
        b.changes += 1;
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
    let patience = g
        .get_int("Matchmaking", "PatienceSeconds", PATIENCE_SECONDS as i32)
        .clamp(0, MAX_PATIENCE_SECONDS as i32) as u64;
    let monthly: Vec<String> = g
        .get("Matchmaking", "MonthlySeasons")
        .unwrap_or("")
        .split([',', ' ', '\t'])
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    super::set_matcher(
        zone,
        Arc::new(RatingMatcher::new(f64::from(gap), f64::from(per_second)).with_patience(patience)),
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
    // a group stored under two spellings keeps the row played last
    for r in snap.ratings {
        let k = (r.player.clone(), Book::group_key(&r.group));
        if book
            .ratings
            .get(&k)
            .is_none_or(|old| old.last_played <= r.last_played)
        {
            book.ratings.insert(k, r);
        }
    }
    for h in snap.holds {
        book.holds.entry(h.player.clone()).or_default().push(h);
    }
    for (g, n) in snap.manual_seasons {
        let m = book.manual.entry(Book::group_key(&g)).or_default();
        *m = (*m).max(n);
    }
    for d in snap.duel_stats {
        book.duels.insert(d.player.clone(), d);
    }
    book.writer = Some(Writer::spawn(store, Box::new(report)));
    zone.res.insert(book);
    super::set_ratings(zone, Arc::new(StoredRatings));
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

    /// A search that forgets an entry part-way (it left the queue) ends
    /// where a search of the queue without it ends, under the same rule.
    #[test]
    fn forgetting_an_entry_mid_search_is_searching_without_it() {
        let mut seed: u64 = 0x1ea7e;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            seed >> 33
        };
        let mut compared = 0;
        for case in 0..600 {
            let (teams, size) = [(2, 1), (2, 2), (2, 3), (3, 2)][case % 4];
            let n = 3 + next() as usize % 8;
            let entries: Vec<(usize, f64)> = (0..n)
                .map(|_| {
                    let p = if size > 1 && next() % 4 == 0 { 2 } else { 1 };
                    (p, (0..p).map(|_| (200 + next() % 1200) as f64).sum())
                })
                .collect();
            let allowed: Vec<f64> = (0..n).map(|i| 150.0 - i as f64 * 10.0).collect();
            let patient = next() as usize % (n + 1);
            let rule = Rule { allowed, patient };
            let gone = next() as usize % n;
            let slices = next() % 40;
            let mut s = Picking::new(entries.clone(), teams, size, rule.clone());
            for _ in 0..slices {
                let mut b = 3;
                s.run(&mut b);
            }
            if s.done() && s.found().is_some() {
                continue;
            }
            s.forget(gone);
            s.run(&mut usize::MAX.clone());
            let kept: Vec<usize> = (0..n).filter(|&k| k != gone).collect();
            let mut fresh = Picking::new(
                kept.iter().map(|&k| entries[k]).collect(),
                teams,
                size,
                Rule {
                    allowed: kept.iter().map(|&k| rule.allowed[k]).collect(),
                    patient: kept.iter().filter(|&&k| k < patient).count(),
                },
            );
            fresh.run(&mut usize::MAX.clone());
            assert!(!s.unproven && !fresh.unproven);
            let got = s.found().map(|f| (f.chosen.clone(), f.gap));
            let want = fresh
                .found()
                .map(|f| (f.chosen.iter().map(|&j| kept[j]).collect::<Vec<_>>(), f.gap));
            assert_eq!(
                got, want,
                "case {case}: {entries:?} {teams}x{size}, gone {gone}"
            );
            compared += 1;
        }
        assert!(compared > 300, "{compared}");
    }

    /// A queue whose search takes several picks: the odd player first (no
    /// even 3v3 holds them) and 30 even ones behind, for 3v3 at gap 0.
    fn a_long_search_queue(since: u64) -> (Vec<Waiting>, Vec<Vec<Option<u16>>>) {
        let waiting: Vec<Waiting> = (0..31u16)
            .map(|i| Waiting {
                players: vec![PlayerId(100 + i)],
                since: Ticks(since + u64::from(i)),
            })
            .collect();
        let ratings = (0..31u16)
            .map(|i| vec![Some(if i == 0 { 1001 } else { 2 * (300 + 17 * i) })])
            .collect();
        (waiting, ratings)
    }

    /// Makes the queue's search in progress count as having spent `steps`,
    /// as if it had run that long, without ending the level it is in.
    fn spend(m: &RatingMatcher, queue: &str, steps: usize) {
        let mut paused = m.paused.lock().unwrap();
        let s = &mut paused.get_mut(queue).unwrap().search;
        let more = steps - s.spent;
        s.spent += more;
        s.level_from += more;
    }

    /// A player who joins waits for the search in progress, until it has run
    /// SNAPSHOT_STEPS: then it gives way to a search with them.
    #[test]
    fn a_long_search_gives_way_to_newcomers_after_its_snapshot_steps() {
        let second = crate::time::TICKS_PER_SECOND;
        for (spent, gives_way) in [(SNAPSHOT_STEPS - 1, false), (SNAPSHOT_STEPS, true)] {
            let m = RatingMatcher::new(0.0, 0.0);
            let (mut waiting, mut ratings) = a_long_search_queue(0);
            let now = Ticks(10 * second);
            assert_eq!(m.pick(now, "q", 2, 3, &waiting, &ratings), None);
            spend(&m, "q", spent);
            waiting.push(Waiting {
                players: vec![PlayerId(999)],
                since: Ticks(now.0),
            });
            ratings.push(vec![Some(700)]);
            assert_eq!(
                m.pick(Ticks(now.0 + second), "q", 2, 3, &waiting, &ratings),
                None,
                "neither search is done yet"
            );
            let of = paused_players(&m, "q").unwrap();
            assert_eq!(of.contains(&PlayerId(999)), gives_way, "spent {spent}");
            assert_eq!(of.len(), if gives_way { 32 } else { 31 });
        }
    }

    /// An entry that runs out of patience during a search counts from the
    /// next one: the search in progress gives way after SNAPSHOT_STEPS.
    #[test]
    fn a_long_search_gives_way_to_entries_out_of_patience_after_its_snapshot_steps() {
        let second = crate::time::TICKS_PER_SECOND;
        for (spent, gives_way) in [(SNAPSHOT_STEPS - 1, false), (SNAPSHOT_STEPS, true)] {
            let m = RatingMatcher::new(0.0, 0.0).with_patience(60);
            let (waiting, ratings) = a_long_search_queue(0);
            assert_eq!(
                m.pick(Ticks(30 * second), "q", 2, 3, &waiting, &ratings),
                None
            );
            assert_eq!(m.paused.lock().unwrap()["q"].search.rule.patient, 0);
            spend(&m, "q", spent);
            // a minute later everyone is out of patience
            assert_eq!(
                m.pick(Ticks(90 * second), "q", 2, 3, &waiting, &ratings),
                None
            );
            let patient = m.paused.lock().unwrap()["q"].search.rule.patient;
            assert_eq!(patient > 0, gives_way, "spent {spent}: {patient}");
        }
    }
}
