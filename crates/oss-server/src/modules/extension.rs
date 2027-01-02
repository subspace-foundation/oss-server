//! `extension`: the Open SubSpace extension handshake, pack downloads and
//! pack `DATA` routing.
//!
//! Implements the server side of the extension spec 0.1.0 (draft): the
//! extension frame (`oss_proto::ext`, provisional type `0x40`), its `CAPS` /
//! `CAPS_ACK` handshake, `PACK_WANT` answered with `PACK_BLOB` over a sized
//! transfer or with `PACK_UNAVAILABLE`, and `DATA` routed to other modules by
//! pack id.
//!
//! # Packs
//!
//! A zone serves pack archives from `Packs:Directory` (default `packs`), one
//! file per pack and version, named `<pack_id>-<version>.zip`, keyed by the
//! SHA-256 of the file. They are listed in `[Packs]`:
//!
//! ```ini
//! [Packs]
//! Required = example.voice-menu 1.0.0
//! Optional = example.lights 1.0.0, example.hud 0.2.1
//! ```
//!
//! - In `global.conf` this is the zone's catalog: the packs every `CAPS_ACK`
//!   offers, flagged required or optional as listed there. A client that
//!   offers `pack_list` is granted it and gets the whole catalog in
//!   `PACK_LIST` frames sent right after its `CAPS_ACK`, which then lists no
//!   packs. Any other client gets the packs that fit in the `CAPS_ACK` frame,
//!   required first; the rest are left out for it, with a warning. `CAPS` arrives
//!   right after login, before the player picks an arena, so the offer can't
//!   depend on the arena. For a client without `pack_list` it is fixed for
//!   the session. A `pack_list` client is told of packs the zone adds later
//!   (a feature installed while it is online) in `PACK_LIST_ADD` frames, sent
//!   by [`announce_catalogue`] once the change has succeeded; until then,
//!   entry to an arena that already requires such a pack, while global
//!   `[Packs]` lists it, is held rather than refused, for at most
//!   `PackWaitSeconds` (or [`DEFAULT_PACK_WAIT_SECONDS`] when that is 0).
//! - In an arena's `arena.conf` it is what the arena needs, chosen from the
//!   catalog. An arena that requires a pack the catalog doesn't list can't be
//!   satisfied by anyone, so it refuses everyone and the error is logged; an
//!   optional pack the catalog doesn't list is skipped with a warning.
//!
//! The server refuses entry if a required pack needs a newer script API
//! or extension protocol than the client's `CAPS` reports, even for a
//! cached pack, and answers `PACK_WANT` for an incompatible pack with
//! `PACK_UNAVAILABLE` reason 2 (refused) rather than the pack (pack-format
//! 0.10.0, Compatibility gates).
//! Otherwise, entering an arena whose `Required` list is not empty waits until the
//! client holds each required pack: listed in its `CAPS`, or sent to it. A
//! client that never sent `CAPS` (Continuum, or any classic client), that
//! can't get a required pack, or that misses the entry deadline is refused.
//! `Extensions:PackAskSeconds` (default 3, minimum 1) allows time for the
//! first request for a missing required pack. Asking for a pack already
//! held doesn't count. A shorter nonzero `Extensions:PackWaitSeconds` caps
//! this grace. Each new request for a missing required pack restarts the
//! download wait (default 30 seconds, unlimited at 0). A refused player is told why
//! and sent to the first running arena they can enter. If there is none,
//! they are told so and disconnected, as pack-format 0.8.0 says: the protocol
//! has no message that refuses arena entry, so a client kept connected outside
//! any arena would wait on its loading screen for an arena that never comes.
//! Arenas with an empty `Required` list admit everyone, and a client
//! that never sent `CAPS` is never sent an extension frame.
//!
//! A pack whose manifest says `cosmetic = true` is always optional
//! (pack-format, "Cosmetic packs"): listed under `Required`, in `global.conf`
//! or an arena's `arena.conf`, it is offered as optional and holds no one out
//! of an arena, and the zone's log says so once.
//!
//! Every listed archive goes through the pack format's archive checks
//! ([`super::pack_archive`]: zip safety, paths, file types, limits, the
//! manifest, `[files]` hashes), and its manifest's `pack_id` and `version`
//! must be the ones its `[Packs]` entry and file name give. A required pack
//! that fails is logged as an error with the spec's message, and every arena
//! that requires it refuses everyone; an optional one is left out of the
//! catalog with a warning (spec page `pack-format`, "Zone declaration").
//!
//! # Capabilities
//!
//! `positions_ext` is granted when the client offers it and
//! `Extensions:PositionsExt` in `global.conf` is on (the default). A granted
//! player is marked with [`PositionsExt`], and the `game` module then relays
//! every position to it as `POS_EXT` instead of the original packets.
//!
//! `position_rate` is granted when the client offers it and
//! `Extensions:PositionDelay` in `global.conf` is above 0 (default
//! [`DEFAULT_POSITION_DELAY`] ticks): the granted delay is that setting, or the
//! client's offer when that is longer. A granted player is marked with
//! [`PositionRate`]; it sends positions that often, and the `game` module
//! passes the extra ones only to recipients that also hold the grant and see
//! the player on screen (spec page `position-rate`), at most
//! `Extensions:PositionRateRecipients` of them per update, the nearest
//! (default [`DEFAULT_POSITION_RATE_RECIPIENTS`]; 0 = no cap, see
//! [`PositionRateRecipients`]). The settings packet, and so
//! `Misc:SendPositionDelay` for every other client, is unchanged.
//!
//! `max_datagram` is granted when the client offers it and
//! `Extensions:MaxDatagram` in `global.conf` is above 0 (default
//! [`DEFAULT_MAX_DATAGRAM`] bytes, never above 1400): the grant is the smaller
//! of the offer and that ceiling. Right after the `CAPS_ACK` that grants it,
//! the connection switches to the larger transport limits (spec page
//! `extension-packet`, "Core transport with `max_datagram`"): datagrams of up
//! to N bytes, slices of N − 32 and 64 reliables in flight. The session's
//! extension frame limit becomes N − 32 too. Clients that do not offer it, and
//! classic clients, keep the original limits.
//!
//! `compress` (zstd) is granted when the client offers it and
//! `Extensions:Compress` in `global.conf` is on (the default). A granted
//! player is marked with [`Compress`]. From then on [`Zone::send`] and
//! [`Zone::send_many`] send it a reliable packet of at least 1024 bytes as a
//! `COMPRESSED` frame when the rules allow it (spec page `compression`: never
//! positions, maps, the handshake, `PACK_BLOB` or `POS_EXT`), it is shorter,
//! and the frame fits the session's datagram frame limit. A larger frame would
//! need a sized transfer, which is not ordered with reliable packets, so that
//! packet goes as it is. A `COMPRESSED` frame from a granted client is
//! decompressed and its packet handled as if it had arrived reliably. Without
//! the grant it is ignored, and a hostile one is dropped.
//!
//! `commands` is granted when the client offers it and the `cmdlist` module
//! is loaded ([`CommandDiscovery`]); `ship_visual` when the client offers it
//! and the `shipvisual` module is loaded ([`ShipVisuals`]). A player granted
//! `ship_visual` is marked with [`ShipVisualGranted`].
//!
//! `pack_list` is granted whenever the client offers it (see "Packs" above).
//!
//! `staff_levels` is granted whenever the client offers it; a granted player
//! is marked with [`StaffLevelsGranted`] and gets `STAFF_LEVELS` while the
//! zone shows staff levels ([`super::stafflevels`], loaded with this module).
//!
//! `level_file_swap` is granted whenever the client offers it; a granted
//! player is marked with [`LevelFileSwapGranted`] and is sent `LEVEL_FILE`
//! when its arena's graphics files change ([`super::level_swap`], loaded with
//! this module).
//!
//! `personal_packs` is granted only when `Extensions:PersonalPacks` in
//! `global.conf` allows it (off by default; spec page `pack-format`,
//! "Personal packs"). `all` (or `1`) allows every scope, `hud_style` only
//! that one; `0`, or any other value, allows none, so a mistyped setting
//! fails closed. The grant is the first scope in the client's offer, in its
//! preference order, that the setting allows; with none left, nothing is
//! granted. A personal pack has no `pack_idx`, so it never sends or receives
//! `DATA` through the zone, granted or not.
//!
//! `pack_signatures` is granted whenever the client offers it. A pack whose
//! archive has a `<pack_id>-<version>.pack.sig` beside it in the pack folder
//! that verifies against the archive's hash, with the key it carries
//! ([`pack_archive::verify_pack_signature`]), is signed in a granted
//! client's `CAPS_ACK`, `PACK_LIST` and `PACK_LIST_ADD` entries; one that
//! doesn't verify is logged when the pack loads and never sent. A `CAPS_ACK`
//! whose packs don't all fit loses signatures, the last first, before it
//! loses packs. A client that doesn't offer the capability gets the same
//! frames as from a zone with no signatures.
//!
//! The signature file is read once, with its archive, when the pack first
//! loads: adding, replacing or removing a `.pack.sig` beside a pack the zone
//! has already loaded takes a restart. A feature bundle may carry its pack's
//! signature, which [`super::features::bundle::pack_signature`] checks; an
//! install or update writes one that verifies beside the archive, in its
//! transaction (zone-link 0.42.0), so a pack that first loads after the op
//! is sent signed.
//!
//! `pack_cues` is granted whenever the client offers it; a granted player is
//! marked with [`PackCuesGranted`], and [`send_cue`] sends it a `CUE` on its
//! `pack_idx` for a pack it holds (pack-cues 0.1.0), at most
//! [`CUES_PER_SECOND`] to a player for one pack in each whole second (pack
//! cues' limit on music changes; one over it is dropped). The quest `music`
//! action sends one ([`super::npc::quest`], npc 0.37.2).
//!
//! `hud_layout` is granted whenever the client offers it; a granted player is
//! marked with [`HudLayoutGranted`] and is sent `HUD_POLICY` on each arena
//! entry, and again whenever its arena's settings are reloaded (spec page
//! `extension-packet`, "HUD_POLICY"). A client without the grant is never
//! sent one. The policy comes from two settings in the arena's `arena.conf`
//! ([`HudPolicySetting`]):
//!
//! - `[HUD] PackSlots`: which HUD slots packs may take. `all` (the default),
//!   `none`, or a comma-separated list of slot names from the slot table
//!   (`energy_bar`, `energy_number`, `effects`, `status`, `items`, `weapons`,
//!   `radar`, `stat_box`, `chat`, `centre_note`; case, spaces and empty
//!   entries are ignored). `all` and `none` must stand alone. An unknown
//!   name is logged and left out.
//! - `[HUD] PlayerStyles`: whether the player's personal HUD styles may run
//!   in the arena, `on` (the default) or `off`. Only `off`, `no`, `false` or
//!   `0` turn them off. It limits the arena only: which `personal_packs`
//!   scope the zone grants is still `Extensions:PersonalPacks`.
//!
//! Nothing else the client offers is granted yet.
//!
//! # Pack data
//!
//! A module that implements a pack's server side listens for
//! [`ExtensionData`] with its pack id and answers with [`send_data`], which
//! stamps the player's `pack_idx` for that pack.
//!
//! Malformed frames are dropped and logged at debug level. Nothing here
//! disconnects a player.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use oss_proto::ext::{
    self, AckPack, Capabilities, Caps, CapsAck, ExtError, Frame, HudPolicy, Message, PackEntry,
    PackSignature, Via, check_ack, compress, compression, cues::Cue,
};
use sha2::{Digest, Sha256};

use crate::arena::{ArenaId, ArenaStatus};
use crate::module::{Module, ModuleError};
use crate::net::SendFlags;
use crate::player::PlayerId;
use crate::registry::{Event, Owner, Scope};
use crate::time::{TICKS_PER_SECOND, Ticks};
use crate::zone::Zone;

use super::arenaman::{ArenaAction, ArenaActionKind};
use super::core::{Action, ArenaEntryGate, PlayerAction};
pub use super::level_swap::LevelFileSwapGranted;
use super::pack_archive;

/// Default folder for pack archives, relative to the zone directory.
pub const DEFAULT_PACK_DIR: &str = "packs";

// ---- the [Packs] setting ----------------------------------------------------

/// A pack named in `[Packs]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackRef {
    /// Pack id.
    pub pack_id: String,
    /// Version text, `major.minor.patch`.
    pub version: String,
}

/// A parsed `[Packs]` section.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PacksSetting {
    /// `Required`, in order.
    pub required: Vec<PackRef>,
    /// `Optional`, in order.
    pub optional: Vec<PackRef>,
}

/// Why a `[Packs]` section is invalid, with the spec's code and message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PacksError {
    /// `bad_setting_entry`, `invalid_pack_id`, `invalid_version` or
    /// `duplicate_pack`.
    pub code: &'static str,
    /// `Required` or `Optional`.
    pub r#where: &'static str,
    /// The message to log.
    pub message: String,
}

impl std::fmt::Display for PacksError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Whether `id` is a valid pack id: 1–64 of `a`–`z`, `0`–`9`, `.`, `_`, `-`.
pub fn valid_pack_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
}

/// Parses `major.minor.patch`: decimal, no leading zeros, each part ≤ 65535.
pub fn parse_version(v: &str) -> Option<[u16; 3]> {
    let mut out = [0u16; 3];
    let mut parts = v.split('.');
    for slot in &mut out {
        let p = parts.next()?;
        if p.is_empty()
            || p.len() > 5
            || !p.bytes().all(|c| c.is_ascii_digit())
            || (p.len() > 1 && p.starts_with('0'))
        {
            return None;
        }
        *slot = p.parse().ok()?;
    }
    parts.next().is_none().then_some(out)
}

/// Parses the `Required` and `Optional` settings of `[Packs]` (the spec's
/// `parse_packs_setting`). An empty or missing setting means no packs.
pub fn parse_packs_setting(required: &str, optional: &str) -> Result<PacksSetting, PacksError> {
    let mut out = PacksSetting::default();
    let mut seen = HashSet::new();
    for (field, text, list) in [
        ("Required", required, &mut out.required),
        ("Optional", optional, &mut out.optional),
    ] {
        if text.trim().is_empty() {
            continue;
        }
        for entry in text.split(',') {
            let entry = entry.trim();
            let words: Vec<&str> = entry.split_whitespace().collect();
            let [id, version] = words[..] else {
                return Err(PacksError {
                    code: "bad_setting_entry",
                    r#where: field,
                    message: format!(
                        "{field} entry \"{entry}\" must be a pack id and a version, like \"example.voice-menu 1.0.0\"."
                    ),
                });
            };
            if !valid_pack_id(id) {
                return Err(PacksError {
                    code: "invalid_pack_id",
                    r#where: field,
                    message: format!(
                        "{field} pack id \"{id}\" is not a valid pack id: use lowercase letters, digits, \".\", \"_\" or \"-\" (at most 64)."
                    ),
                });
            }
            if parse_version(version).is_none() {
                return Err(PacksError {
                    code: "invalid_version",
                    r#where: field,
                    message: format!(
                        "{field} version \"{version}\" is not a version like \"1.0.0\" (each part at most 65535)."
                    ),
                });
            }
            if !seen.insert(id.to_owned()) {
                return Err(PacksError {
                    code: "duplicate_pack",
                    r#where: field,
                    message: format!("\"{id}\" is listed more than once in [Packs]."),
                });
            }
            list.push(PackRef {
                pack_id: id.to_owned(),
                version: version.to_owned(),
            });
        }
    }
    Ok(out)
}

// ---- the zone's catalog -----------------------------------------------------

/// A pack archive the zone serves.
#[derive(Debug)]
pub struct ZonePack {
    /// Pack id.
    pub pack_id: String,
    /// Version.
    pub version: [u16; 3],
    /// SHA-256 of the archive.
    pub sha256: [u8; 32],
    api_version: u8,
    min_ext_protocol: u8,
    /// The manifest says `cosmetic = true`: never required.
    pub cosmetic: bool,
    /// The manifest's `game_hud`: the game HUD version a HUD pack reads.
    pub game_hud: Option<[u16; 3]>,
    /// The complete `PACK_BLOB` frame, sent as a sized transfer.
    blob: Arc<[u8]>,
    /// The publisher's signature from `<pack_id>-<version>.pack.sig` beside
    /// the archive, kept only if it verified against the archive's hash
    /// (spec `pack-format`, "Where a signature travels").
    pub signature: Option<PackSignature>,
}

impl ZonePack {
    fn entry(&self) -> PackEntry {
        PackEntry {
            id: self.pack_id.clone(),
            version: self.version,
            sha256: self.sha256,
        }
    }

    /// The pack's entry at `pack_idx`, signed when `signed` (the session
    /// granted `pack_signatures`) and the zone holds a signature for it.
    fn ack(&self, required: bool, pack_idx: u16, signed: bool) -> AckPack {
        AckPack {
            pack: self.entry(),
            required,
            pack_idx,
            signature: if signed { self.signature.clone() } else { None },
        }
    }
}

/// Reads `<dir>/<pack_id>-<version>.pack.sig` beside a pack archive and
/// verifies it against the archive's hash, with the key it carries as the
/// one trusted key (spec `pack-format`, "Where a signature travels"). No
/// file is no signature; one that doesn't verify is logged and not kept.
fn read_pack_signature(
    zone: &Zone,
    dir: &std::path::Path,
    r: &PackRef,
    sha256: &[u8; 32],
) -> Option<PackSignature> {
    let path = dir.join(format!("{}-{}.pack.sig", r.pack_id, r.version));
    let bytes = zone.cfg.source().read(&path)?;
    let checked = std::str::from_utf8(&bytes)
        .map_err(|_| "The signature file is not a pack signature.".to_string())
        .and_then(|text| {
            let key = pack_archive::parse_pack_signature(text)
                .map_err(|e| e.message)?
                .key;
            pack_archive::verify_pack_signature(sha256, text, &[key]).map_err(|e| e.message)
        });
    match checked {
        Ok(s) => {
            tracing::info!(target: "extension", pack = %r.pack_id, version = %r.version, key = %pack_archive::hex(&s.key), "pack signature loaded");
            Some(PackSignature {
                key: s.key,
                sig: s.sig,
            })
        }
        Err(why) => {
            tracing::warn!(target: "extension", file = %path.display(), "pack signature not sent: {why}");
            None
        }
    }
}

#[derive(Default)]
struct Catalog {
    dir: PathBuf,
    /// `Extensions:PositionsExt`: grant `positions_ext` when offered.
    positions_ext: bool,
    /// `Extensions:PositionDelay`: the shortest `position_rate` delay granted,
    /// in ticks; 0 grants none.
    position_delay: u8,
    /// `Extensions:MaxDatagram`: the largest `max_datagram` granted, in
    /// bytes; 0 grants none.
    max_datagram: u16,
    /// `Extensions:Compress`: grant `compress` (zstd) when offered.
    compress: bool,
    /// `Extensions:PersonalPacks`: the `personal_packs` scopes the operator
    /// allows; empty grants none.
    personal_scopes: &'static [u8],
    /// `Extensions:PackWaitSeconds`, in ticks: how long arena entry waits
    /// after a required request; 0 allows unlimited download time.
    pack_wait: u64,
    /// Grace for the first required request, in ticks.
    pack_ask: u64,
    /// Packs in the order they joined, with whether any list requires them.
    packs: Vec<(Arc<ZonePack>, bool)>,
    /// Arena-only packs (zone-link 0.5.0): listed by owner arenas only, never
    /// by global `[Packs]`. Offered only to players entering or in an arena
    /// that lists them, always optional.
    arena_only: Vec<Arc<ZonePack>>,
    /// Listed packs that failed their checks: id, version and why.
    failed: Vec<(String, String, String)>,
}

/// The catalog's pack for an arena's `[Packs]` entry.
fn catalog_pack(zone: &Zone, r: &PackRef) -> Option<Arc<ZonePack>> {
    let version = parse_version(&r.version)?;
    zone.res.get::<Catalog>().and_then(|c| {
        c.packs
            .iter()
            .map(|(p, _)| p)
            .chain(c.arena_only.iter())
            .find(|p| p.pack_id == r.pack_id && p.version == version)
            .cloned()
    })
}

/// Reads `<dir>/<id>-<version>.zip` and runs the pack format's checks on it
/// ([`pack_archive::check_listed`]), adding it to the catalog if it passes.
/// A required pack that fails is an error in the log, an optional one a
/// warning. `[Packs]` parsing already refused a pack id listed twice.
fn load_pack(zone: &mut Zone, r: &PackRef, required: bool) -> Option<Arc<ZonePack>> {
    load_pack_as(zone, r, required, false)
}

/// [`load_pack`], into the arena-only packs when `arena_only`.
fn load_pack_as(
    zone: &mut Zone,
    r: &PackRef,
    required: bool,
    arena_only: bool,
) -> Option<Arc<ZonePack>> {
    let version = parse_version(&r.version)?;
    let dir = zone.res.get_or_default::<Catalog>().dir.clone();
    let path = dir.join(format!("{}-{}.zip", r.pack_id, r.version));
    let checked = match zone.cfg.source().read(&path) {
        None => {
            tracing::error!(target: "extension", file = %path.display(), "pack archive not found");
            Err("the pack archive is not in the zone's pack folder".to_string())
        }
        Some(zip) => match pack_archive::check_listed(&zip, &r.pack_id, &r.version) {
            Ok(pack) => Ok((zip, pack)),
            Err(e) => {
                if required {
                    tracing::error!(target: "extension", file = %path.display(), code = e.code(), "required pack refused: {e}");
                } else {
                    tracing::warn!(target: "extension", file = %path.display(), code = e.code(), "optional pack left out: {e}");
                }
                Err(e.to_string())
            }
        },
    };
    let (zip, checked) = match checked {
        Ok(c) => c,
        Err(why) => {
            zone.res.get_or_default::<Catalog>().failed.push((
                r.pack_id.clone(),
                r.version.clone(),
                why,
            ));
            return None;
        }
    };
    let sha256 = checked.archive_sha256;
    let cosmetic = checked.manifest.cosmetic;
    let game_hud = checked.manifest.game_hud;
    let required = if required && cosmetic {
        tracing::warn!(target: "extension", pack = %r.pack_id, version = %r.version, "required pack is cosmetic; offered as optional");
        false
    } else {
        required
    };
    // the long flag: the payload runs to the end of the sized transfer
    let frame = Frame {
        pack_idx: ext::CONTROL,
        long: true,
        message: Message::PackBlob { sha256, zip },
    };
    let blob = match frame.encode(Via::Sized) {
        Ok(b) => Arc::from(b),
        Err(e) => {
            tracing::error!(target: "extension", file = %path.display(), "pack archive can't be sent: {e}");
            return None;
        }
    };
    let signature = read_pack_signature(zone, &dir, r, &sha256);
    let pack = Arc::new(ZonePack {
        pack_id: r.pack_id.clone(),
        version,
        sha256,
        api_version: checked.manifest.api_version,
        min_ext_protocol: checked.manifest.min_ext_protocol,
        cosmetic,
        game_hud,
        blob,
        signature,
    });
    tracing::info!(target: "extension", pack = %r.pack_id, version = %r.version, arena_only, "pack loaded");
    let c = zone.res.get_or_default::<Catalog>();
    if arena_only {
        c.arena_only.push(pack.clone());
    } else {
        c.packs.push((pack.clone(), required));
    }
    Some(pack)
}

/// Adds packs that global `[Packs]` lists now but the catalog lacks (a
/// feature installed since the zone started, say), so an arena whose
/// config changed with them finds them. Packs are only ever added: a
/// session may still fetch one that is no longer listed. Arena config
/// changes are seen before the global one, so this runs for each arena.
fn refresh_catalog(zone: &mut Zone) {
    if zone.res.get::<Catalog>().is_none() {
        return;
    }
    let Ok(setting) = read_setting(&zone.cfg.global().clone()) else {
        return;
    };
    let listed = setting
        .required
        .iter()
        .map(|r| (r, true))
        .chain(setting.optional.iter().map(|r| (r, false)));
    for (r, required) in listed {
        // an arena-only pack global [Packs] now lists is offered as any pack is
        let version = parse_version(&r.version);
        if let Some(c) = zone.res.get_mut::<Catalog>()
            && let Some(i) = c
                .arena_only
                .iter()
                .position(|p| p.pack_id == r.pack_id && Some(p.version) == version)
        {
            let p = c.arena_only.remove(i);
            let required = required && !p.cosmetic;
            c.packs.push((p, required));
            continue;
        }
        if catalog_pack(zone, r).is_none() && failed_pack(zone, r).is_none() {
            load_pack(zone, r, required);
        }
    }
}

/// Why a listed pack isn't in the catalog: it failed its checks (the
/// message), or `None` when the zone's `[Packs]` doesn't list it.
fn failed_pack(zone: &Zone, r: &PackRef) -> Option<String> {
    zone.res.get::<Catalog>().and_then(|c| {
        c.failed
            .iter()
            .find(|(id, v, _)| *id == r.pack_id && *v == r.version)
            .map(|(_, _, why)| why.clone())
    })
}

/// Whether the zone's global `[Packs]` lists `pack` now. The catalog only
/// grows (a session may still fetch a pack taken off the list), so a pack an
/// install added and its rollback took off again is still in it: only a
/// listed one may be announced or waited for.
fn listed_now(zone: &Zone, pack: &ZonePack) -> bool {
    read_setting(zone.cfg.global()).is_ok_and(|s| {
        s.required
            .iter()
            .chain(s.optional.iter())
            .any(|r| r.pack_id == pack.pack_id && parse_version(&r.version) == Some(pack.version))
    })
}

/// The version global `[Packs]` lists `pack_id` at now, if it lists it.
fn zone_lists_id(zone: &Zone, pack_id: &str) -> Option<String> {
    read_setting(zone.cfg.global()).ok().and_then(|s| {
        s.required
            .iter()
            .chain(s.optional.iter())
            .find(|r| r.pack_id == pack_id)
            .map(|r| r.version.clone())
    })
}

fn read_setting(cfg: &crate::config::ConfigFile) -> Result<PacksSetting, PacksError> {
    parse_packs_setting(
        cfg.get("Packs", "Required").unwrap_or(""),
        cfg.get("Packs", "Optional").unwrap_or(""),
    )
}

// ---- per-arena and per-player state -----------------------------------------

/// What an arena needs, from its `[Packs]`.
#[derive(Debug, Default)]
struct ArenaPacks {
    required: Vec<Arc<ZonePack>>,
    /// `[Packs]` was invalid or a required pack couldn't be loaded: nobody
    /// can satisfy this arena.
    broken: bool,
    /// Its arena-only packs, offered to players entering or in it.
    only: Vec<Arc<ZonePack>>,
}

/// Marks a player whose `CAPS_ACK` granted `positions_ext`: from then on it
/// is relayed positions as `POS_EXT` only. Inserted when that `CAPS_ACK` is
/// sent, removed with the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PositionsExt {
    /// The session's datagram frame limit, for packing `POS_EXT` frames.
    pub max_frame: usize,
}

/// `Extensions:PackWaitSeconds` when it is not set: how long arena entry
/// waits for a client downloading required packs.
pub const DEFAULT_PACK_WAIT_SECONDS: i32 = 30;

/// How long entry waits for a pack not yet announced when
/// `Extensions:PackWaitSeconds` is 0 (wait forever): the default wait.
fn coming_wait() -> u64 {
    Ticks::from_duration(std::time::Duration::from_secs(
        DEFAULT_PACK_WAIT_SECONDS as u64,
    ))
    .0
}

/// `Extensions:PositionDelay` when it is not set: 20 positions a second.
pub const DEFAULT_POSITION_DELAY: u8 = 5;

/// `Extensions:PositionRateRecipients` when it is not set.
pub const DEFAULT_POSITION_RATE_RECIPIENTS: u16 = 32;

/// `Extensions:PositionRateRecipients`, a zone resource: the most granted
/// recipients a fast sender's not-due update goes to, the nearest that have it
/// on screen; 0 = no cap. Spectators of the sender and players attached to it
/// are not counted and always get every update. Recipients over the cap get
/// the sender at the classic cadence, as recipients without the grant do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PositionRateRecipients(pub u16);

/// Marks a player whose `CAPS_ACK` granted `position_rate`: its client sends
/// a position every `delay` ticks, and the `game` module thins those for
/// recipients without the grant. Inserted when that `CAPS_ACK` is sent,
/// removed with the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PositionRate {
    /// The granted delay between position packets, in ticks.
    pub delay: u8,
}

/// The `position_rate` delay to grant for an offer, given the zone's
/// shortest (0 = never): the longer of the two, or `None`.
pub fn grant_position_delay(offered: Option<u8>, zone_delay: u8) -> Option<u8> {
    let offered = offered?;
    (zone_delay > 0).then(|| offered.max(zone_delay).min(*ext::POSITION_RATE_RANGE.end()))
}

/// Marks a player whose `CAPS_ACK` granted `compress` (zstd): large
/// reliable packets to it may go as `COMPRESSED`, and `COMPRESSED` from it is
/// decoded. Inserted when that `CAPS_ACK` is sent, removed with the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Compress {
    /// The session's datagram frame limit: a `COMPRESSED` frame is sent only
    /// when it fits.
    pub max_frame: usize,
}

/// Whether a packet sent with `flags` is worth trying to compress at all:
/// reliable and at least [`compress::MIN_LEN`] bytes. Cheap, so the send
/// path can ask it of every packet.
pub fn worth_compressing(data: &[u8], flags: SendFlags) -> bool {
    flags.reliable && data.len() >= compress::MIN_LEN
}

/// The datagram frame limit of `player` if it holds the `compress` grant.
pub fn compress_limit(zone: &Zone, player: PlayerId) -> Option<usize> {
    zone.players
        .get(player)
        .and_then(|p| p.ext.get::<Compress>())
        .map(|c| c.max_frame)
}

/// The encoded `COMPRESSED` frame for `packet`, when the rules allow it and
/// it is shorter than the packet. The caller still checks it against the
/// recipient's frame limit.
pub fn compressed_frame(packet: &[u8]) -> Option<Vec<u8>> {
    compress::compress(compress::Dir::S2C, packet)?
        .encode(Via::Sized)
        .ok()
}

/// `Extensions:MaxDatagram` when it is not set: room for a full-size slice
/// on any path with a 1280-byte IPv6 minimum MTU.
pub const DEFAULT_MAX_DATAGRAM: u16 = 1200;

/// The `max_datagram` to grant for an offer, given the zone's ceiling
/// (0 = never): the smaller of the two, or `None`. A ceiling outside
/// [`ext::MAX_DATAGRAM_RANGE`] is brought into it.
pub fn grant_max_datagram(offered: Option<u16>, ceiling: u16) -> Option<u16> {
    let offered = offered.filter(|n| ext::MAX_DATAGRAM_RANGE.contains(n))?;
    (ceiling > 0).then(|| {
        let ceiling = ceiling.clamp(
            *ext::MAX_DATAGRAM_RANGE.start(),
            *ext::MAX_DATAGRAM_RANGE.end(),
        );
        offered.min(ceiling)
    })
}

/// A held arena entry: the player waits here until it has the arena's
/// required packs, or the ask grace or the download wait runs out.
#[derive(Debug)]
struct PackHold {
    /// The arena whose entry is held.
    arena: ArenaId,
    /// When the hold began. It is never updated: a restart is recorded in
    /// `asked`, and the wait is measured from that or from here.
    since: Ticks,
    /// When the wait last restarted: set by the first `PACK_WANT` for a
    /// required pack the server hasn't sent and the client doesn't hold. A
    /// repeat request for the same pack leaves it unchanged.
    asked: Option<Ticks>,
    /// A required pack it asked for can't be sent, so the hold ends.
    unavailable: bool,
}

/// A player's extension session, created by their first valid `CAPS`.
#[derive(Debug)]
struct Session {
    api_version: u8,
    ext_protocol: u8,
    /// Packs offered in `CAPS_ACK`; the index is the `pack_idx`.
    offered: Vec<Arc<ZonePack>>,
    /// Hashes the client said it holds.
    held: HashSet<[u8; 32]>,
    /// Hashes sent to it with `PACK_BLOB`.
    sent: HashSet<[u8; 32]>,
    /// The arena entry held for its required packs, if any.
    /// Set by the entry gate, which only sees the zone shared.
    waiting: Mutex<Option<PackHold>>,
    /// The extension frame limit for datagrams, from the granted
    /// `max_datagram` ([`ext::Grant::max_frame`]).
    max_frame: usize,
    /// Granted `pack_list`: the list came in `PACK_LIST` frames, and packs the
    /// zone adds during the session follow in `PACK_LIST_ADD`.
    pack_list: bool,
    /// Granted `pack_signatures`: entries for packs the zone holds a
    /// signature for carry it, in every message that lists packs.
    pack_signatures: bool,
}

/// How frames to and from `player` travel in datagrams: with the session's
/// frame limit, or the default before the handshake.
fn datagram_via(zone: &Zone, player: PlayerId) -> Via {
    Via::Datagram {
        max_frame: zone
            .players
            .get(player)
            .and_then(|p| p.ext.get::<Session>())
            .map_or(ext::DEFAULT_FRAME_LIMIT, |s| s.max_frame),
    }
}

impl Session {
    fn supports(&self, pack: &ZonePack) -> bool {
        pack.api_version <= self.api_version && pack.min_ext_protocol <= self.ext_protocol
    }

    fn has(&self, sha: &[u8; 32]) -> bool {
        self.held.contains(sha) || self.sent.contains(sha)
    }
    fn offers(&self, sha: &[u8; 32]) -> bool {
        self.offered.iter().any(|p| &p.sha256 == sha)
    }
}

/// Where a player stands with an arena's required packs.
#[derive(Debug, PartialEq, Eq)]
enum Standing {
    /// Nothing required, or everything held.
    Ok,
    /// Still downloading.
    Waiting,
    /// Waiting for a pack the zone lists now but hasn't announced to this
    /// `pack_list` session yet (an install that hasn't finished).
    Coming,
    /// Can't be satisfied this session.
    Refused,
}

/// Whether `arenaown::may_stay` may send `player` to `arena` as far as its
/// required packs go: every pack is one they have, or one they are still
/// to download (the entry hold then waits for it). Only a definite refusal
/// counts against it: a client that can't take the packs, or packs the
/// zone can't serve. An arena with no required packs, or in a zone that
/// doesn't run this module, is fine (oss-server#732).
pub fn packs_ok(zone: &Zone, player: PlayerId, arena: ArenaId) -> bool {
    standing(zone, player, arena) != Standing::Refused
}

fn standing(zone: &Zone, player: PlayerId, arena: ArenaId) -> Standing {
    let Some(needs) = zone
        .arenas
        .get(arena)
        .and_then(|a| a.ext.get::<ArenaPacks>())
    else {
        return Standing::Ok;
    };
    if needs.broken {
        return Standing::Refused;
    }
    if needs.required.is_empty() {
        return Standing::Ok;
    }
    let Some(s) = zone
        .players
        .get(player)
        .and_then(|p| p.ext.get::<Session>())
    else {
        return Standing::Refused;
    };
    // Even a cached or sent pack stays inactive if either compatibility gate fails.
    if needs.required.iter().any(|p| !s.supports(p)) {
        return Standing::Refused;
    }
    if let Some(pack) = needs.required.iter().find(|p| !s.offers(&p.sha256)) {
        // A pack the zone has just added (its install reloaded the arena's
        // config) is announced to a pack_list session once the install has
        // succeeded: hold entry until then rather than refuse, as long as
        // global [Packs] still lists it (a rollback takes it off).
        let coming = s.pack_list
            && zone.res.get::<Catalog>().is_some_and(|c| {
                c.packs
                    .iter()
                    .any(|(p, _)| p.sha256 == pack.sha256 && listed_now(zone, p))
            });
        return if coming {
            Standing::Coming
        } else {
            Standing::Refused
        };
    }
    if needs.required.iter().all(|p| s.has(&p.sha256)) {
        Standing::Ok
    } else {
        Standing::Waiting
    }
}

/// Holds arena entry while a player is still downloading required packs.
struct Gate;

impl ArenaEntryGate for Gate {
    /// Release expired or failed holds to `on_pre_enter` for refusal.
    fn ready(&self, zone: &Zone, player: PlayerId, arena: ArenaId) -> bool {
        let st = standing(zone, player, arena);
        if st != Standing::Waiting && st != Standing::Coming {
            return true;
        }
        let Some(s) = zone
            .players
            .get(player)
            .and_then(|p| p.ext.get::<Session>())
        else {
            return true;
        };
        let now = zone.now();
        let mut waiting = s.waiting.lock().unwrap_or_else(|e| e.into_inner());
        if waiting.as_ref().is_some_and(|w| w.arena != arena) {
            *waiting = None;
        }
        let hold = waiting.get_or_insert(PackHold {
            arena,
            since: now,
            asked: None,
            unavailable: false,
        });
        if hold.unavailable {
            return true;
        }
        let Some(c) = zone.res.get::<Catalog>() else {
            return true;
        };
        let since = hold.asked.unwrap_or(hold.since);
        let wait = match (st, hold.asked, c.pack_wait) {
            (Standing::Coming, _, 0) => coming_wait(),
            (Standing::Waiting, None, 0) => c.pack_ask,
            (Standing::Waiting, None, limit) => c.pack_ask.min(limit),
            (_, _, limit) => limit,
        };
        if wait > 0 && now.since(since) >= wait {
            tracing::info!(target: "extension", pid = player.0, "gave up waiting for required packs");
            return true;
        }
        false
    }
}

/// `arenaperm`'s refusal: tell the player and send them to the first running
/// arena they can enter: one whose packs they have now and that the zone's
/// other entry rules let them stay in (`arenaown::may_stay`, oss-server#732),
/// in the zone's redirect order (`Arenas::redirect_order`, oss-server#734).
fn on_pre_enter(zone: &mut Zone, player: PlayerId, arena: ArenaId) {
    // its arena-only packs, before the player enters (zone-link 0.5.0)
    offer_arena_only(zone, player, arena);
    // the hold is over, whether it ends in entry or refusal: a later request
    // for this arena starts a fresh wait
    if let Some(s) = zone
        .players
        .get(player)
        .and_then(|p| p.ext.get::<Session>())
    {
        *s.waiting.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    if standing(zone, player, arena) == Standing::Ok {
        return;
    }
    let name = zone
        .arenas
        .get(arena)
        .map(|a| a.name.clone())
        .unwrap_or_default();
    let elsewhere = zone.arenas.redirect_order().into_iter().find(|&id| {
        id != arena
            && zone
                .arenas
                .get(id)
                .is_some_and(|a| a.status == ArenaStatus::Running)
            && standing(zone, player, id) == Standing::Ok
            && super::arenaown::may_stay(zone, player, id)
    });
    let Some(other) = elsewhere else {
        super::chat::message(
            zone,
            player,
            &format!(
                "Arena {name} requires add-on packs you don't have. There is no other arena to join."
            ),
        );
        tracing::warn!(target: "extension", pid = player.0, arena = %name, "no arena without required packs to send them to: disconnecting them");
        // the message is queued first; kick leaves the arena and the
        // connection is dropped a few ticks later, once leaving the zone is done
        super::core::kick(zone, player);
        return;
    };
    if let Some(p) = zone.players.get_mut(player) {
        p.arena = Some(other);
    }
    super::chat::message(
        zone,
        player,
        &format!("Arena {name} requires add-on packs this client can't load."),
    );
    tracing::info!(target: "extension", pid = player.0, arena = %name, "refused: required packs");
}

fn on_arena(zone: &mut Zone, arena: ArenaId, kind: ArenaActionKind) {
    match kind {
        ArenaActionKind::Create | ArenaActionKind::ConfChanged => {
            refresh_catalog(zone);
            let Some(cfg) = zone.arenas.get(arena).map(|a| a.cfg.clone()) else {
                return;
            };
            let mut needs = ArenaPacks::default();
            let owned = zone
                .arenas
                .get(arena)
                .is_some_and(|a| super::arenaown::has_record(zone, &a.basename));
            match read_setting(&cfg) {
                Ok(setting) => {
                    // an owner arena's packs that global [Packs] doesn't list
                    // are arena-only
                    if owned {
                        for r in &setting.optional {
                            let p = match catalog_pack(zone, r) {
                                Some(p) => Some(p),
                                None if failed_pack(zone, r).is_none() => {
                                    load_pack_as(zone, r, false, true)
                                }
                                None => None,
                            };
                            // arena-only whenever global [Packs] doesn't
                            // list it now, wherever the catalog keeps it
                            let only = p.filter(|p| !listed_now(zone, p));
                            // one pack per id (zone-link 0.17.0): an
                            // arena-only copy of a pack id global [Packs]
                            // offers is kept back (offer_arena_only)
                            if let Some(p) = &only
                                && let Some(v) = zone_lists_id(zone, &p.pack_id)
                            {
                                tracing::warn!(target: "extension", arena = arena.0, pack = %p.pack_id, version = %r.version, zone_version = %v, "the zone offers this pack id zone-wide; the arena's own copy is not offered while it does");
                            }
                            needs.only.extend(only);
                        }
                    }
                    for r in &setting.required {
                        match catalog_pack(zone, r) {
                            Some(p) if p.cosmetic => {
                                tracing::warn!(target: "extension", arena = arena.0, pack = %r.pack_id, version = %r.version, "required pack is cosmetic; it holds no one out of the arena");
                            }
                            Some(p) => needs.required.push(p),
                            None => {
                                match failed_pack(zone, r) {
                                    Some(why) => {
                                        tracing::error!(target: "extension", arena = arena.0, pack = %r.pack_id, version = %r.version, "required pack failed its checks: {why}")
                                    }
                                    None => {
                                        tracing::error!(target: "extension", arena = arena.0, pack = %r.pack_id, version = %r.version, "required pack is not in the zone's [Packs] in global.conf")
                                    }
                                }
                                needs.broken = true;
                            }
                        }
                    }
                    for r in &setting.optional {
                        if catalog_pack(zone, r).is_none() {
                            match failed_pack(zone, r) {
                                Some(why) => {
                                    tracing::warn!(target: "extension", arena = arena.0, pack = %r.pack_id, version = %r.version, "optional pack failed its checks; skipped: {why}")
                                }
                                None => {
                                    tracing::warn!(target: "extension", arena = arena.0, pack = %r.pack_id, version = %r.version, "optional pack is not in the zone's [Packs] in global.conf; skipped")
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::error!(target: "extension", arena = arena.0, code = e.code, "{e}");
                    needs.broken = true;
                }
            }
            if needs.broken {
                tracing::error!(target: "extension", arena = arena.0, "arena's required packs can't be served; nobody can enter it");
            }
            let hud = HudPolicySetting::read(&cfg);
            if let Some(a) = zone.arenas.get_mut(arena) {
                a.ext.insert(needs);
            }
            if let Some(a) = zone.arenas.get_mut(arena) {
                a.ext.insert(hud);
            }
            // a pack added to an arena a player is in reaches them now
            let here: Vec<PlayerId> = zone.players.in_arena(arena).map(|p| p.id).collect();
            for p in here {
                offer_arena_only(zone, p, arena);
                // and a reload sends the arena's HUD_POLICY again
                send_hud_policy(zone, p, arena);
            }
        }
        ArenaActionKind::Destroy => {
            if let Some(a) = zone.arenas.get_mut(arena) {
                a.ext.remove::<ArenaPacks>();
                a.ext.remove::<HudPolicySetting>();
            }
        }
        _ => {}
    }
}

// ---- HUD policy -----------------------------------------------------------------

/// The HUD slots, in the order of the slot table (spec page
/// `lua-client-api`, "The slots"): slot `i` is bit `i` of `pack_slots`.
pub const HUD_SLOTS: [&str; 10] = [
    "energy_bar",
    "energy_number",
    "effects",
    "status",
    "items",
    "weapons",
    "radar",
    "stat_box",
    "chat",
    "centre_note",
];

/// Every slot's bit: packs may take them all.
pub const ALL_HUD_SLOTS: u16 = (1 << HUD_SLOTS.len()) - 1;

/// An arena's `[HUD]` settings, read with its `arena.conf` and kept on the
/// arena: what its `HUD_POLICY` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudPolicySetting {
    /// `[HUD] PackSlots`: the slots packs may take, one bit each.
    pub pack_slots: u16,
    /// `[HUD] PlayerStyles`: the player's personal HUD styles may run.
    pub personal_styles: bool,
}

impl Default for HudPolicySetting {
    /// No rule: packs may take every slot, and personal styles may run.
    fn default() -> Self {
        Self {
            pack_slots: ALL_HUD_SLOTS,
            personal_styles: true,
        }
    }
}

impl HudPolicySetting {
    /// The `[HUD]` settings of an arena's config.
    pub fn read(cfg: &crate::config::ConfigFile) -> Self {
        Self {
            pack_slots: parse_pack_slots(cfg.get("HUD", "PackSlots")),
            personal_styles: parse_player_styles(cfg.get("HUD", "PlayerStyles")),
        }
    }

    /// The `HUD_POLICY` that says it.
    pub fn message(&self) -> Message {
        Message::HudPolicy(HudPolicy {
            version: 0,
            pack_slots: self.pack_slots & ALL_HUD_SLOTS,
            personal_styles: self.personal_styles,
        })
    }
}

/// `[HUD] PackSlots`: `all` (or unset, or empty) is every slot, `none` no
/// slot, and anything else a comma-separated list of slot names
/// ([`HUD_SLOTS`]), case and spaces ignored. Empty entries, as a trailing
/// comma makes, are ignored, so `all,` is still `all`. `all` and `none` must
/// stand alone: in a list with slot names they are logged and left out, as
/// an unknown name is.
pub fn parse_pack_slots(setting: Option<&str>) -> u16 {
    let value = setting
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let names: Vec<&str> = value
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    match names.as_slice() {
        [] | ["all"] => ALL_HUD_SLOTS,
        ["none"] => 0,
        list => list.iter().fold(0, |mask, &name| {
            match HUD_SLOTS.iter().position(|slot| *slot == name) {
                Some(bit) => mask | 1 << bit,
                None if matches!(name, "all" | "none") => {
                    tracing::warn!(target: "extension", "[HUD] PackSlots: {name} must stand alone, not in a list of slots; left out");
                    mask
                }
                None => {
                    tracing::warn!(target: "extension", slot = name, "[HUD] PackSlots names a slot that doesn't exist; left out");
                    mask
                }
            }
        }),
    }
}

/// `[HUD] PlayerStyles`: on unless set to `off`, `no`, `false` or `0`. Any
/// other value but `on`, `yes`, `true` or `1` is logged and read as on.
pub fn parse_player_styles(setting: Option<&str>) -> bool {
    let value = setting
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match value.as_str() {
        "off" | "no" | "false" | "0" => false,
        "" | "on" | "yes" | "true" | "1" => true,
        other => {
            tracing::warn!(target: "extension", value = other, "[HUD] PlayerStyles is not on or off; personal styles stay on");
            true
        }
    }
}

/// Sends `player` its arena's `HUD_POLICY`, if it holds the `hud_layout`
/// grant. An arena with no `[HUD]` settings sends the default: every slot,
/// personal styles on.
fn send_hud_policy(zone: &mut Zone, player: PlayerId, arena: ArenaId) {
    let granted = zone
        .players
        .get(player)
        .is_some_and(|p| p.ext.get::<HudLayoutGranted>().is_some());
    if !granted {
        return;
    }
    let setting = zone
        .arenas
        .get(arena)
        .and_then(|a| a.ext.get::<HudPolicySetting>().copied())
        .unwrap_or_default();
    send_control_datagram(zone, player, setting.message());
}

// ---- packets ------------------------------------------------------------------

fn send_frame(zone: &mut Zone, player: PlayerId, frame: &Frame) {
    match frame.encode(datagram_via(zone, player)) {
        Ok(bytes) => zone.send(player, &bytes, SendFlags::RELIABLE),
        Err(e) => tracing::warn!(target: "extension", pid = player.0, "can't encode frame: {e}"),
    }
}

fn on_caps(zone: &mut Zone, player: PlayerId, caps: &Caps) {
    if zone
        .players
        .get(player)
        .is_none_or(|p| p.ext.get::<Session>().is_some())
    {
        return; // a later CAPS in the same session is ignored
    }
    let mut packs: Vec<(Arc<ZonePack>, bool)> = zone
        .res
        .get::<Catalog>()
        .map(|c| c.packs.clone())
        .unwrap_or_default();
    // only what global [Packs] lists now: an owner arena's pack that global
    // [Packs] once listed is arena-only again once it doesn't
    packs.retain(|(p, _)| listed_now(zone, p));
    // required first, so they survive if the list has to be cut to fit
    packs.sort_by_key(|(_, required)| !required);
    // positions_ext, position_rate, max_datagram, compress and personal_packs
    // are implemented here; nothing else is granted.
    let grant_pos =
        caps.caps.positions_ext && zone.res.get::<Catalog>().is_some_and(|c| c.positions_ext);
    let grant_rate = grant_position_delay(
        caps.caps.position_rate,
        zone.res.get::<Catalog>().map_or(0, |c| c.position_delay),
    );
    let grant_datagram = grant_max_datagram(
        caps.caps.max_datagram,
        zone.res.get::<Catalog>().map_or(0, |c| c.max_datagram),
    );
    let grant_compress = caps.caps.compress.contains(&compression::ZSTD)
        && zone.res.get::<Catalog>().is_some_and(|c| c.compress);
    let grant_personal = grant_personal_scope(
        &caps.caps.personal_packs,
        zone.res.get::<Catalog>().map_or(&[], |c| c.personal_scopes),
    );
    let grant_commands = caps.caps.commands && zone.res.get::<CommandDiscovery>().is_some();
    let grant_ship_visual = caps.caps.ship_visual && zone.res.get::<ShipVisuals>().is_some();
    let grant_pack_list = caps.caps.pack_list;
    let grant_pack_signatures = caps.caps.pack_signatures;
    let grant_pack_settings =
        caps.caps.pack_settings && zone.res.get::<PackSettingsStore>().is_some();
    let grant_staff_levels = caps.caps.staff_levels;
    let grant_level_file_swap = caps.caps.level_file_swap && super::level_swap::enabled(zone);
    let grant_pack_cues = caps.caps.pack_cues;
    let grant_hud_layout = caps.caps.hud_layout;
    if grant_pack_list {
        // pack_idx is a u16 below 0xFFFF; a list that long can't be offered
        packs.truncate(usize::from(ext::CONTROL));
    }
    let listed: Vec<AckPack> = packs
        .iter()
        .enumerate()
        .map(|(i, (p, required))| p.ack(*required, i as u16, grant_pack_signatures))
        .collect();
    let mut ack = CapsAck {
        ext_protocol: caps.ext_protocol.min(ext::PROTO),
        caps: Capabilities {
            positions_ext: grant_pos,
            position_rate: grant_rate,
            max_datagram: grant_datagram,
            compress: if grant_compress {
                vec![compression::ZSTD]
            } else {
                Vec::new()
            },
            personal_packs: grant_personal.into_iter().collect(),
            commands: grant_commands,
            ship_visual: grant_ship_visual,
            pack_list: grant_pack_list,
            pack_settings: grant_pack_settings,
            staff_levels: grant_staff_levels,
            level_file_swap: grant_level_file_swap,
            pack_signatures: grant_pack_signatures,
            pack_cues: grant_pack_cues,
            hud_layout: grant_hud_layout,
            ..Capabilities::default()
        },
        // with pack_list the list follows in PACK_LIST frames
        packs: if grant_pack_list {
            Vec::new()
        } else {
            listed.clone()
        },
    };
    // signatures left out to make the CAPS_ACK fit: one line for them all,
    // at debug, since every such client's CAPS meets the same full list
    let mut unsigned = 0usize;
    let frame = loop {
        let f = Frame::control(Message::CapsAck(ack.clone()));
        match f.encode(Via::DATAGRAM) {
            Ok(_) => break f,
            // signatures go before packs (extension-packet, "Signed pack
            // entries"), the last signed entry first
            Err(_) if ack.packs.iter().any(|p| p.signature.is_some()) => {
                if let Some(p) = ack.packs.iter_mut().rev().find(|p| p.signature.is_some()) {
                    p.signature = None;
                    unsigned += 1;
                }
            }
            Err(_) if !ack.packs.is_empty() => {
                let dropped = ack.packs.pop();
                tracing::warn!(target: "extension", pack = ?dropped.map(|p| p.pack.id), "pack list too long for CAPS_ACK and the client did not offer pack_list; pack left out");
            }
            Err(e) => {
                tracing::warn!(target: "extension", pid = player.0, "can't build CAPS_ACK: {e}");
                return;
            }
        }
    };
    if unsigned > 0 {
        tracing::debug!(target: "extension", pid = player.0, signatures = unsigned, "pack list too long for CAPS_ACK; signatures left out");
    }
    let grant = match check_ack(caps, &ack) {
        Ok(g) => g,
        Err(e) => {
            tracing::error!(target: "extension", "CAPS_ACK would grant what wasn't offered: {e}");
            return;
        }
    };
    let offered = if grant_pack_list {
        packs.len()
    } else {
        ack.packs.len()
    };
    let session = Session {
        api_version: caps.api_version,
        ext_protocol: caps.ext_protocol,
        offered: packs.into_iter().take(offered).map(|(p, _)| p).collect(),
        held: caps.packs.iter().map(|p| p.sha256).collect(),
        sent: HashSet::new(),
        waiting: Mutex::new(None),
        max_frame: grant.max_frame,
        pack_list: grant_pack_list,
        pack_signatures: grant_pack_signatures,
    };
    if let Some(p) = zone.players.get_mut(player) {
        p.ext.insert(session);
        if grant_pos {
            p.ext.insert(PositionsExt {
                max_frame: grant.max_frame,
            });
        }
        if let Some(delay) = grant_rate {
            p.ext.insert(PositionRate { delay });
        }
        if grant_compress {
            p.ext.insert(Compress {
                max_frame: grant.max_frame,
            });
        }
        if grant_commands {
            p.ext.insert(CommandsGranted);
        }
        if grant_ship_visual {
            p.ext.insert(ShipVisualGranted);
        }
        if grant_pack_settings {
            p.ext.insert(PackSettingsGranted);
        }
        if grant_staff_levels {
            p.ext.insert(StaffLevelsGranted);
        }
        if grant_level_file_swap {
            p.ext.insert(LevelFileSwapGranted);
        }
        if grant_pack_cues {
            p.ext.insert(PackCuesGranted);
        }
        if grant_hud_layout {
            p.ext.insert(HudLayoutGranted);
        }
    }
    // reliable, and queued before any POS_EXT, so the grant arrives first.
    // Encoded before the switch, so it fits the original limits.
    match frame.encode(Via::DATAGRAM) {
        Ok(bytes) => zone.send(player, &bytes, SendFlags::RELIABLE),
        Err(e) => {
            tracing::warn!(target: "extension", pid = player.0, "can't encode CAPS_ACK: {e}");
            return;
        }
    }
    // The client accepts the larger limits since it offered them; the server
    // starts using them with the next datagram after the CAPS_ACK.
    if let Some(n) = grant_datagram {
        zone.use_limits(player, n);
    }
    // The whole list, right behind the CAPS_ACK and before any other
    // extension frame. Reliable datagrams, not a sized transfer, so nothing
    // that names a pack_idx can overtake the list that assigns it.
    if grant_pack_list {
        let via = Via::Datagram {
            max_frame: grant.max_frame,
        };
        match ext::split_pack_list(&listed, grant.max_frame) {
            Ok(frames) => {
                for f in &frames {
                    match f.encode(via) {
                        Ok(bytes) => zone.send(player, &bytes, SendFlags::RELIABLE),
                        Err(e) => {
                            tracing::warn!(target: "extension", pid = player.0, "can't encode PACK_LIST: {e}");
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!(target: "extension", pid = player.0, "can't split the pack list: {e}");
            }
        }
    }
    // A player already in an arena gets its policy now, after the pack list.
    if grant_hud_layout && let Some(arena) = zone.players.get(player).and_then(|p| p.arena) {
        send_hud_policy(zone, player, arena);
    }
    tracing::debug!(target: "extension", pid = player.0, packs = offered, "CAPS answered");
}

/// Tells every connected client granted `pack_list` about the packs the
/// zone's global `[Packs]` lists now (and only those: a pack taken off the
/// list again, by a rollback say, is never announced) that its session's
/// list lacks, in
/// `PACK_LIST_ADD` frames (spec `extension-packet`, 0.10.0). Each new pack
/// gets the next `pack_idx` of that session; indexes are never reused, so a
/// newer version of a listed pack is a new entry. Sessions without
/// `pack_list` (Continuum, older clients) get nothing and keep their list.
///
/// Call it once a change that added packs to the zone's list has succeeded,
/// and never while it may still be rolled back: a feature install or update
/// calls it after it has finished, an operator's reload after the config is
/// re-read. Calling it again with nothing new sends nothing. Returns the
/// number of players told.
pub fn announce_catalogue(zone: &mut Zone) -> usize {
    refresh_catalog(zone);
    let catalog: Vec<(Arc<ZonePack>, bool)> = match zone.res.get::<Catalog>() {
        Some(c) => c.packs.clone(),
        None => return 0,
    };
    // only what global [Packs] lists now: the catalog keeps packs a rollback
    // took off the list
    let catalog: Vec<(Arc<ZonePack>, bool)> = catalog
        .into_iter()
        .filter(|(p, _)| listed_now(zone, p))
        .collect();
    let mut told = 0;
    for player in zone.players.ids() {
        let Some(s) = zone
            .players
            .get(player)
            .and_then(|p| p.ext.get::<Session>())
        else {
            continue;
        };
        if !s.pack_list {
            continue;
        }
        let new: Vec<(Arc<ZonePack>, bool)> = catalog
            .iter()
            .filter(|(p, _)| !s.offers(&p.sha256))
            .cloned()
            .collect();
        if add_to_list(zone, player, new) {
            told += 1;
        }
    }
    told
}

/// Sends the arena's arena-only packs that the player's `pack_list`
/// session lacks, in `PACK_LIST_ADD` frames.
fn offer_arena_only(zone: &mut Zone, player: PlayerId, arena: ArenaId) {
    let Some(only) = zone
        .arenas
        .get(arena)
        .and_then(|a| a.ext.get::<ArenaPacks>())
        .map(|n| n.only.clone())
    else {
        return;
    };
    let Some(s) = zone
        .players
        .get(player)
        .and_then(|p| p.ext.get::<Session>())
    else {
        return;
    };
    if !s.pack_list {
        return;
    }
    let new: Vec<(Arc<ZonePack>, bool)> = only
        .into_iter()
        .filter(|p| !s.offers(&p.sha256))
        .map(|p| (p, false))
        .collect();
    // one pack per id (zone-link 0.17.0): never an arena-only copy of a pack
    // id global [Packs] offers now, at any version. A session can't drop the
    // zone-wide one and clients run every pack on their list, so the
    // player keeps the zone's.
    let new = new
        .into_iter()
        .filter(|(p, _)| zone_lists_id(zone, &p.pack_id).is_none())
        .collect();
    add_to_list(zone, player, new);
}

/// Adds `new` to a `pack_list` session's list in `PACK_LIST_ADD` frames,
/// each at the next `pack_idx`. Gives whether it sent any.
fn add_to_list(zone: &mut Zone, player: PlayerId, mut new: Vec<(Arc<ZonePack>, bool)>) -> bool {
    if new.is_empty() {
        return false;
    }
    let Some(s) = zone
        .players
        .get(player)
        .and_then(|p| p.ext.get::<Session>())
    else {
        return false;
    };
    {
        new.sort_by_key(|(_, required)| !required);
        // pack_idx is a u16 below 0xFFFF
        let first = s.offered.len();
        new.truncate(usize::from(ext::CONTROL).saturating_sub(first));
        if new.is_empty() {
            tracing::warn!(target: "extension", pid = player.0, "no pack_idx left in this session; new packs not announced");
            return false;
        }
        let signed = s.pack_signatures;
        let entries: Vec<AckPack> = new
            .iter()
            .enumerate()
            .map(|(i, (p, required))| p.ack(*required, (first + i) as u16, signed))
            .collect();
        let max_frame = s.max_frame;
        let frames = match ext::split_pack_list_add(&entries, max_frame) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(target: "extension", pid = player.0, "can't split the pack list update: {e}");
                return false;
            }
        };
        // assigned before the frames go out, so nothing sent later can name
        // an index the session doesn't know
        if let Some(s) = zone
            .players
            .get_mut(player)
            .and_then(|p| p.ext.get_mut::<Session>())
        {
            s.offered.extend(new.into_iter().map(|(p, _)| p));
        }
        let via = Via::Datagram { max_frame };
        for f in &frames {
            match f.encode(via) {
                Ok(bytes) => zone.send(player, &bytes, SendFlags::RELIABLE),
                Err(e) => {
                    tracing::warn!(target: "extension", pid = player.0, "can't encode PACK_LIST_ADD: {e}")
                }
            }
        }
        tracing::info!(target: "extension", pid = player.0, packs = entries.len(), "pack list update sent");
    }
    true
}

fn on_pack_want(zone: &mut Zone, player: PlayerId, sha256: [u8; 32]) {
    let now = zone.now();
    let Some(s) = zone
        .players
        .get_mut(player)
        .and_then(|p| p.ext.get_mut::<Session>())
    else {
        return;
    };
    let pack = s.offered.iter().find(|p| p.sha256 == sha256).cloned();
    // pack-format 0.10.0: a pack the client's CAPS versions rule out is not
    // sent, but the want is still answered, so the client stops waiting
    if pack.as_ref().is_some_and(|p| !s.supports(p)) {
        send_frame(
            zone,
            player,
            &Frame::control(Message::PackUnavailable { sha256, reason: 2 }),
        );
        return;
    }
    // Only progress on this arena's required packs extends its hold.
    let hold = s
        .waiting
        .get_mut()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .filter(|w| {
            zone.arenas
                .get(w.arena)
                .and_then(|a| a.ext.get::<ArenaPacks>())
                .is_some_and(|needs| needs.required.iter().any(|p| p.sha256 == sha256))
        });
    let Some(pack) = pack else {
        if let Some(w) = hold {
            w.unavailable = true;
        }
        // only hashes offered to this client are served
        send_frame(
            zone,
            player,
            &Frame::control(Message::PackUnavailable { sha256, reason: 1 }),
        );
        return;
    };
    // Only the first request for a missing required pack restarts the wait.
    if s.sent.insert(sha256)
        && !s.held.contains(&sha256)
        && let Some(w) = hold
    {
        w.asked = Some(now);
    }
    zone.send_sized(player, pack.blob.clone());
    tracing::debug!(target: "extension", pid = player.0, pack = %pack.pack_id, bytes = pack.blob.len(), "pack sent");
}

/// A pack's `DATA` from a client, for the module that implements the pack.
#[derive(Debug, Clone)]
pub struct ExtensionData {
    /// Sender.
    pub player: PlayerId,
    /// The sender's arena, if any.
    pub arena: Option<ArenaId>,
    /// The pack the data belongs to.
    pub pack_id: String,
    /// The payload, defined by the pack.
    pub payload: Vec<u8>,
}

impl Event for ExtensionData {
    fn arena(&self) -> Option<ArenaId> {
        self.arena
    }
}

fn on_data(zone: &mut Zone, player: PlayerId, pack_idx: u16, payload: Vec<u8>) {
    let Some(p) = zone.players.get(player) else {
        return;
    };
    let Some(pack_id) = p
        .ext
        .get::<Session>()
        .and_then(|s| s.offered.get(usize::from(pack_idx)))
        .map(|z| z.pack_id.clone())
    else {
        tracing::debug!(target: "extension", pid = player.0, pack_idx, "DATA on an unassigned pack_idx");
        return;
    };
    let ev = ExtensionData {
        player,
        arena: p.arena,
        pack_id,
        payload,
    };
    zone.fire(&ev);
}

fn on_ext_packet(zone: &mut Zone, player: PlayerId, pkt: &[u8]) {
    let via = datagram_via(zone, player);
    on_ext_frame(zone, player, pkt, via);
}

/// A `COMPRESSED` frame's body from `player`: decoded with the player's grant
/// (ignored without one), then handled as the packet it holds. An inner
/// extension frame is decoded as if it arrived in a sized transfer.
fn on_compressed(zone: &mut Zone, player: PlayerId, body: &[u8]) {
    let granted = compress_limit(zone, player).map(|_| compression::ZSTD);
    match compress::decompress(compress::Dir::C2S, granted, body) {
        Ok(Some(inner)) if inner.first() == Some(&ext::TYPE) => {
            on_ext_frame(zone, player, &inner, Via::Sized);
        }
        Ok(Some(inner)) => zone.handle_packet(player, &inner),
        Ok(None) => {
            tracing::debug!(target: "extension", pid = player.0, "COMPRESSED without the grant ignored");
        }
        Err(e) => {
            tracing::debug!(target: "extension", pid = player.0, code = e.code(), "COMPRESSED dropped: {e}");
        }
    }
}

/// The `personal_packs` scopes `Extensions:PersonalPacks` allows: `all` (or
/// `1`) every scope, `hud_style` that one only. Off (`0`, unset) and any
/// other value allow none: the setting fails closed.
fn personal_scopes(setting: Option<&str>) -> &'static [u8] {
    use ext::personal_scope::{ALL, HUD_STYLE};
    match setting.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("" | "0") => &[],
        Some("1" | "all") => &[ALL, HUD_STYLE],
        Some("hud_style") => &[HUD_STYLE],
        Some(other) => {
            tracing::warn!(target: "extension", value = other, "Extensions:PersonalPacks is not 0, all or hud_style; personal packs stay off");
            &[]
        }
    }
}

/// The `personal_packs` scope to grant: the first the client offered, in its
/// preference order, that the operator allows.
fn grant_personal_scope(offered: &[u8], allowed: &[u8]) -> Option<u8> {
    offered.iter().copied().find(|s| allowed.contains(s))
}

fn on_ext_frame(zone: &mut Zone, player: PlayerId, pkt: &[u8], via: Via) {
    let frame = match Frame::decode(pkt, via) {
        Ok(f) => f,
        Err(e) => {
            tracing::debug!(target: "extension", pid = player.0, code = e.code(), "extension frame dropped: {e}");
            return;
        }
    };
    let has_session = zone
        .players
        .get(player)
        .is_some_and(|p| p.ext.get::<Session>().is_some());
    match frame.message {
        Message::Caps(c) => on_caps(zone, player, &c),
        // nothing but CAPS before the handshake
        _ if !has_session => {
            tracing::debug!(target: "extension", pid = player.0, "extension frame before CAPS dropped");
        }
        Message::PackWant { sha256 } => on_pack_want(zone, player, sha256),
        Message::Data(payload) => on_data(zone, player, frame.pack_idx, payload),
        Message::Compressed(body) => on_compressed(zone, player, &body),
        Message::CmdListReq(body) => on_cmd_list_req(zone, player, &body),
        Message::SettingsSet(body) => on_settings_set(zone, player, body),
        // server-to-client messages sent the wrong way are ignored
        _ => {}
    }
}

/// A zone resource: a module that answers `CMD_LIST_REQ` is loaded (the
/// `cmdlist` module inserts it), so `commands` is granted to clients that
/// offer it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandDiscovery;

/// Marks a player whose `CAPS_ACK` granted `commands`. Inserted when that
/// `CAPS_ACK` is sent, removed with the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandsGranted;

/// A zone resource: a module that sends `SHIP_VISUAL` is loaded (the
/// `shipvisual` module inserts it), so `ship_visual` is granted to clients
/// that offer it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShipVisuals;

/// Marks a player whose `CAPS_ACK` granted `ship_visual`. Inserted when that
/// `CAPS_ACK` is sent, removed with the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShipVisualGranted;

/// Marks a player whose `CAPS_ACK` granted `staff_levels`. Inserted when that
/// `CAPS_ACK` is sent, removed with the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaffLevelsGranted;

/// Marks a player whose `CAPS_ACK` granted `hud_layout`. Inserted when that
/// `CAPS_ACK` is sent, removed with the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudLayoutGranted;

/// Marks a player whose `CAPS_ACK` granted `pack_cues`. Inserted when that
/// `CAPS_ACK` is sent, removed with the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackCuesGranted;

/// The most `CUE`s [`send_cue`] sends a player for one pack in a whole
/// second: pack cues' limit on music changes, past which a client drops them.
pub const CUES_PER_SECOND: u8 = 2;

/// The `CUE`s sent to a player in the current second, by `pack_idx`.
#[derive(Debug, Default)]
struct CuePace {
    second: u64,
    sent: HashMap<u16, u8>,
}

/// A `CMD_LIST_REQ` from a client granted `commands`, for the module that
/// answers it (`cmdlist`).
#[derive(Debug, Clone)]
pub struct CommandListRequest {
    /// Sender.
    pub player: PlayerId,
    /// The sender's arena, if any.
    pub arena: Option<ArenaId>,
    /// The revision the client holds, 0 for none.
    pub held: u32,
}

impl Event for CommandListRequest {
    fn arena(&self) -> Option<ArenaId> {
        self.arena
    }
}

fn on_cmd_list_req(zone: &mut Zone, player: PlayerId, body: &[u8]) {
    let Some(p) = zone.players.get(player) else {
        return;
    };
    if p.ext.get::<CommandsGranted>().is_none() {
        tracing::debug!(target: "extension", pid = player.0, "CMD_LIST_REQ without the grant dropped");
        return;
    }
    let held = match ext::commands::decode_req(body) {
        Ok(h) => h,
        Err(e) => {
            tracing::debug!(target: "extension", pid = player.0, code = e.code(), "CMD_LIST_REQ dropped: {e}");
            return;
        }
    };
    let ev = CommandListRequest {
        player,
        arena: p.arena,
        held,
    };
    zone.fire(&ev);
}

/// A zone resource: a pack settings store is loaded (the `packsettings`
/// module inserts it), so `pack_settings` is granted to clients that offer
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackSettingsStore;

/// Marks a player whose `CAPS_ACK` granted `pack_settings`. Inserted when
/// that `CAPS_ACK` is sent, removed with the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackSettingsGranted;

/// A `SETTINGS_SET` body from a client granted `pack_settings`, for the
/// module that keeps the store (`packsettings`). The body is not decoded.
#[derive(Debug, Clone)]
pub struct PackSettingsWrite {
    /// Sender.
    pub player: PlayerId,
    /// The sender's arena, if any.
    pub arena: Option<ArenaId>,
    /// The `SETTINGS_SET` body.
    pub body: Vec<u8>,
}

impl Event for PackSettingsWrite {
    fn arena(&self) -> Option<ArenaId> {
        self.arena
    }
}

fn on_settings_set(zone: &mut Zone, player: PlayerId, body: Vec<u8>) {
    let Some(p) = zone.players.get(player) else {
        return;
    };
    if p.ext.get::<PackSettingsGranted>().is_none() {
        tracing::debug!(target: "extension", pid = player.0, "SETTINGS_SET without the grant dropped");
        return;
    }
    let ev = PackSettingsWrite {
        player,
        arena: p.arena,
        body,
    };
    zone.fire(&ev);
}

// ---- for other modules ------------------------------------------------------

/// The extension frame limit for datagrams to and from `player`: the
/// session's, or the default before the handshake.
pub fn frame_limit(zone: &Zone, player: PlayerId) -> usize {
    match datagram_via(zone, player) {
        Via::Datagram { max_frame } => max_frame,
        Via::Sized => ext::DEFAULT_FRAME_LIMIT,
    }
}

/// The pack ids in `player`'s extension session, in `pack_idx` order
/// (whether or not the player holds them). Empty without a session.
pub fn session_pack_ids(zone: &Zone, player: PlayerId) -> Vec<String> {
    zone.players
        .get(player)
        .and_then(|p| p.ext.get::<Session>())
        .map(|s| s.offered.iter().map(|p| p.pack_id.clone()).collect())
        .unwrap_or_default()
}

/// Sends a control message's body to `player` as one reliable datagram
/// frame. Returns false, sending nothing, if it doesn't fit the session's
/// frame limit or can't be encoded. For messages that must stay in order
/// with the reliable stream (never a sized transfer).
pub fn send_control_datagram(zone: &mut Zone, player: PlayerId, message: Message) -> bool {
    let frame = Frame::control(message);
    match frame.encode(datagram_via(zone, player)) {
        Ok(bytes) => {
            zone.send(player, &bytes, SendFlags::RELIABLE);
            true
        }
        Err(e) => {
            tracing::warn!(target: "extension", pid = player.0, msg = frame.message.msg(), "control datagram not sent: {e}");
            false
        }
    }
}

/// Sends a control message to `player` as one reliable datagram frame if it
/// has an extension session and the message fits the session's frame limit.
/// Returns false, sending nothing and saying nothing, otherwise.
pub fn send_control_datagram_if_fits(zone: &mut Zone, player: PlayerId, message: &Message) -> bool {
    if zone
        .players
        .get(player)
        .and_then(|p| p.ext.get::<Session>())
        .is_none()
    {
        return false;
    }
    match Frame::control(message.clone()).encode(datagram_via(zone, player)) {
        Ok(bytes) => {
            zone.send(player, &bytes, SendFlags::RELIABLE);
            true
        }
        Err(_) => false,
    }
}

/// Sends a control message to `player` in a sized transfer (a long frame when
/// the body needs it), tagged `token` for [`crate::net::SizedSent`]. Returns
/// false, sending nothing, if the player has no extension session or the
/// message can't be encoded.
pub fn send_control_sized(zone: &mut Zone, player: PlayerId, message: Message, token: u64) -> bool {
    if zone
        .players
        .get(player)
        .and_then(|p| p.ext.get::<Session>())
        .is_none()
    {
        return false;
    }
    let mut frame = Frame::control(message);
    for long in [false, true] {
        frame.long = long;
        if let Ok(bytes) = frame.encode(Via::Sized) {
            zone.send_sized_tagged(player, Arc::from(bytes), token);
            return true;
        }
    }
    tracing::warn!(target: "extension", pid = player.0, msg = frame.message.msg(), "control message can't be encoded");
    false
}

/// Sends a control message to `player`, reliably: as a datagram when it fits
/// the session's frame limit, else in a sized transfer (a long frame when the
/// body needs it). Returns false, sending nothing, if the player has no
/// extension session or the message can't be encoded.
pub fn send_control(zone: &mut Zone, player: PlayerId, message: Message) -> bool {
    if zone
        .players
        .get(player)
        .and_then(|p| p.ext.get::<Session>())
        .is_none()
    {
        return false;
    }
    let mut frame = Frame::control(message);
    if let Ok(bytes) = frame.encode(datagram_via(zone, player)) {
        zone.send(player, &bytes, SendFlags::RELIABLE);
        return true;
    }
    for long in [false, true] {
        frame.long = long;
        if let Ok(bytes) = frame.encode(Via::Sized) {
            zone.send_sized(player, Arc::from(bytes));
            return true;
        }
    }
    tracing::warn!(target: "extension", pid = player.0, msg = frame.message.msg(), "control message can't be encoded");
    false
}

/// Sends a pack's `DATA` to `player` on that player's `pack_idx` for
/// `pack_id`: as a reliable datagram when it fits the session's frame limit,
/// else in a sized transfer (a long frame when the payload needs it).
/// Returns false, sending nothing, if the player has no extension session or
/// wasn't offered the pack.
pub fn send_data(zone: &mut Zone, player: PlayerId, pack_id: &str, payload: &[u8]) -> bool {
    let Some(idx) = zone
        .players
        .get(player)
        .and_then(|p| p.ext.get::<Session>())
        .and_then(|s| s.offered.iter().position(|p| p.pack_id == pack_id))
    else {
        return false;
    };
    let Ok(idx) = u16::try_from(idx) else {
        return false;
    };
    let mut frame = Frame::data(idx, payload.to_vec());
    let err = match frame.encode(datagram_via(zone, player)) {
        Ok(bytes) => {
            zone.send(player, &bytes, SendFlags::RELIABLE);
            return true;
        }
        Err(e) => e,
    };
    if err == ExtError::Oversize {
        for long in [false, true] {
            frame.long = long;
            if let Ok(bytes) = frame.encode(Via::Sized) {
                zone.send_sized(player, Arc::from(bytes));
                return true;
            }
        }
    }
    tracing::warn!(target: "extension", pid = player.0, pack = pack_id, "can't send pack data: {err}");
    false
}

/// Sends `player` `cue` on its `pack_idx` for `pack_id`, in a reliable
/// datagram (pack-cues: never a sized transfer). Returns false, sending
/// nothing, unless the player was granted `pack_cues` and holds (or was
/// sent) the pack; if it was already sent [`CUES_PER_SECOND`] cues for that
/// pack in this whole second; or if the cue can't be encoded.
pub fn send_cue(zone: &mut Zone, player: PlayerId, pack_id: &str, cue: Cue) -> bool {
    let Some(idx) = cue_idx(zone, player, pack_id) else {
        return false;
    };
    let second = zone.now().0 / TICKS_PER_SECOND;
    let Some(p) = zone.players.get_mut(player) else {
        return false;
    };
    if p.ext.get::<CuePace>().is_none() {
        p.ext.insert(CuePace::default());
    }
    let Some(pace) = p.ext.get_mut::<CuePace>() else {
        return false;
    };
    if pace.second != second {
        pace.second = second;
        pace.sent.clear();
    }
    let sent = pace.sent.entry(idx).or_insert(0);
    if *sent >= CUES_PER_SECOND {
        tracing::debug!(target: "extension", pid = player.0, pack = pack_id, "CUE dropped: over the pack's cues a second");
        return false;
    }
    *sent += 1;
    let frame = Frame {
        pack_idx: idx,
        long: false,
        message: Message::Cue(cue),
    };
    match frame.encode(datagram_via(zone, player)) {
        Ok(bytes) => {
            zone.send(player, &bytes, SendFlags::RELIABLE);
            true
        }
        Err(e) => {
            tracing::warn!(target: "extension", pid = player.0, pack = pack_id, "can't send CUE: {e}");
            false
        }
    }
}

/// `player`'s `pack_idx` for `pack_id` when it was granted `pack_cues` and
/// holds (or was sent) that pack: where [`send_cue`] would send.
fn cue_idx(zone: &Zone, player: PlayerId, pack_id: &str) -> Option<u16> {
    zone.players.get(player)?.ext.get::<PackCuesGranted>()?;
    held_pack_idx(zone, player, pack_id)
}

/// Whether [`send_cue`] may send `player` a cue for `pack_id` at all: it was
/// granted `pack_cues` and holds (or was sent) the pack.
pub fn can_cue(zone: &Zone, player: PlayerId, pack_id: &str) -> bool {
    cue_idx(zone, player, pack_id).is_some()
}

/// Whether [`send_cue`] would send `player` a cue for `pack_id` now: it may
/// ([`can_cue`]) and fewer than [`CUES_PER_SECOND`] went to it for that pack
/// in this whole second. Counts nothing.
pub fn cue_room(zone: &Zone, player: PlayerId, pack_id: &str) -> bool {
    let Some(idx) = cue_idx(zone, player, pack_id) else {
        return false;
    };
    let second = zone.now().0 / TICKS_PER_SECOND;
    zone.players
        .get(player)
        .and_then(|p| p.ext.get::<CuePace>())
        .filter(|pace| pace.second == second)
        .and_then(|pace| pace.sent.get(&idx))
        .is_none_or(|&n| n < CUES_PER_SECOND)
}

/// `player`'s `pack_idx` for `pack_id`, if it holds (or was sent) that pack.
pub fn held_pack_idx(zone: &Zone, player: PlayerId, pack_id: &str) -> Option<u16> {
    let s = zone.players.get(player)?.ext.get::<Session>()?;
    let idx = s
        .offered
        .iter()
        .position(|p| p.pack_id == pack_id && s.has(&p.sha256))?;
    u16::try_from(idx).ok()
}

/// The SHA-256 of the `pack_id` archive `player` holds (or was sent), if
/// any: the archive's identity, for a module that reads the archive itself.
pub fn held_pack_sha256(zone: &Zone, player: PlayerId, pack_id: &str) -> Option<[u8; 32]> {
    let s = zone.players.get(player)?.ext.get::<Session>()?;
    s.offered
        .iter()
        .find(|p| p.pack_id == pack_id && s.has(&p.sha256))
        .map(|p| p.sha256)
}

/// The bytes of the catalog's archive whose SHA-256 is `sha256`, read again
/// from the zone's pack folder and checked against that hash. A module that
/// needs a file from a pack it serves (the `voice` module's phrase table)
/// reads it this way, and caches what it makes of it by hash.
pub fn read_pack_archive(zone: &Zone, sha256: &[u8; 32]) -> Option<Vec<u8>> {
    let c = zone.res.get::<Catalog>()?;
    let (p, _) = c.packs.iter().find(|(p, _)| p.sha256 == *sha256)?;
    let [a, b, d] = p.version;
    let path = c.dir.join(format!("{}-{a}.{b}.{d}.zip", p.pack_id));
    let zip = zone.cfg.source().read(&path)?;
    let got: [u8; 32] = Sha256::digest(&zip).into();
    if got != *sha256 {
        tracing::warn!(target: "extension", file = %path.display(), "pack archive changed on disk since the zone loaded it");
        return None;
    }
    Some(zip)
}

/// The packs `player` holds (or was sent) whose manifest declares
/// `game_hud`, with that version, in `pack_idx` order.
pub fn held_game_hud(zone: &Zone, player: PlayerId) -> Vec<(String, [u16; 3])> {
    let Some(s) = zone
        .players
        .get(player)
        .and_then(|p| p.ext.get::<Session>())
    else {
        return Vec::new();
    };
    s.offered
        .iter()
        .filter(|p| s.has(&p.sha256))
        .filter_map(|p| Some((p.pack_id.clone(), p.game_hud?)))
        .collect()
}

/// Whether `player` completed the handshake and holds (or was sent) `pack_id`.
pub fn has_pack(zone: &Zone, player: PlayerId, pack_id: &str) -> bool {
    zone.players
        .get(player)
        .and_then(|p| p.ext.get::<Session>())
        .is_some_and(|s| {
            s.offered
                .iter()
                .any(|p| p.pack_id == pack_id && s.has(&p.sha256))
        })
}

// ---- the module ---------------------------------------------------------------

/// The `extension` module.
pub struct ExtensionModule;

impl Module for ExtensionModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        let global = zone.cfg.global().clone();
        zone.res.insert(PositionRateRecipients(
            global
                .get_int(
                    "Extensions",
                    "PositionRateRecipients",
                    i32::from(DEFAULT_POSITION_RATE_RECIPIENTS),
                )
                .clamp(0, i32::from(u16::MAX)) as u16,
        ));
        zone.res.insert(Catalog {
            dir: PathBuf::from(global.get("Packs", "Directory").unwrap_or(DEFAULT_PACK_DIR)),
            positions_ext: global.get_int("Extensions", "PositionsExt", 1) != 0,
            position_delay: global
                .get_int(
                    "Extensions",
                    "PositionDelay",
                    i32::from(DEFAULT_POSITION_DELAY),
                )
                .clamp(0, i32::from(*ext::POSITION_RATE_RANGE.end()))
                as u8,
            max_datagram: global
                .get_int("Extensions", "MaxDatagram", i32::from(DEFAULT_MAX_DATAGRAM))
                .clamp(0, i32::from(*ext::MAX_DATAGRAM_RANGE.end()))
                as u16,
            compress: global.get_int("Extensions", "Compress", 1) != 0,
            personal_scopes: personal_scopes(global.get("Extensions", "PersonalPacks")),
            pack_ask: Ticks::from_duration(std::time::Duration::from_secs(
                global.get_int("Extensions", "PackAskSeconds", 3).max(1) as u64,
            ))
            .0,
            pack_wait: Ticks::from_duration(std::time::Duration::from_secs(
                global
                    .get_int("Extensions", "PackWaitSeconds", DEFAULT_PACK_WAIT_SECONDS)
                    .max(0) as u64,
            ))
            .0,
            packs: Vec::new(),
            arena_only: Vec::new(),
            failed: Vec::new(),
        });
        match read_setting(&global) {
            Ok(setting) => {
                for r in &setting.required {
                    load_pack(zone, r, true);
                }
                for r in &setting.optional {
                    load_pack(zone, r, false);
                }
            }
            Err(e) => {
                tracing::error!(target: "extension", file = "global.conf", code = e.code, "{e}");
            }
        }
        // arenas already running when the module is loaded
        for id in zone.arenas.ids() {
            on_arena(zone, id, ArenaActionKind::Create);
        }
        zone.reg
            .provide::<dyn ArenaEntryGate>(me, Scope::Global, Arc::new(Gate));
        zone.on_packet(me, ext::TYPE, on_ext_packet);
        zone.on::<ArenaAction>(me, Scope::Global, |z, ev| on_arena(z, ev.arena, ev.action));
        super::stafflevels::load(zone, me);
        super::level_swap::load(zone, me);
        zone.on::<PlayerAction>(me, Scope::Global, |z, ev| {
            if ev.action == Action::PreEnterArena
                && let Some(arena) = ev.arena
            {
                on_pre_enter(z, ev.player, arena);
            }
            if ev.action == Action::EnterArena
                && let Some(arena) = ev.arena
            {
                send_hud_policy(z, ev.player, arena);
            }
        });
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        zone.res.remove::<Catalog>();
        super::stafflevels::unload(zone);
        super::level_swap::unload(zone);
        for id in zone.arenas.ids() {
            if let Some(a) = zone.arenas.get_mut(id) {
                a.ext.remove::<ArenaPacks>();
                a.ext.remove::<HudPolicySetting>();
            }
        }
        for id in zone.players.ids() {
            if let Some(p) = zone.players.get_mut(id) {
                p.ext.remove::<Session>();
                p.ext.remove::<PositionsExt>();
                p.ext.remove::<PositionRate>();
                p.ext.remove::<Compress>();
                p.ext.remove::<CommandsGranted>();
                p.ext.remove::<ShipVisualGranted>();
                p.ext.remove::<PackSettingsGranted>();
                p.ext.remove::<StaffLevelsGranted>();
                p.ext.remove::<LevelFileSwapGranted>();
                p.ext.remove::<PackCuesGranted>();
                p.ext.remove::<HudLayoutGranted>();
                p.ext.remove::<CuePace>();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `[HUD] PackSlots`: all, none, a list in any case and spacing, and an
    /// unknown name left out.
    #[test]
    fn pack_slots_setting() {
        assert_eq!(parse_pack_slots(None), ALL_HUD_SLOTS);
        assert_eq!(ALL_HUD_SLOTS, 0x03ff);
        for all in ["all", " ALL ", "All", ""] {
            assert_eq!(parse_pack_slots(Some(all)), ALL_HUD_SLOTS, "{all:?}");
        }
        for none in ["none", " None"] {
            assert_eq!(parse_pack_slots(Some(none)), 0, "{none:?}");
        }
        assert_eq!(parse_pack_slots(Some("energy_bar")), 1);
        assert_eq!(parse_pack_slots(Some("centre_note")), 1 << 9);
        assert_eq!(
            parse_pack_slots(Some(" Radar ,chat,  STAT_BOX ")),
            1 << 6 | 1 << 8 | 1 << 7
        );
        assert_eq!(
            parse_pack_slots(Some("radar, minimap, chat,")),
            1 << 6 | 1 << 8,
            "an unknown name and an empty entry are left out"
        );
        assert_eq!(parse_pack_slots(Some("minimap")), 0);
        assert_eq!(
            parse_pack_slots(Some("all, radar")),
            1 << 6,
            "all stands alone: in a list it is left out"
        );
        assert_eq!(parse_pack_slots(Some("none, chat")), 1 << 8);
        for all in ["all,", " , all ,", ",", " , "] {
            assert_eq!(parse_pack_slots(Some(all)), ALL_HUD_SLOTS, "{all:?}");
        }
        for none in ["none,", ", NONE"] {
            assert_eq!(parse_pack_slots(Some(none)), 0, "{none:?}");
        }
        assert_eq!(parse_pack_slots(Some("radar,")), 1 << 6, "a trailing comma");
        assert_eq!(
            parse_pack_slots(Some(&HUD_SLOTS.join(","))),
            ALL_HUD_SLOTS,
            "every slot by name"
        );
    }

    /// `[HUD] PlayerStyles`: on by default; only an off value turns it off.
    #[test]
    fn player_styles_setting() {
        assert!(parse_player_styles(None));
        for on in ["on", "ON", " yes", "true", "1", "", "maybe"] {
            assert!(parse_player_styles(Some(on)), "{on:?}");
        }
        for off in ["off", " OFF ", "no", "false", "0"] {
            assert!(!parse_player_styles(Some(off)), "{off:?}");
        }
    }

    /// The spec's worked example: packs kept off the radar (bit 6), personal
    /// styles allowed.
    #[test]
    fn hud_policy_matches_the_worked_example() {
        let setting = HudPolicySetting {
            pack_slots: parse_pack_slots(Some(
                "energy_bar, energy_number, effects, status, items, weapons, stat_box, chat, centre_note",
            )),
            personal_styles: true,
        };
        let bytes = Frame::control(setting.message())
            .encode(Via::DATAGRAM)
            .unwrap();
        assert_eq!(
            bytes,
            [
                0x40, 0x01, 0x1e, 0x00, 0xff, 0xff, 0x04, 0x00, 0x00, 0xbf, 0x03, 0x01
            ]
        );
        let off = HudPolicySetting {
            pack_slots: 0,
            personal_styles: false,
        };
        let bytes = Frame::control(off.message()).encode(Via::DATAGRAM).unwrap();
        assert_eq!(&bytes[8..], [0x00, 0x00, 0x00, 0x00]);
        assert_eq!(HudPolicySetting::default().pack_slots, ALL_HUD_SLOTS);
        assert!(HudPolicySetting::default().personal_styles);
    }

    /// The smaller of offer and ceiling; nothing without an offer or with the
    /// setting at 0; a ceiling outside 512..=1400 is brought into it.
    #[test]
    fn max_datagram_grants() {
        assert_eq!(grant_max_datagram(Some(1400), 1200), Some(1200));
        assert_eq!(grant_max_datagram(Some(900), 1200), Some(900));
        assert_eq!(grant_max_datagram(None, 1200), None);
        assert_eq!(grant_max_datagram(Some(1200), 0), None);
        assert_eq!(grant_max_datagram(Some(1400), 9000), Some(1400));
        assert_eq!(grant_max_datagram(Some(1400), 100), Some(512));
        assert_eq!(
            grant_max_datagram(Some(100), 1200),
            None,
            "an offer out of range"
        );
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("1.0.0"), Some([1, 0, 0]));
        assert_eq!(parse_version("0.2.65535"), Some([0, 2, 65535]));
        for bad in [
            "1.0",
            "1.0.0.0",
            "01.0.0",
            "1.0.65536",
            "1.-1.0",
            "",
            "a.b.c",
            "1..0",
        ] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
    }

    #[test]
    fn pack_ids() {
        assert!(valid_pack_id("example.voice-menu_2"));
        assert!(!valid_pack_id("Voice"));
        assert!(!valid_pack_id(""));
        assert!(!valid_pack_id(&"a".repeat(65)));
    }
}
