//! Owner writes on the running zone (zone-link 0.4.0): what an owned
//! arena's owner changed, kept in its own folder and laid over its
//! configuration.
//!
//! In `arenas/<name>/`:
//!
//! - `owner.json`: what the owner set (settings, map, pending map, files,
//!   pack), with each file's size and SHA-256;
//! - `owner.conf`: made from it, and included at the end of `arena.conf`
//!   (the zone adds the `#include` line once), so the owner's values win
//!   over the template's. It also names the map (`General:Map`), the level
//!   files (the arena's own, then the owner's) and the owner pack (after
//!   the arena's other optional packs);
//! - `owner/`: the owner's map and level files; `owner/pending/` a map
//!   waiting for the arena to empty;
//! - `scripts.json` (zone-link 0.27.0): the arena's owner scripts, their
//!   saved data and their log, written whole like `owner.json`; it is no
//!   part of the configuration, so writing it reloads nothing.
//! - `timers.json` (zone-link 0.32.0): the arena's owner timers, written
//!   whole in the same way, and likewise no part of the configuration.
//!
//! A write never touches `global.conf`. Its file is fetched, checked and
//! written to a staging file off the game thread; on the game thread the
//! staged file is renamed into place, then `owner.json` and `owner.conf`
//! are written whole (each to a temporary file, then renamed), and only
//! then is anything the write replaced removed.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ArenaOwn, World, write_durably};
use crate::config::search::{LVL_SEARCH_PATH, is_valid_path};
use crate::modules::zonelink::arenas::ArenaWorld;
use crate::modules::zonelink::scripts::Scripts;
use crate::modules::zonelink::timers::{self, Timer};
use crate::modules::zonelink::writes::{
    Change, Content, FileInfo, LevelFilesLine, OwnerWorld, PackInfo,
};
use crate::zone::Zone;

const STATE: &str = "owner.json";
const SCRIPTS: &str = "scripts.json";
const TIMERS: &str = "timers.json";
const CONF: &str = "owner.conf";
const INCLUDE: &str = "#include owner.conf";
/// The owner's files, in the arena's folder.
pub const FILES: &str = "owner";
const PENDING: &str = "owner/pending";

/// What the owner set, in `owner.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerState {
    /// (section as `OwnerSettings` writes it, key, value).
    #[serde(default)]
    pub settings: Vec<(String, String, String)>,
    #[serde(default)]
    pub map: Option<FileInfo>,
    #[serde(default)]
    pub pending_map: Option<FileInfo>,
    /// First-added order.
    #[serde(default)]
    pub files: Vec<FileInfo>,
    #[serde(default)]
    pub pack: Option<PackInfo>,
}

/// The base name the zone loads the arena `name` by: the name itself, or
/// for a public arena (a name of digits only, such as `0`) the public
/// arenas' `(public)`, as ASSS does.
pub fn base_of(name: &str) -> String {
    if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
        crate::arena::PUBLIC_BASENAME.to_owned()
    } else {
        name.to_owned()
    }
}

/// The arena's folder, `arenas/<base>/`, and its base name, when it has an
/// `arena.conf` of its own. A public arena's is always `(public)`'s, even
/// when an `arenas/1/arena.conf` exists: the zone loads every public arena
/// by that base name, so a write to `arenas/1/` would be read by nothing
/// (oss-server#583).
fn place(zone: &Zone, name: &str) -> Option<(PathBuf, String)> {
    let root = zone.dir.as_ref()?.root();
    let b = base_of(name);
    let dir = root.join("arenas").join(&b);
    (is_valid_path(&b) && dir.join("arena.conf").is_file()).then_some((dir, b))
}

/// The base name of the folder [`arena_dir`] finds for `name`: the name, or
/// for a public arena `(public)`. `None` when it has none.
pub fn folder_base(zone: &Zone, name: &str) -> Option<String> {
    place(zone, name).map(|(_, b)| b)
}

/// `arenas/<name>/`, for a name that passed the arena-name check; for a
/// public arena the public arenas' folder (zone-link 0.25.0).
pub fn arena_dir(zone: &Zone, name: &str) -> Option<PathBuf> {
    place(zone, name).map(|(d, _)| d)
}

/// The folder a write to the arena `name` stages its fetched file in
/// ([`stage`] makes it): the arena's own, or for a public arena with no
/// `arena.conf` yet the public arenas' folder, which gets its configuration
/// only when a write is put in place ([`write_dir`], from [`apply`]), so a
/// write refused after its fetch leaves none behind.
pub fn stage_dir(zone: &Zone, name: &str) -> Option<PathBuf> {
    if let Some((d, _)) = place(zone, name) {
        return Some(d);
    }
    let base = base_of(name);
    if base != crate::arena::PUBLIC_BASENAME {
        return None;
    }
    Some(zone.dir.as_ref()?.root().join("arenas").join(base))
}

/// The folder a write to the arena `name` lands in. A public arena whose
/// folder has no `arena.conf` yet loads the configuration the search path
/// finds for it instead (the default arena's, usually); it gets one of its
/// own here that includes that one, so the public arenas read the same
/// settings as before, then the write's.
pub fn write_dir(zone: &mut Zone, name: &str) -> Option<PathBuf> {
    if let Some((d, _)) = place(zone, name) {
        return Some(d);
    }
    let base = base_of(name);
    if base != crate::arena::PUBLIC_BASENAME {
        return None;
    }
    let root = zone.dir.as_ref()?.root().to_path_buf();
    let repls = [('n', "arena.conf"), ('b', base.as_str())];
    let from = crate::config::search::find_on_path(
        crate::config::search::CONFIG_SEARCH_PATH,
        &repls,
        |rel| root.join(rel).is_file(),
    )?;
    let dir = root.join("arenas").join(&base);
    // an `arena.conf` at the zone's root would include itself
    if from == "arena.conf" {
        return None;
    }
    let text = format!(
        "; Made by arenaown for the public arenas: the configuration they\n; loaded until staff changed them, then what staff set.\n#include {from}\n"
    );
    std::fs::create_dir_all(&dir).ok()?;
    write_durably(&dir.join("arena.conf"), text.as_bytes()).ok()?;
    // the zone looks the public arenas' configuration up again, and finds
    // this one; running public arenas move to it once it is written
    zone.cfg.forget_resolved(&base);
    Some(dir)
}

/// The arena's configuration, read now; a public arena with no folder of
/// its own reads what the search path finds for it, without keeping that
/// lookup, so a folder made later is found.
fn arena_cfg(
    zone: &mut Zone,
    base: &str,
    own: bool,
) -> Option<std::sync::Arc<crate::config::ConfigFile>> {
    if own {
        zone.cfg.open_arena(base).ok()
    } else {
        crate::config::ConfigFile::load(zone.cfg.source(), Some(base), "arena.conf")
            .map(std::sync::Arc::new)
    }
}

/// What the owner of `name` set; nothing when the file is missing or
/// damaged (a damaged one is logged).
pub fn load(dir: &Path) -> OwnerState {
    match std::fs::read(dir.join(STATE)) {
        Err(_) => OwnerState::default(),
        Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
            tracing::error!(target: "arenaown", file = %dir.join(STATE).display(), "the owner's changes are damaged and left out: {e}");
            OwnerState::default()
        }),
    }
}

/// The arena's owner scripts, their data and log; none when the file is
/// missing, or damaged (that is logged, and the next script write moves it
/// aside before replacing it). Any other error reading it is an error, so
/// a write never replaces scripts it couldn't read.
pub fn load_scripts(dir: &Path) -> Result<Scripts, String> {
    match std::fs::read(dir.join(SCRIPTS)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Scripts::default()),
        Err(e) => Err(e.to_string()),
        Ok(b) => Ok(serde_json::from_slice(&b).unwrap_or_else(|e| {
            tracing::error!(target: "arenaown", file = %dir.join(SCRIPTS).display(), "the arena's owner scripts are damaged and left out: {e}");
            Scripts::default()
        })),
    }
}

/// The arena's owner timers; none when the file is missing. One that is
/// damaged, or holds a timer that breaks the rules (edited by hand, say),
/// is logged and read as none, so the zone never runs it; any other error
/// reading it is an error, so a write never replaces timers it couldn't
/// read.
pub fn load_timers(dir: &Path) -> Result<Vec<Timer>, String> {
    let file = dir.join(TIMERS);
    match std::fs::read(&file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
        Ok(b) => match serde_json::from_slice::<Vec<Timer>>(&b) {
            Ok(t) if timers::valid(&t) => Ok(t),
            Ok(_) => {
                tracing::error!(target: "arenaown", file = %file.display(), "the arena's owner timers break the rules of timers and are left out");
                Ok(Vec::new())
            }
            Err(e) => {
                tracing::error!(target: "arenaown", file = %file.display(), "the arena's owner timers are damaged and left out: {e}");
                Ok(Vec::new())
            }
        },
    }
}

/// The owner timers of the arena `name`, from its folder.
pub fn timers_of(zone: &Zone, name: &str) -> Result<Vec<Timer>, String> {
    match arena_dir(zone, name) {
        Some(d) => load_timers(&d),
        None => Ok(Vec::new()),
    }
}

fn save_timers(zone: &mut Zone, name: &str, t: &[Timer]) -> Result<(), String> {
    let dir = write_dir(zone, name).ok_or("the arena has no folder")?;
    let json = serde_json::to_vec_pretty(t).map_err(|e| e.to_string())?;
    write_durably(&dir.join(TIMERS), &json).map_err(|e| e.to_string())
}

/// The owner scripts of the arena `name`, from its folder, with what its
/// running scripts wrote since the zone last kept it
/// ([`crate::lua::host::flush_owner_scripts`]).
pub fn scripts_of(zone: &Zone, name: &str) -> Result<Scripts, String> {
    match arena_dir(zone, name) {
        Some(d) => {
            crate::lua::host::flush_owner_scripts(zone, &d)
                .map_err(|e| format!("the arena's running scripts couldn't be kept first: {e}"))?;
            load_scripts(&d)
        }
        None => Ok(Scripts::default()),
    }
}

/// The owner scripts of the arena `name` for an op that only reads them:
/// as the zone holds them while they run, newer than their file by what
/// the running scripts wrote since, or else from the file. Nothing is
/// written, or waited for, on the game thread.
pub fn scripts_to_read(zone: &Zone, name: &str) -> Result<Scripts, String> {
    match arena_dir(zone, name) {
        Some(d) => match crate::lua::host::owner_scripts_held(zone, &d) {
            Some(s) => Ok(s),
            None => load_scripts(&d),
        },
        None => Ok(Scripts::default()),
    }
}

/// Writes the arena's owner scripts whole, in the folder a write to it
/// lands in ([`write_scripts_in`]), through the zone's one writer of
/// scripts files, so it never meets a write of the running scripts' log
/// and data under way ([`crate::lua::owner::write_now`]); the zone's
/// running scripts then follow what was written
/// ([`crate::lua::host::owner_scripts_written`]).
fn save_scripts(zone: &mut Zone, name: &str, s: &Scripts) -> Result<(), String> {
    let dir = write_dir(zone, name).ok_or("the arena has no folder")?;
    crate::lua::owner::write_now(&dir, Some(s.clone()))?;
    crate::lua::host::owner_scripts_written(zone, &dir, s);
    Ok(())
}

/// Writes owner scripts whole to `dir`'s `scripts.json`. A file there that
/// doesn't parse is first moved aside, to `scripts.json.damaged` (or
/// `.damaged.2` and on), so the write never loses it.
pub fn write_scripts_in(dir: &Path, s: &Scripts) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?;
    move_damaged_aside(dir)?;
    write_durably(&dir.join(SCRIPTS), &json).map_err(|e| e.to_string())
}

/// The name a damaged `scripts.json` is moved to: `scripts.json.damaged`,
/// or with `.2`, `.3` and so on after it when that is taken, so an earlier
/// one is kept. An error checking a name is an error, never a free name.
fn damaged_name(dir: &Path) -> Result<PathBuf, String> {
    let first = dir.join(format!("{SCRIPTS}.damaged"));
    for p in
        std::iter::once(first).chain((2u32..).map(|n| dir.join(format!("{SCRIPTS}.damaged.{n}"))))
    {
        match p.try_exists() {
            Ok(false) => return Ok(p),
            Ok(true) => {}
            Err(e) => return Err(format!("{}: {e}", p.display())),
        }
    }
    Err("no free name for the damaged owner scripts".into())
}

/// Moves `dir`'s `scripts.json` aside when it is there and doesn't parse
/// (oss-server#526), and logs where it went, so an operator can repair it
/// and put it back. "Doesn't parse" is as [`load_scripts`] reads it: `{}`,
/// or an object of only unknown fields, parses as no scripts and is
/// replaced as before. A missing file needs nothing; any other error
/// reading it, or moving it, refuses the write (oss-server#536), so a file
/// [`load_scripts`] read as damaged is never replaced unkept because a
/// second read failed.
fn move_damaged_aside(dir: &Path) -> Result<(), String> {
    let file = dir.join(SCRIPTS);
    let bytes = match std::fs::read(&file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(format!(
                "the arena's owner scripts couldn't be read again before this write: {e}"
            ));
        }
    };
    let Err(e) = serde_json::from_slice::<Scripts>(&bytes) else {
        return Ok(());
    };
    let aside = damaged_name(dir).map_err(|why| {
        format!("the arena's damaged owner scripts couldn't be moved aside: {why}")
    })?;
    rename_in(&file, &aside).map_err(|why| {
        format!(
            "the arena's damaged owner scripts couldn't be moved aside to {}: {why}",
            aside.display()
        )
    })?;
    tracing::error!(target: "arenaown", file = %file.display(), moved_to = %aside.display(), "the arena's owner scripts were damaged ({e}): moved aside before this write replaced them");
    Ok(())
}

/// `transfer_arena`'s part (zone-link 0.27.0): every owner script of the
/// arena disabled, their data kept. An error (logged) refuses the transfer.
pub fn disable_scripts(zone: &mut Zone, name: &str) -> Result<(), String> {
    let r = scripts_of(zone, name).and_then(|mut s| {
        if !s.scripts.iter().any(|x| x.enabled) {
            return Ok(());
        }
        for x in &mut s.scripts {
            x.enabled = false;
        }
        save_scripts(zone, name, &s)
    });
    if let Err(e) = &r {
        tracing::error!(target: "arenaown", arena = %name, "can't disable the arena's owner scripts: {e}");
    }
    r
}

/// The zone's pack folder.
pub fn pack_dir(zone: &Zone) -> Option<PathBuf> {
    let root = zone.dir.as_ref()?.root().to_path_buf();
    let d = zone
        .cfg
        .global()
        .get("Packs", "Directory")
        .unwrap_or(crate::modules::extension::DEFAULT_PACK_DIR)
        .to_owned();
    Some(root.join(d))
}

/// The level-file setting the arena reads, and its entries.
fn level_files(cfg: &crate::config::ConfigFile) -> (&'static str, Vec<String>) {
    let (section, list) = match cfg.get("General", "LevelFiles") {
        Some(l) => ("General", l),
        None => ("Misc", cfg.get("Misc", "LevelFiles").unwrap_or("")),
    };
    (
        section,
        list.split([',', ':', ' '])
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// The line the arena's owner files are written on: its level-file
/// setting's section and the arena's own entries.
fn level_files_line(cfg: &crate::config::ConfigFile) -> LevelFilesLine {
    let (section, entries) = level_files(cfg);
    let mut others: Vec<String> = entries.into_iter().filter(|e| !is_owners(e)).collect();
    // a line written before the check and cut where it was read can end in
    // the start of an owner entry (`ow`, `owner`): not one of the arena's own
    let dir = format!("{FILES}/");
    if others
        .last()
        .is_some_and(|e| dir.starts_with(e.strip_prefix('+').unwrap_or(e)))
    {
        others.pop();
    }
    LevelFilesLine {
        section: section.to_owned(),
        others,
        dir: FILES.to_owned(),
    }
}

fn is_owners(entry: &str) -> bool {
    entry
        .strip_prefix('+')
        .unwrap_or(entry)
        .starts_with("owner/")
}

/// The arena's `[Packs]` entries as (field, id, version).
fn packs(cfg: &crate::config::ConfigFile) -> Result<Vec<(bool, String, String)>, String> {
    let s = crate::modules::extension::parse_packs_setting(
        cfg.get("Packs", "Required").unwrap_or(""),
        cfg.get("Packs", "Optional").unwrap_or(""),
    )
    .map_err(|e| e.message)?;
    Ok(s.required
        .into_iter()
        .map(|r| (true, r.pack_id, r.version))
        .chain(
            s.optional
                .into_iter()
                .map(|r| (false, r.pack_id, r.version)),
        )
        .collect())
}

/// The arena's settings in its configuration's order, (section, key,
/// value), as `arena_content` lists them (zone-link 0.27.0), and the
/// modules its locked settings count.
fn ordered_settings(
    zone: &Zone,
    base: &str,
    cfg: &crate::config::ConfigFile,
) -> (
    Vec<(String, String, String)>,
    crate::modules::zonelink::writes::LockModules,
) {
    let settings: Vec<(String, String, String)> = cfg
        .iter_in_order()
        .filter_map(|(k, v)| {
            let (s, k) = k.split_once(':')?;
            Some((s.to_owned(), k.to_owned(), v.to_owned()))
        })
        .collect();
    let lock = crate::lua::host::owner_settings_lock_modules(zone, base, &settings);
    (settings, lock)
}

/// What the arena's owner settings need of its content: its settings and
/// the modules its locked settings count, without reading its map or
/// files. `None` as [`content`].
pub fn settings_content(zone: &mut Zone, name: &str) -> Option<Content> {
    let (base, own) = match place(zone, name) {
        Some((_, base)) => (base, true),
        None if base_of(name) == crate::arena::PUBLIC_BASENAME => (base_of(name), false),
        None => return None,
    };
    let cfg = arena_cfg(zone, &base, own)?;
    let (settings, lock) = ordered_settings(zone, &base, &cfg);
    Some(Content {
        settings,
        lock_modules: Some(lock),
        ..Content::default()
    })
}

/// The arena's content as the owner writes see it.
pub fn content(zone: &mut Zone, name: &str) -> Option<Content> {
    let (st, base, own) = match place(zone, name) {
        Some((dir, base)) => (load(&dir), base, true),
        // a public arena without a folder of its own (zone-link 0.25.0)
        None if base_of(name) == crate::arena::PUBLIC_BASENAME => {
            (OwnerState::default(), base_of(name), false)
        }
        None => return None,
    };
    let cfg = arena_cfg(zone, &base, own)?;
    let name = base.as_str();
    let (settings, lock) = ordered_settings(zone, name, &cfg);
    let lock_modules = Some(lock);
    let map = st.map.clone().or_else(|| {
        let m = cfg.get("General", "Map")?.to_owned();
        if !is_valid_path(&m) {
            return None;
        }
        let p = zone
            .cfg
            .source()
            .find(LVL_SEARCH_PATH, &[('b', name), ('m', m.as_str())])?;
        let size = std::fs::metadata(&p).ok()?.len();
        if size > crate::modules::zonelink::ops::MAX_MAP {
            return None;
        }
        let data = zone.cfg.source().read(&p)?;
        let shown = p.file_name()?.to_string_lossy().into_owned();
        Some(FileInfo::of(&shown, &data))
    });
    let level_files_line = level_files_line(&cfg);
    let level_files = level_files_line
        .others
        .iter()
        .map(|e| {
            let e = e.strip_prefix('+').unwrap_or(e).to_owned();
            Path::new(&e)
                .file_name()
                .map_or(e.clone(), |n| n.to_string_lossy().into_owned())
        })
        .collect();
    let owner_pack = st.pack.clone();
    let packs = packs(&cfg)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, id, v)| {
            owner_pack
                .as_ref()
                .is_none_or(|p| !(p.id == *id && p.version == *v))
        })
        .map(|(_, id, _)| id)
        .collect();
    Some(Content {
        settings,
        map,
        pending_map: st.pending_map.clone(),
        level_files,
        level_files_line,
        owner_files: st.files.clone(),
        packs,
        owner_pack,
        lock_modules,
    })
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('=', "\\=")
}

/// `owner.conf`'s text for `st`, over the arena's configuration `cfg`
/// (which may already include an older `owner.conf`).
fn conf_text(st: &OwnerState, cfg: &crate::config::ConfigFile, old: &OwnerState) -> String {
    let mut out = String::from(
        "; Made by arenaown from owner.json: what the arena's owner set.\n; Edits here are lost at the next owner write.\n",
    );
    let line = |out: &mut String, s: &str, k: &str, v: &str| {
        out.push_str(&format!("{} = {}\n", esc(&format!("{s}:{k}")), esc(v)));
    };
    for (s, k, v) in &st.settings {
        // every write checks this; a value kept from before it was checked
        // is left out rather than let it add or swallow lines
        if !crate::modules::zonelink::writes::owner_conf_line_fits(s, k, v) {
            tracing::warn!(
                "owner.conf: the owner's value for {s}:{k} would not read back as one setting: left out"
            );
            continue;
        }
        line(&mut out, s, k, v);
    }
    if let Some(m) = &st.map {
        line(&mut out, "General", "Map", &format!("{FILES}/{}", m.name));
    }
    let (section, entries) = level_files(cfg);
    if !st.files.is_empty() || entries.iter().any(|e| is_owners(e)) {
        // every add checks the line; a file that doesn't fit now (kept from
        // before the check, or the arena's own list grew) is left out and
        // the rest still go in while they fit, rather than let the line be
        // cut where it is read
        let lf = level_files_line(cfg);
        let mut names: Vec<&str> = Vec::new();
        for f in &st.files {
            names.push(&f.name);
            if !lf.fits(names.iter().copied()) {
                names.pop();
                tracing::warn!(
                    "owner.conf: the owner file {} would not fit on the arena's level-file line: left out",
                    f.name
                );
            }
        }
        line(&mut out, section, "LevelFiles", &lf.value(names));
    }
    if st.pack.is_some() || old.pack.is_some() {
        let optional: Vec<String> = packs(cfg)
            .unwrap_or_default()
            .into_iter()
            .filter(|(req, id, v)| {
                !*req
                    && old
                        .pack
                        .as_ref()
                        .is_none_or(|p| !(p.id == *id && p.version == *v))
            })
            .map(|(_, id, v)| format!("{id} {v}"))
            .chain(st.pack.iter().map(|p| format!("{} {}", p.id, p.version)))
            .collect();
        line(&mut out, "Packs", "Optional", &optional.join(", "));
    }
    out
}

/// Adds `#include owner.conf` at the end of `arena.conf`, once.
fn include(dir: &Path) -> std::io::Result<()> {
    let p = dir.join("arena.conf");
    let text = std::fs::read(&p)?;
    if text
        .split(|&b| b == b'\n')
        .any(|l| l.trim_ascii() == INCLUDE.as_bytes())
    {
        return Ok(());
    }
    let mut new = text;
    if !new.is_empty() && !new.ends_with(b"\n") {
        new.push(b'\n');
    }
    new.extend_from_slice(INCLUDE.as_bytes());
    new.push(b'\n');
    write_durably(&p, &new)
}

static STAGED: AtomicU64 = AtomicU64::new(0);

/// Writes a fetched, checked file to a staging file in the arena's owner
/// folder, durably. Runs off the game thread.
pub fn stage(dir: &Path, data: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write;
    let folder = dir.join(FILES);
    std::fs::create_dir_all(&folder)?;
    let n = STAGED.fetch_add(1, Ordering::Relaxed);
    let p = folder.join(format!(".staged-{}-{n}", std::process::id()));
    let mut f = std::fs::File::create(&p)?;
    f.write_all(data)?;
    f.sync_all()?;
    Ok(p)
}

/// Removes staging files a write left when the zone stopped in its middle.
pub fn clear_staged(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir.join(FILES)) else {
        return;
    };
    for e in rd.flatten() {
        if e.file_name().to_string_lossy().starts_with(".staged-") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// The archive's SHA-256 if the zone serves a file of that name.
pub fn served(zone: &Zone, archive: &str) -> Option<String> {
    let p = pack_dir(zone)?.join(archive);
    let data = std::fs::read(p).ok()?;
    Some(crate::modules::pack_archive::hex(
        &crate::modules::pack_archive::sha256(&data),
    ))
}

fn rename_in(from: &Path, to: &Path) -> Result<(), String> {
    if let Some(d) = to.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    std::fs::rename(from, to).map_err(|e| e.to_string())?;
    if let Some(d) = to.parent() {
        crate::modules::features::store::sync_dir(d).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Puts a checked change in place for the arena `name`.
pub fn apply(
    zone: &mut Zone,
    name: &str,
    change: &Change,
    staged: Option<&Path>,
) -> Result<(), String> {
    if let Change::Scripts(s) = change {
        return save_scripts(zone, name, s);
    }
    if let Change::Timers(t) = change {
        return save_timers(zone, name, t);
    }
    let dir = write_dir(zone, name).ok_or("the arena has no folder")?;
    let base = place(zone, name).map_or_else(|| base_of(name), |(_, b)| b);
    let name = base.as_str();
    let old = load(&dir);
    let mut st = old.clone();
    let mut drop_after: Vec<PathBuf> = Vec::new();
    let take =
        |to: &Path| -> Result<(), String> { rename_in(staged.ok_or("nothing was staged")?, to) };
    match change {
        Change::Settings(list) => {
            for (section, key, value) in list {
                let at = st.settings.iter().position(|(s, k, _)| {
                    s.eq_ignore_ascii_case(section) && k.eq_ignore_ascii_case(key)
                });
                match (at, value) {
                    (Some(n), Some(v)) => {
                        st.settings[n] = (section.clone(), key.clone(), v.clone());
                    }
                    (None, Some(v)) => st.settings.push((section.clone(), key.clone(), v.clone())),
                    (Some(n), None) => {
                        st.settings.remove(n);
                    }
                    (None, None) => {}
                }
            }
        }
        Change::Map { info, pending, .. } => {
            let file = &info.name;
            let info = info.clone();
            if let Some(p) = &st.pending_map {
                drop_after.push(dir.join(PENDING).join(&p.name));
            }
            if *pending {
                take(&dir.join(PENDING).join(file))?;
                drop_after.retain(|p| !p.ends_with(file.as_str()));
                st.pending_map = Some(info);
            } else {
                take(&dir.join(FILES).join(file))?;
                if let Some(m) = &st.map
                    && m.name != *file
                {
                    drop_after.push(dir.join(FILES).join(&m.name));
                }
                st.map = Some(info);
                st.pending_map = None;
            }
        }
        Change::AddFile { info, .. } => {
            let file = &info.name;
            take(&dir.join(FILES).join(file))?;
            let info = info.clone();
            match st.files.iter_mut().find(|f| f.name == *file) {
                Some(f) => *f = info,
                None => st.files.push(info),
            }
        }
        Change::RemoveFile { name: file } => {
            st.files.retain(|f| f.name != *file);
            drop_after.push(dir.join(FILES).join(file));
        }
        // written above, without the configuration
        Change::Scripts(_) | Change::Timers(_) => {}
        Change::Pack(None) => st.pack = None,
        Change::Pack(Some((p, _))) => {
            let to = pack_dir(zone)
                .ok_or("the zone has no folder")?
                .join(p.archive());
            if to.exists() {
                // the same archive (checked at its turn): keep the served one
                if let Some(s) = staged {
                    let _ = std::fs::remove_file(s);
                }
            } else {
                take(&to)?;
            }
            st.pack = Some(p.clone());
        }
    }
    write_state(zone, name, &dir, &st, &old)?;
    for p in drop_after {
        let _ = std::fs::remove_file(p);
    }
    Ok(())
}

/// The keys the owner of the arena `name` set in `section` (compared
/// without regard to ASCII case), in the order they set them; none when the
/// arena has no folder.
pub fn section_keys(zone: &Zone, name: &str, section: &str) -> Vec<String> {
    let Some((dir, _)) = place(zone, name) else {
        return Vec::new();
    };
    load(&dir)
        .settings
        .into_iter()
        .filter(|(s, _, _)| s.eq_ignore_ascii_case(section))
        .map(|(_, k, _)| k)
        .collect()
}

/// Files to write: each path with its new bytes.
pub type FileWrites = Vec<(PathBuf, Vec<u8>)>;

/// What the owner of the arena `name` set in `section` (compared without
/// regard to ASCII case), taken out: the new bytes of `owner.json` and
/// `owner.conf`, for the caller to write in its own transaction, and the
/// keys taken out. `None` when the arena has no folder or its owner set
/// nothing in the section.
///
/// zone-link 0.27.0, Applying: an op that adds a module to an arena clears
/// the module's section first, the owner's values with the rest of the
/// arena's own configuration, so the module only reads what its installer
/// wrote.
pub fn without_section(
    zone: &mut Zone,
    name: &str,
    section: &str,
) -> Result<Option<(FileWrites, Vec<String>)>, String> {
    let Some((dir, base)) = place(zone, name) else {
        return Ok(None);
    };
    let old = load(&dir);
    let (gone, kept): (Vec<_>, Vec<_>) = old
        .settings
        .iter()
        .cloned()
        .partition(|(s, _, _)| s.eq_ignore_ascii_case(section));
    if gone.is_empty() {
        return Ok(None);
    }
    let st = OwnerState {
        settings: kept,
        ..old.clone()
    };
    let cfg = zone.cfg.open_arena(&base).map_err(|e| e.to_string())?;
    let text = conf_text(&st, &cfg, &old);
    let json = serde_json::to_vec_pretty(&st).map_err(|e| e.to_string())?;
    let keys = gone.into_iter().map(|(_, k, _)| k).collect();
    Ok(Some((
        vec![
            (dir.join(STATE), json),
            (dir.join(CONF), crate::config::to_latin1(&text)),
        ],
        keys,
    )))
}

/// Writes `owner.json` and `owner.conf` for `st` and has the zone read the
/// arena's configuration again.
fn write_state(
    zone: &mut Zone,
    name: &str,
    dir: &Path,
    st: &OwnerState,
    old: &OwnerState,
) -> Result<(), String> {
    let cfg = zone.cfg.open_arena(name).map_err(|e| e.to_string())?;
    let text = conf_text(st, &cfg, old);
    let json = serde_json::to_vec_pretty(st).map_err(|e| e.to_string())?;
    write_durably(&dir.join(STATE), &json).map_err(|e| e.to_string())?;
    write_durably(&dir.join(CONF), &crate::config::to_latin1(&text)).map_err(|e| e.to_string())?;
    include(dir).map_err(|e| e.to_string())?;
    crate::modules::arenaman::reload_config(zone);
    // running arenas of this base name that still read another file (the
    // public arenas, before their folder had an `arena.conf` of their own)
    // read this one from now on
    let cfg = zone.cfg.open_arena(name).map_err(|e| e.to_string())?;
    let stale: Vec<(crate::arena::ArenaId, bool)> = zone
        .arenas
        .iter()
        .filter(|a| a.basename.eq_ignore_ascii_case(name) && !std::sync::Arc::ptr_eq(&a.cfg, &cfg))
        .map(|a| (a.id, a.status == crate::arena::ArenaStatus::Running))
        .collect();
    for (id, running) in stale {
        if let Some(a) = zone.arenas.get_mut(id) {
            a.cfg = cfg.clone();
        }
        if running {
            zone.fire(&crate::modules::arenaman::ArenaAction {
                arena: id,
                action: crate::modules::arenaman::ArenaActionKind::ConfChanged,
            });
        }
    }
    Ok(())
}

/// Whether a feature op under way holds the owner's files in `dir` in its
/// journal (it cleared the owner's values in a module's section,
/// zone-link 0.27.0): its rollback would put them back as they were, so
/// nothing else writes them until it is over.
fn files_held(zone: &Zone, dir: &Path) -> bool {
    [STATE, CONF]
        .iter()
        .any(|f| crate::modules::features::ops::journal_holds(zone, &dir.join(f)))
}

/// Puts a pending map in place once nobody is in the arena. Returns
/// whether one was. Not while a feature op holds the owner's files in its
/// journal, whose rollback would put them back: the next check puts it in
/// place.
pub fn apply_pending(zone: &mut Zone, name: &str) -> bool {
    let Some(dir) = arena_dir(zone, name) else {
        return false;
    };
    if files_held(zone, &dir) {
        return false;
    }
    let old = load(&dir);
    let Some(p) = old.pending_map.clone() else {
        return false;
    };
    let base = place(zone, name).map_or_else(|| base_of(name), |(_, b)| b);
    if (World {
        zone,
        bindings: &Default::default(),
    })
    .occupied(&base)
    {
        return false;
    }
    let mut st = old.clone();
    let from = dir.join(PENDING).join(&p.name);
    let to = dir.join(FILES).join(&p.name);
    if let Err(e) = rename_in(&from, &to) {
        tracing::error!(target: "arenaown", arena = %name, "can't put the pending map in place: {e}");
        return false;
    }
    if let Some(m) = &st.map
        && m.name != p.name
    {
        let _ = std::fs::remove_file(dir.join(FILES).join(&m.name));
    }
    st.map = Some(p);
    st.pending_map = None;
    match write_state(zone, &base, &dir, &st, &old) {
        Ok(()) => {
            tracing::info!(target: "arenaown", arena = %name, "the owner's new map is in place");
            true
        }
        Err(e) => {
            tracing::error!(target: "arenaown", arena = %name, "can't put the pending map in place: {e}");
            false
        }
    }
}

/// The arenas with a pending map.
pub fn pending(zone: &Zone) -> Vec<String> {
    let Some(s) = zone.res.get::<ArenaOwn>() else {
        return Vec::new();
    };
    s.pending.iter().cloned().collect()
}

/// The zone, as the owner writes see it.
pub(super) struct Live<'a> {
    pub(super) w: World<'a>,
    /// The fetched file, written to a staging file.
    pub(super) staged: Option<PathBuf>,
}

impl ArenaWorld for Live<'_> {
    fn binding(&mut self, id: &str) -> Option<String> {
        self.w.binding(id)
    }
    fn has_global_cap(&mut self, player: &str, cap: &str) -> bool {
        self.w.has_global_cap(player, cap)
    }
    fn has_arena_cap(&mut self, player: &str, arena: &str, cap: &str) -> bool {
        self.w.has_arena_cap(player, arena, cap)
    }
    fn arenas(&mut self) -> Vec<String> {
        self.w.arenas()
    }
    fn exists(&mut self, arena: &str) -> bool {
        self.w.exists(arena)
    }
    fn occupied(&mut self, arena: &str) -> bool {
        // the arenas that load this one's configuration: every public
        // arena, for a public arena's
        let base = place(self.w.zone, arena).map_or_else(|| base_of(arena), |(_, b)| b);
        self.w.occupied(&base)
    }
    fn knows(&mut self, name: &str) -> bool {
        self.w.knows(name)
    }
    fn now(&mut self) -> u64 {
        self.w.now()
    }
    fn begun(&mut self, arena: &str) -> Vec<u64> {
        self.w.begun(arena)
    }
    fn begin(&mut self, arena: &str, at: u64) {
        self.w.begin(arena, at);
    }
    fn arena_live(&mut self, arena: &str) -> bool {
        self.w.arena_live(arena)
    }
}

impl OwnerWorld for Live<'_> {
    fn content(&mut self, arena: &str) -> Option<Content> {
        content(self.w.zone, arena)
    }
    fn served_pack(&mut self, archive: &str) -> Option<String> {
        served(self.w.zone, archive)
    }
    fn settings_content(&mut self, arena: &str) -> Option<Content> {
        settings_content(self.w.zone, arena)
    }
    fn zone_pack_looks(&mut self, arena: &str) -> Vec<Value> {
        crate::modules::features::ops::arena_zone_packs(self.w.zone, arena)
    }
    fn features(&mut self, arena: &str) -> Vec<Value> {
        crate::modules::features::ops::owner_entries(self.w.zone, arena)
            .iter()
            .map(|(r, st)| crate::modules::zonelink::features::owner_entry(r, arena, st))
            .collect()
    }
    fn owner_files_held(&mut self, arena: &str) -> bool {
        arena_dir(self.w.zone, arena).is_some_and(|dir| files_held(self.w.zone, &dir))
    }
    fn owner_values(&mut self, arena: &str) -> Vec<(String, String, String)> {
        arena_dir(self.w.zone, arena)
            .map(|d| load(&d).settings)
            .unwrap_or_default()
    }
    fn scripts(&mut self, arena: &str) -> Result<Scripts, String> {
        scripts_of(self.w.zone, arena)
    }
    fn scripts_to_read(&mut self, arena: &str) -> Result<Scripts, String> {
        scripts_to_read(self.w.zone, arena)
    }
    fn runs_scripts(&mut self) -> bool {
        crate::lua::host::runs_owner_scripts(self.w.zone)
    }
    fn scripts_switched_off(&mut self, arena: &str) -> bool {
        crate::lua::host::owner_scripts_switched_off(self.w.zone, arena)
    }
    fn timers(&mut self, arena: &str) -> Result<Vec<Timer>, String> {
        timers_of(self.w.zone, arena)
    }
    fn apply(&mut self, arena: &str, change: &Change) -> Result<(), String> {
        let r = apply(self.w.zone, arena, change, self.staged.as_deref());
        if r.is_ok() {
            self.staged = None;
        }
        let pending = arena_dir(self.w.zone, arena).is_some_and(|d| load(&d).pending_map.is_some());
        if let Some(s) = self.w.zone.res.get_mut::<ArenaOwn>() {
            if pending {
                s.pending.insert(arena.to_owned());
            } else {
                s.pending.remove(arena);
            }
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh folder for one test, removed after it.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("owner-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).expect("mkdir");
            Dir(d)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_missing_or_sound_file_is_left_alone() {
        let d = Dir::new("sound");
        assert_eq!(move_damaged_aside(&d.0), Ok(()));
        std::fs::write(d.0.join(SCRIPTS), b"{}").expect("write");
        assert_eq!(move_damaged_aside(&d.0), Ok(()));
        assert_eq!(
            std::fs::read(d.0.join(SCRIPTS)).ok().as_deref(),
            Some(&b"{}"[..])
        );
        assert!(!d.0.join(format!("{SCRIPTS}.damaged")).exists());
    }

    // an unreadable file is a Unix permission
    #[cfg(unix)]
    #[test]
    fn a_file_that_cant_be_read_again_refuses_the_write() {
        use std::os::unix::fs::PermissionsExt;
        let d = Dir::new("unreadable");
        let file = d.0.join(SCRIPTS);
        std::fs::write(&file, b"{ not json").expect("write");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        let r = move_damaged_aside(&d.0);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let e = r.expect_err("a read error refuses the write");
        assert!(e.contains("couldn't be read again"), "{e}");
        assert_eq!(
            std::fs::read(&file).ok().as_deref(),
            Some(&b"{ not json"[..])
        );
    }

    #[test]
    fn a_cut_owner_entry_is_not_taken_for_one_of_the_arenas_own() {
        for tail in ["o", "owne", "owner", "+ow"] {
            let cfg = crate::config::ConfigFile::from_text(&format!(
                "[General]\nLevelFiles = base.lvz,owner/a.lvz,{tail}\n"
            ));
            assert_eq!(level_files_line(&cfg).others, ["base.lvz"], "{tail}");
        }
        let cfg =
            crate::config::ConfigFile::from_text("[General]\nLevelFiles = base.lvz,other.lvz\n");
        assert_eq!(level_files_line(&cfg).others, ["base.lvz", "other.lvz"]);
    }

    #[test]
    fn owner_files_past_the_line_are_left_out_of_owner_conf() {
        // 120 of the longest names, as an owner.json from before the check
        // might hold: only as many as fit are written, in order
        let cfg = crate::config::ConfigFile::from_text("[General]\nLevelFiles = base.lvz\n");
        let st = OwnerState {
            files: (0..120)
                .map(|i| FileInfo::of(&format!("f{i:03}{}.lvz", "x".repeat(28)), b"x"))
                .collect(),
            ..OwnerState::default()
        };
        let text = conf_text(&st, &cfg, &OwnerState::default());
        let line = text
            .lines()
            .find(|l| l.starts_with("General:LevelFiles = "))
            .expect("the line");
        assert!(
            line.len() < crate::config::app::MAX_LINE - 1,
            "{}",
            line.len()
        );
        let listed: Vec<&str> = line["General:LevelFiles = ".len()..].split(',').collect();
        assert_eq!(listed[0], "base.lvz");
        assert_eq!(listed.len() - 1, 94);
        assert_eq!(listed[94], format!("{FILES}/f093{}.lvz", "x".repeat(28)));
        // read back, it is the same list
        let back = crate::config::ConfigFile::from_text(&text);
        assert_eq!(
            back.get("General", "LevelFiles"),
            Some(&line["General:LevelFiles = ".len()..])
        );
    }
}
