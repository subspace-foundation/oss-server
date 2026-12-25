//! A local user database server ("biller") for Open SubSpace zones.
//!
//! Zones connect with ASSS's `billing_ssc` protocol (SubSpace transport,
//! VIE encryption) as they would to SSC. Accounts, play time, banners, scores
//! (per score realm), `?chat` channel lists and squads live in SQLite.
//!
//! What it does for zones:
//! - logins: checks passwords; unknown names get "new user" (the client then
//!   asks to register) unless registration is automatic or closed;
//! - chat channels: `?chat=a,b,c` sets up to ten channels, `;n;text` talks on
//!   one, across every connected zone; `?chat` lists who is on them;
//! - remote private messages (`:name:text`) and squad messages (`:#squad:text`)
//!   between zones;
//! - squads: `?squadcreate=name:password`, `?squadjoin=name:password`,
//!   `?squadleave`, `?squadgrant=player`, `?squadkick=player`,
//!   `?squadpassword=password`, `?squaddissolve`, `?squadlist[=squad]`,
//!   `?squad[=player]` (changes show at the next login, as with SSC);
//! - `?find player`, `?password=new`;
//! - trusted logins (zone-link "Token logins through a biller"): from a zone
//!   on its list of trusted zones ([`BillerConfig::trusted_zones`], or
//!   [`BillerConfig::trust_password_zone`]; none by default), a login with an
//!   empty password and [`TRUSTED_LOGIN_MARKER`] after the timezone is let
//!   in without a password check. Bans still apply, and no account is made
//!   for an unknown name from any zone, whatever [`Registration`] says. The
//!   session may only read ([`trusted_may_run`]: `?find`, `?squad`,
//!   `?squadlist`, a bare `?chat`), and its banner and demographics are not
//!   kept. A zone that connected with an empty password, or that shares its
//!   password or key with another connected zone, is not trusted while it
//!   does. From any other zone it is a login with an empty password.
//!
//! The biller reads a zone's key and trust only when the zone connects, and
//! [`BillerConfig::trusted_zones`] is fixed once it runs. So an embedder
//! withdraws a zone's trust (or changes its password) in this order: first
//! its [`ZonePasswords::zone_for`] gives that zone's password a key not in
//! `trusted_zones` (or refuses it), then [`BillerHandle::drop_zone`] (or
//! [`Biller::drop_zone`]) drops the zone by its old key. The zone
//! reconnects by itself and is checked again then; dropped before
//! `zone_for` changed, it would come back trusted.
//!
//! It is meant for private and test zones on a LAN or localhost. The engine
//! ([`Biller`]) does no I/O itself; [`run`] drives it on a UDP socket.

pub mod db;

use std::collections::{BTreeSet, HashMap};
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use oss_net::{Config, Event, Server, VieAcceptor};
use oss_proto::billing::{BillerLogin, BillerToServer, PlayerScore, ServerToBiller, login_result};
use oss_proto::wire::{FixedStr, Raw};

pub use db::{Store, UserStore};

/// What to do with names that have no account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Registration {
    /// Answer "new user" so the client asks the player to register.
    #[default]
    Ask,
    /// Create the account at once.
    Auto,
    /// Refuse new accounts.
    Closed,
}

/// The longest zone password a zone can send, in bytes.
///
/// The connect packet's password field is 32 bytes and the zone copies its
/// `Billing:Password` into it NUL-terminated (ASSS `astrncpy`), so 31 bytes
/// arrive at most. A longer password is cut by the zone and would never match
/// the whole one here.
pub const ZONE_PASSWORD_MAX: usize = 31;

/// The zone password as [`BillerConfig::password`] holds it, from its bytes
/// as written (in a file, the environment or on the command line), or why a
/// zone could not send it whole.
///
/// A zone reads its `Billing:Password` from `global.conf` byte for byte and
/// sends those bytes, so the password here is taken as bytes too, and each
/// byte stands for one character, as the protocol's Latin-1 does. A password
/// written in UTF-8 therefore matches a `global.conf` written in UTF-8, and
/// its length is counted in bytes: `é` is two.
///
/// Refused, because no zone could send it: more than [`ZONE_PASSWORD_MAX`]
/// bytes; a NUL; a line break anywhere; or whitespace (space, tab, CR, LF,
/// VT, FF) at either end, which the zone's `global.conf` reader trims from a
/// value. The message never contains the password.
pub fn zone_password(bytes: &[u8]) -> Result<String, String> {
    let is_space = |b: &u8| matches!(b, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r');
    if bytes.contains(&0) {
        return Err("the zone password contains a NUL byte".into());
    }
    if bytes.contains(&b'\n') || bytes.contains(&b'\r') {
        return Err(
            "the zone password contains a line break, which a zone's global.conf \
             cannot hold (a password file may end in one newline, no more)"
                .into(),
        );
    }
    if bytes.first().is_some_and(is_space) || bytes.last().is_some_and(is_space) {
        return Err(
            "the zone password starts or ends with whitespace (a space, a tab or \
             similar), which a zone trims from its Billing:Password, so the two \
             would never match"
                .into(),
        );
    }
    let len = bytes.len();
    if len > ZONE_PASSWORD_MAX {
        return Err(format!(
            "the zone password is {len} bytes, but a zone can send at most \
             {ZONE_PASSWORD_MAX} (the protocol's field is 32 bytes including its \
             terminator); a zone would send only the first {ZONE_PASSWORD_MAX} and \
             every login would fail. Use a password of {ZONE_PASSWORD_MAX} bytes \
             or fewer, and the same one in the zone's Billing:Password"
        ));
    }
    Ok(latin1(bytes))
}

/// Biller settings.
///
/// Fields are added as the biller grows ([`BillerConfig::zones`] was), so
/// code outside this repository should build it with
/// `..BillerConfig::default()` after the fields it sets; a full struct
/// literal stops compiling at the next new field.
#[derive(Debug, Clone)]
pub struct BillerConfig {
    /// Password zones must send in their connect packet (`Billing:Password`),
    /// compared with the bytes received read one character a byte. Build it
    /// with [`zone_password`] from the bytes as written.
    pub password: Option<String>,
    /// New-account policy.
    pub registration: Registration,
    /// Identity data sent to zones after they connect.
    pub identity: Vec<u8>,
    /// Per-zone passwords. When set, a connecting zone is let in only if
    /// this knows its password, and [`BillerConfig::password`] is not used.
    pub zones: Option<ZoneCheck>,
    /// The zones whose trusted logins are honoured (zone-link "Token logins
    /// through a biller"), by the key [`ZonePasswords::zone_for`] gives
    /// their password: so a zone is trusted only by the secret it alone
    /// holds. Give each its own password. Empty by default: no zone is
    /// trusted. Used only with [`BillerConfig::zones`].
    pub trusted_zones: BTreeSet<String>,
    /// Without [`BillerConfig::zones`]: whether the zone that connects with
    /// [`BillerConfig::password`] is trusted. Turn it on only when one zone
    /// alone holds that password. Never with no password. Off by default.
    pub trust_password_zone: bool,
}

/// The trusted-login marker: in a user login, the 2 bytes right after the
/// 16-bit timezone (the field oss-proto calls `timezone_high`), `54 5a`.
/// With an empty password, from a trusted zone, it stands in for the
/// password check (zone-link "Token logins through a biller").
pub const TRUSTED_LOGIN_MARKER: u16 = 0x5A54;

/// Looks up the zone a connect password belongs to, so every zone can have
/// its own password and be refused on its own.
///
/// Implementors must compare passwords in constant time, and should keep
/// only hashes of them, not the passwords. The key [`ZonePasswords::zone_for`]
/// returns is logged, as the zone's name in the biller's log lines, so it
/// must not be a secret: use a zone id, never the password or something
/// made from it.
pub trait ZonePasswords: Send + Sync {
    /// The zone's key for `password` (as received, one character a byte), or
    /// `None` to refuse the zone.
    fn zone_for(&self, password: &str) -> Option<String>;
}

/// A shared [`ZonePasswords`].
#[derive(Clone)]
pub struct ZoneCheck(pub Arc<dyn ZonePasswords>);

impl std::fmt::Debug for ZoneCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ZoneCheck(..)")
    }
}

impl Default for BillerConfig {
    fn default() -> Self {
        Self {
            password: None,
            registration: Registration::Ask,
            identity: b"oss-biller".to_vec(),
            zones: None,
            trusted_zones: BTreeSet::new(),
            trust_password_zone: false,
        }
    }
}

/// Most `?chat` channels a player can be on.
pub const MAX_CHANNELS: usize = 10;

#[derive(Debug, Clone)]
struct Online {
    user_id: u32,
    name: String,
    squad: String,
    chats: Vec<String>,
    since: u64,
    /// Logged in by a trusted login: it may only read
    /// ([`trusted_may_run`]), and its banner and demographics are not kept.
    trusted: bool,
}

/// Whether a session that logged in by a trusted login may run the command
/// `name` (lower case, as the command line splits it) with `params`: only
/// the ones that read, `find`, `squad`, `squadlist` and a bare `chat`. A
/// token login never changes the account (zone-link "Token logins through
/// a biller"): not its password, squad or chat channels.
pub fn trusted_may_run(name: &str, line: &str, params: &str) -> bool {
    match name {
        "find" | "squad" | "squadlist" => true,
        // exactly `chat`: `command` reads `chat ` as setting no channels
        "chat" => params.is_empty() && line.len() == 4,
        _ => false,
    }
}

#[derive(Debug, Default)]
struct ZoneConn {
    logged_in: bool,
    server_id: u32,
    score_id: u32,
    name: String,
    multicast: bool,
    players: HashMap<u32, Online>,
    /// The zone's key from [`BillerConfig::zones`], if per-zone passwords are on.
    key: Option<String>,
    /// The zone connected with an empty password: never trusted.
    empty_password: bool,
}

/// The biller engine, over an account store ([`Store`] unless given).
pub struct Biller<S: UserStore = Store> {
    store: S,
    cfg: BillerConfig,
    server: Server<SocketAddr>,
    zones: HashMap<SocketAddr, ZoneConn>,
    start: Instant,
    out: Vec<(SocketAddr, Vec<u8>)>,
}

fn latin1(b: &[u8]) -> String {
    b.iter().map(|&c| char::from(c)).collect()
}

fn to_latin1(s: &str) -> Vec<u8> {
    s.chars()
        .map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?'))
        .collect()
}

/// Whether a new account may not have `name`, past the first character
/// (which the login checks first): a colon or a control character anywhere.
///
/// What a name may hold follows what the original clients let a player
/// type. SubSpace 1.34's own name box refuses a colon, and with reason:
/// `:name:` is how a remote private message is addressed, so a name with a
/// colon in it cannot be sent one. An ASCII control character (below 32,
/// or 127) is refused because it can be neither seen nor typed as part of
/// an address. Nothing else is: SSBilling2 also refuses `%`, `,` and every
/// byte from 128 up, but the original clients show no such rule, so a name
/// like `Zoé` or `Mr,Ed` is allowed. Bytes 128 to 159 are allowed too: the
/// original clients are Windows programs, and in the Windows character set
/// those bytes are letters such as `Š`, `Œ` and `Ž`, not control characters.
fn new_name_refused(name: &str) -> bool {
    name.chars().any(|c| c == ':' || c.is_ascii_control())
}

fn fixed<const N: usize>(s: &str) -> FixedStr<N> {
    let b = to_latin1(s);
    FixedStr::new(&b[..b.len().min(N - 1)])
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// A channel's key: local chats (`$l$...|name`, from the zone's
/// `Billing:LocalChats`) are kept per zone.
fn channel_key(zone: SocketAddr, chat: &str) -> String {
    let c = chat.to_ascii_lowercase();
    if c.starts_with("$l$") {
        format!("{zone}/{c}")
    } else {
        c
    }
}

/// A channel name without the zone's `$l$`/`$s$` marker.
fn channel_display(chat: &str) -> &str {
    if (chat.starts_with("$l$") || chat.starts_with("$s$"))
        && let Some(i) = chat.find('|')
    {
        return &chat[i + 1..];
    }
    chat
}

fn split_command(line: &str) -> (String, &str) {
    let end = line.find([' ', '=']).unwrap_or(line.len());
    (
        line[..end].to_ascii_lowercase(),
        line[end..].trim_start_matches([' ', '=']),
    )
}

fn score_of(s: &db::Score) -> PlayerScore {
    PlayerScore {
        kills: s.kills,
        deaths: s.deaths,
        flags: s.flags,
        points: s.points,
        flag_points: s.flag_points,
    }
}

fn db_score(s: &PlayerScore) -> db::Score {
    db::Score {
        kills: s.kills,
        deaths: s.deaths,
        flags: s.flags,
        points: s.points,
        flag_points: s.flag_points,
    }
}

impl<S: UserStore> Biller<S> {
    /// A biller over `store`.
    pub fn new(store: S, cfg: BillerConfig) -> Self {
        let mut server = Server::new(Config::server());
        server.add_acceptor(Box::new(VieAcceptor {
            accept_continuum: false,
        }));
        Self {
            store,
            cfg,
            server,
            zones: HashMap::new(),
            start: Instant::now(),
            out: Vec::new(),
        }
    }

    /// The database.
    pub fn store(&self) -> &S {
        &self.store
    }

    /// Number of zones connected and logged in.
    pub fn zones(&self) -> usize {
        self.zones.values().filter(|z| z.logged_in).count()
    }

    /// Number of players online in all zones.
    pub fn players_online(&self) -> usize {
        self.zones.values().map(|z| z.players.len()).sum()
    }

    /// Drops the connection of every zone that connected with the key
    /// `key` ([`ZonePasswords::zone_for`]), as if it had disconnected: its
    /// players' sessions end (their play time is kept). The zone reconnects
    /// as it would after any lost biller connection, and its password, key
    /// and trust are read again then. For an embedder that withdrew the
    /// zone's trust or changed its password. Returns how many connections
    /// were dropped.
    pub fn drop_zone(&mut self, key: &str) -> usize {
        let addrs: Vec<SocketAddr> = self
            .zones
            .iter()
            .filter(|(_, z)| z.key.as_deref() == Some(key))
            .map(|(a, _)| *a)
            .collect();
        for addr in &addrs {
            tracing::info!(target: "biller", %addr, zone = key, "zone dropped by the embedder");
            self.zone_gone(*addr);
            self.server.disconnect(addr);
        }
        addrs.len()
    }

    fn now(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    /// Feeds a datagram from `from`.
    pub fn handle_datagram(&mut self, from: SocketAddr, data: &[u8]) {
        let now = self.now();
        self.server.handle_datagram(now, from, data);
        self.events();
    }

    /// Timers: retransmission, keep-alives and timeouts.
    pub fn tick(&mut self) {
        let now = self.now();
        self.server.tick(now);
        self.events();
    }

    /// Next datagram to send.
    pub fn poll_transmit(&mut self) -> Option<(SocketAddr, Vec<u8>)> {
        if self.out.is_empty() {
            let now = self.now();
            let addrs: Vec<SocketAddr> = self.server.addresses().copied().collect();
            for a in addrs {
                if let Some(c) = self.server.connection_mut(&a) {
                    c.flush(now);
                    while let Some(d) = c.poll_transmit() {
                        self.out.push((a, d));
                    }
                }
            }
            while let Some(t) = self.server.poll_transmit() {
                self.out.push(t);
            }
            self.out.reverse();
        }
        self.out.pop()
    }

    fn events(&mut self) {
        while let Some((addr, ev)) = self.server.poll_event() {
            match ev {
                Event::Connected => {
                    tracing::info!(target: "biller", %addr, "zone connected");
                    self.zones.insert(addr, ZoneConn::default());
                }
                Event::Packet(p) => self.packet(addr, &p),
                Event::Disconnected(reason) => {
                    tracing::info!(target: "biller", %addr, ?reason, "zone disconnected");
                    self.zone_gone(addr);
                }
                _ => {}
            }
        }
    }

    fn send(&mut self, to: SocketAddr, pkt: &BillerToServer) {
        self.server.send(&to, &pkt.to_bytes(), true);
    }

    fn reply(&mut self, zone: SocketAddr, cid: u32, text: &str) {
        let pkt = BillerToServer::ArenaMessage {
            connection_id: cid,
            text: to_latin1(text).into_iter().take(249).collect(),
        };
        self.send(zone, &pkt);
    }

    fn zone_gone(&mut self, addr: SocketAddr) {
        let now = self.now();
        if let Some(z) = self.zones.remove(&addr) {
            for o in z.players.values() {
                self.end_session(o, now);
            }
        }
    }

    fn end_session(&self, o: &Online, now: u64) {
        let secs = u32::try_from(now.saturating_sub(o.since) / 1000).unwrap_or(u32::MAX);
        if let Err(e) = self.store.add_seconds(o.user_id, secs) {
            tracing::warn!(target: "biller", "saving play time failed: {e}");
        }
    }

    fn packet(&mut self, addr: SocketAddr, data: &[u8]) {
        let pkt = match ServerToBiller::decode(data) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(target: "biller", %addr, "bad packet: {e}");
                return;
            }
        };
        let logged_in = self.zones.get(&addr).is_some_and(|z| z.logged_in);
        match pkt {
            ServerToBiller::ServerConnect {
                server_id,
                score_id,
                name,
                password,
                ..
            } => {
                let pw = latin1(password.as_bytes());
                let key = match &self.cfg.zones {
                    Some(check) => check.0.zone_for(&pw),
                    None => None,
                };
                let refused = match &self.cfg.zones {
                    Some(_) => key.is_none(),
                    None => self.cfg.password.as_ref().is_some_and(|p| *p != pw),
                };
                if refused {
                    tracing::warn!(target: "biller", %addr, "zone sent the wrong password");
                    self.server.disconnect(&addr);
                    self.zones.remove(&addr);
                    return;
                }
                let name = latin1(name.as_bytes());
                tracing::info!(target: "biller", %addr, server_id, score_id, zone = ?key, "zone logged in: {name}");
                let z = self.zones.entry(addr).or_default();
                z.key = key;
                z.empty_password = pw.is_empty();
                z.logged_in = true;
                z.server_id = server_id;
                z.score_id = score_id;
                z.name = name;
                let id = BillerToServer::Identity(self.cfg.identity.clone());
                self.send(addr, &id);
            }
            _ if !logged_in => {
                tracing::debug!(target: "biller", %addr, "packet before the zone logged in");
            }
            ServerToBiller::Ping => {}
            ServerToBiller::ServerDisconnect => {
                self.zone_gone(addr);
                self.server.disconnect(&addr);
            }
            ServerToBiller::ServerCapabilities { flags } => {
                if let Some(z) = self.zones.get_mut(&addr) {
                    z.multicast = flags & 1 != 0;
                }
            }
            ServerToBiller::UserLogin(l) => self.login(addr, &l),
            ServerToBiller::UserLogoff {
                connection_id,
                score,
                ..
            } => {
                let now = self.now();
                let Some(z) = self.zones.get_mut(&addr) else {
                    return;
                };
                let score_id = z.score_id;
                if let Some(o) = z.players.remove(&connection_id) {
                    self.end_session(&o, now);
                    // no score: it didn't change since the zone last sent one
                    if let Some(score) = score
                        && let Err(e) = self.store.set_score(o.user_id, score_id, &db_score(&score))
                    {
                        tracing::warn!(target: "biller", "saving score failed: {e}");
                    }
                }
            }
            ServerToBiller::UserBanner {
                connection_id,
                banner,
            } => {
                // a token login never writes to the account
                if let Some(o) = self.online(addr, connection_id).filter(|o| !o.trusted) {
                    let _ = self.store.set_banner(o.user_id, &banner.0);
                }
            }
            ServerToBiller::UserScore {
                connection_id,
                score,
            } => {
                let score_id = self.zones.get(&addr).map_or(0, |z| z.score_id);
                if let Some(o) = self.online(addr, connection_id) {
                    let _ = self.store.set_score(o.user_id, score_id, &db_score(&score));
                }
            }
            ServerToBiller::UserDemographics {
                connection_id,
                data,
            } => {
                if let Some(o) = self.online(addr, connection_id).filter(|o| !o.trusted) {
                    let _ = self.store.set_demographics(o.user_id, &data);
                }
            }
            ServerToBiller::UserCommand {
                connection_id,
                text,
            } => self.command(addr, connection_id, &latin1(&text)),
            ServerToBiller::UserChannelChat {
                connection_id,
                channel,
                text,
            } => self.channel_chat(addr, connection_id, &latin1(channel.as_bytes()), &text),
            ServerToBiller::UserRemotePrivate { sound, text, .. } => {
                self.remote_private(addr, sound, &text);
            }
            other => {
                tracing::debug!(target: "biller", %addr, "ignored packet {other:?}");
            }
        }
    }

    fn online(&self, zone: SocketAddr, cid: u32) -> Option<Online> {
        self.zones.get(&zone)?.players.get(&cid).cloned()
    }

    fn find_online(&self, name: &str) -> Option<(SocketAddr, u32, &Online)> {
        self.zones.iter().find_map(|(a, z)| {
            z.players
                .iter()
                .find(|(_, o)| o.name.eq_ignore_ascii_case(name))
                .map(|(c, o)| (*a, *c, o))
        })
    }

    /// Whether the zone at `addr` is one whose trusted logins are honoured:
    /// known by a password of its own that the operator named trusted. It
    /// fails closed: never a zone that connected with an empty password, and
    /// never while another connected zone holds the same password or key,
    /// since then the biller cannot tell which zone sent the login.
    fn zone_trusted(&self, addr: SocketAddr) -> bool {
        let Some(z) = self
            .zones
            .get(&addr)
            .filter(|z| z.logged_in && !z.empty_password)
        else {
            return false;
        };
        let sharing = |same: &dyn Fn(&ZoneConn) -> bool| {
            self.zones
                .iter()
                .filter(|(a, o)| **a != addr && o.logged_in && same(o))
                .count()
        };
        match &self.cfg.zones {
            Some(_) => z.key.as_ref().is_some_and(|k| {
                self.cfg.trusted_zones.contains(k) && sharing(&|o| o.key.as_ref() == Some(k)) == 0
            }),
            None => {
                self.cfg.trust_password_zone
                    && self.cfg.password.as_ref().is_some_and(|p| !p.is_empty())
                    && sharing(&|_| true) == 0
            }
        }
    }

    fn login(&mut self, addr: SocketAddr, l: &oss_proto::billing::UserLogin) {
        let name = latin1(l.name.as_bytes()).trim().to_owned();
        let password = latin1(l.password.as_bytes());
        let cid = l.connection_id;
        // a trusted login stands in for the password check and nothing else:
        // bans still apply, and it makes no account. From any other zone it
        // is what it looks like, a login with an empty password.
        let marked = l.timezone_high == TRUSTED_LOGIN_MARKER && password.is_empty();
        let trusted = marked && self.zone_trusted(addr);
        if marked && !trusted {
            tracing::info!(target: "biller", %addr, "trusted login from a zone that is not trusted: an empty password");
        }
        let deny = |result: u8| {
            BillerToServer::UserLogin(BillerLogin {
                result,
                connection_id: cid,
                name: fixed(&name),
                ..BillerLogin::default()
            })
        };
        if name.is_empty()
            || name.chars().count() > 23
            || name.starts_with(|c: char| !c.is_ascii_alphanumeric())
        {
            self.send(addr, &deny(login_result::BAD_NAME));
            return;
        }
        let now = unix_now();
        let user = match self.store.user(&name) {
            Ok(Some(u)) => {
                // SSBilling2 refuses such a name at every login. Here only a
                // new account is refused, so nobody who already has one is
                // locked out; the operator is told each time it is used.
                if new_name_refused(&u.name) {
                    tracing::warn!(
                        target: "biller",
                        "account {:?} ({}) has a name a new account may not have \
                         (a colon or a control character); it logs in as before",
                        u.name,
                        u.id
                    );
                }
                if u.banned {
                    self.send(addr, &deny(login_result::BANNED));
                    return;
                }
                if trusted {
                    tracing::info!(target: "biller", %addr, "trusted login for {} ({})", u.name, u.id);
                } else if !self.store.check_password(u.id, &password).unwrap_or(false) {
                    self.send(addr, &deny(login_result::INVALID_PASSWORD));
                    return;
                }
                u
            }
            // a marked login never makes an account, trusted or not, whatever
            // the registration policy: it has no password to give one
            Ok(None) if marked => {
                self.send(addr, &deny(login_result::NEW_USER));
                return;
            }
            Ok(None) => {
                if new_name_refused(&name) {
                    self.send(addr, &deny(login_result::BAD_NAME));
                    return;
                }
                let create = match self.cfg.registration {
                    Registration::Auto => true,
                    Registration::Ask => l.make_new != 0,
                    Registration::Closed => false,
                };
                if self.cfg.registration == Registration::Closed {
                    self.send(addr, &deny(login_result::NO_NEW_CONNECTIONS));
                    return;
                }
                if !create {
                    self.send(addr, &deny(login_result::NEW_USER));
                    return;
                }
                match self.store.create_user(&name, &password, now) {
                    Ok(u) => {
                        tracing::info!(target: "biller", "new account {name} ({})", u.id);
                        u
                    }
                    Err(e) => {
                        tracing::warn!(target: "biller", "creating account failed: {e}");
                        self.send(addr, &deny(login_result::BUSY));
                        return;
                    }
                }
            }
            Err(e) => {
                tracing::warn!(target: "biller", "account lookup failed: {e}");
                self.send(addr, &deny(login_result::BUSY));
                return;
            }
        };
        // one session per account: drop the old one
        let old: Vec<(SocketAddr, u32)> = self
            .zones
            .iter()
            .flat_map(|(a, z)| {
                z.players
                    .iter()
                    .filter(|(_, o)| o.user_id == user.id)
                    .map(|(c, _)| (*a, *c))
            })
            .collect();
        let ms = self.now();
        for (a, c) in old {
            if let Some(o) = self.zones.get_mut(&a).and_then(|z| z.players.remove(&c)) {
                self.end_session(&o, ms);
            }
            self.send(
                a,
                &BillerToServer::Kick {
                    connection_id: c,
                    reason: 0,
                },
            );
        }
        let score_id = self.zones.get(&addr).map_or(0, |z| z.score_id);
        let score = self
            .store
            .score(user.id, score_id)
            .ok()
            .flatten()
            .unwrap_or_default();
        let mut banner = [0u8; 96];
        if user.banner.len() == 96 {
            banner.copy_from_slice(&user.banner);
        }
        let chats = user
            .chats
            .split(',')
            .filter(|c| !c.is_empty())
            .map(str::to_owned)
            .collect();
        if let Some(z) = self.zones.get_mut(&addr) {
            z.players.insert(
                cid,
                Online {
                    user_id: user.id,
                    name: user.name.clone(),
                    squad: user.squad.clone(),
                    chats,
                    since: ms,
                    trusted,
                },
            );
        }
        let pkt = BillerToServer::UserLogin(BillerLogin {
            result: login_result::OK,
            connection_id: cid,
            name: fixed(&user.name),
            squad: fixed(&user.squad),
            banner: Raw(banner),
            seconds_played: user.seconds,
            first_login: db::civil(user.created),
            user_id: user.id,
            score: Some(score_of(&score)),
            ..BillerLogin::default()
        });
        self.send(addr, &pkt);
    }

    fn channel_chat(&mut self, addr: SocketAddr, cid: u32, channel: &str, text: &[u8]) {
        let Some(o) = self.online(addr, cid) else {
            return;
        };
        let chat = match channel.parse::<usize>() {
            Ok(n) if n >= 1 => o.chats.get(n - 1),
            _ => o
                .chats
                .iter()
                .find(|c| channel_display(c).eq_ignore_ascii_case(channel)),
        };
        let Some(chat) = chat else {
            self.reply(
                addr,
                cid,
                "You are not on that chat channel. Use ?chat=name to join one.",
            );
            return;
        };
        let key = channel_key(addr, chat);
        let mut msg = to_latin1(&o.name);
        msg.extend_from_slice(b"> ");
        msg.extend_from_slice(text);
        msg.truncate(249);
        let mut per_zone: HashMap<SocketAddr, Vec<(u32, u8)>> = HashMap::new();
        for (za, z) in &self.zones {
            for (c, p) in &z.players {
                if *za == addr && *c == cid {
                    continue;
                }
                if let Some(i) = p.chats.iter().position(|x| channel_key(*za, x) == key) {
                    per_zone.entry(*za).or_default().push((*c, (i + 1) as u8));
                }
            }
        }
        for (za, rcpts) in per_zone {
            if self.zones.get(&za).is_some_and(|z| z.multicast) {
                let pkt = BillerToServer::MultiChannelChat {
                    recipients: rcpts,
                    text: msg.clone(),
                };
                self.send(za, &pkt);
            } else {
                for (c, n) in rcpts {
                    let pkt = BillerToServer::ChannelMessage {
                        connection_id: c,
                        channel: n,
                        text: msg.clone(),
                    };
                    self.send(za, &pkt);
                }
            }
        }
    }

    fn remote_private(&mut self, addr: SocketAddr, sound: u8, text: &[u8]) {
        let t = latin1(text);
        let Some((target, rest)) = t.strip_prefix(':').and_then(|r| r.split_once(':')) else {
            return;
        };
        let source_server = self.zones.get(&addr).map_or(0, |z| z.server_id);
        let pkt = BillerToServer::ZoneMessage {
            source_server,
            kind: 2,
            sound,
            text: text.to_vec(),
        };
        if let Some(squad) = target.strip_prefix('#') {
            let zones: Vec<SocketAddr> = self
                .zones
                .iter()
                .filter(|(_, z)| {
                    z.players
                        .values()
                        .any(|o| o.squad.eq_ignore_ascii_case(squad))
                })
                .map(|(a, _)| *a)
                .collect();
            for z in zones {
                self.send(z, &pkt);
            }
        } else if let Some((za, _, _)) = self.find_online(target) {
            self.send(za, &pkt);
        } else {
            // tell the sender, found by the name in "(sender)>"
            let sender = rest
                .strip_prefix('(')
                .and_then(|r| r.split_once(")>"))
                .map(|(s, _)| s.to_owned());
            let cid = sender.and_then(|s| {
                self.zones.get(&addr).and_then(|z| {
                    z.players
                        .iter()
                        .find(|(_, o)| o.name.eq_ignore_ascii_case(&s))
                        .map(|(c, _)| *c)
                })
            });
            if let Some(c) = cid {
                self.reply(addr, c, &format!("{target} is not online."));
            }
        }
    }

    fn command(&mut self, addr: SocketAddr, cid: u32, text: &str) {
        let Some(o) = self.online(addr, cid) else {
            return;
        };
        let line = text.strip_prefix('?').unwrap_or(text);
        let (name, params) = split_command(line);
        let params = params.trim();
        if o.trusted && !trusted_may_run(&name, line, params) {
            tracing::info!(target: "biller", %addr, "?{name} from a token login refused: it may only read");
            self.reply(
                addr,
                cid,
                "A token login cannot change the account: log in with your password for that.",
            );
            return;
        }
        let mut out: Vec<String> = Vec::new();
        match name.as_str() {
            "chat" => {
                if !params.is_empty() || line.len() > 4 {
                    let chats: Vec<String> = params
                        .split(',')
                        .map(|c| c.trim().chars().take(31).collect::<String>())
                        .filter(|c: &String| !channel_display(c).trim().is_empty())
                        .take(MAX_CHANNELS)
                        .collect();
                    let _ = self.store.set_chats(o.user_id, &chats.join(","));
                    if let Some(p) = self
                        .zones
                        .get_mut(&addr)
                        .and_then(|z| z.players.get_mut(&cid))
                    {
                        p.chats = chats;
                    }
                }
                let chats = self.online(addr, cid).map(|o| o.chats).unwrap_or_default();
                if chats.is_empty() {
                    out.push("You are not on any chat channels.".into());
                }
                for c in &chats {
                    let key = channel_key(addr, c);
                    let key = key.as_str();
                    let mut members: Vec<&str> = self
                        .zones
                        .iter()
                        .flat_map(|(za, z)| {
                            z.players
                                .values()
                                .filter(move |p| p.chats.iter().any(|x| channel_key(*za, x) == key))
                                .map(|p| p.name.as_str())
                        })
                        .collect();
                    members.sort_unstable_by_key(|m| m.to_ascii_lowercase());
                    out.push(format!("{}: {}", channel_display(c), members.join(",")));
                }
            }
            "find" => {
                let who = params;
                match self.find_online(who) {
                    Some((za, _, p)) => {
                        let zn = self
                            .zones
                            .get(&za)
                            .map(|z| z.name.clone())
                            .unwrap_or_default();
                        out.push(format!("{} is in {zn}", p.name));
                    }
                    None => out.push(format!("{who} is not online.")),
                }
            }
            "password" => {
                if params.is_empty() {
                    out.push("Usage: ?password=newpassword".into());
                } else {
                    let ok = self.store.set_password(o.user_id, params).is_ok();
                    out.push(
                        if ok {
                            "Password changed."
                        } else {
                            "Password not changed."
                        }
                        .into(),
                    );
                }
            }
            "squad" => {
                let who = if params.is_empty() {
                    o.name.as_str()
                } else {
                    params
                };
                match self.store.user(who) {
                    Ok(Some(u)) if !u.squad.is_empty() => {
                        out.push(format!("{} is in squad {}", u.name, u.squad));
                    }
                    Ok(Some(u)) => out.push(format!("{} is not in a squad.", u.name)),
                    _ => out.push(format!("Unknown player {who}.")),
                }
            }
            "squadcreate" | "squadjoin" => {
                let Some((sq, pw)) = params.split_once(':') else {
                    out.push(format!("Usage: ?{name}=squadname:password"));
                    self.reply_lines(addr, cid, &out);
                    return;
                };
                let sq = sq.trim();
                let current = self.store.user_by_id(o.user_id).ok().flatten();
                if current.as_ref().is_some_and(|u| !u.squad.is_empty()) {
                    out.push("You are already in a squad; ?squadleave first.".into());
                } else if sq.is_empty() || sq.len() > 23 {
                    out.push("Squad names are 1 to 23 characters.".into());
                } else if name == "squadcreate" {
                    match self.store.squad(sq) {
                        Ok(Some(_)) => out.push("That squad already exists.".into()),
                        Ok(None) => {
                            let ok = self
                                .store
                                .create_squad(sq, pw, o.user_id, unix_now())
                                .is_ok();
                            out.push(if ok {
                                format!("Squad {sq} created. It shows from your next login.")
                            } else {
                                "Squad not created.".into()
                            });
                        }
                        Err(_) => out.push("Squad not created.".into()),
                    }
                } else {
                    match self.store.squad(sq) {
                        Ok(Some(s))
                            if self
                                .store
                                .check_squad_password(&s.name, pw)
                                .unwrap_or(false) =>
                        {
                            let _ = self.store.set_squad(o.user_id, &s.name);
                            out.push(format!(
                                "You joined {}. It shows from your next login.",
                                s.name
                            ));
                        }
                        Ok(Some(_)) => out.push("Wrong squad password.".into()),
                        _ => out.push("No such squad.".into()),
                    }
                }
            }
            "squadleave" | "squadgrant" | "squadkick" | "squadpassword" | "squaddissolve" => {
                let Some(me) = self.store.user_by_id(o.user_id).ok().flatten() else {
                    return;
                };
                let squad = self.store.squad(&me.squad).ok().flatten();
                let Some(squad) = squad.filter(|_| !me.squad.is_empty()) else {
                    out.push("You are not in a squad.".into());
                    self.reply_lines(addr, cid, &out);
                    return;
                };
                let owner = squad.owner == me.id;
                match name.as_str() {
                    "squadleave" => {
                        let others = self
                            .store
                            .squad_members(&squad.name)
                            .unwrap_or_default()
                            .len()
                            > 1;
                        if owner && others {
                            out.push(
                                "You own this squad: ?squadgrant=player or ?squaddissolve first."
                                    .into(),
                            );
                        } else if owner {
                            let _ = self.store.dissolve_squad(&squad.name);
                            out.push(format!("You left {}; it was dissolved.", squad.name));
                        } else {
                            let _ = self.store.set_squad(me.id, "");
                            out.push(format!("You left {}.", squad.name));
                        }
                    }
                    _ if !owner => out.push("Only the squad owner can do that.".into()),
                    "squadgrant" | "squadkick" => match self.store.user(params) {
                        Ok(Some(u))
                            if u.squad.eq_ignore_ascii_case(&squad.name) && u.id != me.id =>
                        {
                            if name == "squadgrant" {
                                let _ = self.store.set_squad_owner(&squad.name, u.id);
                                out.push(format!("{} now owns {}.", u.name, squad.name));
                            } else {
                                let _ = self.store.set_squad(u.id, "");
                                out.push(format!("{} was removed from {}.", u.name, squad.name));
                            }
                        }
                        _ => out.push(format!("{params} is not another member of your squad.")),
                    },
                    "squadpassword" => {
                        if params.is_empty() {
                            out.push("Usage: ?squadpassword=newpassword".into());
                        } else {
                            let _ = self.store.set_squad_password(&squad.name, params);
                            out.push("Squad password changed.".into());
                        }
                    }
                    _ => {
                        let _ = self.store.dissolve_squad(&squad.name);
                        out.push(format!("{} was dissolved.", squad.name));
                    }
                }
            }
            "squadlist" => {
                let sq = if params.is_empty() {
                    self.store
                        .user_by_id(o.user_id)
                        .ok()
                        .flatten()
                        .map(|u| u.squad)
                        .unwrap_or_default()
                } else {
                    params.to_owned()
                };
                match self.store.squad(&sq) {
                    Ok(Some(s)) if !sq.is_empty() => {
                        let members = self.store.squad_members(&s.name).unwrap_or_default();
                        let marked: Vec<String> = members
                            .iter()
                            .map(|m| {
                                if self.find_online(m).is_some() {
                                    format!("{m}(online)")
                                } else {
                                    m.clone()
                                }
                            })
                            .collect();
                        out.push(format!("{}: {}", s.name, marked.join(", ")));
                    }
                    _ => out.push("No such squad.".into()),
                }
            }
            _ => {}
        }
        self.reply_lines(addr, cid, &out);
    }

    fn reply_lines(&mut self, addr: SocketAddr, cid: u32, lines: &[String]) {
        for l in lines {
            self.reply(addr, cid, l);
        }
    }
}

/// Runs a biller on `socket` until `stop` is set.
pub fn run<S: UserStore>(
    biller: Biller<S>,
    socket: &UdpSocket,
    stop: &AtomicBool,
) -> std::io::Result<()> {
    run_with(biller, socket, stop, None)
}

/// A request from a [`BillerHandle`] to its biller's thread.
enum Request {
    /// [`Biller::drop_zone`], answering the count.
    DropZone(String, mpsc::Sender<usize>),
}

fn run_with<S: UserStore>(
    mut biller: Biller<S>,
    socket: &UdpSocket,
    stop: &AtomicBool,
    requests: Option<&mpsc::Receiver<Request>>,
) -> std::io::Result<()> {
    socket.set_read_timeout(Some(Duration::from_millis(10)))?;
    let mut buf = vec![0u8; 2048];
    while !stop.load(Ordering::Relaxed) {
        // errors are timeouts, and on Windows ICMP "port unreachable" from a
        // zone that went away
        if let Ok((n, from)) = socket.recv_from(&mut buf) {
            biller.handle_datagram(from, &buf[..n]);
        }
        while let Some(Ok(req)) = requests.map(mpsc::Receiver::try_recv) {
            match req {
                Request::DropZone(key, answer) => {
                    let _ = answer.send(biller.drop_zone(&key));
                }
            }
        }
        biller.tick();
        while let Some((to, d)) = biller.poll_transmit() {
            if let Err(e) = socket.send_to(&d, to) {
                tracing::trace!(target: "biller", %to, "send failed: {e}");
            }
        }
    }
    Ok(())
}

/// A biller running on its own thread.
pub struct BillerHandle {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    requests: mpsc::Sender<Request>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl BillerHandle {
    /// Binds `addr` and starts a biller there.
    pub fn spawn<S: UserStore + Send + 'static>(
        addr: SocketAddr,
        biller: Biller<S>,
    ) -> std::io::Result<Self> {
        let socket = UdpSocket::bind(addr)?;
        let addr = socket.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let (requests, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("biller".into())
            .spawn(move || {
                if let Err(e) = run_with(biller, &socket, &s, Some(&rx)) {
                    tracing::error!(target: "biller", "biller stopped: {e}");
                }
            })?;
        Ok(Self {
            addr,
            stop,
            requests,
            thread: Some(thread),
        })
    }

    /// [`Biller::drop_zone`] on the running biller: drops every connected
    /// zone whose key is `key`, so it reconnects and is checked again (see
    /// the crate docs for the order: change `zone_for` first).
    ///
    /// `Some(n)`: `n` connections were dropped (0: no zone had that key).
    /// `None`: the biller has stopped, or didn't answer within a second, and
    /// the zone may still be connected; a request that timed out may still
    /// be carried out later. It blocks the calling thread for up to that
    /// second: from async code, call it in `spawn_blocking`.
    pub fn drop_zone(&self, key: &str) -> Option<usize> {
        let (answer, rx) = mpsc::channel();
        self.requests
            .send(Request::DropZone(key.to_owned(), answer))
            .ok()?;
        rx.recv_timeout(Duration::from_secs(1)).ok()
    }

    /// The address it listens on.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stops the biller and waits for it.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for BillerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a new account's name may not hold, past its first character.
    #[test]
    fn names_a_new_account_may_not_have() {
        for ok in [
            "Alice",
            "Abcdefghijklmnopqrs1234",
            "a b",
            "a  b ",
            "a%b",
            "a,b",
            "Zo\u{e9}",
            "\u{8a}koda",
            "a~!#$%&()*+,-./;<=>?@[]^_`{|}",
        ] {
            assert!(!new_name_refused(ok), "{ok:?} is allowed");
        }
        for bad in ["a:b", "a\u{1}b", "a\u{7f}b", "ab\t"] {
            assert!(new_name_refused(bad), "{bad:?} is refused");
        }
    }

    #[test]
    fn channels() {
        let z: SocketAddr = ([127, 0, 0, 1], 5000).into();
        assert_eq!(channel_key(z, "Pub"), "pub");
        assert_eq!(channel_key(z, "$l$x|Pub"), "127.0.0.1:5000/$l$x|pub");
        assert_eq!(channel_display("$s$secret|Staff"), "Staff");
        assert_eq!(channel_display("plain"), "plain");
        assert_eq!(split_command("chat=a,b"), ("chat".into(), "a,b"));
        assert_eq!(split_command("SQUADLIST"), ("squadlist".into(), ""));
    }

    #[test]
    fn zone_passwords_a_zone_can_send_whole() {
        let at_limit = "p".repeat(ZONE_PASSWORD_MAX);
        assert_eq!(zone_password(at_limit.as_bytes()), Ok(at_limit.clone()));
        assert_eq!(zone_password(b"short"), Ok("short".into()));
        let over = "p".repeat(ZONE_PASSWORD_MAX + 1);
        let msg = zone_password(over.as_bytes()).expect_err("refused");
        assert!(
            msg.contains("32 bytes") && msg.contains("at most 31"),
            "{msg}"
        );
        assert!(
            !msg.contains(&over),
            "the message must not echo the password"
        );
        assert!(zone_password(b"nul\0").is_err());
        // What a zone's global.conf can't hold: a line break anywhere, or
        // whitespace at either end (trimmed from a value). Inside is fine.
        for bad in [
            &b"pw\n"[..],
            b"pw\r",
            b"p\nw",
            b" pw",
            b"pw ",
            b"\tpw",
            b"pw\x0c",
        ] {
            assert!(zone_password(bad).is_err(), "{bad:?}");
        }
        assert_eq!(zone_password(b"p w"), Ok("p w".into()));
        // Counted in bytes as written: UTF-8 `é` is two, so 15 fit and 16
        // don't, and each byte becomes one character, as the zone reads its
        // global.conf and as the bytes arrive.
        let fifteen = "\u{e9}".repeat(15);
        assert_eq!(
            zone_password(fifteen.as_bytes()),
            Ok("\u{c3}\u{a9}".repeat(15))
        );
        assert!(zone_password("\u{e9}".repeat(16).as_bytes()).is_err());
        assert_eq!(zone_password(&[0xe9; 31]), Ok("\u{e9}".repeat(31)));
    }

    // ---- trusted logins, fed to the engine as the zone's packets ----------

    struct Keys(&'static [(&'static str, &'static str)]);

    impl ZonePasswords for Keys {
        fn zone_for(&self, password: &str) -> Option<String> {
            self.0
                .iter()
                .find(|(p, _)| *p == password)
                .map(|(_, k)| (*k).to_owned())
        }
    }

    fn addr(n: u8) -> SocketAddr {
        ([127, 0, 0, n], 5000).into()
    }

    fn biller(cfg: BillerConfig) -> Biller {
        let store = Store::in_memory().expect("db");
        store.create_user("Nova", "novapw", 0).expect("nova");
        Biller::new(store, cfg)
    }

    fn connect(b: &mut Biller, from: SocketAddr, password: &str) {
        let pkt = ServerToBiller::ServerConnect {
            server_id: 1,
            group_id: 1,
            score_id: 1,
            name: FixedStr::new(b"zone"),
            port: 5000,
            password: FixedStr::new(password.as_bytes()),
        };
        b.packet(from, &pkt.to_bytes());
    }

    /// A login with the trusted-login marker and no password.
    fn marked_login(b: &mut Biller, from: SocketAddr, name: &str, cid: u32) {
        let pkt = ServerToBiller::UserLogin(oss_proto::billing::UserLogin {
            name: FixedStr::new(name.as_bytes()),
            connection_id: cid,
            timezone_high: TRUSTED_LOGIN_MARKER,
            ..Default::default()
        });
        b.packet(from, &pkt.to_bytes());
    }

    fn session(b: &Biller, from: SocketAddr, cid: u32) -> Option<Online> {
        b.online(from, cid)
    }

    fn trust_password_zone() -> BillerConfig {
        BillerConfig {
            password: Some("zonepw".into()),
            trust_password_zone: true,
            ..BillerConfig::default()
        }
    }

    /// Zone passwords the test can change while zones are connected.
    struct Live(std::sync::Mutex<Vec<(String, String)>>);

    impl ZonePasswords for Arc<Live> {
        fn zone_for(&self, password: &str) -> Option<String> {
            let keys = self.0.lock().expect("keys");
            keys.iter()
                .find(|(p, _)| p == password)
                .map(|(_, k)| k.clone())
        }
    }

    #[test]
    fn a_dropped_zone_loses_its_sessions_and_trust_until_it_reconnects() {
        let live = Arc::new(Live(std::sync::Mutex::new(vec![
            ("pw_a".to_owned(), "z_a".to_owned()),
            ("pw_b".to_owned(), "z_b".to_owned()),
        ])));
        // the trusted list is fixed while the biller runs
        let mut b = biller(BillerConfig {
            zones: Some(ZoneCheck(Arc::new(live.clone()))),
            trusted_zones: ["z_a".to_owned(), "z_b".to_owned()].into(),
            ..BillerConfig::default()
        });
        connect(&mut b, addr(1), "pw_a");
        connect(&mut b, addr(2), "pw_b");
        marked_login(&mut b, addr(1), "Nova", 7);
        assert!(session(&b, addr(1), 7).is_some_and(|o| o.trusted));
        // the site withdraws z_a's trust: its password now gives a key not
        // on the trusted list
        live.0.lock().expect("keys")[0].1 = "z_a_untrusted".to_owned();
        // five seconds on: the session's play time is kept when it ends
        b.start = b.start.checked_sub(Duration::from_secs(5)).expect("clock");
        assert_eq!(b.drop_zone("z_x"), 0, "no such zone");
        assert_eq!(b.drop_zone("z_a"), 1);
        let nova = b.store().user("Nova").expect("db").expect("nova");
        assert!(nova.seconds >= 5, "played {}", nova.seconds);
        assert_eq!(b.zones(), 1, "z_b stays");
        assert!(session(&b, addr(1), 7).is_none(), "the session ended");
        assert_eq!(b.players_online(), 0);
        // back with the same password, under the key zone_for gives now
        connect(&mut b, addr(1), "pw_a");
        assert_eq!(b.zones(), 2);
        assert!(!b.zone_trusted(addr(1)), "no longer trusted");
        assert!(b.zone_trusted(addr(2)));
        marked_login(&mut b, addr(1), "Nova", 8);
        assert!(
            !session(&b, addr(1), 8).is_some_and(|o| o.trusted),
            "a marked login is not a trusted one"
        );
        // a revoked password is refused when the zone comes back
        live.0.lock().expect("keys").remove(0);
        assert_eq!(b.drop_zone("z_a_untrusted"), 1);
        connect(&mut b, addr(1), "pw_a");
        assert_eq!(b.zones(), 1, "refused");
    }

    #[test]
    fn a_handle_drops_a_zone_on_its_running_biller() {
        let h = BillerHandle::spawn(([127, 0, 0, 1], 0).into(), biller(BillerConfig::default()))
            .expect("spawn");
        // an answer, not a timeout (a zone is dropped through a handle in
        // oss-server's billing_flow)
        assert_eq!(
            h.drop_zone("z_a"),
            Some(0),
            "answers, with nothing connected"
        );
        h.stop();
    }

    #[test]
    fn a_trusted_login_reads_but_never_changes_the_account() {
        let mut b = biller(trust_password_zone());
        connect(&mut b, addr(1), "zonepw");
        marked_login(&mut b, addr(1), "Nova", 7);
        assert!(session(&b, addr(1), 7).expect("logged in").trusted);
        let nova = b.store().user("Nova").expect("lookup").expect("nova").id;
        b.store().set_chats(nova, "keep").expect("set");
        for text in [
            "?password=taken",
            "?PASSWORD=taken",
            "?squadcreate=Evil:pw",
            "?squadjoin=Evil:pw",
            "?squadpassword=x",
            "?squadgrant=Nova",
            "?squadkick=Nova",
            "?squadleave",
            "?squaddissolve",
            "?chat=evil",
            "?chat ",
        ] {
            b.packet(
                addr(1),
                &ServerToBiller::UserCommand {
                    connection_id: 7,
                    text: text.as_bytes().to_vec(),
                }
                .to_bytes(),
            );
        }
        b.packet(
            addr(1),
            &ServerToBiller::UserBanner {
                connection_id: 7,
                banner: Raw([9; 96]),
            }
            .to_bytes(),
        );
        b.packet(
            addr(1),
            &ServerToBiller::UserDemographics {
                connection_id: 7,
                data: vec![5; 40],
            }
            .to_bytes(),
        );
        let u = b.store().user("Nova").expect("lookup").expect("nova");
        assert_eq!(
            b.store().demographics(u.id).expect("read"),
            None,
            "no demographics kept"
        );
        assert!(b.store().check_password(u.id, "novapw").expect("check"));
        assert!(!b.store().check_password(u.id, "taken").expect("check"));
        assert_eq!(u.squad, "");
        assert!(b.store().squad("Evil").expect("lookup").is_none());
        assert_eq!(u.chats, "keep", "its channels kept");
        assert!(u.banner.iter().all(|&x| x == 0), "no banner kept");
        assert!(session(&b, addr(1), 7).expect("session").chats.is_empty());
    }

    #[test]
    fn the_read_only_commands_a_trusted_login_may_run() {
        for (name, line, params, ok) in [
            ("find", "find Nova", "Nova", true),
            ("squad", "squad", "", true),
            ("squadlist", "squadlist=Hawks", "Hawks", true),
            ("chat", "chat", "", true),
            ("chat", "chat ", "", false),
            ("chat", " chat", "", false),
            ("chat", "chat=", "", false),
            ("chat", "chat=evil", "evil", false),
            ("password", "password=x", "x", false),
            ("squadcreate", "squadcreate=a:b", "a:b", false),
            ("usage", "usage", "", false),
        ] {
            assert_eq!(trusted_may_run(name, line, params), ok, "{line}");
        }
    }

    #[test]
    fn an_ordinary_session_still_changes_its_password() {
        let mut b = biller(trust_password_zone());
        connect(&mut b, addr(1), "zonepw");
        let pkt = ServerToBiller::UserLogin(oss_proto::billing::UserLogin {
            name: FixedStr::new(b"Nova"),
            password: FixedStr::new(b"novapw"),
            connection_id: 7,
            ..Default::default()
        });
        b.packet(addr(1), &pkt.to_bytes());
        assert!(!session(&b, addr(1), 7).expect("logged in").trusted);
        b.packet(
            addr(1),
            &ServerToBiller::UserCommand {
                connection_id: 7,
                text: b"?password=newpw".to_vec(),
            }
            .to_bytes(),
        );
        b.packet(
            addr(1),
            &ServerToBiller::UserDemographics {
                connection_id: 7,
                data: vec![5; 40],
            }
            .to_bytes(),
        );
        let u = b.store().user("Nova").expect("lookup").expect("nova");
        assert!(b.store().check_password(u.id, "newpw").expect("check"));
        assert_eq!(
            b.store().demographics(u.id).expect("read"),
            Some(vec![5; 40])
        );
    }

    #[test]
    fn an_empty_zone_password_is_never_trusted() {
        // one password for every zone, and it is empty
        let mut b = biller(BillerConfig {
            password: Some(String::new()),
            trust_password_zone: true,
            ..BillerConfig::default()
        });
        connect(&mut b, addr(1), "");
        marked_login(&mut b, addr(1), "Nova", 7);
        assert!(session(&b, addr(1), 7).is_none(), "an empty password");
        // per-zone passwords, where the empty one names a trusted zone
        let mut b = biller(BillerConfig {
            zones: Some(ZoneCheck(Arc::new(Keys(&[("", "z_open")])))),
            trusted_zones: ["z_open".to_owned()].into(),
            ..BillerConfig::default()
        });
        connect(&mut b, addr(1), "");
        assert!(b.zones.get(&addr(1)).is_some_and(|z| z.logged_in));
        marked_login(&mut b, addr(1), "Nova", 7);
        assert!(session(&b, addr(1), 7).is_none(), "an empty password");
    }

    #[test]
    fn a_shared_password_or_key_is_not_trusted_while_shared() {
        let mut b = biller(trust_password_zone());
        connect(&mut b, addr(1), "zonepw");
        connect(&mut b, addr(2), "zonepw");
        marked_login(&mut b, addr(1), "Nova", 7);
        assert!(session(&b, addr(1), 7).is_none(), "two zones hold it");
        // the second goes: the one zone left holds it alone
        b.zones.remove(&addr(2));
        marked_login(&mut b, addr(1), "Nova", 8);
        assert!(session(&b, addr(1), 8).is_some());

        let mut b = biller(BillerConfig {
            zones: Some(ZoneCheck(Arc::new(Keys(&[
                ("a-pw", "z_a"),
                ("a-pw-too", "z_a"),
                ("b-pw", "z_b"),
            ])))),
            trusted_zones: ["z_a".to_owned()].into(),
            ..BillerConfig::default()
        });
        connect(&mut b, addr(1), "a-pw");
        connect(&mut b, addr(2), "b-pw");
        marked_login(&mut b, addr(1), "Nova", 7);
        assert!(session(&b, addr(1), 7).is_some(), "its key alone");
        connect(&mut b, addr(3), "a-pw-too");
        marked_login(&mut b, addr(1), "Nova", 9);
        assert!(
            session(&b, addr(1), 9).is_none(),
            "another zone has its key"
        );
    }

    #[test]
    fn a_marked_login_never_makes_an_account() {
        for (pw, trusted) in [("zonepw", true), ("other", false)] {
            let mut b = biller(BillerConfig {
                registration: Registration::Auto,
                zones: Some(ZoneCheck(Arc::new(Keys(&[
                    ("zonepw", "z_t"),
                    ("other", "z_o"),
                ])))),
                trusted_zones: ["z_t".to_owned()].into(),
                ..BillerConfig::default()
            });
            connect(&mut b, addr(1), pw);
            marked_login(&mut b, addr(1), "Comet", 7);
            assert!(
                b.store().user("Comet").expect("lookup").is_none(),
                "trusted zone: {trusted}"
            );
            assert!(session(&b, addr(1), 7).is_none());
        }
    }
}
