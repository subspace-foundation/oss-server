//! `mapnewsdl`: map, LVZ and news downloads (ASSS `mapnewsdl.c` plus the file
//! lookup parts of `mapdata.c`).
//!
//! When an arena is created its map (`General:Map`, found on the ASSS level
//! search path) is read, its CRC-32 taken and the file zlib-compressed into
//! an S2C `0x2A` packet; LVZ files from `General:LevelFiles` (a `+` prefix
//! marks optional ones) are wrapped unchanged. Clients learn the names and
//! checksums from S2C `0x29` on entry and download with C2S `0x0C` as a sized
//! transfer. If the map can't be read, ASSS's built-in "tinymap.lvl" is used.
//!
//! The news file (`General:NewsFile`, default `news.txt`) is served the same
//! way for C2S `0x0D`; its CRC-32 goes in the login response. It is re-read
//! when it changes, checked every `General:NewsRefreshMinutes` (default 5).
//!
//! An arena's graphics files (zone-link 0.29.0) are served as they were
//! **settled**: as the last features op left them once it could no longer be
//! rolled back, or as journal recovery left them at start. The module keeps
//! those files, so a player entering while an op is under way never gets one
//! the op could still roll back; [`settle_graphics`] takes them again, and
//! the live swap module ([`super::level_swap`]) sends a granted client in the
//! arena what changed.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use flate2::Compression;
use flate2::write::ZlibEncoder;
use oss_proto::Packet;
use oss_proto::c2s;
use oss_proto::s2c::{MapFile, MapFilename as MapFilenamePacket};
use oss_proto::wire::FixedStr;

use crate::arena::ArenaId;
use crate::config::ConfSource;
use crate::config::search::{LVL_SEARCH_PATH, LVZ_SEARCH_PATH};
use crate::config::to_latin1;
use crate::module::{Module, ModuleError};
use crate::net::SendFlags;
use crate::player::{ClientKind, PlayerId, Ship};
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

use super::arenaman::{ArenaAction, ArenaActionKind, MapFilename, hold, spec_freq, unhold};
use super::core::NewsChecksum;
use super::level_swap::{ArenaFile, ArenaGraphics};

/// Most LVZ files per arena (ASSS `MAX_LVZ_FILES`).
pub const MAX_LVZ_FILES: usize = 16;

/// ASSS's fallback map packet: "tinymap.lvl", one empty tile list.
const EMERGENCY_MAP: [u8; 29] = [
    0x2a, 0x74, 0x69, 0x6e, 0x79, 0x6d, 0x61, 0x70, 0x2e, 0x6c, 0x76, 0x6c, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x78, 0x9c, 0x63, 0x60, 0x60, 0x60, 0x04, 0x00, 0x00, 0x05, 0x00, 0x02,
];
const EMERGENCY_CHECKSUM: u32 = 0x5643_ef8a;

/// One downloadable file.
#[derive(Debug, Clone)]
pub struct Download {
    /// File name as sent (at most 16 bytes).
    pub name: String,
    /// CRC-32 of the file as stored on disk.
    pub checksum: u32,
    /// Size of the uncompressed file.
    pub raw_len: usize,
    /// The whole S2C `0x2A` packet.
    pub packet: Arc<[u8]>,
    /// Only sent to clients that ask for optional graphics.
    pub optional: bool,
}

/// The map (first) and LVZ files of an arena.
#[derive(Debug, Clone, Default)]
pub struct ArenaDownloads(pub Vec<Download>);

/// A settled graphics file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SettledFile {
    /// Where it is, with the file name after the last '/'.
    path: PathBuf,
    /// Its name: the path after the last '/'.
    name: String,
    bytes: Arc<[u8]>,
    sha256: [u8; 32],
}

/// The settled graphics files of each arena folder (`arena::basename`), in
/// listing order.
#[derive(Debug, Default)]
struct SettledGraphics(BTreeMap<String, Vec<SettledFile>>);

/// The graphics files `paths` (one folder's, as
/// [`crate::modules::features::ops::graphics_files`] lists them) as they are
/// on disk now.
fn read_graphics(zone: &Zone, paths: Vec<PathBuf>) -> Vec<SettledFile> {
    use sha2::Digest;
    paths
        .into_iter()
        .filter_map(|path| {
            let full = path.to_string_lossy().into_owned();
            let name = full
                .rsplit_once('/')
                .map_or(full.as_str(), |(_, b)| b)
                .to_owned();
            let data = zone.cfg.source().read(&path)?;
            let sha256: [u8; 32] = sha2::Sha256::digest(&data).into();
            Some(SettledFile {
                path,
                name,
                bytes: Arc::from(data),
                sha256,
            })
        })
        .collect()
}

/// The folder `base`'s settled graphics files, taken from disk the first time
/// they are asked for.
fn settled_graphics(zone: &mut Zone, base: &str) -> Vec<SettledFile> {
    if let Some(files) = zone
        .res
        .get::<SettledGraphics>()
        .and_then(|s| s.0.get(base))
    {
        return files.clone();
    }
    // while an op's journal is on disk the files there may still be rolled
    // back: a folder the op did not find with graphics files when it began
    // (`hold_graphics`) had none settled
    let files = if crate::modules::features::ops::op_under_way(zone) {
        Vec::new()
    } else {
        read_graphics(
            zone,
            crate::modules::features::ops::graphics_files(zone, base),
        )
    };
    zone.res
        .get_or_default::<SettledGraphics>()
        .0
        .insert(base.to_owned(), files.clone());
    files
}

/// A features op is about to write its journal, and then the store's
/// files: the graphics files of every folder that has them now are kept as
/// settled, if they are not kept already, so that nothing the op writes is
/// taken for settled before it is. The public arenas' folder is among them
/// when it has files even if no public arena runs, since one can be made
/// while the op is under way.
pub fn hold_graphics(zone: &mut Zone) {
    for (base, paths) in crate::modules::features::ops::graphics_by_base(zone) {
        let held = zone
            .res
            .get::<SettledGraphics>()
            .is_some_and(|s| s.0.contains_key(&base));
        if !held {
            let files = read_graphics(zone, paths);
            zone.res
                .get_or_default::<SettledGraphics>()
                .0
                .insert(base, files);
        }
    }
}

/// The features module is unloading: the settled graphics files are
/// dropped. A zone without the features module builds none, so an arena
/// that loads its level files from then on serves none, as it did before
/// live swap; an arena already running keeps the files it loaded until it
/// next loads its level files, as it did then too.
pub fn forget_graphics(zone: &mut Zone) {
    zone.res.remove::<SettledGraphics>();
}

/// The features module's change to graphics files can no longer be rolled
/// back, or journal recovery at start has finished: the graphics files of
/// every arena folder are taken from disk again as settled, and each running
/// arena whose files changed reads its level files again, for players who
/// enter it from then on and for live swaps.
pub fn settle_graphics(zone: &mut Zone) {
    let mut bases: Vec<String> = zone
        .res
        .get::<SettledGraphics>()
        .map(|s| s.0.keys().cloned().collect())
        .unwrap_or_default();
    bases.extend(zone.arenas.iter().map(|a| a.basename.clone()));
    bases.sort();
    bases.dedup();
    // one plan for every folder
    let mut planned = crate::modules::features::ops::graphics_by_base(zone);
    let mut changed = Vec::new();
    for base in bases {
        let files = read_graphics(zone, planned.remove(&base).unwrap_or_default());
        let s = zone.res.get_or_default::<SettledGraphics>();
        if s.0.get(&base) != Some(&files) {
            s.0.insert(base.clone(), files);
            changed.push(base);
        }
    }
    let arenas: Vec<ArenaId> = zone
        .arenas
        .iter()
        .filter(|a| changed.contains(&a.basename))
        .filter(|a| a.ext.get::<ArenaDownloads>().is_some())
        .map(|a| a.id)
        .collect();
    for id in arenas {
        load_arena(zone, id);
    }
}

struct News {
    path: PathBuf,
    modified: Option<std::time::SystemTime>,
    packet: Option<Arc<[u8]>>,
}

fn zlib(data: &[u8]) -> Vec<u8> {
    let mut e = ZlibEncoder::new(
        Vec::with_capacity(data.len() / 2 + 64),
        Compression::default(),
    );
    // writing to a Vec can't fail
    let _ = e.write_all(data);
    e.finish().unwrap_or_default()
}

fn packet(kind: u8, name: &str, body: &[u8]) -> Arc<[u8]> {
    let mut p = Vec::with_capacity(17 + body.len());
    p.push(kind);
    let mut n = to_latin1(name);
    n.resize(16, 0);
    p.extend_from_slice(&n);
    p.extend_from_slice(body);
    p.into()
}

/// Loads a map (`compress`) or LVZ file into a download.
pub fn load_download(
    src: &dyn ConfSource,
    path: &std::path::Path,
    compress: bool,
    optional: bool,
) -> Option<Download> {
    let data = src.read(path)?;
    Some(download_from(path, data, compress, optional))
}

/// Makes a download of `data`, the file at `path`: compressed for a map.
fn download_from(
    path: &std::path::Path,
    data: Vec<u8>,
    compress: bool,
    optional: bool,
) -> Download {
    // ASSS takes the basename by searching for the last '/' and nothing
    // else, so a path written with backslashes is never split and the whole
    // string becomes the name. `Path::file_name` would also split on '\' on
    // Windows and not on Unix, which would make the name a client caches its
    // map under depend on the server's platform. The name is then cut to 19
    // characters, as ASSS's own 20-byte field does.
    let full = path.to_string_lossy();
    let base = full.rsplit_once('/').map_or(full.as_ref(), |(_, b)| b);
    let name: String = base.chars().take(19).collect();
    let checksum = oss_proto::checksum::crc32(&data);
    let body = if compress { zlib(&data) } else { data.clone() };
    let packet = packet(oss_proto::s2c::kind::MAP_DATA, &name, &body);
    if packet.len() > 256 * 1024 {
        tracing::warn!(target: "mapnewsdl", file = %path.display(), "compressed map/lvz is bigger than 256k");
    }
    Download {
        name,
        checksum,
        raw_len: data.len(),
        packet,
        optional,
    }
}

/// ASSS `GetMapFilename`: resolves `name` (or the arena's `General:Map`) on
/// the level search path (`.lvl`) or the LVZ search path (anything else).
pub fn map_path(zone: &Zone, arena: ArenaId, name: Option<&str>) -> Option<PathBuf> {
    let a = zone.arenas.get(arena)?;
    let name = name
        .map(str::to_owned)
        .or_else(|| a.cfg.get("General", "Map").map(str::to_owned));
    let is_lvl = name.as_deref().is_some_and(|n| n.ends_with(".lvl"));
    let mut repls = vec![('b', a.basename.as_str())];
    if let Some(n) = name.as_deref() {
        if !crate::config::search::is_valid_path(n) {
            return None;
        }
        repls.push(('m', n));
    }
    let path = if is_lvl {
        LVL_SEARCH_PATH
    } else {
        LVZ_SEARCH_PATH
    };
    zone.cfg.source().find(path, &repls)
}

/// The arena's LVZ files, resolved on the LVZ search path, each with whether
/// `General:LevelFiles` marked it optional with `+` (ASSS `mapdata.c`'s
/// `EnumLVZFiles`). Names that can't be found are logged and dropped. After
/// them come the graphics files the zone builds for the features running
/// there (zone-link 0.29.0), by the order the features were first installed
/// there, each required; all of them within [`MAX_LVZ_FILES`].
pub fn lvz_files(zone: &Zone, arena: ArenaId) -> Vec<(PathBuf, bool)> {
    let mut out = configured_lvz(zone, arena);
    let Some(a) = zone.arenas.get(arena) else {
        return out;
    };
    let settled = zone
        .res
        .get::<SettledGraphics>()
        .and_then(|s| s.0.get(&a.basename))
        .map(|files| files.iter().map(|f| f.path.clone()).collect());
    let gfx: Vec<PathBuf> = settled.unwrap_or_else(|| {
        // none settled while an op may still roll back (`settled_graphics`)
        if crate::modules::features::ops::op_under_way(zone) {
            Vec::new()
        } else {
            crate::modules::features::ops::graphics_files(zone, &a.name)
        }
    });
    for path in gfx {
        if out.len() >= MAX_LVZ_FILES {
            tracing::warn!(target: "mapnewsdl", arena = arena.0, file = %path.display(), "more than {MAX_LVZ_FILES} LVZ files: graphics file left out");
            continue;
        }
        out.push((path, false));
    }
    out
}

/// The arena's LVZ files from `General:LevelFiles`, resolved on the LVZ
/// search path, each with whether it is optional.
fn configured_lvz(zone: &Zone, arena: ArenaId) -> Vec<(PathBuf, bool)> {
    let lvzs = zone
        .arenas
        .get(arena)
        .and_then(|a| {
            a.cfg
                .get("General", "LevelFiles")
                .or_else(|| a.cfg.get("Misc", "LevelFiles"))
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    for item in lvzs
        .split([',', ':', ' '])
        .filter(|s| !s.is_empty())
        .take(MAX_LVZ_FILES)
    {
        let (optional, name) = match item.strip_prefix('+') {
            Some(n) => (true, n),
            None => (false, item),
        };
        match map_path(zone, arena, Some(name)) {
            Some(p) => out.push((p, optional)),
            None => {
                tracing::warn!(target: "mapnewsdl", arena = arena.0, file = name, "can't find LVZ file")
            }
        }
    }
    out
}

fn load_arena(zone: &mut Zone, arena: ArenaId) {
    let mut files = Vec::new();
    match map_path(zone, arena, None)
        .and_then(|p| load_download(zone.cfg.source(), &p, true, false))
    {
        Some(d) => files.push(d),
        None => {
            tracing::warn!(target: "mapnewsdl", arena = arena.0, "can't load level file, falling back to tinymap.lvl");
            files.push(Download {
                name: "tinymap.lvl".into(),
                checksum: EMERGENCY_CHECKSUM,
                raw_len: 4,
                packet: Arc::from(&EMERGENCY_MAP[..]),
                optional: false,
            });
        }
    }
    let configured = configured_lvz(zone, arena);
    let mut listed = configured.len();
    for (path, optional) in configured {
        match load_download(zone.cfg.source(), &path, false, optional) {
            Some(d) => files.push(d),
            None => {
                tracing::warn!(target: "mapnewsdl", arena = arena.0, file = %path.display(), "can't load LVZ file")
            }
        }
    }
    // the graphics files as settled, never as an op under way has them
    let base = zone
        .arenas
        .get(arena)
        .map(|a| a.basename.clone())
        .unwrap_or_default();
    let mut graphics = ArenaGraphics::default();
    for f in settled_graphics(zone, &base) {
        if listed >= MAX_LVZ_FILES {
            tracing::warn!(target: "mapnewsdl", arena = arena.0, file = %f.path.display(), "more than {MAX_LVZ_FILES} LVZ files: graphics file left out");
            continue;
        }
        listed += 1;
        files.push(download_from(&f.path, f.bytes.to_vec(), false, false));
        graphics.0.insert(
            f.name,
            ArenaFile {
                sha256: f.sha256,
                bytes: f.bytes,
            },
        );
    }
    if let Some(a) = zone.arenas.get_mut(arena) {
        a.ext.insert(ArenaDownloads(files));
        a.ext.insert(graphics);
    }
    super::level_swap::arena_files(zone, arena);
}

fn downloads(zone: &Zone, arena: ArenaId) -> Option<&ArenaDownloads> {
    zone.arenas.get(arena)?.ext.get::<ArenaDownloads>()
}

/// ASSS `get_map`: the `n`th file among those this client may see.
fn nth(d: &ArenaDownloads, n: usize, want_optional: bool) -> Option<&Download> {
    d.0.iter().filter(|f| !f.optional || want_optional).nth(n)
}

/// The map module's [`MapFilename`] implementation.
pub struct MapNews;

impl MapFilename for MapNews {
    fn send_map_filename(&self, zone: &mut Zone, player: PlayerId) {
        let Some(p) = zone.players.get(player) else {
            return;
        };
        let Some(arena) = p.arena else { return };
        let (cont, want_all) = (p.kind == ClientKind::Continuum, p.want_all_lvz);
        let Some(d) = downloads(zone, arena) else {
            tracing::warn!(target: "mapnewsdl", arena = arena.0, "missing map data");
            return;
        };
        let pkt = if cont || want_all {
            MapFilenamePacket::Files(
                d.0.iter()
                    .filter(|f| !f.optional || want_all)
                    .map(|f| MapFile {
                        name: FixedStr::new(&to_latin1(&f.name)),
                        checksum: f.checksum,
                        size: f.packet.len() as u32,
                    })
                    .collect(),
            )
        } else {
            let Some(m) = d.0.first() else { return };
            MapFilenamePacket::Single {
                name: FixedStr::new(&to_latin1(&m.name)),
                checksum: m.checksum,
            }
        };
        let mut buf = Vec::with_capacity(64);
        pkt.encode(&mut buf);
        zone.send(player, &buf, SendFlags::RELIABLE);
        // the graphics files are listed only with all the level files
        if cont || want_all {
            super::level_swap::taken(zone, player, arena);
        }
    }
}

fn on_map_request(zone: &mut Zone, pid: PlayerId, pkt: &[u8]) {
    if pkt.len() != 1 && pkt.len() != 3 {
        tracing::warn!(target: "mapnewsdl", pid = pid.0, len = pkt.len(), "bad map/LVZ request length");
        return;
    }
    let Some(p) = zone.players.get(pid) else {
        return;
    };
    let Some(arena) = p.arena else {
        tracing::warn!(target: "mapnewsdl", pid = pid.0, "map request before entering arena");
        return;
    };
    let (want, standard, ship, freq) = (
        p.want_all_lvz,
        matches!(p.kind, ClientKind::Vie | ClientKind::Continuum),
        p.ship,
        p.freq,
    );
    let n = if pkt.len() == 3 {
        usize::from(u16::from_le_bytes([pkt[1], pkt[2]]))
    } else {
        0
    };
    let Some(data) = downloads(zone, arena)
        .and_then(|d| nth(d, n, want))
        .map(|d| d.packet.clone())
    else {
        tracing::warn!(target: "mapnewsdl", pid = pid.0, n, "can't find lvl/lvz");
        return;
    };
    tracing::debug!(target: "mapnewsdl", pid = pid.0, n, bytes = data.len(), "sending map/lvz");
    zone.send_sized(pid, data);
    // too late to place the player directly: put them in spec the normal way
    let spec = zone.arenas.get(arena).map_or(8025, spec_freq);
    if standard && (ship != Ship::SPEC || freq != spec) {
        super::game::set_ship_and_freq(zone, pid, Ship::SPEC, spec);
    }
}

/// The S2C `0x10` packet for a news file: the type byte, then sixteen zero
/// bytes where a map download carries its name, then the compressed file.
/// ASSS writes nothing into that field and the buffer is zeroed, so a
/// client reading it sees an empty name.
pub fn news_packet(data: &[u8]) -> Arc<[u8]> {
    packet(oss_proto::s2c::kind::INCOMING_FILE, "", &zlib(data))
}

fn refresh_news(zone: &mut Zone) {
    let Some((path, last, have)) = zone
        .res
        .get::<News>()
        .map(|n| (n.path.clone(), n.modified, n.packet.is_some()))
    else {
        return;
    };
    let src = zone.cfg.source();
    let modified = src.modified(&path);
    if have && modified.is_some() && modified == last {
        return;
    }
    let raw = src.read(&path);
    let Some(news) = zone.res.get_mut::<News>() else {
        return;
    };
    let Some(raw) = raw else {
        if news.packet.take().is_some() || news.modified.is_none() {
            tracing::warn!(target: "mapnewsdl", file = %path.display(), "news file not found");
        }
        news.modified = Some(std::time::UNIX_EPOCH);
        zone.res.insert(NewsChecksum(0));
        return;
    };
    news.modified = modified;
    news.packet = Some(news_packet(&raw));
    zone.res
        .insert(NewsChecksum(oss_proto::checksum::crc32(&raw)));
    tracing::debug!(target: "mapnewsdl", "news file reread");
}

fn on_news_request(zone: &mut Zone, pid: PlayerId, pkt: &[u8]) {
    if pkt.len() != 1 {
        tracing::warn!(target: "mapnewsdl", pid = pid.0, len = pkt.len(), "bad news request length");
        return;
    }
    match zone.res.get::<News>().and_then(|n| n.packet.clone()) {
        Some(p) => zone.send_sized(pid, p),
        None => tracing::warn!(target: "mapnewsdl", "news request, but there is no news file"),
    }
}

/// The `mapnewsdl` module.
pub struct MapNewsDlModule;

impl Module for MapNewsDlModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.reg
            .provide::<dyn MapFilename>(me, Scope::Global, Arc::new(MapNews));
        zone.on_packet(me, c2s::kind::MAP_REQUEST, on_map_request);
        zone.on_packet(me, c2s::kind::NEWS_REQUEST, on_news_request);
        zone.on::<ArenaAction>(me, Scope::Global, |z, ev| match ev.action {
            ArenaActionKind::Create => {
                hold(z, ev.arena);
                load_arena(z, ev.arena);
                unhold(z, ev.arena);
            }
            ArenaActionKind::Destroy => {
                if let Some(a) = z.arenas.get_mut(ev.arena) {
                    a.ext.remove::<ArenaDownloads>();
                    a.ext.remove::<ArenaGraphics>();
                }
            }
            _ => {}
        });
        {
            let name = zone
                .cfg
                .global()
                .get("General", "NewsFile")
                .unwrap_or("news.txt")
                .to_owned();
            zone.res.insert(News {
                path: PathBuf::from(name),
                modified: None,
                packet: None,
            });
            refresh_news(zone);
            // ASSS: checked 0.5 s after load, then every
            // General:NewsRefreshMinutes (0 = only that once)
            let minutes = zone
                .cfg
                .global()
                .get_int("General", "NewsRefreshMinutes", 5);
            let every = u64::try_from(minutes).unwrap_or(0) * 60 * 100;
            zone.set_timer(me, 50, every, move |z| {
                refresh_news(z);
                every > 0
            });
        }
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        zone.res.remove::<News>();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emergency_map_inflates_to_an_empty_level() {
        use std::io::Read;
        let mut out = Vec::new();
        let mut d = flate2::read::ZlibDecoder::new(&EMERGENCY_MAP[17..]);
        d.read_to_end(&mut out).expect("inflate");
        assert_eq!(out.len(), 4);
        assert_eq!(oss_proto::checksum::crc32(&out), EMERGENCY_CHECKSUM);
    }

    #[test]
    fn optional_files_are_skipped_unless_wanted() {
        let f = |name: &str, optional| Download {
            name: name.into(),
            checksum: 0,
            raw_len: 0,
            packet: Arc::from(&[0u8][..]),
            optional,
        };
        let d = ArenaDownloads(vec![f("map", false), f("opt", true), f("req", false)]);
        assert_eq!(nth(&d, 1, false).map(|f| f.name.as_str()), Some("req"));
        assert_eq!(nth(&d, 1, true).map(|f| f.name.as_str()), Some("opt"));
        assert!(nth(&d, 3, true).is_none());
    }
}
