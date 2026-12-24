//! Chat tokens (spec `zone-link` 0.26.0, "Chat tokens"): a linked site lets
//! a signed-in account log in to the zone's chat as the player name it is
//! bound to, without that name's password.
//!
//! The token (`zlc1.<binding>.<expires>.<nonce>.<mac>`) is longer than the
//! 31 bytes a login's password keeps, so it is checked where the text login
//! arrives (the `webstatus` chat bridge) with [`begin`]. A good token becomes
//! a one-time **ticket**, short enough for the password field, that the
//! bridge sends to the zone's chat port in its place. `auth_file` takes the
//! ticket with [`take_ticket`] as its password check and nothing else: a
//! locked name stays locked, bans and the bot-name guard run as for any
//! login, and a second login replaces the first. A token login is not
//! authenticated, so it never gets a staff group.
//!
//! Off unless `[ZoneLink] ChatTokens = 1`. Used nonces are kept in memory
//! only; tokens whose expiry is within 60 seconds of the module's start are
//! refused, so none from before a restart is accepted again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use hmac::Mac;

use crate::zone::Zone;

use super::ZoneLink;
use super::proto::{hex, is_identifier, unhex32};

/// The tag a chat token starts with.
pub const TAG: &str = "zlc1";
/// What a password starts with to be read as a chat token (when they are
/// on): the tag and its `.`. Any other password is a password.
pub const PREFIX: &str = "zlc1.";
/// How far ahead of the zone's clock a token's expiry may be, in seconds.
pub const MAX_AHEAD: u64 = 60;
/// The tag a ticket starts with.
pub const TICKET_TAG: &str = "zlt.";
/// How long a ticket stays good, in seconds.
const TICKET_SECS: u64 = 30;
/// Tickets waiting at once; past it, token logins are refused until some
/// are taken or expire.
const MAX_TICKETS: usize = 256;

/// Which check refused a token (the spec's harness error codes). The player
/// is never told which: to them each one is a wrong password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenError {
    /// Not of the token's form.
    BadToken,
    /// The MAC does not check.
    BadMac,
    /// No such binding, or it names another player.
    NotBound,
    /// The expiry has passed.
    Expired,
    /// The expiry is more than [`MAX_AHEAD`] seconds away.
    TooFar,
    /// The token may be from before the zone started.
    BeforeStart,
    /// The nonce was accepted before.
    Replayed,
}

impl TokenError {
    /// The spec's code for this refusal.
    pub fn code(self) -> &'static str {
        match self {
            Self::BadToken => "bad_token",
            Self::BadMac => "bad_mac",
            Self::NotBound => "not_bound",
            Self::Expired => "expired",
            Self::TooFar => "too_far",
            Self::BeforeStart => "before_start",
            Self::Replayed => "replayed",
        }
    }
}

/// What a good token leaves the zone to record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    /// The token's binding.
    pub binding: String,
    /// Its nonce, kept until `keep_until`.
    pub nonce: String,
    /// Its expiry, in seconds since 1970.
    pub keep_until: u64,
}

fn mac(secret: &[u8; 32], binding: &str, name: &str, expires: &str, nonce: &str) -> [u8; 32] {
    let mut m = <hmac::Hmac<sha2::Sha256> as Mac>::new_from_slice(secret)
        .expect("HMAC takes a key of any length");
    m.update(b"zone-link/1 chat\n");
    m.update(binding.as_bytes());
    m.update(b"\n");
    m.update(name.to_ascii_lowercase().as_bytes());
    m.update(b"\n");
    m.update(expires.as_bytes());
    m.update(b"\n");
    m.update(nonce.as_bytes());
    m.finalize().into_bytes().into()
}

/// The token a site makes (the harness op `chat_token`). `nonce` is 32
/// lower-case hex digits.
pub fn make(secret: &[u8; 32], binding: &str, name: &str, expires: u64, nonce: &str) -> String {
    let e = expires.to_string();
    let m = hex(&mac(secret, binding, name, &e, nonce));
    format!("{TAG}.{binding}.{e}.{nonce}.{m}")
}

fn lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn decimal_expiry(s: &str) -> Option<u64> {
    let ok =
        (1..=10).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()) && !s.starts_with('0');
    ok.then(|| s.parse().ok()).flatten()
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// The zone's checks of a token, in the spec's order (the harness op
/// `check_chat_token`). `name` is the login's name; `now` and `started` are
/// seconds since 1970; `used` holds the nonces already accepted.
pub fn check(
    secret: &[u8; 32],
    bindings: &BTreeMap<String, String>,
    name: &str,
    token: &str,
    now: u64,
    started: u64,
    used: &HashSet<String>,
) -> Result<Accepted, TokenError> {
    let parts: Vec<&str> = token.split('.').collect();
    let [tag, binding, expires, nonce, m] = parts[..] else {
        return Err(TokenError::BadToken);
    };
    let e = decimal_expiry(expires);
    let m = (lower_hex(m, 64)).then(|| unhex32(m)).flatten();
    let (Some(e), Some(m)) = (e, m) else {
        return Err(TokenError::BadToken);
    };
    if tag != TAG || !is_identifier(binding) || !lower_hex(nonce, 32) {
        return Err(TokenError::BadToken);
    }
    if !constant_eq(&mac(secret, binding, name, expires, nonce), &m) {
        return Err(TokenError::BadMac);
    }
    match bindings.get(binding) {
        Some(n) if n.eq_ignore_ascii_case(name) => {}
        _ => return Err(TokenError::NotBound),
    }
    if e <= now {
        return Err(TokenError::Expired);
    }
    if e > now.saturating_add(MAX_AHEAD) {
        return Err(TokenError::TooFar);
    }
    if e <= started.saturating_add(MAX_AHEAD) {
        return Err(TokenError::BeforeStart);
    }
    if used.contains(nonce) {
        return Err(TokenError::Replayed);
    }
    Ok(Accepted {
        binding: binding.to_owned(),
        nonce: nonce.to_owned(),
        keep_until: e,
    })
}

/// Seconds since 1970 on the zone's clock.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The zone's token state: when the module started, the nonces accepted
/// (with their expiries) and the tickets waiting to be used.
#[derive(Debug)]
pub struct ChatTokens {
    started: u64,
    used: HashMap<String, u64>,
    tickets: HashMap<String, (String, u64)>,
}

impl ChatTokens {
    /// State for a module that starts at `started` (seconds since 1970).
    pub fn new(started: u64) -> Self {
        Self {
            started,
            used: HashMap::new(),
            tickets: HashMap::new(),
        }
    }

    /// Tickets left for logins and not yet taken.
    pub fn tickets_waiting(&self) -> usize {
        self.tickets.len()
    }
}

/// What [`begin`] made of a login's password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Begin {
    /// Chat tokens are off (or the module is not loaded): the password is
    /// a password like any other.
    Off,
    /// The token was refused: the login is a wrong password.
    Refused,
    /// The token was good: log in with this ticket as the password.
    Ticket(String),
}

/// Whether `[ZoneLink] ChatTokens` is on.
pub fn enabled(zone: &Zone) -> bool {
    zone.cfg.global().get_int("ZoneLink", "ChatTokens", 0) != 0
}

/// Checks `token` for a login as `name` at `now` and, when it is good,
/// records its nonce and leaves a ticket for the authenticator (`auth_file`,
/// or `billing_ssc` with trusted logins on) to take.
pub fn begin(zone: &mut Zone, name: &str, token: &str, now: u64) -> Begin {
    if !enabled(zone) || zone.res.get::<ChatTokens>().is_none() {
        return Begin::Off;
    }
    // A biller knows nothing of tokens: with one as the authenticator a
    // ticket is sent on as a trusted login (zone-link "Token logins through
    // a biller"), and only when the operator turned those on. Otherwise the
    // bridge answers, and the biller never sees the token.
    if zone
        .iface::<dyn crate::modules::billing_ssc::Billing>()
        .is_some()
        && !crate::modules::billing_ssc::trusted_logins(zone)
    {
        tracing::info!(target: "zonelink", name = ?name, "chat token refused: the zone's authenticator is a biller, and trusted logins are off");
        return Begin::Refused;
    }
    let link = zone.res.get::<ZoneLink>().and_then(|l| {
        let shared = l
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let st = shared.stored.as_ref()?;
        Some((unhex32(&st.secret)?, st.bindings.clone()))
    });
    let Some((secret, bindings)) = link else {
        tracing::info!(target: "zonelink", name = ?name, "chat token refused: the zone is not linked");
        return Begin::Refused;
    };
    let Some(st) = zone.res.get_mut::<ChatTokens>() else {
        return Begin::Off;
    };
    st.used.retain(|_, e| *e > now);
    st.tickets.retain(|_, (_, e)| *e > now);
    let used: HashSet<String> = st.used.keys().cloned().collect();
    match check(&secret, &bindings, name, token, now, st.started, &used) {
        Err(e) => {
            tracing::info!(target: "zonelink", name = ?name, check = e.code(), "chat token refused");
            Begin::Refused
        }
        Ok(_) if st.tickets.len() >= MAX_TICKETS => {
            tracing::warn!(target: "zonelink", name = ?name, "chat token refused: too many token logins waiting");
            Begin::Refused
        }
        Ok(a) => {
            st.used.insert(a.nonce, a.keep_until);
            let mut raw = [0u8; 12];
            oss_net::opensec::os_entropy()(&mut raw);
            let ticket = format!("{TICKET_TAG}{}", hex(&raw));
            st.tickets.insert(
                ticket.clone(),
                (name.to_ascii_lowercase(), now + TICKET_SECS),
            );
            tracing::info!(target: "zonelink", name = ?name, binding = %a.binding, "chat token accepted");
            Begin::Ticket(ticket)
        }
    }
}

/// Takes the ticket `password` for a login as `name`: true once, within
/// its time, for the name it was made for. `auth_file` calls this in place
/// of its password check, and `billing_ssc` to send a trusted login.
pub fn take_ticket(zone: &mut Zone, name: &str, password: &str) -> bool {
    if !password.starts_with(TICKET_TAG) {
        return false;
    }
    let now = now_secs();
    let Some(st) = zone.res.get_mut::<ChatTokens>() else {
        return false;
    };
    match st.tickets.remove(password) {
        Some((n, e)) => e > now && n == name.to_ascii_lowercase(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ticket_works_once_and_for_its_name() {
        let mut st = ChatTokens::new(0);
        st.tickets
            .insert("zlt.aa".into(), ("pilot one".into(), u64::MAX));
        let cfg = crate::config::ConfigManager::new(crate::config::MemSource::new([(
            "conf/global.conf",
            "",
        )]))
        .expect("cfg");
        let mut zone = Zone::new(cfg, crate::module::ModuleCatalog::default());
        zone.res.insert(st);
        assert!(!take_ticket(&mut zone, "Wing Two", "zlt.aa"));
        // taken by the wrong name: gone for the right one too
        assert!(!take_ticket(&mut zone, "Pilot One", "zlt.aa"));
        let st = zone.res.get_mut::<ChatTokens>().expect("state");
        st.tickets
            .insert("zlt.bb".into(), ("pilot one".into(), u64::MAX));
        assert!(take_ticket(&mut zone, "PILOT ONE", "zlt.bb"));
        assert!(!take_ticket(&mut zone, "Pilot One", "zlt.bb"));
        assert!(!take_ticket(&mut zone, "Pilot One", "password"));
    }
}
