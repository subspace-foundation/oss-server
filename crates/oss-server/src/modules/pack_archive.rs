//! The pack format's archive checks (extension spec page `pack-format`,
//! "Archive checks"), run on every pack archive a zone serves and callable on
//! any archive before it is installed.
//!
//! The rules and messages are the spec's, word for word, so a pack author
//! sees the same sentence from every client, server and tool; the spec's
//! conformance vectors run against [`check_archive`] and [`check_manifest`]
//! (`tests/pack_archive_vectors.rs`). It follows the client's checks
//! (oss-client `oss-session`, `pack.rs`), and reads only what this module
//! needs.
//!
//! An archive is read in memory and never unpacked: nothing in it is trusted
//! until every check has passed, and inflating stops one byte past each
//! entry's declared size.
//!
//! A zone takes a pack with [`check_listed`]: the archive checks, then its
//! manifest's `pack_id` and `version` must be the ones its `[Packs]` entry
//! and file name give (spec, "Zone declaration").

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Read;

use sha2::{Digest, Sha256};

/// Largest archive, in bytes (`too_large`).
pub const MAX_ARCHIVE: usize = 4 * 1024 * 1024;
/// Most files in a pack, `manifest.toml` included (`too_many_files`).
pub const MAX_FILES: usize = 256;
/// Largest script, declared size (`script_too_large`).
pub const MAX_SCRIPT: u64 = 256 * 1024;
/// Largest unpacked total, declared sizes (`too_large_unpacked`).
pub const MAX_UNPACKED: u64 = 16 * 1024 * 1024;
/// Longest pack path, in bytes.
const MAX_PATH: usize = 128;

/// The script API and extension protocol a zone checks packs against: the
/// highest there are. The manifest's compatibility gates are the client's
/// to apply (spec, "Compatibility gates"); a zone serves a pack whatever
/// client will run it.
pub const ANY: u8 = u8::MAX;

/// Why a pack was refused: the spec's `code`, `where` the problem is, and
/// its one-sentence message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackError {
    /// The spec's code, such as `unsafe_path`.
    pub code: &'static str,
    /// A field name, a pack path, `manifest.toml`, or nothing.
    pub at: Option<String>,
    /// The message for the pack's author.
    pub message: String,
}

impl PackError {
    fn new(code: &'static str, at: Option<&str>, message: String) -> Self {
        Self {
            code,
            at: at.map(str::to_string),
            message,
        }
    }
}

impl fmt::Display for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PackError {}

/// A valid `manifest.toml`, with the defaults filled in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub pack_id: String,
    pub version: String,
    pub api_version: u8,
    pub name: String,
    pub description: String,
    pub authors: Vec<String>,
    pub license: Option<String>,
    pub homepage: Option<String>,
    /// The entry script as written, if set.
    pub entry: Option<String>,
    pub min_ext_protocol: u8,
    pub requires: Vec<String>,
    pub conflicts: Vec<String>,
    /// The pack only changes how players look: always optional.
    pub cosmetic: bool,
    /// `[files]`: pack path to lower-case hex SHA-256, if present.
    pub files: Option<BTreeMap<String, String>>,
    /// `[[layout]]` (pack-format 0.4.0): the layouts the pack offers, the
    /// first its default. Empty without the table, and when the table
    /// breaks a rule, which leaves the pack valid.
    pub layouts: Vec<Layout>,
    /// `game_hud` (game-hud 0.3.0): the version of the game HUD messages a
    /// HUD pack reads. `None` without the field, and when it isn't a
    /// version, which leaves the pack valid.
    pub game_hud: Option<[u16; 3]>,
}

/// One named HUD layout a pack offers (pack-format 0.4.0, "Layouts").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub id: String,
    pub name: String,
    pub description: String,
}

/// The most layouts a pack may offer.
pub const MAX_LAYOUTS: usize = 16;

fn is_layout_id(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Reads a manifest's `layout` value (`[[layout]]`): the layouts in order,
/// or the first problem, by the spec's order (the shape, the count, then
/// each layout's `id`, with its duplicate check, `name` and `description`).
/// `None`, a manifest without the table, offers none and is no problem.
pub fn load_layouts(value: Option<&toml::Value>) -> Result<Vec<Layout>, PackError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let shape = || {
        PackError::new(
            "layout_type",
            Some("layout"),
            "layout must be a list of tables, each with the text fields id, name and description."
                .into(),
        )
    };
    let list = value.as_array().ok_or_else(shape)?;
    if !(1..=MAX_LAYOUTS).contains(&list.len()) {
        return Err(PackError::new(
            "layout_count",
            Some("layout"),
            format!("layout must list 1 to {MAX_LAYOUTS} layouts."),
        ));
    }
    let mut out: Vec<Layout> = Vec::with_capacity(list.len());
    for (n, entry) in list.iter().enumerate() {
        let i = n + 1;
        let t = entry.as_table().ok_or_else(shape)?;
        let field = |f: &str| -> Result<String, PackError> {
            match t.get(f) {
                None => Err(PackError::new(
                    "layout_missing",
                    Some(&format!("layout.{i}.{f}")),
                    format!("layout {i} is missing the field \"{f}\"."),
                )),
                Some(toml::Value::String(s)) => Ok(s.clone()),
                Some(_) => Err(shape()),
            }
        };
        let id = field("id")?;
        if !is_layout_id(&id) {
            return Err(PackError::new(
                "layout_id",
                Some(&format!("layout.{i}.id")),
                format!(
                    "layout {i} id \"{id}\" is not valid: use lowercase letters, digits, \"_\" or \"-\" (at most 32)."
                ),
            ));
        }
        if out.iter().any(|l| l.id == id) {
            return Err(PackError::new(
                "layout_duplicate",
                Some(&format!("layout.{i}.id")),
                format!("layout {i} id \"{id}\" is already used by an earlier layout."),
            ));
        }
        let sized = |f: &str, hi: usize| -> Result<String, PackError> {
            let v = field(f)?;
            if !(1..=hi).contains(&v.chars().count()) {
                return Err(PackError::new(
                    "layout_length",
                    Some(&format!("layout.{i}.{f}")),
                    format!("layout {i} {f} must be 1 to {hi} characters long."),
                ));
            }
            Ok(v)
        };
        let name = sized("name", 64)?;
        let description = sized("description", 280)?;
        out.push(Layout {
            id,
            name,
            description,
        });
    }
    Ok(out)
}

/// A pack archive that passed every check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedPack {
    /// SHA-256 of the archive: the pack's identity on the wire.
    pub archive_sha256: [u8; 32],
    /// The content hash of its files (spec, "Content hash").
    pub content_hash: [u8; 32],
    pub manifest: Manifest,
    /// The entry script, resolved: `entry`, else `scripts/main.lua` if
    /// present, else none.
    pub entry: Option<String>,
}

/// SHA-256 of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// Lower-case hex.
pub fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

/// The content hash: the SHA-256 of one line `<sha256 hex>  <path>\n` per
/// file, sorted by path bytes. `files` excludes `manifest.toml`.
pub fn content_hash(files: &BTreeMap<String, Vec<u8>>) -> [u8; 32] {
    // A BTreeMap of Strings iterates in byte order, which is the order asked for.
    let listing: String = files
        .iter()
        .map(|(path, data)| format!("{}  {path}\n", hex(&sha256(data))))
        .collect();
    sha256(listing.as_bytes())
}

// ---- paths, ids and versions ----

pub(crate) fn is_pack_id(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

pub(crate) fn is_version(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.bytes().all(|b| b.is_ascii_digit())
                && (p.len() == 1 || !p.starts_with('0'))
                && p.len() <= 5
                && p.parse::<u32>().is_ok_and(|n| n <= 65535)
        })
}

/// The spec's pack path rules.
pub fn is_pack_path(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_PATH
        && s.split('/').all(|c| {
            !c.is_empty()
                && c != "."
                && c != ".."
                && c.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
                })
        })
}

fn top_level_ok(path: &str, is_dir: bool) -> bool {
    if !is_dir && path == "manifest.toml" {
        return true;
    }
    let top = path.split('/').next().unwrap_or("");
    matches!(top, "scripts" | "assets" | "sounds") && (is_dir || path.contains('/'))
}

fn file_type_ok(path: &str) -> bool {
    if path == "manifest.toml" {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    let allowed: &[&str] = match path.split('/').next() {
        Some("scripts") => &["lua"],
        // `ogg` needs script API 2: checked with the manifest.
        Some("sounds") => &["wav", "wa2", "ogg"],
        Some("assets") => &["png", "bmp", "bm2", "wav", "wa2", "json", "txt"],
        _ => &[],
    };
    allowed.contains(&ext)
}

/// The path, duplicate, layout, type and script size checks of one entry.
fn check_path(
    name: &str,
    path: &str,
    is_dir: bool,
    size: u64,
    seen: &mut BTreeSet<String>,
) -> Result<(), PackError> {
    if !is_pack_path(path) {
        return Err(PackError::new(
            "unsafe_path",
            Some(name),
            format!(
                "{name} is not a valid pack path: use relative paths with \"/\" and only lowercase letters, digits, \".\", \"_\" and \"-\"."
            ),
        ));
    }
    if !seen.insert(name.to_string()) {
        return Err(PackError::new(
            "duplicate_path",
            Some(name),
            format!("{name} appears more than once in the pack."),
        ));
    }
    if !top_level_ok(path, is_dir) {
        return Err(PackError::new(
            "unexpected_path",
            Some(name),
            format!("{name} is outside manifest.toml, scripts/, assets/ and sounds/."),
        ));
    }
    if is_dir {
        return Ok(());
    }
    if !file_type_ok(path) {
        return Err(PackError::new(
            "file_type",
            Some(name),
            format!("{name} has a file type packs may not contain."),
        ));
    }
    if path.starts_with("scripts/") && size > MAX_SCRIPT {
        return Err(PackError::new(
            "script_too_large",
            Some(name),
            format!("{name} is {size} bytes; scripts may be at most 256 KiB (262144 bytes)."),
        ));
    }
    Ok(())
}

// ---- manifest ----

fn chars(s: &str) -> usize {
    s.chars().count()
}

fn wrong_type(f: &str, t: &str) -> PackError {
    PackError::new("wrong_type", Some(f), format!("{f} must be {t}."))
}

fn bad_length(f: &str, at: &str, lo: usize, hi: usize) -> PackError {
    PackError::new(
        "bad_length",
        Some(at),
        format!("{f} must be {lo} to {hi} characters long."),
    )
}

fn invalid_pack_id(f: &str, at: &str, v: &str) -> PackError {
    PackError::new(
        "invalid_pack_id",
        Some(at),
        format!(
            "{f} \"{v}\" is not a valid pack id: use lowercase letters, digits, \".\", \"_\" or \"-\" (at most 64)."
        ),
    )
}

fn toml_syntax() -> PackError {
    PackError::new(
        "toml_syntax",
        Some("manifest.toml"),
        "manifest.toml is not valid TOML.".into(),
    )
}

struct Fields<'a>(&'a toml::Table);

impl Fields<'_> {
    fn item(&self, f: &str) -> Option<&toml::Value> {
        self.0.get(f)
    }

    fn required(&self, f: &str) -> Result<&toml::Value, PackError> {
        self.item(f).ok_or_else(|| {
            PackError::new(
                "missing_field",
                Some(f),
                format!("manifest.toml is missing the required field \"{f}\"."),
            )
        })
    }

    fn text(f: &str, v: &toml::Value) -> Result<String, PackError> {
        v.as_str()
            .map(str::to_string)
            .ok_or_else(|| wrong_type(f, "text"))
    }

    fn sized_text(&self, f: &str, lo: usize, hi: usize) -> Result<Option<String>, PackError> {
        let Some(v) = self.item(f) else {
            return Ok(None);
        };
        let v = Self::text(f, v)?;
        if !(lo..=hi).contains(&chars(&v)) {
            return Err(bad_length(f, f, lo, hi));
        }
        Ok(Some(v))
    }

    fn byte(f: &str, v: &toml::Value) -> Result<u8, PackError> {
        let n = v
            .as_integer()
            .ok_or_else(|| wrong_type(f, "a whole number"))?;
        u8::try_from(n).ok().filter(|n| *n >= 1).ok_or_else(|| {
            PackError::new(
                "out_of_range",
                Some(f),
                format!("{f} must be a whole number from 1 to 255."),
            )
        })
    }

    fn text_list(&self, f: &str, max: usize) -> Result<Vec<String>, PackError> {
        let Some(v) = self.item(f) else {
            return Ok(Vec::new());
        };
        let list = v
            .as_array()
            .ok_or_else(|| wrong_type(f, "a list of text"))?;
        let items: Vec<String> = list
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect::<Option<_>>()
            .ok_or_else(|| wrong_type(f, "a list of text"))?;
        if items.len() > max {
            return Err(PackError::new(
                "too_many",
                Some(f),
                format!("{f} may list at most {max} entries."),
            ));
        }
        Ok(items)
    }

    fn id_list(&self, f: &str, own: &str) -> Result<Vec<String>, PackError> {
        let ids = self.text_list(f, 32)?;
        for id in &ids {
            if !is_pack_id(id) {
                return Err(invalid_pack_id(&format!("{f} entry"), f, id));
            }
            if id == own {
                return Err(PackError::new(
                    "self_reference",
                    Some(f),
                    format!("{f} cannot name this pack itself (\"{id}\")."),
                ));
            }
        }
        Ok(ids)
    }
}

/// Checks `manifest.toml`, stopping at the first problem in the spec's field
/// order, then the compatibility gates against script API `api` and extension
/// protocol `ext` ([`ANY`] for a zone).
pub fn check_manifest(text: &str, api: u8, ext: u8) -> Result<Manifest, PackError> {
    let doc: toml::Table = text.parse().map_err(|_| toml_syntax())?;
    let m = Fields(&doc);

    let pack_id = Fields::text("pack_id", m.required("pack_id")?)?;
    if !is_pack_id(&pack_id) {
        return Err(invalid_pack_id("pack_id", "pack_id", &pack_id));
    }
    let version = Fields::text("version", m.required("version")?)?;
    if !is_version(&version) {
        return Err(PackError::new(
            "invalid_version",
            Some("version"),
            format!(
                "version \"{version}\" is not a version like \"1.0.0\" (each part at most 65535)."
            ),
        ));
    }
    let api_version = Fields::byte("api_version", m.required("api_version")?)?;
    m.required("name")?;
    let name = m.sized_text("name", 1, 64)?.unwrap_or_default();
    m.required("description")?;
    let description = m.sized_text("description", 1, 280)?.unwrap_or_default();
    let authors = m.text_list("authors", 16)?;
    if authors.iter().any(|a| !(1..=64).contains(&chars(a))) {
        return Err(bad_length("each of authors", "authors", 1, 64));
    }
    let license = m.sized_text("license", 1, 64)?;
    let homepage = m.sized_text("homepage", 1, 256)?;
    if let Some(h) = &homepage
        && !(h.starts_with("https://") || h.starts_with("http://"))
    {
        return Err(PackError::new(
            "bad_homepage",
            Some("homepage"),
            "homepage must be a web address starting with https:// or http://.".into(),
        ));
    }
    let entry = match m.item("entry") {
        None => None,
        Some(v) => {
            let e = Fields::text("entry", v)?;
            if !(is_pack_path(&e) && e.starts_with("scripts/") && e.ends_with(".lua")) {
                return Err(PackError::new(
                    "bad_entry",
                    Some("entry"),
                    format!("entry \"{e}\" must be a .lua file under scripts/."),
                ));
            }
            Some(e)
        }
    };
    let min_ext_protocol = match m.item("min_ext_protocol") {
        None => 1,
        Some(v) => Fields::byte("min_ext_protocol", v)?,
    };
    let requires = m.id_list("requires", &pack_id)?;
    let conflicts = m.id_list("conflicts", &pack_id)?;
    let cosmetic = match m.item("cosmetic") {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| wrong_type("cosmetic", "true or false"))?,
    };
    let files = match m.item("files") {
        None => None,
        Some(v) => {
            let table = v.as_table().ok_or_else(|| {
                PackError::new("wrong_type", Some("files"), "files must be a table.".into())
            })?;
            let mut listed: Vec<(&String, &toml::Value)> = table.iter().collect();
            listed.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            let mut files = BTreeMap::new();
            for (path, hash) in listed {
                if !is_pack_path(path) || path == "manifest.toml" {
                    return Err(PackError::new(
                        "bad_files_path",
                        Some("files"),
                        format!("[files] lists \"{path}\", which is not a valid pack path."),
                    ));
                }
                let hash = hash.as_str().filter(|h| {
                    h.len() == 64
                        && h.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                });
                let Some(hash) = hash else {
                    return Err(PackError::new(
                        "bad_files_hash",
                        Some("files"),
                        format!(
                            "[files] entry \"{path}\" must be a 64-character lowercase SHA-256."
                        ),
                    ));
                };
                files.insert(path.clone(), hash.to_string());
            }
            Some(files)
        }
    };
    if api_version > api {
        return Err(PackError::new(
            "api_unsupported",
            Some("api_version"),
            format!(
                "This pack needs script API {api_version}, but this client supports API {api}."
            ),
        ));
    }
    if min_ext_protocol > ext {
        return Err(PackError::new(
            "protocol_unsupported",
            Some("min_ext_protocol"),
            format!(
                "This pack needs extension protocol {min_ext_protocol}, but this client supports protocol {ext}."
            ),
        ));
    }
    Ok(Manifest {
        pack_id,
        version,
        api_version,
        name,
        description,
        authors,
        license,
        homepage,
        entry,
        min_ext_protocol,
        requires,
        conflicts,
        cosmetic,
        files,
        // a broken [[layout]] leaves the pack valid, offering none
        layouts: load_layouts(doc.get("layout")).unwrap_or_default(),
        game_hud: m
            .item("game_hud")
            .and_then(toml::Value::as_str)
            .filter(|v| is_version(v))
            .and_then(super::extension::parse_version),
    })
}

// ---- zip ----

/// One central directory entry. Shared with the feature bundle checks
/// (`modules::features::bundle`), which follow the same zip rules.
pub(crate) struct ZipEntry {
    pub(crate) name: String,
    pub(crate) flags: u16,
    pub(crate) method: u16,
    pub(crate) crc32: u32,
    pub(crate) compressed: u64,
    pub(crate) size: u64,
    pub(crate) external: u32,
    pub(crate) local_offset: u64,
}

impl ZipEntry {
    pub(crate) fn is_dir(&self) -> bool {
        self.name.ends_with('/')
    }
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        b.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        b.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// The central directory, or `None` when `b` is not a zip this reader can
/// follow (no end record, a directory outside the file, or Zip64).
pub(crate) fn central_directory(b: &[u8]) -> Option<Vec<ZipEntry>> {
    const EOCD: u32 = 0x0605_4b50;
    const CENTRAL: u32 = 0x0201_4b50;
    let lowest = b.len().saturating_sub(22 + 0xFFFF);
    let eocd = (lowest..=b.len().checked_sub(22)?)
        .rev()
        .find(|&i| u32_at(b, i) == Some(EOCD))?;
    let count = usize::from(u16_at(b, eocd + 10)?);
    let cd_size = u32_at(b, eocd + 12)? as usize;
    let cd_offset = u32_at(b, eocd + 16)? as usize;
    if count == 0xFFFF || cd_offset == 0xFFFF_FFFF || cd_offset.checked_add(cd_size)? > eocd {
        return None;
    }
    let mut at = cd_offset;
    let mut entries = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        if u32_at(b, at)? != CENTRAL {
            return None;
        }
        let name_len = usize::from(u16_at(b, at + 28)?);
        let extra_len = usize::from(u16_at(b, at + 30)?);
        let comment_len = usize::from(u16_at(b, at + 32)?);
        let name = b.get(at + 46..at + 46 + name_len)?;
        entries.push(ZipEntry {
            name: String::from_utf8_lossy(name).into_owned(),
            flags: u16_at(b, at + 8)?,
            method: u16_at(b, at + 10)?,
            crc32: u32_at(b, at + 16)?,
            compressed: u64::from(u32_at(b, at + 20)?),
            size: u64::from(u32_at(b, at + 24)?),
            external: u32_at(b, at + 38)?,
            local_offset: u64::from(u32_at(b, at + 42)?),
        });
        at += 46 + name_len + extra_len + comment_len;
    }
    Some(entries)
}

fn corrupt(name: &str) -> PackError {
    PackError::new(
        "corrupt",
        Some(name),
        format!("{name} is damaged: its contents do not match the zip directory."),
    )
}

/// An entry's contents, checked against its local header, declared size and
/// CRC-32. Inflating stops one byte past the declared size.
pub(crate) fn read_entry(b: &[u8], e: &ZipEntry) -> Result<Vec<u8>, PackError> {
    const LOCAL: u32 = 0x0403_4b50;
    let bad = || corrupt(&e.name);
    let at = usize::try_from(e.local_offset).map_err(|_| bad())?;
    if u32_at(b, at) != Some(LOCAL) {
        return Err(bad());
    }
    let name_len = usize::from(u16_at(b, at + 26).ok_or_else(bad)?);
    let extra_len = usize::from(u16_at(b, at + 28).ok_or_else(bad)?);
    let local_name = b.get(at + 30..at + 30 + name_len).ok_or_else(bad)?;
    if local_name != e.name.as_bytes() {
        return Err(bad());
    }
    let start = at + 30 + name_len + extra_len;
    let len = usize::try_from(e.compressed).map_err(|_| bad())?;
    let data = b
        .get(start..start.checked_add(len).ok_or_else(bad)?)
        .ok_or_else(bad)?;
    let out = match e.method {
        0 => data.to_vec(),
        _ => inflate_bounded(data, e.size).ok_or_else(bad)?,
    };
    if out.len() as u64 != e.size || crc32fast::hash(&out) != e.crc32 {
        return Err(bad());
    }
    Ok(out)
}

/// Inflates the deflate stream `data` of an entry that declares `size`
/// bytes, stopping one byte past it: a stream that inflates to more (a zip
/// bomb) costs at most `size + 1` bytes to find out, and the caller sees a
/// wrong length. `None` when the stream is not valid deflate.
fn inflate_bounded(data: &[u8], size: u64) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::DeflateDecoder::new(data)
        .take(size.saturating_add(1))
        .read_to_end(&mut out)
        .ok()?;
    Some(out)
}

/// Runs the spec's archive checks on `bytes`, in order, stopping at the
/// first problem. `api` and `ext` are for the manifest's compatibility gates
/// ([`ANY`] for a zone).
pub fn check_archive(bytes: &[u8], api: u8, ext: u8) -> Result<CheckedPack, PackError> {
    // 1. size
    if bytes.len() > MAX_ARCHIVE {
        return Err(PackError::new(
            "too_large",
            None,
            format!(
                "The pack is {} bytes; packs may be at most 4 MiB (4194304 bytes).",
                bytes.len()
            ),
        ));
    }
    // 2. a zip
    let entries = central_directory(bytes).ok_or_else(|| {
        PackError::new(
            "not_zip",
            None,
            "The pack is not a readable zip archive.".into(),
        )
    })?;
    // 3. file count
    let file_count = entries.iter().filter(|e| !e.is_dir()).count();
    if file_count > MAX_FILES {
        return Err(PackError::new(
            "too_many_files",
            None,
            format!("The pack has {file_count} files; packs may have at most 256."),
        ));
    }
    // 4. each entry
    let mut seen = BTreeSet::new();
    for e in &entries {
        let name = e.name.as_str();
        if !matches!(e.method, 0 | 8) || e.flags & 1 != 0 {
            return Err(PackError::new(
                "unsupported_zip",
                Some(name),
                format!(
                    "{name} is encrypted or uses a compression method other than stored or deflate."
                ),
            ));
        }
        if (e.external >> 16) & 0xF000 == 0xA000 {
            return Err(PackError::new(
                "symlink",
                Some(name),
                format!("{name} is a symbolic link; packs may not contain links."),
            ));
        }
        let path = if e.is_dir() {
            &name[..name.len() - 1]
        } else {
            name
        };
        check_path(name, path, e.is_dir(), e.size, &mut seen)?;
    }
    // 5. unpacked size
    let unpacked: u64 = entries.iter().filter(|e| !e.is_dir()).map(|e| e.size).sum();
    if unpacked > MAX_UNPACKED {
        return Err(PackError::new(
            "too_large_unpacked",
            None,
            format!(
                "The pack unpacks to {unpacked} bytes; packs may unpack to at most 16 MiB (16777216 bytes)."
            ),
        ));
    }
    // 6. a manifest
    if !entries.iter().any(|e| e.name == "manifest.toml") {
        return Err(PackError::new(
            "missing_manifest",
            None,
            "The pack has no manifest.toml at its root.".into(),
        ));
    }
    // 7. every file read and checked
    let mut manifest_bytes = Vec::new();
    let mut files = BTreeMap::new();
    let mut first_ogg = None;
    for e in entries.iter().filter(|e| !e.is_dir()) {
        let data = read_entry(bytes, e)?;
        if e.name == "manifest.toml" {
            manifest_bytes = data;
        } else {
            if first_ogg.is_none() && e.name.rsplit_once('.').is_some_and(|(_, x)| x == "ogg") {
                first_ogg = Some(e.name.clone());
            }
            files.insert(e.name.clone(), data);
        }
    }
    // 8. the manifest
    let text = std::str::from_utf8(&manifest_bytes).map_err(|_| toml_syntax())?;
    let manifest = check_manifest(text, api, ext)?;
    // 9. Ogg needs API 2
    if manifest.api_version < 2
        && let Some(p) = first_ogg
    {
        return Err(PackError::new(
            "needs_api_2",
            Some(&p),
            format!("{p} is Ogg Vorbis audio, which needs api_version 2 or later."),
        ));
    }
    // 10. [files]
    let Some(listed) = &manifest.files else {
        return Err(PackError::new(
            "missing_files_table",
            Some("files"),
            "manifest.toml has no [files] table; run the pack tool to fill it.".into(),
        ));
    };
    let paths: BTreeSet<&String> = files.keys().chain(listed.keys()).collect();
    for p in paths {
        match (files.get(p), listed.get(p)) {
            (Some(_), None) => {
                return Err(PackError::new(
                    "file_not_listed",
                    Some(p),
                    format!("{p} is in the pack but not listed in [files]."),
                ));
            }
            (None, _) => {
                return Err(PackError::new(
                    "file_missing",
                    Some(p),
                    format!("{p} is listed in [files] but missing from the pack."),
                ));
            }
            (Some(data), Some(hash)) if hex(&sha256(data)) != *hash => {
                return Err(PackError::new(
                    "hash_mismatch",
                    Some(p),
                    format!("{p} does not match its hash in [files]."),
                ));
            }
            _ => {}
        }
    }
    // 11. the entry script
    let entry = match &manifest.entry {
        Some(e) if !files.contains_key(e) => {
            return Err(PackError::new(
                "missing_entry",
                Some(e),
                format!("{e} is listed as entry but missing from the pack."),
            ));
        }
        Some(e) => Some(e.clone()),
        None => files
            .contains_key("scripts/main.lua")
            .then(|| "scripts/main.lua".to_string()),
    };
    Ok(CheckedPack {
        archive_sha256: sha256(bytes),
        content_hash: content_hash(&files),
        manifest,
        entry,
    })
}

/// Why a zone won't take a pack archive: it failed the archive checks, or
/// its manifest names another pack or version than its `[Packs]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListedError {
    /// The archive checks' answer.
    Check(PackError),
    /// The manifest's `pack_id` and `version`, which aren't the listed ones.
    Mismatch { pack_id: String, version: String },
}

impl fmt::Display for ListedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Check(e) => e.fmt(f),
            Self::Mismatch { pack_id, version } => write!(
                f,
                "manifest.toml says pack_id \"{pack_id}\" and version \"{version}\", not the ones [Packs] and the file name give."
            ),
        }
    }
}

impl std::error::Error for ListedError {}

impl ListedError {
    /// The spec's code, or `pack_mismatch` for a manifest naming another
    /// pack or version.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Check(e) => e.code,
            Self::Mismatch { .. } => "pack_mismatch",
        }
    }
}

/// What a zone runs on a pack archive before it serves or installs it: the
/// archive checks ([`ANY`] API and protocol), then the manifest's `pack_id`
/// and `version` must be `pack_id` and `version`, the ones its `[Packs]`
/// entry and file name (`<pack_id>-<version>.zip`) give.
///
/// It checks what the archive is, not who made it: a caller that installs
/// from a signed bundle or a published hash must compare
/// [`CheckedPack::archive_sha256`] with the hash it trusts itself.
///
/// [`ListedError::Mismatch`] (`pack_mismatch`) is the zone's own code; the
/// spec names this rule without a code.
pub fn check_listed(
    bytes: &[u8],
    pack_id: &str,
    version: &str,
) -> Result<CheckedPack, ListedError> {
    let pack = check_archive(bytes, ANY, ANY).map_err(ListedError::Check)?;
    if pack.manifest.pack_id != pack_id || pack.manifest.version != version {
        return Err(ListedError::Mismatch {
            pack_id: pack.manifest.pack_id,
            version: pack.manifest.version,
        });
    }
    Ok(pack)
}

// ---- signatures ---------------------------------------------------------------

/// Largest pack signature file, in bytes (spec, "Signature file").
pub const MAX_SIGNATURE: usize = 512;

/// A pack signature file's key and signature, as bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackSig {
    /// Ed25519 public key.
    pub key: [u8; 32],
    /// Ed25519 signature.
    pub sig: [u8; 64],
}

fn lower_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != 2 * N
        || !s
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

fn bad_signature_file() -> PackError {
    PackError::new(
        "bad_signature_file",
        None,
        "The signature file is not a pack signature.".into(),
    )
}

/// Reads a pack signature file (spec `pack-format`, "Signature file"):
/// exactly `pack-signature 1`, `key <64 hex>` and `sig <128 hex>`, each
/// ending in a line feed, lower-case hex, at most [`MAX_SIGNATURE`] bytes.
pub fn parse_pack_signature(text: &str) -> Result<PackSig, PackError> {
    if text.len() > MAX_SIGNATURE {
        return Err(bad_signature_file());
    }
    let body = text.strip_suffix('\n').ok_or_else(bad_signature_file)?;
    let lines: Vec<&str> = body.split('\n').collect();
    let [head, key, sig] = lines[..] else {
        return Err(bad_signature_file());
    };
    if head != "pack-signature 1" {
        return Err(bad_signature_file());
    }
    let key = key
        .strip_prefix("key ")
        .and_then(lower_hex::<32>)
        .ok_or_else(bad_signature_file)?;
    let sig = sig
        .strip_prefix("sig ")
        .and_then(lower_hex::<64>)
        .ok_or_else(bad_signature_file)?;
    Ok(PackSig { key, sig })
}

/// Verifies a pack signature file over `archive_sha256` against the
/// `trusted` keys (spec `pack-format`, "Verifying"), in the spec's order:
/// `bad_signature_file`, `untrusted_key`, `bad_signature`. Gives the key and
/// signature when it verifies.
///
/// A zone checks a `.pack.sig` it serves with the key the file carries as
/// the one trusted key (spec, "Where a signature travels"): that proves the
/// signature belongs to this archive, not that anyone should trust the key.
pub fn verify_pack_signature(
    archive_sha256: &[u8; 32],
    text: &str,
    trusted: &[[u8; 32]],
) -> Result<PackSig, PackError> {
    let s = parse_pack_signature(text)?;
    if !trusted.contains(&s.key) {
        return Err(PackError::new(
            "untrusted_key",
            None,
            "The pack is signed with a key that is not trusted here.".into(),
        ));
    }
    let message = format!("pack/1 sign\n{}\n", hex(archive_sha256));
    // ring's Ed25519 checks RFC 8032 5.1.7, refusing S at or above the group
    // order; the spec's `s-plus-order` vector holds it to that.
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, s.key)
        .verify(message.as_bytes(), &s.sig)
        .map_err(|_| {
            PackError::new(
                "bad_signature",
                None,
                "The signature does not match the pack.".into(),
            )
        })?;
    Ok(s)
}

/// A valid pack archive of `files` (pack path, contents), stored: a
/// manifest with `pack_id`, `version`, `api_version` 1, a name and a
/// description, `extra` (more manifest lines, written before `[files]`), and
/// `[files]` filled in. For tests and tools that need a pack the checks take.
pub fn build_archive(
    pack_id: &str,
    version: &str,
    extra: &str,
    files: &[(&str, &[u8])],
) -> Vec<u8> {
    let mut manifest = format!(
        "pack_id = \"{pack_id}\"\nversion = \"{version}\"\napi_version = 1\nname = \"{pack_id}\"\ndescription = \"A pack.\"\n{extra}"
    );
    if !manifest.ends_with('\n') {
        manifest.push('\n');
    }
    manifest.push_str("\n[files]\n");
    for (path, data) in files {
        manifest.push_str(&format!("\"{path}\" = \"{}\"\n", hex(&sha256(data))));
    }
    let mut all: Vec<(&str, &[u8])> = vec![("manifest.toml", manifest.as_bytes())];
    all.extend_from_slice(files);
    stored_zip(&all)
}

/// A zip of `files`, every entry stored (also how tests build feature
/// bundles).
pub fn stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in files {
        let crc = crc32fast::hash(data);
        let offset = out.len() as u32;
        let head = |sig: u32, central: bool| {
            let mut h = Vec::new();
            h.extend(sig.to_le_bytes());
            if central {
                h.extend(20u16.to_le_bytes()); // made by
            }
            h.extend(20u16.to_le_bytes()); // needed
            h.extend(0u16.to_le_bytes()); // flags
            h.extend(0u16.to_le_bytes()); // stored
            h.extend(0u32.to_le_bytes()); // time and date
            h.extend(crc.to_le_bytes());
            h.extend((data.len() as u32).to_le_bytes());
            h.extend((data.len() as u32).to_le_bytes());
            h.extend((name.len() as u16).to_le_bytes());
            h.extend(0u16.to_le_bytes()); // extra
            if central {
                h.extend([0u8; 6]); // comment length, disk, internal attributes
                h.extend(0u32.to_le_bytes()); // external attributes
                h.extend(offset.to_le_bytes());
            }
            h.extend(name.as_bytes());
            h
        };
        out.extend(head(0x0403_4b50, false));
        out.extend_from_slice(data);
        central.extend(head(0x0201_4b50, true));
    }
    let cd_offset = out.len() as u32;
    out.extend(&central);
    out.extend(0x0605_4b50u32.to_le_bytes());
    out.extend([0u8; 4]);
    out.extend((files.len() as u16).to_le_bytes());
    out.extend((files.len() as u16).to_le_bytes());
    out.extend((central.len() as u32).to_le_bytes());
    out.extend(cd_offset.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_built_archive_passes_and_is_what_it_says() {
        let zip = build_archive(
            "example.lights",
            "2.0.1",
            "cosmetic = true",
            &[("scripts/main.lua", b"-- lights")],
        );
        let pack = check_listed(&zip, "example.lights", "2.0.1").expect("passes");
        assert!(pack.manifest.cosmetic);
        assert_eq!(pack.entry.as_deref(), Some("scripts/main.lua"));
        assert_eq!(pack.archive_sha256, sha256(&zip));
    }

    #[test]
    fn the_listed_id_and_version_must_match_the_manifest() {
        let zip = build_archive("example.lights", "1.0.0", "", &[]);
        assert!(check_listed(&zip, "example.lights", "1.0.0").is_ok());
        for (id, version) in [
            ("example.light", "1.0.0"),
            ("example.lights", "1.0.1"),
            ("example.lights", "01.0.0"),
        ] {
            let e = check_listed(&zip, id, version).expect_err("mismatch");
            assert_eq!(e.code(), "pack_mismatch");
            assert_eq!(
                e,
                ListedError::Mismatch {
                    pack_id: "example.lights".into(),
                    version: "1.0.0".into()
                }
            );
        }
        // a failing archive reports the spec's code, before any id check
        let e = check_listed(b"not a zip", "example.lights", "1.0.0").expect_err("refused");
        assert_eq!(e.code(), "not_zip");
        assert_eq!(e.to_string(), "The pack is not a readable zip archive.");
    }

    #[test]
    fn an_archive_over_4_mib_is_refused_before_it_is_read() {
        let mut zip = build_archive("example.big", "1.0.0", "", &[]);
        assert!(check_archive(&zip, ANY, ANY).is_ok());
        zip.resize(MAX_ARCHIVE, 0); // the end record is no longer at the end: not a zip
        assert_eq!(check_archive(&zip, ANY, ANY).unwrap_err().code, "not_zip");
        zip.push(0);
        let e = check_archive(&zip, ANY, ANY).unwrap_err();
        assert_eq!(e.code, "too_large");
        assert_eq!(e.at, None);
        assert_eq!(
            e.message,
            "The pack is 4194305 bytes; packs may be at most 4 MiB (4194304 bytes)."
        );
    }

    #[test]
    fn a_zone_ignores_the_compatibility_gates() {
        let manifest = "pack_id = \"example.future\"\nversion = \"1.0.0\"\napi_version = 9\nname = \"F\"\ndescription = \"F\"\nmin_ext_protocol = 9\n";
        assert_eq!(
            check_manifest(manifest, 2, 1).unwrap_err().code,
            "api_unsupported"
        );
        assert_eq!(
            check_manifest(manifest, 9, 1).unwrap_err().code,
            "protocol_unsupported"
        );
        assert!(check_manifest(manifest, ANY, ANY).is_ok());
    }

    #[test]
    fn a_zone_takes_a_pack_for_a_newer_client() {
        let zip = build_archive("example.future", "1.0.0", "min_ext_protocol = 9", &[]);
        assert_eq!(
            check_archive(&zip, 1, 1).unwrap_err().code,
            "protocol_unsupported"
        );
        let pack = check_listed(&zip, "example.future", "1.0.0").expect("a zone serves it");
        assert_eq!(pack.manifest.min_ext_protocol, 9);
    }

    #[test]
    fn a_local_header_naming_another_file_is_corrupt() {
        let mut zip = build_archive("example.renamed", "1.0.0", "", &[("assets/a.txt", b"text")]);
        assert!(check_archive(&zip, ANY, ANY).is_ok());
        // the name is in the manifest's [files], the local header and the
        // directory, in that order: change the local header's
        let names: Vec<usize> = zip
            .windows(12)
            .enumerate()
            .filter(|(_, w)| *w == b"assets/a.txt")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(names.len(), 3);
        let at = names[1];
        zip[at + 7] = b'b';
        let e = check_archive(&zip, ANY, ANY).unwrap_err();
        assert_eq!((e.code, e.at.as_deref()), ("corrupt", Some("assets/a.txt")));
    }

    #[test]
    fn inflating_stops_one_byte_past_the_declared_size() {
        use std::io::Write;
        // 64 MiB of zeros deflates to about 64 KiB
        let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
        let chunk = vec![0u8; 1 << 20];
        for _ in 0..64 {
            e.write_all(&chunk).expect("deflate");
        }
        let bomb = e.finish().expect("deflate");
        assert!(bomb.len() < 1 << 20);
        let out = inflate_bounded(&bomb, 10).expect("valid deflate");
        assert_eq!(out.len(), 11, "at most the declared size plus one");
        // a stream that matches its size comes back whole
        let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(b"ten bytes!").expect("deflate");
        let ten = e.finish().expect("deflate");
        assert_eq!(
            inflate_bounded(&ten, 10).as_deref(),
            Some(&b"ten bytes!"[..])
        );
        assert_eq!(inflate_bounded(b"\xff\xff not deflate", 10), None);
    }

    #[test]
    fn a_cut_off_archive_is_refused_without_panicking() {
        let zip = build_archive(
            "example.cut",
            "1.0.0",
            "",
            &[("assets/a.txt", b"some text")],
        );
        for n in 0..zip.len() {
            assert!(check_archive(&zip[..n], ANY, ANY).is_err(), "cut at {n}");
        }
    }
}
