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
//!   private ones (names starting with `#`). Public arenas are numbers: `"0"`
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

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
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
        Some(Self { listen })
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
}

/// Builds the router (served by the runtime on `[WebStatus] Listen`).
pub fn router(handle: ZoneHandle) -> Router {
    Router::new()
        .route("/arenas", get(arenas))
        .route("/players", get(players))
        .route("/chat", get(chat))
        .with_state(WebState { handle })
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
            .map(|a| ArenaInfo {
                name: a.name.clone(),
                players: z.players.in_arena(a.id).count(),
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
    fn private_arenas_are_not_listed() {
        assert!(is_listed("0") && is_listed("duel"));
        assert!(!is_listed("#secret"));
        assert_eq!(arena_param(None), "0");
        assert_eq!(arena_param(Some(" ".into())), "0");
        assert_eq!(arena_param(Some("duel".into())), "duel");
    }
}
