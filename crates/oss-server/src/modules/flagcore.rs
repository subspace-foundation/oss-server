//! `flagcore`: flag state, flag packets and the flag-game interface (ASSS
//! `flagcore.c`).
//!
//! Flagcore keeps every flag's state (none, carried, on the map) and turns
//! state changes into the right client packets. The rules of a particular
//! game (where flags spawn, what happens when one is dropped, when a team
//! wins) come from a [`FlagGame`] attached to the arena, e.g. the warzone
//! game in [`super::fg_wz`] or the turf game in [`super::fg_turf`].
//!
//! Carry modes follow ASSS: [`CARRY_NONE`] is a turf game (flags never leave
//! the map, only their owner changes), [`CARRY_ALL`] lets a player carry any
//! number, and `n >= 2` lets a player carry `n - 1`. The mode is also forced
//! into the arena's `Flag:CarryFlags` client setting.
//!
//! # Flags another module places
//!
//! [`spawn_flag`] lets another module (a quest's `spawn_flag` action) put a
//! flag on the map of an arena that has no flag game. Flagcore then runs
//! that flag itself, with no win and no game to end:
//!
//! - touching it takes it at once ([`FlagGain`], [`GainHow::Pickup`]);
//! - a kill passes every flag the victim carried to the killer, as in
//!   [`CARRY_ALL`] ([`FlagLost`] then [`FlagGain`], [`GainHow::Kill`]);
//! - a drop, a ship or frequency change, or leaving the arena puts each flag
//!   the player carried, neutral, on the nearest empty tile to where they
//!   were that has no other flag and no no-flag-drops region ([`FlagLost`]
//!   then [`FlagOnMap`]). The search goes outward from the carrier over
//!   tiles a ship can pass ([`reachable_tiles`]), so the flag never lands
//!   beyond a wall, and it takes the first empty tile outside the ship's
//!   touch box: a client touches a flag its ship's box (its radius plus a
//!   pixel, each way from its centre) overlaps, worked out here from the
//!   largest `<ship>:Radius` in the arena, so a player who stays put does
//!   not take the flag straight back. A safe-zone tile is passed over, not
//!   landed on, so a drop in a safe zone lands just outside it. With no such
//!   tile within 64 tiles, the flag lands under the carrier and a warning
//!   is logged;
//! - [`flag_reset`] takes every flag off its carrier ([`FlagLost`]) and off
//!   the map, with no victory packet, no [`FlagReset`] and no end of the
//!   stats game.
//!
//! An arena with a flag game attached owns every flag in it, so
//! [`spawn_flag`] refuses there and changes nothing, also before the game
//! has started and when its start failed. A game put in charge later with
//! [`replace_game`] first takes these flags back as [`flag_reset`] does.
//!
//! With no flag game there is no carry mode, so flagcore forces nothing into
//! the client settings: the clients use the arena's own `Flag:CarryFlags`
//! and `Flag:FlagDropDelay`. `Flag:CarryFlags` should let flags be carried
//! (1, or `n >= 2`) so the clients treat such a flag as one to pick up and
//! carry; flagcore itself applies no carry limit to these flags. The
//! clients time `Flag:FlagDropDelay` (0 = never) and send the drop when it
//! runs out; flagcore places the flag then.
//!
//! # Flags another module holds
//!
//! In an arena with a flag game, another module (the quest host) can put
//! flags of its own on the map beside the game's, in slots the game does not
//! use: it marks the slot with [`hold_flag`] before placing the flag with
//! [`set_flag`], and gives it back with [`release_flag`] once the flag is off
//! the map. The game never sees a held flag:
//!
//! - [`count_freq_flags`] and [`count_player_flags`] leave it out, so team
//!   flag counts, flag rewards and the carry limit are the game's flags only;
//! - touching it takes it at once, whatever the carry limit, and a drop, a
//!   ship or frequency change, or leaving puts it on the nearest free tile
//!   as for a flag in an arena with no game (above), not where the game
//!   would;
//! - a kill passes it to the killer, outside the carry limit; a kill by a
//!   fake player (a quest NPC, say) drops it near the victim instead, so no
//!   NPC walks off with it;
//! - [`flag_reset`] leaves it where it is (on the map or with its carrier)
//!   and tells the clients again after the victory packet, which clears
//!   every flag on a client;
//! - the warzone game ([`super::fg_wz`]) leaves it out of its win: it does
//!   not count it, and its landing does not restart the win countdown.
//!
//! - the kill points for carried and killed flags (`Kill:PointsPerCarriedFlag`,
//!   `Kill:PointsPerKilledFlag`) leave it out.
//!
//! [`FlagGain`], [`FlagLost`] and [`FlagOnMap`] still fire for it. In an
//! arena with no flag game, every flag is flagcore's own, so the marks
//! change only the counts and a fake player's kill (the flag is dropped
//! near the victim there too); [`flag_reset`] takes held flags back with
//! the rest. A turf
//! arena ([`CARRY_NONE`]) holds no flags. A game put in charge later with
//! [`replace_game`] takes held flags off the map and drops the marks. The
//! clients still apply `Flag:CarryFlags` themselves, counting held flags
//! with the game's.

use std::collections::BTreeSet;
use std::sync::Arc;

use oss_proto::Packet;
use oss_proto::c2s;
use oss_proto::s2c::{FlagDrop, FlagLocation, FlagPickup, FlagVictory, TurfFlags};

use crate::arena::ArenaId;
use crate::clientset::OverrideKey;
use crate::module::{Module, ModuleError};
use crate::net::SendFlags;
use crate::player::{ClientKind, PlayerId, PlayerStatus};
use crate::registry::{Event, Owner, Scope};
use crate::time::Ticks;
use crate::zone::Zone;

use super::clientset::ClientSettings;
use super::core::{Action, NewPlayer, PlayerAction};
use super::game::{KillAnnounced, ShipFreqChange};

/// Most flags an arena can have.
pub const MAX_FLAGS: usize = 255;
/// Turf game: flags stay on the map.
pub const CARRY_NONE: i32 = 0;
/// Players carry any number of flags.
pub const CARRY_ALL: i32 = 1;
/// Ticks between turf ownership broadcasts.
const TURF_UPDATE_DELAY: u64 = 3000;
/// Ticks after an ownership change before the packet goes out, so a burst
/// of changes becomes one packet (ASSS re-arms its timer with this delay).
const TURF_CHANGE_DELAY: u64 = 100;
/// How often the turf sender looks at whether a packet is due.
const TURF_TICK: u64 = 10;

/// Where a flag is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FlagState {
    /// Not in play.
    #[default]
    None,
    /// Carried by a player.
    Carried,
    /// Lying on the map.
    OnMap,
}

/// One flag (ASSS `FlagInfo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlagInfo {
    /// State.
    pub state: FlagState,
    /// Carrier, when carried.
    pub carrier: Option<PlayerId>,
    /// Tile x (on map), or where it was.
    pub x: i16,
    /// Tile y.
    pub y: i16,
    /// Owning frequency (-1 = neutral).
    pub freq: i16,
}

impl Default for FlagInfo {
    fn default() -> Self {
        Self {
            state: FlagState::None,
            carrier: None,
            x: -1,
            y: -1,
            freq: -1,
        }
    }
}

impl FlagInfo {
    /// A slot that has been reserved but never set. ASSS's `ensure_space`
    /// zero-fills, so an untouched flag reads back as freq 0 at (0, 0)
    /// rather than as the neutral -1 that [`FlagInfo::default`] gives.
    pub fn blank() -> Self {
        Self {
            state: FlagState::None,
            carrier: None,
            x: 0,
            y: 0,
            freq: 0,
        }
    }

    /// A flag on the map at `(x, y)` owned by `freq`.
    pub fn on_map(x: i16, y: i16, freq: i16) -> Self {
        Self {
            state: FlagState::OnMap,
            carrier: None,
            x,
            y,
            freq,
        }
    }

    /// A flag carried by `player`.
    pub fn carried(player: PlayerId) -> Self {
        Self {
            state: FlagState::Carried,
            carrier: Some(player),
            // zeros, not the neutral -1: a carried flag has no position,
            // and this is what the flag games pass, so a module reading one
            // back sees what it does under ASSS
            ..Self::blank()
        }
    }
}

/// How a player gained a flag (ASSS `FLAGGAIN_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GainHow {
    /// Picked up from the map.
    Pickup,
    /// Took it from a carrier they killed.
    Kill,
    /// Anything else.
    Other,
}

/// Why a carrier lost a flag (ASSS `CLEANUP_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cleanup {
    /// Dropped normally (flag timer).
    Dropped,
    /// Dropped in a safe zone.
    InSafe,
    /// Changed ship.
    ShipChange,
    /// Changed frequency.
    FreqChange,
    /// Left the arena.
    LeftArena,
    /// Killed; flags went to the killer.
    KillNormal,
    /// Team-killed.
    KillTk,
    /// Killed, but the killer couldn't carry more.
    KillCantCarry,
    /// Killed by a fake player.
    KillFake,
    /// Anything else.
    Other,
}

/// The rules of a flag game, attached per arena (ASSS `Iflaggame`).
pub trait FlagGame: Send + Sync {
    /// The arena was created: set the carry mode, reserve and place flags.
    fn init(&self, zone: &mut Zone, arena: ArenaId);
    /// A player touched flag `fid`, which is on the map.
    fn flag_touch(&self, zone: &mut Zone, arena: ArenaId, player: PlayerId, fid: usize);
    /// Flag `fid` left `carrier` (whose frequency was `freq`) for `reason`;
    /// the game decides where it goes. The flag is in state `None`.
    fn cleanup(
        &self,
        zone: &mut Zone,
        arena: ArenaId,
        fid: usize,
        reason: Cleanup,
        carrier: PlayerId,
        freq: i16,
    );
}

/// ASSS `CB_FLAGGAIN`.
#[derive(Debug, Clone, Copy)]
pub struct FlagGain {
    /// Arena.
    pub arena: ArenaId,
    /// Player.
    pub player: PlayerId,
    /// Flag id.
    pub fid: usize,
    /// How.
    pub how: GainHow,
}

impl Event for FlagGain {
    fn arena(&self) -> Option<ArenaId> {
        Some(self.arena)
    }
}

/// ASSS `CB_FLAGLOST`.
#[derive(Debug, Clone, Copy)]
pub struct FlagLost {
    /// Arena.
    pub arena: ArenaId,
    /// Former carrier.
    pub player: PlayerId,
    /// Flag id.
    pub fid: usize,
    /// Why.
    pub reason: Cleanup,
}

impl Event for FlagLost {
    fn arena(&self) -> Option<ArenaId> {
        Some(self.arena)
    }
}

/// ASSS `CB_FLAGONMAP`: a flag was placed (or a turf flag changed owner).
#[derive(Debug, Clone, Copy)]
pub struct FlagOnMap {
    /// Arena.
    pub arena: ArenaId,
    /// Flag id.
    pub fid: usize,
    /// Tile x (-1 for turf flags).
    pub x: i16,
    /// Tile y.
    pub y: i16,
    /// Owner.
    pub freq: i16,
}

impl Event for FlagOnMap {
    fn arena(&self) -> Option<ArenaId> {
        Some(self.arena)
    }
}

/// ASSS `CB_FLAGRESET`: the flag game ended (`freq` won `points`; -1 for a
/// plain reset).
#[derive(Debug, Clone, Copy)]
pub struct FlagReset {
    /// Arena.
    pub arena: ArenaId,
    /// Winning frequency, or -1.
    pub freq: i16,
    /// Points.
    pub points: i32,
}

impl Event for FlagReset {
    fn arena(&self) -> Option<ArenaId> {
        Some(self.arena)
    }
}

/// The flag game ended, and every [`FlagReset`] handler has run (the rewards
/// among them, whatever their scope or order): the same fields, fired by
/// [`flag_reset`] right after it. The flags are still off the map, as no
/// game has placed them for the next one yet; this is no ASSS callback.
#[derive(Debug, Clone, Copy)]
pub struct FlagResetDone {
    /// Arena.
    pub arena: ArenaId,
    /// Winning frequency, or -1.
    pub freq: i16,
    /// Points.
    pub points: i32,
}

impl Event for FlagResetDone {
    fn arena(&self) -> Option<ArenaId> {
        Some(self.arena)
    }
}

#[derive(Default)]
struct ArenaFlags {
    game: Option<Arc<dyn FlagGame>>,
    carry_mode: Option<i32>,
    flags: Vec<FlagInfo>,
    toucher: Option<PlayerId>,
    during_init: bool,
    /// Tick the next turf ownership packet is due (turf arenas only).
    next_turf: Ticks,
    /// Flags owned by another module (a quest's `spawn_flag`) with no flag
    /// game of their own: flagcore itself takes and drops them.
    standalone: bool,
    /// Slots another module holds apart from the flag game ([`hold_flag`]).
    held: BTreeSet<usize>,
}

fn data(zone: &mut Zone, a: ArenaId) -> Option<&mut ArenaFlags> {
    zone.arenas
        .get_mut(a)
        .map(|a| a.ext.get_or_default::<ArenaFlags>())
}

fn data_ref(zone: &Zone, a: ArenaId) -> Option<&ArenaFlags> {
    zone.arenas.get(a)?.ext.get::<ArenaFlags>()
}

fn active(zone: &Zone, a: ArenaId) -> bool {
    data_ref(zone, a).is_some_and(|d| (d.game.is_some() && d.carry_mode.is_some()) || d.standalone)
}

fn send_arena<P: Packet>(zone: &mut Zone, a: ArenaId, p: &P) {
    let mut buf = Vec::with_capacity(16);
    p.encode(&mut buf);
    zone.send_to_arena(a, None, &buf, SendFlags::RELIABLE);
}

fn adjust_carried(zone: &mut Zone, p: PlayerId, delta: i16) {
    if let Some(pl) = zone.players.get_mut(p) {
        pl.flags_carried = (pl.flags_carried + delta).max(0);
    }
}

fn turf_packet(zone: &Zone, a: ArenaId) -> Vec<u8> {
    let owners = data_ref(zone, a)
        .map(|d| d.flags.iter().map(|f| f.freq).collect())
        .unwrap_or_default();
    let mut buf = Vec::new();
    TurfFlags { owners }.encode(&mut buf);
    buf
}

fn send_turf(zone: &mut Zone, a: ArenaId) {
    let buf = turf_packet(zone, a);
    zone.send_to_arena(a, None, &buf, SendFlags::UNRELIABLE);
}

/// Number of flag slots in an arena.
pub fn flag_count(zone: &Zone, a: ArenaId) -> usize {
    data_ref(zone, a).map_or(0, |d| d.flags.len())
}

/// The state of flag `fid`.
pub fn get_flag(zone: &Zone, a: ArenaId, fid: usize) -> Option<FlagInfo> {
    data_ref(zone, a)
        .filter(|_| active(zone, a))
        .and_then(|d| d.flags.get(fid).copied())
}

/// The arena's carry mode, once its flag game has set it.
pub fn carry_mode(zone: &Zone, a: ArenaId) -> Option<i32> {
    data_ref(zone, a).and_then(|d| d.carry_mode)
}

/// Sets the carry mode; only allowed from [`FlagGame::init`].
pub fn set_carry_mode(zone: &mut Zone, a: ArenaId, mode: i32) {
    let Some(d) = data(zone, a) else { return };
    if d.during_init {
        d.carry_mode = Some(mode);
    } else {
        tracing::error!(target: "flagcore", arena = a.0, "set_carry_mode called after initialization");
    }
}

/// Makes room for `count` flags.
pub fn reserve_flags(zone: &mut Zone, a: ArenaId, count: usize) {
    if count >= MAX_FLAGS {
        return;
    }
    if let Some(d) = data(zone, a)
        && d.flags.len() < count
    {
        d.flags.resize(count, FlagInfo::blank());
    }
}

/// Flags owned by (on the map) or carried by members of `freq`, leaving out
/// flags another module holds ([`hold_flag`]).
pub fn count_freq_flags(zone: &Zone, a: ArenaId, freq: i16) -> usize {
    if !active(zone, a) {
        return 0;
    }
    let Some(d) = data_ref(zone, a) else { return 0 };
    d.flags
        .iter()
        .enumerate()
        .filter(|(i, _)| !d.held.contains(i))
        .filter(|(_, f)| match f.state {
            FlagState::OnMap => f.freq == freq,
            FlagState::Carried => f
                .carrier
                .and_then(|c| zone.players.get(c))
                .is_some_and(|c| c.freq as i16 == freq),
            FlagState::None => false,
        })
        .count()
}

/// How many flags `player` is carrying (ASSS `CountPlayerFlags`), leaving
/// out flags another module holds ([`hold_flag`]): the count the carry limit
/// applies to.
pub fn count_player_flags(zone: &Zone, a: ArenaId, player: PlayerId) -> usize {
    if !active(zone, a) {
        return 0;
    }
    data_ref(zone, a).map_or(0, |d| {
        d.flags
            .iter()
            .enumerate()
            .filter(|(i, f)| {
                f.state == FlagState::Carried && f.carrier == Some(player) && !d.held.contains(i)
            })
            .count()
    })
}

/// Marks flag slot `fid` in `a` as held by another module, apart from the
/// arena's flag game (see the module documentation). Call it before placing
/// the flag with [`set_flag`], each time: marking a held slot again changes
/// nothing. Returns false, marking nothing, for a slot not below
/// [`MAX_FLAGS`], an arena that does not exist, or a turf arena.
pub fn hold_flag(zone: &mut Zone, a: ArenaId, fid: usize) -> bool {
    if fid >= MAX_FLAGS || carry_mode(zone, a) == Some(CARRY_NONE) {
        return false;
    }
    let Some(d) = data(zone, a) else {
        return false;
    };
    d.held.insert(fid);
    true
}

/// Gives back flag slot `fid` that [`hold_flag`] marked; releasing a slot
/// that is not held changes nothing. Take the flag off the map first
/// ([`set_flag`] with [`FlagState::None`]): a flag still out when released
/// becomes one of the game's.
pub fn release_flag(zone: &mut Zone, a: ArenaId, fid: usize) {
    if let Some(ar) = zone.arenas.get_mut(a)
        && let Some(d) = ar.ext.get_mut::<ArenaFlags>()
    {
        d.held.remove(&fid);
    }
}

/// Whether flag slot `fid` in `a` is held by another module ([`hold_flag`]).
pub fn is_held(zone: &Zone, a: ArenaId, fid: usize) -> bool {
    data_ref(zone, a).is_some_and(|d| d.held.contains(&fid))
}

/// ASSS `SetFlags` for one flag: moves flag `fid` to `nfi`, telling clients.
pub fn set_flag(zone: &mut Zone, a: ArenaId, fid: usize, mut nfi: FlagInfo) {
    if fid >= MAX_FLAGS || !active(zone, a) {
        return;
    }
    let Some(d) = data(zone, a) else { return };
    if d.flags.len() <= fid {
        d.flags.resize(fid + 1, FlagInfo::blank());
    }
    let ofi = d.flags[fid];
    let (mode, toucher, during_init) = (d.carry_mode.unwrap_or(-1), d.toucher, d.during_init);

    if mode == CARRY_NONE {
        if nfi.state != FlagState::OnMap {
            tracing::error!(target: "flagcore", arena = a.0, "asked to take turf flag off map");
            return;
        }
        nfi.x = -1;
        nfi.y = -1;
        nfi.carrier = None;
        d.flags[fid] = nfi;
        if let Some(t) = toucher {
            send_arena(
                zone,
                a,
                &FlagPickup {
                    flag_id: fid as i16,
                    pid: t.0 as i16,
                },
            );
        } else if !during_init {
            // Not sent here. ASSS clears its turf timer and sets it again
            // for one second out, so a burst of ownership changes coalesces
            // into a single ownership packet rather than one per flag -- on
            // a busy turf zone that is the difference between one packet
            // and one per tagged flag.
            let due = Ticks(zone.now().0 + TURF_CHANGE_DELAY);
            if let Some(d) = data(zone, a) {
                d.next_turf = due;
            }
        }
        zone.fire(&FlagOnMap {
            arena: a,
            fid,
            x: -1,
            y: -1,
            freq: nfi.freq,
        });
        return;
    }

    if nfi.state == FlagState::Carried && nfi.carrier.is_none() {
        tracing::error!(target: "flagcore", arena = a.0, "asked to set carried flag with no carrier");
        return;
    }
    if nfi.state != FlagState::Carried && nfi.carrier.is_some() {
        tracing::error!(target: "flagcore", arena = a.0, "asked to set non-carried flag with carrier");
        return;
    }
    if let Some(c) = nfi.carrier {
        nfi.freq = zone.players.get(c).map_or(-1, |p| p.freq as i16);
    }

    let mut ostate = ofi.state;
    if ofi.state == FlagState::Carried {
        if nfi.state == FlagState::Carried && nfi.carrier == ofi.carrier {
            return;
        }
        // the client can't drop one flag: drop them all, then re-pick-up
        // the others
        let Some(carrier) = ofi.carrier else { return };
        send_arena(
            zone,
            a,
            &FlagDrop {
                pid: carrier.0 as i16,
            },
        );
        if let Some(p) = zone.players.get_mut(carrier) {
            p.flags_carried = 0;
        }
        let Some(d) = data(zone, a) else { return };
        // state, carrier and freq only: ASSS leaves x and y where they were
        d.flags[fid].state = FlagState::None;
        d.flags[fid].carrier = None;
        d.flags[fid].freq = -1;
        let mine: Vec<usize> = d
            .flags
            .iter()
            .enumerate()
            .filter(|(_, f)| f.state == FlagState::Carried && f.carrier == Some(carrier))
            .map(|(i, _)| i)
            .collect();
        for i in &mine {
            send_arena(
                zone,
                a,
                &FlagPickup {
                    flag_id: *i as i16,
                    pid: carrier.0 as i16,
                },
            );
            adjust_carried(zone, carrier, 1);
        }
        if !mine.is_empty() {
            tracing::warn!(target: "flagcore", arena = a.0, fid, "faked removing one carried flag");
        }
        zone.fire(&FlagLost {
            arena: a,
            player: carrier,
            fid,
            reason: Cleanup::Other,
        });
        ostate = FlagState::None;
    }

    let store = |zone: &mut Zone, f: FlagInfo| {
        if let Some(d) = data(zone, a) {
            d.flags[fid] = f;
        }
    };
    match (ostate, nfi.state) {
        (FlagState::None, FlagState::None) => store(zone, nfi),
        (FlagState::None | FlagState::OnMap, FlagState::Carried) => {
            let Some(c) = nfi.carrier else { return };
            send_arena(
                zone,
                a,
                &FlagPickup {
                    flag_id: fid as i16,
                    pid: c.0 as i16,
                },
            );
            adjust_carried(zone, c, 1);
            store(zone, nfi);
            let how = if ostate == FlagState::OnMap {
                GainHow::Pickup
            } else {
                GainHow::Other
            };
            zone.fire(&FlagGain {
                arena: a,
                player: c,
                fid,
                how,
            });
        }
        (FlagState::None | FlagState::OnMap, FlagState::OnMap) => {
            send_arena(
                zone,
                a,
                &FlagLocation {
                    flag_id: fid as u16,
                    x: nfi.x as u16,
                    y: nfi.y as u16,
                    freq: nfi.freq as u16,
                },
            );
            store(zone, nfi);
            zone.fire(&FlagOnMap {
                arena: a,
                fid,
                x: nfi.x,
                y: nfi.y,
                freq: nfi.freq,
            });
        }
        (FlagState::OnMap, FlagState::None) => {
            // fake a removal by moving it off the playable area
            send_arena(
                zone,
                a,
                &FlagLocation {
                    flag_id: fid as u16,
                    x: 0xFFFF,
                    y: 0xFFFF,
                    freq: 0xFFFF,
                },
            );
            store(zone, FlagInfo::default());
            tracing::warn!(target: "flagcore", arena = a.0, fid, "faked removing flag");
        }
        (FlagState::Carried, _) => {}
    }
}

/// Places flag `fid` on the map at tile `(x, y)` for `freq` (-1 neutral),
/// owned by another module (a quest's `spawn_flag`), in an arena with no
/// flag game. Returns whether it was placed.
///
/// It refuses, changing nothing, when the arena has a flag game attached
/// (that game owns every flag there), when `fid` is not below [`MAX_FLAGS`],
/// or when `(x, y)` is off the map. Placing a flag that is already out moves
/// it, taking it from its carrier if one holds it.
///
/// See the module documentation for how such a flag is taken, dropped and
/// reset, and how `Flag:CarryFlags` and `Flag:FlagDropDelay` apply.
pub fn spawn_flag(zone: &mut Zone, a: ArenaId, fid: usize, x: i16, y: i16, freq: i16) -> bool {
    if fid >= MAX_FLAGS || !(0..1024).contains(&x) || !(0..1024).contains(&y) {
        return false;
    }
    // a game in charge, or one the arena attaches that is not (yet) running
    if zone.arenas.get(a).is_none()
        || data_ref(zone, a).is_some_and(|d| d.game.is_some())
        || zone.iface_in::<dyn FlagGame>(a).is_some()
    {
        return false;
    }
    let Some(d) = data(zone, a) else {
        return false;
    };
    d.standalone = true;
    set_flag(zone, a, fid, FlagInfo::on_map(x, y, freq));
    true
}

/// Whether `a`'s flags were placed by another module, with no flag game.
fn standalone(zone: &Zone, a: ArenaId) -> bool {
    data_ref(zone, a).is_some_and(|d| d.standalone && d.game.is_none())
}

/// Furthest a dropped standalone flag is moved, in tiles, to find a free one:
/// well past the largest touch box (a 255-pixel radius spans 17 tiles each
/// way).
const DROP_SEARCH: i32 = 64;

/// Whether a ship can pass map tile `t`: what the clients fly through
/// ([`oss_sim::map::is_solid_id`]): empty space, flag, safe and goal tiles,
/// fly-over and fly-under tiles, wormholes and the rest. Walls, closed doors,
/// asteroids, stations and bricks stop it.
fn passable(t: u8) -> bool {
    !oss_sim::map::is_solid_id(t)
}

/// The tiles a ship can reach from tile `from` through tiles it can pass,
/// nearest first (by steps up, left, right and down), at most `within` tiles
/// from `from` on either axis and inside the map, found as they are asked
/// for. `from` itself comes first, whatever is on it. With no map every tile
/// is open. The drop searches here and in the warzone game
/// ([`super::fg_wz`]) use it, so a flag never lands on the far side of a wall
/// from its carrier.
pub fn reachable_tiles<'z>(
    zone: &'z Zone,
    a: ArenaId,
    from: (i32, i32),
    within: i32,
) -> impl Iterator<Item = (i32, i32)> + 'z {
    let map = super::mapdata::arena_map(zone, a);
    let from = (from.0.clamp(0, 1023), from.1.clamp(0, 1023));
    let mut seen = std::collections::HashSet::from([from]);
    let mut queue = std::collections::VecDeque::from([from]);
    std::iter::from_fn(move || {
        let (x, y) = queue.pop_front()?;
        for (dx, dy) in [(0, -1), (-1, 0), (1, 0), (0, 1)] {
            let (nx, ny) = (x + dx, y + dy);
            if !(0..1024).contains(&nx)
                || !(0..1024).contains(&ny)
                || (nx - from.0).abs() > within
                || (ny - from.1).abs() > within
                || !map.is_none_or(|m| passable(m.tile(nx, ny)))
                || !seen.insert((nx, ny))
            {
                continue;
            }
            queue.push_back((nx, ny));
        }
        Some((x, y))
    })
}

/// How far a ship's touch box reaches from its centre, in pixels, in arena
/// `a`: the largest `<ship>:Radius` of the eight ships, plus the pixel the
/// clients add.
fn touch_reach(zone: &Zone, a: ArenaId) -> i32 {
    (0..8u8)
        .map(|s| super::abilities::ship_radius(zone, a, s))
        .max()
        .unwrap_or(super::abilities::DEFAULT_RADIUS)
        + 1
}

/// The tile nearest the carrier, who is at pixel `(px, py)`, where flag `fid`
/// may land: one the carrier's ship can reach ([`reachable_tiles`]), empty on
/// the map, outside any no-flag-drops region, with no other flag on it, and
/// outside the ship's touch box. A client touches a flag whose tile its box
/// (`touch_reach` pixels each way from its centre) overlaps, so a flag there
/// would be taken straight back by a player who stays put.
fn drop_tile(zone: &Zone, a: ArenaId, fid: usize, px: i32, py: i32) -> (i32, i32) {
    let map = super::mapdata::arena_map(zone, a);
    let r = touch_reach(zone, a);
    // the clients' own test (oss-client's `touched`), for a tile's 16 pixels
    let touched = |tx: i32, ty: i32| {
        let (fx, fy) = (tx * 16, ty * 16);
        px + r > fx && px - r < fx + 16 && py + r > fy && py - r < fy + 16
    };
    let free = |tx: i32, ty: i32| {
        if touched(tx, ty) || map.is_some_and(|m| m.tile(tx, ty) != 0) {
            return false;
        }
        let no_flags = map.is_some_and(|m| {
            m.regions_at(tx, ty)
                .any(|i| m.regions.get(i).is_some_and(|r| r.no_flag_drops))
        });
        let taken = data_ref(zone, a).is_some_and(|d| {
            d.flags.iter().enumerate().any(|(j, f)| {
                j != fid
                    && f.state == FlagState::OnMap
                    && i32::from(f.x) == tx
                    && i32::from(f.y) == ty
            })
        });
        !no_flags && !taken
    };
    let from = ((px >> 4).clamp(0, 1023), (py >> 4).clamp(0, 1023));
    if let Some(t) = reachable_tiles(zone, a, from, DROP_SEARCH).find(|&(tx, ty)| free(tx, ty)) {
        return t;
    }
    tracing::warn!(target: "flagcore", arena = a.0, fid, px, py, "no free tile to drop a flag on");
    from
}

/// Puts flag `fid`, which `carrier` just lost, on the nearest free tile to
/// where they are, neutral: a flag with no game, or one another module holds.
fn standalone_drop(zone: &mut Zone, a: ArenaId, fid: usize, carrier: PlayerId) {
    let (px, py) = zone
        .players
        .get(carrier)
        .map_or((512 * 16 + 8, 512 * 16 + 8), |p| {
            (i32::from(p.pos.x), i32::from(p.pos.y))
        });
    let (x, y) = drop_tile(zone, a, fid, px, py);
    set_flag(zone, a, fid, FlagInfo::on_map(x as i16, y as i16, -1));
}

/// [`flag_reset`] for an arena whose flags another module placed: every flag
/// leaves its carrier (firing [`FlagLost`]) and the map, held ones
/// ([`hold_flag`]) too. No game ended, so there is no victory packet, no
/// [`FlagReset`] and no end of the stats game.
fn standalone_reset(zone: &mut Zone, a: ArenaId) {
    let Some(d) = data(zone, a) else { return };
    let mut carried = Vec::new();
    let mut on_map = Vec::new();
    for (i, f) in d.flags.iter_mut().enumerate() {
        match f.state {
            FlagState::Carried => carried.extend(f.carrier.map(|c| (i, c))),
            FlagState::OnMap => on_map.push(i),
            FlagState::None => {}
        }
        *f = FlagInfo::default();
    }
    let mut carriers: Vec<PlayerId> = carried.iter().map(|&(_, c)| c).collect();
    carriers.sort_by_key(|c| c.0);
    carriers.dedup();
    for c in carriers {
        send_arena(zone, a, &FlagDrop { pid: c.0 as i16 });
        if let Some(p) = zone.players.get_mut(c) {
            p.flags_carried = 0;
        }
    }
    for fid in on_map {
        // fake a removal by moving it off the playable area
        send_arena(
            zone,
            a,
            &FlagLocation {
                flag_id: fid as u16,
                x: 0xFFFF,
                y: 0xFFFF,
                freq: 0xFFFF,
            },
        );
    }
    for (fid, player) in carried {
        zone.fire(&FlagLost {
            arena: a,
            player,
            fid,
            reason: Cleanup::Other,
        });
    }
    tracing::info!(target: "flagcore", arena = a.0, "standalone flags reset");
}

/// Drops every flag `player` carries and lets the game place them.
fn cleanup(zone: &mut Zone, a: ArenaId, player: PlayerId, reason: Cleanup) {
    if !active(zone, a) {
        return;
    }
    let Some(d) = data(zone, a) else { return };
    let mut lost = Vec::new();
    for (i, f) in d.flags.iter_mut().enumerate() {
        if f.state == FlagState::Carried && f.carrier == Some(player) {
            f.state = FlagState::None;
            f.carrier = None;
            // keep freq for the game's use
            lost.push((i, f.freq));
        }
    }
    let game = d.game.clone();
    for (fid, freq) in lost {
        adjust_carried(zone, player, -1);
        zone.fire(&FlagLost {
            arena: a,
            player,
            fid,
            reason,
        });
        match &game {
            Some(g) if !is_held(zone, a, fid) => g.cleanup(zone, a, fid, reason, player, freq),
            // a flag another module placed or holds: back on the map near
            // the carrier
            _ => standalone_drop(zone, a, fid, player),
        }
    }
}

/// ASSS `FlagReset`: ends the game (`freq` won `points`, or -1 for none).
/// In an arena whose flags another module placed with [`spawn_flag`], it
/// only takes every flag back: see the module documentation.
pub fn flag_reset(zone: &mut Zone, a: ArenaId, freq: i16, points: i32) {
    if !active(zone, a) {
        return;
    }
    if standalone(zone, a) {
        standalone_reset(zone, a);
        return;
    }
    let mode = carry_mode(zone, a);
    if mode == Some(CARRY_NONE) {
        if let Some(d) = data(zone, a) {
            d.flags.iter_mut().for_each(|f| f.freq = -1);
        }
        send_turf(zone, a);
        // Game clients learn this from the ownership packet above; chat
        // clients have no packet to read, so they are told in words. The
        // carry branch below needs no equivalent because chatnet builds
        // its line from the victory packet it already sees.
        super::chatnet::send_arena_line(zone, a, "MSG:ARENA:Turf game reset.");
        tracing::info!(target: "flagcore", arena = a.0, "turf game reset");
    } else {
        let mut held: Vec<(usize, FlagInfo)> = Vec::new();
        let carriers: Vec<PlayerId> = data(zone, a)
            .map(|d| {
                let mut c = Vec::new();
                for (i, f) in d.flags.iter_mut().enumerate() {
                    // a flag another module holds stays where it is
                    if d.held.contains(&i) {
                        held.push((i, *f));
                        continue;
                    }
                    c.extend(f.carrier);
                    // state, carrier and freq only: ASSS leaves x and y
                    // alone, so a flag that was on the map still remembers
                    // where
                    f.state = FlagState::None;
                    f.carrier = None;
                    f.freq = -1;
                }
                c
            })
            .unwrap_or_default();
        for c in carriers {
            adjust_carried(zone, c, -1);
        }
        send_arena(zone, a, &FlagVictory { freq, points });
        // the victory packet clears every flag on a client: tell them again
        // about the held ones
        for (fid, f) in held {
            match (f.state, f.carrier) {
                (FlagState::OnMap, _) => send_arena(
                    zone,
                    a,
                    &FlagLocation {
                        flag_id: fid as u16,
                        x: f.x as u16,
                        y: f.y as u16,
                        freq: f.freq as u16,
                    },
                ),
                (FlagState::Carried, Some(c)) => send_arena(
                    zone,
                    a,
                    &FlagPickup {
                        flag_id: fid as i16,
                        pid: c.0 as i16,
                    },
                ),
                _ => {}
            }
        }
        if freq == -1 {
            tracing::info!(target: "flagcore", arena = a.0, "flag reset");
        } else {
            tracing::info!(target: "flagcore", arena = a.0, freq, points, "flag victory");
        }
    }
    zone.fire(&FlagReset {
        arena: a,
        freq,
        points,
    });
    // after the callbacks, so rewards land in the game that just ended
    if mode != Some(CARRY_NONE) {
        super::persist::end_interval(zone, Some(a), super::persist::Interval::Game);
    }
    zone.fire(&FlagResetDone {
        arena: a,
        freq,
        points,
    });
}

fn on_kill(zone: &mut Zone, k: &KillAnnounced) {
    let a = k.arena;
    if !active(zone, a) {
        return;
    }
    let killed_flags = zone.players.get(k.killed).map_or(0, |p| p.flags_carried);
    if killed_flags == 0 {
        return;
    }
    let mode = match carry_mode(zone, a) {
        Some(m) => m,
        // flags owned by another module (a quest's `spawn_flag`) are carried
        // like any others
        None if standalone(zone, a) => CARRY_ALL,
        None => return,
    };
    if mode == CARRY_NONE {
        tracing::warn!(target: "flagcore", pid = k.killed.0, "got flag kill in turf game");
        return;
    }
    let can_carry = if mode == CARRY_ALL {
        MAX_FLAGS as i16
    } else {
        (mode - 1) as i16
    };
    let (killer_fake, killer_freq) = zone
        .players
        .get(k.killer)
        .map_or((false, 0), |p| (p.kind == ClientKind::Fake, p.freq));
    let killed_freq = zone.players.get(k.killed).map_or(0, |p| p.freq);
    let reason = if killer_fake {
        Cleanup::KillFake
    } else if killer_freq == killed_freq {
        Cleanup::KillTk
    } else {
        Cleanup::KillNormal
    };
    let game = data_ref(zone, a).and_then(|d| d.game.clone());
    let fids: Vec<usize> = data_ref(zone, a)
        .map(|d| {
            d.flags
                .iter()
                .enumerate()
                .filter(|(_, f)| f.state == FlagState::Carried && f.carrier == Some(k.killed))
                .map(|(i, _)| i)
                .collect()
        })
        .unwrap_or_default();
    let mut overflow = false;
    // held flags a fake player killed for: dropped near the victim after
    let mut fake_drops = Vec::new();
    for fid in fids {
        // a flag another module holds passes outside the carry limit, and
        // the game has no say in it
        let held = is_held(zone, a, fid);
        if held && killer_fake {
            // a fake player (a quest NPC) doesn't carry it off
            adjust_carried(zone, k.killed, -1);
            if let Some(d) = data(zone, a) {
                d.flags[fid].state = FlagState::None;
                d.flags[fid].carrier = None;
            }
            zone.fire(&FlagLost {
                arena: a,
                player: k.killed,
                fid,
                reason: Cleanup::KillFake,
            });
            fake_drops.push(fid);
            continue;
        }
        let killer_has = count_player_flags(zone, a, k.killer) as i16;
        if held || killer_has < can_carry {
            adjust_carried(zone, k.killer, 1);
            adjust_carried(zone, k.killed, -1);
            if let Some(d) = data(zone, a) {
                d.flags[fid].carrier = Some(k.killer);
                d.flags[fid].freq = killer_freq as i16;
            }
            zone.fire(&FlagLost {
                arena: a,
                player: k.killed,
                fid,
                reason,
            });
            zone.fire(&FlagGain {
                arena: a,
                player: k.killer,
                fid,
                how: GainHow::Kill,
            });
            if let Some(g) = &game
                && !held
            {
                g.cleanup(zone, a, fid, reason, k.killed, killed_freq as i16);
            }
        } else {
            overflow = true;
        }
    }
    if overflow || !fake_drops.is_empty() {
        // the clients think the killer got everything: drop all, re-pick-up
        // the killer's own, and void the rest
        send_arena(
            zone,
            a,
            &FlagDrop {
                pid: k.killer.0 as i16,
            },
        );
        let all: Vec<(usize, Option<PlayerId>)> = data_ref(zone, a)
            .map(|d| {
                d.flags
                    .iter()
                    .enumerate()
                    .map(|(i, f)| (i, f.carrier))
                    .collect()
            })
            .unwrap_or_default();
        for (fid, carrier) in all {
            if carrier == Some(k.killer) {
                send_arena(
                    zone,
                    a,
                    &FlagPickup {
                        flag_id: fid as i16,
                        pid: k.killer.0 as i16,
                    },
                );
            } else if carrier == Some(k.killed) {
                adjust_carried(zone, k.killed, -1);
                if let Some(d) = data(zone, a) {
                    d.flags[fid].state = FlagState::None;
                    d.flags[fid].carrier = None;
                }
                zone.fire(&FlagLost {
                    arena: a,
                    player: k.killed,
                    fid,
                    reason: Cleanup::KillCantCarry,
                });
                if let Some(g) = &game {
                    g.cleanup(
                        zone,
                        a,
                        fid,
                        Cleanup::KillCantCarry,
                        k.killed,
                        killed_freq as i16,
                    );
                }
            }
        }
    }
    for fid in fake_drops {
        standalone_drop(zone, a, fid, k.killed);
    }
}

fn on_touch(zone: &mut Zone, pid: PlayerId, pkt: &[u8]) {
    if pkt.len() != 3 {
        tracing::warn!(target: "flagcore", pid = pid.0, len = pkt.len(), "bad flag pickup packet length");
        return;
    }
    let Ok(req) = c2s::PickupFlag::decode(pkt) else {
        return;
    };
    let Some(p) = zone.players.get(pid) else {
        return;
    };
    let (Some(a), PlayerStatus::Playing) = (p.arena, p.status) else {
        tracing::warn!(target: "flagcore", pid = pid.0, "flag pickup from bad state");
        return;
    };
    if p.ship.is_spec() {
        tracing::warn!(target: "flagcore", pid = pid.0, "flag pickup packet from spec");
        return;
    }
    if super::lagdata::no_flags_balls(zone, pid) {
        tracing::debug!(target: "flagcore", pid = pid.0, "too lagged to pick up a flag");
        return;
    }
    let Ok(fid) = usize::try_from(req.flag_id) else {
        return;
    };
    if !active(zone, a) || get_flag(zone, a, fid).is_none_or(|f| f.state != FlagState::OnMap) {
        tracing::warn!(target: "flagcore", pid = pid.0, fid, "tried to pick up flag not on map");
        return;
    }
    let game = data_ref(zone, a).and_then(|d| d.game.clone());
    let Some(game) = game.filter(|_| !is_held(zone, a, fid)) else {
        // a flag owned by another module (a quest's `spawn_flag`), with no
        // game or held apart from it: touching takes it straight away
        set_flag(zone, a, fid, FlagInfo::carried(pid));
        return;
    };
    if let Some(d) = data(zone, a) {
        d.toucher = Some(pid);
    }
    game.flag_touch(zone, a, pid, fid);
    if let Some(d) = data(zone, a) {
        d.toucher = None;
    }
}

fn on_drop(zone: &mut Zone, pid: PlayerId, pkt: &[u8]) {
    if pkt.len() != 1 {
        tracing::warn!(target: "flagcore", pid = pid.0, len = pkt.len(), "bad flag drop packet length");
        return;
    }
    let Some(p) = zone.players.get(pid) else {
        return;
    };
    let (Some(a), PlayerStatus::Playing) = (p.arena, p.status) else {
        return;
    };
    if p.ship.is_spec() {
        return;
    }
    let in_safe = p.pos.status & oss_proto::position::status::SAFEZONE != 0;
    if carry_mode(zone, a) == Some(CARRY_NONE) {
        tracing::warn!(target: "flagcore", pid = pid.0, "flag drop packet in turf game");
        return;
    }
    send_arena(zone, a, &FlagDrop { pid: pid.0 as i16 });
    cleanup(
        zone,
        a,
        pid,
        if in_safe {
            Cleanup::InSafe
        } else {
            Cleanup::Dropped
        },
    );
}

/// Puts `game` in charge of `a`'s flags: runs its `init` and sets the
/// clients' carry mode. Returns the carry mode, or `None` (and no game) if
/// `init` set none.
fn install_game(zone: &mut Zone, a: ArenaId, game: Arc<dyn FlagGame>) -> Option<i32> {
    if let Some(ar) = zone.arenas.get_mut(a) {
        ar.ext.insert(ArenaFlags {
            game: Some(game.clone()),
            during_init: true,
            ..Default::default()
        });
    }
    game.init(zone, a);
    let mode = data(zone, a).and_then(|d| {
        d.during_init = false;
        d.carry_mode
    });
    match mode {
        Some(m) => {
            if let (Some(cs), Some(k)) = (
                zone.iface::<dyn ClientSettings>(),
                OverrideKey::lookup("Flag", "CarryFlags"),
            ) {
                cs.arena_override(zone, a, k, m);
            }
        }
        None => {
            tracing::error!(target: "flagcore", arena = a.0, "flag game didn't set carry mode");
            if let Some(ar) = zone.arenas.get_mut(a) {
                ar.ext.remove::<ArenaFlags>();
            }
        }
    }
    mode
}

/// Hands `a`'s flags to another game while the arena runs: `Some(game)` puts
/// that game in charge (a Lua module's, say), `None` gives them back to the
/// game the arena's configuration attaches. Every flag first leaves the map
/// and its carrier, as in a reset with no winner, flags another module
/// holds ([`hold_flag`]) among them. A carry mode the arena
/// did not start with keeps its own rules: a turf game put in charge of an
/// arena that started with carried flags gets no ownership updates.
pub fn replace_game(zone: &mut Zone, a: ArenaId, game: Option<Arc<dyn FlagGame>>) {
    // flags another module holds leave the map and their carriers too: the
    // next game knows nothing of them
    let held: Vec<usize> = data_ref(zone, a)
        .map(|d| d.held.iter().copied().collect())
        .unwrap_or_default();
    for fid in held {
        let none = FlagInfo {
            state: FlagState::None,
            carrier: None,
            ..FlagInfo::default()
        };
        set_flag(zone, a, fid, none);
        release_flag(zone, a, fid);
    }
    // takes every flag off the map and its carrier, and tells the clients
    flag_reset(zone, a, -1, 0);
    if let Some(ar) = zone.arenas.get_mut(a) {
        ar.ext.remove::<ArenaFlags>();
    }
    let Some(game) = game.or_else(|| zone.iface_in::<dyn FlagGame>(a)) else {
        return;
    };
    install_game(zone, a, game);
}

/// Whether `game` is the one in charge of `a`'s flags.
pub fn is_game(zone: &Zone, a: ArenaId, game: &Arc<dyn FlagGame>) -> bool {
    data_ref(zone, a)
        .and_then(|d| d.game.as_ref())
        .is_some_and(|g| Arc::ptr_eq(g, game))
}

/// The `flagcore` module.
pub struct FlagCoreModule;

impl Module for FlagCoreModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.on_packet(me, c2s::kind::PICKUP_FLAG, on_touch);
        zone.on_packet(me, c2s::kind::DROP_FLAGS, on_drop);
        zone.on::<super::arenaman::ArenaAction>(me, Scope::Global, move |z, ev| {
            use super::arenaman::ArenaActionKind;
            match ev.action {
                ArenaActionKind::Create => {
                    let Some(game) = z.iface_in::<dyn FlagGame>(ev.arena) else {
                        return;
                    };
                    if install_game(z, ev.arena, game) == Some(CARRY_NONE) {
                        let a = ev.arena;
                        let first = Ticks(z.now().0 + TURF_UPDATE_DELAY);
                        if let Some(d) = data(z, a) {
                            d.next_turf = first;
                        }
                        // a due time rather than a periodic send, so
                        // an ownership change can pull the next
                        // packet forward without re-registering
                        z.set_timer(me, TURF_TICK, TURF_TICK, move |z| {
                            if z.arenas.get(a).is_none() {
                                return false;
                            }
                            let now = z.now();
                            // a module may have put another game in charge
                            if carry_mode(z, a) != Some(CARRY_NONE) {
                                return true;
                            }
                            let due = data_ref(z, a).map(|d| d.next_turf);
                            if due.is_some_and(|t| now.0 >= t.0) {
                                send_turf(z, a);
                                let next = Ticks(now.0 + TURF_UPDATE_DELAY);
                                if let Some(d) = data(z, a) {
                                    d.next_turf = next;
                                }
                            }
                            true
                        });
                    }
                }
                ArenaActionKind::Destroy => {
                    if let Some(a) = z.arenas.get_mut(ev.arena) {
                        a.ext.remove::<ArenaFlags>();
                    }
                }
                _ => {}
            }
        });
        zone.on::<PlayerAction>(me, Scope::Global, |z, ev| {
            let Some(a) = ev.arena else { return };
            match ev.action {
                Action::EnterArena => {
                    if let Some(p) = z.players.get_mut(ev.player) {
                        p.flags_carried = 0;
                    }
                    if !active(z, a) {
                        return;
                    }
                    if carry_mode(z, a) == Some(CARRY_NONE) {
                        let buf = turf_packet(z, a);
                        z.send(ev.player, &buf, SendFlags::RELIABLE);
                    } else {
                        let on_map: Vec<(usize, FlagInfo)> = data_ref(z, a)
                            .map(|d| {
                                d.flags
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, f)| f.state == FlagState::OnMap)
                                    .map(|(i, f)| (i, *f))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let mut buf = Vec::with_capacity(9);
                        for (fid, f) in on_map {
                            buf.clear();
                            FlagLocation {
                                flag_id: fid as u16,
                                x: f.x as u16,
                                y: f.y as u16,
                                freq: f.freq as u16,
                            }
                            .encode(&mut buf);
                            z.send(ev.player, &buf, SendFlags::RELIABLE);
                        }
                    }
                }
                Action::LeaveArena => cleanup(z, a, ev.player, Cleanup::LeftArena),
                _ => {}
            }
        });
        zone.on::<NewPlayer>(me, Scope::Global, |z, ev| {
            let Some(p) = z.players.get(ev.player) else {
                return;
            };
            if p.kind == ClientKind::Fake
                && !ev.created
                && let Some(a) = p.arena
            {
                cleanup(z, a, ev.player, Cleanup::LeftArena);
            }
        });
        zone.on::<ShipFreqChange>(me, Scope::Global, |z, ev| {
            let reason = if ev.ship_change {
                Cleanup::ShipChange
            } else {
                Cleanup::FreqChange
            };
            cleanup(z, ev.arena, ev.player, reason);
        });
        zone.on::<KillAnnounced>(me, Scope::Global, on_kill);
        Ok(())
    }
}
