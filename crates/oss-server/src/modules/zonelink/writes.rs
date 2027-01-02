//! Owner writes (zone-link 0.4.0): an owned arena's owner changes some of
//! its settings, its map, its level files and a cosmetic pack from the site.
//! Pure, like [`super::arenas`]: the zone's side comes through
//! [`OwnerWorld`], and a write runs in three steps so the fetch can run off
//! the game thread:
//!
//! 1. [`begin`], on the game thread: every check before the fetch, the
//!    write counted against `WritesPerMinute`;
//! 2. [`fetch_and_check`], anywhere: the fetch's own rules and the file's
//!    checks, on bytes only;
//! 3. [`finish`], on the game thread again, in turn with the arena ops:
//!    the record checked again, the pack's conflicts, then the write and its
//!    `changed` event.
//!
//! The script ops (zone-link 0.27.0) run here too: the three that read
//! answer in [`begin`], as `arena_content` does, and the four that write
//! fetch nothing, so they go from [`begin`] to [`finish`] at once.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

use serde_json::{Map, Value, json};

use super::arenas::{self, ArenaWorld, Book, Event, Kind, SCOPE, State};
use super::proto::{ErrorObj, Frame};
use crate::modules::features::graphics::{self, PickRequest};

/// The owner writes and `arena_content`, in the order of the spec's
/// headings, with the timer ops (zone-link 0.32.0) last: `zone_info` lists
/// those after the owner feature ops ([`super::ops::all_ops`]).
pub const OPS: &[&str] = &[
    "set_arena_settings",
    "set_arena_map",
    "add_arena_file",
    "remove_arena_file",
    "set_arena_pack",
    "arena_content",
    "list_arena_scripts",
    "get_arena_script",
    "set_arena_script",
    "remove_arena_script",
    "set_arena_script_enabled",
    "arena_script_log",
    "wipe_arena_script_data",
    "get_arena_timers",
    "set_arena_timers",
    ZONE_PACKS_READ,
];

/// `arena_zone_packs` (zone-link 0.41.0): answered with the owner writes'
/// checks, and listed by `zone_info` before `set_arena_zone_pack`
/// ([`super::ops::all_ops`]).
pub const ZONE_PACKS_READ: &str = "arena_zone_packs";

/// The script ops (zone-link 0.27.0) that only read.
pub const SCRIPT_READS: &[&str] = &["list_arena_scripts", "get_arena_script", "arena_script_log"];

/// The owner writes a co-moderator of an active record may use as its
/// owner does (zone-link 0.10.0): the others upload or decide.
pub const COMOD_OPS: &[&str] = &["set_arena_settings", "arena_content"];

/// The owner feature ops (zone-link 0.5.0), in the order of the spec's
/// headings, with since 0.41.0 `set_arena_zone_pack`, a zone pack's look
/// for the arena.
pub const FEATURE_OPS: &[&str] = &[
    "install_arena_feature",
    "set_arena_feature_settings",
    "set_arena_feature_graphics",
    "set_arena_zone_pack",
    "remove_arena_feature",
];

/// The kinds of owner write, in the order `zone_info` lists them: since
/// 0.41.0 `look`, which allows `set_arena_zone_pack`.
pub const KINDS: &[&str] = &[
    "settings", "map", "files", "pack", "bots", "scripts", "timers", "look",
];

/// The whole fetch of an owner's file, redirects included.
pub const FETCH_SECONDS: u64 = 30;
/// Largest pack (pack-format's limit).
pub const PACK_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Largest total a level file may unpack to.
pub const LVZ_MAX_UNPACKED: u64 = 16 * 1024 * 1024;
/// Most changes in one `set_arena_settings`.
const MAX_CHANGES: usize = 64;
/// Longest setting value.
const MAX_VALUE: usize = 1024;
/// Longest url.
const MAX_URL: usize = 2048;

// ---- policy ------------------------------------------------------------------

/// An owner setting's type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ty {
    /// A whole number from `min` to `max`.
    Int { min: i64, max: i64 },
    /// Text of at most `max` characters, no control characters.
    Text { max: usize },
    /// `0` or `1` (zone-link 0.14.0).
    Bool,
    /// One of the options, compared exactly (zone-link 0.14.0).
    Choice(Vec<String>),
}

impl Ty {
    fn json(&self) -> Value {
        match self {
            Ty::Int { min, max } => json!({"type": "int", "min": min, "max": max}),
            Ty::Text { max } => json!({"type": "text", "max": max}),
            Ty::Bool => json!({"type": "bool"}),
            Ty::Choice(options) => json!({"type": "choice", "options": options}),
        }
    }

    /// Whether `v` fits.
    pub fn fits(&self, v: &str) -> bool {
        match self {
            Ty::Int { min, max } => int_value(v).is_some_and(|n| (*min..=*max).contains(&n)),
            Ty::Text { max } => v.chars().count() <= *max && !v.chars().any(char::is_control),
            Ty::Bool => v == "0" || v == "1",
            Ty::Choice(options) => options.iter().any(|o| o == v),
        }
    }
}

/// Whether `section:key = value` reads back from the arena's `owner.conf`
/// as that one setting, and nothing more. The configuration reader joins a
/// line that ends in `\` to the next, so a value ending in one would
/// swallow the line after it (another setting, the map, the level files),
/// and it reads a physical line of at most
/// [`MAX_LINE`](crate::config::app::MAX_LINE) − 1 bytes, the rest starting
/// a line of its own. `owner.conf` is written as Latin-1, one byte a
/// character, with `=` and `\` escaped: so the line, the newline included,
/// holds at most `MAX_LINE - 1` of those, and the value doesn't end in
/// `\`. (A value the link takes, at most 1024 characters, is far below the
/// length; it is checked all the same, since a module's write is not bound
/// by the link's.) And `Section:Key` is at most [`ALL_KEY_MAX`], which the
/// reader keeps whole: a longer key would be read as a shorter one.
pub fn owner_conf_line_fits(section: &str, key: &str, value: &str) -> bool {
    let escaped = |t: &str| {
        t.chars()
            .map(|c| if matches!(c, '\\' | '=') { 2 } else { 1 })
            .sum::<usize>()
    };
    let line = escaped(section) + 1 + escaped(key) + " = ".len() + escaped(value) + 1;
    // a longer `Section:Key` is cut short where it is read (ALL_KEY_MAX)
    section.len() + 1 + key.len() <= ALL_KEY_MAX
        && line < crate::config::app::MAX_LINE
        && !value.ends_with('\\')
}

/// A choice's options: `a|b|c`, 2–32 options of 1–64 of `A–Z a–z 0–9 _ - .`,
/// none twice.
fn choice_options(word: &str) -> Option<Vec<String>> {
    let options: Vec<String> = word.split('|').map(str::to_owned).collect();
    let ok = (2..=32).contains(&options.len())
        && options.iter().all(|o| {
            (1..=64).contains(&o.len())
                && o.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        })
        && options
            .iter()
            .enumerate()
            .all(|(i, o)| !options[..i].contains(o));
    ok.then_some(options)
}

/// An int value: an optional `-`, then `0` or a digit 1–9 and more digits;
/// `-0` is not one.
pub fn int_value(s: &str) -> Option<i64> {
    let digits = s.strip_prefix('-').unwrap_or(s);
    let ok = !digits.is_empty()
        && digits.len() <= 12
        && digits.bytes().all(|b| b.is_ascii_digit())
        && (digits == "0" || !digits.starts_with('0'))
        && s != "-0";
    if !ok {
        return None;
    }
    s.parse().ok()
}

/// One entry of `OwnerSettings`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerSetting {
    /// As the entry writes it.
    pub section: String,
    /// As the entry writes it.
    pub key: String,
    pub ty: Ty,
    /// The operator's words for players (zone-link 0.14.0,
    /// `[OwnerSettingText]`), each `None` when not set.
    pub label: Option<String>,
    pub help: Option<String>,
    pub group: Option<String>,
}

impl OwnerSetting {
    fn is(&self, section: &str, key: &str) -> bool {
        self.section.eq_ignore_ascii_case(section) && self.key.eq_ignore_ascii_case(key)
    }

    /// Whether `v` fits: its type, and [`owner_conf_line_fits`], so that
    /// the value reads back as one setting.
    pub fn fits(&self, v: &str) -> bool {
        self.ty.fits(v) && owner_conf_line_fits(&self.section, &self.key, v)
    }

    /// As `zone_info` reports it, or `arena_content` with `value`.
    fn json(&self, value: Option<Option<String>>) -> Value {
        let mut o = json!({"section": self.section, "key": self.key, "type": self.ty.json()});
        for (name, v) in [
            ("label", &self.label),
            ("help", &self.help),
            ("group", &self.group),
        ] {
            if let Some(v) = v {
                o[name] = v.clone().into();
            }
        }
        if let Some(value) = value {
            o["value"] = json!(value);
        }
        o
    }
}

/// A section or key: 1–64 of `A–Z a–z 0–9 _ -`.
pub fn is_word(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn owner_setting(entry: &str) -> Option<OwnerSetting> {
    let mut words = entry.split_whitespace();
    let (section, key) = words.next()?.split_once(':')?;
    if !is_word(section) || !is_word(key) {
        return None;
    }
    let ty = match words.next()? {
        "int" => {
            let min = int_value(words.next()?)?;
            let max = int_value(words.next()?)?;
            let range = i64::from(i32::MIN)..=i64::from(i32::MAX);
            if !range.contains(&min) || !range.contains(&max) || min > max {
                return None;
            }
            Ty::Int { min, max }
        }
        "text" => {
            let max = int_value(words.next()?)?;
            if !(1..=1024).contains(&max) {
                return None;
            }
            Ty::Text { max: max as usize }
        }
        "bool" => Ty::Bool,
        "choice" => Ty::Choice(choice_options(words.next()?)?),
        _ => return None,
    };
    if words.next().is_some() {
        return None;
    }
    Some(OwnerSetting {
        section: section.to_owned(),
        key: key.to_owned(),
        ty,
        label: None,
        help: None,
        group: None,
    })
}

/// The last `OwnerSettings` key a zone reads (zone-link 0.31.0):
/// `OwnerSettings16`.
pub const OWNER_SETTINGS_KEYS: usize = 16;

/// The entries of the owner settings keys (zone-link 0.31.0, "Several
/// keys"), each with the key it came from, in order: `OwnerSettings`, then
/// `OwnerSettings2` to `OwnerSettings16`, as one list. Reading stops at the
/// first absent key (with `OwnerSettings` absent, none is read); an empty
/// key is present and adds nothing. A key present past the stop is not
/// read, and `warn` says so; for the keys never read at all, see
/// [`unread_owner_settings_keys`].
pub fn owner_settings_entries(
    get: &impl Fn(&str) -> Option<String>,
    warn: &mut Vec<String>,
) -> Vec<(String, String)> {
    let name = |n: usize| match n {
        1 => "OwnerSettings".to_owned(),
        n => format!("OwnerSettings{n}"),
    };
    let mut entries = Vec::new();
    let mut stop: Option<String> = None;
    for n in 1..=OWNER_SETTINGS_KEYS {
        let key = name(n);
        match (&stop, get(&key)) {
            (None, Some(text)) => entries.extend(
                text.split(',')
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
                    .map(|e| (key.clone(), e.to_owned())),
            ),
            (None, None) => stop = Some(key),
            (Some(at), Some(_)) => warn.push(format!(
                "Arenas:{key} is not read: {at} is absent, and the owner settings stop there"
            )),
            (Some(_), None) => {}
        }
    }
    entries
}

/// The sections every key of which is a locked setting (zone-link 0.27.0),
/// lower-case: the policy's (`Arenas`) among them.
const LOCKED_SECTIONS: &[&str] = &[
    "packs",
    "modules",
    "lua",
    "npc",
    "grants",
    "security",
    "features",
    "zonelink",
    "ownersettingtext",
    "arenas",
    "ledger",
];

/// The start, lower-case, of the sections every key of which is a locked
/// setting: `Ledger.<module>`, a Lua module's ledger access.
const LOCKED_SECTION_PREFIXES: &[&str] = &["ledger."];

/// Whether `section`/`key` of an arena is a locked setting (zone-link
/// 0.27.0): never an owner setting, and missing to its owner scripts.
/// `modules` are the modules the arena runs, any case: a section named
/// after one is locked. So is a denied setting ([`super::ops::denied`]),
/// every key of the sections `Packs`, `Modules`, `Lua`, `Npc`, `Grants`,
/// `Security`, `Features`, `ZoneLink`, `OwnerSettingText`, `Arenas` and
/// `Ledger` and of every `Ledger.<module>` section, and every key whose
/// name holds `password`, `passwd`, `secret` or `token`. This zone keeps what its other ops change (controls, bots,
/// co-mods and the rest) outside the arena's configuration, except the
/// pack and features, whose sections are locked already.
pub fn locked_setting<S: AsRef<str>>(section: &str, key: &str, modules: &[S]) -> bool {
    super::ops::denied(section, key)
        || LOCKED_SECTIONS
            .iter()
            .any(|s| section.eq_ignore_ascii_case(s))
        || LOCKED_SECTION_PREFIXES.iter().any(|p| {
            section
                .get(..p.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(p))
        })
        || modules
            .iter()
            .any(|m| section.eq_ignore_ascii_case(m.as_ref()))
        || super::ops::secret_key(key)
}

/// A warning for each of `keys` (the `[Arenas]` section's keys, as written)
/// that is `OwnerSettings` and a number the zone never reads (zone-link
/// 0.31.0): `OwnerSettings1`, any number above 16 such as `OwnerSettings17`
/// or `OwnerSettings100`, and a number not written plainly, such as
/// `OwnerSettings02` or `OwnerSettings0`. In key order.
pub fn unread_owner_settings_keys<'a>(keys: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let read = |n: &str| {
        !n.starts_with('0')
            && n.parse::<usize>()
                .is_ok_and(|n| (2..=OWNER_SETTINGS_KEYS).contains(&n))
    };
    let mut keys: Vec<&str> = keys
        .into_iter()
        .filter(|k| {
            k.get(.."OwnerSettings".len())
                .is_some_and(|p| p.eq_ignore_ascii_case("OwnerSettings"))
                && k.get("OwnerSettings".len()..).is_some_and(|n| {
                    !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && !read(n)
                })
        })
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys.into_iter()
        .map(|key| {
            format!(
                "Arenas:{key} is never read: the owner settings go on in OwnerSettings2 to OwnerSettings{OWNER_SETTINGS_KEYS}"
            )
        })
        .collect()
}

/// What the zone lets owners write (`[Arenas]`, since 0.4.0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerPolicy {
    /// `OwnerWrites`, in [`KINDS`] order.
    pub writes: Vec<&'static str>,
    /// `OwnerSettings`, and since 0.31.0 `OwnerSettings2` to
    /// `OwnerSettings16` joined to it ([`owner_settings_entries`]): the
    /// typed entries.
    pub settings: Vec<OwnerSetting>,
    /// `OwnerSettings` begins with `all` (0.27.0, "Every setting"): every
    /// setting that is not locked is an owner setting, one no typed entry
    /// names being `text 1024` ([`ArenaOwnerSettings`]).
    pub settings_all: bool,
    /// With [`OwnerPolicy::settings_all`], the owner setting text
    /// (`[OwnerSettingText]`) of settings no typed entry names, each a
    /// `text 1024` setting as the text's key writes it.
    pub all_text: Vec<OwnerSetting>,
    /// `WritesPerMinute`.
    pub writes_per_minute: u32,
    /// `MapMaxBytes`.
    pub map_max_bytes: u64,
    /// `FilesMax`.
    pub files_max: u32,
    /// `FileMaxBytes`.
    pub file_max_bytes: u64,
    /// `Sources`, as origins.
    pub sources: Vec<String>,
    /// `FeaturesMax` (0.5.0): the most owner features one arena may have.
    pub features_max: u32,
    /// `OwnerScripts` is `on` (0.27.0); see [`OwnerPolicy::scripts_on`].
    pub owner_scripts: bool,
    /// `ScriptStoreMaxBytes` (0.27.0).
    pub script_store_max_bytes: u64,
    /// `TimersMax` (0.32.0): the most timers one arena may have.
    pub timers_max: u32,
}

impl OwnerPolicy {
    /// The owner policy from the settings' text, with a warning for each
    /// value or entry the zone ignores.
    pub fn from_settings(get: impl Fn(&str) -> Option<String>) -> (Self, Vec<String>) {
        let mut warn = Vec::new();
        let mut writes = Vec::new();
        for e in get("OwnerWrites")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|e| !e.is_empty())
        {
            match KINDS.iter().find(|k| k.eq_ignore_ascii_case(e)) {
                Some(k) => writes.push(*k),
                None => warn.push(format!(
                    "Arenas:OwnerWrites entry {e:?} is not settings, map, files, pack, bots, scripts or timers: ignored"
                )),
            }
        }
        let writes = KINDS
            .iter()
            .copied()
            .filter(|k| writes.contains(k))
            .collect();
        let mut settings: Vec<OwnerSetting> = Vec::new();
        let mut settings_all = false;
        for (i, (key, e)) in owner_settings_entries(&get, &mut warn)
            .into_iter()
            .enumerate()
        {
            // only OwnerSettings' own first word (0.27.0): with OwnerSettings
            // empty, the first entry read is another key's, and not all
            if e.eq_ignore_ascii_case("all") {
                if i == 0 && key == "OwnerSettings" {
                    settings_all = true;
                } else {
                    warn.push(format!(
                        "Arenas:{key} entry {e:?}: all is read only as the first word of OwnerSettings: ignored"
                    ));
                }
                continue;
            }
            match owner_setting(&e) {
                None => warn.push(format!(
                    "Arenas:{key} entry {e:?} is not section:key int <min> <max>, text <max>, bool or choice <a|b|...>: ignored"
                )),
                Some(s) if super::ops::denied(&s.section, &s.key) => warn.push(format!(
                    "Arenas:{key} entry {e:?} is a setting the link never touches: ignored"
                )),
                Some(s) if s.section.eq_ignore_ascii_case("packs") => warn.push(format!(
                    "Arenas:{key} entry {e:?}: an arena's packs change only through set_arena_pack: ignored"
                )),
                Some(s) if locked_setting::<&str>(&s.section, &s.key, &[]) => warn.push(format!(
                    "Arenas:{key} entry {e:?} is a locked setting, never an owner setting: ignored"
                )),
                Some(s) if s.section.len() + 1 + s.key.len() > ALL_KEY_MAX => warn.push(format!(
                    "Arenas:{key} entry {e:?}: section:key is longer than {ALL_KEY_MAX} characters, which owner.conf would cut short: ignored"
                )),
                Some(s) if settings.iter().any(|o| o.is(&s.section, &s.key)) => warn.push(format!(
                    "Arenas:{key} entry {e:?} repeats an earlier one: ignored"
                )),
                Some(s) => settings.push(s),
            }
        }
        let mut num = |key: &str, default: u64, max: u64| match get(key) {
            None => default,
            Some(v) => match v.trim().parse::<u64>() {
                Ok(n) if n <= max => n,
                _ => {
                    warn.push(format!(
                        "Arenas:{key} {v:?} is not a whole number from 0 to {max}: using {default}"
                    ));
                    default
                }
            },
        };
        let writes_per_minute = num("WritesPerMinute", 20, 65535) as u32;
        let map_max_bytes = num("MapMaxBytes", 2_097_152, 2_097_152);
        let files_max = num("FilesMax", 10, 65535) as u32;
        let file_max_bytes = num("FileMaxBytes", 5_242_880, 8_388_608);
        let features_max = num("FeaturesMax", 5, 64) as u32;
        let timers_max = num(
            "TimersMax",
            super::timers::TIMERS_MAX_DEFAULT,
            super::timers::MAX_TIMERS as u64,
        ) as u32;
        let script_store_max_bytes = num(
            "ScriptStoreMaxBytes",
            super::scripts::STORE_MAX_DEFAULT,
            super::scripts::STORE_MAX_LIMIT,
        );
        let owner_scripts = match get("OwnerScripts") {
            None => false,
            Some(v) => match v.trim().to_ascii_lowercase().as_str() {
                "on" => true,
                "off" => false,
                _ => {
                    warn.push(format!(
                        "Arenas:OwnerScripts {v:?} is neither on nor off: owner scripts are off"
                    ));
                    false
                }
            },
        };
        let (sources, bad) = super::features::sources(get("Sources").as_deref());
        for b in bad {
            warn.push(format!(
                "Arenas:Sources entry {b:?} is not an https origin: ignored"
            ));
        }
        (
            Self {
                writes,
                settings,
                settings_all,
                all_text: Vec::new(),
                writes_per_minute,
                map_max_bytes,
                files_max,
                file_max_bytes,
                sources,
                features_max,
                owner_scripts,
                script_store_max_bytes,
                timers_max,
            },
            warn,
        )
    }

    /// Drops what the zone's own modules lock in every arena (0.27.0): a
    /// typed entry or owner setting text for a section named after one of
    /// `modules`, with a warning for each, so `zone_info` never offers a
    /// setting every arena refuses. Call it after [`OwnerPolicy::read_text`].
    pub fn drop_module_sections<S: AsRef<str>>(&mut self, modules: &[S]) -> Vec<String> {
        let module = |section: &str| {
            modules
                .iter()
                .find(|m| m.as_ref().eq_ignore_ascii_case(section))
                .map(|m| m.as_ref().to_owned())
        };
        let mut warn = Vec::new();
        self.settings.retain(|s| match module(&s.section) {
            Some(m) => {
                warn.push(format!(
                    "Arenas:OwnerSettings entry for {}:{}: [{}] is the section of the zone's module {m}, a locked setting, never an owner setting: ignored",
                    s.section, s.key, s.section
                ));
                false
            }
            None => true,
        });
        self.all_text.retain(|s| match module(&s.section) {
            Some(m) => {
                warn.push(format!(
                    "OwnerSettingText for {}.{}: [{}] is the section of the zone's module {m}, a locked setting: ignored",
                    s.section, s.key, s.section
                ));
                false
            }
            None => true,
        });
        warn
    }

    /// Reads the owner setting text (zone-link 0.14.0): `entries` are the
    /// keys and values of `[OwnerSettingText]`, each key
    /// `<section>.<key>.<Label|Help|Group>`. Returns a warning for each one
    /// the zone ignores.
    pub fn read_text<'a>(
        &mut self,
        entries: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Vec<String> {
        let mut warn = Vec::new();
        for (k, v) in entries {
            let parts: Vec<&str> = k.split('.').collect();
            let v = v.trim();
            let typed = parts.len() == 3 && self.settings.iter().any(|s| s.is(parts[0], parts[1]));
            // with all (0.27.0), any setting that may be an owner setting;
            // one a module's section locks is left out where it is listed
            let any = !typed
                && self.settings_all
                && parts.len() == 3
                && is_word(parts[0])
                && is_word(parts[1])
                && parts[0].len() + 1 + parts[1].len() <= ALL_KEY_MAX
                && !locked_setting::<&str>(parts[0], parts[1], &[]);
            if any && !self.all_text.iter().any(|s| s.is(parts[0], parts[1])) {
                self.all_text.push(OwnerSetting {
                    section: parts[0].to_owned(),
                    key: parts[1].to_owned(),
                    ty: Ty::Text { max: ALL_TEXT_MAX },
                    label: None,
                    help: None,
                    group: None,
                });
            }
            let list = if typed {
                &mut self.settings
            } else {
                &mut self.all_text
            };
            let Some(s) = (typed || any)
                .then(|| list.iter_mut().find(|s| s.is(parts[0], parts[1])))
                .flatten()
            else {
                warn.push(format!(
                    "OwnerSettingText:{k} is not <section>.<key>.<Label|Help|Group> of an owner setting: ignored"
                ));
                continue;
            };
            let (slot, max) = match parts[2].to_ascii_lowercase().as_str() {
                "label" => (&mut s.label, 40),
                "help" => (&mut s.help, 300),
                "group" => (&mut s.group, 32),
                _ => {
                    warn.push(format!(
                        "OwnerSettingText:{k} ends in neither Label, Help nor Group: ignored"
                    ));
                    continue;
                }
            };
            let n = v.chars().count();
            if !(1..=max).contains(&n) || v.chars().any(char::is_control) {
                warn.push(format!(
                    "OwnerSettingText:{k} is not 1 to {max} characters without control characters: ignored"
                ));
                continue;
            }
            *slot = Some(v.to_owned());
        }
        warn
    }

    /// The members `zone_info`'s `arenas` gains.
    pub fn report(&self, into: &mut Value) {
        into["owner_writes"] = json!(self.writes);
        into["owner_settings"] = self.settings.iter().map(|s| s.json(None)).collect();
        into["owner_settings_all"] = self.settings_all.into();
        into["writes_per_minute"] = self.writes_per_minute.into();
        into["map_max_bytes"] = self.map_max_bytes.into();
        into["files_max"] = self.files_max.into();
        into["file_max_bytes"] = self.file_max_bytes.into();
        into["sources"] = json!(self.sources);
        into["features_max"] = self.features_max.into();
        into["owner_scripts"] = if self.scripts_on() { "on" } else { "off" }.into();
        into["script_store_max_bytes"] = self.script_store_max_bytes.into();
        into["timers_max"] = self.timers_max.into();
    }

    /// Owner scripts are on (0.27.0): `OwnerScripts` is `on` and
    /// `OwnerWrites` names `scripts`.
    pub fn scripts_on(&self) -> bool {
        self.owner_scripts && self.allows("scripts")
    }

    fn allows(&self, kind: &str) -> bool {
        self.writes.contains(&kind)
    }

    fn setting(&self, section: &str, key: &str) -> Option<&OwnerSetting> {
        self.settings.iter().find(|s| s.is(section, key))
    }
}

/// The most characters a setting that is an owner setting only by `all`
/// takes (0.27.0): its type is `text 1024`.
pub const ALL_TEXT_MAX: usize = 1024;

/// The longest `Section:Key` a setting that is an owner setting only by
/// `all` may have: the arena's configuration keeps 63 bytes of a line's
/// key, and the owner's values are written `Section:Key = value`, the
/// space before `=` among them.
pub const ALL_KEY_MAX: usize = crate::config::file::MAX_KEY_LEN - 2;

/// The most values an arena's owner may hold for settings that are owner
/// settings only by `all`, so an owner can't grow the arena's
/// configuration without end: a change past it is `limit_reached`, with
/// `limit` `settings`.
pub const ALL_SET_MAX: usize = 1024;

/// The owner settings of one arena: the policy's typed entries and, with
/// `all` (0.27.0, "Every setting"), each other setting, less the arena's
/// locked settings.
pub struct ArenaOwnerSettings<'a> {
    policy: &'a OwnerPolicy,
    /// The modules the arena's locked settings count
    /// ([`Content::lock_modules`]); empty when the zone can't say.
    modules: &'a [String],
    /// [`Self::modules`] is every one, so `all` may add settings.
    all_open: bool,
    /// The arena's own configuration, in its order.
    cfg: &'a [(String, String, String)],
}

impl<'a> ArenaOwnerSettings<'a> {
    /// `OwnerSettings` begins with `all`, whether or not it opens anything
    /// in this arena now ([`Self::all_open`]).
    pub fn all_configured(&self) -> bool {
        self.policy.settings_all
    }

    /// The owner settings of the arena whose content is `c` (`None`: the
    /// arena has none yet).
    pub fn new(policy: &'a OwnerPolicy, c: Option<&'a Content>) -> Self {
        let lock = c.and_then(|c| c.lock_modules.as_ref());
        Self {
            policy,
            modules: lock.map_or(&[], |l| &l.modules),
            all_open: policy.settings_all && lock.is_some_and(|l| l.complete),
            cfg: c.map_or(&[], |c| &c.settings),
        }
    }

    /// Whether `all` makes settings beyond the typed entries owner settings
    /// here: it is written, and the arena's modules are known.
    pub fn all_open(&self) -> bool {
        self.all_open
    }

    fn locked(&self, section: &str, key: &str) -> bool {
        locked_setting(section, key, self.modules)
    }

    /// The owner setting `section`/`key` names, with its section and key as
    /// results write them, or `None` when it is not one.
    pub fn setting(&self, section: &str, key: &str) -> Option<OwnerSetting> {
        if self.locked(section, key) {
            return None;
        }
        if let Some(s) = self.policy.setting(section, key) {
            return Some(s.clone());
        }
        // a longer `Section:Key` would never take effect (ALL_KEY_MAX)
        if !self.all_open
            || !is_word(section)
            || !is_word(key)
            || section.len() + 1 + key.len() > ALL_KEY_MAX
        {
            return None;
        }
        // as the arena's configuration writes it, else as asked
        let (section, key) = self
            .cfg
            .iter()
            .find(|(s, k, _)| s.eq_ignore_ascii_case(section) && k.eq_ignore_ascii_case(key))
            .map_or((section, key), |(s, k, _)| (s.as_str(), k.as_str()));
        let text = self.policy.all_text.iter().find(|t| t.is(section, key));
        Some(OwnerSetting {
            section: section.to_owned(),
            key: key.to_owned(),
            ty: Ty::Text { max: ALL_TEXT_MAX },
            label: text.and_then(|t| t.label.clone()),
            help: text.and_then(|t| t.help.clone()),
            group: text.and_then(|t| t.group.clone()),
        })
    }

    /// The typed entries that are owner settings here, in `OwnerSettings`
    /// order: each but a locked one.
    pub fn typed(&self) -> Vec<&'a OwnerSetting> {
        self.policy
            .settings
            .iter()
            .filter(|s| !self.locked(&s.section, &s.key))
            .collect()
    }

    /// The owner settings `arena_content` lists: the typed entries in
    /// `OwnerSettings` order, then with `all` each other setting the
    /// arena's configuration has, in its order.
    pub fn listed(&self) -> Vec<OwnerSetting> {
        let mut out: Vec<OwnerSetting> = self.typed().into_iter().cloned().collect();
        if self.all_open {
            for (section, key, _) in self.cfg {
                if out.iter().any(|o| o.is(section, key)) {
                    continue;
                }
                if let Some(s) = self.setting(section, key) {
                    out.push(s);
                }
            }
        }
        out
    }

    /// The arena's own value of `s`, if its configuration has one.
    pub fn value(&self, s: &OwnerSetting) -> Option<String> {
        self.cfg
            .iter()
            .find(|(sec, key, _)| s.is(sec, key))
            .map(|(_, _, v)| v.clone())
    }
}

// ---- files -------------------------------------------------------------------

/// A file name: 1–32 of `a–z 0–9 _ -` and `.<ext>`, in lower case.
pub fn file_name(s: &str, ext: &str) -> Option<String> {
    let lower = s.to_ascii_lowercase();
    let stem = lower.strip_suffix(ext)?.strip_suffix('.')?;
    ((1..=32).contains(&stem.len())
        && stem
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'))
    .then_some(lower)
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// The map check: an optional tileset, then whole 4-byte tiles, each in the
/// map and not tile 0.
pub fn check_map(b: &[u8]) -> bool {
    let start = if b.starts_with(b"BM") {
        match u32_at(b, 2) {
            Some(n) if n >= 14 && n as usize <= b.len() => n as usize,
            _ => return false,
        }
    } else {
        0
    };
    let tiles = &b[start..];
    let (whole, rest) = tiles.as_chunks::<4>();
    rest.is_empty()
        && whole.iter().all(|t| {
            let v = u32::from_le_bytes(*t);
            (v & 0xFFF) <= 1023 && ((v >> 12) & 0xFFF) <= 1023 && (v >> 24) != 0
        })
}

/// The level file check: the headers first (count, names, lengths, nothing
/// after the last section, at most 16 MiB unpacked in all), then each
/// section's zlib stream unpacked, never past its stated length.
pub fn check_lvz(b: &[u8]) -> bool {
    if !b.starts_with(b"CONT") {
        return false;
    }
    let Some(count) = u32_at(b, 4) else {
        return false;
    };
    if !(1..=1024).contains(&count) {
        return false;
    }
    let mut at = 8usize;
    let mut sections = Vec::new();
    let mut total = 0u64;
    for _ in 0..count {
        if b.get(at..at + 4) != Some(b"CONT") {
            return false;
        }
        let (Some(unpacked), Some(_time), Some(packed)) =
            (u32_at(b, at + 4), u32_at(b, at + 8), u32_at(b, at + 12))
        else {
            return false;
        };
        at += 16;
        let Some(end) = b[at.min(b.len())..].iter().position(|&c| c == 0) else {
            return false;
        };
        if end > 255 {
            return false;
        }
        let name = &b[at..at + end];
        if name
            .iter()
            .any(|&c| c < 0x20 || c == b'/' || c == b'\\' || c == b':')
            || name == b"."
            || name == b".."
        {
            return false;
        }
        at += end + 1;
        let Some(data_end) = at.checked_add(packed as usize).filter(|&e| e <= b.len()) else {
            return false;
        };
        sections.push((at, data_end, u64::from(unpacked)));
        total += u64::from(unpacked);
        at = data_end;
    }
    if at != b.len() || total > LVZ_MAX_UNPACKED {
        return false;
    }
    sections
        .into_iter()
        .all(|(from, to, unpacked)| inflates_to(&b[from..to], unpacked))
}

/// Whether `data` is exactly one complete zlib stream that unpacks to
/// exactly `len` bytes; it never unpacks more than `len + 1`.
fn inflates_to(data: &[u8], len: u64) -> bool {
    let mut d = flate2::bufread::ZlibDecoder::new(data);
    let mut out = Vec::new();
    if (&mut d).take(len + 1).read_to_end(&mut out).is_err() || out.len() as u64 != len {
        return false;
    }
    // the stream must end here, with nothing after it
    let mut probe = [0u8; 1];
    matches!(d.read(&mut probe), Ok(0)) && d.into_inner().is_empty()
}

/// A file as `arena_content` shows it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileInfo {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

impl FileInfo {
    /// The info of `data` named `name`.
    pub fn of(name: &str, data: &[u8]) -> Self {
        Self {
            name: name.to_owned(),
            size: data.len() as u64,
            sha256: crate::modules::pack_archive::hex(&crate::modules::pack_archive::sha256(data)),
        }
    }

    fn json(&self) -> Value {
        json!({"name": self.name, "size": self.size, "sha256": self.sha256})
    }
}

/// An owner pack.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PackInfo {
    pub id: String,
    pub version: String,
    pub sha256: String,
}

impl PackInfo {
    fn json(&self) -> Value {
        json!({"id": self.id, "version": self.version, "sha256": self.sha256})
    }

    /// The archive name the zone serves it under.
    pub fn archive(&self) -> String {
        format!("{}-{}.zip", self.id, self.version)
    }
}

/// What an arena holds that owner writes touch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Content {
    /// The arena's own configuration: (section, key, value).
    pub settings: Vec<(String, String, String)>,
    pub map: Option<FileInfo>,
    pub pending_map: Option<FileInfo>,
    /// Names of the arena's level files that are not owner files.
    pub level_files: Vec<String>,
    /// The owner files, in the order they were first added.
    pub owner_files: Vec<FileInfo>,
    /// Ids of the other packs the arena lists.
    pub packs: Vec<String>,
    pub owner_pack: Option<PackInfo>,
    /// The modules the arena's locked settings count (0.27.0): a section
    /// named after one is locked. `None` when the zone can't say, so `all`
    /// adds no owner setting.
    pub lock_modules: Option<LockModules>,
    /// The level-file line the owner files are written on, to tell whether
    /// one more still fits on it.
    pub level_files_line: LevelFilesLine,
}

/// The line an owned arena's level files are written on in its owner
/// settings file: `<section>:LevelFiles = <the arena's own entries>,<dir>/<owner
/// file>,...`. The configuration reader reads a line of at most
/// [`MAX_LINE`](crate::config::app::MAX_LINE) − 1 bytes, and would read
/// what is past that as a line of its own, so every owner file must fit on
/// it with the arena's own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LevelFilesLine {
    /// `General` or `Misc`, whichever the arena reads its level files from.
    pub section: String,
    /// The arena's own entries, as its configuration lists them.
    pub others: Vec<String>,
    /// The folder the owner files are listed under.
    pub dir: String,
}

impl LevelFilesLine {
    /// The line's value with `names` as the owner files, in that order.
    pub fn value<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> String {
        self.others
            .iter()
            .cloned()
            .chain(names.into_iter().map(|n| format!("{}/{n}", self.dir)))
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Whether the line, with `names` as the owner files, reads back whole
    /// ([`owner_conf_line_fits`]).
    pub fn fits<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> bool {
        owner_conf_line_fits(&self.section, "LevelFiles", &self.value(names))
    }

    /// Whether one more owner file, `file`, fits after `files`.
    fn fits_another(&self, files: &[FileInfo], file: &str) -> bool {
        self.fits(files.iter().map(|f| f.name.as_str()).chain([file]))
    }
}

/// The refusal for an arena that has as many owner files as it may: its
/// `FilesMax`, or as many as its level-file line holds.
fn files_limit() -> ErrorObj {
    let mut e = err("limit_reached", "The arena has as many files as it may.");
    e.extra.insert("limit".into(), "files".into());
    e
}

/// The modules an arena's locked settings count (0.27.0).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockModules {
    pub modules: Vec<String>,
    /// Every one of them. `false` when the modules running in the arena
    /// couldn't be read: the ones found still lock their sections, and
    /// `all` adds no owner setting.
    pub complete: bool,
}

/// What a write puts in place, once checked.
#[derive(Debug, Clone)]
pub enum Change {
    /// Each (section as `OwnerSettings` writes it, key, value or `None` to remove).
    Settings(Vec<(String, String, Option<String>)>),
    /// The map, now or pending (when players are in the arena).
    Map {
        info: FileInfo,
        data: Vec<u8>,
        pending: bool,
    },
    AddFile {
        info: FileInfo,
        data: Vec<u8>,
    },
    RemoveFile {
        name: String,
    },
    /// The owner pack, or `None` to take it out.
    Pack(Option<(PackInfo, Vec<u8>)>),
    /// The arena's scripts, their data and log as they are from now on
    /// (0.27.0).
    Scripts(super::scripts::Scripts),
    /// The arena's timers as they are from now on (0.32.0).
    Timers(Vec<super::timers::Timer>),
}

/// What owner writes need from the zone, besides [`ArenaWorld`].
pub trait OwnerWorld: ArenaWorld {
    /// The arena's content, or `None` when the arena doesn't exist yet.
    fn content(&mut self, arena: &str) -> Option<Content>;
    /// The SHA-256 (hex) of the archive the zone serves under this name.
    fn served_pack(&mut self, archive: &str) -> Option<String>;
    /// What the arena's owner settings need of its content: its settings
    /// and [`Content::lock_modules`]; the rest may be left empty.
    fn settings_content(&mut self, arena: &str) -> Option<Content> {
        self.content(arena)
    }
    /// Puts a checked change in place, all at once.
    fn apply(&mut self, arena: &str, change: &Change) -> Result<(), String>;
    /// The arena's owner feature entries (zone-link 0.5.0), by id.
    fn features(&mut self, _arena: &str) -> Vec<Value> {
        Vec::new()
    }
    /// Whether the arena owner's files (`owner.json`, `owner.conf`) are
    /// held by a feature op under way, whose rollback would put them back
    /// as they were before it (zone-link 0.27.0: an op that adds a module
    /// clears the owner's values in its section).
    fn owner_files_held(&mut self, _arena: &str) -> bool {
        false
    }
    /// The settings the owner set, (section, key, value), without the
    /// template's: what a settings write replaces, for an exact undo.
    fn owner_values(&mut self, _arena: &str) -> Vec<(String, String, String)> {
        Vec::new()
    }
    /// The arena's owner scripts, their data and log (0.27.0); an error
    /// when they can't be read now, so nothing is written over them.
    fn scripts(&mut self, _arena: &str) -> Result<super::scripts::Scripts, String> {
        Ok(super::scripts::Scripts::default())
    }
    /// The arena's owner scripts for an op that only reads them: as
    /// [`OwnerWorld::scripts`], or as the zone holds them, with nothing
    /// written first.
    fn scripts_to_read(&mut self, arena: &str) -> Result<super::scripts::Scripts, String> {
        self.scripts(arena)
    }
    /// Whether this zone runs owner scripts at all: a zone without the
    /// scripts' runtime keeps them and answers the script ops, and no
    /// script of it is ever `running`.
    fn runs_scripts(&mut self) -> bool {
        false
    }
    /// Whether the zone's operator holds the arena's owner scripts stopped
    /// for now (`?ownerscripts`): they report `off`, as when the
    /// configuration turns owner scripts off.
    fn scripts_switched_off(&mut self, _arena: &str) -> bool {
        false
    }
    /// The arena's owner timers (0.32.0); an error when they can't be read
    /// now.
    fn timers(&mut self, _arena: &str) -> Result<Vec<super::timers::Timer>, String> {
        Ok(Vec::new())
    }
    /// `arena_zone_packs`' `packs` for the arena (0.41.0): the zone's own
    /// packs that declare a look, with the zone's values and the arena's.
    fn zone_pack_looks(&mut self, _arena: &str) -> Vec<Value> {
        Vec::new()
    }
}

/// The prefix pack ids keep for owner packs (zone-link 0.8.0, Owner pack
/// ids): no feature's pack, `[Packs]` entry or module configuration uses it.
pub const OWNER_PACK_PREFIX: &str = "owner.";

/// Whether `id` is an owner pack id of the arena `arena`: `owner.<arena>.`,
/// the arena's name in lower case, and at least one more character.
pub fn owner_pack_id_of(arena: &str, id: &str) -> bool {
    let prefix = format!("{OWNER_PACK_PREFIX}{}.", arena.to_ascii_lowercase());
    id.len() > prefix.len() && id.starts_with(&prefix)
}

// ---- answering ---------------------------------------------------------------

/// A fetch the write needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Need {
    pub url: String,
    pub sha256: String,
    /// The request's `size`, if it gave one.
    pub size: Option<u64>,
    /// The most bytes the zone reads.
    pub limit: u64,
    /// Where it may come from.
    pub sources: Vec<String>,
}

/// What [`fetch_and_check`] must check the bytes as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    Map,
    Lvz,
    Pack,
}

/// A write that passed [`begin`].
#[derive(Debug, Clone)]
pub struct Plan {
    pub id: String,
    pub op: String,
    pub arena: String,
    pub player: String,
    /// The fetch, and how to check its bytes; `None` for writes that fetch
    /// nothing.
    pub fetch: Option<(Need, Check)>,
    what: What,
    /// A zone arena's write (zone-link 0.25.0): no record, no event.
    zone: bool,
    /// The binding it came from, for the zone-arena audit log.
    binding: String,
    /// Owner scripts were on when it began (0.27.0).
    scripts_on: bool,
}

impl Plan {
    /// Whether the write is to a zone arena (zone-link 0.25.0), which the
    /// zone keeps in its local audit log.
    pub fn is_zone_arena(&self) -> bool {
        self.zone
    }

    /// The binding the write came from.
    pub fn binding(&self) -> &str {
        &self.binding
    }
}

#[derive(Debug, Clone)]
enum What {
    Settings(Vec<(String, String, Option<String>)>),
    Map(String),
    /// The file, and `FilesMax`.
    AddFile(String, usize),
    RemoveFile(String),
    Pack,
    NoPack,
    /// A script's name and source (0.27.0).
    SetScript(String, String),
    RemoveScript(String),
    EnableScript(String, bool),
    WipeScriptData,
    /// The arena's new timers (0.32.0).
    Timers(Vec<super::timers::Timer>),
}

/// The bytes of a fetch, checked; or the error to answer with.
pub type Fetched = Result<Option<Checked>, ErrorObj>;

/// Bytes that passed their checks.
#[derive(Debug, Clone)]
pub struct Checked {
    pub data: Vec<u8>,
    /// Its SHA-256, in hex.
    pub sha256: String,
    /// For a pack: what it is.
    pub pack: Option<PackInfo>,
}

fn res_err(id: &str, e: ErrorObj) -> Frame {
    Frame::Res {
        id: id.to_owned(),
        ok: None,
        error: Some(e),
    }
}

fn err(code: &str, msg: &str) -> ErrorObj {
    ErrorObj::new(code, msg)
}

/// What [`begin`] decided.
#[allow(clippy::large_enum_variant)] // short-lived, and a Done is the common case
pub enum Begun {
    /// Answered at once (an error, or `arena_content`).
    Done(Frame),
    /// Go on: fetch (off the game thread) if the plan says, then [`finish`].
    Go(Box<Plan>),
}

/// The args each op takes: (name, required).
fn takes(op: &str) -> &'static [(&'static str, bool)] {
    match op {
        "set_arena_settings" => &[("name", true), ("changes", true), ("dry_run", false)],
        "set_arena_map" | "add_arena_file" => &[
            ("name", true),
            ("file", true),
            ("url", true),
            ("sha256", true),
            ("size", true),
        ],
        "remove_arena_file" => &[("name", true), ("file", true)],
        "set_arena_pack" => &[("name", true), ("url", true), ("sha256", false)],
        "arena_content" | "list_arena_scripts" => &[("name", true)],
        "get_arena_script" | "remove_arena_script" => &[("name", true), ("script", true)],
        "set_arena_script" => &[("name", true), ("script", true), ("source", true)],
        "set_arena_script_enabled" => &[("name", true), ("script", true), ("enabled", true)],
        "arena_script_log" => &[("name", true), ("script", false)],
        "wipe_arena_script_data" => &[("name", true), ("confirm", true)],
        "get_arena_timers" | ZONE_PACKS_READ => &[("name", true)],
        "set_arena_timers" => &[("name", true), ("timers", true)],
        _ => &[],
    }
}

fn is_sha(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

struct Args {
    name: String,
    changes: Vec<(String, String, Option<String>)>,
    /// `set_arena_settings`' `dry_run` (zone-link 0.14.0).
    dry_run: bool,
    file: Option<String>,
    url: Option<String>,
    sha256: Option<String>,
    size: Option<u64>,
    /// A script op's script name, in lower case (0.27.0).
    script: Option<String>,
    source: Option<String>,
    enabled: Option<bool>,
    confirm: Option<String>,
    /// `set_arena_timers`' timers, in the shape of a timer list (0.32.0).
    timers: Vec<Map<String, Value>>,
}

fn parse_args(op: &str, args: &Map<String, Value>) -> Option<Args> {
    let spec = takes(op);
    if args.keys().any(|k| !spec.iter().any(|(n, _)| n == k))
        || spec.iter().any(|(n, req)| *req && !args.contains_key(*n))
    {
        return None;
    }
    let name = arenas::arena_name(args.get("name")?.as_str()?)?;
    let mut changes = Vec::new();
    if let Some(c) = args.get("changes") {
        let list = c.as_array()?;
        if !(1..=MAX_CHANGES).contains(&list.len()) {
            return None;
        }
        for ch in list {
            let o = ch.as_object()?;
            if o.len() != 3 {
                return None;
            }
            let section = o.get("section")?.as_str()?;
            let key = o.get("key")?.as_str()?;
            if !is_word(section) || !is_word(key) {
                return None;
            }
            let value = match o.get("value")? {
                Value::Null => None,
                Value::String(s) if s.chars().count() <= MAX_VALUE => Some(s.clone()),
                _ => return None,
            };
            let dup = changes
                .iter()
                .any(|(s, k, _): &(String, String, Option<String>)| {
                    s.eq_ignore_ascii_case(section) && k.eq_ignore_ascii_case(key)
                });
            if dup {
                return None;
            }
            changes.push((section.to_owned(), key.to_owned(), value));
        }
    }
    let dry_run = match args.get("dry_run") {
        None => false,
        Some(v) => v.as_bool()?,
    };
    let ext = if op == "set_arena_map" { "lvl" } else { "lvz" };
    let file = match args.get("file") {
        None => None,
        Some(v) => Some(file_name(v.as_str()?, ext)?),
    };
    let url = match args.get("url") {
        None => None,
        Some(Value::Null) if op == "set_arena_pack" => None,
        Some(v) => {
            let u = v.as_str()?;
            if u.chars().count() > MAX_URL {
                return None;
            }
            Some(u.to_owned())
        }
    };
    let sha256 = match args.get("sha256") {
        None => None,
        Some(v) => {
            let s = v.as_str()?;
            if !is_sha(s) {
                return None;
            }
            Some(s.to_owned())
        }
    };
    if op == "set_arena_pack" && url.is_some() != sha256.is_some() {
        return None;
    }
    let size = match args.get("size") {
        None => None,
        Some(v) => {
            let n = v.as_u64()?;
            if !(1..=super::proto::MAX_SAFE_INTEGER).contains(&n) {
                return None;
            }
            Some(n)
        }
    };
    let script = match args.get("script") {
        None => None,
        Some(v) => Some(super::scripts::script_name(v.as_str()?)?),
    };
    let text = |k: &str| -> Option<Option<String>> {
        match args.get(k) {
            None => Some(None),
            Some(v) => Some(Some(v.as_str()?.to_owned())),
        }
    };
    let source = text("source")?;
    let confirm = text("confirm")?;
    let enabled = match args.get("enabled") {
        None => None,
        Some(v) => Some(v.as_bool()?),
    };
    let timers = match args.get("timers") {
        None => Vec::new(),
        Some(v) => super::timers::parse(v)?,
    };
    Some(Args {
        name,
        changes,
        dry_run,
        file,
        url,
        sha256,
        size,
        script,
        source,
        enabled,
        confirm,
        timers,
    })
}

/// Whether `args` are well formed for the owner write or script op `op`
/// (step 4 of Authorizing a request): a `bad_request` for args that are
/// comes from the op's own checks.
pub fn args_ok(op: &str, args: &Map<String, Value>) -> bool {
    parse_args(op, args).is_some()
}

/// `arena_content`'s answer for the arena of `record` (`None`: no content
/// yet).
pub fn content_json(
    policy: &OwnerPolicy,
    name: &str,
    c: Option<&Content>,
    features: Vec<Value>,
) -> Value {
    let owned = ArenaOwnerSettings::new(policy, c);
    let settings: Vec<Value> = owned
        .listed()
        .iter()
        .map(|s| s.json(Some(owned.value(s))))
        .collect();
    let empty = Content::default();
    let c = c.unwrap_or(&empty);
    json!({
        "arena": name,
        "settings": settings,
        "map": c.map.as_ref().map(FileInfo::json),
        "pending_map": c.pending_map.as_ref().map(FileInfo::json),
        "files": c.owner_files.iter().map(FileInfo::json).collect::<Vec<_>>(),
        "pack": c.owner_pack.as_ref().map(PackInfo::json),
        "features": features,
    })
}

/// `set_arena_settings`' answer with `dry_run` (zone-link 0.14.0): each
/// change that would be made and differs from the arena's own value, and
/// each refused one, with every change checked.
fn dry_run(
    policy: &OwnerPolicy,
    name: &str,
    changes: &[(String, String, Option<String>)],
    c: Option<&Content>,
) -> Value {
    let owned = ArenaOwnerSettings::new(policy, c);
    let mut made = Vec::new();
    let mut refused = Vec::new();
    for (section, key, value) in changes {
        let refuse = |code: &str| json!({"section": section, "key": key, "code": code});
        let Some(s) = owned.setting(section, key) else {
            refused.push(refuse("forbidden"));
            continue;
        };
        if value.as_deref().is_some_and(|v| !s.fits(v)) {
            refused.push(refuse("bad_value"));
            continue;
        }
        let from = owned.value(&s);
        if from != *value {
            made.push(json!({"section": s.section, "key": s.key, "from": from, "to": value}));
        }
    }
    json!({"arena": name, "dry_run": true, "changes": made, "refused": refused})
}

/// The kind of owner write an op is (`None` for `arena_content`).
fn kind_of(op: &str) -> Option<&'static str> {
    match op {
        "set_arena_settings" => Some("settings"),
        "set_arena_map" => Some("map"),
        "add_arena_file" | "remove_arena_file" => Some("files"),
        "set_arena_pack" => Some("pack"),
        "set_arena_timers" => Some("timers"),
        _ => None,
    }
}

/// Step 1 of an owner write, and all of `arena_content`: the checks of
/// Authorizing a request, then (for a write) the record's state, the
/// per-minute limit, and the op's checks that need no fetch.
#[allow(clippy::too_many_arguments)]
pub fn begin(
    book: &Book,
    world: &mut dyn OwnerWorld,
    policy: &OwnerPolicy,
    scopes: &[String],
    in_flight: usize,
    id: &str,
    op: &str,
    binding: &str,
    args: &Map<String, Value>,
) -> Begun {
    let done = |e: ErrorObj| Begun::Done(res_err(id, e));
    if !OPS.contains(&op) {
        return done(err(
            "unknown_op",
            "This zone does not offer that operation.",
        ));
    }
    if !scopes.iter().any(|s| s == SCOPE) {
        return done(err(
            "scope_denied",
            "This zone does not allow arena requests.",
        ));
    }
    let Some(player) = world.binding(binding) else {
        return done(err("unknown_binding", "This zone has no such binding."));
    };
    let player = player.to_ascii_lowercase();
    let Some(a) = parse_args(op, args) else {
        return done(err(
            "bad_request",
            "Those arguments aren't right for this operation.",
        ));
    };
    let record = match authorize(book, world, policy, op, &a.name, &player) {
        Ok(r) => r,
        Err(e) => return done(e),
    };
    // 0.27.0: while owner scripts are off, no script is added, changed or
    // enabled, at the step where a kind not on OwnerWrites is refused
    let adds_script =
        op == "set_arena_script" || (op == "set_arena_script_enabled" && a.enabled == Some(true));
    if adds_script && !policy.scripts_on() {
        return done(err(
            "forbidden",
            "This zone does not allow owner scripts now.",
        ));
    }
    // a settings write reads the arena's content for its owner settings
    let settings_content = if op == "set_arena_settings" {
        world.settings_content(&a.name)
    } else {
        None
    };
    let owned = ArenaOwnerSettings::new(policy, settings_content.as_ref());
    let changes = match owner_rows(&owned, &a.changes, a.dry_run) {
        Ok(c) => c,
        Err(e) => return done(e),
    };
    if in_flight >= super::ops::MAX_IN_FLIGHT {
        return done(err("busy", "Too many requests at once; try again."));
    }
    if SCRIPT_READS.contains(&op) {
        let ok = match script_read(book, world, policy, op, &a) {
            Ok(ok) => ok,
            Err(e) => return done(e),
        };
        return Begun::Done(Frame::Res {
            id: id.to_owned(),
            ok: ok.as_object().cloned(),
            error: None,
        });
    }
    if op == "get_arena_timers" {
        // a record in any state, as arena_content (0.32.0)
        let timers = match world.timers(&a.name) {
            Ok(t) => t,
            Err(e) => {
                return done(err(
                    "internal",
                    &format!("The arena's timers couldn't be read: {e}"),
                ));
            }
        };
        return Begun::Done(Frame::Res {
            id: id.to_owned(),
            ok: timers_json(&a.name, &timers).as_object().cloned(),
            error: None,
        });
    }
    if op == ZONE_PACKS_READ {
        // read-only, whatever OwnerWrites says (zone-link 0.41.0)
        let packs = world.zone_pack_looks(&a.name);
        return Begun::Done(Frame::Res {
            id: id.to_owned(),
            ok: json!({"arena": a.name, "packs": packs})
                .as_object()
                .cloned(),
            error: None,
        });
    }
    if op == "arena_content" {
        let c = world.content(&a.name);
        let features = world.features(&a.name);
        let ok = content_json(policy, &a.name, c.as_ref(), features);
        return Begun::Done(Frame::Res {
            id: id.to_owned(),
            ok: ok.as_object().cloned(),
            error: None,
        });
    }
    // 1. the record is active; a zone arena (0.25.0) has none to check
    if let Some(record) = record
        && let Err(e) = active(record)
    {
        return done(e);
    }
    // a dry run (0.14.0) stops here: not begun, not counted, nothing changed
    if a.dry_run {
        // set_arena_settings' settings and locks are read already
        let ok = match &settings_content {
            Some(c) => dry_run(policy, &a.name, &a.changes, Some(c)),
            None => dry_run(policy, &a.name, &a.changes, world.content(&a.name).as_ref()),
        };
        return Begun::Done(Frame::Res {
            id: id.to_owned(),
            ok: ok.as_object().cloned(),
            error: None,
        });
    }
    // 2. the per-minute limit; the write is begun once it passes
    if let Err(e) = take_minute(world, policy, &a.name) {
        return done(e);
    }
    // 3. the op's own checks before any fetch; a settings write has what it
    // needs
    let content = if op == "set_arena_settings" {
        Content::default()
    } else {
        world.content(&a.name).unwrap_or_default()
    };
    let need = |limit: u64| Need {
        url: a.url.clone().unwrap_or_default(),
        sha256: a.sha256.clone().unwrap_or_default(),
        size: a.size,
        limit,
        sources: policy.sources.clone(),
    };
    let (fetch, what) = match op {
        "set_arena_settings" => {
            if let Err(e) = values_fit(&owned, &a.changes) {
                return done(e);
            }
            if let Err(e) = all_set_fits(&owned, &world.owner_values(&a.name), &changes) {
                return done(e);
            }
            (None, What::Settings(changes))
        }
        "set_arena_map" => {
            if a.size.unwrap_or(0) > policy.map_max_bytes {
                return done(err(
                    "too_large",
                    "That map is larger than this zone allows.",
                ));
            }
            (
                Some((need(policy.map_max_bytes), Check::Map)),
                What::Map(a.file.clone().unwrap_or_default()),
            )
        }
        "add_arena_file" => {
            let file = a.file.clone().unwrap_or_default();
            let owned = content.owner_files.iter().any(|f| f.name == file);
            // names beginning zlgfx- are the zone's graphics files (zone-link
            // 0.29.0), even where an owner file was given one before
            if graphics::is_reserved(&file) {
                return done(err(
                    "name_taken",
                    "Names beginning zlgfx- are the zone's graphics files.",
                ));
            }
            if !owned
                && content
                    .level_files
                    .iter()
                    .any(|f| f.eq_ignore_ascii_case(&file))
            {
                return done(err(
                    "name_taken",
                    "The arena has a level file of that name.",
                ));
            }
            if a.size.unwrap_or(0) > policy.file_max_bytes {
                return done(err(
                    "too_large",
                    "That file is larger than this zone allows.",
                ));
            }
            if !owned
                && (content.owner_files.len() >= policy.files_max as usize
                    || !content
                        .level_files_line
                        .fits_another(&content.owner_files, &file))
            {
                return done(files_limit());
            }
            (
                Some((need(policy.file_max_bytes), Check::Lvz)),
                What::AddFile(file, policy.files_max as usize),
            )
        }
        "remove_arena_file" => {
            let file = a.file.clone().unwrap_or_default();
            if !content.owner_files.iter().any(|f| f.name == file) {
                return done(err(
                    "no_such_file",
                    "The arena has no owner file of that name.",
                ));
            }
            (None, What::RemoveFile(file))
        }
        "set_arena_script" => {
            let script = a.script.clone().unwrap_or_default();
            let source = a.source.clone().unwrap_or_default();
            if let Err(e) = super::scripts::check_source(&source) {
                return done(e);
            }
            let have = match read_scripts(world, &a.name) {
                Ok(s) => s,
                Err(e) => return done(e),
            };
            if have.get(&script).is_none() && have.scripts.len() >= super::scripts::MAX_SCRIPTS {
                return done(scripts_full());
            }
            if let Err(e) = super::scripts::compile(&source) {
                return done(e);
            }
            (None, What::SetScript(script, source))
        }
        "remove_arena_script" | "set_arena_script_enabled" => {
            // an unknown script is no_such_script in its turn (finish)
            let script = a.script.clone().unwrap_or_default();
            match a.enabled {
                Some(on) => (None, What::EnableScript(script, on)),
                None => (None, What::RemoveScript(script)),
            }
        }
        "set_arena_timers" => {
            // 1. TimersMax, 2. each timer's rules (0.32.0)
            if a.timers.len() > policy.timers_max as usize {
                let mut e = err(
                    "limit_reached",
                    "That is more timers than the arena may have.",
                );
                e.extra.insert("limit".into(), "timers".into());
                return done(e);
            }
            match super::timers::check(&a.timers) {
                Ok(t) => (None, What::Timers(t)),
                Err(b) => {
                    let mut e = err("bad_timer", "A timer breaks the rules of timers.");
                    e.extra.insert("index".into(), b.index.into());
                    e.extra.insert("field".into(), b.field.into());
                    return done(e);
                }
            }
        }
        "wipe_arena_script_data" => {
            let confirm = a.confirm.clone().unwrap_or_default();
            if !confirm.eq_ignore_ascii_case(&a.name) {
                return done(err(
                    "bad_request",
                    "To wipe the script data, confirm with the arena's name.",
                ));
            }
            (None, What::WipeScriptData)
        }
        _ => {
            // set_arena_pack
            if a.url.is_none() {
                (None, What::NoPack)
            } else {
                (Some((need(PACK_MAX_BYTES), Check::Pack)), What::Pack)
            }
        }
    };
    Begun::Go(Box::new(Plan {
        id: id.to_owned(),
        op: op.to_owned(),
        arena: a.name,
        player,
        fetch,
        what,
        zone: record.is_none(),
        binding: binding.to_owned(),
        scripts_on: policy.scripts_on(),
    }))
}

/// `get_arena_timers`' and `set_arena_timers`' answer: the arena's timers
/// in order, each with all eleven members.
pub fn timers_json(name: &str, timers: &[super::timers::Timer]) -> Value {
    json!({"arena": name, "timers": timers})
}

fn no_such_script() -> ErrorObj {
    err("no_such_script", "The arena has no script of that name.")
}

/// The arena's scripts, or `internal` when they can't be read now.
fn read_scripts(
    world: &mut dyn OwnerWorld,
    name: &str,
) -> Result<super::scripts::Scripts, ErrorObj> {
    scripts_read_error(world.scripts(name))
}

/// The arena's scripts for an op that only reads them.
fn scripts_to_read(
    world: &mut dyn OwnerWorld,
    name: &str,
) -> Result<super::scripts::Scripts, ErrorObj> {
    scripts_read_error(world.scripts_to_read(name))
}

fn scripts_read_error(
    r: Result<super::scripts::Scripts, String>,
) -> Result<super::scripts::Scripts, ErrorObj> {
    r.map_err(|e| {
        err(
            "internal",
            &format!("The arena's scripts couldn't be read: {e}"),
        )
    })
}

fn scripts_full() -> ErrorObj {
    let mut e = err("limit_reached", "The arena has as many scripts as it may.");
    e.extra.insert("limit".into(), "scripts".into());
    e
}

/// Whether the arena's scripts run now, as far as the arena goes: owner
/// scripts are on, this zone runs them, its record is `active` (or it is a
/// zone arena: no record but a declined one, `None`, as
/// [`arenas::Book::owner_record`] gives it) and it is running.
fn scripts_run(
    world: &mut dyn OwnerWorld,
    on: bool,
    record: Option<&arenas::Record>,
    name: &str,
) -> bool {
    on && record.is_none_or(|r| r.state == State::Active)
        && world.runs_scripts()
        && world.arena_live(name)
}

/// The arena's script entries, `game` first, then by name.
fn script_entries(s: &super::scripts::Scripts, on: bool, runs: bool) -> Vec<Value> {
    s.ordered()
        .into_iter()
        .map(|x| super::scripts::entry(x, super::scripts::state(x, on, runs)))
        .collect()
}

/// `list_arena_scripts`' answer for the arena `name` (lower case, an
/// arena with a record or a zone arena), as the script ops' harness also
/// gives it after an op.
pub fn scripts_json(
    book: &Book,
    world: &mut dyn OwnerWorld,
    policy: &OwnerPolicy,
    name: &str,
) -> Result<Value, ErrorObj> {
    let s = scripts_to_read(world, name)?;
    let on = policy.scripts_on() && !world.scripts_switched_off(name);
    let runs = scripts_run(world, on, book.owner_record(name), name);
    Ok(json!({
        "arena": name,
        "scripts": script_entries(&s, on, runs),
        "store_bytes": s.store_bytes(),
        "store_max": policy.script_store_max_bytes,
    }))
}

/// The script ops that only read (0.27.0), once authorized.
fn script_read(
    book: &Book,
    world: &mut dyn OwnerWorld,
    policy: &OwnerPolicy,
    op: &str,
    a: &Args,
) -> Result<Value, ErrorObj> {
    let name = a.name.as_str();
    match op {
        "list_arena_scripts" => scripts_json(book, world, policy, name),
        "get_arena_script" => {
            let s = scripts_to_read(world, name)?;
            let script = a.script.as_deref().unwrap_or_default();
            let x = s.get(script).ok_or_else(no_such_script)?;
            let on = policy.scripts_on() && !world.scripts_switched_off(name);
            let runs = scripts_run(world, on, book.owner_record(name), name);
            Ok(json!({
                "arena": name,
                "script": super::scripts::entry(x, super::scripts::state(x, on, runs)),
                "source": x.source,
            }))
        }
        _ => {
            // arena_script_log
            let s = scripts_to_read(world, name)?;
            let lines: Vec<&super::scripts::LogLine> = s
                .log
                .iter()
                .filter(|l| a.script.as_ref().is_none_or(|x| *x == l.script))
                .collect();
            Ok(json!({ "arena": name, "lines": lines }))
        }
    }
}

/// An owner feature op that passed [`begin_feature`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureBegun {
    /// The arena (its record's name).
    pub arena: String,
    /// The binding's player, in lower case.
    pub player: String,
    /// The feature id.
    pub id: String,
    /// `install_arena_feature`'s `version`, `url`, `sha256` and `signature`.
    pub fetch: Option<FeatureFetch>,
    /// The `settings` argument; `None` removes a key.
    pub settings: BTreeMap<String, Option<String>>,
    /// `set_arena_feature_graphics`' `picks` (zone-link 0.29.0): slot id
    /// as the request spelled it → the picture, or `None` to go back to the
    /// slot's stock picture.
    pub picks: BTreeMap<String, Option<PickRequest>>,
    /// `set_arena_feature_settings`' `dry_run` (zone-link 0.30.0), and
    /// since 0.41.0 `set_arena_zone_pack`'s: not begun, not counted,
    /// nothing changed.
    pub dry_run: bool,
    /// `set_arena_zone_pack` (0.41.0): the player's global group has
    /// `zonelink_arenas` or `zonelink_features`, so `OwnerLookText` does not
    /// bind them.
    pub look_text: bool,
}

/// What `install_arena_feature` names to fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureFetch {
    pub version: String,
    pub url: String,
    pub sha256: String,
    pub signature: String,
}

/// Most keys an owner's `settings` has.
const MAX_OWNER_SETTINGS: usize = 64;

fn feature_args(op: &str, args: &Map<String, Value>) -> Option<(String, FeatureBegun)> {
    let spec: &[(&str, bool)] = match op {
        "install_arena_feature" => &[
            ("name", true),
            ("id", true),
            ("version", true),
            ("url", true),
            ("sha256", true),
            ("signature", true),
            ("settings", false),
        ],
        "set_arena_feature_settings" => &[
            ("name", true),
            ("id", true),
            ("settings", true),
            ("dry_run", false),
        ],
        "set_arena_feature_graphics" => &[("name", true), ("id", true), ("picks", true)],
        // zone-link 0.41.0: a zone pack's id, not a feature's
        "set_arena_zone_pack" => &[
            ("name", true),
            ("pack_id", true),
            ("settings", true),
            ("dry_run", false),
        ],
        _ => &[("name", true), ("id", true)],
    };
    let dry_run = match args.get("dry_run") {
        None => false,
        Some(v) => v.as_bool()?,
    };
    if args.keys().any(|k| !spec.iter().any(|(n, _)| n == k))
        || spec.iter().any(|(n, req)| *req && !args.contains_key(*n))
    {
        return None;
    }
    let text = |k: &str| args.get(k).and_then(Value::as_str);
    let name = arenas::arena_name(text("name")?)?;
    let id = if op == "set_arena_zone_pack" {
        text("pack_id")?
    } else {
        text("id")?
    };
    if !crate::modules::pack_archive::is_pack_id(id) {
        return None;
    }
    // the ops that set settings: at least one, and a null removes a key
    let sets = matches!(op, "set_arena_feature_settings" | "set_arena_zone_pack");
    let fetch = match op {
        "install_arena_feature" => {
            let version = text("version")?;
            let url = text("url")?;
            let sha256 = text("sha256")?;
            let signature = text("signature")?;
            let ok = crate::modules::pack_archive::is_version(version)
                && url.chars().count() <= MAX_URL
                && is_sha(sha256)
                && signature.chars().count() <= crate::modules::features::bundle::MAX_SIGNATURE;
            if !ok {
                return None;
            }
            Some(FeatureFetch {
                version: version.to_owned(),
                url: url.to_owned(),
                sha256: sha256.to_owned(),
                signature: signature.to_owned(),
            })
        }
        _ => None,
    };
    let mut settings = BTreeMap::new();
    if let Some(v) = args.get("settings") {
        let o = v.as_object()?;
        if o.len() > MAX_OWNER_SETTINGS || (sets && o.is_empty()) {
            return None;
        }
        let mut seen = BTreeSet::new();
        for (k, v) in o {
            if !crate::modules::features::ops::valid_key(k) || !seen.insert(k.to_ascii_lowercase())
            {
                return None;
            }
            let v = match v {
                Value::String(t) if t.chars().count() <= MAX_VALUE => Some(t.clone()),
                Value::Null if sets => None,
                _ => return None,
            };
            settings.insert(k.clone(), v);
        }
    }
    let picks = match args.get("picks") {
        Some(v) => picks_arg(v)?,
        None => BTreeMap::new(),
    };
    Some((
        name.clone(),
        FeatureBegun {
            arena: name,
            player: String::new(),
            id: id.to_owned(),
            fetch,
            settings,
            picks,
            dry_run,
            look_text: false,
        },
    ))
}

/// `set_arena_feature_graphics`' `picks` (zone-link 0.29.0): an object of
/// 1 to 16 keys, each a slot id → a picture, `{"url", "sha256", "size",
/// "type"}` (`url` a string; `sha256` 64 lower-case hex digits; `size` a
/// whole number from 1; `type` `"png"` or `"bmp"`) and nothing else, or
/// `null`. Anything else is `None`, `bad_request`. Whether a key names a
/// slot is the op's step 2 (`unknown_slot`), and a picture's size its
/// step 3 (`too_large`).
fn picks_arg(v: &Value) -> Option<BTreeMap<String, Option<PickRequest>>> {
    let o = v.as_object()?;
    if o.is_empty() || o.len() > graphics::MAX_PICKS {
        return None;
    }
    let mut picks = BTreeMap::new();
    for (k, v) in o {
        let pick = match v {
            Value::Null => None,
            Value::Object(p) => {
                const MEMBERS: [&str; 4] = ["url", "sha256", "size", "type"];
                if p.len() != MEMBERS.len() || !MEMBERS.iter().all(|m| p.contains_key(*m)) {
                    return None;
                }
                let url = p["url"].as_str()?;
                let sha256 = p["sha256"].as_str()?;
                let size = p["size"].as_u64().filter(|n| *n >= 1)?;
                let kind = graphics::Kind::of(p["type"].as_str()?)?;
                if url.chars().count() > MAX_URL || !is_sha(sha256) {
                    return None;
                }
                Some(PickRequest {
                    url: url.to_owned(),
                    sha256: sha256.to_owned(),
                    size,
                    kind,
                })
            }
            _ => return None,
        };
        picks.insert(k.clone(), pick);
    }
    Some(picks)
}

/// Whether an owner feature op may change the arena of `record` now:
/// step 1 of carrying one out, asked again in its turn.
pub fn feature_open(op: &str, state: State) -> bool {
    state == State::Active
        || (op == "remove_arena_feature" && matches!(state, State::Suspended | State::Archived))
}

/// An owner feature op (zone-link 0.5.0) up to step 2 of carrying it out:
/// the checks of Authorizing a request, who may use it (`OwnerMay` and
/// `OwnerList` as `listed` and `list` say), `busy` (`changing`: another op
/// that changes features is in progress), the record's state, and the
/// per-minute limit, which it is counted towards once it passes. The
/// errors have `stage` `null` and `rolled_back` `false`.
#[allow(clippy::too_many_arguments)]
pub fn begin_feature(
    book: &Book,
    world: &mut dyn OwnerWorld,
    policy: &OwnerPolicy,
    (listed, list): (bool, &[String]),
    scopes: &[String],
    (in_flight, changing): (usize, bool),
    op: &str,
    binding: &str,
    args: &Map<String, Value>,
) -> Result<FeatureBegun, ErrorObj> {
    let fail = |code: &str, msg: &str| {
        let mut e = err(code, msg);
        e.extra.insert("stage".into(), Value::Null);
        e.extra.insert("rolled_back".into(), false.into());
        e
    };
    if !FEATURE_OPS.contains(&op) {
        return Err(err(
            "unknown_op",
            "This zone does not offer that operation.",
        ));
    }
    if !scopes.iter().any(|s| s == SCOPE) {
        return Err(fail(
            "scope_denied",
            "This zone does not allow arena requests.",
        ));
    }
    let Some(player) = world.binding(binding) else {
        return Err(fail("unknown_binding", "This zone has no such binding."));
    };
    let player = player.to_ascii_lowercase();
    let Some((name, mut begun)) = feature_args(op, args) else {
        return Err(fail(
            "bad_request",
            "Those arguments aren't right for this operation.",
        ));
    };
    // since 0.25.0 a zone arena too, which staff run as the rules below
    // say for staff
    let record = match arenas::target(book, world, &name) {
        None => {
            return Err(fail(
                "not_found",
                "No arena of that name has a record or exists.",
            ));
        }
        Some(arenas::Target::Record(r)) => Some(r),
        Some(arenas::Target::Zone) => None,
    };
    // since 0.28.0 `arena_features` (`arena_settings` for
    // `set_arena_feature_settings`) in the arena's scope, with the record
    // grants, or zone-wide `zonelink_features` (or `zonelink_arenas` to
    // remove); installing and configuring also need a listed feature.
    // Since 0.41.0 `set_arena_zone_pack` needs `look` on OwnerWrites, for
    // staff too, and no listed feature: a zone pack is not a feature
    let switched = match op {
        "remove_arena_feature" => true,
        "set_arena_zone_pack" => policy.allows("look"),
        _ => listed && list.contains(&begun.id),
    };
    let may = super::rights::allows(world, book, op, &name, &player) && switched;
    if !may {
        return Err(fail(
            "forbidden",
            "Only the arena's owner or staff may do that, with a feature this zone lists for owners.",
        ));
    }
    if in_flight >= super::ops::MAX_IN_FLIGHT || changing {
        return Err(fail(
            "busy",
            "Another feature op is in progress; try again.",
        ));
    }
    // 1. the record's state; a zone arena has none to check
    if record.is_some_and(|r| !feature_open(op, r.state)) {
        return Err(fail(
            "wrong_state",
            "The arena's record does not allow that now.",
        ));
    }
    begun.look_text = world.has_global_cap(&player, super::rights::CAP_ARENAS)
        || world.has_global_cap(&player, super::rights::CAP_FEATURES);
    // a dry run (zone-link 0.30.0) skips step 2: it is not begun and not
    // counted
    if begun.dry_run {
        begun.player = player;
        return Ok(begun);
    }
    // 2. the per-minute limit, shared with the owner writes
    let now = world.now();
    let recent = world
        .begun(&name)
        .into_iter()
        .filter(|&t| t + 60 > now)
        .count();
    if recent >= policy.writes_per_minute as usize {
        let mut e = fail(
            "limit_reached",
            "Too many changes to this arena in a minute; try again soon.",
        );
        e.extra.insert("limit".into(), "per_minute".into());
        return Err(e);
    }
    world.begin(&name, now);
    begun.player = player;
    Ok(begun)
}

/// Step 2: fetches what `need` names with `get` (which reads at most
/// `need.limit + 1` bytes) when the url is from one of its sources, and
/// checks the bytes ([`check_fetched`]).
pub fn fetch_and_check(
    need: &Need,
    check: Check,
    get: impl FnOnce(&str) -> Result<Vec<u8>, ErrorObj>,
    api: u8,
    ext: u8,
) -> Fetched {
    if !super::features::allowed(&need.url, &need.sources) {
        return Err(err(
            "source_denied",
            "That url is not from a source this zone fetches from.",
        ));
    }
    check_fetched(need, check, get(&need.url), api, ext)
}

/// Step 2: checks a fetch's bytes as the spec says, in order: the length
/// against the limit (`fetch_failed`) and `size`, the SHA-256
/// (`hash_mismatch`), then the file's own checks. `got` is what the fetch
/// gave: the bytes (at most `limit + 1` of them), or its error.
pub fn check_fetched(
    need: &Need,
    check: Check,
    got: Result<Vec<u8>, ErrorObj>,
    api: u8,
    ext: u8,
) -> Fetched {
    let data = got?;
    if data.len() as u64 > need.limit {
        return Err(err(
            "fetch_failed",
            "The file is larger than this zone allows.",
        ));
    }
    let sha = crate::modules::pack_archive::hex(&crate::modules::pack_archive::sha256(&data));
    if need.size.is_some_and(|s| s != data.len() as u64) || sha != need.sha256 {
        return Err(err(
            "hash_mismatch",
            "The file is not the one the request names.",
        ));
    }
    let pack = match check {
        Check::Map => {
            if !check_map(&data) {
                return Err(err(
                    "invalid_file",
                    "That is not a map file this zone takes.",
                ));
            }
            None
        }
        Check::Lvz => {
            if !check_lvz(&data) {
                return Err(err(
                    "invalid_file",
                    "That is not a level file this zone takes.",
                ));
            }
            None
        }
        Check::Pack => {
            let p = match crate::modules::pack_archive::check_archive(&data, api, ext) {
                Ok(p) => p,
                Err(pe) => {
                    let mut e = err("invalid_pack", "The pack fails its checks.");
                    e.extra.insert(
                        "check".into(),
                        json!({"code": pe.code, "where": pe.at, "message": pe.message}),
                    );
                    return Err(e);
                }
            };
            if p.entry.is_some() || p.manifest.entry.is_some() || has_script_files(&data) {
                return Err(err("has_scripts", "An owner pack may not hold scripts."));
            }
            if !p.manifest.cosmetic {
                return Err(err(
                    "not_cosmetic",
                    "An owner pack must say cosmetic = true.",
                ));
            }
            Some(PackInfo {
                id: p.manifest.pack_id.clone(),
                version: p.manifest.version.clone(),
                sha256: sha.clone(),
            })
        }
    };
    Ok(Some(Checked {
        data,
        sha256: sha,
        pack,
    }))
}

/// Whether a zip that passed the archive checks has any file under
/// `scripts/`: the names in its central directory.
fn has_script_files(zip: &[u8]) -> bool {
    let Some(eocd) = zip.len().checked_sub(22).and_then(|last| {
        (0..=last)
            .rev()
            .find(|&i| zip[i..].starts_with(b"PK\x05\x06"))
    }) else {
        return false;
    };
    let u16_at = |at: usize| {
        zip.get(at..at + 2)
            .map(|b| usize::from(u16::from_le_bytes([b[0], b[1]])))
    };
    let (Some(count), Some(start)) = (u16_at(eocd + 10), u32_at(zip, eocd + 16)) else {
        return false;
    };
    let mut at = start as usize;
    for _ in 0..count {
        if !zip[at.min(zip.len())..].starts_with(b"PK\x01\x02") {
            return false;
        }
        let (Some(n), Some(x), Some(c)) = (u16_at(at + 28), u16_at(at + 30), u16_at(at + 32))
        else {
            return false;
        };
        if zip
            .get(at + 46..at + 46 + n)
            .is_some_and(|name| name.starts_with(b"scripts/"))
        {
            return true;
        }
        at += 46 + n + x + c;
    }
    false
}

/// A fetched file's info (its hash taken off the game thread) and bytes.
fn fetched_file(name: &str, checked: Option<Checked>) -> (FileInfo, Vec<u8>) {
    let c = checked.unwrap_or(Checked {
        data: Vec::new(),
        sha256: String::new(),
        pack: None,
    });
    (
        FileInfo {
            name: name.to_owned(),
            size: c.data.len() as u64,
            sha256: c.sha256,
        },
        c.data,
    )
}

/// Step 3, on the game thread in turn: the record checked again, a pack's
/// conflicts, then the change put in place and its `changed` event.
pub fn finish(
    book: &mut Book,
    world: &mut dyn OwnerWorld,
    policy: &OwnerPolicy,
    plan: &Plan,
    fetched: Fetched,
) -> arenas::Answer {
    let id = plan.id.as_str();
    let fail = |e: ErrorObj| arenas::Answer {
        res: res_err(id, e),
        events: Vec::new(),
    };
    if plan.zone {
        // a zone arena (0.25.0) may have been given an owner, or staff
        // lost their rights, while this write fetched
        if !matches!(
            arenas::target(book, world, &plan.arena),
            Some(arenas::Target::Zone)
        ) {
            return fail(err("wrong_state", "The arena got a record meanwhile."));
        }
        if !super::rights::allows(world, book, &plan.op, &plan.arena, &plan.player) {
            return fail(err("forbidden", "You may no longer change this arena."));
        }
    } else if book
        .records
        .get(&plan.arena)
        .is_none_or(|r| r.state != State::Active)
    {
        return fail(err("wrong_state", "The arena stopped being active."));
    }
    // the arena may have been transferred, the co-moderator removed, or
    // the player's groups changed, while this write fetched
    if !plan.zone && !super::rights::allows(world, book, &plan.op, &plan.arena, &plan.player) {
        return fail(err(
            "forbidden",
            "The arena changed owner while the write was fetched.",
        ));
    }
    let checked = match fetched {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    // a write of the owner's files waits for a feature op that holds them:
    // its rollback would put them back, and lose this write
    let owner_files = !matches!(
        plan.what,
        What::SetScript(..)
            | What::RemoveScript(_)
            | What::EnableScript(..)
            | What::WipeScriptData
            | What::Timers(_)
    );
    if owner_files && world.owner_files_held(&plan.arena) {
        return fail(err(
            "busy",
            "A feature op is changing this arena; try again.",
        ));
    }
    let content = world.content(&plan.arena).unwrap_or_default();
    let name = plan.arena.clone();
    let (change, ok, what) = match &plan.what {
        What::Settings(list) => {
            // checked again in its turn: another write may have added values
            // by all since this one began, and the limit is exact
            let settings_content = world.settings_content(&name);
            let owned = ArenaOwnerSettings::new(policy, settings_content.as_ref());
            if let Err(e) = all_set_fits(&owned, &world.owner_values(&name), list) {
                return fail(e);
            }
            // and each is still an owner setting: an op that added a module
            // to the arena since has locked its section, and cleared it
            // (zone-link 0.27.0, Applying), so a value written now would
            // reach the module
            if let Err(e) = owner_rows(&owned, list, false) {
                return fail(e);
            }
            settings_change(&name, list)
        }
        What::Map(file) => {
            let (info, data) = fetched_file(file, checked);
            let pending = world.occupied(&name);
            (
                Change::Map {
                    info: info.clone(),
                    data,
                    pending,
                },
                json!({"arena": name, "map": info.json(), "pending": pending}),
                json!({"what": "map", "name": info.name, "size": info.size, "sha256": info.sha256}),
            )
        }
        What::AddFile(file, files_max) => {
            // checked again in its turn: another write may have added files
            // while this one fetched
            let owned = content.owner_files.iter().any(|f| f.name == *file);
            if !owned
                && content
                    .level_files
                    .iter()
                    .any(|f| f.eq_ignore_ascii_case(file))
            {
                return fail(err(
                    "name_taken",
                    "The arena has a level file of that name.",
                ));
            }
            if !owned
                && (content.owner_files.len() >= *files_max
                    || !content
                        .level_files_line
                        .fits_another(&content.owner_files, file))
            {
                return fail(files_limit());
            }
            let (info, data) = fetched_file(file, checked);
            let mut files = content.owner_files.clone();
            match files.iter_mut().find(|f| f.name == *file) {
                Some(f) => *f = info.clone(),
                None => files.push(info.clone()),
            }
            (
                Change::AddFile {
                    info: info.clone(),
                    data,
                },
                json!({"arena": name, "files": files.iter().map(FileInfo::json).collect::<Vec<_>>()}),
                json!({"what": "file_added", "name": info.name, "size": info.size, "sha256": info.sha256}),
            )
        }
        What::RemoveFile(file) => {
            let files: Vec<Value> = content
                .owner_files
                .iter()
                .filter(|f| f.name != *file)
                .map(FileInfo::json)
                .collect();
            (
                Change::RemoveFile { name: file.clone() },
                json!({"arena": name, "files": files}),
                json!({"what": "file_removed", "name": file}),
            )
        }
        What::SetScript(_, _)
        | What::RemoveScript(_)
        | What::EnableScript(_, _)
        | What::WipeScriptData => {
            match script_change(world, plan) {
                Ok(Some(x)) => x,
                Ok(None) => {
                    // an empty wipe: counted, nothing changed, no event
                    return arenas::Answer {
                        res: Frame::Res {
                            id: id.to_owned(),
                            ok: json!({"arena": name, "store_bytes": 0})
                                .as_object()
                                .cloned(),
                            error: None,
                        },
                        events: Vec::new(),
                    };
                }
                Err(e) => return fail(e),
            }
        }
        What::Pack => {
            let c = checked.unwrap_or(Checked {
                data: Vec::new(),
                sha256: String::new(),
                pack: None,
            });
            let Some(p) = c.pack else {
                return fail(err("internal", "The pack was not checked."));
            };
            // 5. the arena's own owner pack id (0.8.0), no clash with the
            // arena's other packs or what the zone serves
            if !owner_pack_id_of(&name, &p.id)
                || content.packs.contains(&p.id)
                || world
                    .served_pack(&p.archive())
                    .is_some_and(|s| s != p.sha256)
            {
                return fail(err(
                    "pack_conflict",
                    "That pack clashes with a pack the arena or the zone already has.",
                ));
            }
            (
                Change::Pack(Some((p.clone(), c.data))),
                json!({"arena": name, "pack": p.json()}),
                json!({"what": "pack", "pack": p.json()}),
            )
        }
        What::NoPack => (
            Change::Pack(None),
            json!({"arena": name, "pack": null}),
            json!({"what": "pack", "pack": null}),
        ),
        What::Timers(list) => (
            Change::Timers(list.clone()),
            timers_json(&name, list),
            json!({"what": "timers", "timers": list.len()}),
        ),
    };
    if let Err(e) = world.apply(&name, &change) {
        return fail(err(
            "internal",
            &format!("The change couldn't be written: {e}"),
        ));
    }
    // a zone arena has no record, so its writes append no event (0.25.0)
    let events = if plan.zone {
        Vec::new()
    } else {
        vec![log_change(book, world, &name, &plan.player, what)]
    };
    arenas::Answer {
        res: Frame::Res {
            id: id.to_owned(),
            ok: ok.as_object().cloned(),
            error: None,
        },
        events,
    }
}

// ---- the settings checks site and game share -------------------------------

/// Authorizing steps 5 and 7 for an arena op: the arena has a record, or
/// since 0.25.0 it is a zone arena (`None`); and since 0.28.0 the player
/// has the op's capability in the arena's scope, with the record grants
/// (an owner has the `smod` ones, an active co-moderator the `mod` ones:
/// [`COMOD_OPS`]), or zone-wide `zonelink_arenas`. A write's kind must be
/// one the zone allows.
fn authorize<'b>(
    book: &'b Book,
    world: &mut dyn OwnerWorld,
    policy: &OwnerPolicy,
    op: &str,
    name: &str,
    player: &str,
) -> Result<Option<&'b arenas::Record>, ErrorObj> {
    let Some(target) = arenas::target(book, world, name) else {
        return Err(err(
            "not_found",
            "No arena of that name has a record or exists.",
        ));
    };
    let record = match target {
        arenas::Target::Record(r) => Some(r),
        arenas::Target::Zone => None,
    };
    if !super::rights::allows(world, book, op, name, player) {
        return Err(err(
            "forbidden",
            "Only the arena's owner or staff may do that.",
        ));
    }
    if let Some(k) = kind_of(op)
        && !policy.allows(k)
    {
        return Err(err(
            "forbidden",
            "This zone does not allow that owner write.",
        ));
    }
    Ok(record)
}

/// The record a settings write from inside the zone needs: those writes
/// don't take a zone arena, so an arena without a record is `not_found`
/// there as before.
fn record_for_zone_write<'b>(
    book: &'b Book,
    world: &mut dyn OwnerWorld,
    policy: &OwnerPolicy,
    name: &str,
    player: &str,
) -> Result<&'b arenas::Record, ErrorObj> {
    let none = || err("not_found", "No arena of that name has a record.");
    if !book.records.contains_key(name) {
        return Err(none());
    }
    authorize(book, world, policy, "set_arena_settings", name, player)?.ok_or_else(none)
}

/// A script write's change, its result and its event's `change`, checked
/// again in its turn; `None` for a wipe of empty data, which changes
/// nothing.
fn script_change(
    world: &mut dyn OwnerWorld,
    plan: &Plan,
) -> Result<Option<(Change, Value, Value)>, ErrorObj> {
    use super::scripts::{Script, sha256};
    let name = plan.arena.as_str();
    let mut s = read_scripts(world, name)?;
    let on = plan.scripts_on && !world.scripts_switched_off(name);
    // the record is active here, or the arena is a zone arena
    let runs = on && world.runs_scripts() && world.arena_live(name);
    let one = |s: &super::scripts::Scripts, script: &str| -> Result<Value, ErrorObj> {
        let x = s.get(script).ok_or_else(no_such_script)?;
        Ok(super::scripts::entry(x, super::scripts::state(x, on, runs)))
    };
    let (ok, what) = match &plan.what {
        What::SetScript(script, source) => {
            let count = s.scripts.len();
            match s.scripts.iter_mut().find(|x| x.script == *script) {
                Some(x) => {
                    x.source = source.clone();
                    x.failed = false;
                }
                None if count >= super::scripts::MAX_SCRIPTS => {
                    return Err(scripts_full());
                }
                None => s.scripts.push(Script {
                    script: script.clone(),
                    source: source.clone(),
                    enabled: true,
                    failed: false,
                }),
            }
            let entry = one(&s, script)?;
            let enabled = s.get(script).is_some_and(|x| x.enabled);
            (
                json!({"arena": name, "script": entry}),
                json!({"what": "script", "script": script, "sha256": sha256(source), "enabled": enabled}),
            )
        }
        What::RemoveScript(script) => {
            if s.get(script).is_none() {
                return Err(no_such_script());
            }
            s.scripts.retain(|x| x.script != *script);
            (
                json!({"arena": name, "scripts": script_entries(&s, on, runs)}),
                json!({"what": "script", "script": script, "sha256": null, "enabled": false}),
            )
        }
        What::EnableScript(script, enabled) => {
            let x = s
                .scripts
                .iter_mut()
                .find(|x| x.script == *script)
                .ok_or_else(no_such_script)?;
            x.enabled = *enabled;
            if *enabled {
                // enabling tries a failed script again
                x.failed = false;
            }
            let sha = sha256(&x.source);
            (
                json!({"arena": name, "script": one(&s, script)?}),
                json!({"what": "script", "script": script, "sha256": sha, "enabled": enabled}),
            )
        }
        _ => {
            // wipe_arena_script_data
            if s.data.is_empty() {
                return Ok(None);
            }
            s.data.clear();
            (
                json!({"arena": name, "store_bytes": 0}),
                json!({"what": "script_data"}),
            )
        }
    };
    Ok(Some((Change::Scripts(s), ok, what)))
}

/// Each change as `OwnerSettings` writes its section and key; a setting not
/// on the list refuses the request, or for a dry run only its row.
fn owner_rows(
    owned: &ArenaOwnerSettings<'_>,
    changes: &[(String, String, Option<String>)],
    dry_run: bool,
) -> Result<Vec<(String, String, Option<String>)>, ErrorObj> {
    let mut rows = Vec::new();
    for (section, key, value) in changes {
        match owned.setting(section, key) {
            None if dry_run => {}
            None => {
                return Err(err(
                    "forbidden",
                    "That setting is not one this zone lets owners change.",
                ));
            }
            Some(s) => rows.push((s.section, s.key, value.clone())),
        }
    }
    Ok(rows)
}

/// The shape a site's `changes` must have: 1 to [`MAX_CHANGES`], each
/// section and key a word, a value at most [`MAX_VALUE`] characters, no
/// setting twice.
fn changes_well_formed(changes: &[(String, String, Option<String>)]) -> bool {
    (1..=MAX_CHANGES).contains(&changes.len())
        && changes.iter().enumerate().all(|(i, (s, k, v))| {
            is_word(s)
                && is_word(k)
                && v.as_ref().is_none_or(|v| v.chars().count() <= MAX_VALUE)
                && !changes[..i]
                    .iter()
                    .any(|(ps, pk, _)| ps.eq_ignore_ascii_case(s) && pk.eq_ignore_ascii_case(k))
        })
}

/// Only an active record's arena is changed.
fn active(record: &arenas::Record) -> Result<(), ErrorObj> {
    if record.state != State::Active {
        return Err(err("wrong_state", "Only an active arena can be changed."));
    }
    Ok(())
}

/// The per-minute limit, `WritesPerMinute` per arena for site and game
/// together; the write is begun (counted) once it passes.
fn take_minute(
    world: &mut dyn OwnerWorld,
    policy: &OwnerPolicy,
    name: &str,
) -> Result<(), ErrorObj> {
    let now = world.now();
    let recent = world
        .begun(name)
        .into_iter()
        .filter(|&t| t + 60 > now)
        .count();
    if recent >= policy.writes_per_minute as usize {
        let mut e = err(
            "limit_reached",
            "Too many changes to this arena in a minute; try again soon.",
        );
        e.extra.insert("limit".into(), "per_minute".into());
        return Err(e);
    }
    world.begin(name, now);
    Ok(())
}

/// Every value fits its setting's type; `None` (remove) always does.
fn values_fit(
    owned: &ArenaOwnerSettings<'_>,
    changes: &[(String, String, Option<String>)],
) -> Result<(), ErrorObj> {
    for (section, key, value) in changes {
        let Some(s) = owned.setting(section, key) else {
            return Err(err(
                "forbidden",
                "That setting is not one this zone lets owners change.",
            ));
        };
        if let Some(v) = value
            && !s.fits(v)
        {
            let mut e = err("bad_value", "That value doesn't fit the setting.");
            e.extra.insert("section".into(), section.clone().into());
            e.extra.insert("key".into(), key.clone().into());
            return Err(e);
        }
    }
    Ok(())
}

/// [`ALL_SET_MAX`]: after `changes`, the owner holds at most that many
/// values for settings no typed entry names. `had` is what they hold now.
fn all_set_fits(
    owned: &ArenaOwnerSettings<'_>,
    had: &[(String, String, String)],
    changes: &[(String, String, Option<String>)],
) -> Result<(), ErrorObj> {
    if !owned.all_open() {
        return Ok(());
    }
    let same = |s: &str, k: &str, s2: &str, k2: &str| {
        s.eq_ignore_ascii_case(s2) && k.eq_ignore_ascii_case(k2)
    };
    // what all opens: no typed entry names it, and it is not locked (a value
    // kept for a setting locked since is no owner setting, and not counted)
    let untyped = |s: &str, k: &str| owned.policy.setting(s, k).is_none() && !owned.locked(s, k);
    let now = had.iter().filter(|(s, k, _)| untyped(s, k)).count();
    let kept = had
        .iter()
        .filter(|(s, k, _)| untyped(s, k))
        .filter(|(s, k, _)| !changes.iter().any(|(cs, ck, _)| same(s, k, cs, ck)))
        .count();
    let set = changes
        .iter()
        .filter(|(s, k, v)| v.is_some() && untyped(s, k))
        .count();
    // a write that adds none (a change, a removal) is never refused, even
    // by an owner past the limit (an operator dropped a typed entry, say)
    if kept + set > ALL_SET_MAX && kept + set > now {
        let mut e = err(
            "limit_reached",
            "The arena's owner holds as many values for other settings as this zone allows.",
        );
        e.extra.insert("limit".into(), "settings".into());
        return Err(e);
    }
    Ok(())
}

/// A settings write's change, its answer and its `changed` description.
fn settings_change(
    name: &str,
    list: &[(String, String, Option<String>)],
) -> (Change, Value, Value) {
    let settings: Vec<Value> = list
        .iter()
        .map(|(s, k, v)| json!({"section": s, "key": k, "value": v}))
        .collect();
    (
        Change::Settings(list.to_vec()),
        json!({"arena": name, "settings": settings}),
        json!({"what": "settings", "settings": settings}),
    )
}

/// Adds the `changed` event of a write by `player` to the arena log.
fn log_change(
    book: &mut Book,
    world: &mut dyn OwnerWorld,
    name: &str,
    player: &str,
    what: Value,
) -> Event {
    let at = world.now();
    let owner = book.records[name].owner.clone();
    let seq = book.log.last().map_or(1, |e| e.seq + 1);
    let event = Event {
        seq,
        at,
        arena: name.to_owned(),
        kind: Kind::Changed,
        owner,
        by: Some(player.to_owned()),
        reason: None,
        change: Some(what),
    };
    book.log.push(event.clone());
    event
}

/// Whether `player` (lower case) may write the owner settings of the arena
/// `name` (lower case), which has a record: `set_arena_settings`' rule
/// (`authorize`), so the record's owner, an active co-moderator, since
/// zone-link 0.28.0 anyone with `arena_settings` in the arena's scope, or
/// staff with zone-wide `zonelink_arenas`, in a zone that allows settings
/// writes. A write checks more.
pub fn may_set_settings(
    book: &Book,
    world: &mut dyn OwnerWorld,
    policy: &OwnerPolicy,
    name: &str,
    player: &str,
) -> Result<(), ErrorObj> {
    record_for_zone_write(book, world, policy, name, player).map(|_| ())
}

/// A settings write that went through.
#[derive(Debug, Clone)]
pub struct SettingsWritten {
    /// Each changed setting's earlier owner value, (section, key, value or
    /// `None` when the owner had none), in the order of the changes: writing
    /// these back undoes the write exactly.
    pub before: Vec<(String, String, Option<String>)>,
    /// The arena log's `changed` event.
    pub event: Event,
}

/// A settings write from inside the zone (`?ownerset`, and modules such as
/// an assistant), by an authenticated `player` (lower case): the checks of
/// a site's `set_arena_settings` (who may, the zone allows settings writes,
/// each key is an owner setting, an active record, the owner's files not
/// held by a feature op under way (`busy`), the per-minute limit shared
/// with the site, each value fits), then the change and its `changed`
/// event. A site's write takes its minute when it begins and meets `busy`
/// at its turn ([`finish`]); this one meets `busy` before the minute, so a
/// write refused `busy` here uses none. `None` removes the owner's value,
/// so the arena takes the template's again.
pub fn set_settings(
    book: &mut Book,
    world: &mut dyn OwnerWorld,
    policy: &OwnerPolicy,
    arena: &str,
    player: &str,
    changes: &[(String, String, Option<String>)],
) -> Result<SettingsWritten, ErrorObj> {
    let Some(name) = arenas::arena_name(arena) else {
        return Err(err("not_found", "No arena of that name has a record."));
    };
    let player = player.to_ascii_lowercase();
    if !changes_well_formed(changes) {
        return Err(err(
            "bad_request",
            "Those arguments aren't right for this operation.",
        ));
    }
    let record = record_for_zone_write(book, world, policy, &name, &player)?;
    let content = world.settings_content(&name);
    let owned = ArenaOwnerSettings::new(policy, content.as_ref());
    let rows = owner_rows(&owned, changes, false)?;
    active(record)?;
    // as a site's write waits at its turn ([`finish`]): a feature op's
    // rollback would put the owner's files back, and lose this write
    if world.owner_files_held(&name) {
        return Err(err(
            "busy",
            "A feature op is changing this arena; try again.",
        ));
    }
    take_minute(world, policy, &name)?;
    values_fit(&owned, &rows)?;
    let had = world.owner_values(&name);
    all_set_fits(&owned, &had, &rows)?;
    let before = rows
        .iter()
        .map(|(s, k, _)| {
            let v = had
                .iter()
                .find(|(hs, hk, _)| hs.eq_ignore_ascii_case(s) && hk.eq_ignore_ascii_case(k))
                .map(|(_, _, v)| v.clone());
            (s.clone(), k.clone(), v)
        })
        .collect();
    let (change, _, what) = settings_change(&name, &rows);
    world
        .apply(&name, &change)
        .map_err(|e| err("internal", &format!("The change couldn't be written: {e}")))?;
    let event = log_change(book, world, &name, &player, what);
    Ok(SettingsWritten { before, event })
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_owner_conf_line_reads_back_as_one_setting() {
        use super::{ALL_KEY_MAX, owner_conf_line_fits};
        assert!(owner_conf_line_fits("Misc", "GreetMessage", "a\\b = c"));
        assert!(!owner_conf_line_fits("Misc", "GreetMessage", "c:\\"));
        let key = "k".repeat(ALL_KEY_MAX - "Misc:".len());
        assert!(owner_conf_line_fits("Misc", &key, "1"));
        assert!(!owner_conf_line_fits("Misc", &format!("{key}k"), "1"));
        // Latin-1 as written, `=` and `\` twice: 4095 bytes with the newline
        let room = crate::config::app::MAX_LINE - 1 - "Misc:Motd = ".len() - 1;
        let v = "=".repeat(room / 2) + &"x".repeat(room % 2);
        assert!(owner_conf_line_fits("Misc", "Motd", &v));
        assert!(!owner_conf_line_fits("Misc", "Motd", &format!("{v}x")));
        let wide = "\u{1D11E}".repeat(room);
        assert!(
            owner_conf_line_fits("Misc", "Motd", &wide),
            "one byte a character"
        );
    }

    #[test]
    fn all_is_read_first_and_reported() {
        use super::OwnerPolicy;
        let policy = |v: &str| {
            let v = v.to_owned();
            OwnerPolicy::from_settings(move |k| (k == "OwnerSettings").then(|| v.clone()))
        };
        let (p, warn) = policy(" All , Ship1:InitialSpeed int 0 5000");
        assert!(p.settings_all);
        assert_eq!(p.settings.len(), 1);
        assert!(warn.is_empty(), "{warn:?}");
        let mut zone_info = serde_json::json!({});
        p.report(&mut zone_info);
        assert_eq!(zone_info["owner_settings_all"], true);
        assert_eq!(
            zone_info["owner_settings"].as_array().map(Vec::len),
            Some(1),
            "only the typed entries"
        );
        let (p, warn) = policy("Ship1:InitialSpeed int 0 5000, all");
        assert!(!p.settings_all);
        assert_eq!(warn.len(), 1, "{warn:?}");
        let mut zone_info = serde_json::json!({});
        p.report(&mut zone_info);
        assert_eq!(zone_info["owner_settings_all"], false);
        // a typed entry for a locked setting is ignored, and said
        let (p, warn) = policy(
            "Lua:Modules text 40, Misc:AdminToken text 9, Grants:X bool, Ledger:MoneyPerCall int 0 100",
        );
        assert!(p.settings.is_empty(), "{:?}", p.settings);
        assert_eq!(warn.len(), 4, "{warn:?}");
        assert!(
            warn.iter().all(|w| w.contains("is a locked setting")),
            "{warn:?}"
        );
    }

    #[test]
    fn owner_setting_text_with_all_names_any_setting_not_locked() {
        use super::{ArenaOwnerSettings, Content, LockModules, OwnerPolicy};
        let lock = |m: &[&str], complete| {
            Some(LockModules {
                modules: m.iter().map(|m| (*m).to_owned()).collect(),
                complete,
            })
        };
        let (mut p, _) =
            OwnerPolicy::from_settings(|k| (k == "OwnerSettings").then(|| "all".to_owned()));
        let warn = p.read_text([
            ("Kill.Bounty.Label", "Bounty"),
            ("Lua.Modules.Label", "Modules"),
            ("Kill.Bounty.Colour", "red"),
        ]);
        assert_eq!(warn.len(), 2, "{warn:?}");
        let c = Content {
            settings: vec![("Kill".into(), "Bounty".into(), "4".into())],
            lock_modules: lock(&[], true),
            ..Content::default()
        };
        let owned = ArenaOwnerSettings::new(&p, Some(&c));
        let listed = owned.listed();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].label.as_deref(), Some("Bounty"));
        // a zone that can't say what the arena runs opens nothing by all,
        // nor one that knows only some of it
        for lock_modules in [None, lock(&[], false)] {
            let unknown = Content {
                lock_modules,
                ..c.clone()
            };
            let owned = ArenaOwnerSettings::new(&p, Some(&unknown));
            assert!(!owned.all_open());
            assert!(owned.listed().is_empty());
            assert!(owned.setting("Kill", "Bounty").is_none());
        }
        // what is known still locks a typed entry
        let (typed, _) = OwnerPolicy::from_settings(|k| {
            (k == "OwnerSettings").then(|| "Kill:Bounty int 0 9".to_owned())
        });
        let partial = Content {
            lock_modules: lock(&["kill"], false),
            ..c.clone()
        };
        let owned = ArenaOwnerSettings::new(&typed, Some(&partial));
        assert!(owned.setting("Kill", "Bounty").is_none());
        assert!(owned.typed().is_empty());
        // a Section:Key the configuration would cut short
        let owned = ArenaOwnerSettings::new(&p, Some(&c));
        let long = "k".repeat(64);
        assert!(owned.setting("Kill", &long).is_none());
        assert!(owned.setting("Kill", &"k".repeat(57)).is_some(), "62 bytes");
        assert!(owned.setting("Kill", &"k".repeat(58)).is_none(), "63 bytes");
        // a module the arena runs locks its section
        let ctf = Content {
            lock_modules: lock(&["kill"], true),
            ..c
        };
        let owned = ArenaOwnerSettings::new(&p, Some(&ctf));
        assert!(owned.setting("Kill", "Bounty").is_none());
    }

    #[test]
    fn locked_settings() {
        use super::locked_setting;
        let mods = ["ctf", "NpcGuard"];
        for (sec, key) in [
            ("General", "Map"),
            ("general", "ScoreGroup"),
            ("Modules", "Anything"),
            ("Lua", "Modules"),
            ("lua", "NpcModules"),
            ("Packs", "Required"),
            ("NPC", "MaxPerArena"),
            ("Grants", "ScriptKinds"),
            ("Security", "Level"),
            ("Features", "OwnerMay"),
            ("ZoneLink", "Url"),
            ("OwnerSettingText", "Misc:GreetMessage"),
            ("Arenas", "OwnerScripts"),
            ("Ledger", "MoneyPerCall"),
            ("ledger", "ItemsPerCall"),
            ("Ledger.shop", "EarnPerPlayerHour"),
            ("LEDGER.Shop", "Items"),
            ("CTF", "FlagReward"),
            ("npcguard", "Range"),
            ("Misc", "AdminPassword"),
            ("Chat", "BotToken"),
            ("Any", "SharedSecret"),
            ("Any", "passwd"),
        ] {
            assert!(locked_setting(sec, key, &mods), "{sec}:{key}");
        }
        for (sec, key) in [
            ("Misc", "GreetMessage"),
            ("Warbird", "BombSpeed"),
            ("General", "MaxPlayers"),
            ("Soccer", "Mode"),
            ("Ledgers", "MoneyPerCall"),
            ("LedgerShop", "Items"),
        ] {
            assert!(!locked_setting(sec, key, &mods), "{sec}:{key}");
        }
    }

    use super::*;

    fn graphics_args(picks: Value) -> Map<String, Value> {
        json!({"name": "duel", "id": "example.beacon-hunt", "picks": picks})
            .as_object()
            .cloned()
            .unwrap_or_default()
    }

    fn a_pick() -> Value {
        json!({"url": "https://example.com/b.png", "sha256": "ab".repeat(32), "size": 3188, "type": "png"})
    }

    #[test]
    fn graphics_picks_parse() {
        let op = "set_arena_feature_graphics";
        let (_, b) = feature_args(
            op,
            &graphics_args(json!({"beacon": a_pick(), "flag": null})),
        )
        .expect("parses");
        assert_eq!(b.picks.len(), 2);
        assert_eq!(b.picks["flag"], None);
        let p = b.picks["beacon"].clone().expect("a pick");
        assert_eq!(p.size, 3188);
        assert_eq!(p.kind, graphics::Kind::Png);
        // a key that is no slot is the op's own step, not bad_request
        assert!(feature_args(op, &graphics_args(json!({"no such slot": null}))).is_some());
        // a size over 1 MiB is step 3 (too_large), not bad_request
        let mut big = a_pick();
        big["size"] = json!(2_000_000);
        assert!(feature_args(op, &graphics_args(json!({"beacon": big}))).is_some());
        // picks is required
        let mut a = graphics_args(json!({}));
        a.remove("picks");
        assert!(feature_args(op, &a).is_none());
    }

    #[test]
    fn graphics_picks_that_are_bad_requests() {
        let op = "set_arena_feature_graphics";
        let seventeen: Map<String, Value> =
            (0..17).map(|i| (format!("s{i}"), Value::Null)).collect();
        let sixteen: Map<String, Value> = (0..16).map(|i| (format!("s{i}"), Value::Null)).collect();
        assert!(feature_args(op, &graphics_args(Value::Object(sixteen))).is_some());
        let mut bad = vec![
            json!({}),
            Value::Object(seventeen),
            json!([]),
            json!({"beacon": 1}),
        ];
        for (k, v) in [
            ("type", json!("gif")),
            ("sha256", json!("AB".repeat(32))),
            ("sha256", json!("ab".repeat(31))),
            ("size", json!(0)),
            ("size", json!(-1)),
            ("size", json!(1.5)),
            ("url", json!(5)),
            ("url", json!("u".repeat(MAX_URL + 1))),
        ] {
            let mut p = a_pick();
            p[k] = v;
            bad.push(json!({ "beacon": p }));
        }
        let mut extra = a_pick();
        extra["extra"] = json!(1);
        bad.push(json!({ "beacon": extra }));
        let mut short = a_pick();
        short.as_object_mut().map(|o| o.remove("type"));
        bad.push(json!({ "beacon": short }));
        for picks in bad {
            assert!(
                feature_args(op, &graphics_args(picks.clone())).is_none(),
                "{picks}"
            );
        }
    }

    #[test]
    fn int_values() {
        for (s, v) in [("0", Some(0)), ("-10", Some(-10)), ("5000", Some(5000))] {
            assert_eq!(int_value(s), v, "{s}");
        }
        for s in ["", "-", "-0", "007", "+5", " 5", "5 ", "1e3", "--1"] {
            assert_eq!(int_value(s), None, "{s}");
        }
    }

    #[test]
    fn owner_settings_entries() {
        let (p, warn) = OwnerPolicy::from_settings(|k| {
            match k {
            "OwnerSettings" => Some(
                " Misc:GreetMessage text 40 , Ship1:InitialSpeed  int 0 5000, Misc:BannerTime int -1, General:Map text 9, Packs:Optional text 9, misc:greetmessage text 3, A : B int 1 2"
                    .into(),
            ),
            "OwnerWrites" => Some(" PACK, settings ,bogus, map".into()),
            _ => None,
        }
        });
        // pack is offered again (zone-link 0.5.0, arena-only packs)
        assert_eq!(p.writes, ["settings", "map", "pack"]);
        assert_eq!(p.settings.len(), 2);
        assert_eq!(warn.len(), 6, "{warn:?}");
    }

    #[test]
    fn owner_settings_over_several_keys_and_what_the_operator_is_told() {
        let keys = |set: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                set.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        // joined in order; an empty key goes on; the first entry wins
        let (p, warn) = OwnerPolicy::from_settings(keys(&[
            ("OwnerSettings", "Misc:GreetMessage text 40"),
            ("OwnerSettings2", ""),
            (
                "OwnerSettings3",
                "ship1:initialspeed int 0 9, misc:greetmessage text 3, all",
            ),
            ("OwnerSettings16", "Flag:FlagDropOnDeath bool"),
        ]));
        let names: Vec<_> = p.settings.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(names, ["GreetMessage", "initialspeed"], "{warn:?}");
        assert_eq!(warn.len(), 3, "{warn:?}");
        assert!(
            warn[0].contains("OwnerSettings16 is not read: OwnerSettings4 is absent"),
            "{warn:?}"
        );
        assert!(
            warn[1].contains("OwnerSettings3 entry \"misc:greetmessage text 3\" repeats"),
            "{warn:?}"
        );
        assert!(
            warn[2].contains("all is read only as the first word of OwnerSettings"),
            "{warn:?}"
        );
        // OwnerSettings absent: nothing is read, and the operator is told
        let (p, warn) = OwnerPolicy::from_settings(keys(&[
            ("OwnerSettings2", "Misc:GreetMessage text 40"),
            ("OwnerSettings1", "Flag:FlagDropOnDeath bool"),
        ]));
        assert!(p.settings.is_empty());
        assert_eq!(warn.len(), 1, "{warn:?}");
        assert!(
            warn[0].contains("OwnerSettings2 is not read: OwnerSettings is absent"),
            "{warn:?}"
        );
    }

    #[test]
    fn every_owner_settings_key_never_read_is_named() {
        let warn = unread_owner_settings_keys([
            "OwnerSettings",
            "OwnerSettings2",
            "ownersettings16",
            "OwnerSettings1",
            "OwnerSettings17",
            "OwnerSettings100",
            "OwnerSettings99999999999999999999999",
            "OwnerSettings02",
            "OwnerSettings0",
            "OwnerSettingsX",
            "OwnerSettings2b",
            "OwnerWrites",
        ]);
        let named: Vec<_> = warn
            .iter()
            .map(|w| w.split(' ').next().unwrap_or_default())
            .collect();
        assert_eq!(
            named,
            [
                "Arenas:OwnerSettings0",
                "Arenas:OwnerSettings02",
                "Arenas:OwnerSettings1",
                "Arenas:OwnerSettings100",
                "Arenas:OwnerSettings17",
                "Arenas:OwnerSettings99999999999999999999999",
            ],
            "{warn:?}"
        );
        assert!(warn.iter().all(|w| w.contains("is never read")), "{warn:?}");
    }

    #[test]
    fn bool_choice_and_their_words() {
        let (mut p, warn) = OwnerPolicy::from_settings(|k| {
            (k == "OwnerSettings").then(|| {
                "Flag:Drop bool, Soccer:Mode choice 0|1|2, Misc:A bool 1, Misc:B choice x, Misc:C choice a|A".into()
            })
        });
        assert_eq!(p.settings.len(), 3, "a|A are two options");
        assert_eq!(warn.len(), 2, "{warn:?}");
        assert!(p.settings[0].ty.fits("1") && !p.settings[0].ty.fits("true"));
        assert!(p.settings[1].ty.fits("2") && !p.settings[1].ty.fits("3"));
        let warn = p.read_text([
            ("flag.drop.LABEL", "  Drop flags  "),
            ("Soccer.Mode.Group", "Scoring"),
            ("Soccer.Mode.Title", "x"),
            ("Misc.Other.Label", "x"),
            ("Flag.Drop", "x"),
            ("Flag.Drop.Help", ""),
        ]);
        assert_eq!(warn.len(), 4, "{warn:?}");
        assert_eq!(p.settings[0].label.as_deref(), Some("Drop flags"));
        assert_eq!(p.settings[1].group.as_deref(), Some("Scoring"));
        assert_eq!(p.settings[0].help, None);
    }

    #[test]
    fn a_level_file_never_unpacks_past_its_length() {
        // one section claiming 4 bytes, whose stream unpacks to 1 MiB
        let big = vec![0u8; 1 << 20];
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        std::io::Write::write_all(&mut z, &big).expect("write");
        let packed = z.finish().expect("finish");
        let mut f = b"CONT".to_vec();
        f.extend(1u32.to_le_bytes());
        f.extend(b"CONT");
        f.extend(4u32.to_le_bytes());
        f.extend(0u32.to_le_bytes());
        f.extend((packed.len() as u32).to_le_bytes());
        f.extend(b"a.bm2\0");
        f.extend(&packed);
        assert!(!check_lvz(&f));
    }
}
