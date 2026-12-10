//! How teams are picked from a queue's waiting entries.
//!
//! The default, [`FirstCome`], takes the longest-waiting entries that fill
//! every team, keeping each group on one team, and ignores ratings.

use super::{Matcher, Waiting};
use crate::registry::Owner;
use crate::time::Ticks;
use crate::zone::Zone;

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

/// Installs the default matcher (the module starts with it already).
pub(crate) fn install(_zone: &mut Zone, _me: Owner) {}
