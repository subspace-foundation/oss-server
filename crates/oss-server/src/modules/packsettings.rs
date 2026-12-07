//! `packsettings`: the zone's pack settings store (spec page
//! `pack-settings`, 0.1.0 draft).
//!
//! The zone keeps a small key/value list for each pack in each arena: a
//! race's gates, a game's ring, a shop's stock. Staff change it in game
//! through the pack, and every client granted `pack_settings` gets it:
//!
//! - **On entering an arena**, one `SETTINGS` for every pack in the player's
//!   session, revision 0 and an empty list where nothing is stored, sent
//!   right after the arena response so it follows the entry in the reliable
//!   stream.
//! - **After a write is accepted**, the new `SETTINGS` to every granted
//!   player in the arena whose session has the pack, then the writer's
//!   `SETTINGS_RESULT`.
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
//! **Limits.** One write in assembly per player; a new first chunk, leaving
//! the arena or a chunk that doesn't continue it drops it (the last is
//! answered `invalid`). At most `PackSettings:Burst` completed writes (default
//! 5) per player in `PackSettings:Window` seconds (default 10), then `busy`.
//! Every accepted write is logged with the player, arena, pack and revision.
//!
//! ```ini
//! [PackSettings]
//! Directory = data/packsettings
//! Burst = 5
//! Window = 10
//! ```

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

use oss_proto::ext::Message;
use oss_proto::ext::settings::{
    Assembler, ListKind, SettingsResult, SettingsSet, Status, Store, decode_list, encode_list,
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
/// The first bytes of a settings file.
pub const MAGIC: &[u8; 8] = b"OSSPSET1";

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
    /// Each player's write in assembly: `(pack_idx, request, base)`.
    pending: HashMap<PlayerId, Assembler<(u16, u8, u32)>>,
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
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, path)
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

/// The loaded slot for (`base`, `pack_id`), reading it from disk the first
/// time.
fn slot<'a>(st: &'a mut State, base: &str, pack_id: &str) -> &'a mut Slot {
    let key = (base.to_owned(), pack_id.to_owned());
    let dir = st.dir.clone();
    st.slots.entry(key).or_insert_with(|| match dir {
        Some(d) => read_slot(&settings_path(&d, base, pack_id)),
        None => Slot::default(),
    })
}

/// The settings `pack_id` has in `arena`'s store: revision 0 and no entries
/// when nothing is stored. For other modules (and tests).
pub fn current(zone: &mut Zone, arena: ArenaId, pack_id: &str) -> Store {
    let Some(base) = arena_base(zone, arena) else {
        return Store::default();
    };
    slot(state(zone), &base, pack_id).store.clone()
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

/// Sends `player` the settings of the pack at `pack_idx` in their session.
fn send_settings(zone: &mut Zone, player: PlayerId, pack_idx: u16, store: &Store, can_write: bool) {
    let max_frame = extension::frame_limit(zone, player);
    match store.bodies(pack_idx, can_write, max_frame) {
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
        let store = slot(state(zone), &base, &pack_id).store.clone();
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
    let base = arena.and_then(|a| arena_base(zone, a));
    let current_rev = match &base {
        Some(b) => slot(state(zone), b, &pack_id).store.revision,
        None => 0,
    };
    let pushed = state(zone)
        .pending
        .entry(player)
        .or_default()
        .push(set.header(), &set.chunk);
    let (pack_idx, request, base_rev, list) = match pushed {
        Ok(None) => return,
        Ok(Some(((p, q, b), list))) => (p, q, b, list),
        Err(e) => {
            tracing::debug!(target: "packsettings", pid = player.0, "SETTINGS_SET chunk refused: {e}");
            answer(
                zone,
                player,
                set.pack_idx,
                set.request,
                Status::Invalid,
                current_rev,
            );
            return;
        }
    };
    let (Some(arena), Some(base)) = (arena, base) else {
        answer(zone, player, pack_idx, request, Status::Unavailable, 0);
        return;
    };
    if !within_rate(zone, player) {
        answer(zone, player, pack_idx, request, Status::Busy, current_rev);
        return;
    }
    let allowed = may_write(zone, player, arena);
    let dir = state(zone).dir.clone();
    let s = slot(state(zone), &base, &pack_id);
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
    let status = s.store.apply_write(base_rev, &list, allowed);
    let store = s.store.clone();
    if status != Status::Ok {
        answer(zone, player, pack_idx, request, status, store.revision);
        return;
    }
    if let Some(d) = dir {
        let path = settings_path(&d, &base, &pack_id);
        if let Err(e) = write_slot(&path, &store) {
            tracing::error!(target: "packsettings", path = %path.display(), "can't save settings: {e}");
            slot(state(zone), &base, &pack_id).store = before;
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
            if let Some(arena) = ev.arena {
                send_all(zone, ev.player, arena);
            }
        }
        Action::LeaveArena | Action::Disconnect => {
            let st = state(zone);
            st.pending.remove(&ev.player);
            if ev.action == Action::Disconnect {
                st.recent.remove(&ev.player);
            }
        }
        _ => {}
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
        zone.res.insert(State {
            dir,
            burst,
            window_ticks: window * 100,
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
