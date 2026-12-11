//! `autowarp`: region auto-warps (ASSS `funky/autowarp.c`, listed as
//! `funky:autowarp`).
//!
//! A player who **enters** an eLVL region carrying an `rAWP` chunk is moved:
//!
//! - **In the arena** when the chunk names no arena (the 4-byte form, or the
//!   20-byte form with an empty name): S2C `0x32` warps them to the chunk's
//!   tile.
//! - **To another arena** when it names one: the player goes there, keeping
//!   their ship, and is warped to the tile once in (ASSS arenaman's
//!   `SendToArena`). A tile outside 1..=1023 there, such as 0, leaves them
//!   where the arena puts them.
//!
//! A coordinate below 0 keeps the player's own coordinate on that axis (the
//! tile they were on when the region was entered). Leaving a region does
//! nothing. No commands and no settings.

use oss_proto::Packet;
use oss_proto::s2c::WarpTo;

use crate::module::{Module, ModuleError};
use crate::net::SendFlags;
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

use super::game::RegionChange;

fn on_region(zone: &mut Zone, ev: &RegionChange) {
    if !ev.entering {
        return;
    }
    let Some(aw) = super::mapdata::arena_map(zone, ev.arena)
        .and_then(|m| m.regions.get(ev.region))
        .and_then(|r| r.auto_warp)
    else {
        return;
    };
    // ASSS: `aw->x < 0 ? x : aw->x`, with x the tile of the region check
    let keep = |v: i16, own: i32| if v < 0 { own as i16 } else { v };
    let (x, y) = (keep(aw.x, ev.x), keep(aw.y, ev.y));
    match aw.arena_name().filter(|n| !n.is_empty()) {
        None => {
            let mut buf = Vec::with_capacity(5);
            WarpTo { x, y }.encode(&mut buf);
            zone.send(ev.player, &buf, SendFlags::RELIABLE_URGENT);
            super::anticheat::excuse(zone, ev.player, super::anticheat::Excuse::Jump);
        }
        Some(name) => {
            // arena names are Latin-1 on the wire
            let name: String = name.iter().map(|&b| char::from(b)).collect();
            super::arenaman::send_to_arena(zone, ev.player, &name, (x, y));
        }
    }
}

/// The `autowarp` module.
pub struct AutoWarpModule;

impl Module for AutoWarpModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.on::<RegionChange>(me, Scope::Global, on_region);
        Ok(())
    }
}
