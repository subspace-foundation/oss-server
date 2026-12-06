//! `voice`: the server side of the Voice Menu pack (spec page `voice-menu`,
//! 0.2.0 draft).
//!
//! A player holding a Voice Menu pack picks a line; its client sends a
//! request in a pack `DATA` frame (routed here by the `extension` module).
//! The server alone judges it. Two kinds of request:
//!
//! **Phrases (`SAY_REQ`, 0.2.0).** The pack's phrase table,
//! `assets/voice/phrases.txt`, is read from the archive the player holds
//! (once per archive, cached by its hash). For each request:
//!
//! 1. The voice and phrase must be in the table, else `NACK` 3.
//! 2. The player must be allowed that chat now, by the rules of typed public
//!    (`global`) or team (`team`) chat: chat masks, `Chat:RestrictChat`, and
//!    `VoiceMenu:Enabled` for the arena (default 1). Else `NACK` 5.
//! 3. At most `VoiceMenu:Burst` lines (default 3) in `VoiceMenu:Window`
//!    seconds (default 6). The request beyond silences the player's lines
//!    for `VoiceMenu:Silence` seconds (default 10), answered with `NACK` 4
//!    and the seconds left; later requests in the silence are dropped.
//! 4. The text, with `{square}` filled from the player's position, goes out
//!    as the player's own chat ([`chat::say_as`]): public to the arena, team
//!    to the player's frequency, the player included, with no chat sound, so
//!    classic clients show it as typed chat.
//! 5. `SAY` goes to every recipient of that line who holds the pack.
//!
//! **Clips (`PLAY_REQ`, 0.1.0).** One request per player per
//! `VoiceMenu:Interval` ticks (default 200); the clip id must be 1 to
//! `VoiceMenu:Clips` (default 3, at most 255), else `NACK` 1 to the
//! requester. A valid request is broadcast as `PLAY` to every player in the
//! arena who holds the pack.
//!
//! The module serves the packs listed in `VoiceMenu:Packs` (global, space
//! separated; default [`DEFAULT_PACKS`]). Payloads that don't decode, and
//! `PLAY`, `SAY` or `NACK` sent by a client, are dropped and logged at debug
//! level: a server never relays them. Nothing here disconnects a player.
//!
//! ```ini
//! [VoiceMenu]
//! Packs = foundation.voice-menu example.voice-menu
//! Enabled = 1
//! Burst = 3
//! Window = 6
//! Silence = 10
//! Clips = 3
//! Interval = 200
//! ```

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::sync::Arc;

use oss_proto::ext::voice::{
    self, NACK_INVALID_CLIP, NACK_NOT_ALLOWED, NACK_SILENCED, NACK_UNKNOWN_PHRASE, PhraseTable,
    Scope as VoiceScope, VoiceMessage,
};

use crate::arena::ArenaId;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::time::Ticks;
use crate::zone::Zone;

use super::chat;
use super::extension::{self, ExtensionData};

/// The packs served when `VoiceMenu:Packs` is not set: the Voice Menu pack
/// and the clip example.
pub const DEFAULT_PACKS: &str = "foundation.voice-menu example.voice-menu";
/// The example pack of the client pack API page (clips only).
pub const PACK_ID: &str = "example.voice-menu";
/// The Voice Menu pack (phrases).
pub const PHRASE_PACK_ID: &str = "foundation.voice-menu";
/// Where a Voice Menu pack keeps its phrase table.
pub const PHRASES_PATH: &str = "assets/voice/phrases.txt";
/// Clips served when the arena doesn't set `VoiceMenu:Clips`.
pub const DEFAULT_CLIPS: u8 = 3;
/// Ticks between accepted clip requests from one player when the arena
/// doesn't set `VoiceMenu:Interval`: the spec's one request per 2 seconds.
pub const DEFAULT_INTERVAL: u64 = 200;
/// Lines a player may say within the window before being silenced.
pub const DEFAULT_BURST: i32 = 3;
/// The window, in seconds.
pub const DEFAULT_WINDOW: i32 = 6;
/// The silence, in seconds.
pub const DEFAULT_SILENCE: i32 = 10;

/// When a player's last clip request was counted.
#[derive(Debug, Clone, Copy)]
struct LastRequest(Ticks);

/// A player's recent lines, and the end of their silence.
#[derive(Debug, Default)]
struct Lines {
    said: VecDeque<Ticks>,
    silent_until: Option<Ticks>,
}

/// Phrase tables by archive hash; `None` for an archive whose table could
/// not be read (reported once).
#[derive(Default)]
struct Tables(HashMap<[u8; 32], Option<Arc<PhraseTable>>>);

fn served(zone: &Zone, pack_id: &str) -> bool {
    zone.cfg
        .global()
        .get("VoiceMenu", "Packs")
        .unwrap_or(DEFAULT_PACKS)
        .split_whitespace()
        .any(|p| p == pack_id)
}

fn clip_settings(zone: &Zone, arena: ArenaId) -> (u8, u64) {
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

/// `(enabled, burst, window ticks, silence ticks)` for an arena.
fn line_settings(zone: &Zone, arena: ArenaId) -> (bool, usize, u64, u64) {
    let get = |k: &str, d: i32, lo: i32, hi: i32| {
        zone.arenas
            .get(arena)
            .map_or(d, |a| a.cfg.get_int("VoiceMenu", k, d))
            .clamp(lo, hi)
    };
    (
        get("Enabled", 1, 0, 1) != 0,
        get("Burst", DEFAULT_BURST, 1, 20) as usize,
        get("Window", DEFAULT_WINDOW, 1, 60) as u64 * 100,
        get("Silence", DEFAULT_SILENCE, 0, 300) as u64 * 100,
    )
}

/// Counts a clip request against the player's rate. False if it came too
/// soon.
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

/// What the burst limit says about one more line.
#[derive(Debug, PartialEq, Eq)]
enum Burst {
    /// Say it.
    Ok,
    /// This request starts a silence of this many seconds.
    SilencedNow(u16),
    /// Already silenced: drop it.
    Silenced,
}

fn take_line(zone: &mut Zone, player: PlayerId, burst: usize, window: u64, silence: u64) -> Burst {
    let now = zone.now();
    let Some(p) = zone.players.get_mut(player) else {
        return Burst::Silenced;
    };
    let lines = p.ext.get_or_default::<Lines>();
    if let Some(until) = lines.silent_until {
        if now.0 < until.0 {
            return Burst::Silenced;
        }
        lines.silent_until = None;
        lines.said.clear();
    }
    while lines.said.front().is_some_and(|t| now.since(*t) >= window) {
        lines.said.pop_front();
    }
    if lines.said.len() >= burst {
        if silence == 0 {
            return Burst::Silenced;
        }
        lines.silent_until = Some(Ticks(now.0 + silence));
        return Burst::SilencedNow(silence.div_ceil(100).min(u64::from(u16::MAX)) as u16);
    }
    lines.said.push_back(now);
    Burst::Ok
}

/// One file of a zip archive, at most [`voice::MAX_TABLE_BYTES`] + 1 bytes
/// of it (so an oversized table is refused by the parser, not cut). Stored
/// and deflated entries are read; the zone already checked the archive when
/// it loaded the pack.
fn zip_entry(zip: &[u8], name: &str) -> Option<Vec<u8>> {
    let u16_at = |i: usize| Some(u16::from_le_bytes(zip.get(i..i + 2)?.try_into().ok()?));
    let u32_at = |i: usize| Some(u32::from_le_bytes(zip.get(i..i + 4)?.try_into().ok()?));
    // The end of central directory record, searched back from the end.
    let eocd = (0..=zip.len().checked_sub(22)?)
        .rev()
        .find(|&i| zip[i..].starts_with(b"PK\x05\x06"))?;
    let entries = usize::from(u16_at(eocd + 10)?);
    let mut at = u32_at(eocd + 16)? as usize;
    for _ in 0..entries {
        if !zip.get(at..)?.starts_with(b"PK\x01\x02") {
            return None;
        }
        let method = u16_at(at + 10)?;
        let size = u32_at(at + 20)? as usize;
        let name_len = usize::from(u16_at(at + 28)?);
        let extra = usize::from(u16_at(at + 30)?) + usize::from(u16_at(at + 32)?);
        let local = u32_at(at + 42)? as usize;
        let entry_name = zip.get(at + 46..at + 46 + name_len)?;
        at += 46 + name_len + extra;
        if entry_name != name.as_bytes() {
            continue;
        }
        if !zip.get(local..)?.starts_with(b"PK\x03\x04") {
            return None;
        }
        let start =
            local + 30 + usize::from(u16_at(local + 26)?) + usize::from(u16_at(local + 28)?);
        let data = zip.get(start..start.checked_add(size)?)?;
        let cap = voice::MAX_TABLE_BYTES + 1;
        return match method {
            0 => Some(data[..data.len().min(cap)].to_vec()),
            8 => {
                let mut out = Vec::new();
                flate2::read::DeflateDecoder::new(data)
                    .take(cap as u64)
                    .read_to_end(&mut out)
                    .ok()?;
                Some(out)
            }
            _ => None,
        };
    }
    None
}

/// The phrase table of the `pack_id` archive `player` holds.
fn table(zone: &mut Zone, player: PlayerId, pack_id: &str) -> Option<Arc<PhraseTable>> {
    let sha = extension::held_pack_sha256(zone, player, pack_id)?;
    if let Some(t) = zone.res.get::<Tables>().and_then(|t| t.0.get(&sha)) {
        return t.clone();
    }
    let parsed = match extension::read_pack_archive(zone, &sha)
        .and_then(|zip| zip_entry(&zip, PHRASES_PATH))
    {
        None => {
            tracing::error!(target: "voice", pack = pack_id, "the pack has no readable {PHRASES_PATH}; its phrases are off");
            None
        }
        Some(bytes) => match PhraseTable::parse_bytes(&bytes) {
            Ok(t) => {
                tracing::info!(target: "voice", pack = pack_id, phrases = t.phrases.len(), "phrase table loaded");
                Some(Arc::new(t))
            }
            Err(e) => {
                tracing::error!(target: "voice", pack = pack_id, code = e.code(), "{PHRASES_PATH}: {e}; its phrases are off");
                None
            }
        },
    };
    zone.res
        .get_or_default::<Tables>()
        .0
        .insert(sha, parsed.clone());
    parsed
}

fn nack(zone: &mut Zone, player: PlayerId, pack_id: &str, reason: u8, seconds: Option<u16>) {
    if let Ok(b) = (VoiceMessage::Nack { reason, seconds }).encode() {
        extension::send_data(zone, player, pack_id, &b);
    }
}

fn on_play_req(zone: &mut Zone, player: PlayerId, arena: ArenaId, pack_id: &str, clip_id: u8) {
    let (clips, interval) = clip_settings(zone, arena);
    if !take_slot(zone, player, interval) {
        tracing::trace!(target: "voice", pid = player.0, "request too fast; dropped");
        return;
    }
    if clip_id > clips {
        tracing::debug!(target: "voice", pid = player.0, clip_id, clips, "invalid clip id");
        nack(zone, player, pack_id, NACK_INVALID_CLIP, None);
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
        if extension::has_pack(zone, to, pack_id) {
            extension::send_data(zone, to, pack_id, &play);
        }
    }
}

fn on_say_req(
    zone: &mut Zone,
    player: PlayerId,
    arena: ArenaId,
    pack_id: &str,
    voice_id: u8,
    code: voice::Code,
) {
    // Every request counts against the burst, whatever its answer, so asking
    // for phrases that do not exist or lines the player may not say costs
    // the server no more than saying lines (spec: the server's rules, 1).
    let (enabled, burst, window, silence) = line_settings(zone, arena);
    match take_line(zone, player, burst, window, silence) {
        Burst::Ok => {}
        Burst::SilencedNow(s) => {
            nack(zone, player, pack_id, NACK_SILENCED, Some(s));
            return;
        }
        Burst::Silenced => return,
    }
    let Some(table) = table(zone, player, pack_id) else {
        return;
    };
    let Some(phrase) = table
        .phrase(&code)
        .filter(|_| table.voice(voice_id).is_some())
    else {
        tracing::debug!(target: "voice", pid = player.0, %code, voice_id, "unknown phrase or voice");
        nack(zone, player, pack_id, NACK_UNKNOWN_PHRASE, None);
        return;
    };
    let team = phrase.scope == VoiceScope::Team;
    let mask = if team {
        chat::mask_type::FREQ
    } else {
        chat::mask_type::PUB
    };
    if !enabled || !chat::allowed(zone, player, mask) {
        nack(zone, player, pack_id, NACK_NOT_ALLOWED, None);
        return;
    }
    let Some(pos) = zone.players.get(player).map(|p| p.pos) else {
        return;
    };
    let text = voice::fill_square(&phrase.text, i32::from(pos.x), i32::from(pos.y));
    let Some(heard) = chat::say_as(zone, player, team, &text) else {
        nack(zone, player, pack_id, NACK_NOT_ALLOWED, None);
        return;
    };
    let Ok(say) = (VoiceMessage::Say {
        pid: player.0,
        scope: phrase.scope,
        voice: voice_id,
        code,
    })
    .encode() else {
        return;
    };
    for to in heard {
        if extension::has_pack(zone, to, pack_id) {
            extension::send_data(zone, to, pack_id, &say);
        }
    }
}

fn on_data(zone: &mut Zone, ev: &ExtensionData) {
    if !served(zone, &ev.pack_id) {
        return;
    }
    let player = ev.player;
    let msg = match VoiceMessage::decode(&ev.payload) {
        Ok(m @ (VoiceMessage::PlayReq { .. } | VoiceMessage::SayReq { .. })) => m,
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
    if !extension::has_pack(zone, player, &ev.pack_id) {
        return;
    }
    match msg {
        VoiceMessage::PlayReq { clip_id } => {
            on_play_req(zone, player, arena, &ev.pack_id, clip_id);
        }
        VoiceMessage::SayReq { voice, code } => {
            on_say_req(zone, player, arena, &ev.pack_id, voice, code);
        }
        _ => {}
    }
}

/// The `voice` module. Needs `extension` loaded to receive anything, and
/// `chat` to send phrases.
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
                p.ext.remove::<Lines>();
            }
        }
        zone.res.remove::<Tables>();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A zip with one file, stored (method 0) or deflated (method 8), laid
    /// out as the zip format says.
    fn zip_with(name: &str, data: &[u8], method: u16) -> Vec<u8> {
        let body = if method == 8 {
            use std::io::Write;
            let mut e =
                flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(data).unwrap();
            e.finish().unwrap()
        } else {
            data.to_vec()
        };
        let n = (name.len() as u16).to_le_bytes();
        let m = method.to_le_bytes();
        let packed = (body.len() as u32).to_le_bytes();
        let len = (data.len() as u32).to_le_bytes();
        let mut z = Vec::new();
        z.extend_from_slice(b"PK\x03\x04\x14\0\0\0");
        z.extend_from_slice(&m);
        z.extend_from_slice(&[0; 8]);
        z.extend_from_slice(&packed);
        z.extend_from_slice(&len);
        z.extend_from_slice(&n);
        z.extend_from_slice(&[0, 0]);
        z.extend_from_slice(name.as_bytes());
        z.extend_from_slice(&body);
        let cd = z.len() as u32;
        z.extend_from_slice(b"PK\x01\x02\x14\0\x14\0\0\0");
        z.extend_from_slice(&m);
        z.extend_from_slice(&[0; 8]);
        z.extend_from_slice(&packed);
        z.extend_from_slice(&len);
        z.extend_from_slice(&n);
        z.extend_from_slice(&[0; 12]);
        z.extend_from_slice(&0u32.to_le_bytes());
        z.extend_from_slice(name.as_bytes());
        let cd_len = z.len() as u32 - cd;
        z.extend_from_slice(b"PK\x05\x06\0\0\0\0\x01\0\x01\0");
        z.extend_from_slice(&cd_len.to_le_bytes());
        z.extend_from_slice(&cd.to_le_bytes());
        z.extend_from_slice(&[0, 0]);
        z
    }

    fn stored_zip(name: &str, data: &[u8]) -> Vec<u8> {
        zip_with(name, data, 0)
    }

    /// A deflated phrase table (what zip tools and oss-pack write) reads
    /// back as it was.
    #[test]
    fn a_deflated_entry_is_inflated() {
        let table = "voice\t1\tStandard\nmenu\tg\tGlobal\nsay\tgh\tglobal\tHi\tHi!\n".repeat(20);
        let z = zip_with(PHRASES_PATH, table.as_bytes(), 8);
        assert!(z.len() < table.len(), "it really is compressed");
        assert_eq!(
            zip_entry(&z, PHRASES_PATH).as_deref(),
            Some(table.as_bytes())
        );
    }

    /// A deflated entry that inflates past the table's cap stops one byte
    /// over it, so the parser refuses it as too long without the server
    /// inflating the rest.
    #[test]
    fn a_deflated_entry_is_inflated_only_to_the_cap() {
        let big = vec![b'#'; 4 * voice::MAX_TABLE_BYTES];
        let z = zip_with(PHRASES_PATH, &big, 8);
        let out = zip_entry(&z, PHRASES_PATH).unwrap();
        assert_eq!(out.len(), voice::MAX_TABLE_BYTES + 1);
    }

    /// A method other than stored or deflate is not read.
    #[test]
    fn an_unknown_method_is_not_read() {
        let z = zip_with(PHRASES_PATH, b"voice\t1\tA\n", 12);
        assert_eq!(zip_entry(&z, PHRASES_PATH), None);
    }

    #[test]
    fn a_stored_entry_is_found_by_name() {
        let z = stored_zip(PHRASES_PATH, b"voice\t1\tA\n");
        assert_eq!(
            zip_entry(&z, PHRASES_PATH).as_deref(),
            Some(&b"voice\t1\tA\n"[..])
        );
        assert_eq!(zip_entry(&z, "assets/other.txt"), None);
        assert_eq!(zip_entry(b"not a zip", PHRASES_PATH), None);
    }
}
