//! Zone-link frames, codes and the proof (spec `zone-link` 0.2.1): pure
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

/// Every frame of zone-link 0.2.1.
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
    "revoked",
    "error",
];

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
            Frame::Ready { zone_id } => is_identifier(zone_id),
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
            Frame::Error { error } => is_error(error),
            Frame::Unlink | Frame::Revoked => true,
        }
    }

    /// The frame as JSON text.
    pub fn to_text(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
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
    let f: Frame = serde_json::from_value(v).map_err(|_| FrameError::Malformed)?;
    if f.valid() {
        Ok(f)
    } else {
        Err(FrameError::Malformed)
    }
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
