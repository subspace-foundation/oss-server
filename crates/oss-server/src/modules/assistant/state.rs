//! The private-message conversation's own limits and memory, kept in the
//! zone and lost on a restart (the money limits are the ledger's):
//!
//! - per sender: [`PMS_PER_MINUTE`] messages a minute, then one "slow down"
//!   reply and silence until the minute is over; at most [`MAX_PM_CHARS`];
//! - per sender: one request at a time;
//! - per arena: [`ARENA_REQUESTS_PER_HOUR`] requests to the provider;
//! - per sender and arena: the last [`HISTORY_TURNS`] turns for
//!   [`HISTORY_FOR`] seconds, a proposal waiting for `yes` for
//!   [`PROPOSAL_FOR`] seconds, and the lines kept for `more`;
//! - a short reply to someone who may not ask, at most every
//!   [`NOT_ALLOWED_EVERY`] seconds.
//!
//! Times are Unix seconds, given by the caller.

use std::collections::{BTreeMap, VecDeque};

use super::prompt::Turn;
use super::validate::Accepted;

pub const PMS_PER_MINUTE: usize = 6;
pub const MAX_PM_CHARS: usize = 240;
pub const ARENA_REQUESTS_PER_HOUR: usize = 30;
pub const HISTORY_TURNS: usize = 6;
pub const HISTORY_FOR: u64 = 10 * 60;
pub const PROPOSAL_FOR: u64 = 2 * 60;
pub const NOT_ALLOWED_EVERY: u64 = 10 * 60;

/// What to do with a private message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Ok,
    /// Over the limit: reply once that they should slow down.
    SlowDown,
    /// Over the limit again: say nothing.
    Ignore,
}

/// A proposal waiting for `yes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub request: String,
    pub changes: Vec<Accepted>,
    pub expires: u64,
}

#[derive(Debug, Default)]
struct Sender {
    pms: VecDeque<u64>,
    warned: bool,
    busy: bool,
    not_allowed_at: Option<u64>,
}

#[derive(Debug, Default)]
struct Talk {
    turns: VecDeque<(u64, Turn)>,
    pending: Option<Pending>,
    more: Vec<String>,
}

/// The conversation's state.
#[derive(Debug, Default)]
pub struct State {
    senders: BTreeMap<String, Sender>,
    arenas: BTreeMap<String, VecDeque<u64>>,
    talks: BTreeMap<(String, String), Talk>,
}

fn k(s: &str) -> String {
    s.to_lowercase()
}

impl State {
    /// Counts a private message from `sender`.
    pub fn take_pm(&mut self, sender: &str, now: u64) -> Gate {
        let s = self.senders.entry(k(sender)).or_default();
        while s.pms.front().is_some_and(|&t| t + 60 <= now) {
            s.pms.pop_front();
        }
        if s.pms.is_empty() {
            s.warned = false;
        }
        if s.pms.len() >= PMS_PER_MINUTE {
            if s.warned {
                return Gate::Ignore;
            }
            s.warned = true;
            return Gate::SlowDown;
        }
        s.pms.push_back(now);
        Gate::Ok
    }

    /// Starts `sender`'s request, unless one is running.
    pub fn try_begin(&mut self, sender: &str) -> bool {
        let s = self.senders.entry(k(sender)).or_default();
        !std::mem::replace(&mut s.busy, true)
    }

    pub fn end(&mut self, sender: &str) {
        if let Some(s) = self.senders.get_mut(&k(sender)) {
            s.busy = false;
        }
    }

    /// Counts a request to the provider for `arena`, unless the arena is
    /// over its hourly limit.
    pub fn try_arena_request(&mut self, arena: &str, now: u64) -> bool {
        let q = self.arenas.entry(k(arena)).or_default();
        while q.front().is_some_and(|&t| t + 3600 <= now) {
            q.pop_front();
        }
        if q.len() >= ARENA_REQUESTS_PER_HOUR {
            return false;
        }
        q.push_back(now);
        true
    }

    /// Whether to reply to someone who may not ask (then not again for a
    /// while).
    pub fn not_allowed_reply_due(&mut self, sender: &str, now: u64) -> bool {
        let s = self.senders.entry(k(sender)).or_default();
        if s.not_allowed_at
            .is_some_and(|t| t + NOT_ALLOWED_EVERY > now)
        {
            return false;
        }
        s.not_allowed_at = Some(now);
        true
    }

    fn talk(&mut self, sender: &str, arena: &str) -> &mut Talk {
        self.talks.entry((k(sender), k(arena))).or_default()
    }

    /// The turns still remembered, oldest first.
    pub fn history(&mut self, sender: &str, arena: &str, now: u64) -> Vec<Turn> {
        let t = self.talk(sender, arena);
        t.turns.retain(|(at, _)| at + HISTORY_FOR > now);
        t.turns.iter().map(|(_, turn)| turn.clone()).collect()
    }

    pub fn add_turn(&mut self, sender: &str, arena: &str, turn: Turn, now: u64) {
        let t = self.talk(sender, arena);
        t.turns.push_back((now, turn));
        while t.turns.len() > HISTORY_TURNS {
            t.turns.pop_front();
        }
    }

    /// Keeps a proposal for `yes`; true when it replaced one still waiting.
    pub fn set_pending(
        &mut self,
        sender: &str,
        arena: &str,
        request: String,
        changes: Vec<Accepted>,
        now: u64,
    ) -> bool {
        let t = self.talk(sender, arena);
        let replaced = t.pending.as_ref().is_some_and(|p| p.expires > now);
        t.pending = Some(Pending {
            request,
            changes,
            expires: now + PROPOSAL_FOR,
        });
        replaced
    }

    /// The proposal waiting for `yes`, or `Err(true)` when one expired.
    pub fn pending(&mut self, sender: &str, arena: &str, now: u64) -> Result<Pending, bool> {
        let t = self.talk(sender, arena);
        match t.pending.take() {
            Some(p) if p.expires > now => {
                t.pending = Some(p.clone());
                Ok(p)
            }
            Some(_) => Err(true),
            None => Err(false),
        }
    }

    pub fn clear_pending(&mut self, sender: &str, arena: &str) {
        self.talk(sender, arena).pending = None;
    }

    pub fn set_more(&mut self, sender: &str, arena: &str, lines: Vec<String>) {
        self.talk(sender, arena).more = lines;
    }

    /// The lines kept for `more`, taken.
    pub fn take_more(&mut self, sender: &str, arena: &str) -> Vec<String> {
        std::mem::take(&mut self.talk(sender, arena).more)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn six_a_minute_then_one_warning_then_silence() {
        let mut s = State::default();
        for i in 0..PMS_PER_MINUTE as u64 {
            assert_eq!(s.take_pm("Nova", i), Gate::Ok);
        }
        assert_eq!(s.take_pm("nova", 10), Gate::SlowDown);
        assert_eq!(s.take_pm("NOVA", 11), Gate::Ignore);
        assert_eq!(s.take_pm("Vega", 11), Gate::Ok, "per sender");
        assert_eq!(s.take_pm("Nova", 70), Gate::Ok, "a minute later");
    }

    #[test]
    fn one_request_at_a_time_and_thirty_an_hour_per_arena() {
        let mut s = State::default();
        assert!(s.try_begin("Nova"));
        assert!(!s.try_begin("nova"));
        s.end("Nova");
        assert!(s.try_begin("Nova"));
        for _ in 0..ARENA_REQUESTS_PER_HOUR {
            assert!(s.try_arena_request("duel", 0));
        }
        assert!(!s.try_arena_request("Duel", 10));
        assert!(s.try_arena_request("other", 10));
        assert!(s.try_arena_request("duel", 3600));
    }

    #[test]
    fn memory_expires() {
        let mut s = State::default();
        for i in 0..8 {
            s.add_turn(
                "Nova",
                "duel",
                Turn {
                    request: i.to_string(),
                    answer: String::new(),
                },
                0,
            );
        }
        let h = s.history("Nova", "duel", 1);
        assert_eq!(h.len(), HISTORY_TURNS);
        assert_eq!(h[0].request, "2");
        assert!(s.history("Nova", "duel", HISTORY_FOR).is_empty());

        assert!(!s.set_pending("Nova", "duel", "r".into(), Vec::new(), 0));
        assert!(
            s.set_pending("Nova", "duel", "r2".into(), Vec::new(), 1),
            "replaced a waiting one"
        );
        assert_eq!(
            s.pending("Nova", "duel", 2).map(|p| p.request),
            Ok("r2".into())
        );
        assert_eq!(
            s.pending("Nova", "duel", 1 + PROPOSAL_FOR),
            Err(true),
            "expired"
        );
        assert_eq!(
            s.pending("Nova", "duel", 1 + PROPOSAL_FOR),
            Err(false),
            "and gone"
        );

        assert!(s.not_allowed_reply_due("Rho", 0));
        assert!(!s.not_allowed_reply_due("rho", NOT_ALLOWED_EVERY - 1));
        assert!(s.not_allowed_reply_due("Rho", NOT_ALLOWED_EVERY));
    }
}
