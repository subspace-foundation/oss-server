//! `bots`: the server side of the Bots pack (spec page `bots`, 0.1.0 draft).
//!
//! A player holding the Bots pack opens its window; the pack asks for the
//! arena's bots (`LIST_REQ`) and, for a player who may manage them, adds
//! (`ADD_REQ`) and removes (`REMOVE_REQ`, `REMOVE_ALL_REQ`) bots. The server
//! alone judges each request:
//!
//! 1. **Burst.** Every request counts, whatever its answer: at most
//!    `Bots:Burst` (default 5) in `Bots:Window` seconds (default 10). The one
//!    beyond pauses the player's requests for `Bots:Pause` seconds (default
//!    10), answered with `RESULT` 2 and the seconds left; later requests in
//!    the pause are dropped.
//! 2. **Who may.** Adding and removing need the [`CAP_MANAGE`] capability
//!    (give it to a staff group in `groupdef.conf`), else `RESULT` 1. Every
//!    player in the arena holding the pack may list the bots.
//! 3. **Caps.** `Bots:Max` per arena (default 8, at most 16) and
//!    `Bots:MaxTotal` for the zone (global, default 32), else `RESULT` 3.
//! 4. **Names.** The spec's name rules, else `RESULT` 4; a name a player in
//!    the zone, a bot, or an account in `passwd.conf` has, else `RESULT` 5.
//!    An empty name gets the first free one of [`NAMES`].
//!
//! **Starting a bot.** A valid `ADD_REQ` starts the bot program
//! (`Bots:Program`, global; default `oss-bot` beside the server's own
//! executable) as a headless client of this zone (`Bots:Server`, global;
//! default 127.0.0.1 and the first listening port). It logs in under the
//! bot's name with a one-time pass the module made, handed to it in the
//! [`PASS_ENV`] environment variable rather than on its command line (which
//! any local user can list), and which the module's
//! [`Auth`] wrapper takes once, within `Bots:PassSeconds` (default 30),
//! and never as an authenticated login, so a bot has no staff group. While
//! the bot exists every other login under its name is refused. Once in the
//! arena the bot is held to the ship and team asked for. `idle` bots sit in
//! their ship; `roam` bots fly about and fire.
//!
//! **Leaving.** `REMOVE_REQ` and `REMOVE_ALL_REQ` stop the program and take
//! the bot out. A bot also goes when its program ends, when it never logs
//! in, and when its arena has had no player who is not a bot for
//! `Bots:IdleLeave` seconds (default 60). After every change each player in
//! the arena holding the pack is sent the new `LIST`.
//!
//! Bots are not population: the directory listing leaves them out
//! ([`is_bot`]). Payloads that don't decode, and `LIST` or `RESULT` sent by a
//! client, are dropped and logged at debug level.
//!
//! ```ini
//! [Bots]
//! Packs = foundation.bots
//! Program = /opt/zone/bin/oss-bot
//! Server = 127.0.0.1:5000
//! MaxTotal = 32
//! PassSeconds = 30
//! ; per arena (an arena's own [Bots] wins)
//! Max = 8
//! Burst = 5
//! Window = 10
//! Pause = 10
//! IdleLeave = 60
//! ```

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use oss_proto::ext::bots::{
    self as spec, BotEntry, BotsMessage, MAX_BOTS, State as BotState, code, kind,
};

pub use oss_proto::ext::bots::Behaviour;

use crate::arena::ArenaId;
use crate::module::{Module, ModuleError};
use crate::player::{PlayerId, PlayerStatus, Ship};
use crate::registry::{Owner, Scope};
use crate::time::Ticks;
use crate::zone::Zone;

use super::capman::Capabilities;
use super::core::{Action, Auth, AuthData, LoginRequest, PlayerAction, auth_code, auth_done};
use super::extension::{self, ExtensionData};
use super::game::{self, ShipFreqChange};

/// The packs served when `Bots:Packs` is not set.
pub const DEFAULT_PACKS: &str = "foundation.bots";
/// The Bots pack.
pub const PACK_ID: &str = "foundation.bots";
/// The capability that lets a player add and remove bots.
pub const CAP_MANAGE: &str = "managebots";
/// Bots per arena when `Bots:Max` is not set.
pub const DEFAULT_MAX: i32 = 8;
/// Bots in the zone when `Bots:MaxTotal` is not set.
pub const DEFAULT_MAX_TOTAL: i32 = 32;
/// Requests a player may send within the window.
pub const DEFAULT_BURST: i32 = 5;
/// The window, in seconds.
pub const DEFAULT_WINDOW: i32 = 10;
/// The pause after too many requests, in seconds.
pub const DEFAULT_PAUSE: i32 = 10;
/// Seconds an unused pass stays good.
pub const DEFAULT_PASS_SECONDS: i32 = 30;
/// Seconds an arena keeps its bots with no other player in it.
pub const DEFAULT_IDLE_LEAVE: i32 = 60;
/// Names given to bots added without one, first free first.
pub const NAMES: &[&str] = &[
    "Kestrel", "Sparrow", "Heron", "Osprey", "Merlin", "Plover", "Swift", "Wren", "Tern", "Finch",
    "Lark", "Robin", "Raven", "Egret", "Curlew", "Dunlin",
];
/// Ticks between housekeeping passes (one second).
const SWEEP: u64 = 100;
/// Characters in a pass.
const PASS_LEN: usize = 24;
const PASS_ALPHABET: &[u8; 32] = b"abcdefghjkmnpqrstuvwxyz23456789Q";

/// The environment variable that carries a bot's one-time pass to the bot
/// program (oss-bot reads it when it has no `--password`). A process's
/// environment, unlike its command line, is only readable by its own user.
pub const PASS_ENV: &str = "OSS_BOT_PASSWORD";

/// What a launcher needs to start one bot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// The zone to connect to.
    pub server: SocketAddr,
    /// The bot's name.
    pub name: String,
    /// Its one-time pass.
    pub password: String,
    /// The arena to enter.
    pub arena: String,
    /// 1–8.
    pub ship: u8,
    /// What it does.
    pub behaviour: Behaviour,
}

/// A running bot program.
pub trait BotProcess: Send {
    /// Whether it is still running.
    fn running(&mut self) -> bool;
    /// Stops it.
    fn stop(&mut self);
}

/// Starts bot programs. The module uses [`ProgramLauncher`] unless a test
/// installs another with [`set_launcher`].
pub trait Launcher: Send {
    /// Starts one bot, or says why it can't.
    fn start(&mut self, launch: &Launch) -> Result<Box<dyn BotProcess>, String>;
}

/// Starts each bot as its own `oss-bot` process.
pub struct ProgramLauncher {
    /// The program.
    pub program: PathBuf,
}

struct Child(std::process::Child);

impl BotProcess for Child {
    fn running(&mut self) -> bool {
        matches!(self.0.try_wait(), Ok(None))
    }

    fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Launcher for ProgramLauncher {
    fn start(&mut self, l: &Launch) -> Result<Box<dyn BotProcess>, String> {
        let mut cmd = std::process::Command::new(&self.program);
        cmd.args(launch_args(l)).env(PASS_ENV, &l.password);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd.spawn()
            .map(|c| Box::new(Child(c)) as Box<dyn BotProcess>)
            .map_err(|e| format!("{}: {e}", self.program.display()))
    }
}

/// The bot program's arguments. The pass is not among them (see
/// [`PASS_ENV`]). Every value follows its flag as one separate argument,
/// which oss-bot takes as given, so a value that starts with `-` (an arena
/// named `-x`) is still a value and never read as a flag.
pub fn launch_args(l: &Launch) -> Vec<String> {
    let mut a: Vec<String> = [
        "--server",
        &l.server.to_string(),
        "--name",
        &l.name,
        "--arena",
        &l.arena,
        "--ship",
        &l.ship.to_string(),
        "--no-extensions",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    match l.behaviour {
        Behaviour::Idle => a.extend(["--manoeuvre".into(), "stationary".into()]),
        Behaviour::Roam => a.push("--fly".into()),
    }
    a
}

/// Marks a player who is one of this module's bots.
#[derive(Debug, Clone, Copy)]
pub struct BotMark;

/// Whether `player` is a bot (and so not population).
pub fn is_bot(zone: &Zone, player: PlayerId) -> bool {
    zone.players
        .get(player)
        .is_some_and(|p| p.ext.get::<BotMark>().is_some())
}

struct Bot {
    name: String,
    arena: ArenaId,
    arena_name: String,
    ship: u8,
    behaviour: Behaviour,
    team: u16,
    pass: Option<(String, Ticks)>,
    pid: Option<PlayerId>,
    process: Option<Box<dyn BotProcess>>,
}

impl Bot {
    fn state(&self) -> BotState {
        if self.pid.is_some() {
            BotState::Playing
        } else {
            BotState::Joining
        }
    }

    fn stop(&mut self) {
        if let Some(mut p) = self.process.take() {
            p.stop();
        }
    }
}

#[derive(Default)]
struct Bots {
    list: Vec<Bot>,
    /// When each arena last had a player who is not a bot.
    seen: Vec<(ArenaId, Ticks)>,
}

/// The launcher in use; `None` until the first bot (then the program one).
#[derive(Default)]
struct LauncherSlot(Option<Box<dyn Launcher>>);

/// A player's recent requests, and the end of their pause.
#[derive(Debug, Default)]
struct Requests {
    sent: VecDeque<Ticks>,
    paused_until: Option<Ticks>,
}

/// Installs `launcher` in place of the bot program (tests, other hosts).
pub fn set_launcher(zone: &mut Zone, launcher: Box<dyn Launcher>) {
    zone.res.insert(LauncherSlot(Some(launcher)));
}

fn served(zone: &Zone, pack_id: &str) -> bool {
    zone.cfg
        .global()
        .get("Bots", "Packs")
        .unwrap_or(DEFAULT_PACKS)
        .split_whitespace()
        .any(|p| p == pack_id)
}

/// An arena's `[Bots]` setting, else the global one, else `d`.
fn arena_int(zone: &Zone, arena: ArenaId, key: &str, d: i32, lo: i32, hi: i32) -> i32 {
    let d = zone.cfg.global().get_int("Bots", key, d);
    zone.arenas
        .get(arena)
        .map_or(d, |a| a.cfg.get_int("Bots", key, d))
        .clamp(lo, hi)
}

fn global_int(zone: &Zone, key: &str, d: i32, lo: i32, hi: i32) -> i32 {
    zone.cfg.global().get_int("Bots", key, d).clamp(lo, hi)
}

fn arena_max(zone: &Zone, arena: ArenaId) -> u8 {
    arena_int(zone, arena, "Max", DEFAULT_MAX, 0, MAX_BOTS as i32) as u8
}

fn may_manage(zone: &mut Zone, player: PlayerId) -> bool {
    zone.iface::<dyn Capabilities>()
        .is_some_and(|c| c.has_capability(zone, player, CAP_MANAGE))
}

fn bots(zone: &mut Zone) -> &mut Bots {
    zone.res.get_or_default::<Bots>()
}

/// What the burst limit says about one more request.
#[derive(Debug, PartialEq, Eq)]
enum Burst {
    Ok,
    PausedNow(u16),
    Paused,
}

fn take_request(zone: &mut Zone, player: PlayerId, arena: ArenaId) -> Burst {
    let burst = arena_int(zone, arena, "Burst", DEFAULT_BURST, 1, 50) as usize;
    let window = arena_int(zone, arena, "Window", DEFAULT_WINDOW, 1, 300) as u64 * 100;
    let pause = arena_int(zone, arena, "Pause", DEFAULT_PAUSE, 0, 600) as u64 * 100;
    let now = zone.now();
    let Some(p) = zone.players.get_mut(player) else {
        return Burst::Paused;
    };
    let r = p.ext.get_or_default::<Requests>();
    if let Some(until) = r.paused_until {
        if now.0 < until.0 {
            return Burst::Paused;
        }
        r.paused_until = None;
        r.sent.clear();
    }
    while r.sent.front().is_some_and(|t| now.since(*t) >= window) {
        r.sent.pop_front();
    }
    if r.sent.len() >= burst {
        if pause == 0 {
            return Burst::Paused;
        }
        r.paused_until = Some(Ticks(now.0 + pause));
        return Burst::PausedNow(pause.div_ceil(100).min(u64::from(u16::MAX)) as u16);
    }
    r.sent.push_back(now);
    Burst::Ok
}

fn result(
    zone: &mut Zone,
    player: PlayerId,
    pack_id: &str,
    request: u8,
    c: u8,
    seconds: Option<u16>,
) {
    if let Ok(b) = (BotsMessage::Result {
        request,
        code: c,
        seconds,
    })
    .encode()
    {
        extension::send_data(zone, player, pack_id, &b);
    }
}

fn list_for(zone: &mut Zone, player: PlayerId, arena: ArenaId) -> BotsMessage {
    let manage = may_manage(zone, player);
    let max = arena_max(zone, arena);
    let entries = bots(zone)
        .list
        .iter()
        .filter(|b| b.arena == arena)
        .take(MAX_BOTS)
        .map(|b| BotEntry {
            state: b.state(),
            ship: b.ship,
            behaviour: b.behaviour,
            team: b.team,
            name: b.name.clone(),
        })
        .collect();
    BotsMessage::List {
        manage,
        max,
        bots: entries,
    }
}

fn send_list(zone: &mut Zone, player: PlayerId, arena: ArenaId) {
    let packs: Vec<String> = packs(zone);
    let msg = list_for(zone, player, arena);
    let Ok(b) = msg.encode() else { return };
    for pack in packs {
        if extension::has_pack(zone, player, &pack) {
            extension::send_data(zone, player, &pack, &b);
        }
    }
}

fn packs(zone: &Zone) -> Vec<String> {
    zone.cfg
        .global()
        .get("Bots", "Packs")
        .unwrap_or(DEFAULT_PACKS)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// Sends the arena's `LIST` to everyone in it holding the pack.
fn announce(zone: &mut Zone, arena: ArenaId) {
    let players: Vec<PlayerId> = zone.players.in_arena(arena).map(|p| p.id).collect();
    for p in players {
        send_list(zone, p, arena);
    }
}

fn name_taken(zone: &mut Zone, name: &str) -> bool {
    zone.players.find_by_name(name).is_some()
        || bots(zone)
            .list
            .iter()
            .any(|b| spec::same_name(&b.name, name))
        || super::auth_file::has_user(zone, name)
}

fn new_pass() -> String {
    let entropy = oss_net::opensec::os_entropy();
    let mut buf = [0u8; PASS_LEN];
    entropy(&mut buf);
    buf.iter()
        .map(|b| char::from(PASS_ALPHABET[usize::from(b & 0x1f)]))
        .collect()
}

/// Where bots connect: `Bots:Server`, else 127.0.0.1 and the first port the
/// zone listens on.
fn server_addr(zone: &Zone) -> Option<SocketAddr> {
    let g = zone.cfg.global();
    if let Some(s) = g.get("Bots", "Server") {
        return s.parse().ok();
    }
    let port = crate::net::listen_specs(g).first()?.addr.port();
    Some(SocketAddr::from(([127, 0, 0, 1], port)))
}

fn program(zone: &Zone) -> Option<PathBuf> {
    if let Some(p) = zone.cfg.global().get("Bots", "Program") {
        return Some(PathBuf::from(p));
    }
    let exe = std::env::current_exe().ok()?;
    let name = if cfg!(windows) {
        "oss-bot.exe"
    } else {
        "oss-bot"
    };
    let p = exe.parent()?.join(name);
    p.exists().then_some(p)
}

fn launch(zone: &mut Zone, l: &Launch) -> Result<Box<dyn BotProcess>, String> {
    if zone.res.get::<LauncherSlot>().is_none_or(|s| s.0.is_none()) {
        let Some(program) = program(zone) else {
            return Err("no bot program: set Bots:Program".into());
        };
        zone.res
            .insert(LauncherSlot(Some(Box::new(ProgramLauncher { program }))));
    }
    let slot = zone.res.get_mut::<LauncherSlot>().expect("just set");
    slot.0.as_mut().expect("just set").start(l)
}

/// What an `ADD_REQ` asked for.
struct Ask {
    ship: u8,
    behaviour: Behaviour,
    team: u16,
    name: String,
}

fn on_add(zone: &mut Zone, player: PlayerId, arena: ArenaId, pack_id: &str, ask: Ask) {
    let Ask {
        ship,
        behaviour,
        team,
        name,
    } = ask;
    let req = kind::ADD_REQ;
    let max = usize::from(arena_max(zone, arena));
    let total = global_int(zone, "MaxTotal", DEFAULT_MAX_TOTAL, 0, 1000) as usize;
    let (here, all) = {
        let b = bots(zone);
        (
            b.list.iter().filter(|b| b.arena == arena).count(),
            b.list.len(),
        )
    };
    if here >= max || all >= total {
        result(zone, player, pack_id, req, code::FULL, None);
        return;
    }
    let name = if name.is_empty() {
        let free = NAMES
            .iter()
            .copied()
            .find(|n| !name_taken(zone, n))
            .map(str::to_owned);
        match free {
            Some(n) => n,
            None => {
                result(zone, player, pack_id, req, code::NAME_TAKEN, None);
                return;
            }
        }
    } else {
        if spec::check_name(&name).is_err() {
            result(zone, player, pack_id, req, code::BAD_NAME, None);
            return;
        }
        if name_taken(zone, &name) {
            result(zone, player, pack_id, req, code::NAME_TAKEN, None);
            return;
        }
        name
    };
    let Some(server) = server_addr(zone) else {
        tracing::warn!(target: "bots", "no address for bots to connect to: set Bots:Server");
        result(zone, player, pack_id, req, code::UNAVAILABLE, None);
        return;
    };
    let Some(arena_name) = zone.arenas.get(arena).map(|a| a.name.clone()) else {
        return;
    };
    let password = new_pass();
    let l = Launch {
        server,
        name: name.clone(),
        password: password.clone(),
        arena: arena_name.clone(),
        ship,
        behaviour,
    };
    let process = match launch(zone, &l) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(target: "bots", "can't start a bot: {e}");
            result(zone, player, pack_id, req, code::UNAVAILABLE, None);
            return;
        }
    };
    let now = zone.now();
    let by = zone
        .players
        .get(player)
        .map(|p| p.name.clone())
        .unwrap_or_default();
    tracing::info!(target: "bots", bot = %name, arena = %arena_name, ship, team, by = %by, "bot added");
    bots(zone).list.push(Bot {
        name,
        arena,
        arena_name,
        ship,
        behaviour,
        team,
        pass: Some((password, now)),
        pid: None,
        process: Some(process),
    });
    result(zone, player, pack_id, req, code::DONE, None);
    announce(zone, arena);
}

/// Takes the bots matching `which` out, stopping their programs and, with
/// `kick`, taking them out of the zone. Returns the arenas they were in.
fn remove_where(zone: &mut Zone, kick: bool, which: impl Fn(&Bot) -> bool) -> Vec<ArenaId> {
    let gone: Vec<Bot> = {
        let b = bots(zone);
        let (gone, keep) = std::mem::take(&mut b.list).into_iter().partition(which);
        b.list = keep;
        gone
    };
    let mut arenas = Vec::new();
    for mut bot in gone {
        bot.stop();
        if let Some(pid) = bot.pid
            && kick
            && zone.players.get(pid).is_some()
        {
            super::core::kick(zone, pid);
        }
        tracing::info!(target: "bots", bot = %bot.name, arena = %bot.arena_name, "bot removed");
        if !arenas.contains(&bot.arena) {
            arenas.push(bot.arena);
        }
    }
    arenas
}

fn on_data(zone: &mut Zone, ev: &ExtensionData) {
    if !served(zone, &ev.pack_id) {
        return;
    }
    let player = ev.player;
    let msg = match BotsMessage::decode(&ev.payload) {
        Ok(m @ (BotsMessage::List { .. } | BotsMessage::Result { .. })) => {
            tracing::debug!(target: "bots", pid = player.0, "client sent {m:?}; dropped");
            return;
        }
        Ok(m) => m,
        Err(e) => {
            tracing::debug!(target: "bots", pid = player.0, code = e.code(), "bots payload dropped: {e}");
            return;
        }
    };
    let Some(arena) = ev
        .arena
        .filter(|&a| zone.players.get(player).is_some_and(|p| p.is_playing_in(a)))
    else {
        return;
    };
    if !extension::has_pack(zone, player, &ev.pack_id) || is_bot(zone, player) {
        return;
    }
    let req = match &msg {
        BotsMessage::ListReq => kind::LIST_REQ,
        BotsMessage::AddReq { .. } => kind::ADD_REQ,
        BotsMessage::RemoveReq { .. } => kind::REMOVE_REQ,
        _ => kind::REMOVE_ALL_REQ,
    };
    match take_request(zone, player, arena) {
        Burst::Ok => {}
        Burst::PausedNow(s) => {
            result(zone, player, &ev.pack_id, req, code::TOO_FAST, Some(s));
            return;
        }
        Burst::Paused => return,
    }
    if req != kind::LIST_REQ && !may_manage(zone, player) {
        tracing::debug!(target: "bots", pid = player.0, "may not manage bots");
        result(zone, player, &ev.pack_id, req, code::NOT_ALLOWED, None);
        return;
    }
    match msg {
        BotsMessage::ListReq => {
            let m = list_for(zone, player, arena);
            if let Ok(b) = m.encode() {
                extension::send_data(zone, player, &ev.pack_id, &b);
            }
        }
        BotsMessage::AddReq {
            ship,
            behaviour,
            team,
            name,
        } => on_add(
            zone,
            player,
            arena,
            &ev.pack_id,
            Ask {
                ship,
                behaviour,
                team,
                name,
            },
        ),
        BotsMessage::RemoveReq { name } => {
            let gone = remove_where(zone, true, |b| {
                b.arena == arena && spec::same_name(&b.name, &name)
            });
            let c = if gone.is_empty() {
                code::NO_SUCH_BOT
            } else {
                code::DONE
            };
            result(zone, player, &ev.pack_id, req, c, None);
            if !gone.is_empty() {
                announce(zone, arena);
            }
        }
        BotsMessage::RemoveAllReq => {
            let gone = remove_where(zone, true, |b| b.arena == arena);
            result(zone, player, &ev.pack_id, req, code::DONE, None);
            if !gone.is_empty() {
                announce(zone, arena);
            }
        }
        _ => {}
    }
}

fn on_action(zone: &mut Zone, ev: &PlayerAction) {
    match ev.action {
        Action::EnterArena => {
            let Some(arena) = ev.arena else { return };
            let ours = bots(zone)
                .list
                .iter()
                .find(|b| b.pid == Some(ev.player) && b.arena == arena)
                .map(|b| (Ship(b.ship - 1), b.team));
            if let Some((ship, team)) = ours {
                // A bot program may ask for its ship as it enters, and the
                // arena's frequency manager then picks its team: put it where
                // it was asked for.
                game::set_ship_and_freq(zone, ev.player, ship, team);
                announce(zone, arena);
            }
        }
        Action::LeaveArena | Action::Disconnect => {
            let pid = ev.player;
            // Already on its way out: no kick from inside its own leave.
            let gone = remove_where(zone, false, |b| b.pid == Some(pid));
            for a in gone {
                announce(zone, a);
            }
        }
        _ => {}
    }
}

/// Holds a bot to the ship and team it was added with.
fn on_ship_freq(zone: &mut Zone, ev: &ShipFreqChange) {
    let Some((ship, team)) = bots(zone)
        .list
        .iter()
        .find(|b| b.pid == Some(ev.player))
        .map(|b| (Ship(b.ship - 1), b.team))
    else {
        return;
    };
    if ev.ship != ship || ev.freq != team {
        game::set_ship_and_freq(zone, ev.player, ship, team);
    }
}

/// Once a second: unused passes expire, ended programs and idle arenas lose
/// their bots.
fn sweep(zone: &mut Zone) -> bool {
    let now = zone.now();
    let pass_ticks = global_int(zone, "PassSeconds", DEFAULT_PASS_SECONDS, 1, 3600) as u64 * 100;
    // When each arena with bots last had another player.
    let arenas: Vec<ArenaId> = {
        let mut a: Vec<ArenaId> = bots(zone).list.iter().map(|b| b.arena).collect();
        a.dedup();
        a
    };
    let mut idle = Vec::new();
    for arena in arenas {
        let others = zone
            .players
            .in_arena(arena)
            .any(|p| p.ext.get::<BotMark>().is_none() && p.status == PlayerStatus::Playing);
        let limit = arena_int(zone, arena, "IdleLeave", DEFAULT_IDLE_LEAVE, 1, 86_400) as u64 * 100;
        let seen = &mut bots(zone).seen;
        let since = match seen.iter_mut().find(|(a, _)| *a == arena) {
            Some(e) => {
                if others {
                    e.1 = now;
                }
                e.1
            }
            None => {
                seen.push((arena, now));
                now
            }
        };
        if !others && now.since(since) >= limit {
            idle.push(arena);
        }
    }
    let mut changed: Vec<ArenaId> = Vec::new();
    for a in remove_where(zone, true, |b| idle.contains(&b.arena)) {
        tracing::info!(target: "bots", arena = a.0, "no players left; bots out");
        changed.push(a);
    }
    let gone = remove_where(zone, true, |b| {
        b.pid.is_none()
            && b.pass
                .as_ref()
                .is_none_or(|(_, at)| now.since(*at) >= pass_ticks)
    });
    changed.extend(gone);
    let mut ended = Vec::new();
    for b in &mut bots(zone).list {
        if b.process.as_mut().is_some_and(|p| !p.running()) {
            ended.push(b.name.clone());
        }
    }
    if !ended.is_empty() {
        tracing::info!(target: "bots", bots = ?ended, "bot programs ended");
        changed.extend(remove_where(zone, true, |b| ended.contains(&b.name)));
    }
    let live: Vec<ArenaId> = bots(zone).list.iter().map(|b| b.arena).collect();
    bots(zone).seen.retain(|(a, _)| live.contains(a));
    changed.sort_by_key(|a| a.0);
    changed.dedup();
    for a in changed {
        announce(zone, a);
    }
    true
}

/// Admits a bot's one login on its pass, refuses anyone else under a bot's
/// name, and passes every other login to the auth module it wraps.
struct BotAuth {
    inner: Option<Arc<dyn Auth>>,
}

impl Auth for BotAuth {
    fn authenticate(&self, zone: &mut Zone, player: PlayerId, login: &LoginRequest) {
        let now = zone.now();
        let pass_ticks =
            global_int(zone, "PassSeconds", DEFAULT_PASS_SECONDS, 1, 3600) as u64 * 100;
        let found = bots(zone)
            .list
            .iter_mut()
            .find(|b| spec::same_name(&b.name, &login.name))
            .map(|b| {
                let ok = b.pid.is_none()
                    && b.pass.as_ref().is_some_and(|(pw, at)| {
                        now.since(*at) < pass_ticks
                            && constant_eq(pw.as_bytes(), login.password.as_bytes())
                    });
                if ok {
                    // The pass works once.
                    b.pass = None;
                    b.pid = Some(player);
                }
                (ok, b.name.clone())
            });
        match found {
            Some((true, name)) => {
                if let Some(p) = zone.players.get_mut(player) {
                    p.ext.insert(BotMark);
                }
                tracing::info!(target: "bots", pid = player.0, bot = %name, "bot logged in");
                // Not authenticated: a bot never gets a staff group.
                auth_done(zone, player, AuthData::ok(&name));
            }
            Some((false, name)) => {
                tracing::info!(target: "bots", pid = player.0, bot = %name, "login under a bot's name refused");
                let mut ad = AuthData::ok(&name);
                ad.code = auth_code::CUSTOM_TEXT;
                ad.custom_text = "That name belongs to a bot here.".into();
                auth_done(zone, player, ad);
            }
            None => match &self.inner {
                Some(inner) => inner.authenticate(zone, player, login),
                None => auth_done(zone, player, AuthData::ok(&login.name)),
            },
        }
    }
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// The `bots` module. Needs `extension` to receive anything; load it after
/// the auth module, which it wraps.
pub struct BotsModule;

impl Module for BotsModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.on::<ExtensionData>(me, Scope::Global, on_data);
        zone.on::<PlayerAction>(me, Scope::Global, on_action);
        zone.on::<ShipFreqChange>(me, Scope::Global, on_ship_freq);
        zone.set_timer(me, SWEEP, SWEEP, sweep);
        Ok(())
    }

    fn post_load(&self, zone: &mut Zone, me: Owner) {
        let inner = zone.iface::<dyn Auth>();
        let wrapper: Arc<dyn Auth> = Arc::new(BotAuth { inner });
        zone.reg.provide::<dyn Auth>(me, Scope::Global, wrapper);
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        let _ = remove_where(zone, true, |_| true);
    }
}
