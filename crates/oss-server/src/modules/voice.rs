//! `voice`: the server side of the Voice Menu pack (spec page `voice-menu`,
//! 0.1.0 draft).
//!
//! A player holding the `example.voice-menu` pack picks a clip; its client
//! sends `PLAY_REQ` in a pack `DATA` frame (routed here by the `extension`
//! module). The server alone judges the request:
//!
//! - **Rate.** One request per player per `VoiceMenu:Interval` ticks
//!   (default 200, the spec's default of one request per 2 seconds).
//!   Requests inside the interval are dropped without an answer; they cost
//!   one comparison.
//! - **Clip id.** It must be 1 to `VoiceMenu:Clips` (an arena setting,
//!   default 3, at most 255). Anything else is answered with `NACK` reason 1
//!   to the requester only, and still counts against the rate, so `NACK`s
//!   can't be drawn faster than plays.
//!
//! A valid request is broadcast as `PLAY` (clip id and the requester's pid)
//! to every player in the requester's arena who holds the pack, the
//! requester included, each on their own `pack_idx`. Players without the
//! pack, classic clients included, are sent nothing.
//!
//! Payloads that don't decode, and `PLAY` or `NACK` sent by a client, are
//! dropped and logged at debug level: a server never relays a client's
//! `PLAY`. Nothing here disconnects a player.
//!
//! ```ini
//! [VoiceMenu]
//! Clips = 3
//! Interval = 200
//! ```

use oss_proto::ext::voice::{NACK_INVALID_CLIP, VoiceMessage};

use crate::arena::ArenaId;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::time::Ticks;
use crate::zone::Zone;

use super::extension::{self, ExtensionData};

/// The pack this module implements.
pub const PACK_ID: &str = "example.voice-menu";
/// Clips served when the arena doesn't set `VoiceMenu:Clips`.
pub const DEFAULT_CLIPS: u8 = 3;
/// Ticks between accepted requests from one player when the arena doesn't
/// set `VoiceMenu:Interval`: the spec's one request per 2 seconds.
pub const DEFAULT_INTERVAL: u64 = 200;

/// When a player's last request was counted.
#[derive(Debug, Clone, Copy)]
struct LastRequest(Ticks);

fn settings(zone: &Zone, arena: ArenaId) -> (u8, u64) {
    zone.arenas
        .get(arena)
        .map_or((DEFAULT_CLIPS, DEFAULT_INTERVAL), |a| {
            let clips = a
                .cfg
                .get_int("VoiceMenu", "Clips", i32::from(DEFAULT_CLIPS))
                .clamp(0, 255);
            let interval = a
                .cfg
                .get_int("VoiceMenu", "Interval", DEFAULT_INTERVAL as i32)
                .max(0);
            (clips as u8, interval as u64)
        })
}

/// Counts a request against the player's rate. False if it came too soon.
fn take_slot(zone: &mut Zone, player: PlayerId, interval: u64) -> bool {
    let now = zone.now();
    let Some(p) = zone.players.get_mut(player) else {
        return false;
    };
    if let Some(LastRequest(last)) = p.ext.get::<LastRequest>()
        && now.since(*last) < interval
    {
        return false;
    }
    p.ext.insert(LastRequest(now));
    true
}

fn on_data(zone: &mut Zone, ev: &ExtensionData) {
    if ev.pack_id != PACK_ID {
        return;
    }
    let player = ev.player;
    let clip_id = match VoiceMessage::decode(&ev.payload) {
        Ok(VoiceMessage::PlayReq { clip_id }) => clip_id,
        Ok(other) => {
            tracing::debug!(target: "voice", pid = player.0, "client sent {other:?}; dropped");
            return;
        }
        Err(e) => {
            tracing::debug!(target: "voice", pid = player.0, code = e.code(), "voice payload dropped: {e}");
            return;
        }
    };
    let Some(arena) = ev
        .arena
        .filter(|&a| zone.players.get(player).is_some_and(|p| p.is_playing_in(a)))
    else {
        return;
    };
    if !extension::has_pack(zone, player, PACK_ID) {
        return;
    }
    let (clips, interval) = settings(zone, arena);
    if !take_slot(zone, player, interval) {
        tracing::trace!(target: "voice", pid = player.0, "request too fast; dropped");
        return;
    }
    if clip_id > clips {
        tracing::debug!(target: "voice", pid = player.0, clip_id, clips, "invalid clip id");
        if let Ok(nack) = (VoiceMessage::Nack {
            reason: NACK_INVALID_CLIP,
        })
        .encode()
        {
            extension::send_data(zone, player, PACK_ID, &nack);
        }
        return;
    }
    let Ok(play) = (VoiceMessage::Play {
        clip_id,
        pid: player.0,
    })
    .encode() else {
        return;
    };
    let listeners: Vec<PlayerId> = zone.players.in_arena(arena).map(|p| p.id).collect();
    for to in listeners {
        if extension::has_pack(zone, to, PACK_ID) {
            extension::send_data(zone, to, PACK_ID, &play);
        }
    }
}

/// The `voice` module. Needs `extension` loaded to receive anything.
pub struct VoiceModule;

impl Module for VoiceModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.on::<ExtensionData>(me, Scope::Global, on_data);
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        for id in zone.players.ids() {
            if let Some(p) = zone.players.get_mut(id) {
                p.ext.remove::<LastRequest>();
            }
        }
    }
}
