//! Queue holds after leaving a match or failing a ready check.
//!
//! The default, [`NoHolds`], holds nobody.

use super::{HoldKind, Holds};
use crate::registry::Owner;
use crate::zone::Zone;

/// Holds nobody.
pub struct NoHolds;

impl Holds for NoHolds {
    fn hold_left(&self, _zone: &mut Zone, _name: &str) -> u32 {
        0
    }
    fn record(&self, _zone: &mut Zone, _name: &str, _kind: HoldKind) {}
}

/// Installs the default holds (the module starts with them already).
pub(crate) fn install(_zone: &mut Zone, _me: Owner) {}
