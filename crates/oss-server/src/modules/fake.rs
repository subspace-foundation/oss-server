//! `fake`: players the zone drives itself (ASSS `core/fake.c`, `fake-2`).
//!
//! [`Fake::create`] makes a player of kind [`ClientKind::Fake`] in an arena,
//! in a ship and team, and announces it there as a player entering: game
//! clients get the player-entering packet, chat clients `ENTERING:` (chatnet
//! turns the one into the other). It has no connection, so nothing is ever
//! sent to it. [`Fake::end`] announces it leaving (`LEAVING:` for chat
//! clients) and frees its slot. Modules such as autoturret and record build
//! on these.
//!
//! As in ASSS:
//!
//! - the name is cut to 20 characters, the squad is empty, and the client
//!   name is `<internal fake player>`;
//! - creating logs `{arena} [name] fake player created`, ending logs
//!   `fake player destroyed`, and ending one that is not playing in an arena
//!   logs a warning first;
//! - `end` refuses players that are not fake.
//!
//! Commands, without help text, as in ASSS: `?makefake <name>` makes one in
//! the sender's arena, as a spectator on frequency 9999; `?killfake`, sent
//! privately to a player, ends them if they are fake.
//!
//! Unloading the module ends the fake players it made, so none outlive it.
//! ASSS's `SET_SEND_DAMAGE` has no counterpart: that flag only matters to a
//! player with a connection.

use std::collections::BTreeSet;
use std::sync::Arc;

use oss_proto::Packet;
use oss_proto::s2c::PlayerLeaving;

use crate::arena::ArenaId;
use crate::commands::{Invocation, Target};
use crate::module::{Module, ModuleError};
use crate::net::SendFlags;
use crate::player::{ClientKind, PlayerId, PlayerStatus, Ship};
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

/// ASSS's name length for a fake player (`strncpy(p->pkt.name, name, 20)`).
const NAME_LEN: usize = 20;

/// Fake players, for other modules (ASSS `Ifake`).
pub trait Fake: Send + Sync {
    /// ASSS `CreateFakePlayer`: a fake player named `name` in `arena`, in
    /// `ship` on `freq`. None if the zone has no free player slot.
    fn create(
        &self,
        zone: &mut Zone,
        name: &str,
        arena: ArenaId,
        ship: Ship,
        freq: u16,
    ) -> Option<PlayerId>;

    /// ASSS `EndFaked`: takes the fake player `p` out of its arena and the
    /// zone. False, doing nothing, if `p` is no fake player.
    fn end(&self, zone: &mut Zone, p: PlayerId) -> bool;
}

/// The fake players made through this module, so unloading can end them.
#[derive(Default)]
struct Made(BTreeSet<PlayerId>);

/// See [`Fake::create`].
pub fn create(
    zone: &mut Zone,
    name: &str,
    arena: ArenaId,
    ship: Ship,
    freq: u16,
) -> Option<PlayerId> {
    let id = super::core::new_connection(zone, ClientKind::Fake, None)?;
    let name: String = name.chars().take(NAME_LEN).collect();
    if let Some(p) = zone.players.get_mut(id) {
        p.name = name.clone();
        p.send_name = name.clone();
        p.squad = String::new();
        p.client_name = "<internal fake player>".into();
        p.ship = ship;
        p.freq = freq;
        p.arena = Some(arena);
        p.status = PlayerStatus::Playing;
    }
    super::arenaman::announce_zone_player(zone, id);
    zone.res.get_or_default::<Made>().0.insert(id);
    let aname = zone
        .arenas
        .get(arena)
        .map(|a| a.name.clone())
        .unwrap_or_default();
    tracing::info!(target: "fake", "{{{aname}}} [{name}] fake player created");
    Some(id)
}

/// See [`Fake::end`].
pub fn end(zone: &mut Zone, pid: PlayerId) -> bool {
    let Some(p) = zone.players.get(pid) else {
        return false;
    };
    if p.kind != ClientKind::Fake {
        return false;
    }
    let (arena, name) = (p.arena, p.name.clone());
    if p.status != PlayerStatus::Playing || arena.is_none() {
        tracing::warn!(target: "fake", pid = pid.0, name = %name, "fake player with bad status");
    }
    let aname = match arena {
        Some(a) => {
            let mut buf = Vec::with_capacity(3);
            PlayerLeaving { pid: pid.0 as i16 }.encode(&mut buf);
            zone.send_to_arena(a, Some(pid), &buf, SendFlags::RELIABLE);
            zone.arenas
                .get(a)
                .map(|a| a.name.clone())
                .unwrap_or_default()
        }
        None => "???".into(),
    };
    tracing::info!(target: "fake", "{{{aname}}} [{name}] fake player destroyed");
    if let Some(m) = zone.res.get_mut::<Made>() {
        m.0.remove(&pid);
    }
    super::core::free_player(zone, pid);
    true
}

struct FakeImpl;

impl Fake for FakeImpl {
    fn create(
        &self,
        zone: &mut Zone,
        name: &str,
        arena: ArenaId,
        ship: Ship,
        freq: u16,
    ) -> Option<PlayerId> {
        create(zone, name, arena, ship, freq)
    }

    fn end(&self, zone: &mut Zone, p: PlayerId) -> bool {
        end(zone, p)
    }
}

fn c_makefake(zone: &mut Zone, inv: &Invocation<'_>) {
    let Some(arena) = zone.players.get(inv.sender).and_then(|p| p.arena) else {
        return;
    };
    create(zone, inv.params, arena, Ship::SPEC, 9999);
}

fn c_killfake(zone: &mut Zone, inv: &Invocation<'_>) {
    if let Target::Player(p) = inv.target {
        end(zone, p);
    }
}

/// The `fake` module.
pub struct FakeModule;

impl Module for FakeModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.reg
            .provide::<dyn Fake>(me, Scope::Global, Arc::new(FakeImpl));
        zone.add_command(me, "makefake", None, None, c_makefake);
        zone.add_command(me, "killfake", None, None, c_killfake);
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        let made = zone.res.remove::<Made>().unwrap_or_default();
        for p in made.0 {
            end(zone, p);
        }
    }
}
