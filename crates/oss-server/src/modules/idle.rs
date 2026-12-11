//! `idle`: who is idle, and who is Available (ASSS `core/idle.c`).
//!
//! Each player's last activity is the last of:
//!
//! - these game packets: arena request, chat, spectate request, team
//!   change, ship change, brick;
//! - a position packet carrying a weapon, when its time stamp is a multiple
//!   of 8 (ASSS samples firing, so a held trigger counts but drifting
//!   doesn't);
//! - chat-client commands `GO`, `CHANGEFREQ` and `SEND`.
//!
//! A player is **idle** after 120 seconds with none (ASSS's `IDLE_TIME`, not
//! a setting). One who has done nothing at all yet is idle too, as ASSS's
//! zeroed `lastActive` makes them. Each player is also **Available** until
//! they say otherwise with `?notavailable`.
//!
//! Commands, with ASSS's replies and help texts (ASSS's texts for
//! `?actives` and `?specactives` show each other's syntax line; they are
//! kept as they are):
//!
//! - `?available` / `?av`, `?notavailable` / `?nav`;
//! - `?idles`: players in the arena, in spectator mode, idle;
//! - `?actives`: Available players in the arena not idle, or in a ship;
//! - `?specactives`: Available players in the arena not idle, in spectator
//!   mode.
//!
//! The lists count every player playing in the arena, fake ones included,
//! in player-table order, as ASSS's `FOR_EACH_PLAYER` does. Other modules
//! use [`Idle`] (ASSS `Iidle`: `GetIdle`, `ResetIdle`, `isAvailable`).

use std::sync::Arc;

use oss_proto::Packet;
use oss_proto::c2s;
use oss_proto::position::C2SPosition;

use crate::commands::Invocation;
use crate::module::{Module, ModuleError};
use crate::player::{ClientKind, PlayerId, PlayerStatus};
use crate::registry::{Owner, Scope};
use crate::time::Ticks;
use crate::zone::Zone;

use super::chat::{message, wrapped_message};
use super::chatnet::ChatNetCommand;

/// Seconds without activity after which a player is idle (ASSS `IDLE_TIME`).
pub const IDLE_TIME: u64 = 120;

/// Idle times and availability, for other modules (ASSS `Iidle`).
pub trait Idle: Send + Sync {
    /// ASSS `GetIdle`: seconds since `p` last did anything (`u64::MAX` for a
    /// player who has done nothing yet).
    fn idle_seconds(&self, zone: &Zone, p: PlayerId) -> u64;
    /// ASSS `ResetIdle`: counts `p` as active now.
    fn reset(&self, zone: &mut Zone, p: PlayerId);
    /// ASSS `isAvailable`: playing, not a fake player, and not marked Not
    /// Available.
    fn is_available(&self, zone: &Zone, p: PlayerId) -> bool;
}

#[derive(Default)]
struct PlayerIdle {
    last: Option<Ticks>,
    not_available: bool,
}

/// See [`Idle::idle_seconds`].
pub fn idle_seconds(zone: &Zone, p: PlayerId) -> u64 {
    let last = zone
        .players
        .get(p)
        .and_then(|x| x.ext.get::<PlayerIdle>())
        .and_then(|d| d.last);
    match last {
        Some(t) => zone.now().since(t) / 100,
        None => u64::MAX,
    }
}

/// See [`Idle::reset`].
pub fn reset(zone: &mut Zone, p: PlayerId) {
    let now = zone.now();
    if let Some(x) = zone.players.get_mut(p) {
        x.ext.get_or_default::<PlayerIdle>().last = Some(now);
    }
}

fn not_available(zone: &Zone, p: PlayerId) -> bool {
    zone.players
        .get(p)
        .and_then(|x| x.ext.get::<PlayerIdle>())
        .is_some_and(|d| d.not_available)
}

/// See [`Idle::is_available`].
pub fn is_available(zone: &Zone, p: PlayerId) -> bool {
    zone.players
        .get(p)
        .is_some_and(|x| x.status == PlayerStatus::Playing && x.kind != ClientKind::Fake)
        && !not_available(zone, p)
}

struct IdleImpl;

impl Idle for IdleImpl {
    fn idle_seconds(&self, zone: &Zone, p: PlayerId) -> u64 {
        idle_seconds(zone, p)
    }
    fn reset(&self, zone: &mut Zone, p: PlayerId) {
        reset(zone, p);
    }
    fn is_available(&self, zone: &Zone, p: PlayerId) -> bool {
        is_available(zone, p)
    }
}

fn on_position(zone: &mut Zone, p: PlayerId, pkt: &[u8]) {
    let Ok(pos) = C2SPosition::decode(pkt) else {
        return;
    };
    if pos.weapon.kind() != 0 && pos.time & 7 == 0 {
        reset(zone, p);
    }
}

fn set_available(zone: &mut Zone, p: PlayerId, available: bool) {
    if let Some(x) = zone.players.get_mut(p) {
        x.ext.get_or_default::<PlayerIdle>().not_available = !available;
    }
}

const AVAILABLE_HELP: &str = "Targets: self\nSyntax:\n  ?available\nCommand Aliases:\n  ?av\nMarks you as Available. Certain games require you to be Available to be picked.\n";
const NOTAVAILABLE_HELP: &str = "Targets: self\nSyntax:\n  ?notavailable\nCommand Aliases:\n  ?nav\nMarks you as Not Available. Certain games will prevent you from being picked when Not Available.\n";
const ACTIVES_HELP: &str = "Targets: arena\nSyntax:\n  ?specactives\nLists everyone who is Available and not Idle.\nSee Also:\n  ?idles ?specactives\n";
const IDLES_HELP: &str =
    "Targets: arena\nSyntax:\n  ?idles\nLists everyone who is Idle.\nSee Also:\n  ?actives\n";
const SPECACTIVES_HELP: &str = "Targets: arena\nSyntax:\n  ?actives\nLists everyone who is Available, in Spectator Mode, and not Idle.\nSee Also:\n  ?idles ?actives\n";

fn c_available(zone: &mut Zone, inv: &Invocation<'_>) {
    set_available(zone, inv.sender, true);
    message(zone, inv.sender, "Marked as Available.");
}

fn c_notavailable(zone: &mut Zone, inv: &Invocation<'_>) {
    set_available(zone, inv.sender, false);
    message(zone, inv.sender, "Marked as Not Available.");
}

/// Sends `head` with the count of the players in the sender's arena for
/// whom `pick` holds (given idle seconds and whether in spectator mode),
/// then their names.
fn list(zone: &mut Zone, inv: &Invocation<'_>, what: &str, pick: impl Fn(u64, bool, bool) -> bool) {
    let Some(arena) = zone.players.get(inv.sender).and_then(|p| p.arena) else {
        return;
    };
    let names: Vec<String> = zone
        .players
        .iter()
        .filter(|x| x.status == PlayerStatus::Playing && x.arena == Some(arena))
        .filter(|x| {
            let idle = idle_seconds(zone, x.id);
            pick(idle, x.ship.is_spec(), !not_available(zone, x.id))
        })
        .map(|x| x.name.clone())
        .collect();
    let aname = zone
        .arenas
        .get(arena)
        .map(|a| a.name.clone())
        .unwrap_or_default();
    message(
        zone,
        inv.sender,
        &format!("Arena '{aname}': {} {what}", names.len()),
    );
    let text = names.join(", ");
    if !text.is_empty() {
        wrapped_message(zone, inv.sender, &text);
    }
}

fn c_idles(zone: &mut Zone, inv: &Invocation<'_>) {
    list(zone, inv, "idle", |idle, spec, _| spec && idle >= IDLE_TIME);
}

fn c_actives(zone: &mut Zone, inv: &Invocation<'_>) {
    list(zone, inv, "active", |idle, spec, avail| {
        avail && (idle < IDLE_TIME || !spec)
    });
}

fn c_specactives(zone: &mut Zone, inv: &Invocation<'_>) {
    list(zone, inv, "active in spec", |idle, spec, avail| {
        avail && idle < IDLE_TIME && spec
    });
}

/// The `idle` module.
pub struct IdleModule;

impl Module for IdleModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        for kind in [
            c2s::kind::GO_ARENA,
            c2s::kind::CHAT,
            c2s::kind::SPEC_REQUEST,
            c2s::kind::SET_FREQ,
            c2s::kind::SET_SHIP,
            c2s::kind::DROP_BRICK,
        ] {
            zone.on_packet(me, kind, |z, p, _| reset(z, p));
        }
        zone.on_packet(me, c2s::kind::POSITION, on_position);
        zone.on::<ChatNetCommand>(me, Scope::Global, |z, ev| {
            if matches!(ev.command.as_str(), "GO" | "CHANGEFREQ" | "SEND") {
                reset(z, ev.player);
            }
        });
        for (name, help, f) in [
            (
                "notavailable",
                NOTAVAILABLE_HELP,
                c_notavailable as fn(&mut Zone, &Invocation<'_>),
            ),
            ("nav", NOTAVAILABLE_HELP, c_notavailable),
            ("available", AVAILABLE_HELP, c_available),
            ("av", AVAILABLE_HELP, c_available),
            ("idles", IDLES_HELP, c_idles),
            ("actives", ACTIVES_HELP, c_actives),
            ("specactives", SPECACTIVES_HELP, c_specactives),
        ] {
            zone.add_command(me, name, None, Some(help), f);
        }
        zone.reg
            .provide::<dyn Idle>(me, Scope::Global, Arc::new(IdleImpl));
        Ok(())
    }
}
