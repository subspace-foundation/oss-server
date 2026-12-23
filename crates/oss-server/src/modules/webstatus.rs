//! `webstatus`: a read-only view of the zone for the zone's own website.
//!
//! A zone's web page (for example the browser client's page) can show who is
//! playing and what is said in public without talking the game protocol. This
//! module keeps the last public chat lines of each arena; the runtime serves
//! them, with the arena list and the players of an arena, as JSON over HTTP.
//!
//! Off by default. It runs when `conf/modules.conf` lists `webstatus` **and**
//! `[WebStatus] Listen = ip:port` is set. It only listens on a loopback
//! address: the web server in front of it (for example Caddy's
//! `handle_path /play/api/* { reverse_proxy 127.0.0.1:<port> }`) decides what
//! is public. Every endpoint is `GET` and changes nothing:
//!
//! - `GET /arenas`: `[{"name": "0", "players": 3}, ...]`, every arena except
//!   private ones (names starting with `#`) and owned arenas that are hidden
//!   or invite only (zone-link 0.16.0). Public arenas are numbers: `"0"`
//!   is the main one.
//! - `GET /players?arena=<name>`: `[{"name", "ship", "freq"}, ...]` for the
//!   players in that arena (`ship` 0-7, 8 = spectating). A private arena, or
//!   one that doesn't exist, gives `[]`. `arena=` (empty) means `"0"`.
//! - `GET /chat?arena=<name>&after=<id>`: `{"lines": [{"id", "kind", "name",
//!   "text", "at"}, ...], "next": <id>}`, the arena's public chat lines with an
//!   id above `after` (all kept lines when it is 0 or absent), oldest first.
//!   `id` is a number that only grows, also across restarts; pass `next` as
//!   `after` on the next call. `kind` is `"pub"`; `at` is milliseconds since
//!   1970.
//!
//! - `GET /chat/ws` (only with `[WebStatus] ChatBridge = 1`): a WebSocket that
//!   carries the zone's own chat protocol (see [`chatnet`](super::chatnet)),
//!   one line per text message, to the zone's chat port and back. The page
//!   logs in with `LOGIN:1;<client>:<name>:<password>`, enters with
//!   `GO:<arena>` and talks with `SEND:PUB:<text>`; the zone's login check,
//!   flood control and bans apply as to any chat client. With `[ZoneLink]
//!   ChatTokens = 1`, a site's chat token may stand where the password goes
//!   (see [`chat_token`](super::zonelink::chat_token)): the bridge checks
//!   it and logs in with a one-time ticket instead; a bad token is answered
//!   as a wrong password. The browser's
//!   address (the last `X-Forwarded-For` entry, which the web server in
//!   front sets) is what the zone sees, before the login, so IP bans hold.
//!   The request's `Origin` must be one of `[WebStatus] Origins`, or, with
//!   none listed, `https://` on the same host as the request (`http://` only
//!   for `localhost`); others get 403. Against guessing passwords and
//!   holding slots, a socket is closed after [`MAX_BAD_LOGINS`] refused
//!   logins, or when it has not logged in within `ChatLoginSeconds`, and one
//!   address may hold at most `ChatClientsPerIp` sockets (429 past it).
//!
//! Only public arena chat (`chat_type` PUBLIC and PUBLIC_MACRO) is kept: never
//! team, private, staff or channel messages, and never commands (the chat
//! module does not report those as chat). With the `obscene` module loaded,
//! lines are filtered as for a player with the filter on. Nothing is written
//! to disk.
//!
//! Settings in `global.conf`:
//! - `[WebStatus] Listen`: where to listen, e.g. `127.0.0.1:5480`. Unset: off.
//!   A non-loopback address is refused (logged; the module stays off).
//! - `[WebStatus] ChatLines`: lines kept per arena (default 50, at most 500;
//!   0 keeps none, and `/chat` always answers with no lines).
//! - `[WebStatus] ChatBridge`: 1 turns on `/chat/ws` (default 0). It needs the
//!   `chatnet` module.
//! - `[WebStatus] Origins`: the page origins allowed to open `/chat/ws`,
//!   separated by spaces or commas (e.g. `https://zone.example.org`). Unset:
//!   the request's own host only.
//! - `[WebStatus] ChatClients`: `/chat/ws` connections open at once (default
//!   20, 1 to 1000); past it, 503.
//! - `[WebStatus] ChatClientsPerIp`: of those, from one address (default 3,
//!   1 to 100); past it, 429.
//! - `[WebStatus] ChatLoginSeconds`: how long a socket may stay open without
//!   logging in (default 10, 1 to 120).

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::module::{Module, ModuleError};
use crate::registry::{Owner, Scope};
use crate::runtime::ZoneHandle;
use crate::zone::Zone;

/// Lines kept per arena when `[WebStatus] ChatLines` is not set.
pub const DEFAULT_CHAT_LINES: usize = 50;
/// Refused logins after which `/chat/ws` closes the socket.
pub const MAX_BAD_LOGINS: u32 = 3;
/// The most `[WebStatus] ChatLines` may keep.
pub const MAX_CHAT_LINES: usize = 500;
/// Arenas whose lines are kept at once; past this, lines of arenas that no
/// longer exist are dropped.
const MAX_ARENAS: usize = 256;

/// `[WebStatus]` settings.
#[derive(Debug, Clone)]
pub struct WebStatusConfig {
    /// Where to listen (a loopback address).
    pub listen: SocketAddr,
    /// `/chat/ws` is on.
    pub chat_bridge: bool,
    /// Origins allowed to open `/chat/ws` (lower case, no trailing `/`);
    /// empty: the request's own host.
    pub origins: Vec<String>,
    /// `/chat/ws` connections open at once.
    pub chat_clients: usize,
    /// `/chat/ws` connections open at once from one address.
    pub chat_clients_per_ip: usize,
    /// How long a `/chat/ws` socket may stay open without logging in.
    pub chat_login: Duration,
}

impl WebStatusConfig {
    /// Reads `[WebStatus] Listen`; `None` when it is unset, not an address,
    /// or not a loopback address.
    pub fn from_zone(zone: &Zone) -> Option<Self> {
        let listen = zone.cfg.global().get("WebStatus", "Listen")?.trim();
        if listen.is_empty() {
            return None;
        }
        let listen: SocketAddr = match listen.parse() {
            Ok(a) => a,
            Err(_) => {
                tracing::error!(target: "webstatus", "bad WebStatus:Listen '{listen}'; webstatus is off");
                return None;
            }
        };
        if !listen.ip().is_loopback() {
            tracing::error!(target: "webstatus", "WebStatus:Listen must be a loopback address (put a web server in front of it); webstatus is off");
            return None;
        }
        let g = zone.cfg.global();
        let origins = g
            .get("WebStatus", "Origins")
            .unwrap_or_default()
            .split([' ', ',', '\t'])
            .map(|o| o.trim().trim_end_matches('/').to_ascii_lowercase())
            .filter(|o| !o.is_empty())
            .collect();
        Some(Self {
            listen,
            chat_bridge: g.get_int("WebStatus", "ChatBridge", 0) != 0,
            origins,
            chat_clients: g.get_int("WebStatus", "ChatClients", 20).clamp(1, 1000) as usize,
            chat_clients_per_ip: g.get_int("WebStatus", "ChatClientsPerIp", 3).clamp(1, 100)
                as usize,
            chat_login: Duration::from_secs(
                g.get_int("WebStatus", "ChatLoginSeconds", 10).clamp(1, 120) as u64,
            ),
        })
    }
}

/// One public chat line, as `/chat` returns it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ChatLine {
    /// Grows with every line (milliseconds at startup, plus one per line).
    pub id: u64,
    /// Always `"pub"` for now.
    pub kind: &'static str,
    /// The sender's name.
    pub name: String,
    /// The text (filtered, with `obscene` loaded).
    pub text: String,
    /// When it was said, in milliseconds since 1970.
    pub at: u64,
}

/// The kept public chat of each arena (a zone resource while `webstatus` is
/// loaded).
#[derive(Debug)]
pub struct WebChatLog {
    keep: usize,
    next_id: u64,
    arenas: HashMap<String, VecDeque<ChatLine>>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl WebChatLog {
    /// A log keeping `keep` lines per arena (at most [`MAX_CHAT_LINES`]).
    pub fn new(keep: usize) -> Self {
        Self {
            keep: keep.min(MAX_CHAT_LINES),
            // ids start at the clock, so a restarted zone's ids are above the
            // ones a page saw before the restart
            next_id: now_ms().max(1),
            arenas: HashMap::new(),
        }
    }

    /// Adds a line to `arena`'s log; `exists` says whether an arena (by name)
    /// still exists, for trimming the log when it holds too many arenas.
    pub fn push(&mut self, arena: &str, name: &str, text: &str, exists: impl Fn(&str) -> bool) {
        if self.keep == 0 {
            return;
        }
        if !self.arenas.contains_key(arena) && self.arenas.len() >= MAX_ARENAS {
            self.arenas.retain(|a, _| exists(a));
            if self.arenas.len() >= MAX_ARENAS {
                return;
            }
        }
        let id = self.next_id;
        self.next_id += 1;
        let lines = self.arenas.entry(arena.to_owned()).or_default();
        lines.push_back(ChatLine {
            id,
            kind: "pub",
            name: name.to_owned(),
            text: text.to_owned(),
            at: now_ms(),
        });
        while lines.len() > self.keep {
            lines.pop_front();
        }
    }

    /// `arena`'s lines with an id above `after`, oldest first, and the id to
    /// ask after next time.
    pub fn since(&self, arena: &str, after: u64) -> (Vec<ChatLine>, u64) {
        let lines: Vec<ChatLine> = self
            .arenas
            .get(arena)
            .map(|l| l.iter().filter(|x| x.id > after).cloned().collect())
            .unwrap_or_default();
        let next = lines.last().map_or(after, |l| l.id);
        (lines, next)
    }
}

/// True for arenas the web may see: all but private ones (`#name`).
pub fn is_listed(name: &str) -> bool {
    !name.starts_with('#')
}

/// The `webstatus` module: keeps the public chat lines `/chat` serves.
pub struct WebStatusModule;

impl Module for WebStatusModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        let keep = zone
            .cfg
            .global()
            .get_int("WebStatus", "ChatLines", DEFAULT_CHAT_LINES as i32)
            .clamp(0, MAX_CHAT_LINES as i32) as usize;
        zone.res.insert(WebChatLog::new(keep));
        zone.on::<crate::modules::chat::ChatMessage>(me, Scope::Global, |z, ev| {
            use oss_proto::common::chat_type;
            if !matches!(ev.kind, chat_type::PUBLIC | chat_type::PUBLIC_MACRO) {
                return;
            }
            let Some(arena) = ev
                .arena
                .and_then(|a| z.arenas.get(a))
                .map(|a| a.name.clone())
            else {
                return;
            };
            if !is_listed(&arena) {
                return;
            }
            let Some(name) = z.players.get(ev.from).map(|p| p.name.clone()) else {
                return;
            };
            let mut text = ev.text.clone();
            if let Some(ob) = z.iface::<dyn crate::modules::obscene::Obscene>() {
                ob.filter(z, &mut text);
            }
            let names: Vec<String> = z.arenas.iter().map(|a| a.name.clone()).collect();
            if let Some(log) = z.res.get_mut::<WebChatLog>() {
                log.push(&arena, &name, &text, |a| names.iter().any(|n| n == a));
            }
        });
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        zone.res.remove::<WebChatLog>();
    }
}

// ---- the HTTP side -----------------------------------------------------------

#[derive(Clone)]
struct WebState {
    handle: ZoneHandle,
    bridge: Option<Arc<Bridge>>,
}

struct Bridge {
    origins: Vec<String>,
    max: usize,
    open: AtomicUsize,
    per_ip_max: usize,
    per_ip: Mutex<HashMap<IpAddr, usize>>,
    login: Duration,
    /// a bad X-Forwarded-For has been logged (once is enough)
    warned_forwarded: AtomicBool,
}

/// Builds the router (served by the runtime on `[WebStatus] Listen`, with
/// the peer address as [`ConnectInfo`]).
pub fn router(handle: ZoneHandle, cfg: &WebStatusConfig) -> Router {
    let bridge = cfg.chat_bridge.then(|| {
        Arc::new(Bridge {
            origins: cfg.origins.clone(),
            max: cfg.chat_clients,
            open: AtomicUsize::new(0),
            per_ip_max: cfg.chat_clients_per_ip,
            per_ip: Mutex::new(HashMap::new()),
            login: cfg.chat_login,
            warned_forwarded: AtomicBool::new(false),
        })
    });
    Router::new()
        .route("/arenas", get(arenas))
        .route("/players", get(players))
        .route("/chat", get(chat))
        .route("/chat/ws", get(chat_ws))
        .with_state(WebState { handle, bridge })
}

async fn on_zone<T: Send + 'static>(
    st: &WebState,
    f: impl FnOnce(&mut Zone) -> T + Send + 'static,
) -> Result<T, StatusCode> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    if !st.handle.run(move |z| {
        let _ = tx.send(f(z));
    }) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    match tokio::time::timeout(Duration::from_secs(5), rx).await {
        Ok(Ok(v)) => Ok(v),
        _ => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

/// JSON that browsers and proxies must not cache.
fn fresh<T: Serialize>(v: T) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(v)).into_response()
}

/// The arena a query names: empty is the main public arena, `"0"`.
fn arena_param(a: Option<String>) -> String {
    match a {
        Some(a) if !a.trim().is_empty() => a.trim().to_owned(),
        _ => "0".to_owned(),
    }
}

#[derive(Serialize)]
struct ArenaInfo {
    name: String,
    players: usize,
}

async fn arenas(State(st): State<WebState>) -> Result<Response, StatusCode> {
    on_zone(&st, |z| {
        let mut v: Vec<ArenaInfo> = z
            .arenas
            .iter()
            .filter(|a| is_listed(&a.name))
            // zone-link 0.16.0: hidden and invite-only owned arenas
            .filter(|a| super::arenaown::controls::listed_publicly(z, &a.basename))
            .map(|a| ArenaInfo {
                name: a.name.clone(),
                // people only: fake players (bots, NPCs) are no population
                players: z
                    .players
                    .in_arena(a.id)
                    .filter(|p| p.kind != crate::player::ClientKind::Fake)
                    .count(),
            })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    })
    .await
    .map(fresh)
}

#[derive(Deserialize)]
struct ArenaQuery {
    arena: Option<String>,
    after: Option<u64>,
}

#[derive(Serialize)]
struct PlayerInfo {
    name: String,
    ship: u8,
    freq: u16,
}

async fn players(
    State(st): State<WebState>,
    Query(q): Query<ArenaQuery>,
) -> Result<Response, StatusCode> {
    let name = arena_param(q.arena);
    on_zone(&st, move |z| {
        if !is_listed(&name) {
            return Vec::new();
        }
        let Some(id) = z.arenas.find(&name) else {
            return Vec::new();
        };
        let mut v: Vec<PlayerInfo> = z
            .players
            .in_arena(id)
            .map(|p| PlayerInfo {
                name: p.name.clone(),
                ship: p.ship.0.min(8),
                freq: p.freq,
            })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    })
    .await
    .map(fresh)
}

#[derive(Serialize)]
struct ChatPage {
    lines: Vec<ChatLine>,
    next: u64,
}

async fn chat(
    State(st): State<WebState>,
    Query(q): Query<ArenaQuery>,
) -> Result<Response, StatusCode> {
    let name = arena_param(q.arena);
    let after = q.after.unwrap_or(0);
    let page = on_zone(&st, move |z| {
        let (lines, next) = match z.res.get::<WebChatLog>() {
            Some(log) if is_listed(&name) => log.since(&name, after),
            _ => (Vec::new(), after),
        };
        ChatPage { lines, next }
    })
    .await?;
    Ok(fresh(page))
}

// ---- /chat/ws: the chat protocol over a WebSocket ------------------------------

/// True for `localhost`, `127.0.0.1` and `[::1]` with or without a port.
fn is_local_host(host_port: &str) -> bool {
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// True when `origin` may open `/chat/ws`: listed, or (with none listed)
/// `https://` on the same host as the request's `host` (`http://` only for a
/// local host, for trying a zone on one machine).
pub fn origin_allowed(origin: Option<&str>, host: Option<&str>, allowed: &[String]) -> bool {
    let Some(origin) = origin.map(|o| o.trim().trim_end_matches('/').to_ascii_lowercase()) else {
        return false;
    };
    if !allowed.is_empty() {
        return allowed.contains(&origin);
    }
    let origin_host = match origin.strip_prefix("https://") {
        Some(h) => h,
        None => match origin.strip_prefix("http://") {
            Some(h) if is_local_host(h) => h,
            _ => return false,
        },
    };
    host.is_some_and(|h| !h.is_empty() && h.trim().eq_ignore_ascii_case(origin_host))
}

/// The browser's address, from the last `X-Forwarded-For` header's last
/// entry (the one the web server in front added), else the peer's. The
/// second value is true when there was such a header but it could not be
/// read (the peer's address is used then).
pub fn client_ip(last_forwarded_for: Option<&str>, peer: IpAddr) -> (IpAddr, bool) {
    let Some(f) = last_forwarded_for else {
        return (peer, false);
    };
    match f
        .rsplit(',')
        .next()
        .map(str::trim)
        .and_then(|ip| ip.parse().ok())
    {
        Some(ip) => (ip, false),
        None => (peer, true),
    }
}

/// A `/chat/ws` connection's place, given back when dropped.
struct Slot(Arc<Bridge>, IpAddr);

impl Slot {
    /// Takes a place for `ip`, or says why not.
    fn take(bridge: Arc<Bridge>, ip: IpAddr) -> Result<Self, (StatusCode, &'static str)> {
        let Ok(mut per_ip) = bridge.per_ip.lock() else {
            return Err((StatusCode::SERVICE_UNAVAILABLE, "try again"));
        };
        let mine = per_ip.get(&ip).copied().unwrap_or(0);
        if mine >= bridge.per_ip_max {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                "too many chat connections from your address",
            ));
        }
        if bridge.open.load(Ordering::SeqCst) >= bridge.max {
            return Err((StatusCode::SERVICE_UNAVAILABLE, "too many chat connections"));
        }
        bridge.open.fetch_add(1, Ordering::SeqCst);
        per_ip.insert(ip, mine + 1);
        drop(per_ip);
        Ok(Self(bridge, ip))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::SeqCst);
        if let Ok(mut per_ip) = self.0.per_ip.lock()
            && let Some(n) = per_ip.get_mut(&self.1)
        {
            *n -= 1;
            if *n == 0 {
                per_ip.remove(&self.1);
            }
        }
    }
}

async fn chat_ws(
    State(st): State<WebState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(bridge) = st.bridge.clone() else {
        return (StatusCode::NOT_FOUND, "the chat bridge is off").into_response();
    };
    let text = |h: header::HeaderName| headers.get(h).and_then(|v| v.to_str().ok());
    if !origin_allowed(text(header::ORIGIN), text(header::HOST), &bridge.origins) {
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }
    let last_forwarded = headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .map(|v| v.to_str().unwrap_or(""));
    let (ip, unreadable) = client_ip(last_forwarded, peer.ip());
    if unreadable && !bridge.warned_forwarded.swap(true, Ordering::Relaxed) {
        tracing::warn!(target: "webstatus", "chat bridge: an X-Forwarded-For header could not be read; using the peer's address (logged once)");
    }
    let login = bridge.login;
    let slot = match Slot::take(bridge, ip) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    let chat = match on_zone(&st, |z| crate::modules::chatnet::local_addr(z)).await {
        Ok(Some(a)) => a,
        _ => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "the zone's chat port is not open",
            )
                .into_response();
        }
    };
    let handle = st.handle.clone();
    ws.max_message_size(crate::modules::chatnet::MAX_LINE + 2)
        .max_frame_size(crate::modules::chatnet::MAX_LINE + 2)
        .on_upgrade(move |socket| async move {
            let _slot = slot;
            run_bridge(socket, chat, ip, handle, login).await;
        })
}

/// Has the zone record `ip` as the address of the chat player connected
/// from `local` (our end of the TCP connection). Waits for chatnet to
/// accept it (it does each tick), up to about two seconds.
async fn claim_address(handle: &ZoneHandle, local: SocketAddr, ip: IpAddr) -> bool {
    for _ in 0..200 {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if !handle.run(move |z| {
            let found = z
                .players
                .iter_mut()
                .find(|p| p.kind == crate::player::ClientKind::Chat && p.addr == Some(local));
            let ok = found.is_some_and(|p| {
                p.addr = Some(SocketAddr::new(ip, 0));
                true
            });
            let _ = tx.send(ok);
        }) {
            return false;
        }
        if rx.await.unwrap_or(false) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

/// A `LOGIN` line whose password is a chat token: its version (with the
/// client name), the name and the token. The command is matched in any
/// case, as chatnet reads it.
fn token_login_parts(line: &str) -> Option<(&str, &str, &str)> {
    let (command, rest) = line.split_once(':')?;
    if !command.eq_ignore_ascii_case("LOGIN") {
        return None;
    }
    let (vers, rest) = rest.split_once(':')?;
    let (name, token) = rest.split_once(':')?;
    token
        .starts_with(crate::modules::zonelink::chat_token::PREFIX)
        .then_some((vers, name, token))
}

/// What the bridge sends the zone for the page's line `t`: the line itself,
/// or for a good chat token the login with a ticket. `None`: a refused
/// token, already answered as a wrong password.
async fn login_line(handle: &ZoneHandle, socket: &mut WebSocket, t: &str) -> Option<String> {
    use crate::modules::zonelink::chat_token::{Begin, begin, now_secs};
    let Some((vers, name, token)) = token_login_parts(t) else {
        return Some(t.to_owned());
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (n, tok) = (name.to_owned(), token.to_owned());
    let ran = handle.run(move |z| {
        let _ = tx.send(begin(z, &n, &tok, now_secs()));
    });
    let outcome = if ran {
        rx.await.unwrap_or(Begin::Refused)
    } else {
        Begin::Refused
    };
    match outcome {
        Begin::Off => Some(t.to_owned()),
        Begin::Ticket(ticket) => Some(format!("LOGIN:{vers}:{name}:{ticket}")),
        Begin::Refused => {
            let bad = crate::modules::core::auth_code_message(
                crate::modules::core::auth_code::BAD_PASSWORD,
            );
            let _ = socket
                .send(Message::Text(format!("LOGINBAD:{bad}").into()))
                .await;
            None
        }
    }
}

async fn run_bridge(
    mut socket: WebSocket,
    chat: SocketAddr,
    ip: IpAddr,
    handle: ZoneHandle,
    login: Duration,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let Ok(tcp) = tokio::net::TcpStream::connect(chat).await else {
        return;
    };
    let _ = tcp.set_nodelay(true);
    let Ok(local) = tcp.local_addr() else {
        return;
    };
    if !claim_address(&handle, local, ip).await {
        tracing::warn!(target: "webstatus", "chat bridge: the zone did not take the connection");
        return;
    }
    let (rd, mut wr) = tcp.into_split();
    let mut rd = BufReader::new(rd);
    let mut line = Vec::new();
    let mut logged_in = false;
    let mut refused = 0u32;
    let deadline = tokio::time::sleep(login);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            () = &mut deadline, if !logged_in => {
                let _ = socket
                    .send(Message::Text("LOGINBAD:Not logged in in time.".into()))
                    .await;
                break;
            }
            n = rd.read_until(b'\n', &mut line) => {
                match n {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        while matches!(line.last(), Some(b'\n' | b'\r')) {
                            line.pop();
                        }
                        let text = crate::config::latin1(&line);
                        line.clear();
                        let bad = text.starts_with("LOGINBAD:");
                        logged_in |= text.starts_with("LOGINOK:");
                        if socket.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                        if bad {
                            refused += 1;
                            if refused >= MAX_BAD_LOGINS {
                                break;
                            }
                        }
                    }
                }
            }
            msg = socket.recv() => match msg {
                Some(Ok(Message::Text(t))) => {
                    let t = t.as_str().trim_end_matches(['\r', '\n']);
                    // one line per message: an embedded line break would be a second line
                    if t.contains(['\r', '\n']) || t.len() > crate::modules::chatnet::MAX_LINE {
                        break;
                    }
                    let t = t.to_owned();
                    let Some(line) = login_line(&handle, &mut socket, &t).await else {
                        refused += 1;
                        if refused >= MAX_BAD_LOGINS {
                            break;
                        }
                        continue;
                    };
                    let mut out = crate::config::to_latin1(&line);
                    out.push(b'\n');
                    if wr.write_all(&out).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => break,
            },
        }
    }
    let _ = wr.shutdown().await;
    let _ = socket.send(Message::Close(None)).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_lines_in_order() {
        let mut log = WebChatLog::new(3);
        for i in 0..5 {
            log.push("0", "a", &format!("line {i}"), |_| true);
        }
        let (lines, next) = log.since("0", 0);
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["line 2", "line 3", "line 4"]);
        assert_eq!(next, lines[2].id);
        assert!(lines.windows(2).all(|w| w[0].id < w[1].id));
        let (more, again) = log.since("0", next);
        assert!(more.is_empty());
        assert_eq!(again, next);
        let (one, _) = log.since("0", lines[1].id);
        assert_eq!(one.len(), 1);
    }

    #[test]
    fn zero_keeps_nothing_and_arenas_are_apart() {
        let mut off = WebChatLog::new(0);
        off.push("0", "a", "hi", |_| true);
        assert_eq!(off.since("0", 0), (Vec::new(), 0));
        let mut log = WebChatLog::new(5);
        log.push("0", "a", "pub", |_| true);
        log.push("duel", "b", "duel", |_| true);
        assert_eq!(log.since("0", 0).0.len(), 1);
        assert_eq!(log.since("duel", 0).0[0].text, "duel");
        assert!(log.since("other", 0).0.is_empty());
    }

    #[test]
    fn caps_lines_and_arenas() {
        assert_eq!(WebChatLog::new(10_000).keep, MAX_CHAT_LINES);
        let mut log = WebChatLog::new(1);
        for i in 0..MAX_ARENAS {
            log.push(&format!("a{i}"), "x", "t", |_| true);
        }
        // all still exist: a new arena's line is not kept
        log.push("new", "x", "t", |_| true);
        assert!(log.since("new", 0).0.is_empty());
        // once the old ones are gone, it is
        log.push("new", "x", "t", |a| a == "a0");
        assert_eq!(log.since("new", 0).0.len(), 1);
        assert_eq!(log.arenas.len(), 2);
    }

    #[test]
    fn origins() {
        let none: Vec<String> = Vec::new();
        let host = Some("zone.example.org");
        assert!(origin_allowed(
            Some("https://zone.example.org"),
            host,
            &none
        ));
        assert!(origin_allowed(
            Some("HTTPS://Zone.Example.org/"),
            host,
            &none
        ));
        assert!(!origin_allowed(Some("https://evil.example"), host, &none));
        assert!(!origin_allowed(None, host, &none));
        assert!(!origin_allowed(Some("null"), host, &none));
        assert!(!origin_allowed(
            Some("https://zone.example.org"),
            None,
            &none
        ));
        // the same host over plain http only on this machine
        assert!(!origin_allowed(
            Some("http://zone.example.org"),
            host,
            &none
        ));
        assert!(origin_allowed(
            Some("http://localhost:8000"),
            Some("localhost:8000"),
            &none
        ));
        assert!(origin_allowed(
            Some("http://127.0.0.1:8000"),
            Some("127.0.0.1:8000"),
            &none
        ));
        assert!(origin_allowed(
            Some("http://[::1]:8000"),
            Some("[::1]:8000"),
            &none
        ));
        assert!(!origin_allowed(
            Some("http://localhost.example.org"),
            Some("localhost.example.org"),
            &none
        ));
        let listed = vec!["https://zone.example.org".to_owned()];
        assert!(origin_allowed(
            Some("https://zone.example.org"),
            Some("127.0.0.1:5480"),
            &listed
        ));
        assert!(!origin_allowed(
            Some("http://zone.example.org"),
            host,
            &listed
        ));
    }

    #[test]
    fn forwarded_address() {
        let peer: IpAddr = [127, 0, 0, 1].into();
        let far = IpAddr::from([203, 0, 113, 7]);
        assert_eq!(client_ip(None, peer), (peer, false));
        assert_eq!(client_ip(Some("203.0.113.7"), peer), (far, false));
        assert_eq!(
            client_ip(Some("198.51.100.1, 203.0.113.7"), peer),
            (far, false),
            "the last entry is the one the proxy added"
        );
        assert_eq!(client_ip(Some("junk"), peer), (peer, true));
        assert_eq!(client_ip(Some(""), peer), (peer, true));
    }

    #[test]
    fn only_a_login_with_a_token_is_rewritten() {
        assert_eq!(
            token_login_parts("LOGIN:1;web:Pilot One:zlc1.b1.2.n.m"),
            Some(("1;web", "Pilot One", "zlc1.b1.2.n.m"))
        );
        assert_eq!(
            token_login_parts("login:1;web:Pilot One:zlc1.b1.2.n.m"),
            Some(("1;web", "Pilot One", "zlc1.b1.2.n.m"))
        );
        assert_eq!(token_login_parts("LOGIN:1;web:Pilot One:secret"), None);
        // only `zlc1.` makes a token: a password that merely starts `zlc1` is a password
        assert_eq!(token_login_parts("LOGIN:1;web:Pilot One:zlc1secret"), None);
        assert_eq!(token_login_parts("SEND:PUB:zlc1.b1"), None);
        assert_eq!(token_login_parts("LOGIN:1;web"), None);
    }

    #[test]
    fn private_arenas_are_not_listed() {
        assert!(is_listed("0") && is_listed("duel"));
        assert!(!is_listed("#secret"));
        assert_eq!(arena_param(None), "0");
        assert_eq!(arena_param(Some(" ".into())), "0");
        assert_eq!(arena_param(Some("duel".into())), "duel");
    }
}
