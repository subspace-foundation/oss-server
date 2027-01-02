//! The config lines the features store writes.
//!
//! Every line the store writes goes in one block at the end of the file,
//! between two comment lines:
//!
//! ```text
//! ; >>> features: written by the features store; change it with ?features, not by hand
//! Lua:Modules = flagbot beacon_run
//! beacon_run:RoundSecs = 240
//! ; <<< features
//! ```
//!
//! The block also names, in a comment, each feature and version that runs
//! where the file applies. So an update rewrites the file even when no
//! setting changes, and the Lua host, which reloads an arena's modules when
//! its config files change, loads the new version.
//!
//! The block is built afresh from the installed records on every
//! transaction, on top of what the file says without it (the operator's own
//! lines). Taking the block out leaves the file byte-for-byte as the
//! operator wrote it, so removing the last feature restores the original
//! file. Lines are written as `Section:Key = value`, the form
//! [`ConfigManager::set`](crate::config::ConfigManager::set) appends, so
//! they don't depend on a `[section]` above them. Being last, they win over
//! the operator's lines for the same keys, which the block already merges.

use std::path::{Path, PathBuf};

use crate::config::{ConfSource, ConfigFile, latin1};

/// The block's first line.
pub const BEGIN: &str =
    "; >>> features: written by the features store; change it with ?features, not by hand";
/// The first line, when the store also added the newline before it (the
/// file did not end with one).
pub const BEGIN_NL: &str = "; >>> features (+newline): written by the features store; change it with ?features, not by hand";
/// The block's last line.
pub const END: &str = "; <<< features";

/// `text` without the store's block.
pub fn strip(text: &[u8]) -> Vec<u8> {
    let find = |marker: &str| -> Option<usize> {
        let m = marker.as_bytes();
        if text.starts_with(m) && text.get(m.len()) == Some(&b'\n') {
            return Some(0);
        }
        let mut needle = vec![b'\n'];
        needle.extend_from_slice(m);
        needle.push(b'\n');
        text.windows(needle.len())
            .position(|w| w == needle.as_slice())
            .map(|i| i + 1)
    };
    let (start, added_nl) = match (find(BEGIN_NL), find(BEGIN)) {
        (Some(a), _) => (a, true),
        (None, Some(b)) => (b, false),
        (None, None) => return text.to_vec(),
    };
    let mut out = text[..start].to_vec();
    if added_nl && out.last() == Some(&b'\n') {
        out.pop();
    }
    // anything after the end line is kept
    let rest = &text[start..];
    let mut end_line = END.as_bytes().to_vec();
    end_line.push(b'\n');
    if let Some(i) = rest
        .windows(end_line.len())
        .position(|w| w == end_line.as_slice())
    {
        out.extend_from_slice(&rest[i + end_line.len()..]);
    }
    out
}

/// One config line: `Section:Key = value`, escaped as the parser reads it.
pub fn line(section: &str, key: &str, value: &str) -> String {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('=', "\\=");
    format!("{} = {}\n", esc(&format!("{section}:{key}")), esc(value))
}

/// `base` (a file without its block) with a block of `lines` at the end;
/// `base` itself when there are none. A line with an empty section is a
/// comment, its value the text.
pub fn with_block(base: &[u8], lines: &[(String, String, String)]) -> Vec<u8> {
    if lines.is_empty() {
        return base.to_vec();
    }
    let mut out = base.to_vec();
    let begin = if base.is_empty() || base.ends_with(b"\n") {
        BEGIN
    } else {
        out.push(b'\n');
        BEGIN_NL
    };
    let mut text = format!("{begin}\n");
    for (s, k, v) in lines {
        if s.is_empty() {
            text.push_str(&format!("; {v}\n"));
        } else {
            text.push_str(&line(s, k, v));
        }
    }
    text.push_str(END);
    text.push('\n');
    out.extend_from_slice(&crate::config::to_latin1(&text));
    out
}

/// A config source that reads `files` (absolute path → new bytes, `None`
/// for a file removed) as an op would leave them, and every other file as
/// it is on disk under `root`: what an arena's configuration will say once
/// the op's writes are made.
pub struct Overlay<'a> {
    pub base: &'a dyn ConfSource,
    pub root: &'a Path,
    pub files: &'a std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>,
}

impl ConfSource for Overlay<'_> {
    fn find(&self, search_path: &str, repls: &[(char, &str)]) -> Option<PathBuf> {
        crate::config::search::find_on_path(search_path, repls, |rel| {
            let path = self.root.join(rel);
            match self.files.get(&path) {
                Some(bytes) => bytes.is_some(),
                None => path.is_file(),
            }
        })
        .map(|rel| self.root.join(rel))
    }

    fn read(&self, path: &Path) -> Option<Vec<u8>> {
        match self.files.get(path) {
            Some(bytes) => bytes.clone(),
            None => self.base.read(path),
        }
    }

    fn modified(&self, path: &Path) -> Option<std::time::SystemTime> {
        self.base.modified(path)
    }
}

/// A config source that reads every file without the store's block: what
/// the operator's own lines say.
pub struct Stripped<'a>(pub &'a dyn ConfSource);

impl ConfSource for Stripped<'_> {
    fn find(&self, search_path: &str, repls: &[(char, &str)]) -> Option<PathBuf> {
        self.0.find(search_path, repls)
    }

    fn read(&self, path: &Path) -> Option<Vec<u8>> {
        self.0.read(path).map(|b| strip(&b))
    }

    fn modified(&self, path: &Path) -> Option<std::time::SystemTime> {
        self.0.modified(path)
    }
}

/// Whether the file at `path`, on its own (no includes) and without the
/// block, sets `section:key`.
pub fn sets_own(path: &Path, section: &str, key: &str) -> bool {
    std::fs::read(path)
        .map(|b| {
            ConfigFile::from_text(&latin1(&strip(&b)))
                .get(section, key)
                .is_some()
        })
        .unwrap_or(false)
}

/// Adds `names` to a space-separated `[Lua] Modules` value, keeping its
/// entries and skipping names already there.
pub fn add_modules(base: &str, names: &[String]) -> String {
    let have = crate::lua::host::parse_modules(base);
    let mut out = base.trim().to_string();
    for n in names {
        if !have.contains_key(&n.to_ascii_lowercase()) {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(n);
        }
    }
    out
}

/// Adds `(id, version)` packs to a `[Packs]` list (`id version, ...`),
/// skipping ids in `taken`.
pub fn add_packs(base: &str, packs: &[(String, String)], taken: &[String]) -> String {
    let mut out = base.trim().trim_end_matches(',').trim().to_string();
    for (id, v) in packs {
        if taken.contains(id) {
            continue;
        }
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(&format!("{id} {v}"));
    }
    out
}

/// The pack ids a `[Packs]` list names.
pub fn pack_ids(list: &str) -> Vec<String> {
    list.split(',')
        .filter_map(|e| e.split_whitespace().next())
        .map(str::to_string)
        .collect()
}

/// The section a zone pack's look values are kept in (zone-link 0.23.0,
/// Zone packs): `Look:<pack_id>`.
pub fn look_section(pack_id: &str) -> String {
    format!("Look:{pack_id}")
}

/// One logical line of a file's own text, as the config parser reads it:
/// where it is (a `\` at the end joins the next line), and the full
/// `Section:Key` it sets, if it sets one, or the section it opens.
struct Logical {
    at: std::ops::Range<usize>,
    kind: LineKind,
}

enum LineKind {
    /// A comment or a blank line.
    Blank,
    /// A directive, or a line that sets nothing.
    Other,
    Section(String),
    Set {
        key: String,
        value: String,
    },
}

/// The logical lines of `text`, read as the parser does: directives are
/// [`LineKind::Other`], comments and blank lines [`LineKind::Blank`]; a key with a `:` is a
/// full key, any other is in the section above it. Unlike the parser, keys
/// and sections are not cut short, so a long pack id still matches.
fn logical_lines(text: &[u8]) -> Vec<Logical> {
    let mut out = Vec::new();
    let mut section: Option<String> = None;
    let mut i = 0;
    while i < text.len() {
        let start = i;
        let mut line = Vec::new();
        loop {
            let end = text[i..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(text.len(), |n| i + n);
            let mut chunk = &text[i..end];
            if let Some(n) = chunk.iter().position(|&b| b == b'\r' || b == 0) {
                chunk = &chunk[..n];
            }
            line.extend_from_slice(chunk);
            i = if end < text.len() { end + 1 } else { end };
            if line.last() == Some(&b'\\') && i < text.len() {
                line.pop();
            } else {
                break;
            }
        }
        // UTF-8 when it is (the zone writes values so), else Latin-1
        let trimmed = String::from_utf8(line.clone()).unwrap_or_else(|_| latin1(&line));
        let t = trimmed.trim_matches(|c: char| c.is_ascii_whitespace());
        let kind = if line.first() == Some(&b'#') {
            LineKind::Other
        } else if t.is_empty() || t.starts_with([';', '/']) {
            LineKind::Blank
        } else if let Some(rest) = t.strip_prefix('[') {
            let name = rest
                .trim_start_matches(|c: char| c == '[' || c.is_ascii_whitespace())
                .trim_end_matches(|c: char| c == ']' || c.is_ascii_whitespace())
                .to_string();
            section = Some(name.clone());
            LineKind::Section(name)
        } else {
            let (spot, rest) = unescape_until_eq(t);
            match rest.strip_prefix('=') {
                Some(v) if !spot.is_empty() => {
                    let spot = spot.trim_end_matches(|c: char| c.is_ascii_whitespace());
                    let value =
                        unescape_until_eq(v.trim_start_matches(|c: char| c.is_ascii_whitespace()))
                            .0;
                    let value = value.to_string();
                    let key = if spot.contains(':') {
                        Some(spot.to_string())
                    } else {
                        section.as_ref().map(|s| format!("{s}:{spot}"))
                    };
                    match key {
                        Some(key) => LineKind::Set { key, value },
                        None => LineKind::Other,
                    }
                }
                _ => LineKind::Other,
            }
        };
        out.push(Logical { at: start..i, kind });
    }
    out
}

/// The text up to the first unescaped `=` (all of it when there is none),
/// backslashes dropped before the character they escape, and the rest from
/// that `=` on.
fn unescape_until_eq(s: &str) -> (String, &str) {
    let mut out = String::new();
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => {
                if let Some((_, n)) = chars.next() {
                    out.push(n);
                }
            }
            '=' => return (out, &s[i..]),
            c => out.push(c),
        }
    }
    (out, "")
}

/// The full key's part after `<section>:`, compared without regard to ASCII
/// case, as the parser compares keys.
fn in_section<'a>(key: &'a str, section: &str) -> Option<&'a str> {
    let n = section.len();
    (key.len() > n
        && key.as_bytes()[n] == b':'
        && key.is_char_boundary(n)
        && key[..n].eq_ignore_ascii_case(section))
    .then(|| &key[n + 1..])
}

/// The values `pack_id`'s look section sets in a file's own text (without
/// the store's block), as `(key, value)` in byte order of the keys: each
/// key once without regard to case, the last line for it winning with its
/// spelling, as the parser keeps it.
pub fn look_values(text: &[u8], pack_id: &str) -> Vec<(String, String)> {
    let section = look_section(pack_id);
    let mut by: std::collections::BTreeMap<String, (String, String)> = Default::default();
    for l in logical_lines(text) {
        if let LineKind::Set { key, value } = l.kind
            && let Some(k) = in_section(&key, &section)
            && !k.is_empty()
        {
            by.insert(k.to_ascii_lowercase(), (k.to_string(), value));
        }
    }
    let mut out: Vec<(String, String)> = by.into_values().collect();
    out.sort();
    out
}

/// Whether a look value written as [`set_look_values`] writes it reads back
/// as it was given: a value ending in `\\` would join the next line, and
/// spaces at either end are not kept, so such a value can't be kept.
pub fn look_value_keeps(key: &str, value: &str) -> bool {
    // with a line after it, which a trailing `\\` would take
    let kv = (key.to_string(), value.to_string());
    let mut text = set_look_values(b"", "x", std::slice::from_ref(&kv));
    text.extend_from_slice(b"Look:x:\x01 = 1\n");
    let back = look_values(&text, "x");
    back.len() == 2 && back.contains(&kv)
}

/// The pack ids whose look sections a file's own text sets a value in.
pub fn look_packs(text: &[u8]) -> Vec<String> {
    let mut out: Vec<String> = logical_lines(text)
        .into_iter()
        .filter_map(|l| match l.kind {
            LineKind::Set { key, .. } => key
                .get(..5)
                .filter(|p| p.eq_ignore_ascii_case("look:"))
                .and_then(|_| key[5..].rsplit_once(':'))
                .map(|(id, _)| id.to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// A file's own text (without the store's block) with `pack_id`'s look
/// values set to `values`: every line that sets a key of its section goes,
/// and so does a `[Look:<pack_id>]` line left with nothing under it; then,
/// when there are values, the section is written again at the end, a line
/// each, in UTF-8. The rest of the file stays byte for byte.
pub fn set_look_values(text: &[u8], pack_id: &str, values: &[(String, String)]) -> Vec<u8> {
    let section = look_section(pack_id);
    let (mut out, _) = clear_section(text, &section);
    if !values.is_empty() {
        if !out.is_empty() && !out.ends_with(b"\n") {
            out.push(b'\n');
        }
        let esc = |s: &str| s.replace('\\', "\\\\").replace('=', "\\=");
        let mut add = format!("[{section}]\n");
        for (k, v) in values {
            add.push_str(&format!("{} = {}\n", esc(k), esc(v)));
        }
        // UTF-8, so a text value keeps every character (Latin-1 can't)
        out.extend_from_slice(add.as_bytes());
    }
    out
}

/// A file's own text (without the store's block) with every key of
/// `section` taken out, the section compared without regard to ASCII case
/// as the parser compares it: each line that sets one, under the section's
/// header or as a full `<section>:<key>` key, goes, and so does a header
/// of the section left with nothing under it. The rest of the file stays
/// byte for byte. Also gives the keys taken out, as the lines spelled them
/// (the part after `<section>:`), each once in the order first met.
///
/// zone-link 0.27.0, Applying: an op that adds a module to an arena clears
/// the module's section of the arena's own configuration first.
pub fn clear_section(text: &[u8], section: &str) -> (Vec<u8>, Vec<String>) {
    let lines = logical_lines(text);
    let mut drop = vec![false; lines.len()];
    let mut keys: Vec<String> = Vec::new();
    for (n, l) in lines.iter().enumerate() {
        if let LineKind::Set { key, .. } = &l.kind
            && let Some(k) = in_section(key, section)
        {
            drop[n] = true;
            if !keys.iter().any(|seen| seen.eq_ignore_ascii_case(k)) {
                keys.push(k.to_string());
            }
        }
    }
    // a header of the section with nothing left under it
    for n in 0..lines.len() {
        let LineKind::Section(s) = &lines[n].kind else {
            continue;
        };
        if !s.eq_ignore_ascii_case(section) {
            continue;
        }
        let empty = lines[n + 1..]
            .iter()
            .enumerate()
            .take_while(|(_, l)| !matches!(l.kind, LineKind::Section(_)))
            .all(|(k, l)| drop[n + 1 + k] || matches!(l.kind, LineKind::Blank));
        if empty {
            drop[n] = true;
        }
    }
    let mut out = Vec::with_capacity(text.len());
    for (n, l) in lines.iter().enumerate() {
        if !drop[n] {
            out.extend_from_slice(&text[l.at.clone()]);
        }
    }
    (out, keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(s: &str, k: &str, v: &str) -> (String, String, String) {
        (s.into(), k.into(), v.into())
    }

    #[test]
    fn a_block_comes_off_byte_for_byte() {
        for base in [
            &b""[..],
            b"[Lua]\nModules = a\n",
            b"[Lua]\nModules = a",
            b"; x\r\n",
        ] {
            let with = with_block(base, &[l("Lua", "Modules", "a b"), l("b", "K", "x=y\\z")]);
            assert_ne!(with, base);
            assert_eq!(strip(&with), base, "{:?}", String::from_utf8_lossy(&with));
            // building it again on the stripped file gives the same file
            assert_eq!(
                with_block(
                    &strip(&with),
                    &[l("Lua", "Modules", "a b"), l("b", "K", "x=y\\z")]
                ),
                with
            );
        }
        assert_eq!(with_block(b"x\n", &[]), b"x\n");
    }

    #[test]
    fn the_block_reads_back_and_wins() {
        let text = with_block(
            b"[Lua]\nModules = a\n[b]\nK = 1\n",
            &[l("Lua", "Modules", "a b"), l("b", "K", "x=y\\z")],
        );
        let f = ConfigFile::from_text(&latin1(&text));
        assert_eq!(f.get("Lua", "Modules"), Some("a b"));
        assert_eq!(f.get("b", "K"), Some("x=y\\z"));
        let base = ConfigFile::from_text(&latin1(&strip(&text)));
        assert_eq!(base.get("b", "K"), Some("1"));
    }

    fn v(k: &str, x: &str) -> (String, String) {
        (k.into(), x.into())
    }

    #[test]
    fn look_values_read_both_forms_last_spelling_wins() {
        let text = b"[Lua]\nModules = a\n[Look:x.hud]\nlook.Credits = left\n; look.gone = 1\nLook:x.hud:look.accent = #fff\n[other]\nlook.notices = 1\nLOOK:X.HUD:look.credits = radar\n";
        assert_eq!(
            look_values(text, "x.hud"),
            [v("look.accent", "#fff"), v("look.credits", "radar")]
        );
        assert_eq!(look_packs(text), ["x.hud"]);
        assert!(look_values(text, "y").is_empty());
    }

    #[test]
    fn a_value_keeps_characters_latin_1_lacks() {
        let text = set_look_values(b"", "x", &[v("look.t", "\u{2605} GO")]);
        assert_eq!(look_values(&text, "x"), [v("look.t", "\u{2605} GO")]);
        // an operator's Latin-1 line still reads
        assert_eq!(
            look_values(b"[Look:x]\nlook.t = caf\xe9\n", "x"),
            [v("look.t", "caf\u{e9}")]
        );
    }

    #[test]
    fn a_long_pack_id_is_not_cut_short() {
        let id = "a".repeat(64);
        let text = set_look_values(b"", &id, &[v("look.k", "1")]);
        assert_eq!(look_values(&text, &id), [v("look.k", "1")]);
    }

    #[test]
    fn setting_look_values_keeps_the_rest_byte_for_byte() {
        let base = b"; top\r\n[Look:x]\nlook.a = 1\n[Lua]\nModules = m\n[Look:y]\nlook.b = 2\nLook:x:look.c = 3 \\\n4\n";
        let set = set_look_values(base, "x", &[v("look.a", "5"), v("look.d", "x=y")]);
        assert_eq!(
            latin1(&set),
            "; top\r\n[Lua]\nModules = m\n[Look:y]\nlook.b = 2\n[Look:x]\nlook.a = 5\nlook.d = x\\=y\n"
        );
        assert_eq!(
            look_values(&set, "x"),
            [v("look.a", "5"), v("look.d", "x=y")]
        );
        assert_eq!(look_values(&set, "y"), [v("look.b", "2")]);
        // the parser reads it the same
        let f = ConfigFile::from_text(&latin1(&set));
        assert_eq!(f.get("Look:x", "look.d"), Some("x=y"));
        assert_eq!(f.get("Lua", "Modules"), Some("m"));
        // none left: the section goes, and the file is as it was without it
        let none = set_look_values(&set, "x", &[]);
        assert_eq!(
            latin1(&none),
            "; top\r\n[Lua]\nModules = m\n[Look:y]\nlook.b = 2\n"
        );
        // a header with only comments left under it goes; one with an
        // include stays, so the included lines keep their section
        let gone = set_look_values(b"[Look:x]\nlook.a = 1\n; note\n", "x", &[]);
        assert_eq!(latin1(&gone), "; note\n");
        let kept = set_look_values(b"[Look:x]\nlook.a = 1\n#include y\n", "x", &[]);
        assert_eq!(latin1(&kept), "[Look:x]\n#include y\n");
    }

    #[test]
    fn a_value_that_would_not_read_back_is_found() {
        assert!(look_value_keeps("look.t", "a\\b = c"));
        assert!(!look_value_keeps("look.t", "a\\"));
        assert!(!look_value_keeps("look.t", " GO"));
        assert!(!look_value_keeps("look.t", "GO "));
        // and a value ending in a backslash would take the next line
        let text = set_look_values(b"", "x", &[v("look.a", "a\\"), v("look.b", "1")]);
        assert_ne!(
            look_values(&text, "x"),
            [v("look.a", "a\\"), v("look.b", "1")]
        );
    }

    #[test]
    fn clearing_a_section_takes_every_key_of_it_and_keeps_the_rest() {
        let text = b"[General]\nMap = a.lvl\n\
[flag_duel]\nRounds = 3\n; a note\nextra = 1\n\
[Misc]\nFlag_Duel:RoundSecs = 9\nGreet = hi\n\
[Flag_Duel]\nROUNDS = 4\n\
[flag_duel.more]\nKept = 1\n\
#include other.conf\n";
        let (out, keys) = clear_section(text, "Flag_Duel");
        assert_eq!(keys, ["Rounds", "extra", "RoundSecs"]);
        assert_eq!(
            String::from_utf8(out).expect("text"),
            // a header left with a comment only goes; the comment stays
            "[General]\nMap = a.lvl\n; a note\n\
[Misc]\nGreet = hi\n\
[flag_duel.more]\nKept = 1\n\
#include other.conf\n"
        );
        // nothing of the section: the text as it was
        let text = b"[Misc]\nGreet = hi\n";
        assert_eq!(
            clear_section(text, "flag_duel"),
            (text.to_vec(), Vec::new())
        );
    }

    #[test]
    fn lists_grow_without_repeats() {
        assert_eq!(add_modules("a, B", &["b".into(), "c".into()]), "a, B c");
        assert_eq!(add_modules("", &["c".into()]), "c");
        assert_eq!(
            add_packs(
                "x 1.0.0,",
                &[("y".into(), "2.0.0".into()), ("x".into(), "1.0.0".into())],
                &pack_ids("x 1.0.0")
            ),
            "x 1.0.0, y 2.0.0"
        );
        assert_eq!(pack_ids(" x 1.0.0 , y 2.0.0"), ["x", "y"]);
    }
}
