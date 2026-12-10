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
//!   waiting for the arena to empty.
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
use crate::modules::zonelink::writes::{Change, Content, FileInfo, OwnerWorld, PackInfo};
use crate::zone::Zone;

const STATE: &str = "owner.json";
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

/// `arenas/<name>/`, for a name that passed the arena-name check.
pub fn arena_dir(zone: &Zone, name: &str) -> Option<PathBuf> {
    let dir = zone.dir.as_ref()?.root().join("arenas").join(name);
    (is_valid_path(name) && dir.join("arena.conf").is_file()).then_some(dir)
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

/// The arena's content as the owner writes see it.
pub fn content(zone: &mut Zone, name: &str) -> Option<Content> {
    let dir = arena_dir(zone, name)?;
    let st = load(&dir);
    let cfg = zone.cfg.open_arena(name).ok()?;
    let settings = cfg
        .iter()
        .filter_map(|(k, v)| {
            let (s, k) = k.split_once(':')?;
            Some((s.to_owned(), k.to_owned(), v.to_owned()))
        })
        .collect();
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
    let level_files = level_files(&cfg)
        .1
        .into_iter()
        .filter(|e| !is_owners(e))
        .map(|e| {
            let e = e.strip_prefix('+').unwrap_or(&e).to_owned();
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
        owner_files: st.files.clone(),
        packs,
        owner_pack,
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
        line(&mut out, s, k, v);
    }
    if let Some(m) = &st.map {
        line(&mut out, "General", "Map", &format!("{FILES}/{}", m.name));
    }
    let (section, entries) = level_files(cfg);
    if !st.files.is_empty() || entries.iter().any(|e| is_owners(e)) {
        let list: Vec<String> = entries
            .into_iter()
            .filter(|e| !is_owners(e))
            .chain(st.files.iter().map(|f| format!("{FILES}/{}", f.name)))
            .collect();
        line(&mut out, section, "LevelFiles", &list.join(","));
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

/// The pack ids a configuration names: its `[Packs]` lists and the packs of
/// its `[Lua] Modules` entries.
fn conf_packs(cfg: &crate::config::ConfigFile) -> Vec<String> {
    let mut out: Vec<String> = packs(cfg)
        .unwrap_or_default()
        .into_iter()
        .map(|(_, id, _)| id)
        .collect();
    let modules = crate::lua::host::parse_modules(cfg.get("Lua", "Modules").unwrap_or(""));
    out.extend(modules.into_values().flatten());
    out
}

/// The owner packs of the owner arenas, by id.
pub fn owner_pack_ids(zone: &Zone) -> Vec<String> {
    let Some(own) = zone.res.get::<super::ArenaOwn>() else {
        return Vec::new();
    };
    own.record_names()
        .filter_map(|n| arena_dir(zone, n))
        .filter_map(|d| load(&d).pack.map(|p| p.id))
        .collect()
}

/// Whether anything but `arena`'s own `[Packs]` names the pack id: global
/// `[Packs]` or modules, another arena's configuration, `arena`'s own
/// modules, a module's manifest, or an installed feature (whatever arenas
/// it is in). An owner pack never takes a pack id the zone uses already.
pub fn pack_named(zone: &mut Zone, arena: &str, id: &str) -> bool {
    if conf_packs(zone.cfg.global()).iter().any(|p| p == id)
        || crate::lua::host::manifest_packs(zone).contains(id)
        || crate::modules::features::ops::feature_pack_ids(zone).contains(id)
    {
        return true;
    }
    let Some(root) = zone.dir.as_ref().map(|d| d.root().join("arenas")) else {
        return false;
    };
    let names: Vec<String> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("arena.conf").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.iter().any(|n| {
        let Ok(cfg) = zone.cfg.open_arena(n) else {
            return false;
        };
        if n.eq_ignore_ascii_case(arena) {
            let modules = crate::lua::host::parse_modules(cfg.get("Lua", "Modules").unwrap_or(""));
            modules.into_values().flatten().any(|p| p == id)
        } else {
            conf_packs(&cfg).iter().any(|p| p == id)
        }
    })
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
    let dir = arena_dir(zone, name).ok_or("the arena has no folder")?;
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
    Ok(())
}

/// Puts a pending map in place once nobody is in the arena. Returns
/// whether one was.
pub fn apply_pending(zone: &mut Zone, name: &str) -> bool {
    let Some(dir) = arena_dir(zone, name) else {
        return false;
    };
    let old = load(&dir);
    let Some(p) = old.pending_map.clone() else {
        return false;
    };
    if (World {
        zone,
        bindings: &Default::default(),
    })
    .occupied(name)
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
    match write_state(zone, name, &dir, &st, &old) {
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
    fn arenas(&mut self) -> Vec<String> {
        self.w.arenas()
    }
    fn occupied(&mut self, arena: &str) -> bool {
        self.w.occupied(arena)
    }
    fn knows(&mut self, name: &str) -> bool {
        self.w.knows(name)
    }
    fn now(&mut self) -> u64 {
        self.w.now()
    }
}

impl OwnerWorld for Live<'_> {
    fn content(&mut self, arena: &str) -> Option<Content> {
        content(self.w.zone, arena)
    }
    fn served_pack(&mut self, archive: &str) -> Option<String> {
        served(self.w.zone, archive)
    }
    fn begun(&mut self, arena: &str) -> Vec<u64> {
        self.w
            .zone
            .res
            .get::<ArenaOwn>()
            .and_then(|s| s.begun.get(arena).cloned())
            .unwrap_or_default()
    }
    fn begin(&mut self, arena: &str, at: u64) {
        if let Some(s) = self.w.zone.res.get_mut::<ArenaOwn>() {
            let times = s.begun.entry(arena.to_owned()).or_default();
            times.retain(|&t| t + 60 > at);
            times.push(at);
        }
    }
    fn pack_named(&mut self, arena: &str, id: &str) -> bool {
        pack_named(self.w.zone, arena, id)
    }
    fn features(&mut self, arena: &str) -> Vec<Value> {
        crate::modules::features::ops::owner_entries(self.w.zone, arena)
            .iter()
            .map(|(r, st)| crate::modules::zonelink::features::owner_entry(r, arena, st))
            .collect()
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
