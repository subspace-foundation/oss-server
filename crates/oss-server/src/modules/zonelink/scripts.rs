//! Owner scripts (zone-link 0.27.0): an arena's scripts, their saved data
//! and their log as the script ops keep them, and the checks a script's name
//! and source pass before the zone keeps them.
//!
//! The ops themselves are owner writes and reads in [`super::writes`]; this
//! module holds what they share with the zone that keeps the scripts.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::proto::ErrorObj;

/// The most scripts one arena keeps.
pub const MAX_SCRIPTS: usize = 8;
/// The most bytes of one script's source.
pub const MAX_SOURCE: usize = 65536;
/// The lines the script log keeps for each arena.
pub const LOG_LINES: usize = 50;
/// The most bytes of one log line.
pub const LOG_LINE_BYTES: usize = 200;
/// `ScriptStoreMaxBytes`' default and its largest value.
pub const STORE_MAX_DEFAULT: u64 = 65536;
pub const STORE_MAX_LIMIT: u64 = 1_048_576;

/// One script of an arena.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Script {
    /// Its name, in lower case.
    pub script: String,
    /// Its Lua text.
    pub source: String,
    pub enabled: bool,
    /// It failed (its load, or the sandbox stopped it) and has not been
    /// tried again since.
    #[serde(default)]
    pub failed: bool,
}

/// One line of an arena's script log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    /// Seconds since 1970-01-01 UTC.
    pub at: u64,
    pub script: String,
    pub line: String,
}

/// An arena's scripts, their shared saved data and their log.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scripts {
    #[serde(default)]
    pub scripts: Vec<Script>,
    #[serde(default)]
    pub data: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub log: Vec<LogLine>,
}

impl Scripts {
    /// The script named `name` (already lower case).
    pub fn get(&self, name: &str) -> Option<&Script> {
        self.scripts.iter().find(|s| s.script == name)
    }

    /// The bytes the saved data holds: every key and value added up.
    pub fn store_bytes(&self) -> u64 {
        self.data
            .iter()
            .map(|(k, v)| (k.len() + v.len()) as u64)
            .sum()
    }

    /// The scripts in the order results give them: `game` first, then the
    /// rest in byte order of their names.
    pub fn ordered(&self) -> Vec<&Script> {
        let mut list: Vec<&Script> = self.scripts.iter().collect();
        list.sort_by(|a, b| {
            (a.script != "game", a.script.as_bytes())
                .cmp(&(b.script != "game", b.script.as_bytes()))
        });
        list
    }

    /// Appends a log line, cut to [`LOG_LINE_BYTES`] at a character
    /// boundary, keeping the last [`LOG_LINES`].
    pub fn note(&mut self, at: u64, script: &str, line: &str) {
        self.log.push(LogLine {
            at,
            script: script.to_owned(),
            line: cut(line, LOG_LINE_BYTES).to_owned(),
        });
        let over = self.log.len().saturating_sub(LOG_LINES);
        self.log.drain(..over);
    }
}

/// `s` cut to at most `max` bytes at a character boundary.
fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// A script name in lower case: `game`, or 1–32 of `a–z 0–9 _ -` starting
/// with a letter, compared without regard to case.
pub fn script_name(s: &str) -> Option<String> {
    let lower = s.to_ascii_lowercase();
    let ok = (1..=32).contains(&lower.len())
        && lower.as_bytes()[0].is_ascii_lowercase()
        && lower
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    ok.then_some(lower)
}

/// A script's state in results, from what it is and whether it runs now.
/// `on`: owner scripts are on for the zone; `runs`: the zone runs it now.
pub fn state(s: &Script, on: bool, runs: bool) -> &'static str {
    if !on {
        "off"
    } else if !s.enabled {
        "disabled"
    } else if s.failed {
        "failed"
    } else if runs {
        "running"
    } else {
        "stopped"
    }
}

/// The SHA-256 of `source`, in hex.
pub fn sha256(source: &str) -> String {
    hex(&Sha256::digest(source.as_bytes()))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A script entry: `{"script", "size", "sha256", "enabled", "state"}`.
pub fn entry(s: &Script, state: &str) -> Value {
    json!({
        "script": s.script,
        "size": s.source.len(),
        "sha256": sha256(&s.source),
        "enabled": s.enabled,
        "state": state,
    })
}

/// The checks a source passes before it is compiled: at most
/// [`MAX_SOURCE`] bytes (`too_large`); no zero byte, and not a compiled
/// chunk (`bad_request`). A JSON string is always valid UTF-8.
pub fn check_source(source: &str) -> Result<(), ErrorObj> {
    if source.len() > MAX_SOURCE {
        return Err(ErrorObj::new(
            "too_large",
            "A script is at most 65536 bytes.",
        ));
    }
    if source.as_bytes().contains(&0) {
        return Err(ErrorObj::new(
            "bad_request",
            "A script's source holds no zero byte.",
        ));
    }
    if source.as_bytes().first() == Some(&0x1b) {
        return Err(ErrorObj::new(
            "bad_request",
            "A script is source text, never a compiled chunk.",
        ));
    }
    Ok(())
}

/// Compiles `source` with the sandbox's engine, as a chunk in text mode,
/// without running it: `compile_failed` with `errors`, one
/// `{"line", "message"}`, when it doesn't compile.
pub fn compile(source: &str) -> Result<(), ErrorObj> {
    use oss_sandbox::mlua::{Lua, chunk::ChunkMode};
    const NAME: &str = "script";
    let lua = Lua::new();
    let compiled = lua
        .load(source)
        .set_name(format!("={NAME}"))
        .set_mode(ChunkMode::Text)
        .into_function();
    let Err(e) = compiled else {
        return Ok(());
    };
    let text = match &e {
        oss_sandbox::mlua::Error::SyntaxError { message, .. } => message.clone(),
        other => other.to_string(),
    };
    let (line, message) = error_line(&text, NAME);
    let mut err = ErrorObj::new("compile_failed", "The script doesn't compile.");
    err.extra.insert(
        "errors".into(),
        json!([{ "line": line, "message": message }]),
    );
    Err(err)
}

/// The line and message of a compiler error `"<name>:<line>: <message>"`;
/// line 1 and the whole text when it has no line.
fn error_line(text: &str, name: &str) -> (u64, String) {
    let first = text.lines().next().unwrap_or("");
    let rest = first.strip_prefix(name).and_then(|r| r.strip_prefix(':'));
    if let Some(rest) = rest
        && let Some((n, msg)) = rest.split_once(':')
        && let Ok(line) = n.trim().parse::<u64>()
    {
        return (line.max(1), msg.trim().to_owned());
    }
    (1, first.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(script_name("Game").as_deref(), Some("game"));
        assert_eq!(script_name("a_b-9").as_deref(), Some("a_b-9"));
        assert_eq!(script_name("1st"), None);
        assert_eq!(script_name("my script"), None);
        assert_eq!(script_name(""), None);
        assert_eq!(
            script_name(&"a".repeat(32)).as_deref(),
            Some(&*"a".repeat(32))
        );
        assert_eq!(script_name(&"a".repeat(33)), None);
    }

    #[test]
    fn compiles_and_reports_the_first_error_line() {
        assert!(compile("print(1)\n").is_ok());
        let e = compile("local x =\nend\n").expect_err("broken");
        assert_eq!(e.code, "compile_failed");
        assert_eq!(e.extra["errors"][0]["line"], 2);
        assert!(
            !e.extra["errors"][0]["message"]
                .as_str()
                .unwrap_or("")
                .is_empty()
        );
    }

    #[test]
    fn source_checks() {
        assert_eq!(
            check_source(&"-".repeat(MAX_SOURCE + 1))
                .expect_err("big")
                .code,
            "too_large"
        );
        assert!(check_source(&"-".repeat(MAX_SOURCE)).is_ok());
        assert_eq!(
            check_source("print(1)\0").expect_err("zero").code,
            "bad_request"
        );
        assert_eq!(
            check_source("\u{1b}Lua").expect_err("chunk").code,
            "bad_request"
        );
    }

    #[test]
    fn states_in_order() {
        let s = |enabled, failed| Script {
            script: "x".into(),
            source: String::new(),
            enabled,
            failed,
        };
        assert_eq!(state(&s(false, true), false, true), "off");
        assert_eq!(state(&s(false, true), true, true), "disabled");
        assert_eq!(state(&s(true, true), true, true), "failed");
        assert_eq!(state(&s(true, false), true, true), "running");
        assert_eq!(state(&s(true, false), true, false), "stopped");
    }

    #[test]
    fn the_log_keeps_its_last_lines_cut_at_a_character() {
        let mut s = Scripts::default();
        for n in 0..60 {
            s.note(n, "game", &format!("line {n}"));
        }
        assert_eq!(s.log.len(), LOG_LINES);
        assert_eq!(s.log[0].line, "line 10");
        s.note(1, "game", &"é".repeat(150));
        assert_eq!(s.log.last().map(|l| l.line.len()), Some(200));
        s.note(1, "game", &format!("a{}", "é".repeat(150)));
        assert_eq!(s.log.last().map(|l| l.line.len()), Some(199));
    }
}
