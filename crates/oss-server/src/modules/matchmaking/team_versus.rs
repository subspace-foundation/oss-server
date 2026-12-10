//! The built-in `team_versus` game mode.
//!
//! For now it only plays out the clock: a match ends at its queue's time
//! limit, as a draw that isn't rated.

use std::sync::Arc;

use super::{MatchInfo, Mode};
use crate::registry::Owner;
use crate::zone::Zone;

/// The mode's name, as a queue's `Mode` gives it.
pub const NAME: &str = "team_versus";

struct TeamVersus;

impl Mode for TeamVersus {
    fn start(&self, _zone: &mut Zone, _m: &MatchInfo) {}
}

/// Registers the mode.
pub(crate) fn install(zone: &mut Zone, _me: Owner) {
    super::register_mode(zone, NAME, Arc::new(TeamVersus));
}
