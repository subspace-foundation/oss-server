//! `packsettings`: the zone's pack settings store (spec page
//! `pack-settings`, 0.2.0 draft).
//!
//! The zone keeps a small key/value list for each pack in each arena: a
//! race's gates, a game's ring, a shop's stock. Staff change it in game
//! through the pack, and every client granted `pack_settings` gets it:
//!
//! - **On entering an arena**, one `SETTINGS` for every pack in the player's
//!   session (complete since `CAPS_ACK`), revision 0 and an empty list where
//!   nothing is stored, sent right after the arena response so it follows
//!   the entry in the reliable stream.
//! - **After a write changes them**, the new `SETTINGS` to every granted
//!   player in the arena whose session has the pack, then the writer's
//!   `SETTINGS_RESULT`. A write that changes nothing is answered `ok` and
//!   neither saved nor sent.
//!
//! **Epochs.** Each player's arena entries are counted from 1 per
//! connection, and every `SETTINGS` carries the count. A change made in an
//! earlier stay is answered `stale`, so it never lands in another arena.
//!
//! Values are never read here. Lists longer than one frame go in chunks of
//! reliable datagrams, never a sized transfer, so they stay in order.
//!
//! **Who may write.** A player with the [`CAP_WRITE`] capability in the
//! arena (give it to a staff group in `groupdef.conf`; the bundled zone gives
//! it to smod and above). Every write is checked here, whatever the client
//! believes; the `can_write` flag in `SETTINGS` only tells the pack whether
//! to offer its setup mode.
//!
//! **Which arena.** Arenas share a store by base name, as they share their
//! configuration: `duel1` and `duel2` are both `duel`, and the public arenas
//! are one.
//!
//! **On disk.** One file per arena and pack, under `PackSettings:Directory`
//! (default `data/packsettings` in the zone directory):
//! `<arena>/<pack id>.settings`, holding a magic, the revision and the
//! settings list as the spec encodes it. A write is saved (to a temporary
//! file, then renamed over the old one) before it is answered, and the
//! revision survives restarts. A file that can't be read is left alone: its
//! arena and pack are sent revision 0 and refuse writes (`unavailable`)
//! until an operator fixes or removes it. A zone without a directory keeps
//! the store in memory.
//!
//! **Limits.** A write is checked on its first chunk: one from a player who
//! may not write, from another stay or outside an arena is answered at once
//! (`denied`, `stale`, `unavailable`) and its other chunks are dropped
//! unread. One write in assembly per player; a dropped one is always
//! answered: `busy` when a new first chunk replaces it, `unavailable` when
//! the player leaves the arena, `invalid` for a chunk that doesn't continue
//! it; a continuation with no write in assembly is dropped unanswered. At
//! most `PackSettings:Burst` completed or early-refused writes (default 5) per player
//! in `PackSettings:Window` seconds (default 10), then `busy`. At most
//! `PackSettings:MaxStores` stores (default 4096) are kept; a first write to
//! another is `unavailable`. Every accepted write is logged with the player,
//! arena, pack and revision.
//!
//! **Zone keys** (0.2.0). Keys that start with `feature.` are the zone's:
//! the features store writes `feature.layout`, a feature's layout choice,
//! with its own ops ([`zone_store_bytes`], [`reload`]). A player's write
//! that names one is `denied`, staff included, and a server keeps room for
//! them: while a pack's feature has pack choices ([`set_rooms`]), a write
//! that would leave less than one key and that choice's room for each of
//! those not yet set is `too_large`. Since 0.4.0 keys that start with
//! `look.` are the zone's too, a pack's look, written the same way, and
//! each look setting of the pack keeps its own room.
//!
//! ```ini
//! [PackSettings]
//! Directory = data/packsettings
//! Burst = 5
//! Window = 10
//! MaxStores = 4096
//! ```

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

use oss_proto::ext::Message;
use oss_proto::ext::settings::{
    Assembler, ListKind, MAX_BYTES, MAX_KEYS, SettingsResult, SettingsSet, Status, Store,
    decode_list, encode_list, size,
};

use crate::arena::{ArenaId, basename};
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::time::Ticks;
use crate::zone::Zone;

use super::capman::Capabilities;
use super::core::{Action, PlayerAction};
use super::extension::{self, PackSettingsGranted, PackSettingsStore, PackSettingsWrite};

/// The capability that lets a player change pack settings in an arena.
pub const CAP_WRITE: &str = "packsettings";
/// Where the store lives when `PackSettings:Directory` is not set, relative
/// to the zone directory.
pub const DEFAULT_DIR: &str = "data/packsettings";
/// Writes a player may complete within the window.
pub const DEFAULT_BURST: i32 = 5;
/// The window, in seconds.
pub const DEFAULT_WINDOW: i32 = 10;
/// Stores the zone keeps at most.
pub const DEFAULT_MAX_STORES: i32 = 4096;
/// The first bytes of a settings file.
pub const MAGIC: &[u8; 8] = b"OSSPSET1";

/// The prefix of the zone's own keys (pack-settings 0.2.0, Zone keys).
pub const ZONE_PREFIX: &str = "feature.";
/// The prefix of a pack's look, the zone's keys too since pack-settings
/// 0.4.0.
pub const LOOK_PREFIX: &str = "look.";

/// Whether `key` is one of the zone's: it starts with [`ZONE_PREFIX`] or
/// [`LOOK_PREFIX`]. No player writes one.
pub fn is_zone_key(key: &str) -> bool {
    key.starts_with(ZONE_PREFIX) || key.starts_with(LOOK_PREFIX)
}
/// The room kept for `feature.layout` while it is not set: the key and an
/// id of at most 32 bytes. Since pack-settings 0.3.0 each pack choice has
/// its own room, its key's length and its longest value
/// (`bundle::PackChoice::room`).
pub const ZONE_KEY_ROOM: usize = 46;

/// Each pack's zone keys (`feature.<key>` for a pack choice, `look.<key>`
/// for a look setting) with the room each keeps, as the features store last
/// set them: the zone keys a server keeps room for.
#[derive(Debug, Default, Clone)]
pub struct ZoneRooms(pub HashMap<String, Vec<(String, usize)>>);

/// Sets the zone keys of every pack with their rooms, replacing the last
/// ones.
pub fn set_rooms(zone: &mut Zone, rooms: HashMap<String, Vec<(String, usize)>>) {
    zone.res.insert(ZoneRooms(rooms));
}

fn rooms_of(zone: &Zone, pack_id: &str) -> Vec<(String, usize)> {
    zone.res
        .get::<ZoneRooms>()
        .and_then(|c| c.0.get(pack_id).cloned())
        .unwrap_or_default()
}

/// Applies a player's completed write as the spec orders its checks
/// (`apply_write`): `denied`, `stale` for the epoch and `invalid` as
/// [`Store::apply_write`] checks them, then, since 0.2.0, `denied` for a
/// zone key in the list (since 0.4.0 a `look.` key too), then the base
/// revision and the limits, with the room kept for the zone keys of
/// `rooms` (the whole key, and its room): each key not yet set, with its
/// room.
pub fn apply_zone_write(
    store: &mut Store,
    epoch: u32,
    current: u32,
    base: u32,
    list: &[u8],
    may_write: bool,
    rooms: &[(String, usize)],
) -> Status {
    let changes = match decode_list(ListKind::Changes, list) {
        Ok(c) if may_write && epoch == current => c,
        // the checks before the zone keys' answer as the store does
        _ => return store.apply_write(epoch, current, base, list, may_write),
    };
    if changes.keys().any(|k| is_zone_key(k)) {
        return Status::Denied;
    }
    let mut after = store.clone();
    let status = after.apply_write(epoch, current, base, list, may_write);
    if status != Status::Ok {
        return status;
    }
    let unset: Vec<usize> = rooms
        .iter()
        .filter(|(k, _)| !after.entries.contains_key(k))
        .map(|(_, room)| *room)
        .collect();
    let bytes = size(&after.entries);
    if after.entries.len() + unset.len() > MAX_KEYS
        || bytes + unset.iter().sum::<usize>() > MAX_BYTES
    {
        return Status::TooLarge;
    }
    *store = after;
    Status::Ok
}

/// A `SETTINGS_SET`'s shared fields: `(pack_idx, request, epoch, base)`.
type Header = (u16, u8, u32, u32);

/// One arena's store for one pack, as loaded.
#[derive(Debug, Clone, Default)]
struct Slot {
    store: Store,
    /// The file couldn't be read: send revision 0, refuse writes.
    broken: bool,
}

/// The module's state, a zone resource.
#[derive(Debug, Default)]
struct State {
    /// The store's directory, or `None` to keep it in memory.
    dir: Option<PathBuf>,
    /// Loaded stores by (arena base name, pack id).
    slots: HashMap<(String, String), Slot>,
    /// Each player's write in assembly: `(pack_idx, request, epoch, base)`.
    pending: HashMap<PlayerId, Assembler<Header>>,
    /// A write refused on its first chunk, whose other chunks are dropped.
    discard: HashMap<PlayerId, Header>,
    /// Each player's arena entries this connection: the current epoch.
    epochs: HashMap<PlayerId, u32>,
    /// Stores with a revision above 0, on disk or in memory.
    stored: usize,
    max_stores: usize,
    /// When each player's recent completed writes arrived.
    recent: HashMap<PlayerId, VecDeque<Ticks>>,
    burst: usize,
    window_ticks: u64,
}

/// A name safe as one path component: lower case `a-z 0-9 _ -` kept, every
/// other byte as `%xx`. Never empty, never `.` or `..`.
pub fn file_component(name: &str) -> String {
    let mut out = String::new();
    for b in name.to_ascii_lowercase().bytes() {
        if b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-' {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02x}"));
        }
    }
    if out.is_empty() {
        out.push('%');
    }
    out
}

/// The file holding `pack_id`'s settings for arenas with base name `base`.
pub fn settings_path(dir: &Path, base: &str, pack_id: &str) -> PathBuf {
    dir.join(file_component(base))
        .join(format!("{}.settings", file_component(pack_id)))
}

/// A settings file's bytes for a store.
pub fn encode_file(store: &Store) -> Option<Vec<u8>> {
    let list = encode_list(ListKind::Settings, &store.entries).ok()?;
    let mut out = Vec::with_capacity(MAGIC.len() + 4 + list.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&store.revision.to_le_bytes());
    out.extend_from_slice(&list);
    Some(out)
}

/// The store in a settings file's bytes, or `None` if they aren't one.
pub fn decode_file(b: &[u8]) -> Option<Store> {
    let rest = b.strip_prefix(MAGIC.as_slice())?;
    let (rev, list) = rest.split_at_checked(4)?;
    let revision = u32::from_le_bytes(rev.try_into().ok()?);
    let entries = decode_list(ListKind::Settings, list).ok()?;
    Some(Store { revision, entries })
}

fn read_slot(path: &Path) -> Slot {
    match std::fs::read(path) {
        Ok(bytes) => match decode_file(&bytes) {
            Some(store) => Slot {
                store,
                broken: false,
            },
            None => {
                tracing::error!(target: "packsettings", path = %path.display(), "settings file can't be read; writes refused until it is fixed or removed");
                Slot {
                    store: Store::default(),
                    broken: true,
                }
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Slot::default(),
        Err(e) => {
            tracing::error!(target: "packsettings", path = %path.display(), "settings file can't be read: {e}");
            Slot {
                store: Store::default(),
                broken: true,
            }
        }
    }
}

fn write_slot(path: &Path, store: &Store) -> std::io::Result<()> {
    let bytes = encode_file(store)
        .ok_or_else(|| std::io::Error::other("settings break the spec's limits"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("settings.tmp");
    {
        use std::io::Write as _;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    // Make the rename durable too, where a directory can be opened (not on
    // every platform).
    if let Some(parent) = path.parent()
        && let Ok(d) = std::fs::File::open(parent)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

/// The settings files under `dir`, counted at load.
fn count_files(dir: &Path) -> usize {
    let Ok(arenas) = std::fs::read_dir(dir) else {
        return 0;
    };
    arenas
        .flatten()
        .filter_map(|a| std::fs::read_dir(a.path()).ok())
        .flat_map(|files| files.flatten())
        .filter(|f| f.path().extension().is_some_and(|e| e == "settings"))
        .count()
}

fn state(zone: &mut Zone) -> &mut State {
    zone.res.get_or_default::<State>()
}

fn arena_base(zone: &Zone, arena: ArenaId) -> Option<String> {
    zone.arenas.get(arena).map(|a| {
        if a.basename.is_empty() {
            basename(&a.name)
        } else {
            a.basename.clone()
        }
    })
}

/// The slot for (`base`, `pack_id`): the cached one, or read from disk.
///
/// Only stores that exist (a revision above 0) or are broken are cached, so
/// players entering arenas of new names cost no memory: their slots are read
/// again (a missing file) on each entry until something is written.
fn slot(st: &mut State, base: &str, pack_id: &str) -> Slot {
    let key = (base.to_owned(), pack_id.to_owned());
    if let Some(s) = st.slots.get(&key) {
        return s.clone();
    }
    let s = match &st.dir {
        Some(d) => read_slot(&settings_path(d, base, pack_id)),
        None => Slot::default(),
    };
    if s.broken || s.store.revision != 0 {
        st.slots.insert(key, s.clone());
    }
    s
}

/// Keeps a store that was just written.
fn keep(st: &mut State, base: &str, pack_id: &str, store: Store) {
    st.slots.insert(
        (base.to_owned(), pack_id.to_owned()),
        Slot {
            store,
            broken: false,
        },
    );
}

/// How many stores the module holds in memory. For tests.
pub fn cached(zone: &mut Zone) -> usize {
    state(zone).slots.len()
}

/// The settings `pack_id` has in `arena`'s store: revision 0 and no entries
/// when nothing is stored. For other modules (and tests).
pub fn current(zone: &mut Zone, arena: ArenaId, pack_id: &str) -> Store {
    let Some(base) = arena_base(zone, arena) else {
        return Store::default();
    };
    slot(state(zone), &base, pack_id).store
}

fn may_write(zone: &mut Zone, player: PlayerId, arena: ArenaId) -> bool {
    zone.iface::<dyn Capabilities>()
        .is_some_and(|c| c.has_capability_in_arena(zone, player, arena, CAP_WRITE))
}

fn granted(zone: &Zone, player: PlayerId) -> bool {
    zone.players
        .get(player)
        .is_some_and(|p| p.ext.get::<PackSettingsGranted>().is_some())
}

/// The player's current epoch: 0 before their first arena entry.
fn epoch(zone: &mut Zone, player: PlayerId) -> u32 {
    state(zone).epochs.get(&player).copied().unwrap_or(0)
}

/// The revision of the pack at `pack_idx` in `player`'s session, in `arena`.
fn revision_of(zone: &mut Zone, player: PlayerId, arena: Option<ArenaId>, pack_idx: u16) -> u32 {
    let ids = extension::session_pack_ids(zone, player);
    let (Some(pack_id), Some(base)) = (
        ids.get(usize::from(pack_idx)),
        arena.and_then(|a| arena_base(zone, a)),
    ) else {
        return 0;
    };
    slot(state(zone), &base, pack_id).store.revision
}

/// Sends `player` the settings of the pack at `pack_idx` in their session.
fn send_settings(zone: &mut Zone, player: PlayerId, pack_idx: u16, store: &Store, can_write: bool) {
    let max_frame = extension::frame_limit(zone, player);
    let epoch = epoch(zone, player);
    match store.bodies(pack_idx, epoch, can_write, max_frame) {
        Ok(bodies) => {
            for body in bodies {
                extension::send_control_datagram(zone, player, Message::Settings(body));
            }
        }
        Err(e) => {
            tracing::warn!(target: "packsettings", pid = player.0, "can't split settings: {e}");
        }
    }
}

/// Every pack's settings for `player`, who has just entered `arena`.
fn send_all(zone: &mut Zone, player: PlayerId, arena: ArenaId) {
    if !granted(zone, player) {
        return;
    }
    let Some(base) = arena_base(zone, arena) else {
        return;
    };
    let can_write = may_write(zone, player, arena);
    for (idx, pack_id) in extension::session_pack_ids(zone, player)
        .into_iter()
        .enumerate()
    {
        let Ok(idx) = u16::try_from(idx) else { break };
        let store = slot(state(zone), &base, &pack_id).store;
        send_settings(zone, player, idx, &store, can_write);
    }
}

fn answer(
    zone: &mut Zone,
    player: PlayerId,
    pack_idx: u16,
    request: u8,
    status: Status,
    revision: u32,
) {
    let r = SettingsResult {
        pack_idx,
        request,
        status,
        revision,
    };
    let mut body = Vec::new();
    if r.encode(&mut body).is_ok() {
        extension::send_control_datagram(zone, player, Message::SettingsResult(body));
    }
}

/// Counts a completed write; false when the player is over the burst.
fn within_rate(zone: &mut Zone, player: PlayerId) -> bool {
    let now = zone.now();
    let st = state(zone);
    let (burst, window) = (st.burst, st.window_ticks);
    let q = st.recent.entry(player).or_default();
    while q.front().is_some_and(|t| now.since(*t) >= window) {
        q.pop_front();
    }
    if q.len() >= burst {
        return false;
    }
    q.push_back(now);
    true
}

/// Answers a write dropped unfinished, if `player` has one.
fn drop_pending(zone: &mut Zone, player: PlayerId, arena: Option<ArenaId>, status: Status) {
    let st = state(zone);
    st.discard.remove(&player);
    let Some(header) = st.pending.get_mut(&player).and_then(|a| {
        let h = a.current().copied();
        a.clear();
        h
    }) else {
        return;
    };
    let (pack_idx, request, _, _) = header;
    let revision = revision_of(zone, player, arena, pack_idx);
    tracing::debug!(target: "packsettings", pid = player.0, pack_idx, request, status = status.name(), "unfinished SETTINGS_SET dropped");
    answer(zone, player, pack_idx, request, status, revision);
}

fn on_write(zone: &mut Zone, ev: &PackSettingsWrite) {
    let player = ev.player;
    let set = match SettingsSet::decode(&ev.body) {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!(target: "packsettings", pid = player.0, code = e.code(), "SETTINGS_SET dropped: {e}");
            return;
        }
    };
    let ids = extension::session_pack_ids(zone, player);
    let Some(pack_id) = ids.get(usize::from(set.pack_idx)).cloned() else {
        tracing::debug!(target: "packsettings", pid = player.0, pack_idx = set.pack_idx, "SETTINGS_SET for an unassigned pack_idx dropped");
        return;
    };
    let arena = ev.arena;
    let header = set.header();
    let current_rev = revision_of(zone, player, arena, set.pack_idx);
    if set.chunk.offset != 0 {
        let st = state(zone);
        if st.discard.get(&player) == Some(&header) {
            // The rest of a write refused on its first chunk.
            if usize::from(set.chunk.offset) + set.chunk.data.len() >= usize::from(set.chunk.total)
            {
                st.discard.remove(&player);
            }
            return;
        }
        if !st.pending.get(&player).is_some_and(|a| a.pending()) {
            // No write in assembly: nothing to continue or answer.
            tracing::debug!(target: "packsettings", pid = player.0, "SETTINGS_SET continuation without a write dropped");
            return;
        }
    } else {
        drop_pending(zone, player, arena, Status::Busy);
        // Checked before anything is assembled.
        let early = match arena {
            None => Some(Status::Unavailable),
            Some(a) if !may_write(zone, player, a) => Some(Status::Denied),
            Some(_) if set.epoch != epoch(zone, player) => Some(Status::Stale),
            Some(_) => None,
        };
        if let Some(status) = early {
            // Refused writes count toward the rate limit too.
            within_rate(zone, player);
            if set.chunk.data.len() < usize::from(set.chunk.total) {
                state(zone).discard.insert(player, header);
            }
            answer(zone, player, set.pack_idx, set.request, status, current_rev);
            return;
        }
    }
    let asm = state(zone).pending.entry(player).or_default();
    // The write a broken chunk drops, to answer it.
    let (drop_idx, drop_request, _, _) = asm.current().copied().unwrap_or(header);
    let pushed = asm.push(header, &set.chunk);
    let ((pack_idx, request, write_epoch, base_rev), list) = match pushed {
        Ok(None) => return,
        Ok(Some(done)) => done,
        Err(e) => {
            tracing::debug!(target: "packsettings", pid = player.0, "SETTINGS_SET chunk refused: {e}");
            let revision = revision_of(zone, player, arena, drop_idx);
            answer(
                zone,
                player,
                drop_idx,
                drop_request,
                Status::Invalid,
                revision,
            );
            return;
        }
    };
    let Some((arena, base)) = arena.and_then(|a| arena_base(zone, a).map(|b| (a, b))) else {
        answer(zone, player, pack_idx, request, Status::Unavailable, 0);
        return;
    };
    if !within_rate(zone, player) {
        answer(zone, player, pack_idx, request, Status::Busy, current_rev);
        return;
    }
    let allowed = may_write(zone, player, arena);
    let now_epoch = epoch(zone, player);
    let rooms = rooms_of(zone, &pack_id);
    let st = state(zone);
    let dir = st.dir.clone();
    let full = st.stored >= st.max_stores;
    let mut s = slot(st, &base, &pack_id);
    if s.broken {
        answer(
            zone,
            player,
            pack_idx,
            request,
            Status::Unavailable,
            current_rev,
        );
        return;
    }
    let before = s.store.clone();
    let mut status = apply_zone_write(
        &mut s.store,
        write_epoch,
        now_epoch,
        base_rev,
        &list,
        allowed,
        &rooms,
    );
    if status == Status::Ok && before.revision == 0 && s.store.revision != 0 && full {
        // A new store past the zone's cap.
        s.store = before.clone();
        status = Status::Unavailable;
    }
    let store = s.store.clone();
    if status != Status::Ok {
        answer(zone, player, pack_idx, request, status, store.revision);
        return;
    }
    if store.revision == before.revision {
        // Nothing changed: nothing to save or send.
        answer(zone, player, pack_idx, request, Status::Ok, store.revision);
        return;
    }
    if let Some(d) = dir {
        let path = settings_path(&d, &base, &pack_id);
        if let Err(e) = write_slot(&path, &store) {
            tracing::error!(target: "packsettings", path = %path.display(), "can't save settings: {e}");
            answer(
                zone,
                player,
                pack_idx,
                request,
                Status::Unavailable,
                current_rev,
            );
            return;
        }
    }
    keep(state(zone), &base, &pack_id, store.clone());
    if before.revision == 0 {
        state(zone).stored += 1;
    }
    let name = zone
        .players
        .get(player)
        .map(|p| p.name.clone())
        .unwrap_or_default();
    tracing::info!(target: "packsettings", player = %name, arena = %base, pack = %pack_id, revision = store.revision, keys = store.entries.len(), "pack settings written");
    broadcast(zone, arena, &pack_id, &store);
    answer(zone, player, pack_idx, request, Status::Ok, store.revision);
}

/// The new settings to every granted player in `arena` whose session has
/// `pack_id`.
fn broadcast(zone: &mut Zone, arena: ArenaId, pack_id: &str, store: &Store) {
    let players: Vec<PlayerId> = zone.players.in_arena(arena).map(|p| p.id).collect();
    for pid in players {
        if !granted(zone, pid) {
            continue;
        }
        let Some(idx) = extension::session_pack_ids(zone, pid)
            .iter()
            .position(|id| id == pack_id)
            .and_then(|i| u16::try_from(i).ok())
        else {
            continue;
        };
        let can_write = may_write(zone, pid, arena);
        send_settings(zone, pid, idx, store, can_write);
    }
}

fn on_action(zone: &mut Zone, ev: &PlayerAction) {
    match ev.action {
        Action::EnterArena => {
            let e = state(zone).epochs.entry(ev.player).or_insert(0);
            *e = e.checked_add(1).unwrap_or(1);
            if let Some(arena) = ev.arena {
                send_all(zone, ev.player, arena);
            }
        }
        Action::LeaveArena => drop_pending(zone, ev.player, ev.arena, Status::Unavailable),
        Action::Disconnect => {
            let st = state(zone);
            st.pending.remove(&ev.player);
            st.discard.remove(&ev.player);
            st.epochs.remove(&ev.player);
            st.recent.remove(&ev.player);
        }
        _ => {}
    }
}

/// Where the store keeps its files, or `None` when it is in memory or the
/// module is not loaded.
pub fn store_dir(zone: &Zone) -> Option<PathBuf> {
    zone.res.get::<State>().and_then(|s| s.dir.clone())
}

/// The store in the file at `path`: revision 0 and no entries when there
/// is none, `None` when it can't be read.
pub fn read_file(path: &Path) -> Option<Store> {
    let s = read_slot(path);
    (!s.broken).then_some(s.store)
}

/// A store file's bytes after the zone sets its keys ([`is_zone_key`]) to
/// `keys` (`feature.<key>` or `look.<key>` → value), keeping every other
/// key: `None`
/// when that changes nothing, or the result would break a limit (logged).
/// The revision goes up by one, as for any write that changes the store.
pub fn zone_store_bytes(
    current: &Store,
    keys: &std::collections::BTreeMap<String, String>,
) -> Option<Vec<u8>> {
    let mut entries = current.entries.clone();
    entries.retain(|k, _| !is_zone_key(k));
    for (k, v) in keys {
        entries.insert(k.clone(), v.as_bytes().to_vec());
    }
    if entries == current.entries {
        return None;
    }
    let next = Store {
        revision: current.revision.checked_add(1)?,
        entries,
    };
    let bytes = encode_file(&next);
    if bytes.is_none() {
        tracing::error!(target: "packsettings", "the zone's keys don't fit the store's limits; not written");
    }
    bytes
}

/// The bytes that put a store file back as it was before an op (`old`,
/// `None` for no file), as a new write: a revision never goes back
/// (pack-settings, How a server keeps the store). `None` when the file
/// already holds those entries.
pub fn restored_bytes(path: &Path, old: Option<&[u8]>) -> Option<Vec<u8>> {
    let was = old.and_then(decode_file).unwrap_or_default();
    let now = read_file(path).unwrap_or_default();
    if was.entries == now.entries {
        return None;
    }
    encode_file(&Store {
        revision: now.revision.max(was.revision).saturating_add(1),
        entries: was.entries,
    })
}

/// The store of `pack_id` for arenas with base name `base`. For other
/// modules and tests.
pub fn current_base(zone: &mut Zone, base: &str, pack_id: &str) -> Store {
    slot(state(zone), base, pack_id).store
}

/// After the features store wrote store files (`changed`) itself: reads
/// them again and sends each to the granted players in the arenas it
/// serves whose sessions have the pack.
pub fn reload(zone: &mut Zone, changed: &[PathBuf]) {
    let Some(dir) = store_dir(zone) else {
        return;
    };
    if changed.is_empty() {
        return;
    }
    let st = state(zone);
    st.slots
        .retain(|(base, pack), _| !changed.contains(&settings_path(&dir, base, pack)));
    st.stored = count_files(&dir);
    let arenas: Vec<(ArenaId, String)> = zone
        .arenas
        .iter()
        .filter_map(|a| arena_base(zone, a.id).map(|b| (a.id, b)))
        .collect();
    for (arena, base) in arenas {
        let players: Vec<PlayerId> = zone.players.in_arena(arena).map(|p| p.id).collect();
        for pid in players {
            if !granted(zone, pid) {
                continue;
            }
            let can_write = may_write(zone, pid, arena);
            for (idx, pack_id) in extension::session_pack_ids(zone, pid)
                .into_iter()
                .enumerate()
            {
                let Ok(idx) = u16::try_from(idx) else { break };
                if !changed.contains(&settings_path(&dir, &base, &pack_id)) {
                    continue;
                }
                let store = slot(state(zone), &base, &pack_id).store;
                send_settings(zone, pid, idx, &store, can_write);
            }
        }
    }
}

/// The `packsettings` module. Needs `extension`, which grants
/// `pack_settings` while this module is loaded.
pub struct PackSettingsModule;

impl Module for PackSettingsModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        let g = zone.cfg.global().clone();
        let dir = super::filetrans::zone_root(zone).map(|root| {
            let d = PathBuf::from(g.get("PackSettings", "Directory").unwrap_or(DEFAULT_DIR));
            if d.is_absolute() { d } else { root.join(d) }
        });
        let burst = g
            .get_int("PackSettings", "Burst", DEFAULT_BURST)
            .clamp(1, 1000) as usize;
        let window = g
            .get_int("PackSettings", "Window", DEFAULT_WINDOW)
            .clamp(1, 3600) as u64;
        let max_stores = g
            .get_int("PackSettings", "MaxStores", DEFAULT_MAX_STORES)
            .max(0) as usize;
        let stored = dir.as_deref().map(count_files).unwrap_or(0);
        zone.res.insert(State {
            dir,
            burst,
            window_ticks: window * 100,
            stored,
            max_stores,
            ..State::default()
        });
        zone.res.insert(PackSettingsStore);
        zone.on::<PackSettingsWrite>(me, Scope::Global, on_write);
        zone.on::<PlayerAction>(me, Scope::Global, on_action);
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        zone.res.remove::<PackSettingsStore>();
        zone.res.remove::<State>();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oss_proto::ext::settings::Entries;

    #[test]
    fn file_components_are_safe() {
        assert_eq!(file_component("duel"), "duel");
        assert_eq!(file_component("Race"), "race");
        assert_eq!(
            file_component("foundation.time-trial"),
            "foundation%2etime-trial"
        );
        assert_eq!(file_component(".."), "%2e%2e");
        assert_eq!(file_component("a/b"), "a%2fb");
        assert_eq!(file_component(""), "%");
    }

    #[test]
    fn files_round_trip() {
        let mut entries = Entries::new();
        entries.insert("course.1".into(), b"v1|A|1,2,3".to_vec());
        let store = Store {
            revision: 9,
            entries,
        };
        let bytes = encode_file(&store).unwrap();
        assert_eq!(decode_file(&bytes), Some(store));
        assert_eq!(decode_file(b"OSSPSET1"), None);
        assert_eq!(decode_file(&bytes[1..]), None);
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert_eq!(decode_file(&trailing), None);
    }
}
