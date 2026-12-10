//! Queue holds after leaving a match or failing a ready check.
//!
//! [`StoredHolds`], installed when the module loads:
//!
//! - **Not readying** (or not arriving) in time: held [`NOT_READY_SECS`]
//!   (3 minutes).
//! - **Leaving** a match for good: held 5 minutes, then 15, then 60 for
//!   each further leave within 24 hours ([`LEAVE_SECS`]).
//! - **No hold** for leaving once the match's outcome is decided.
//!
//! Holds are kept in the matchmaking store, so they last through a restart;
//! `?next` tells a held player how long is left. Staff end a player's
//! holds with `?mm hold clear <name>`; they stay on record, and still count
//! toward the next leave's hold. [`NoHolds`] holds nobody.

use std::sync::Arc;

use oss_mm::store::{Hold, Write};

use super::matcher::{HOLD_WINDOW, book, submit, unix};
use super::queue::say;
use super::{HoldKind, Holds};
use crate::player::PlayerId;
use crate::registry::Owner;
use crate::zone::Zone;

/// Seconds held for not arriving or not readying.
pub const NOT_READY_SECS: u64 = 180;

/// Seconds held for leaving: the first leave within 24 hours, the second,
/// and the third and after.
pub const LEAVE_SECS: [u64; 3] = [5 * 60, 15 * 60, 60 * 60];

/// Holds nobody.
pub struct NoHolds;

impl Holds for NoHolds {
    fn hold_left(&self, _zone: &mut Zone, _name: &str) -> u32 {
        0
    }
    fn record(&self, _zone: &mut Zone, _name: &str, _kind: HoldKind) {}
}

/// Holds kept in the matchmaking store.
pub struct StoredHolds;

/// Forgets holds that are over and older than the escalation window.
fn prune(zone: &mut Zone, key: &str, now: u64) {
    let b = book(zone);
    if let Some(hs) = b.holds.get_mut(key) {
        hs.retain(|h| h.until > now || h.at + HOLD_WINDOW > now);
        if hs.is_empty() {
            b.holds.remove(key);
        }
    }
}

impl Holds for StoredHolds {
    fn hold_left(&self, zone: &mut Zone, name: &str) -> u32 {
        let now = unix(zone);
        let key = name.to_ascii_lowercase();
        prune(zone, &key, now);
        book(zone).holds.get(&key).map_or(0, |hs| {
            hs.iter()
                .map(|h| h.until.saturating_sub(now))
                .max()
                .unwrap_or(0)
                .min(u64::from(u32::MAX)) as u32
        })
    }

    fn record(&self, zone: &mut Zone, name: &str, kind: HoldKind) {
        let now = unix(zone);
        let key = name.to_ascii_lowercase();
        prune(zone, &key, now);
        let (secs, reason) = match kind {
            HoldKind::NotReady => (NOT_READY_SECS, "not_ready"),
            HoldKind::Left { decided: true } => return,
            HoldKind::Left { decided: false } => {
                let before = book(zone).holds.get(&key).map_or(0, |hs| {
                    hs.iter()
                        .filter(|h| h.reason == "left" && h.at + HOLD_WINDOW > now)
                        .count()
                });
                (LEAVE_SECS[before.min(LEAVE_SECS.len() - 1)], "left")
            }
        };
        let hold = Hold {
            player: key.clone(),
            at: now,
            until: now + secs,
            reason: reason.to_owned(),
        };
        book(zone).holds.entry(key).or_default().push(hold.clone());
        submit(zone, Write::Hold(hold));
    }
}

/// Ends `name`'s running holds. Returns whether they had one.
pub fn clear(zone: &mut Zone, name: &str) -> bool {
    let now = unix(zone);
    let key = name.to_ascii_lowercase();
    let mut had = false;
    if let Some(hs) = book(zone).holds.get_mut(&key) {
        for h in hs.iter_mut().filter(|h| h.until > now) {
            h.until = now;
            had = true;
        }
    }
    submit(zone, Write::ClearHolds(key, now));
    had
}

fn mm_hold(zone: &mut Zone, sender: PlayerId, args: &str) {
    let mut words = args.split_whitespace();
    let (Some(verb), Some(name)) = (words.next(), words.next()) else {
        say(zone, sender, "Usage: ?mm hold clear <name>");
        return;
    };
    if !verb.eq_ignore_ascii_case("clear") {
        say(zone, sender, "Usage: ?mm hold clear <name>");
        return;
    }
    let text = if clear(zone, name) {
        format!("{name}'s hold is cleared.")
    } else {
        format!("{name} has no hold.")
    };
    say(zone, sender, &text);
}

/// Installs the stored holds and `?mm hold`.
pub(crate) fn install(zone: &mut Zone, _me: Owner) {
    super::set_holds(zone, Arc::new(StoredHolds));
    super::register_mm_command(zone, "hold", "clear <name>", Arc::new(mm_hold));
}
