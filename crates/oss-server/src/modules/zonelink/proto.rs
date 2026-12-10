//! Zone-link frames, codes and the proof (spec `zone-link` 0.3.1): pure
//! functions, run by the conformance vectors.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The protocol version this module speaks.
pub const PROTOCOL: u32 = 1;
/// The WebSocket subprotocol.
pub const SUBPROTOCOL: &str = "zone-link.1";
/// Largest frame either side accepts, in bytes of UTF-8.
pub const MAX_FRAME: usize = 4 * 1024 * 1024;
/// The stages of `install_feature` and `update_feature`, in order, as a
/// `progress` frame names them.
pub const STAGES: [&str; 4] = ["fetching", "checking", "installing", "starting"];
/// The largest integer a JSON number carries exactly, 2^53 − 1.
pub const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
/// The code alphabet (Crockford's base 32).
const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Why a frame was refused (the spec's harness errors).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// Not a JSON object, or a member missing, mistyped or out of range.
    Malformed,
    /// Over the size limit.
    Oversize,
    /// `type` names no frame of this version.
    UnknownType,
}

impl FrameError {
    /// The spec's error code.
    pub fn code(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::Oversize => "oversize",
            Self::UnknownType => "unknown_type",
        }
    }
}

/// `{"code", "message"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorObj {
    /// What went wrong, from the spec's lists.
    pub code: String,
    /// For a person to read.
    #[serde(default)]
    pub message: String,
    /// The members only some errors have (a feature op's `stage`,
    /// `rolled_back`, `arena`, `check`, `unmet`, `settings`, `by`).
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl ErrorObj {
    /// An error object.
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            extra: Map::new(),
        }
    }
}

/// Server software, as in `hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Software {
    /// Program name.
    pub name: String,
    /// Its version.
    pub version: String,
}

/// A claim in `hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    /// The code, in normal form.
    pub code: String,
    /// Who typed it, or `None` when it came from configuration.
    pub name: Option<String>,
}

/// Every frame of zone-link 0.3.1.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(missing_docs)]
pub enum Frame {
    Hello {
        protocol: u32,
        software: Software,
        ops: Vec<String>,
        scopes: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        zone_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claim: Option<Claim>,
    },
    Challenge {
        nonce: String,
    },
    Auth {
        proof: String,
    },
    Welcome {
        zone_id: String,
        secret: String,
        binding: Option<String>,
    },
    Ready {
        zone_id: String,
        /// Since 0.3.1: the highest arena-log `seq` the site holds; the zone
        /// catches it up from there.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_u64"
        )]
        arena_after: Option<u64>,
        /// Since 0.4.0: whether the site reads `changed` events.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_bool"
        )]
        arena_changes: Option<bool>,
    },
    Bind {
        #[serde(rename = "ref")]
        reference: String,
        code: String,
        name: String,
    },
    Bound {
        #[serde(rename = "ref")]
        reference: String,
        binding: String,
    },
    BindFailed {
        #[serde(rename = "ref")]
        reference: String,
        error: ErrorObj,
    },
    Unbind {
        binding: String,
    },
    Unlink,
    Req {
        id: String,
        op: String,
        binding: String,
        #[serde(default)]
        args: Map<String, Value>,
    },
    Res {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ok: Option<Map<String, Value>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<ErrorObj>,
    },
    /// Since 0.2.0: the stage an `install_feature` or `update_feature` has
    /// begun, sent before its `res`.
    Progress {
        id: String,
        stage: String,
    },
    /// Since 0.3.0: an event of the arena log; since 0.3.1 with the
    /// arena's record as it is when sent.
    ArenaEvent {
        event: super::arenas::Event,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        record: Option<super::arenas::Record>,
    },
    Revoked,
    Error {
        error: ErrorObj,
    },
}

const TYPES: &[&str] = &[
    "hello",
    "challenge",
    "auth",
    "welcome",
    "ready",
    "bind",
    "bound",
    "bind_failed",
    "unbind",
    "unlink",
    "req",
    "res",
    "progress",
    "arena_event",
    "revoked",
    "error",
];

/// An optional member that, when present, is `true` or `false`.
fn present_bool<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(d).map(Some)
}

/// An optional member that, when present, is a whole number (`null` is not
/// one).
fn present_u64<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(d).map(Some)
}

/// An identifier: 1–64 of `A–Z a–z 0–9 _ -`.
pub fn is_identifier(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A player name: 1–24 characters, no control character.
pub fn is_name(s: &str) -> bool {
    (1..=24).contains(&s.chars().count()) && !s.chars().any(char::is_control)
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_code(s: &str) -> bool {
    s.len() == 8 && s.bytes().all(|b| ALPHABET.contains(&b))
}

fn is_error(e: &ErrorObj) -> bool {
    let mut b = e.code.bytes();
    b.next().is_some_and(|c| c.is_ascii_lowercase())
        && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

/// The most characters an error's `message` has (zone-link, Errors).
pub const MAX_MESSAGE: usize = 300;

/// `s` held to [`MAX_MESSAGE`] characters, with an ellipsis if cut.
fn cut(s: &str) -> String {
    if s.chars().count() <= MAX_MESSAGE {
        return s.to_owned();
    }
    let mut t: String = s.chars().take(MAX_MESSAGE - 1).collect();
    t.push('…');
    t
}

fn short(s: &str) -> bool {
    (1..=64).contains(&s.chars().count())
}

impl Frame {
    fn valid(&self) -> bool {
        match self {
            Frame::Hello {
                software,
                zone_id,
                claim,
                ..
            } => {
                short(&software.name)
                    && short(&software.version)
                    && match (zone_id, claim) {
                        (Some(z), None) => is_identifier(z),
                        (None, Some(c)) => {
                            is_code(&c.code) && c.name.as_deref().is_none_or(is_name)
                        }
                        _ => false,
                    }
            }
            Frame::Challenge { nonce } => is_hex64(nonce),
            Frame::Auth { proof } => is_hex64(proof),
            Frame::Welcome {
                zone_id,
                secret,
                binding,
            } => {
                is_identifier(zone_id)
                    && is_hex64(secret)
                    && binding.as_deref().is_none_or(is_identifier)
            }
            Frame::Ready {
                zone_id,
                arena_after,
                ..
            } => is_identifier(zone_id) && arena_after.is_none_or(|n| n <= MAX_SAFE_INTEGER),
            Frame::Bind {
                reference,
                code,
                name,
            } => is_identifier(reference) && is_code(code) && is_name(name),
            Frame::Bound { reference, binding } => {
                is_identifier(reference) && is_identifier(binding)
            }
            Frame::BindFailed { reference, error } => is_identifier(reference) && is_error(error),
            Frame::Unbind { binding } => is_identifier(binding),
            Frame::Req {
                id, binding, op, ..
            } => is_identifier(id) && is_identifier(binding) && !op.is_empty(),
            Frame::Res { id, ok, error } => {
                is_identifier(id)
                    && match (ok, error) {
                        (Some(_), None) => true,
                        (None, Some(e)) => is_error(e),
                        _ => false,
                    }
            }
            Frame::Progress { id, stage } => is_identifier(id) && STAGES.contains(&stage.as_str()),
            Frame::ArenaEvent { event, record } => {
                event.valid()
                    && record
                        .as_ref()
                        .is_none_or(|r| r.valid() && r.name == event.arena)
            }
            Frame::Error { error } => is_error(error),
            Frame::Unlink | Frame::Revoked => true,
        }
    }

    /// The frame as JSON text, with every error message held to
    /// [`MAX_MESSAGE`] characters.
    pub fn to_text(&self) -> String {
        let long = |e: &ErrorObj| {
            e.message.chars().count() > MAX_MESSAGE
                || e.extra
                    .get("check")
                    .and_then(|c| c.get("message"))
                    .and_then(Value::as_str)
                    .is_some_and(|m| m.chars().count() > MAX_MESSAGE)
        };
        let bounded;
        let f = match self {
            Frame::Res { error: Some(e), .. } | Frame::Error { error: e } if long(e) => {
                let mut f = self.clone();
                if let Frame::Res { error: Some(e), .. } | Frame::Error { error: e } = &mut f {
                    e.message = cut(&e.message);
                    if let Some(Value::String(m)) =
                        e.extra.get_mut("check").and_then(|c| c.get_mut("message"))
                    {
                        *m = cut(m);
                    }
                }
                bounded = f;
                &bounded
            }
            _ => self,
        };
        serde_json::to_string(f).unwrap_or_default()
    }
}

/// Parses one frame as a receiver does, with a limit of `max_bytes`.
pub fn parse_frame(text: &str, max_bytes: usize) -> Result<Frame, FrameError> {
    if text.len() > max_bytes {
        return Err(FrameError::Oversize);
    }
    let v: Value = serde_json::from_str(text).map_err(|_| FrameError::Malformed)?;
    let ty = v
        .as_object()
        .and_then(|o| o.get("type"))
        .and_then(Value::as_str)
        .ok_or(FrameError::Malformed)?;
    if !TYPES.contains(&ty) {
        return Err(FrameError::UnknownType);
    }
    let mut f: Frame = serde_json::from_value(v).map_err(|_| FrameError::Malformed)?;
    // only a `changed` event carries `change`; any other kind's is ignored
    if let Frame::ArenaEvent { event, .. } = &mut f
        && event.kind != super::arenas::Kind::Changed
    {
        event.change = None;
    }
    if f.valid() {
        Ok(f)
    } else {
        Err(FrameError::Malformed)
    }
}

/// Whether `s` is a valid `zone_info` `play_url` (zone-link 0.7.0): 9–512
/// bytes of printable ASCII with no space, `https://` in lower case, an
/// authority of a host of 1–253 of `A`–`Z`, `a`–`z`, `0`–`9`, `.` and `-`
/// with an optional port from 1 to 65535 without leading zeros, and no
/// `#`.
pub fn is_play_url(s: &str) -> bool {
    if !(9..=512).contains(&s.len()) || !s.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return false;
    }
    let Some(rest) = s.strip_prefix("https://") else {
        return false;
    };
    if s.contains('#') {
        return false;
    }
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    let host_ok = (1..=253).contains(&host.len())
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    let port_ok = port.is_none_or(|p| {
        !p.is_empty()
            && !p.starts_with('0')
            && p.len() <= 5
            && p.bytes().all(|b| b.is_ascii_digit())
            && p.parse::<u32>().is_ok_and(|n| (1..=65535).contains(&n))
    });
    host_ok && port_ok
}

/// The link into `arena` from a valid `play_url` (zone-link 0.7.0,
/// `join_link`): `?arena=` (`&arena=` when it has a `?`) and the name with
/// every byte but `A`–`Z`, `a`–`z`, `0`–`9`, `-`, `.`, `_` and `~` as `%XX`.
pub fn join_link(play_url: &str, arena: &str) -> Option<String> {
    if !is_play_url(play_url) {
        return None;
    }
    let mut out = String::from(play_url);
    out.push_str(if play_url.contains('?') {
        "&arena="
    } else {
        "?arena="
    });
    for b in arena.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    Some(out)
}

/// Puts a code in normal form, or `None` if it is not a code.
pub fn normalize_code(code: &str) -> Option<String> {
    let out: String = code
        .chars()
        .filter(|c| *c != ' ' && *c != '-')
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        })
        .collect();
    is_code(&out).then_some(out)
}

/// The proof: HMAC-SHA256 keyed with the secret over
/// `"zone-link/1 auth\n" + zone_id + "\n" + nonce`, in lower-case hex.
pub fn auth_proof(secret: &[u8], zone_id: &str, nonce: &str) -> String {
    use hmac::Mac;
    let mut mac = <hmac::Hmac<sha2::Sha256> as Mac>::new_from_slice(secret)
        .expect("HMAC takes a key of any length");
    mac.update(b"zone-link/1 auth\n");
    mac.update(zone_id.as_bytes());
    mac.update(b"\n");
    mac.update(nonce.as_bytes());
    hex(&mac.finalize().into_bytes())
}

/// Lower-case hex.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Decodes 64 hex digits into 32 bytes.
pub fn unhex32(s: &str) -> Option<[u8; 32]> {
    if !is_hex64(s) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_messages_are_held_to_300_characters_on_the_wire() {
        let url = format!("https://bundles.example/{}", "a/".repeat(1000));
        let mut e = ErrorObj::new(
            "source_denied",
            format!("{url} is not from a source this zone fetches from."),
        );
        e.extra.insert(
            "check".into(),
            serde_json::json!({"code": "x", "where": "y", "message": "é".repeat(400)}),
        );
        for f in [
            Frame::Res {
                id: "r1".into(),
                ok: None,
                error: Some(e.clone()),
            },
            Frame::Error { error: e.clone() },
        ] {
            let v: Value = serde_json::from_str(&f.to_text()).expect("json");
            let m = v["error"]["message"].as_str().expect("message");
            assert_eq!(m.chars().count(), MAX_MESSAGE, "{m}");
            assert!(m.ends_with('…'));
            let c = v["error"]["check"]["message"].as_str().expect("check");
            assert_eq!(c.chars().count(), MAX_MESSAGE);
            assert_eq!(v["error"]["code"], "source_denied");
            assert!(parse_frame(&f.to_text(), 1 << 20).is_ok());
        }
        // a short one is sent as it is
        let f = Frame::Error {
            error: ErrorObj::new("busy", "Another op is running."),
        };
        assert!(f.to_text().contains("\"Another op is running.\""));
    }
}
