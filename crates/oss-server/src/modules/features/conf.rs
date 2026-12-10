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
