//! The connection to the site: dials out, proves the link, keeps it open and
//! hands requests to the game thread.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use super::live::LiveZone;
use super::proto::{self, Claim, ErrorObj, Frame, Software};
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

// rustls marks the ring provider deprecated because it has no post-quantum
// key exchange; the alternative provider needs cmake and a C toolchain to
// build, which the server's build doesn't otherwise need.
#[allow(deprecated)]
fn tls() -> tokio_tungstenite::Connector {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    match rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    {
        Ok(b) => tokio_tungstenite::Connector::Rustls(Arc::new(
            b.with_root_certificates(roots).with_no_client_auth(),
        )),
        Err(e) => {
            tracing::error!(target: "zonelink", "TLS setup failed: {e}");
            tokio_tungstenite::Connector::Plain
        }
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn dial(url: &str) -> Result<Ws, String> {
    let mut req = url.into_client_request().map_err(|e| e.to_string())?;
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static(proto::SUBPROTOCOL),
    );
    let connector = if req.uri().scheme_str() == Some("wss") {
        tls()
    } else {
        tokio_tungstenite::Connector::Plain
    };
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
        let started = Instant::now();
        let end = match dial(&cfg.site).await {
            Ok(ws) => session(ws, &cfg, &shared, &handle, &mut ctl, &mut claim).await,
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
                if started.elapsed() >= Duration::from_secs(60) {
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
) -> End {
    let stored = lock(shared).stored.clone();
    let hello = Frame::Hello {
        protocol: proto::PROTOCOL,
        software: software(),
        ops: ops::OPS.iter().map(|s| (*s).to_owned()).collect(),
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
                Frame::Ready { zone_id }
                    if stored.as_ref().is_some_and(|s| s.zone_id == zone_id) =>
                {
                    return Ok(None);
                }
                Frame::Welcome {
                    zone_id,
                    secret,
                    binding,
                } if stored.is_none() => return Ok(Some((zone_id, secret, binding))),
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
            tracing::warn!(target: "zonelink", "the site revoked this zone's link");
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
                // the site no longer knows this zone: same as revoked
                tracing::warn!(target: "zonelink", "the site doesn't accept this zone's proof; unlinking");
                forget(cfg, shared);
                set_status(shared, Status::Revoked);
                return End::Unlinked;
            }
            return End::Retry(format!("the site refused the connection ({code})"));
        }
        Err(e) => return End::Retry(e),
        Ok(Some((zone_id, secret, binding))) => {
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
        Ok(None) => {}
    }
    set_status(shared, Status::Ready);
    tracing::info!(target: "zonelink", "link ready");

    // ---- requests
    let in_flight = Arc::new(AtomicUsize::new(0));
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Frame>();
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
                        dispatch(handle, shared, cfg, &in_flight, &out_tx, id, op, binding, args);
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
                        tracing::warn!(target: "zonelink", "the site revoked this zone's link");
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
    let scopes = cfg.scopes.clone();
    let flight = in_flight.clone();
    let tx = out.clone();
    let rid = id.clone();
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
