//! Process wiring: zone construction, the game thread and the tokio I/O tasks.
//!
//! ```text
//!   UDP game socket ──recv task──┐                 ┌── DatagramIo::send_to (non-blocking)
//!                                ├─ Inbound queue ─┤
//!   ZoneHandle::run(closure) ────┘   (bounded)     └── game thread: Transport + Zone + timers
//!   UDP ping socket ── ping task (answers from a PingSnapshot the game loop refreshes)
//! ```
//!
//! The game thread owns the [`Zone`]. It wakes for input or for the next
//! 10 ms tick, whichever comes first, so packets are handled as soon as they
//! arrive while timers keep SubSpace's 100 Hz timebase.

use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::{ConfSource, ConfigManager, ZoneDir};
use crate::metrics::Metrics;
use crate::module::{self, ModuleCatalog, ModuleError};
use crate::net::{DatagramIo, Transport};
use crate::ping::PingSnapshot;
use crate::time::Ticks;
use crate::zone::{Zone, ZoneStarted, ZoneStopping};

/// Capacity of the inbound queue; datagrams beyond it are dropped like UDP loss.
pub const INBOUND_CAPACITY: usize = 16 * 1024;
/// Most inbound items handled before the loop checks the clock again.
const BATCH: usize = 512;

/// Something for the game thread to do.
pub enum Inbound {
    /// A datagram arrived on a game socket.
    Datagram {
        /// Which listen socket (index into [`crate::net::Listeners`]).
        listen: usize,
        /// Sender.
        from: SocketAddr,
        /// Payload.
        data: Vec<u8>,
    },
    /// Run a closure on the game thread (ASSS `RunInMain`): how async tasks
    /// (billing, database, admin API) hand results to game logic.
    Run(Box<dyn FnOnce(&mut Zone) + Send>),
    /// Stop the server.
    Shutdown,
}

/// A cloneable handle for talking to the game thread from other threads.
#[derive(Clone)]
pub struct ZoneHandle {
    tx: SyncSender<Inbound>,
}

impl ZoneHandle {
    /// Runs `f` on the game thread. Returns false if the server has stopped
    /// or the queue is full.
    pub fn run(&self, f: impl FnOnce(&mut Zone) + Send + 'static) -> bool {
        self.tx.try_send(Inbound::Run(Box::new(f))).is_ok()
    }

    /// Asks the server to shut down.
    pub fn shutdown(&self) {
        // a full queue still gets the message eventually
        let _ = self.tx.send(Inbound::Shutdown);
    }

    /// Queues a datagram: `Some(false)` if the queue was full (dropped),
    /// `None` once the game thread is gone.
    fn datagram(&self, listen: usize, from: SocketAddr, data: Vec<u8>) -> Option<bool> {
        match self.tx.try_send(Inbound::Datagram { listen, from, data }) {
            Ok(()) => Some(true),
            Err(TrySendError::Full(_)) => {
                tracing::debug!(target: "net", "inbound queue full, dropping datagram");
                Some(false)
            }
            Err(TrySendError::Disconnected(_)) => None,
        }
    }
}

/// Creates the inbound queue.
pub fn channel() -> (ZoneHandle, Receiver<Inbound>) {
    let (tx, rx) = std::sync::mpsc::sync_channel(INBOUND_CAPACITY);
    (ZoneHandle { tx }, rx)
}

/// [`DatagramIo`] over a non-blocking UDP socket.
pub struct UdpIo {
    sockets: Vec<UdpSocket>,
    metrics: Arc<Metrics>,
}

impl DatagramIo for UdpIo {
    fn send_to(&self, listen: usize, data: &[u8], to: SocketAddr) {
        let Some(socket) = self.sockets.get(listen) else {
            return;
        };
        match socket.send_to(data, to) {
            Ok(n) => self.metrics.sent(n),
            Err(e) => tracing::trace!(target: "net", %to, "send failed: {e}"),
        }
    }
}

/// Discards everything (for zones with no network, e.g. tests).
pub struct NoIo;

impl DatagramIo for NoIo {
    fn send_to(&self, _: usize, _: &[u8], _: SocketAddr) {}
}

/// The game loop: owns the zone and the transport.
pub struct GameLoop {
    /// The zone.
    pub zone: Zone,
    transport: Box<dyn Transport>,
    io: Arc<dyn DatagramIo>,
    rx: Receiver<Inbound>,
    ping: Arc<Mutex<Arc<PingSnapshot>>>,
    start: Instant,
    metrics: Arc<Metrics>,
}

impl GameLoop {
    /// Assembles a loop. Modules should already be loaded into `zone`.
    pub fn new(
        zone: Zone,
        transport: Box<dyn Transport>,
        io: Arc<dyn DatagramIo>,
        rx: Receiver<Inbound>,
    ) -> Self {
        // shared with the I/O tasks and the admin API when the server set it up
        let metrics = zone.res.get::<Arc<Metrics>>().cloned().unwrap_or_default();
        Self {
            zone,
            transport,
            io,
            rx,
            ping: Arc::new(Mutex::new(Arc::new(PingSnapshot::default()))),
            start: Instant::now(),
            metrics,
        }
    }

    /// The loop's counters.
    pub fn metrics(&self) -> Arc<Metrics> {
        self.metrics.clone()
    }

    /// The snapshot the ping responder serves.
    pub fn ping_snapshot(&self) -> Arc<Mutex<Arc<PingSnapshot>>> {
        self.ping.clone()
    }

    fn handle(&mut self, msg: Inbound) {
        match msg {
            Inbound::Datagram { listen, from, data } => {
                self.transport
                    .on_datagram(&mut self.zone, self.io.as_ref(), listen, from, &data);
            }
            Inbound::Run(f) => f(&mut self.zone),
            Inbound::Shutdown => self.zone.request_shutdown(),
        }
    }

    fn refresh_ping(&self) {
        let snap = Arc::new(PingSnapshot::build(&self.zone));
        if let Ok(mut g) = self.ping.lock() {
            *g = snap;
        }
    }

    fn tick(&mut self, now: Ticks, ping_every: u64, last_ping: &mut Ticks) {
        self.zone.set_now(now);
        crate::timers::run_due(&mut self.zone);
        self.transport.tick(&mut self.zone, self.io.as_ref());
        self.transport.flush(&mut self.zone, self.io.as_ref());
        if now.since(*last_ping) >= ping_every || last_ping.0 == 0 {
            self.refresh_ping();
            *last_ping = now;
        }
    }

    /// Runs until shutdown is requested or every [`ZoneHandle`] is dropped,
    /// then unloads all modules and returns the zone.
    pub fn run(mut self) -> Zone {
        const TICK: Duration = Duration::from_millis(10);
        let ping_every = u64::try_from(self.zone.cfg.global().get_int(
            "Net",
            "PingDataRefreshTime",
            200,
        ))
        .unwrap_or(200);
        let mut last_ping = Ticks(0);
        self.zone.fire(&ZoneStarted);
        self.refresh_ping();
        let mut tick_no: u64 = 0;
        let mut next = self.start + TICK;
        while !self.zone.shutdown_requested() {
            let now = Instant::now();
            if now >= next {
                tick_no = (now - self.start).as_millis() as u64 / 10;
                self.tick(Ticks(tick_no), ping_every.max(1), &mut last_ping);
                self.metrics.tick(now.elapsed().as_nanos() as u64);
                next = self.start + TICK * (tick_no as u32 + 1);
                continue;
            }
            match self.rx.recv_timeout(next - now) {
                Ok(msg) => {
                    let busy = Instant::now();
                    self.handle(msg);
                    for _ in 0..BATCH {
                        match self.rx.try_recv() {
                            Ok(msg) => self.handle(msg),
                            Err(_) => break,
                        }
                    }
                    self.transport.flush(&mut self.zone, self.io.as_ref());
                    self.metrics.busy(busy.elapsed().as_nanos() as u64);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        tracing::info!(target: "core", ticks = tick_no, "shutting down");
        self.zone.fire(&ZoneStopping);
        self.transport.shutdown(&mut self.zone, self.io.as_ref());
        module::unload_all(&mut self.zone);
        self.transport.flush(&mut self.zone, self.io.as_ref());
        self.zone
    }
}

/// Errors starting a server.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    /// `global.conf` missing.
    #[error(transparent)]
    Config(#[from] crate::config::NotFound),
    /// A module failed to load.
    #[error(transparent)]
    Module(#[from] ModuleError),
    /// Socket or runtime trouble.
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
}

type TransportFactory = Box<dyn FnOnce(&mut Zone) -> Box<dyn Transport> + Send>;

/// Builds and runs a server. Private builds use this to add modules.
///
/// ```no_run
/// # use oss_server::runtime::ServerBuilder;
/// ServerBuilder::new("zone")
///     // .module("security:mysecurity", &[], || MySecurity::default())
///     .run()
///     .expect("server");
/// ```
pub struct ServerBuilder {
    source: Option<Box<dyn ConfSource + Send + Sync>>,
    dir: Option<PathBuf>,
    catalog: ModuleCatalog,
    modules: Option<Vec<String>>,
    transport: Option<TransportFactory>,
    bind: Option<SocketAddr>,
    login: crate::modules::auth_file::OpenLoginPolicy,
}

impl ServerBuilder {
    /// A server for the zone directory `dir`, with the built-in modules
    /// available.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            source: None,
            dir: Some(dir.into()),
            catalog: crate::modules::builtin_catalog(),
            modules: None,
            transport: None,
            bind: None,
            login: Default::default(),
        }
    }

    /// A server for the bundled default zone (see [`crate::default_zone`]).
    pub fn default_zone() -> Self {
        Self::with_source(crate::default_zone::source())
    }

    /// A server whose config comes from `source` instead of a directory
    /// (tests, embedded zones).
    pub fn with_source(source: impl ConfSource + Send + Sync + 'static) -> Self {
        Self {
            source: Some(Box::new(source)),
            dir: None,
            catalog: crate::modules::builtin_catalog(),
            modules: None,
            transport: None,
            bind: None,
            login: Default::default(),
        }
    }

    /// Makes a module available under `name` and `aliases` (replacing any
    /// built-in module of the same name). It is loaded if the module list
    /// (`modules.conf` or [`ServerBuilder::modules`]) names it.
    pub fn module<M: module::Module>(
        mut self,
        name: &str,
        aliases: &[&str],
        factory: impl Fn() -> M + Send + Sync + 'static,
    ) -> Self {
        self.catalog.register(name, aliases, factory);
        self
    }

    /// Loads exactly these modules, in order, instead of `conf/modules.conf`.
    pub fn modules<S: Into<String>>(mut self, names: impl IntoIterator<Item = S>) -> Self {
        self.modules = Some(names.into_iter().map(Into::into).collect());
        self
    }

    /// Uses a custom transport (default: the SubSpace protocol transport).
    pub fn transport(
        mut self,
        f: impl FnOnce(&mut Zone) -> Box<dyn Transport> + Send + 'static,
    ) -> Self {
        self.transport = Some(Box::new(f));
        self
    }

    /// Overrides the listen address (default: `0.0.0.0:<Listen:Port>`).
    pub fn bind(mut self, addr: SocketAddr) -> Self {
        self.bind = Some(addr);
        self
    }

    /// Lets any name log in with any password, the way ASSS's shipped
    /// `AllowUnknown = yes` does, instead of requiring a zone password.
    ///
    /// This is the zone's developer mode and it is never a default. A zone
    /// in this state logs a warning at every start, and a name on it is a
    /// name anyone may claim. The same thing can be asked for permanently
    /// with `[General] AllowAnyLogin` in `conf/passwd.conf`.
    ///
    /// It has no effect when a biller is loaded: that module, not
    /// `auth_file`, decides who may log in. See
    /// [`crate::modules::auth_file`].
    pub fn allow_any_login(mut self, yes: bool) -> Self {
        self.login.allow_any_login = yes;
        self
    }

    /// Uses `password` as the zone's shared login password rather than
    /// generating one on first start, so a zone that keeps nothing across
    /// restarts can still keep the password its players already have.
    ///
    /// See [`crate::modules::auth_file`] for what a zone password is and
    /// why it does not make the players who use it authenticated.
    pub fn zone_password(mut self, password: impl Into<String>) -> Self {
        self.login.zone_password = Some(password.into());
        self
    }

    /// Builds the zone and loads its modules, without any network.
    pub fn build_zone(&mut self) -> Result<Zone, ServerError> {
        let (cfg, dir, names) = match (self.source.take(), &self.dir) {
            (Some(src), _) => {
                let names = module::read_modules_conf(src.as_ref());
                (ConfigManager::new(src)?, None, names)
            }
            (None, Some(d)) => {
                let zd = ZoneDir::new(d);
                let names = module::read_modules_conf(&zd);
                (ConfigManager::new(zd.clone())?, Some(zd), names)
            }
            (None, None) => {
                return Err(ServerError::Io(std::io::Error::other(
                    "server already built",
                )));
            }
        };
        let mut zone = Zone::new(cfg, std::mem::take(&mut self.catalog));
        zone.dir = dir;
        // Before the modules load, because `auth_file` reads it in its
        // post-load hook.
        zone.res.insert(std::mem::take(&mut self.login));
        let names = self.modules.take().or(names).unwrap_or_else(|| {
            crate::modules::DEFAULT_MODULES
                .iter()
                .map(|s| (*s).to_owned())
                .collect()
        });
        for name in &names {
            match module::load(&mut zone, name) {
                Ok(_) => {}
                Err(ModuleError::Unknown(n)) => {
                    tracing::warn!(target: "modman", module = %n, "no such module, skipping");
                }
                Err(ModuleError::AlreadyLoaded(n)) => {
                    tracing::warn!(target: "modman", module = %n, "listed twice, skipping");
                }
                Err(e) => return Err(e.into()),
            }
        }
        module::post_load_all(&mut zone);
        Ok(zone)
    }

    /// Builds everything and runs until shutdown (Ctrl-C / SIGTERM). Blocks.
    pub fn run(self) -> Result<(), ServerError> {
        let server = self.start()?;
        let mut done = server.done.clone();
        server.rt.block_on(async {
            tokio::select! {
                _ = shutdown_signal() => {
                    tracing::info!(target: "core", "shutdown signal received");
                }
                _ = done.wait_for(|d| *d) => {}
            }
        });
        server.stop();
        Ok(())
    }

    /// Builds the zone, binds the sockets and starts the game thread and I/O
    /// tasks, returning immediately. Use [`RunningServer::stop`] to shut down.
    pub fn start(mut self) -> Result<RunningServer, ServerError> {
        let mut zone = self.build_zone()?;
        let mut specs = crate::net::listen_specs(zone.cfg.global());
        if let Some(bind) = self.bind {
            // --bind replaces the first listen socket's address
            match specs.first_mut() {
                Some(s) => s.addr = bind,
                None => specs.push(crate::net::ListenSpec {
                    addr: bind,
                    allow_vie: true,
                    allow_cont: true,
                    connect_as: None,
                }),
            }
        }
        // one game socket and one ping socket (game port + 1) per listener
        let mut games = Vec::new();
        let mut pings = Vec::new();
        let mut bound = Vec::new();
        for spec in &specs {
            let game = UdpSocket::bind(spec.addr)?;
            game.set_nonblocking(true)?;
            let mut ping_addr = spec.addr;
            if spec.addr.port() != 0 {
                ping_addr.set_port(spec.addr.port().wrapping_add(1));
            }
            let ping = UdpSocket::bind(ping_addr)?;
            ping.set_nonblocking(true)?;
            let game_addr = game.local_addr()?;
            tracing::info!(target: "net", game = %game_addr, ping = %ping.local_addr()?, connect_as = ?spec.connect_as, "listening");
            bound.push(crate::net::ListenSpec {
                addr: game_addr,
                ..spec.clone()
            });
            games.push(game);
            pings.push(ping);
        }
        let game_addr = bound
            .first()
            .map(|l| l.addr)
            .ok_or_else(|| std::io::Error::other("no [Listen] Port configured"))?;
        let ping_addr = pings[0].local_addr()?;
        zone.res.insert(crate::net::Listeners(bound.clone()));
        let listen_addrs: Vec<SocketAddr> = bound.iter().map(|l| l.addr).collect();
        let metrics = Arc::new(Metrics::default());
        zone.res.insert(metrics.clone());
        let admin_cfg = crate::admin::AdminConfig::from_zone(&zone);
        let admin_events = zone
            .res
            .get::<crate::admin::AdminEvents>()
            .map(|e| e.0.clone());
        // webstatus: only with the module loaded and [WebStatus] Listen set
        let web_cfg = if zone
            .res
            .get::<crate::modules::webstatus::WebChatLog>()
            .is_some()
        {
            crate::modules::webstatus::WebStatusConfig::from_zone(&zone)
        } else {
            None
        };

        let transport = match self.transport.take() {
            Some(f) => f(&mut zone),
            None => crate::modules::default_transport(&mut zone),
        };
        let (handle, rx) = channel();
        zone.res.insert(handle.clone());
        let io: Arc<dyn DatagramIo> = Arc::new(UdpIo {
            sockets: games
                .iter()
                .map(UdpSocket::try_clone)
                .collect::<std::io::Result<_>>()?,
            metrics: metrics.clone(),
        });
        let game_loop = GameLoop::new(zone, transport, io, rx);
        let snapshot = game_loop.ping_snapshot();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("oss-io")
            .enable_all()
            .build()?;
        let (done_tx, done) = tokio::sync::watch::channel(false);
        let game_thread = std::thread::Builder::new()
            .name("game".into())
            .spawn(move || {
                let zone = game_loop.run();
                let _ = done_tx.send(true);
                zone
            })?;

        let tasks = rt.block_on(async {
            let mut tasks = Vec::new();
            for (listen, ((game, ping), spec)) in
                games.into_iter().zip(pings).zip(bound).enumerate()
            {
                let game = tokio::net::UdpSocket::from_std(game)?;
                let ping = tokio::net::UdpSocket::from_std(ping)?;
                let recv_handle = handle.clone();
                let recv_metrics = metrics.clone();
                let recv = tokio::spawn(async move {
                    let mut buf = vec![0u8; 2048];
                    loop {
                        match game.recv_from(&mut buf).await {
                            Ok((n, from)) => {
                                recv_metrics.received(n);
                                match recv_handle.datagram(listen, from, buf[..n].to_vec()) {
                                    Some(true) => {}
                                    Some(false) => {
                                        recv_metrics
                                            .inbound_dropped
                                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    }
                                    None => break,
                                }
                            }
                            // e.g. ICMP port unreachable reported on Windows
                            Err(e) => tracing::trace!(target: "net", "recv: {e}"),
                        }
                    }
                });
                let snapshot = snapshot.clone();
                let connect_as = spec.connect_as;
                let pinger = tokio::spawn(async move {
                    let mut buf = [0u8; 16];
                    loop {
                        let Ok((n, from)) = ping.recv_from(&mut buf).await else {
                            continue;
                        };
                        let snap = snapshot.lock().map(|g| g.clone()).ok();
                        if let Some(reply) =
                            snap.and_then(|s| s.reply_for(&buf[..n], connect_as.as_deref()))
                        {
                            let _ = ping.send_to(&reply, from).await;
                        }
                    }
                });
                tasks.push(recv);
                tasks.push(pinger);
            }
            let mut admin_addr = None;
            if let Some(cfg) = admin_cfg {
                match tokio::net::TcpListener::bind(cfg.listen).await {
                    Ok(l) => {
                        admin_addr = l.local_addr().ok();
                        tracing::info!(target: "admin", addr = ?admin_addr, "admin API listening");
                        let app = crate::admin::router(
                            handle.clone(),
                            metrics.clone(),
                            admin_events,
                            cfg.token,
                        );
                        tasks.push(tokio::spawn(async move {
                            if let Err(e) = axum::serve(l, app).await {
                                tracing::error!(target: "admin", "admin API stopped: {e}");
                            }
                        }));
                    }
                    Err(e) => {
                        tracing::error!(target: "admin", "can't listen on {}: {e}", cfg.listen);
                    }
                }
            }
            let mut web_addr = None;
            if let Some(cfg) = web_cfg {
                match tokio::net::TcpListener::bind(cfg.listen).await {
                    Ok(l) => {
                        web_addr = l.local_addr().ok();
                        tracing::info!(target: "webstatus", addr = ?web_addr, "webstatus listening");
                        let app = crate::modules::webstatus::router(handle.clone(), &cfg)
                            .into_make_service_with_connect_info::<SocketAddr>();
                        tasks.push(tokio::spawn(async move {
                            if let Err(e) = axum::serve(l, app).await {
                                tracing::error!(target: "webstatus", "webstatus stopped: {e}");
                            }
                        }));
                    }
                    Err(e) => {
                        tracing::error!(target: "webstatus", "can't listen on {}: {e}", cfg.listen);
                    }
                }
            }
            Ok::<_, std::io::Error>((tasks, admin_addr, web_addr))
        })?;
        let (tasks, admin_addr, web_addr) = tasks;
        Ok(RunningServer {
            rt,
            handle,
            game_thread,
            tasks,
            done,
            game_addr,
            ping_addr,
            admin_addr,
            web_addr,
            listen_addrs,
        })
    }
}

/// A server started with [`ServerBuilder::start`].
pub struct RunningServer {
    rt: tokio::runtime::Runtime,
    handle: ZoneHandle,
    game_thread: std::thread::JoinHandle<Zone>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    done: tokio::sync::watch::Receiver<bool>,
    game_addr: SocketAddr,
    ping_addr: SocketAddr,
    admin_addr: Option<SocketAddr>,
    web_addr: Option<SocketAddr>,
    listen_addrs: Vec<SocketAddr>,
}

impl RunningServer {
    /// The bound game port.
    pub fn game_addr(&self) -> SocketAddr {
        self.game_addr
    }

    /// The bound ping port.
    pub fn ping_addr(&self) -> SocketAddr {
        self.ping_addr
    }

    /// Every bound game socket, in `[Listen]`, `[Listen1]`.. order.
    pub fn listen_addrs(&self) -> &[SocketAddr] {
        &self.listen_addrs
    }

    /// The admin API's address, if it is enabled.
    pub fn admin_addr(&self) -> Option<SocketAddr> {
        self.admin_addr
    }

    /// The `webstatus` address, if it is enabled (module loaded and
    /// `[WebStatus] Listen` set).
    pub fn webstatus_addr(&self) -> Option<SocketAddr> {
        self.web_addr
    }

    /// A handle for running closures on the game thread.
    pub fn handle(&self) -> ZoneHandle {
        self.handle.clone()
    }

    /// True once the game loop has stopped.
    pub fn is_stopped(&self) -> bool {
        *self.done.borrow()
    }

    /// Shuts down gracefully and returns the final zone state, if the game
    /// thread finished cleanly.
    pub fn stop(self) -> Option<Zone> {
        self.handle.shutdown();
        let zone = self.game_thread.join().ok();
        for t in &self.tasks {
            t.abort();
        }
        self.rt.shutdown_timeout(Duration::from_secs(1));
        zone
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
