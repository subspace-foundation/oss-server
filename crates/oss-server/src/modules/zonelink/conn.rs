//! The connection to the site: dials out, proves the link, keeps it open and
//! hands requests to the game thread.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use super::fetch::Fetch;
use super::live::LiveZone;
use super::proto::{self, Claim, ErrorObj, Frame, Software};
use super::serve::{self, Link, Req};
use super::store::Stored;
use super::{Ctl, LinkConfig, Shared, Status, ops};
use crate::player::PlayerId;
use crate::runtime::ZoneHandle;

const PING: Duration = Duration::from_secs(30);
const IDLE: Duration = Duration::from_secs(90);
const HANDSHAKE: Duration = Duration::from_secs(30);
const MAX_BACKOFF: u64 = 300;

/// The software this module reports.
pub fn software() -> Software {
    Software {
        name: "oss-server".into(),
        version: env!("CARGO_PKG_VERSION").into(),
    }
}

/// Checks the site URL: `wss://`, or `ws://` to a loopback host.
pub fn check_url(url: &str) -> Result<(), String> {
    let req = url
        .into_client_request()
        .map_err(|e| format!("[ZoneLink] Site is not a URL: {e}"))?;
    let uri = req.uri();
    let host = uri.host().unwrap_or_default();
    match uri.scheme_str() {
        Some("wss") => Ok(()),
        Some("ws") if is_loopback(host) => Ok(()),
        _ => Err("[ZoneLink] Site must be a wss:// URL (ws:// only to a loopback address)".into()),
    }
}

fn is_loopback(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn lock(s: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    s.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn set_status(s: &Mutex<Shared>, st: Status) {
    lock(s).status = st;
}

fn jitter(secs: u64) -> Duration {
    // up to a quarter either way, from the clock's low bits
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    let ms = secs * 1000;
    let spread = ms / 2;
    let off = if spread == 0 { 0 } else { nanos % (spread + 1) };
    Duration::from_millis(ms - ms / 4 + off)
}

/// The connector for a URL's scheme: TLS for `wss`, plain only for `ws`
/// (which [`check_url`] allows only to a loopback host). A `wss` URL never
/// gets a plain connector: if TLS can't be set up, dialling fails.
pub(crate) fn connector_for(scheme: Option<&str>) -> Result<tokio_tungstenite::Connector, String> {
    match scheme {
        Some("wss") => tls().map(|c| tokio_tungstenite::Connector::Rustls(Arc::new(c))),
        Some("ws") => Ok(tokio_tungstenite::Connector::Plain),
        _ => Err("the site's URL is not ws:// or wss://".into()),
    }
}

// rustls marks the ring provider deprecated because it has no post-quantum
// key exchange; the alternative provider needs cmake and a C toolchain to
// build, which the server's build doesn't otherwise need.
#[allow(deprecated)]
pub(crate) fn tls() -> Result<rustls::ClientConfig, String> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map(|b| b.with_root_certificates(roots).with_no_client_auth())
        .map_err(|e| format!("TLS setup failed: {e}"))
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(crate) async fn dial(url: &str) -> Result<Ws, String> {
    let mut req = url.into_client_request().map_err(|e| e.to_string())?;
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static(proto::SUBPROTOCOL),
    );
    check_url(url)?;
    let connector = connector_for(req.uri().scheme_str())?;
    let cfg = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(proto::MAX_FRAME))
        .max_frame_size(Some(proto::MAX_FRAME));
    let (ws, resp) = timeout(
        HANDSHAKE,
        tokio_tungstenite::connect_async_tls_with_config(req, Some(cfg), false, Some(connector)),
    )
    .await
    .map_err(|_| "timed out".to_owned())?
    .map_err(|e| e.to_string())?;
    let chosen = resp
        .headers()
        .get("Sec-WebSocket-Protocol")
        .and_then(|v| v.to_str().ok());
    if chosen != Some(proto::SUBPROTOCOL) {
        return Err("the site did not choose the zone-link.1 subprotocol".into());
    }
    Ok(ws)
}

/// Reads the next frame, skipping pings and frame types this version
/// doesn't know. `Err` closes the connection.
async fn next_frame(ws: &mut Ws) -> Result<Frame, String> {
    loop {
        let msg = match timeout(IDLE, ws.next()).await {
            Err(_) => return Err("the site went quiet".into()),
            Ok(None) => return Err("the site closed the connection".into()),
            Ok(Some(Err(e))) => return Err(e.to_string()),
            Ok(Some(Ok(m))) => m,
        };
        match msg {
            Message::Text(t) => match proto::parse_frame(t.as_str(), proto::MAX_FRAME) {
                Ok(f) => return Ok(f),
                Err(proto::FrameError::UnknownType) => {
                    tracing::debug!(target: "zonelink", "ignored a frame of an unknown type");
                }
                Err(e) => return Err(format!("bad frame from the site ({})", e.code())),
            },
            Message::Binary(_) => return Err("the site sent a binary frame".into()),
            Message::Close(_) => return Err("the site closed the connection".into()),
            _ => {}
        }
    }
}

async fn send(ws: &mut Ws, f: &Frame) -> Result<(), String> {
    ws.send(Message::text(f.to_text()))
        .await
        .map_err(|e| e.to_string())
}

/// How a connection ended.
enum End {
    /// Dial again after a wait.
    Retry(String),
    /// Wait for a new claim.
    Unlinked,
    /// Stop the thread.
    Shutdown,
}

/// Runs the link until shutdown.
pub async fn run(
    cfg: LinkConfig,
    shared: Arc<Mutex<Shared>>,
    handle: ZoneHandle,
    mut ctl: mpsc::UnboundedReceiver<Ctl>,
) {
    let mut claim: Option<(String, Option<(PlayerId, String)>)> = None;
    let mut backoff = 1u64;
    loop {
        let linked = lock(&shared).stored.is_some();
        if !linked && claim.is_none() {
            set_status(&shared, Status::Unlinked);
            match ctl.recv().await {
                None | Some(Ctl::Shutdown) => return,
                Some(Ctl::Claim { code, who }) => claim = Some((code, who)),
                Some(Ctl::Bind { who, .. }) => {
                    super::tell_later(&handle, who, "The zone isn't linked yet.".into());
                }
                Some(_) => {}
            }
            continue;
        }
        set_status(&shared, Status::Connecting);
        let mut ready_at: Option<Instant> = None;
        let end = match dial(&cfg.site).await {
            Ok(ws) => {
                session(
                    ws,
                    &cfg,
                    &shared,
                    &handle,
                    &mut ctl,
                    &mut claim,
                    &mut ready_at,
                )
                .await
            }
            Err(e) => End::Retry(e),
        };
        match end {
            End::Shutdown => return,
            End::Unlinked => {
                backoff = 1;
                continue;
            }
            End::Retry(why) => {
                // a claim typed in game is dropped (the player is told); one
                // from configuration is tried again
                if matches!(&claim, Some((_, Some(_))))
                    && let Some((_, Some(who))) = claim.take()
                {
                    super::tell_later(&handle, who, format!("Couldn't reach the site: {why}"));
                }
                tracing::warn!(target: "zonelink", "link down: {why}; retrying in about {backoff} s");
                set_status(&shared, Status::Retrying(why));
                // back to the shortest wait only after a connection that
                // was ready for a minute
                if ready_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(60)) {
                    backoff = 1;
                }
                let wait = sleep(jitter(backoff));
                tokio::pin!(wait);
                loop {
                    tokio::select! {
                        () = &mut wait => break,
                        c = ctl.recv() => match c {
                            None | Some(Ctl::Shutdown) => return,
                            Some(Ctl::Claim { code, who }) => claim = Some((code, who)),
                            Some(Ctl::Unlink) => forget(&cfg, &shared),
                            Some(Ctl::Bind { who, .. }) => super::tell_later(
                                &handle, who, "The site can't be reached right now; try again soon.".into()),
                            Some(Ctl::Unbind(_)) => {}
                        }
                    }
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

fn forget(cfg: &LinkConfig, shared: &Mutex<Shared>) {
    let mut s = lock(shared);
    s.stored = None;
    cfg.state.delete();
    s.status = Status::Unlinked;
    tracing::info!(target: "zonelink", "the zone is unlinked");
}

/// Handshake, then requests until the connection ends.
#[allow(clippy::too_many_lines)]
async fn session(
    mut ws: Ws,
    cfg: &LinkConfig,
    shared: &Arc<Mutex<Shared>>,
    handle: &ZoneHandle,
    ctl: &mut mpsc::UnboundedReceiver<Ctl>,
    claim: &mut Option<(String, Option<(PlayerId, String)>)>,
    ready_at: &mut Option<Instant>,
) -> End {
    let stored = lock(shared).stored.clone();
    // the bot ops only when the zone serves the Bots pack (zone-link 0.6.0)
    let mut all = ops::all_ops();
    if on_game(handle, |z| crate::modules::bots::serves_link(z))
        .await
        .unwrap_or(false)
    {
        all.extend(super::botops::OPS);
    }
    let hello = Frame::Hello {
        protocol: proto::PROTOCOL,
        software: software(),
        ops: all.into_iter().map(str::to_owned).collect(),
        scopes: cfg.scopes.clone(),
        zone_id: stored.as_ref().map(|s| s.zone_id.clone()),
        claim: match (&stored, &*claim) {
            (None, Some((code, who))) => Some(Claim {
                code: code.clone(),
                name: who.as_ref().map(|w| w.1.clone()),
            }),
            _ => None,
        },
    };
    if let Err(e) = send(&mut ws, &hello).await {
        return End::Retry(e);
    }
    // ---- handshake
    let mut arena_after = None;
    let mut arena_changes = false;
    let ready = timeout(HANDSHAKE, async {
        loop {
            match next_frame(&mut ws).await? {
                Frame::Challenge { nonce } => {
                    let Some(s) = &stored else {
                        return Err("the site sent a challenge to a claim".to_owned());
                    };
                    let Some(secret) = proto::unhex32(&s.secret) else {
                        return Err("the stored secret is damaged".to_owned());
                    };
                    let proof = proto::auth_proof(&secret, &s.zone_id, &nonce);
                    send(&mut ws, &Frame::Auth { proof }).await?;
                }
                Frame::Ready {
                    zone_id,
                    arena_after,
                    arena_changes,
                } if stored.as_ref().is_some_and(|s| s.zone_id == zone_id) => {
                    return Ok(Err((arena_after, arena_changes == Some(true))));
                }
                Frame::Welcome {
                    zone_id,
                    secret,
                    binding,
                } if stored.is_none() => return Ok(Ok((zone_id, secret, binding))),
                Frame::Revoked => return Err("revoked".to_owned()),
                Frame::Error { error } => return Err(format!("site:{}", error.code)),
                _ => return Err("unexpected frame in the handshake".to_owned()),
            }
        }
    })
    .await
    .unwrap_or_else(|_| Err("the handshake timed out".to_owned()));
    match ready {
        Err(e) if e == "revoked" => {
            tracing::error!(target: "zonelink", "THE SITE REVOKED THIS ZONE'S LINK: the link is forgotten and the zone will not dial again");
            forget(cfg, shared);
            set_status(shared, Status::Revoked);
            return End::Unlinked;
        }
        Err(e) if e.starts_with("site:") => {
            let code = &e[5..];
            if let Some((_, who)) = claim.take() {
                let text = match code {
                    "unknown_code" => "The site doesn't know that code.",
                    "expired_code" => "That code was used or has expired; get a new one.",
                    _ => "The site refused to link the zone.",
                };
                if let Some(who) = who {
                    super::tell_later(handle, who, text.into());
                }
                tracing::warn!(target: "zonelink", code, "claim refused");
                return End::Unlinked;
            }
            if code == "unauthorized" {
                // the site no longer knows this zone or its secret: the spec
                // treats this like revoked (spec zone-link, "Handshake")
                tracing::error!(target: "zonelink", "THE SITE REJECTED THIS ZONE'S PROOF (unauthorized): the link is forgotten and the zone will not dial again; link it anew with a code from the site");
                forget(cfg, shared);
                set_status(shared, Status::Revoked);
                return End::Unlinked;
            }
            return End::Retry(format!("the site refused the connection ({code})"));
        }
        Err(e) => return End::Retry(e),
        Ok(Ok((zone_id, secret, binding))) => {
            let who = claim.take().and_then(|c| c.1);
            let mut st = Stored {
                site: cfg.site.clone(),
                zone_id: zone_id.clone(),
                secret,
                bindings: Default::default(),
            };
            if let (Some(b), Some(w)) = (&binding, &who) {
                st.bindings.insert(b.clone(), w.1.clone());
            }
            {
                let mut s = lock(shared);
                if let Err(e) = cfg.state.save(&st) {
                    tracing::error!(target: "zonelink", "can't save the link: {e}");
                    return End::Retry(format!("can't save the link: {e}"));
                }
                s.stored = Some(st);
            }
            tracing::info!(target: "zonelink", zone_id, by = ?who.as_ref().map(|w| &w.1), "zone linked");
            if let Some(w) = who {
                super::tell_later(
                    handle,
                    w,
                    "The zone is linked, and so are you. Open My zones on the site.".into(),
                );
            }
        }
        Ok(Err((after, changes))) => {
            arena_after = after;
            arena_changes = changes;
        }
    }
    set_status(shared, Status::Ready);
    *ready_at = Some(Instant::now());
    tracing::info!(target: "zonelink", "link ready");

    // ---- requests
    let in_flight = Arc::new(AtomicUsize::new(0));
    // staff's arena ops have slots of their own, so owners' slow fetches
    // can't make staff wait or be refused as busy
    let staff_flight = Arc::new(AtomicUsize::new(0));
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Frame>();
    // the arena log: caught up after `arena_after`, then each event as it
    // is appended, on the same channel as the res frames (spec: ordering)
    let _events = Subscription::start(handle, &out_tx, arena_after, arena_changes);
    let mut pending_binds: std::collections::HashMap<String, (PlayerId, String)> =
        Default::default();
    let mut next_ref = 0u64;
    let mut ping = tokio::time::interval(PING);
    ping.tick().await;
    let mut last_heard = Instant::now();
    loop {
        tokio::select! {
            msg = timeout(IDLE.saturating_sub(last_heard.elapsed()), ws.next()) => {
                let msg = match msg {
                    Err(_) => return End::Retry("the site went quiet".into()),
                    Ok(None) | Ok(Some(Ok(Message::Close(_)))) => return End::Retry("the site closed the connection".into()),
                    Ok(Some(Err(e))) => return End::Retry(e.to_string()),
                    Ok(Some(Ok(m))) => m,
                };
                last_heard = Instant::now();
                let text = match msg {
                    Message::Text(t) => t,
                    Message::Binary(_) => return End::Retry("the site sent a binary frame".into()),
                    _ => continue,
                };
                let frame = match proto::parse_frame(text.as_str(), proto::MAX_FRAME) {
                    Ok(f) => f,
                    Err(proto::FrameError::UnknownType) => continue,
                    Err(e) => return End::Retry(format!("bad frame from the site ({})", e.code())),
                };
                match frame {
                    Frame::Req { id, op, binding, args } => {
                        let slots = if super::arenas::STAFF_OPS.contains(&op.as_str()) {
                            &staff_flight
                        } else {
                            &in_flight
                        };
                        dispatch(handle, shared, cfg, slots, &out_tx, id, op, binding, args);
                    }
                    Frame::Bound { reference, binding } => {
                        if let Some(who) = pending_binds.remove(&reference) {
                            let saved = {
                                let mut s = lock(shared);
                                match s.stored.as_mut() {
                                    Some(st) => {
                                        st.bindings.insert(binding.clone(), who.1.clone());
                                        cfg.state.save(st).map_err(|e| e.to_string())
                                    }
                                    None => Err("not linked".into()),
                                }
                            };
                            match saved {
                                Ok(()) => {
                                    tracing::info!(target: "zonelink", name = %who.1, binding, "player bound");
                                    super::tell_later(handle, who, "You're linked. Open My zones on the site.".into());
                                }
                                Err(e) => {
                                    tracing::error!(target: "zonelink", "can't save a binding: {e}");
                                    super::tell_later(handle, who, "The zone couldn't save your link; tell its operators.".into());
                                }
                            }
                        }
                    }
                    Frame::BindFailed { reference, error } => {
                        if let Some(who) = pending_binds.remove(&reference) {
                            let text = match error.code.as_str() {
                                "expired_code" => "That code was used or has expired; get a new one.",
                                _ => "The site doesn't know that code.",
                            };
                            super::tell_later(handle, who, text.into());
                        }
                    }
                    Frame::Revoked => {
                        tracing::error!(target: "zonelink", "THE SITE REVOKED THIS ZONE'S LINK: the link is forgotten and the zone will not dial again");
                        forget(cfg, shared);
                        set_status(shared, Status::Revoked);
                        return End::Unlinked;
                    }
                    _ => return End::Retry("unexpected frame from the site".into()),
                }
            }
            out = out_rx.recv() => {
                if let Some(f) = out
                    && let Err(e) = send(&mut ws, &f).await
                {
                    return End::Retry(e);
                }
            }
            c = ctl.recv() => match c {
                None | Some(Ctl::Shutdown) => {
                    let _ = ws.close(None).await;
                    return End::Shutdown;
                }
                Some(Ctl::Bind { code, who }) => {
                    next_ref += 1;
                    let reference = format!("r{next_ref}");
                    let f = Frame::Bind { reference: reference.clone(), code, name: who.1.clone() };
                    pending_binds.insert(reference, who);
                    if let Err(e) = send(&mut ws, &f).await {
                        return End::Retry(e);
                    }
                }
                Some(Ctl::Unbind(ids)) => {
                    for binding in ids {
                        if let Err(e) = send(&mut ws, &Frame::Unbind { binding }).await {
                            return End::Retry(e);
                        }
                    }
                }
                Some(Ctl::Unlink) => {
                    let _ = send(&mut ws, &Frame::Unlink).await;
                    let _ = ws.close(None).await;
                    forget(cfg, shared);
                    return End::Unlinked;
                }
                Some(Ctl::Claim { who, .. }) => {
                    if let Some(who) = who {
                        super::tell_later(handle, who, "The zone is already linked.".into());
                    }
                }
            },
            _ = ping.tick() => {
                if let Err(e) = ws.send(Message::Ping(Vec::new().into())).await {
                    return End::Retry(e.to_string());
                }
            }
        }
    }
}

/// This connection's place among those that get the arena log; ends with it.
struct Subscription {
    handle: ZoneHandle,
    id: Arc<Mutex<Option<u64>>>,
}

impl Subscription {
    fn start(
        handle: &ZoneHandle,
        out: &mpsc::UnboundedSender<Frame>,
        after: Option<u64>,
        changes: bool,
    ) -> Self {
        let id: Arc<Mutex<Option<u64>>> = Arc::default();
        let (slot, tx) = (id.clone(), out.clone());
        handle.run(move |z| {
            *slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                crate::modules::arenaown::subscribe(z, tx, after, changes);
        });
        Self {
            handle: handle.clone(),
            id,
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let id = self.id.clone();
        self.handle.run(move |z| {
            if let Some(id) = id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                crate::modules::arenaown::unsubscribe(z, id);
            }
        });
    }
}

/// An owner write or `arena_content` from the link: its checks and its
/// turn on the game thread, its fetch, file checks and staging off it, so a
/// slow fetch holds up nothing else.
struct OwnerWrite {
    handle: ZoneHandle,
    bindings: BTreeMap<String, String>,
    scopes: Vec<String>,
    in_flight: usize,
    id: String,
    op: String,
    binding: String,
    args: serde_json::Map<String, serde_json::Value>,
}

impl OwnerWrite {
    /// Runs it, sending the `res` on `out`: from the game thread when the
    /// write took its turn there, so its events, published right after,
    /// follow it.
    async fn run(self, out: mpsc::UnboundedSender<Frame>, flight: Arc<AtomicUsize>) {
        let done = |res: Frame| {
            flight.fetch_sub(1, Ordering::SeqCst);
            let _ = out.send(res);
        };
        use super::writes::{self, Begun};
        let gone = |id: &str| Frame::Res {
            id: id.to_owned(),
            ok: None,
            error: Some(ErrorObj::new("internal", "The zone is shutting down.")),
        };
        let Self {
            handle,
            bindings,
            scopes,
            in_flight,
            id,
            op,
            binding,
            args,
        } = self;
        let name = bindings.get(&binding).cloned();
        let arena = args.get("name").and_then(|v| v.as_str()).map(str::to_owned);
        let op_logged = op.clone();
        let log = move |res: &Frame| {
            let op = &op_logged;
            let outcome = match res {
                Frame::Res { error: Some(e), .. } => e.code.clone(),
                _ => "ok".into(),
            };
            tracing::info!(target: "zonelink", op, name = ?name, arena = ?arena, outcome, "request");
        };
        let b = bindings.clone();
        let rid = id.clone();
        let Some((begun, dir, fetcher)) = on_game(&handle, move |z| {
            let (begun, dir) = crate::modules::arenaown::begin_write(
                z, &b, &scopes, in_flight, &rid, &op, &binding, &args,
            );
            let fetcher = z.res.get::<serve::FetchWith>().map_or_else(
                || Arc::new(super::fetch::Https) as Arc<dyn Fetch>,
                |f| f.0.clone(),
            );
            (begun, dir, fetcher)
        })
        .await
        else {
            return done(gone(&id));
        };
        let plan = match begun {
            Begun::Done(res) => {
                log(&res);
                return done(res);
            }
            Begun::Go(plan) => plan,
        };
        // the fetch and the file's checks, off the game thread
        let (fetched, staged) = match plan.fetch.clone() {
            None => (Ok(None), None),
            Some((need, check)) => {
                let limits = super::fetch::Limits {
                    max_bytes: need.limit as usize,
                    timeout: std::time::Duration::from_secs(writes::FETCH_SECONDS),
                };
                let got = if super::features::allowed(&need.url, &need.sources) {
                    fetcher
                        .fetch_limited(need.url.clone(), need.sources.clone(), limits)
                        .await
                        .map_err(|e| ErrorObj::new(e.code, e.message))
                } else {
                    Err(ErrorObj::new(
                        "source_denied",
                        "That url is not from a source this zone fetches from.",
                    ))
                };
                let checked = tokio::task::spawn_blocking(move || {
                    let fetched = match got {
                        Ok(bytes) => writes::check_fetched(
                            &need,
                            check,
                            Ok(bytes),
                            crate::modules::pack_archive::ANY,
                            crate::modules::pack_archive::ANY,
                        ),
                        Err(e) => Err(e),
                    };
                    // write the checked file to a staging file, still off the game thread
                    let staged = match (&fetched, &dir) {
                        (Ok(Some(c)), Some(d)) => {
                            crate::modules::arenaown::owner::stage(d, &c.data)
                                .map(Some)
                                .map_err(|e| e.to_string())
                        }
                        _ => Ok(None),
                    };
                    match staged {
                        Ok(s) => (fetched, s),
                        Err(e) => (
                            Err(ErrorObj::new(
                                "internal",
                                format!("The file couldn't be written: {e}"),
                            )),
                            None,
                        ),
                    }
                })
                .await;
                match checked {
                    Ok(c) => c,
                    Err(_) => (
                        Err(ErrorObj::new(
                            "internal",
                            "The file's checks failed to run.",
                        )),
                        None,
                    ),
                }
            }
        };
        let (finished, finished_rx) = tokio::sync::oneshot::channel::<()>();
        let (out2, flight2) = (out.clone(), flight.clone());
        let ran = handle.run(move |z| {
            let (res, events) =
                crate::modules::arenaown::finish_write(z, &bindings, &plan, fetched, staged);
            log(&res);
            // the res first, then its events (spec: ordering)
            flight2.fetch_sub(1, Ordering::SeqCst);
            let _ = out2.send(res);
            crate::modules::arenaown::publish(z, &events);
            let _ = finished.send(());
        });
        if !ran || finished_rx.await.is_err() {
            // the zone stopped before the write's turn
            done(gone(&id));
        }
    }
}

async fn on_game<T: Send + 'static>(
    handle: &ZoneHandle,
    f: impl FnOnce(&mut crate::zone::Zone) -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    if !handle.run(move |z| {
        let _ = tx.send(f(z));
    }) {
        return None;
    }
    rx.await.ok()
}

/// Answers one request on the game thread; the `res` comes back on `out`.
#[allow(clippy::too_many_arguments)]
fn dispatch(
    handle: &ZoneHandle,
    shared: &Arc<Mutex<Shared>>,
    cfg: &LinkConfig,
    in_flight: &Arc<AtomicUsize>,
    out: &mpsc::UnboundedSender<Frame>,
    id: String,
    op: String,
    binding: String,
    args: serde_json::Map<String, serde_json::Value>,
) {
    let busy = in_flight.fetch_add(1, Ordering::SeqCst);
    let bindings = super::bindings(shared);
    if super::features::OPS.contains(&op.as_str())
        || super::writes::FEATURE_OPS.contains(&op.as_str())
    {
        let link = Link {
            game: Arc::new(handle.clone()),
            scopes: cfg.scopes.clone(),
            bindings,
            changing: lock(shared).changing.clone(),
        };
        let (flight, tx) = (in_flight.clone(), out.clone());
        let emit: serve::Emit = Arc::new(move |f| {
            let _ = tx.send(f);
        });
        let req = Req {
            id,
            op,
            binding,
            args,
            in_flight: busy,
        };
        serve::spawn(link, req, emit, move || {
            flight.fetch_sub(1, Ordering::SeqCst);
        });
        return;
    }
    let scopes = cfg.scopes.clone();
    let flight = in_flight.clone();
    let tx = out.clone();
    let rid = id.clone();
    if super::writes::OPS.contains(&op.as_str()) {
        let w = OwnerWrite {
            handle: handle.clone(),
            bindings,
            scopes,
            in_flight: busy,
            id,
            op,
            binding,
            args,
        };
        tokio::spawn(w.run(tx, flight));
        return;
    }
    if super::arenas::OPS.contains(&op.as_str()) || super::botops::OPS.contains(&op.as_str()) {
        let ran = handle.run(move |z| {
            let (res, events) = if super::botops::OPS.contains(&op.as_str()) {
                crate::modules::bots::link_answer(
                    z, &bindings, &scopes, busy, &id, &op, &binding, &args,
                )
            } else {
                crate::modules::arenaown::answer(
                    z, &bindings, &scopes, busy, &id, &op, &binding, &args,
                )
            };
            let outcome = match &res {
                Frame::Res { error: Some(e), .. } => e.code.clone(),
                _ => "ok".into(),
            };
            let name = bindings.get(&binding).cloned();
            let arena = args.get("name").and_then(|v| v.as_str()).map(str::to_owned);
            tracing::info!(target: "zonelink", op, name = ?name, arena = ?arena, outcome, "request");
            flight.fetch_sub(1, Ordering::SeqCst);
            // the res, then its events (spec: ordering)
            let _ = tx.send(res);
            crate::modules::arenaown::publish(z, &events);
        });
        if !ran {
            in_flight.fetch_sub(1, Ordering::SeqCst);
            let _ = out.send(Frame::Res {
                id: rid,
                ok: None,
                error: Some(ErrorObj::new("internal", "The zone is shutting down.")),
            });
        }
        return;
    }
    let ran = handle.run(move |z| {
        let name = bindings.get(&binding).cloned();
        let arena = ops::arena_arg(&args);
        let mut view = LiveZone {
            zone: z,
            bindings: &bindings,
        };
        let res = ops::answer(
            &mut view,
            &software(),
            &scopes,
            busy,
            &id,
            &op,
            &binding,
            &args,
        );
        let outcome = match &res {
            Frame::Res { error: Some(e), .. } => e.code.clone(),
            _ => "ok".into(),
        };
        tracing::info!(target: "zonelink", op, name = ?name, arena = ?arena, outcome, "request");
        flight.fetch_sub(1, Ordering::SeqCst);
        let _ = tx.send(res);
    });
    if !ran {
        in_flight.fetch_sub(1, Ordering::SeqCst);
        let _ = out.send(Frame::Res {
            id: rid,
            ok: None,
            error: Some(ErrorObj::new("internal", "The zone is shutting down.")),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wss_never_gets_a_plain_connector() {
        assert!(matches!(
            connector_for(Some("wss")),
            Ok(tokio_tungstenite::Connector::Rustls(_))
        ));
        assert!(matches!(
            connector_for(Some("ws")),
            Ok(tokio_tungstenite::Connector::Plain)
        ));
        assert!(connector_for(Some("http")).is_err());
        assert!(connector_for(None).is_err());
    }

    #[test]
    fn urls() {
        assert!(check_url("wss://site.example/link/v1").is_ok());
        assert!(check_url("ws://127.0.0.1:9000/link/v1").is_ok());
        assert!(check_url("ws://[::1]:9000/link/v1").is_ok());
        assert!(check_url("ws://localhost/link/v1").is_ok());
        assert!(
            check_url("ws://site.example/link/v1").is_err(),
            "plain ws to a remote host"
        );
        assert!(check_url("ws://10.0.0.1/link/v1").is_err());
        assert!(check_url("https://site.example/link/v1").is_err());
        assert!(check_url("not a url").is_err());
    }

    /// A `wss` dial to something that isn't a TLS server: the first bytes it
    /// sends are a TLS record, never the HTTP upgrade in clear, and the dial
    /// fails (the same path a bad certificate or host name takes).
    #[test]
    fn wss_sends_nothing_in_clear() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let port = l.local_addr().expect("addr").port();
            let peer = tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let (mut s, _) = l.accept().await.expect("accept");
                let mut first = [0u8; 5];
                s.read_exact(&mut first).await.expect("read");
                // answer like a plain HTTP server, which no TLS client accepts
                let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
                first
            });
            let r = dial(&format!("wss://localhost:{port}/link/v1")).await;
            assert!(r.is_err(), "a TLS dial to a plain server must fail");
            let first = peer.await.expect("peer");
            assert_eq!(first[0], 0x16, "a TLS handshake record, not {first:?}");
            assert_ne!(&first[..3], b"GET");
        });
    }

    #[test]
    fn plain_ws_to_a_remote_host_is_refused_before_dialling() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let r = rt.block_on(dial("ws://192.0.2.1:9/link/v1"));
        assert!(r.is_err_and(|e| e.contains("wss://")));
    }
}
