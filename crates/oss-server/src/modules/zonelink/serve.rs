//! Answering a feature operation: checks on the game thread, the bundle
//! fetched off it, the work done by the features store, `progress` frames
//! for each stage of an install or update, then the `res`.
//!
//! The same code runs under the live link ([`super::conn`]) and the
//! conformance vectors: the game thread is a [`Game`], the network a
//! [`Fetch`], and both are given.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

use super::features::{self as lf, Arrival, Fetching, InstallArgs, Request};
use super::fetch::{Fetch, FetchError, Https};
use super::live::LiveZone;
use super::proto::{ErrorObj, Frame};
use crate::modules::features::ops::{
    self as fops, Bundle, Configure, Install, OpError, Remove, Update, Who,
};
use crate::zone::Zone;

/// Work for the game thread.
pub type Job = Box<dyn FnOnce(&mut Zone) + Send>;

/// Runs work on the game thread.
pub trait Game: Send + Sync {
    /// Queues `job`; false if the zone is gone.
    fn run(&self, job: Job) -> bool;
}

impl Game for crate::runtime::ZoneHandle {
    fn run(&self, job: Job) -> bool {
        crate::runtime::ZoneHandle::run(self, job)
    }
}

/// Where frames go, in order.
pub type Emit = Arc<dyn Fn(Frame) + Send + Sync>;

/// The fetcher, as a zone resource; absent means [`Https`].
pub struct FetchWith(pub Arc<dyn Fetch>);

/// What a feature's module wrote, by arena.
pub trait ModuleLogs: Send + Sync {
    /// The lines `module` wrote in `arenas`, oldest first.
    fn lines(&self, zone: &Zone, module: &str, arenas: &[String]) -> Vec<(String, LogLine)>;
}

/// One line of a module's log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    /// `info`, `warn` or `error`.
    pub level: &'static str,
    pub text: String,
}

/// The zone's [`ModuleLogs`], as a zone resource; absent means the Lua
/// host's.
pub struct LogSource(pub Arc<dyn ModuleLogs>);

/// The Lua host's module logs. The host keeps a log per arena with no
/// order between arenas, so lines come arena by arena, in name order.
pub struct HostLogs;

impl ModuleLogs for HostLogs {
    fn lines(&self, zone: &Zone, module: &str, arenas: &[String]) -> Vec<(String, LogLine)> {
        use crate::lua::host::{LogLevel, module_log};
        let mut names: Vec<&String> = arenas.iter().collect();
        names.sort();
        let mut out = Vec::new();
        for name in names {
            let Some(arena) = zone.arenas.find(name) else {
                continue;
            };
            for l in module_log(zone, arena, module) {
                let level = match l.level {
                    LogLevel::Info => "info",
                    LogLevel::Warn => "warn",
                    LogLevel::Error => "error",
                };
                out.push((
                    name.clone(),
                    LogLine {
                        level,
                        text: l.text,
                    },
                ));
            }
        }
        out
    }
}

/// Most lines `feature_log` gives.
pub const MAX_LOG: usize = 200;

/// The link's side of a request.
pub struct Link {
    pub game: Arc<dyn Game>,
    pub scopes: Vec<String>,
    /// Binding id → player name, when the request came.
    pub bindings: BTreeMap<String, String>,
    /// Whether an op that changes features is in progress in the zone.
    pub changing: Arc<AtomicBool>,
}

/// A request, as it came.
pub struct Req {
    pub id: String,
    pub op: String,
    pub binding: String,
    pub args: Map<String, Value>,
    /// Requests in progress on the connection before this one.
    pub in_flight: usize,
}

type Answer = Result<Map<String, Value>, ErrorObj>;

/// Clears the `changing` flag when dropped, if this request set it.
struct Changing(Arc<AtomicBool>, bool);

impl Drop for Changing {
    fn drop(&mut self) {
        if self.1 {
            self.0.store(false, Ordering::SeqCst);
        }
    }
}

enum First {
    Done(Answer),
    Later(oneshot::Receiver<Answer>),
    Fetch(Box<ToFetch>),
}

struct ToFetch {
    who: Who,
    req: Request,
    fetching: Fetching,
    sources: Vec<String>,
    fetcher: Arc<dyn Fetch>,
    /// The installed version, for an update.
    from: Option<String>,
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

async fn on_game<T: Send + 'static>(
    game: &dyn Game,
    f: impl FnOnce(&mut Zone) -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = oneshot::channel();
    if !game.run(Box::new(move |z| {
        let _ = tx.send(f(z));
    })) {
        return None;
    }
    rx.await.ok()
}

fn gone() -> ErrorObj {
    ErrorObj::new("internal", "The zone is shutting down.")
}

/// A feature as `list_features` shows it, with its status now.
fn entry_of(z: &Zone, id: &str) -> Value {
    fops::list(z)
        .ok()
        .and_then(|l| {
            l.features
                .iter()
                .find(|(r, _)| r.id == id)
                .map(|(r, s)| lf::entry(r, s))
        })
        .unwrap_or(Value::Null)
}

fn install_of(a: &InstallArgs, bytes: Vec<u8>) -> Install {
    Install {
        id: a.id.clone(),
        version: a.version.clone(),
        bundle: Bundle {
            bytes,
            sha256: a.fetch.sha256.clone(),
            signature: a.fetch.signature.clone(),
        },
        scope: a.scope.clone(),
        settings: a.settings.clone(),
        pack_required: a.pack_required,
    }
}

/// Runs [`serve`] on its own task and calls `release` when it has ended,
/// however it ends: if the task panics or is cancelled, the request still
/// gets a `res` (`internal`), so the site never waits on it and its
/// in-flight slot is never lost.
pub fn spawn(link: Link, req: Req, emit: Emit, release: impl FnOnce() + Send + 'static) {
    struct Release<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for Release<F> {
        fn drop(&mut self) {
            if let Some(f) = self.0.take() {
                f();
            }
        }
    }
    let id = req.id.clone();
    let inner = tokio::spawn(serve(link, req, emit.clone()));
    tokio::spawn(async move {
        let _release = Release(Some(release));
        if let Err(e) = inner.await {
            tracing::error!(target: "zonelink", id, "a feature op ended without an answer: {e}");
            emit(Frame::Res {
                id,
                ok: None,
                error: Some(ErrorObj::new(
                    "internal",
                    "The zone failed while answering; nothing more is known.",
                )),
            });
        }
    });
}

/// Answers one feature op: every frame goes to `emit`, the `res` last.
pub async fn serve(link: Link, req: Req, emit: Emit) {
    let Req {
        id,
        op,
        binding,
        args,
        in_flight,
    } = req;
    let started = std::time::Instant::now();
    let (answer, name) = answer(&link, &id, &op, &binding, &args, in_flight, &emit).await;
    let outcome = match &answer {
        Ok(_) => "ok".to_owned(),
        Err(e) => e.code.clone(),
    };
    tracing::info!(target: "zonelink", op, name = ?name, outcome, ms = started.elapsed().as_millis() as u64, "request");
    let (ok, error) = match answer {
        Ok(m) => (Some(m), None),
        Err(e) => (None, Some(e)),
    };
    emit(Frame::Res { id, ok, error });
}

async fn answer(
    link: &Link,
    id: &str,
    op: &str,
    binding: &str,
    args: &Map<String, Value>,
    in_flight: usize,
    emit: &Emit,
) -> (Answer, Option<String>) {
    let name = link.bindings.get(binding).cloned();
    let first = {
        let (bindings, scopes, changing) = (
            link.bindings.clone(),
            link.scopes.clone(),
            link.changing.clone(),
        );
        let (op, binding, args) = (op.to_owned(), binding.to_owned(), args.clone());
        on_game(&*link.game, move |z| {
            first(
                z, &bindings, &scopes, &changing, in_flight, &op, &binding, &args,
            )
        })
        .await
    };
    let Some((first, claimed)) = first else {
        return (Err(gone()), name);
    };
    // dropped after the work, before the res is sent
    let guard = Changing(link.changing.clone(), claimed);
    let answer = match first {
        First::Done(a) => a,
        First::Later(rx) => rx.await.unwrap_or_else(|_| Err(gone())),
        First::Fetch(f) => fetch_then(link, id, op, args, *f, emit).await,
    };
    drop(guard);
    (answer, name)
}

/// The checks and the ops that need no fetch, on the game thread. Gives
/// what to do next and whether this request set `changing`.
#[allow(clippy::too_many_arguments)]
fn first(
    z: &mut Zone,
    bindings: &BTreeMap<String, String>,
    scopes: &[String],
    changing: &AtomicBool,
    in_flight: usize,
    op: &str,
    binding: &str,
    args: &Map<String, Value>,
) -> (First, bool) {
    let at = Arrival {
        scopes,
        in_flight,
        changing: changing.load(Ordering::SeqCst),
    };
    let authorized = {
        let mut view = LiveZone { zone: z, bindings };
        lf::authorize(&mut view, &at, op, binding, args)
    };
    let (player, req) = match authorized {
        Ok(v) => v,
        Err(e) => return (First::Done(Err(e)), false),
    };
    let claimed = lf::changes(op, args);
    if claimed {
        changing.store(true, Ordering::SeqCst);
    }
    let who = Who {
        binding: Some(binding.to_owned()),
        player: Some(player),
    };
    let err = |e: &OpError| lf::error(op, args, e);
    let refuse = |code: &str, msg: &str| lf::refusal(op, args, code, msg);
    let next = match req {
        Request::List => First::Done(match fops::list(z) {
            Ok(l) => Ok(obj(json!({
                "features": l.features.iter().map(|(r, s)| lf::entry(r, s)).collect::<Vec<_>>(),
                "blocked": l.blocked,
            }))),
            Err(e) => Err(err(&e)),
        }),
        Request::Log { id, arena } => First::Done(log(z, &id, arena, &refuse, &err)),
        Request::Configure {
            id,
            target,
            settings,
            preview,
        } => {
            let (tx, rx) = oneshot::channel();
            let (op, args) = (op.to_owned(), args.clone());
            let fid = id.clone();
            fops::configure(
                z,
                who,
                Configure {
                    id,
                    target,
                    settings,
                    preview,
                },
                Box::new(move |z, r| {
                    let a = match r {
                        Ok((changes, _)) => {
                            let mut m = obj(json!({"changes": lf::changes_json(&changes)}));
                            if !preview {
                                m.insert("feature".into(), entry_of(z, &fid));
                            }
                            Ok(m)
                        }
                        Err(e) => Err(lf::error(&op, &args, &e)),
                    };
                    let _ = tx.send(a);
                }),
            );
            First::Later(rx)
        }
        Request::Remove {
            id,
            delete_data,
            confirm,
        } => {
            let (tx, rx) = oneshot::channel();
            let (op, args) = (op.to_owned(), args.clone());
            let fid = id.clone();
            fops::remove(
                z,
                who,
                Remove {
                    id,
                    delete_data,
                    confirm,
                },
                Box::new(move |_, r| {
                    let a = match r {
                        Ok(deleted) => Ok(obj(json!({"removed": fid, "data_deleted": deleted}))),
                        Err(e) => Err(lf::error(&op, &args, &e)),
                    };
                    let _ = tx.send(a);
                }),
            );
            First::Later(rx)
        }
        Request::Check(ref a) | Request::Install(ref a) => {
            let changes = matches!(req, Request::Install(_));
            match fops::admit_install(z, &install_of(a, Vec::new()), changes) {
                Err(e) => First::Done(Err(err(&e))),
                Ok(()) => {
                    let fetching = a.fetch.clone();
                    First::Fetch(Box::new(to_fetch(z, who, req, fetching, None)))
                }
            }
        }
        Request::Update {
            ref id,
            ref version,
            ref fetch,
            ref settings,
        } => {
            let probe = Update {
                id: id.clone(),
                version: version.clone(),
                bundle: Bundle {
                    bytes: Vec::new(),
                    sha256: fetch.sha256.clone(),
                    signature: fetch.signature.clone(),
                },
                settings: settings.clone(),
            };
            match fops::admit_update(z, &probe) {
                Err(e) => First::Done(Err(err(&e))),
                Ok(from) => {
                    let fetching = fetch.clone();
                    First::Fetch(Box::new(to_fetch(z, who, req, fetching, Some(from))))
                }
            }
        }
    };
    // a request that ends here gives `changing` back at once
    let held = claimed && !matches!(next, First::Done(_));
    if claimed && !held {
        changing.store(false, Ordering::SeqCst);
    }
    (next, held)
}

fn to_fetch(z: &Zone, who: Who, req: Request, fetching: Fetching, from: Option<String>) -> ToFetch {
    let (sources, _) = lf::sources(z.cfg.global().get("Features", "Sources"));
    let fetcher = z
        .res
        .get::<FetchWith>()
        .map_or_else(|| Arc::new(Https) as Arc<dyn Fetch>, |f| f.0.clone());
    ToFetch {
        who,
        req,
        fetching,
        sources,
        fetcher,
        from,
    }
}

fn log(
    z: &Zone,
    id: &str,
    arena: Option<String>,
    refuse: &dyn Fn(&str, &str) -> ErrorObj,
    err: &dyn Fn(&OpError) -> ErrorObj,
) -> Answer {
    let listing = fops::list(z).map_err(|e| err(&e))?;
    let Some((r, _)) = listing.features.iter().find(|(r, _)| r.id == id) else {
        return Err(refuse("not_installed", &format!("{id} is not installed.")));
    };
    let arenas: Vec<String> = match arena {
        Some(a) if r.scope == "arena" && !r.arenas.contains(&a) => {
            return Err(refuse("not_placed", &format!("{id} does not run in {a}.")));
        }
        Some(a) => vec![a],
        None if r.scope == "arena" => r.arenas.clone(),
        None => z.arenas.iter().map(|a| a.name.clone()).collect(),
    };
    let lines = match &r.module {
        None => Vec::new(),
        Some(m) => {
            let src = z.res.get::<LogSource>().map_or_else(
                || Arc::new(HostLogs) as Arc<dyn ModuleLogs>,
                |s| s.0.clone(),
            );
            src.lines(z, m, &arenas)
        }
    };
    let skip = lines.len().saturating_sub(MAX_LOG);
    let lines: Vec<Value> = lines
        .into_iter()
        .skip(skip)
        .map(|(arena, l)| {
            let text: String = l.text.chars().take(crate::lua::host::LOG_TEXT).collect();
            json!({"arena": arena, "level": l.level, "text": text})
        })
        .collect();
    Ok(obj(json!({ "lines": lines })))
}

/// `fetching` and the stages after it.
async fn fetch_then(
    link: &Link,
    id: &str,
    op: &str,
    args: &Map<String, Value>,
    f: ToFetch,
    emit: &Emit,
) -> Answer {
    let check = matches!(f.req, Request::Check(_));
    if !check {
        emit(Frame::Progress {
            id: id.to_owned(),
            stage: "fetching".into(),
        });
    }
    let fetched = f
        .fetcher
        .fetch(f.fetching.url.clone(), f.sources.clone())
        .await;
    let bytes = match fetched {
        Ok(b) => b,
        Err(FetchError { code, message }) => {
            let mut e = lf::refusal(op, args, code, &message);
            e.extra.insert("stage".into(), "fetching".into());
            if check {
                return Ok(obj(json!({"installable": false, "problem": e})));
            }
            let (who, op2, fid) = (f.who.clone(), op.to_owned(), req_id(&f.req));
            let (to, sha, from) = (
                req_version(&f.req),
                f.fetching.sha256.clone(),
                f.from.clone(),
            );
            on_game(&*link.game, move |z| {
                fops::audit_fetch_failure(z, &who, &op2, &fid, from.as_deref(), &to, &sha, code);
            })
            .await;
            return Err(e);
        }
    };
    let (tx, rx) = oneshot::channel::<Answer>();
    let hook: fops::StageHook = {
        let (emit, id) = (emit.clone(), id.to_owned());
        Arc::new(move |stage| {
            emit(Frame::Progress {
                id: id.clone(),
                stage: stage.into(),
            });
        })
    };
    let (op, args) = (op.to_owned(), args.clone());
    let ToFetch { who, req, .. } = f;
    let ran = link.game.run(Box::new(move |z| match req {
        Request::Check(a) => {
            let a = match fops::check(z, &install_of(&a, bytes)) {
                Ok(()) => Ok(obj(json!({"installable": true, "problem": null}))),
                Err(e) if e.stage.is_some() => Ok(obj(json!({
                    "installable": false,
                    "problem": lf::error(&op, &args, &e),
                }))),
                Err(e) => Err(lf::error(&op, &args, &e)),
            };
            let _ = tx.send(a);
        }
        Request::Install(a) => {
            fops::set_stage_hook(z, Some(hook));
            let fid = a.id.clone();
            fops::install(
                z,
                who,
                install_of(&a, bytes),
                Box::new(move |z, r| {
                    fops::set_stage_hook(z, None);
                    let a = r
                        .map(|_| obj(json!({"feature": entry_of(z, &fid)})))
                        .map_err(|e| lf::error(&op, &args, &e));
                    let _ = tx.send(a);
                }),
            );
        }
        Request::Update {
            id,
            version,
            fetch,
            settings,
        } => {
            fops::set_stage_hook(z, Some(hook));
            let fid = id.clone();
            fops::update(
                z,
                who,
                Update {
                    id,
                    version,
                    bundle: Bundle {
                        bytes,
                        sha256: fetch.sha256,
                        signature: fetch.signature,
                    },
                    settings,
                },
                Box::new(move |z, r| {
                    fops::set_stage_hook(z, None);
                    let a = r
                        .map(|(_, migrated)| {
                            obj(json!({
                                "feature": entry_of(z, &fid),
                                "migrated": lf::migrated_json(&migrated),
                            }))
                        })
                        .map_err(|e| lf::error(&op, &args, &e));
                    let _ = tx.send(a);
                }),
            );
        }
        _ => {}
    }));
    if !ran {
        return Err(gone());
    }
    rx.await.unwrap_or_else(|_| Err(gone()))
}

fn req_id(r: &Request) -> String {
    match r {
        Request::Check(a) | Request::Install(a) => a.id.clone(),
        Request::Update { id, .. } => id.clone(),
        _ => String::new(),
    }
}

fn req_version(r: &Request) -> String {
    match r {
        Request::Check(a) | Request::Install(a) => a.version.clone(),
        Request::Update { version, .. } => version.clone(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    /// A game thread whose handler panics.
    struct Panics;

    impl Game for Panics {
        fn run(&self, _job: Job) -> bool {
            panic!("a handler failed");
        }
    }

    #[tokio::test]
    async fn a_panicking_handler_still_answers_and_frees_its_slot() {
        let flight = Arc::new(AtomicUsize::new(1));
        let frames = Arc::new(Mutex::new(Vec::new()));
        let (done_tx, done_rx) = oneshot::channel();
        let link = Link {
            game: Arc::new(Panics),
            scopes: vec!["features".into()],
            bindings: BTreeMap::from([("b_op".into(), "Zone Op".into())]),
            changing: Arc::default(),
        };
        let req = Req {
            id: "r1".into(),
            op: "list_features".into(),
            binding: "b_op".into(),
            args: Map::new(),
            in_flight: 0,
        };
        let got = frames.clone();
        let emit: Emit = Arc::new(move |f| got.lock().expect("lock").push(f));
        let f = flight.clone();
        spawn(link, req, emit, move || {
            f.fetch_sub(1, Ordering::SeqCst);
            let _ = done_tx.send(());
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), done_rx)
            .await
            .expect("released in time")
            .expect("released");
        assert_eq!(flight.load(Ordering::SeqCst), 0, "the slot is free");
        let frames = frames.lock().expect("lock");
        let [
            Frame::Res {
                id,
                ok: None,
                error: Some(e),
            },
        ] = &frames[..]
        else {
            panic!("expected one res, got {frames:?}");
        };
        assert_eq!((id.as_str(), e.code.as_str()), ("r1", "internal"));
    }
}
