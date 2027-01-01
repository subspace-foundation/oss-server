//! The features store on disk: where everything lives, the installed
//! records, the journal, the `blocked` flag and the audit log.
//!
//! Under the zone's root:
//!
//! - `features/<id>/<version>/`: each installed bundle, unpacked. This is
//!   the source of truth for a feature's files.
//! - `<[Lua] Directory>/<module id>/`: the live copy of the bundle's
//!   `server/` folder, which the Lua host loads. It is derived from the
//!   unpacked bundle, and the journal covers it.
//! - `<[Packs] Directory>/<pack id>-<version>.zip`: the bundle's pack.
//! - `data/features/installed.json`: the installed features (their
//!   records), written in the same transaction as the config.
//! - `data/features/journal.json`: the journal of an op in progress.
//! - `data/features/blocked`: present while the zone is blocked; only the
//!   operator removes it (`?features unblock`).
//! - `data/features.log`: the audit log, one JSON line per op.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use super::bundle::{GraphicsSlot, PackChoice};
use super::graphics::Pick;
use crate::modules::look;
use serde::{Deserialize, Serialize};

/// The zone's store paths.
#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
    /// `[Lua] Directory`, absolute.
    pub lua_dir: PathBuf,
    /// `[Packs] Directory`, absolute.
    pub pack_dir: PathBuf,
}

impl Paths {
    pub fn features(&self) -> PathBuf {
        self.root.join("features")
    }
    /// `features/<id>/<version>/`.
    pub fn unpacked(&self, id: &str, version: &str) -> PathBuf {
        self.features().join(id).join(version)
    }
    fn state(&self) -> PathBuf {
        self.root.join("data/features")
    }
    pub fn records(&self) -> PathBuf {
        self.state().join("installed.json")
    }
    pub fn journal(&self) -> PathBuf {
        self.state().join("journal.json")
    }
    pub fn journal_tmp(&self) -> PathBuf {
        self.state().join("journal.json.tmp")
    }
    pub fn blocked(&self) -> PathBuf {
        self.state().join("blocked")
    }
    /// The pictures arenas picked for their features' graphics slots
    /// (zone-link 0.29.0), each kept once by its SHA-256 and type.
    pub fn pictures(&self) -> PathBuf {
        self.state().join("graphics")
    }
    pub fn audit(&self) -> PathBuf {
        self.root.join("data/features.log")
    }
    /// The live copy of a module.
    pub fn live(&self, module: &str) -> PathBuf {
        self.lua_dir.join(module)
    }
    pub fn pack_archive(&self, id: &str, version: &str) -> PathBuf {
        self.pack_dir.join(format!("{id}-{version}.zip"))
    }
    /// The pack signature file beside [`Paths::pack_archive`] (zone-link
    /// 0.42.0).
    pub fn pack_signature(&self, id: &str, version: &str) -> PathBuf {
        self.pack_dir.join(format!("{id}-{version}.pack.sig"))
    }
}

/// The bundle's pack, as installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackRecord {
    pub id: String,
    pub version: String,
    pub sha256: String,
    pub required: bool,
    /// The feature vouches for the pack signature file beside the archive
    /// (zone-link 0.42.0): its bundle carried the signature, and it
    /// verified, when it was installed or updated. The file stays while any
    /// installed feature using the archive vouches for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vouches: bool,
}

/// An installed feature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub version: String,
    /// The bundle archive's SHA-256, hex.
    pub sha256: String,
    pub name: String,
    /// The module's id, if the bundle has one.
    pub module: Option<String>,
    pub pack: Option<PackRecord>,
    /// `zone` or `arena`.
    pub scope: String,
    /// The arenas, for scope `arena`; empty for `zone`.
    pub arenas: Vec<String>,
    /// `[requires] features`, as written: what this feature needs installed.
    pub requires_features: Vec<String>,
    /// `[uses]`, as the bundle wrote it, for the zone to enforce.
    pub uses: Uses,
    /// Target (`zone` or an arena) → key → value.
    pub settings: BTreeMap<String, BTreeMap<String, String>>,
    /// The arenas it is an owner feature of (zone-link 0.5.0), in the order
    /// first installed: there its pack is always Optional, and only to
    /// players entering or in the arena when no other arena lists it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owner_arenas: Vec<String>,
    /// Owner arena → when it was installed there, counting up in each
    /// arena: `arena_content` lists an arena's features in this order.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub owner_order: BTreeMap<String, u64>,
    /// Its pack choices (feature-bundle 0.5.0): key as `[pack_settings]`
    /// spells it → what it chooses from. The zone writes each arena's value
    /// into the pack's settings store as `feature.<key>` (zone-link 0.9.0,
    /// and 0.15.0 for a point or path).
    /// Since zone-link 0.18.0 also each look setting of its pack, keyed
    /// `look.<key>` as the pack spells it ([`Choice::Look`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pack_choices: BTreeMap<String, Choice>,
    /// Its pack's look (pack-format 0.5.0), as `load_look` gives it
    /// (`{"settings", "variants"}`), when the pack declares one: what the
    /// zone link's entries carry, and the order its settings are checked
    /// in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look: Option<serde_json::Value>,
    /// Whether it is a data-only NPC pack (feature-bundle 0.9.0, "NPC
    /// packs"): its unpacked folder goes in `[Npc] Packs` of each arena it
    /// reaches, where the NPC engine reads its `server/` files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub npcs: bool,
    /// Its bundle's graphics slots (feature-bundle 0.12.0, zone-link
    /// 0.29.0), empty for a bundle with none. `None` in a record written
    /// before this zone built graphics files: the zone reads them from the
    /// installed bundle when it first runs (`fill_graphics_slots`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graphics_slots: Option<Vec<GraphicsSlot>>,
    /// Arena → slot id → the picture picked for that slot there
    /// (`set_arena_feature_graphics`). A slot with no pick wears its stock
    /// picture. An arena's picks go with the feature from that arena.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub graphics: BTreeMap<String, BTreeMap<String, Pick>>,
}

/// What a pack choice chooses from, as a record keeps it. A record written
/// before feature-bundle 0.7.0 holds a list of ids, which reads as
/// [`Choice::Layouts`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Choice {
    /// A layout choice: the ids of the pack's layouts, in order.
    Layouts(Vec<String>),
    /// A point or a path on the arena's map (feature-bundle 0.7.0).
    Map(MapChoice),
    /// A look setting of the pack (zone-link 0.18.0).
    Look(LookChoice),
}

/// A look setting as a record keeps it: the setting, and the variants of
/// its set for a `variant` setting, in the form `load_look` gives them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LookChoice {
    /// Its place in the pack's `[[setting]]`: look settings are checked in
    /// that order, after the pack choices.
    pub order: usize,
    pub setting: serde_json::Value,
    pub variants: serde_json::Value,
}

impl LookChoice {
    /// The choice for `setting` of `look`.
    pub fn of(look: &look::Look, order: usize, setting: &look::Setting) -> LookChoice {
        LookChoice {
            order,
            setting: serde_json::to_value(setting).unwrap_or_default(),
            variants: serde_json::to_value(look.variants_for(setting)).unwrap_or_default(),
        }
    }

    /// The setting and its variants, or `None` when the record's copy no
    /// longer reads (it is then never a value's setting).
    pub fn read(&self) -> Option<(look::Setting, Vec<look::Variant>)> {
        Some((
            serde_json::from_value(self.setting.clone()).ok()?,
            serde_json::from_value(self.variants.clone()).ok()?,
        ))
    }
}

/// A map-bound pack choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum MapChoice {
    /// A tile.
    Point,
    /// `min` to `max` tiles, in order.
    Path { min: usize, max: usize },
}

impl Choice {
    /// A bundle's pack choice, `layouts` being its pack's layout ids.
    pub fn of(choice: PackChoice, layouts: &[String]) -> Choice {
        match choice {
            PackChoice::Layout => Choice::Layouts(layouts.to_vec()),
            PackChoice::Point => Choice::Map(MapChoice::Point),
            PackChoice::Path { min, max } => Choice::Map(MapChoice::Path { min, max }),
        }
    }

    /// The bundle's kind of pack choice this is; `None` for a look setting,
    /// which the pack declares itself.
    pub fn kind(&self) -> Option<PackChoice> {
        match self {
            Choice::Layouts(_) => Some(PackChoice::Layout),
            Choice::Map(MapChoice::Point) => Some(PackChoice::Point),
            Choice::Map(MapChoice::Path { min, max }) => Some(PackChoice::Path {
                min: *min,
                max: *max,
            }),
            Choice::Look(_) => None,
        }
    }

    /// The key in the pack's settings store for the choice keyed `key`:
    /// `feature.<key>`, or a look setting's own `look.<key>`.
    pub fn store_key(&self, key: &str) -> String {
        match self {
            Choice::Look(_) => key.to_string(),
            _ => format!("{}{key}", crate::modules::packsettings::ZONE_PREFIX),
        }
    }

    /// The room the store keeps for it while it is not set (pack-settings
    /// 0.3.0 and 0.4.0): its store key's length and its longest value.
    pub fn room(&self, key: &str) -> usize {
        match self {
            Choice::Look(l) => l.read().map_or(0, |(s, _)| s.room()),
            c => c.kind().map_or(0, |k| k.room(key)),
        }
    }

    /// `value` as the pack's settings store holds it, or `None` when it is
    /// not a value of this choice: a layout id, compared exactly; a point or
    /// path as the `point` and `path` setting types read it, spaces around
    /// its parts allowed, written `tx,ty` separated by `;` with no spaces or
    /// leading zeros (pack-settings 0.3.0).
    /// Since zone-link 0.18.0 a look setting's value as `read_look_value`
    /// reads it, in the form a writer writes.
    pub fn canonical(&self, value: &str) -> Option<String> {
        let (lo, hi) = match self {
            Choice::Layouts(ids) => return ids.iter().any(|i| i == value).then(|| value.into()),
            Choice::Look(l) => {
                let (s, v) = l.read()?;
                return look::read_value(&s, &v, value).map(|x| look::text_form(&x));
            }
            Choice::Map(MapChoice::Point) => (1, 1),
            Choice::Map(MapChoice::Path { min, max }) => (*min, *max),
        };
        let tiles: Vec<String> = value
            .split(';')
            .map(|t| {
                let (a, b) = t.split_once(',')?;
                let n = |x: &str| {
                    let x = x.trim_matches(' ');
                    (!x.is_empty() && x.bytes().all(|c| c.is_ascii_digit()))
                        .then(|| x.parse::<u32>().ok())
                        .flatten()
                        .filter(|n| *n <= 1023)
                };
                Some(format!("{},{}", n(a)?, n(b)?))
            })
            .collect::<Option<_>>()?;
        (lo..=hi).contains(&tiles.len()).then(|| tiles.join(";"))
    }
}

/// `choices` in the order their values are checked: the pack choices in
/// byte order of their keys, then the look settings in the pack's order.
pub fn check_order(choices: &BTreeMap<String, Choice>) -> Vec<(&String, &Choice)> {
    let mut out: Vec<(&String, &Choice)> = choices.iter().collect();
    out.sort_by_key(|(_, c)| match c {
        Choice::Look(l) => (1, l.order),
        _ => (0, 0),
    });
    out
}

impl Record {
    /// The pack choice a setting key names, without regard to case, with
    /// its key as `[pack_settings]` spells it.
    pub fn pack_choice(&self, key: &str) -> Option<(&str, &Choice)> {
        self.pack_choices
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(k, c)| (k.as_str(), c))
    }

    /// Its settings for a target that go to its module: all but the pack
    /// choices.
    pub fn module_settings(&self, target: &str) -> BTreeMap<String, String> {
        self.settings
            .get(target)
            .into_iter()
            .flatten()
            .filter(|(k, _)| self.pack_choice(k).is_none())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// For a data-only NPC pack, its unpacked folder as `[Npc] Packs`
    /// names it: `features/<id>/<version>`, relative to the zone's root.
    pub fn npc_pack_dir(&self) -> Option<String> {
        self.npcs
            .then(|| format!("features/{}/{}", self.id, self.version))
    }

    /// Whether its pack is offered only as an owner arena's: it runs in
    /// owner arenas only.
    pub fn arena_only_pack(&self) -> bool {
        self.scope == "arena"
            && !self.owner_arenas.is_empty()
            && self.arenas.iter().all(|a| self.owner_arenas.contains(a))
    }
}

/// `[uses]` in a record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Uses {
    pub ledger: Option<LedgerUses>,
    pub store: String,
    pub scope: Vec<String>,
}

/// `[uses] ledger` in a record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerUses {
    pub earn_per_player_hour: u32,
    pub spend_per_player_hour: u32,
    pub items: Vec<String>,
    pub items_per_player_hour: u32,
}

impl From<&super::bundle::Uses> for Uses {
    fn from(u: &super::bundle::Uses) -> Self {
        Self {
            ledger: u.ledger.as_ref().map(|l| LedgerUses {
                earn_per_player_hour: l.earn_per_player_hour,
                spend_per_player_hour: l.spend_per_player_hour,
                items: l.items.clone(),
                items_per_player_hour: l.items_per_player_hour,
            }),
            store: u.store.clone(),
            scope: u.scope.clone(),
        }
    }
}

/// The installed features, by id.
pub type Records = BTreeMap<String, Record>;

/// The installed features. A missing file is none; a file that can't be
/// read is an error, so nothing is written over it.
pub fn read_records(p: &Paths) -> std::io::Result<Records> {
    match std::fs::read(p.records()) {
        Ok(b) => serde_json::from_slice(&b)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Records::new()),
        Err(e) => Err(e),
    }
}

/// The bytes of the records file holding `r`, or `None` for no features
/// (the file is then removed, so a zone with none has no file).
pub fn records_bytes(r: &Records) -> Option<Vec<u8>> {
    if r.is_empty() {
        return None;
    }
    let mut b = serde_json::to_vec_pretty(r).unwrap_or_default();
    b.push(b'\n');
    Some(b)
}

// ---- the journal -------------------------------------------------------------

/// A file as it was before an op.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    pub path: PathBuf,
    /// Its bytes, hex; `None` when it did not exist.
    pub old: Option<String>,
}

/// A module's live copy as it was before an op.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedLive {
    pub module: String,
    /// The unpacked `server/` folder it was copied from, or `None` when the
    /// module had no live copy.
    pub from: Option<PathBuf>,
}

/// The journal of one op: enough to put the zone back as it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    pub op: String,
    pub id: String,
    /// Every file the op will write (config files, the records), as it was.
    pub snapshot: Vec<Saved>,
    /// Live module copies the op will change.
    pub live: Vec<SavedLive>,
    /// Folders the op adds (the unpacked bundle).
    pub added_dirs: Vec<PathBuf>,
    /// The pack archive the op adds, if it was not there.
    pub added_archive: Option<PathBuf>,
    /// The pack settings files among `snapshot` (zone-link 0.9.0): put
    /// back as a new revision, never an old one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stores: Vec<PathBuf>,
    /// The Lua modules the op touches: held stopped if its rollback fails.
    #[serde(default)]
    pub modules: Vec<String>,
}

/// Writes `bytes` to `path` durably: a temporary file, flushed, renamed into
/// place, and the directory flushed.
pub fn write_durably(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{name}.features-tmp"));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    sync_dir(dir)
}

/// Flushes a directory's entries to disk (where the platform allows it).
pub fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

/// Removes a file durably; a file that is not there is fine.
pub fn remove_durably(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => sync_dir(path.parent().unwrap_or(Path::new("."))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Removes a folder and what is in it; a folder that is not there is fine.
pub fn remove_dir(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Writes the journal: to a temporary file, flushed, renamed into place,
/// and the directory flushed, all before the op changes anything.
pub fn write_journal(p: &Paths, j: &Journal) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(j).map_err(std::io::Error::other)?;
    let dir = p
        .journal()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    std::fs::create_dir_all(&dir)?;
    {
        let mut f = std::fs::File::create(p.journal_tmp())?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(p.journal_tmp(), p.journal())?;
    sync_dir(&dir)
}

/// What [`read_journal`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Found {
    None,
    /// A journal that could not be read in full: nothing was changed.
    Partial,
    Whole(Journal),
}

pub fn read_journal(p: &Paths) -> Found {
    let tmp = p.journal_tmp().exists();
    match std::fs::read(p.journal()) {
        Ok(b) => match serde_json::from_slice(&b) {
            Ok(j) => Found::Whole(j),
            Err(_) => Found::Partial,
        },
        Err(_) if tmp => Found::Partial,
        Err(_) => Found::None,
    }
}

/// Deletes the journal and any temporary journal file.
pub fn delete_journal(p: &Paths) -> std::io::Result<()> {
    remove_durably(&p.journal_tmp())?;
    remove_durably(&p.journal())
}

// ---- blocked -----------------------------------------------------------------

pub fn is_blocked(p: &Paths) -> bool {
    p.blocked().exists()
}

/// Sets `blocked`, with why, for the operator.
pub fn set_blocked(p: &Paths, why: &str) -> std::io::Result<()> {
    write_durably(&p.blocked(), format!("{why}\n").as_bytes())
}

/// Clears `blocked`: the operator's command only.
pub fn clear_blocked(p: &Paths) -> std::io::Result<()> {
    remove_durably(&p.blocked())
}

// ---- the audit log -----------------------------------------------------------

/// One audit line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditLine {
    /// Seconds since the Unix epoch.
    pub time: u64,
    /// The zone-link binding, or `None` for an op from the zone itself.
    pub binding: Option<String>,
    /// The player's name, or `None`.
    pub player: Option<String>,
    pub op: String,
    pub id: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub sha256: Option<String>,
    /// `done` or the error code.
    pub result: String,
}

/// Appends a line to the audit log and flushes it.
pub fn audit(p: &Paths, line: &AuditLine) -> std::io::Result<()> {
    let path = p.audit();
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    let mut text = serde_json::to_vec(line).map_err(std::io::Error::other)?;
    text.push(b'\n');
    f.write_all(&text)?;
    f.sync_all()
}

/// Reads the audit log, oldest first; lines that don't parse are skipped.
pub fn read_audit(p: &Paths) -> Vec<AuditLine> {
    std::fs::read_to_string(p.audit())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// ---- folders -----------------------------------------------------------------

/// Writes `files` (relative path → bytes) under `dir`, which must not exist.
pub fn write_tree(dir: &Path, files: &BTreeMap<String, Vec<u8>>) -> std::io::Result<()> {
    if dir.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} already exists", dir.display()),
        ));
    }
    for (rel, data) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut f = std::fs::File::create(&path)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::create_dir_all(dir)?;
    sync_dir(dir.parent().unwrap_or(Path::new(".")))
}

/// Every file under `dir`, by path relative to it with `/`.
pub fn read_tree(dir: &Path) -> std::io::Result<BTreeMap<String, Vec<u8>>> {
    fn walk(base: &Path, rel: &str, out: &mut BTreeMap<String, Vec<u8>>) -> std::io::Result<()> {
        for e in std::fs::read_dir(base.join(rel))? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            let path = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let t = e.file_type()?;
            if t.is_dir() {
                walk(base, &path, out)?;
            } else if t.is_file() {
                out.insert(path.clone(), std::fs::read(base.join(&path))?);
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    walk(dir, "", &mut out)?;
    Ok(out)
}

/// Replaces the live copy at `live` with the files of `server` (an unpacked
/// bundle's `server/` folder), or removes it for `None`. The new copy is
/// built beside the old one and swapped in.
pub fn set_live(live: &Path, server: Option<&Path>) -> std::io::Result<()> {
    let parent = live.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let name = live
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let next = parent.join(format!(".{name}.features-next"));
    let old = parent.join(format!(".{name}.features-old"));
    remove_dir(&next)?;
    remove_dir(&old)?;
    if let Some(src) = server {
        write_tree(&next, &read_tree(src)?)?;
    }
    if live.exists() {
        std::fs::rename(live, &old)?;
    }
    if server.is_some() {
        std::fs::rename(&next, live)?;
    }
    sync_dir(parent)?;
    remove_dir(&old)
}
