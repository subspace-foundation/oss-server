//! `bots`: the server side of the Bots pack (spec page `bots`, 0.5.0 draft).
//!
//! A player holding the Bots pack opens its window; the pack asks for the
//! arena's bots (`LIST_REQ`) and, for a player who may manage them, adds bots
//! (`ADD_REQ`), changes a bot's team and priority (`SET_REQ`), sets how many
//! players a team fields (`MATCH_REQ`), and removes bots (`REMOVE_REQ`,
//! `REMOVE_ALL_REQ`). The server alone judges each request, in this order:
//!
//! 1. **Burst.** Every request counts, whatever its answer: at most
//!    `Bots:Burst` (default 5) in `Bots:Window` seconds (default 10). The one
//!    beyond pauses the player's requests for `Bots:Pause` seconds (default
//!    10), answered with `RESULT` 2 and the seconds left; later requests in
//!    the pause are dropped.
//! 2. **Who may.** Everything but `LIST_REQ` needs the [`CAP_MANAGE`]
//!    capability (give it to a staff group in `groupdef.conf`, and to
//!    `arenaowner`, which an arena's owner has only in their own arena), else
//!    `RESULT` 1. Every player in the arena holding the pack may list the
//!    bots. A player manages bots only in the arena they are in.
//! 3. **Not the spectators.** An `ADD_REQ`, `SET_REQ` or `MATCH_REQ` for the
//!    arena's spectator frequency is `RESULT` 10.
//! 4. **Limits** ([`oss_proto::ext::bots::room_with_fill`]). `Bots:MaxTotal`
//!    for the zone (global, default 32; 0 turns bots off: `RESULT` 7),
//!    `Bots:Max` per arena (default 8, at most 16) and `Bots:PerPlayer`
//!    (global; by default the arena's `Max` or half of `MaxTotal` rounded up,
//!    whichever is smaller; 0 for no per-player limit), else `RESULT` 3 or
//!    11. Every bot counts, waiting ones included, against the player whose
//!    `ADD_REQ` added it until it is removed. Fill bots count against the
//!    arena and zone limits, never a player's, and give way: `RESULT` 3 only
//!    when added bots alone fill a limit; otherwise a fill bot is taken out
//!    to make room (a `leaving` one if there is one, else the latest added).
//!    `LIST`'s `max` leaves fill bots out.
//! 5. **Names.** The spec's name rules, else `RESULT` 4; a name a player in
//!    the zone, a bot, or an account in `passwd.conf` has, else `RESULT` 5.
//!    An empty name gets the first free one of [`NAMES`]. A fill bot's name
//!    is taken too.
//! 6. **The region.** A `guard` bot's region must be one of the arena map's
//!    regions, else `RESULT` 8. At most 8 teams have a match size, else
//!    `RESULT` 9.
//!
//! **Making room for pilots.** A team with a match size fields that many
//! players. Its pilots (players who are not bots, in the arena, in a ship)
//! come first; its bots fill the rest by priority, highest first and then
//! the earliest added ([`oss_proto::ext::bots::who_plays`]). The arena's bots
//! are placed again whenever a pilot enters or leaves a ship, a team or the
//! arena, and after every add, change, removal and match size. A bot that
//! should wait steps aside: it spectates at once (`leaving`), and 20 to 60
//! seconds later its program stops and it leaves the arena (`waiting`). A
//! waiting bot that should play comes back 3 to 15 seconds later, if it
//! still should then, with a new program and a new pass; a leaving one goes
//! back into its ship at once.
//!
//! **Filling teams.** Where `Bots:FillTeams` is on (a switch, arena or
//! global; default off), the zone adds bots of its own, fill bots, to bring
//! each team with a match size up to it ([`oss_proto::ext::bots::fill`]),
//! after the bots players added are placed: a team wants its size less its
//! pilots and its added bots that play, and an arena with no pilot wants
//! none. Teams get fill bots in increasing team order, within the room the
//! arena and zone limits leave. A fill bot takes the first free name of
//! [`NAMES`] (none is added if all 16 are taken), plays in `Bots:FillShip`
//! (1 to 8, default 1) as `Bots:FillBehaviour` (`roam` or `chase`, default
//! `roam`) at the arena's skill and senses, ranks below every added bot, and
//! never changes team. A new one joins 3 to 15 seconds later (`joining` in
//! `LIST` meanwhile), if the arena still wants it then. A surplus fill bot
//! goes, the latest added first: a playing one steps aside and is removed 20
//! to 60 seconds later (it never waits), a joining one is removed at once,
//! and a leaving one wanted again goes back in at once. Fill bots over a
//! limit are taken out at once, leaving ones first. While the zone can't
//! start bots it adds none. Players can't change or remove a fill bot:
//! `SET_REQ` and `REMOVE_REQ` naming one are `RESULT` 6, and
//! `REMOVE_ALL_REQ` leaves them. `LIST` marks them and puts them last. The
//! zone link sees and changes only the bots players added.
//!
//! **Starting a bot.** A bot that is to play starts the bot program
//! (`Bots:Program`, global; default `oss-bot` beside the server's own
//! executable) as a headless client of this zone (`Bots:Server`, global;
//! default 127.0.0.1 and the first listening port). It logs in under the
//! bot's name with a one-time pass the module made, handed to it in the
//! [`PASS_ENV`] environment variable rather than on its command line (which
//! any local user can list), and which the core takes once through
//! [`check_login`], before any auth module, within `Bots:PassSeconds` (default 30),
//! and never as an authenticated login, so a bot has no staff group. While
//! the bot exists every other login under its name is refused. Once in the
//! arena the bot is held to the ship and team asked for. The behaviour is
//! passed on as the program's flags ([`launch_args`]): `idle` sits still,
//! `roam` flies about, `chase`, `patrol` (a route of waypoints) and `guard`
//! (a map region) as the spec says.
//!
//! **Skill and senses.** Each bot plays at a skill (`easy`, `normal`,
//! `hard`, `expert`) and has senses (`human`, a player's, or `machine`, the
//! bot at its fastest), its own or else its arena's: `Bots:Skill` (default
//! `normal`) and `Bots:Senses` (default `human`), each arena or global. An
//! arena holds its bots to `Bots:MaxSkill` (default `expert`), and
//! `Bots:AllowMachine = off` gives every bot there human senses. A bot asked
//! for more gets the most allowed, which is not an error. The program gets
//! them as `--skill` and `--senses`; a changed skill or senses takes effect
//! by starting the bot's program again. The module asks the program for its
//! `--help` once and passes each flag only when the help lists it, so an
//! older `oss-bot` still starts. Skill and senses come from the pack
//! (`ADD_REQ` and `SET_REQ`, bots 0.3.0 and 0.4.0) and from the zone link
//! (zone-link 0.11.0 and 0.12.0); `LIST` shows each bot's own skill, 0 for
//! the arena's, the senses it has, and the arena's senses in `flags`.
//!
//! **The hunting range.** Bots hunt across the whole map, as they always
//! have, unless `Bots:Radar` (arena or global) gives them a radar range:
//! `map` is the whole map, and a number from 1 to 16384 is the radius in
//! pixels they hunt within, passed to each of their programs as
//! `--radar-px` when its `--help` lists it, as `--skill` and `--senses`
//! are. A value the module can't read is `map`, with a warning of a global
//! one when it loads.
//!
//! **Leaving.** `REMOVE_REQ` and `REMOVE_ALL_REQ` stop the program and take
//! the bot out, waiting or not. A bot also goes when its program ends, when
//! it never logs in, when it leaves the arena on its own (its connection
//! dropped), and when its arena has had no pilot for
//! `Bots:IdleLeave` seconds (default 60, at most 600), counted from when its
//! last pilot left or from the first bot added: spectators don't keep bots.
//! Each of those is told to the arena as an arena message, so players see
//! why a bot went, and logged; a program that ends on its own is logged at
//! warn with its exit status and the last lines of its standard error,
//! which the module keeps for that. A recycled arena (`?recyclearena`, an
//! owner's restart) keeps its bots: their programs run on and they enter
//! it again, playing or stepping aside as before. Each running arena's bots
//! follow its settings as they are now: a program started with another
//! skill, senses or radar range starts again (a fill bot is replaced), and
//! its teams are filled again. A lowered `Bots:Max` never removes bots
//! players added: they stay, and `ADD_REQ` is `RESULT` 3 until the arena is
//! under it; fill bots over it go. A program whose bot left the arena gets 3 seconds to end
//! before the module stops it, and one that never logged in is stopped at
//! once; either way how it ended is logged too. Unloading the module stops
//! every program, those still in their 3 seconds too.
//! An arena's match sizes stay until the arena is destroyed. After every
//! change each player in the arena holding the pack is sent the new `LIST`.
//!
//! **The pack.** The module speaks bots 0.5.0. The Bots pack speaks 0.2.0 or
//! later from version 2.0.0 (`foundation.bots`, in oss-client's
//! `packs/bots`), and 0.2.0 to 0.5.0 read each other: an older pack's
//! requests have no skill or senses, and it ignores the new `LIST` bytes
//! (it shows fill bots as ordinary ones).
//! Offer that version in `[Packs]`; the module warns at load when it is
//! offered at another major version.
//!
//! Bots are not population: the directory listing leaves them out
//! ([`is_bot`]). Payloads that don't decode, and `LIST` or `RESULT` sent by a
//! client, are dropped and logged at debug level.
//!
//! ```ini
//! [Packs]
//! Optional = foundation.bots 2.0.0
//! [Bots]
//! Packs = foundation.bots
//! Program = /opt/zone/bin/oss-bot
//! Server = 127.0.0.1:5000
//! MaxTotal = 32
//! PerPlayer = 8
//! PassSeconds = 30
//! ; per arena (an arena's own [Bots] wins)
//! Max = 8
//! Burst = 5
//! Window = 10
//! Pause = 10
//! IdleLeave = 60
//! Skill = normal          ; easy, normal, hard or expert
//! MaxSkill = expert
//! Senses = human          ; human or machine
//! AllowMachine = on
//! Radar = map             ; map (whole map), or 1 to 16384 pixels
//! FillTeams = off         ; add fill bots up to each team's match size
//! FillShip = 1            ; 1 to 8
//! FillBehaviour = roam    ; roam or chase
//! ```

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;

use oss_proto::ext::bots::{
    self as spec, BotEntry, BotsMessage, FillAction, FillBot, FillCount, FillLimits, Limits,
    MAX_BOTS, MAX_MATCHES, MatchSize, Seat, State as BotState, Waypoint, code, kind,
};

pub use oss_proto::ext::bots::Behaviour;

use crate::arena::ArenaId;
use crate::module::{Module, ModuleError};
use crate::player::{PlayerId, Ship};
use crate::prng::Prng;
use crate::registry::{Owner, Scope};
use crate::time::Ticks;
use crate::zone::Zone;

use super::arenaman::{ArenaAction, ArenaActionKind};
use super::capman::Capabilities;
use super::core::{Action, AuthData, LoginRequest, PlayerAction, auth_code};
use super::extension::{self, ExtensionData};
use super::game::{self, ShipFreqChange};
use super::zonelink::arenas::{ArenaWorld, Event};
use super::zonelink::botops::{self, BotWorld, Senses, SensesPolicy, Skill, Skills};
use super::zonelink::proto::{ErrorObj, Frame};

/// The packs served when `Bots:Packs` is not set.
pub const DEFAULT_PACKS: &str = "foundation.bots";
/// The Bots pack.
pub const PACK_ID: &str = "foundation.bots";
/// The pack's major version, which speaks bots 0.2.0 to 0.5.0, all of which
/// this module reads.
pub const PACK_MAJOR: u16 = 2;
/// The capability that lets a player manage bots.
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
/// Seconds an arena keeps its bots with no pilot in it.
pub const DEFAULT_IDLE_LEAVE: i32 = 60;
/// The longest `Bots:IdleLeave`, in seconds (the spec's 10 minutes).
pub const MAX_IDLE_LEAVE: i32 = 600;
/// The radar radius `Bots:Radar` may set, in pixels, at least and at most.
pub const RADAR_RANGE: (u32, u32) = (1, 16384);
/// Seconds a leaving bot spectates before it leaves the arena, at least and
/// at most.
pub const LEAVE_SECONDS: (u32, u32) = (20, 60);
/// Seconds before a waiting bot that should play comes back, at least and at
/// most.
pub const BACK_SECONDS: (u32, u32) = (3, 15);
/// `Bots:FillShip`'s default: the ship of the zone's fill bots (Warbird).
pub const DEFAULT_FILL_SHIP: i32 = 1;
/// Names given to bots added without one, and to fill bots, first free first.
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
    /// For `patrol`: its waypoints, in tiles.
    pub route: Option<Vec<Waypoint>>,
    /// For `guard`: its map region.
    pub region: Option<String>,
    /// How well it plays (`--skill`).
    pub skill: Skill,
    /// How it takes in the arena (`--senses`).
    pub senses: Senses,
    /// How far it hunts (`--radar-px`); `None` is the whole map.
    pub radar_px: Option<u32>,
}

/// Which of the newer flags a bot program takes, as its `--help` lists
/// them: an older `oss-bot` refuses a flag it doesn't know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Takes {
    /// `--skill`.
    pub skill: bool,
    /// `--senses`.
    pub senses: bool,
    /// `--no-packs`: the movement extensions without the zone's packs.
    pub no_packs: bool,
    /// `--radar-px`: the hunting range.
    pub radar_px: bool,
}

impl Takes {
    /// Every flag.
    pub const ALL: Takes = Takes {
        skill: true,
        senses: true,
        no_packs: true,
        radar_px: true,
    };

    /// What a program's `--help` says it takes.
    pub fn from_help(help: &str) -> Self {
        Self {
            skill: help.contains("--skill "),
            senses: help.contains("--senses "),
            no_packs: help.contains("--no-packs "),
            radar_px: help.contains("--radar-px "),
        }
    }
}

/// How long a bot program's `--help` may take in a zone.
pub const HELP_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Tries a spawn that fails with "text file busy" (`ETXTBSY`) this many
/// times in all.
const SPAWN_TRIES: u32 = 5;

/// Spawns `cmd`, trying again after a short pause (10, 20, 40, 80 ms) when
/// the program is busy being written (`ETXTBSY`): a program just replaced
/// on disk, or one whose write handle another process's fork still holds.
fn spawn(cmd: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    let mut pause = std::time::Duration::from_millis(10);
    spawn_retrying(cmd, |_| {
        std::thread::sleep(pause);
        pause *= 2;
    })
}

/// Spawns `cmd`, calling `busy` with the number of the try that failed and
/// trying again each time the program is busy being written (`ETXTBSY`), up
/// to [`SPAWN_TRIES`] tries in all. [`spawn`] waits in `busy`.
fn spawn_retrying(
    cmd: &mut std::process::Command,
    mut busy: impl FnMut(u32),
) -> std::io::Result<std::process::Child> {
    let mut tries = 1;
    loop {
        match cmd.spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < SPAWN_TRIES => {
                busy(tries);
                tries += 1;
            }
            r => return r,
        }
    }
}

/// How long a `--help` with no wait of its own ([`ProgramLauncher::help_wait`]
/// `None`) may run before it counts as hung: a guard against a program that
/// never exits, far past what any working one takes.
pub const HELP_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(300);

/// Runs `program --help` and reads which flags it takes. With `wait` it
/// gives the program that long and takes none of the newer flags when it
/// doesn't answer in time; with `None` it waits until the program exits,
/// with only [`HELP_HANG_GUARD`] against one that never does.
/// The help is read on a thread of its own while it waits, so a program
/// that writes a lot never stalls on a full pipe.
pub fn probe(program: &std::path::Path, wait: Option<std::time::Duration>) -> Takes {
    use std::io::Read;
    let child = spawn(
        std::process::Command::new(program)
            .arg("--help")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null()),
    );
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(target: "bots", program = %program.display(), "can't ask the bot program what it takes: {e}");
            return Takes::default();
        }
    };
    let (tx, help) = std::sync::mpsc::channel();
    if let Some(mut out) = child.stdout.take() {
        let reader = std::thread::Builder::new()
            .name("bot-help".into())
            .spawn(move || {
                let mut text = Vec::new();
                let _ = out.read_to_end(&mut text);
                let _ = tx.send(String::from_utf8_lossy(&text).into_owned());
            });
        if let Err(e) = reader {
            tracing::warn!(target: "bots", program = %program.display(), "can't read the bot program's --help: {e}");
        }
    }
    let wait = wait.unwrap_or(HELP_HANG_GUARD);
    let deadline = std::time::Instant::now() + wait;
    let answered = loop {
        match child.try_wait() {
            Ok(Some(_)) => break true,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => break false,
        }
    };
    if !answered {
        let _ = child.kill();
        let _ = child.wait();
        tracing::warn!(target: "bots", program = %program.display(), "the bot program's --help didn't answer: passing it none of --skill, --senses, --no-packs and --radar-px");
        return Takes::default();
    }
    // The program has exited, so its output ends unless something it
    // started still holds it open: then wait no longer than for the program.
    let help = help.recv_timeout(wait).unwrap_or_default();
    let takes = Takes::from_help(&help);
    tracing::info!(target: "bots", program = %program.display(), skill = takes.skill, senses = takes.senses, no_packs = takes.no_packs, radar_px = takes.radar_px, "the bot program's flags");
    takes
}

/// How a bot program ended on its own, for the log and the arena.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    /// Its exit status as the system gives it (`exit status: 101`, `signal:
    /// 9 (SIGKILL)`), told to the arena.
    pub status: String,
    /// The last lines it wrote to its standard error, oldest first, for the
    /// log only: at most [`ENDED_LINES`] lines of at most
    /// [`ENDED_LINE_CHARS`] characters.
    pub output: Vec<String>,
}

/// Lines of a bot program's standard error kept for the log when it ends.
pub const ENDED_LINES: usize = 8;
/// Characters kept of each of those lines.
pub const ENDED_LINE_CHARS: usize = 240;

/// A running bot program.
pub trait BotProcess: Send {
    /// Whether it is still running.
    fn running(&mut self) -> bool;
    /// Stops it.
    fn stop(&mut self);
    /// How it ended, once [`running`](Self::running) is false.
    fn ended(&mut self) -> Ended {
        Ended {
            status: "it ended".into(),
            output: Vec::new(),
        }
    }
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
    /// Which newer flags it takes: `None` until the first bot, when the
    /// launcher asks it ([`probe`]).
    pub takes: Option<Takes>,
    /// How long its `--help` may take ([`probe`]): [`HELP_WAIT`] in a zone;
    /// `None` waits until it exits, so a slow machine is only slower, with
    /// only [`HELP_HANG_GUARD`] against one that never does.
    pub help_wait: Option<std::time::Duration>,
}

impl ProgramLauncher {
    /// A launcher for `program`, as a zone runs it: asked on the first bot,
    /// with [`HELP_WAIT`] for its `--help`.
    pub fn new(program: PathBuf) -> Self {
        Self {
            program,
            takes: None,
            help_wait: Some(HELP_WAIT),
        }
    }
}

/// A bot program: the process and the last lines of its standard error.
struct Child {
    process: std::process::Child,
    tail: std::sync::Arc<std::sync::Mutex<VecDeque<String>>>,
    /// Says when the reader has read the last of the output.
    read: Option<std::sync::mpsc::Receiver<()>>,
}

/// How long a sweep waits for the last lines of a program that ended.
const ENDED_READ_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

impl Child {
    /// Keeps the last [`ENDED_LINES`] lines `process` writes to its piped
    /// standard error, read on a thread of its own so that a program which
    /// writes a lot never blocks on a full pipe.
    fn new(mut process: std::process::Child) -> Self {
        let tail = std::sync::Arc::new(std::sync::Mutex::new(VecDeque::new()));
        let mut read = None;
        if let Some(err) = process.stderr.take() {
            let (done, rx) = std::sync::mpsc::channel();
            let lines = tail.clone();
            let reader = std::thread::Builder::new()
                .name("bot-stderr".into())
                .spawn(move || keep_last_lines(err, &lines, &done));
            if reader.is_ok() {
                read = Some(rx);
            }
        }
        Self {
            process,
            tail,
            read,
        }
    }
}

/// Bytes of one line kept while it is read: enough for [`ENDED_LINE_CHARS`]
/// characters of up to four bytes each. The rest of a longer line, however
/// long and whether it ever ends, is read and dropped.
const LINE_BYTES: usize = ENDED_LINE_CHARS * 4;

/// Reads `from` to its end, keeping its last [`ENDED_LINES`] lines (each cut
/// to [`ENDED_LINE_CHARS`] characters) in `tail`, then says so on `done`.
/// It reads in chunks and holds at most [`LINE_BYTES`] of a line, so output
/// with no line breaks never grows without bound.
fn keep_last_lines(
    from: impl std::io::Read,
    tail: &std::sync::Mutex<VecDeque<String>>,
    done: &std::sync::mpsc::Sender<()>,
) {
    use std::io::BufRead;
    let keep = |line: &[u8]| {
        let line: String = String::from_utf8_lossy(line)
            .trim_end()
            .chars()
            .take(ENDED_LINE_CHARS)
            .collect();
        if let Ok(mut t) = tail.lock() {
            if t.len() == ENDED_LINES {
                t.pop_front();
            }
            t.push_back(line);
        }
    };
    let mut from = std::io::BufReader::new(from);
    let mut line: Vec<u8> = Vec::with_capacity(LINE_BYTES);
    loop {
        let chunk = match from.fill_buf() {
            Ok([]) | Err(_) => break,
            Ok(c) => c,
        };
        let (part, ends) = match chunk.iter().position(|&c| c == b'\n') {
            Some(at) => (&chunk[..at], at + 1),
            None => (chunk, chunk.len()),
        };
        let room = LINE_BYTES - line.len();
        line.extend_from_slice(&part[..part.len().min(room)]);
        let line_ended = ends > part.len();
        from.consume(ends);
        if line_ended {
            keep(&line);
            line.clear();
        }
    }
    if !line.is_empty() {
        keep(&line);
    }
    let _ = done.send(());
}

impl BotProcess for Child {
    fn running(&mut self) -> bool {
        matches!(self.process.try_wait(), Ok(None))
    }

    fn stop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }

    fn ended(&mut self) -> Ended {
        let status = match self.process.try_wait() {
            Ok(Some(s)) => s.to_string(),
            Ok(None) => "still running".into(),
            Err(e) => format!("unknown ({e})"),
        };
        // The program has gone, so its output ends at once, unless something
        // it started still holds it open: wait a moment, never longer.
        if let Some(read) = self.read.take() {
            let _ = read.recv_timeout(ENDED_READ_WAIT);
        }
        let output = self
            .tail
            .lock()
            .map(|t| t.iter().cloned().collect())
            .unwrap_or_default();
        Ended { status, output }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Launcher for ProgramLauncher {
    fn start(&mut self, l: &Launch) -> Result<Box<dyn BotProcess>, String> {
        let wait = self.help_wait;
        let takes = *self.takes.get_or_insert_with(|| probe(&self.program, wait));
        let mut cmd = std::process::Command::new(&self.program);
        cmd.args(launch_args_taking(l, takes))
            .env(PASS_ENV, &l.password);
        // oss-bot logs to its standard error: its last lines are kept, so a
        // program that ends on its own leaves its reason in the log.
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        spawn(&mut cmd)
            .map(|c| Box::new(Child::new(c)) as Box<dyn BotProcess>)
            .map_err(|e| format!("{}: {e}", self.program.display()))
    }
}

/// The bot program's arguments. The pass is not among them (see
/// [`PASS_ENV`]). Every value follows its flag as one separate argument,
/// which oss-bot takes as given, so a value that starts with `-` (an arena
/// named `-x`) is still a value and never read as a flag. The behaviour is
/// `--manoeuvre stationary` (idle), `--fly` (roam), `--chase`, `--patrol
/// x,y;x,y` or `--guard <region>`. The wire's waypoints are tiles; oss-bot's
/// `--patrol` takes pixels, so each goes as its tile's centre
/// (`16 * tile + 8`). Then `--skill <level>`, `--senses <how>` and, when
/// the arena gives its bots a radar range, `--radar-px <pixels>`.
///
/// A bot runs none of the zone's packs. With `--no-packs` it still takes
/// the movement extensions, so the zone grants it `position_rate` and it
/// moves as smoothly as a player; a program without that flag gets
/// `--no-extensions` and sends at the arena's `SendPositionDelay`.
pub fn launch_args(l: &Launch) -> Vec<String> {
    launch_args_taking(l, Takes::ALL)
}

/// [`launch_args`], with only the newer flags the program takes.
pub fn launch_args_taking(l: &Launch, takes: Takes) -> Vec<String> {
    let mut a: Vec<String> = [
        "--server",
        &l.server.to_string(),
        "--name",
        &l.name,
        "--arena",
        &l.arena,
        "--ship",
        &l.ship.to_string(),
        if takes.no_packs {
            "--no-packs"
        } else {
            "--no-extensions"
        },
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    match l.behaviour {
        Behaviour::Idle => a.extend(["--manoeuvre".into(), "stationary".into()]),
        Behaviour::Roam => a.push("--fly".into()),
        Behaviour::Chase => a.push("--chase".into()),
        Behaviour::Patrol => {
            let route = l.route.as_deref().unwrap_or_default();
            let centre = |t: u16| u32::from(t) * 16 + 8;
            let points: Vec<String> = route
                .iter()
                .map(|&(x, y)| format!("{},{}", centre(x), centre(y)))
                .collect();
            a.extend(["--patrol".into(), points.join(";")]);
        }
        Behaviour::Guard => {
            a.extend(["--guard".into(), l.region.clone().unwrap_or_default()]);
        }
    }
    if takes.skill {
        a.extend(["--skill".into(), l.skill.name().into()]);
    }
    if takes.senses {
        a.extend(["--senses".into(), l.senses.name().into()]);
    }
    if takes.radar_px
        && let Some(px) = l.radar_px
    {
        a.extend(["--radar-px".into(), px.to_string()]);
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

/// Where a bot is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Its program is started; not in the arena yet.
    Joining,
    /// In the arena, in its ship.
    Playing,
    /// Stepping aside: spectating until `exit`, then out of the arena.
    Leaving { exit: Ticks },
    /// Out of the arena, no program; comes back at `back` if it should play.
    Waiting { back: Option<Ticks> },
}

struct Bot {
    name: String,
    arena: ArenaId,
    arena_name: String,
    ship: u8,
    behaviour: Behaviour,
    team: u16,
    priority: u8,
    route: Option<Vec<Waypoint>>,
    region: Option<String>,
    /// Its own skill; `None` plays at the arena's.
    skill: Option<Skill>,
    /// Its own senses; `None` has the arena's.
    senses: Option<Senses>,
    /// The player whose `ADD_REQ` added it, for the per-player limit; empty
    /// for a fill bot.
    by: String,
    /// One of the zone's own fill bots (bots 0.5.0), which only the zone
    /// adds, changes and removes. It is never `waiting`: while its first
    /// join is pending it is kept as `Stage::Waiting` with a `back` time, and
    /// shown as `joining`.
    fill: bool,
    stage: Stage,
    pass: Option<(String, Ticks)>,
    pid: Option<PlayerId>,
    process: Option<Box<dyn BotProcess>>,
    /// What its program was started with: skill, senses and radar range.
    /// A program whose values no longer match the arena's settings is
    /// started again ([`sweep`]).
    launched: Option<Played>,
}

/// The values a bot program is started with that the arena's settings can
/// change: its skill, its senses and its radar range.
type Played = (Skill, Senses, Option<u32>);

/// A program whose bot went on its own (its player left the arena or never
/// came) and is out of the list: the module waits until `stop_at` for it to
/// end ([`ENDING_GRACE`] after its bot left; at once for one that never
/// logged in), stops it if it hasn't, then logs how it ended.
struct Ending {
    name: String,
    arena_name: String,
    process: Box<dyn BotProcess>,
    /// When the module stops it if it is still running.
    stop_at: Ticks,
}

/// Ticks a program whose bot left on its own has to end before the module
/// stops it (three seconds).
const ENDING_GRACE: u64 = 300;

impl Bot {
    fn state(&self) -> BotState {
        match self.stage {
            Stage::Joining => BotState::Joining,
            Stage::Playing => BotState::Playing,
            Stage::Leaving { .. } => BotState::Leaving,
            // a fill bot's pending join
            Stage::Waiting { .. } if self.fill => BotState::Joining,
            Stage::Waiting { .. } => BotState::Waiting,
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
    /// Every bot, in the order they were added.
    list: Vec<Bot>,
    /// When each arena with bots last had a pilot.
    seen: Vec<(ArenaId, Ticks)>,
    /// Each arena's match sizes, in increasing order of team.
    matches: Vec<(ArenaId, Vec<MatchSize>)>,
    /// Programs of bots that went on their own, until they end.
    ending: Vec<Ending>,
}

impl Bots {
    fn matches(&self, arena: ArenaId) -> &[MatchSize] {
        self.matches
            .iter()
            .find(|(a, _)| *a == arena)
            .map_or(&[], |(_, m)| m.as_slice())
    }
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

fn packs(zone: &Zone) -> Vec<String> {
    zone.cfg
        .global()
        .get("Bots", "Packs")
        .unwrap_or(DEFAULT_PACKS)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn served(zone: &Zone, pack_id: &str) -> bool {
    packs(zone).iter().any(|p| p == pack_id)
}

/// An arena's `[Bots]` setting, else the global one, else `d`.
fn arena_int(zone: &Zone, arena: ArenaId, key: &str, d: i32, lo: i32, hi: i32) -> i32 {
    let d = zone.cfg.global().get_int("Bots", key, d);
    zone.arenas
        .get(arena)
        .map_or(d, |a| a.cfg.get_int("Bots", key, d))
        .clamp(lo, hi)
}

/// An arena's `[Bots]` text setting, else the global one.
fn arena_text(zone: &Zone, arena: Option<ArenaId>, key: &str) -> Option<String> {
    arena
        .and_then(|a| zone.arenas.get(a))
        .and_then(|a| a.cfg.get("Bots", key))
        .or_else(|| zone.cfg.global().get("Bots", key))
        .map(str::to_owned)
}

/// `on`, `yes`, `true` or `1`, and their opposites; `None` for anything else.
fn switch(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "on" | "yes" | "true" | "1" => Some(true),
        "off" | "no" | "false" | "0" => Some(false),
        _ => None,
    }
}

/// An arena's skill levels: `Bots:Skill` and `Bots:MaxSkill`, arena or
/// global (the zone's own for `None`). A value that is no level is the
/// default (the module warns of it when it loads).
pub fn arena_skills(zone: &Zone, arena: Option<ArenaId>) -> Skills {
    let d = Skills::default();
    let level = |key: &str, d: Skill| {
        arena_text(zone, arena, key)
            .and_then(|v| Skill::parse(&v))
            .unwrap_or(d)
    };
    let max = level("MaxSkill", d.max);
    Skills {
        default: level("Skill", d.default).min(max),
        max,
    }
}

/// An arena's senses: `Bots:Senses` and `Bots:AllowMachine`, arena or
/// global (the zone's own for `None`).
pub fn arena_senses(zone: &Zone, arena: Option<ArenaId>) -> SensesPolicy {
    let d = SensesPolicy::default();
    let default = arena_text(zone, arena, "Senses")
        .and_then(|v| Senses::parse(&v))
        .unwrap_or(d.default);
    let machine = arena_text(zone, arena, "AllowMachine")
        .and_then(|v| switch(&v))
        .unwrap_or(d.machine);
    SensesPolicy::new(default, machine)
}

/// Whether an arena fills its teams with fill bots: `Bots:FillTeams`,
/// arena or global, by default off. A value that is no switch is off.
pub fn fill_teams(zone: &Zone, arena: ArenaId) -> bool {
    arena_text(zone, Some(arena), "FillTeams")
        .and_then(|v| switch(&v))
        .unwrap_or(false)
}

/// The ship of an arena's fill bots: `Bots:FillShip`, 1–8, by default 1.
fn fill_ship(zone: &Zone, arena: ArenaId) -> u8 {
    arena_int(zone, arena, "FillShip", DEFAULT_FILL_SHIP, 1, 8) as u8
}

/// `Bots:FillBehaviour`'s value: `roam` or `chase`; anything else is no
/// fill behaviour (one that needs a route or a region is not allowed).
fn fill_behaviour_value(v: &str) -> Option<Behaviour> {
    match v.trim().to_ascii_lowercase().as_str() {
        "roam" => Some(Behaviour::Roam),
        "chase" => Some(Behaviour::Chase),
        _ => None,
    }
}

/// The behaviour of an arena's fill bots: `Bots:FillBehaviour`, arena or
/// global, by default `roam`.
fn fill_behaviour(zone: &Zone, arena: ArenaId) -> Behaviour {
    arena_text(zone, Some(arena), "FillBehaviour")
        .and_then(|v| fill_behaviour_value(&v))
        .unwrap_or(Behaviour::Roam)
}

/// `Bots:Radar`'s value: `map` is the whole map (the inner `None`), a
/// number from 1 to 16384 that radius in pixels (the inner `Some`);
/// anything else — 0, a negative, over 16384, or not a number — is no
/// range at all, and the outer `None`.
fn radar_value(v: &str) -> Option<Option<u32>> {
    let v = v.trim();
    if v.eq_ignore_ascii_case("map") {
        return Some(None);
    }
    v.parse()
        .ok()
        .filter(|n| (RADAR_RANGE.0..=RADAR_RANGE.1).contains(n))
        .map(Some)
}

/// An arena's hunting range: `Bots:Radar`, arena or global (the zone's own
/// for `None`). The radius in pixels the arena's bots hunt within, or
/// `None` for the whole map. A value that is no range is the whole map,
/// with a warning of a global one when the module loads.
pub fn arena_radar(zone: &Zone, arena: Option<ArenaId>) -> Option<u32> {
    arena_text(zone, arena, "Radar")
        .and_then(|v| radar_value(&v))
        .flatten()
}

/// Warns of a global skill or senses setting the module doesn't read.
fn check_settings(zone: &Zone) {
    let g = zone.cfg.global();
    for key in ["Skill", "MaxSkill"] {
        if let Some(v) = g.get("Bots", key)
            && Skill::parse(v).is_none()
        {
            tracing::warn!(target: "bots", "Bots:{key} {v:?} is not easy, normal, hard or expert: using the default");
        }
    }
    if let Some(v) = g.get("Bots", "Senses")
        && Senses::parse(v).is_none()
    {
        tracing::warn!(target: "bots", "Bots:Senses {v:?} is not human or machine: using human");
    }
    if let Some(v) = g.get("Bots", "AllowMachine")
        && switch(v).is_none()
    {
        tracing::warn!(target: "bots", "Bots:AllowMachine {v:?} is not on or off: using on");
    }
    if let Some(v) = g.get("Bots", "FillTeams")
        && switch(v).is_none()
    {
        tracing::warn!(target: "bots", "Bots:FillTeams {v:?} is not yes or no: using no");
    }
    if let Some(v) = g.get("Bots", "FillBehaviour")
        && fill_behaviour_value(v).is_none()
    {
        tracing::warn!(target: "bots", "Bots:FillBehaviour {v:?} is not roam or chase: using roam");
    }
    if let Some(v) = g.get("Bots", "Radar")
        && radar_value(v).is_none()
    {
        tracing::warn!(target: "bots", radar = %v, "Bots:Radar {v} is not map or a number from 1 to 16384: hunting the whole map");
    }
}

fn global_int(zone: &Zone, key: &str, d: i32, lo: i32, hi: i32) -> i32 {
    zone.cfg.global().get_int("Bots", key, d).clamp(lo, hi)
}

fn arena_max(zone: &Zone, arena: ArenaId) -> u8 {
    arena_int(zone, arena, "Max", DEFAULT_MAX, 0, MAX_BOTS as i32) as u8
}

fn zone_max(zone: &Zone) -> u16 {
    global_int(zone, "MaxTotal", DEFAULT_MAX_TOTAL, 0, i32::from(u16::MAX)) as u16
}

/// `Bots:PerPlayer`, else the spec's recommended value; `None` for no limit.
fn player_max(zone: &Zone, arena: ArenaId) -> Option<u16> {
    let total = zone_max(zone);
    let recommended = u16::from(arena_max(zone, arena)).min(total.div_ceil(2));
    let v = global_int(
        zone,
        "PerPlayer",
        i32::from(recommended),
        0,
        i32::from(u16::MAX),
    );
    (v > 0).then_some(v as u16)
}

fn may_manage(zone: &mut Zone, player: PlayerId) -> bool {
    zone.iface::<dyn Capabilities>()
        .is_some_and(|c| c.has_capability(zone, player, CAP_MANAGE))
}

fn bots(zone: &mut Zone) -> &mut Bots {
    zone.res.get_or_default::<Bots>()
}

/// The limits for one more bot in `arena` from `player`, and how many of
/// the bots counted in them are fill bots, which give way.
fn limits(zone: &mut Zone, arena: ArenaId, player: &str) -> (Limits, FillCount) {
    let arena_limit = arena_max(zone, arena);
    let zone_limit = zone_max(zone);
    let player_limit = player_max(zone, arena);
    let b = bots(zone);
    let count = |f: &dyn Fn(&Bot) -> bool| b.list.iter().filter(|x| f(x)).count() as u16;
    let limits = Limits {
        arena_limit,
        zone_limit,
        player_limit,
        arena_bots: count(&|x| x.arena == arena),
        zone_bots: b.list.len() as u16,
        player_bots: count(&|x| !x.fill && spec::same_name(&x.by, player)),
    };
    let fill = FillCount {
        arena: count(&|x| x.fill && x.arena == arena),
        zone: count(&|x| x.fill),
    };
    (limits, fill)
}

/// What the limits say about one more bot in `arena` from `player`.
fn room(zone: &mut Zone, arena: ArenaId, player: &str) -> spec::Room {
    let (l, f) = limits(zone, arena, player);
    spec::room_with_fill(l, f)
}

/// Makes room for one more bot a player adds to `arena`, which the limits
/// allow once fill bots are left out: while the arena, or the zone, has as
/// many bots as its limit with its fill bots counted, a fill bot is taken
/// out at once, a `leaving` one if there is one, else any, each time the one
/// added last (for the zone, in whichever arena). Returns the arenas that
/// lost one.
fn make_room(zone: &mut Zone, arena: ArenaId) -> Vec<ArenaId> {
    let mut aside = SetAside::default();
    let out = make_room_aside(zone, arena, &mut aside);
    aside.retire(zone);
    out
}

/// [`make_room`], setting the fill bots it takes out `aside` (still running)
/// instead of removing them.
fn make_room_aside(zone: &mut Zone, arena: ArenaId, aside: &mut SetAside) -> Vec<ArenaId> {
    let arena_limit = usize::from(arena_max(zone, arena));
    let zone_limit = usize::from(zone_max(zone));
    let mut out = Vec::new();
    loop {
        let b = bots(zone);
        let here = b.list.iter().filter(|x| x.arena == arena).count();
        let in_arena = here >= arena_limit;
        if !in_arena && b.list.len() < zone_limit {
            break;
        }
        let pick = |leaving: bool| {
            (0..b.list.len()).rev().find(|&i| {
                let x = &b.list[i];
                x.fill
                    && (!in_arena || x.arena == arena)
                    && matches!(x.stage, Stage::Leaving { .. }) == leaving
            })
        };
        let Some(i) = pick(true).or_else(|| pick(false)) else {
            break;
        };
        let (name, a) = (b.list[i].name.clone(), b.list[i].arena);
        tracing::info!(target: "bots", bot = %name, arena = a.0, "a fill bot gives way to a bot a player added");
        aside.take(zone, i);
        if !out.contains(&a) {
            out.push(a);
        }
    }
    out
}

/// Fill bots taken out of the list for a bot a player adds, each with the
/// place it held, still running until [`SetAside::retire`] removes them for
/// good or [`SetAside::put_back`] returns them as they were.
#[derive(Default)]
struct SetAside(Vec<(usize, Bot)>);

impl SetAside {
    /// Takes the bot at `i` out of the list.
    fn take(&mut self, zone: &mut Zone, i: usize) {
        let bot = bots(zone).list.remove(i);
        self.0.push((i, bot));
    }

    /// Removes the bots set aside, as [`remove_where`] does.
    fn retire(self, zone: &mut Zone) {
        let gone = self.0.into_iter().map(|(_, b)| b).collect();
        retire(zone, true, gone);
    }

    /// Puts the bots set aside back where each was, last taken first, so
    /// the list is as it was before the first.
    fn put_back(self, zone: &mut Zone) {
        for (i, bot) in self.0.into_iter().rev() {
            tracing::info!(target: "bots", bot = %bot.name, arena = %bot.arena_name, "a fill bot stays: the bot added did not start");
            let list = &mut bots(zone).list;
            let i = i.min(list.len());
            list.insert(i, bot);
        }
    }
}

/// A random whole number of seconds in `range`, in ticks, from now.
fn after(zone: &mut Zone, range: (u32, u32)) -> Ticks {
    let n = range.0
        + zone
            .res
            .get_or_default::<Prng>()
            .below(range.1 - range.0 + 1);
    Ticks(zone.now().0 + u64::from(n) * 100)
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
    let max = room(zone, arena, "").max;
    let sensing = arena_senses(zone, Some(arena));
    let fill_teams = fill_teams(zone, arena);
    let b = bots(zone);
    // each bot's own skill, 0 for the arena's, and the senses it has now;
    // the bots players added in the order they were added, then the fill
    // bots in the order the zone added them
    let entries = b
        .list
        .iter()
        .filter(|b| b.arena == arena && !b.fill)
        .chain(b.list.iter().filter(|b| b.arena == arena && b.fill))
        .take(MAX_BOTS)
        .map(|b| BotEntry {
            state: b.state(),
            ship: b.ship,
            behaviour: b.behaviour,
            team: b.team,
            priority: b.priority,
            name: b.name.clone(),
            skill: Some(b.skill.map_or(spec::Skill::Default, |k| {
                spec::Skill::from_name(k.name()).unwrap_or(spec::Skill::Default)
            })),
            senses: Some(match sensing.of(b.senses) {
                Senses::Human => spec::Senses::Human,
                Senses::Machine => spec::Senses::Machine,
            }),
            fill: Some(b.fill),
        })
        .collect();
    BotsMessage::List {
        manage,
        max,
        senses: spec::ArenaSenses {
            default: match sensing.default {
                Senses::Human => spec::Senses::Human,
                Senses::Machine => spec::Senses::Machine,
            },
            machine: sensing.machine,
        },
        fill_teams,
        bots: entries,
        matches: b.matches(arena).to_vec(),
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

/// Tells everyone in `arena` why bots left it, as an arena message, which
/// every client shows, the pack or not.
fn tell(zone: &mut Zone, arena: ArenaId, text: &str) {
    if let Some(chat) = zone.iface::<dyn super::chat::Chat>() {
        chat.send_arena_message(zone, arena, text);
    }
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
            .insert(LauncherSlot(Some(Box::new(ProgramLauncher::new(program)))));
    }
    let slot = zone.res.get_mut::<LauncherSlot>().expect("just set");
    slot.0.as_mut().expect("just set").start(l)
}

/// Starts the program of the bot at `i` with a new pass: it is `joining`.
fn start(zone: &mut Zone, i: usize) -> Result<(), String> {
    let server = server_addr(zone).ok_or("no address for bots to connect to: set Bots:Server")?;
    let password = new_pass();
    let (arena, asked_skill, asked_senses) = {
        let b = &bots(zone).list[i];
        (b.arena, b.skill, b.senses)
    };
    let skill = arena_skills(zone, Some(arena)).of(asked_skill);
    let senses = arena_senses(zone, Some(arena)).of(asked_senses);
    let radar = arena_radar(zone, Some(arena));
    let l = {
        let b = &bots(zone).list[i];
        Launch {
            server,
            name: b.name.clone(),
            password: password.clone(),
            arena: b.arena_name.clone(),
            ship: b.ship,
            behaviour: b.behaviour,
            route: b.route.clone(),
            region: b.region.clone(),
            skill,
            senses,
            radar_px: radar,
        }
    };
    let process = launch(zone, &l)?;
    let now = zone.now();
    let b = &mut bots(zone).list[i];
    b.process = Some(process);
    b.launched = Some((skill, senses, radar));
    b.pass = Some((password, now));
    b.pid = None;
    b.stage = Stage::Joining;
    Ok(())
}

/// Takes the bot at `i` out of the arena and the zone, keeping it: its
/// program stops and its pass lapses.
fn park(zone: &mut Zone, i: usize) {
    let pid = {
        let b = &mut bots(zone).list[i];
        b.stop();
        b.pass = None;
        b.stage = Stage::Waiting { back: None };
        b.pid.take()
    };
    if let Some(pid) = pid
        && zone.players.get(pid).is_some()
    {
        super::core::kick(zone, pid);
    }
}

/// The arena's pilots on each team: players who are not bots, in a ship.
fn pilots(zone: &Zone, arena: ArenaId, except: Option<PlayerId>) -> Vec<(u16, u32)> {
    let mut out: Vec<(u16, u32)> = Vec::new();
    for p in zone.players.in_arena(arena) {
        if Some(p.id) == except || p.ship == Ship::SPEC || p.ext.get::<BotMark>().is_some() {
            continue;
        }
        match out.iter_mut().find(|(t, _)| *t == p.freq) {
            Some(e) => e.1 += 1,
            None => out.push((p.freq, 1)),
        }
    }
    out
}

/// Whether each of the bots players added to `arena` (indices into the
/// list) should play now. Fill bots are placed by [`fill_arena`].
fn placement(zone: &mut Zone, arena: ArenaId, except: Option<PlayerId>) -> Vec<(usize, bool)> {
    let pilots = pilots(zone, arena, except);
    let b = bots(zone);
    let idx: Vec<usize> = (0..b.list.len())
        .filter(|&i| b.list[i].arena == arena && !b.list[i].fill)
        .collect();
    let seats: Vec<Seat> = idx
        .iter()
        .map(|&i| Seat {
            team: b.list[i].team,
            priority: b.list[i].priority,
        })
        .collect();
    let matches = b.matches(arena);
    let play = spec::who_plays(
        &seats,
        |t| matches.iter().find(|m| m.team == t).map(|m| m.size),
        |t| pilots.iter().find(|p| p.0 == t).map_or(0, |p| p.1),
    );
    idx.into_iter().zip(play).collect()
}

/// Places `arena`'s bots again (making room for pilots), leaving out
/// `except`, a player on their way out. Whether a bot's state changed.
fn place(zone: &mut Zone, arena: ArenaId, except: Option<PlayerId>) -> bool {
    let mut changed = false;
    for (i, play) in placement(zone, arena, except) {
        let (stage, pid, ship, team) = {
            let b = &bots(zone).list[i];
            (b.stage, b.pid, Ship(b.ship - 1), b.team)
        };
        match (stage, play) {
            (Stage::Playing, false) => {
                let exit = after(zone, LEAVE_SECONDS);
                bots(zone).list[i].stage = Stage::Leaving { exit };
                if let Some(pid) = pid {
                    let spec_freq = zone.arenas.get(arena).map_or(0, super::arenaman::spec_freq);
                    game::set_ship_and_freq(zone, pid, Ship::SPEC, spec_freq);
                }
                changed = true;
            }
            (Stage::Joining, false) => {
                park(zone, i);
                changed = true;
            }
            (Stage::Leaving { .. }, true) => {
                bots(zone).list[i].stage = Stage::Playing;
                if let Some(pid) = pid {
                    game::set_ship_and_freq(zone, pid, ship, team);
                }
                changed = true;
            }
            (Stage::Waiting { back: None }, true) => {
                let back = after(zone, BACK_SECONDS);
                bots(zone).list[i].stage = Stage::Waiting { back: Some(back) };
            }
            (Stage::Waiting { back: Some(_) }, false) => {
                bots(zone).list[i].stage = Stage::Waiting { back: None };
            }
            _ => {}
        }
    }
    fill_arena(zone, arena, except) || changed
}

/// Fills `arena`'s teams with fill bots ([`spec::fill`]), after its added
/// bots are placed: surplus ones step aside or go, `leaving` ones wanted
/// again go back, and new ones are added, each to join 3 to 15 seconds
/// later. While the zone can't start bots it adds none. Whether a bot's
/// state changed.
fn fill_arena(zone: &mut Zone, arena: ArenaId, except: Option<PlayerId>) -> bool {
    let pilots = pilots(zone, arena, except);
    let on = fill_teams(zone, arena);
    // while no bot can start, none is added; the rest goes on as usual
    let can_add = can_start(zone);
    let limits = FillLimits {
        arena_limit: arena_max(zone, arena),
        zone_limit: zone_max(zone),
        zone_other: bots(zone)
            .list
            .iter()
            .filter(|b| b.arena != arena)
            .count()
            .min(usize::from(u16::MAX)) as u16,
    };
    let (ship, behaviour) = (fill_ship(zone, arena), fill_behaviour(zone, arena));
    let b = bots(zone);
    let seats: Vec<Seat> = b
        .list
        .iter()
        .filter(|x| x.arena == arena && !x.fill)
        .map(|x| Seat {
            team: x.team,
            priority: x.priority,
        })
        .collect();
    let fills: Vec<(String, FillBot)> = b
        .list
        .iter()
        .filter(|x| x.arena == arena && x.fill)
        .map(|x| {
            (
                x.name.clone(),
                FillBot {
                    team: x.team,
                    state: x.state(),
                },
            )
        })
        .collect();
    if !on && fills.is_empty() {
        return false;
    }
    let fill_bots: Vec<FillBot> = fills.iter().map(|f| f.1).collect();
    let r = spec::fill(on, &seats, &fill_bots, b.matches(arena), &pilots, limits);
    let mut changed = false;
    let spec_freq = zone.arenas.get(arena).map_or(0, super::arenaman::spec_freq);
    for ((name, _), action) in fills.iter().zip(&r.actions) {
        let Some(i) = bots(zone)
            .list
            .iter()
            .position(|x| x.fill && x.name == *name)
        else {
            continue;
        };
        match action {
            FillAction::Keep => {}
            FillAction::Leave => {
                let exit = after(zone, LEAVE_SECONDS);
                let pid = {
                    let x = &mut bots(zone).list[i];
                    x.stage = Stage::Leaving { exit };
                    x.pid
                };
                if let Some(pid) = pid {
                    game::set_ship_and_freq(zone, pid, Ship::SPEC, spec_freq);
                }
                changed = true;
            }
            FillAction::Back => {
                let (pid, ship, team) = {
                    let x = &mut bots(zone).list[i];
                    x.stage = Stage::Playing;
                    (x.pid, Ship(x.ship - 1), x.team)
                };
                if let Some(pid) = pid {
                    game::set_ship_and_freq(zone, pid, ship, team);
                }
                changed = true;
            }
            FillAction::Remove => {
                tracing::info!(target: "bots", bot = %name, arena = arena.0, "fill bot removed");
                remove_where(zone, true, |x| x.fill && x.name == *name);
                changed = true;
            }
        }
    }
    let Some(arena_name) = zone.arenas.get(arena).map(|a| a.name.clone()) else {
        return changed;
    };
    if !can_add {
        return changed;
    }
    'teams: for &(team, n) in &r.add {
        for _ in 0..n {
            let Some(name) = NAMES
                .iter()
                .copied()
                .find(|n| !name_taken(zone, n))
                .map(str::to_owned)
            else {
                tracing::warn!(target: "bots", arena = %arena_name, "no free name for a fill bot");
                break 'teams;
            };
            let back = after(zone, BACK_SECONDS);
            tracing::info!(target: "bots", bot = %name, arena = %arena_name, ship, team, "fill bot added");
            bots(zone).list.push(Bot {
                name,
                arena,
                arena_name: arena_name.clone(),
                ship,
                behaviour,
                team,
                priority: 1,
                route: None,
                region: None,
                skill: None,
                senses: None,
                by: String::new(),
                fill: true,
                stage: Stage::Waiting { back: Some(back) },
                pass: None,
                pid: None,
                process: None,
                launched: None,
            });
            changed = true;
        }
    }
    changed
}

/// Places `arena`'s bots again and sends the new `LIST` if a state changed.
fn replace(zone: &mut Zone, arena: ArenaId, except: Option<PlayerId>) {
    if place(zone, arena, except) {
        announce(zone, arena);
    }
}

/// The spectators' team is no bot's.
fn spectators(zone: &Zone, arena: ArenaId, team: u16) -> bool {
    zone.arenas
        .get(arena)
        .is_some_and(|a| super::arenaman::spec_freq(a) == team)
}

/// What an `ADD_REQ` asked for.
struct Ask {
    ship: u8,
    behaviour: Behaviour,
    team: u16,
    priority: u8,
    name: String,
    route: Option<Vec<Waypoint>>,
    region: Option<String>,
    skill: Option<spec::Skill>,
    senses: Option<spec::Senses>,
}

/// A bot's own skill from the pack's byte: none for `default`, else capped
/// to the arena's `MaxSkill`.
fn own_skill(zone: &Zone, arena: ArenaId, k: spec::Skill) -> Option<Skill> {
    let k = Skill::parse(k.name())?;
    Some(k.min(arena_skills(zone, Some(arena)).max))
}

/// A bot's own senses from the pack's byte: none for `default`, and human
/// in place of machine where the arena allows no machine senses.
fn own_senses(zone: &Zone, arena: ArenaId, s: spec::Senses) -> Option<Senses> {
    let s = Senses::parse(s.name())?;
    arena_senses(zone, Some(arena)).allowed(Some(s))
}

fn on_add(zone: &mut Zone, player: PlayerId, arena: ArenaId, pack_id: &str, ask: Ask) {
    let req = kind::ADD_REQ;
    let by = zone
        .players
        .get(player)
        .map(|p| p.name.clone())
        .unwrap_or_default();
    let room = room(zone, arena, &by);
    if room.add != code::DONE {
        result(zone, player, pack_id, req, room.add, None);
        return;
    }
    // Names before the bot itself, as the spec orders them: an empty name
    // is refused here only if no name is free and no fill bot holds one to
    // give up; the name is taken after the region check below.
    if ask.name.is_empty() {
        let free = NAMES.iter().any(|n| !name_taken(zone, n));
        if !free && fill_name_holder(zone).is_none() {
            result(zone, player, pack_id, req, code::NAME_TAKEN, None);
            return;
        }
    } else {
        if spec::check_name(&ask.name).is_err() {
            result(zone, player, pack_id, req, code::BAD_NAME, None);
            return;
        }
        if name_taken(zone, &ask.name) {
            result(zone, player, pack_id, req, code::NAME_TAKEN, None);
            return;
        }
    }
    // oss-bot trims the region it is given; judge and keep the same name.
    let region = ask.region.map(|r| r.trim().to_owned());
    if let Some(region) = &region {
        let known = super::mapdata::arena_map(zone, arena)
            .is_some_and(|m| m.regions.iter().any(|r| r.name == *region));
        if !known {
            result(zone, player, pack_id, req, code::NO_SUCH_REGION, None);
            return;
        }
    }
    // Every check that can refuse comes first. The fill bots that give a
    // name or make room are only set aside, still running, until the new
    // bot is in: a request refused after that (its program fails to start)
    // puts them back as they were.
    let Some(arena_name) = zone.arenas.get(arena).map(|a| a.name.clone()) else {
        return;
    };
    let mut aside = SetAside::default();
    let mut gave_name: Option<ArenaId> = None;
    let name = if ask.name.is_empty() {
        let free = NAMES
            .iter()
            .copied()
            .find(|n| !name_taken(zone, n))
            .map(str::to_owned);
        match free.or_else(|| {
            take_fill_name(zone, &mut aside).map(|(n, a)| {
                gave_name = Some(a);
                n
            })
        }) {
            Some(n) => n,
            None => {
                result(zone, player, pack_id, req, code::NAME_TAKEN, None);
                return;
            }
        }
    } else {
        ask.name
    };
    let skill = ask.skill.and_then(|k| own_skill(zone, arena, k));
    let senses = ask.senses.and_then(|s| own_senses(zone, arena, s));
    let mut gave_way = make_room_aside(zone, arena, &mut aside);
    if let Some(a) = gave_name
        && !gave_way.contains(&a)
    {
        gave_way.push(a);
    }
    tracing::info!(target: "bots", bot = %name, arena = %arena_name, ship = ask.ship, team = ask.team, priority = ask.priority, by = %by, "bot added");
    bots(zone).list.push(Bot {
        name,
        arena,
        arena_name,
        ship: ask.ship,
        behaviour: ask.behaviour,
        team: ask.team,
        priority: ask.priority,
        route: ask.route,
        region,
        skill,
        senses,
        by,
        fill: false,
        stage: Stage::Waiting { back: None },
        pass: None,
        pid: None,
        process: None,
        launched: None,
    });
    let i = bots(zone).list.len() - 1;
    // A new bot that is to play starts at once; others it displaces step
    // aside as `place` says.
    let plays = placement(zone, arena, None)
        .iter()
        .any(|&(k, p)| k == i && p);
    if plays && let Err(e) = start(zone, i) {
        tracing::warn!(target: "bots", "can't start a bot: {e}");
        bots(zone).list.pop();
        aside.put_back(zone);
        result(zone, player, pack_id, req, code::UNAVAILABLE, None);
        return;
    }
    aside.retire(zone);
    result(zone, player, pack_id, req, code::DONE, None);
    place(zone, arena, None);
    announce(zone, arena);
    for a in gave_way.into_iter().filter(|&a| a != arena) {
        changed(zone, a);
    }
}

/// For a bot added without a name when every one of [`NAMES`] is taken: a
/// fill bot holding one gives it up, a `leaving` one if there is one, else
/// the one added last, in any arena, and is set `aside`. Its name and the
/// arena it left.
fn take_fill_name(zone: &mut Zone, aside: &mut SetAside) -> Option<(String, ArenaId)> {
    let i = fill_name_holder(zone)?;
    let b = bots(zone);
    let (name, arena) = (b.list[i].name.clone(), b.list[i].arena);
    tracing::info!(target: "bots", bot = %name, arena = arena.0, "a fill bot gives its name to a bot a player added");
    aside.take(zone, i);
    Some((name, arena))
}

/// The fill bot [`take_fill_name`] would take a name from: a `leaving` one
/// holding one of [`NAMES`] if there is one, else the one added last. Its
/// index in the list; nothing is changed.
fn fill_name_holder(zone: &mut Zone) -> Option<usize> {
    let b = bots(zone);
    let held = |leaving: bool| {
        (0..b.list.len()).rev().find(|&i| {
            let x = &b.list[i];
            x.fill
                && NAMES.contains(&x.name.as_str())
                && matches!(x.stage, Stage::Leaving { .. }) == leaving
        })
    };
    held(true).or_else(|| held(false))
}

/// After a change a request made: places the arena's bots again and sends
/// everyone the new `LIST`.
fn changed(zone: &mut Zone, arena: ArenaId) {
    place(zone, arena, None);
    announce(zone, arena);
}

/// A `SET_REQ`'s team and priority. Code 6 for a fill bot, which only the
/// zone changes.
fn on_set(zone: &mut Zone, arena: ArenaId, name: &str, team: u16, priority: u8) -> u8 {
    let Some(i) = bots(zone)
        .list
        .iter()
        .position(|b| b.arena == arena && !b.fill && spec::same_name(&b.name, name))
    else {
        return code::NO_SUCH_BOT;
    };
    let (playing, pid, ship) = {
        let b = &mut bots(zone).list[i];
        b.team = team;
        b.priority = priority;
        (b.stage == Stage::Playing, b.pid, Ship(b.ship - 1))
    };
    if playing && let Some(pid) = pid {
        game::set_ship_and_freq(zone, pid, ship, team);
    }
    code::DONE
}

/// Gives a bot its skill and senses as a `set` left them. When what it
/// plays with changes and its program runs, it steps out and comes back
/// with a new program that has them, as a waiting bot does.
fn set_play(
    zone: &mut Zone,
    arena: ArenaId,
    name: &str,
    skill: Option<Skill>,
    senses: Option<Senses>,
) {
    let Some(i) = bots(zone)
        .list
        .iter()
        .position(|b| b.arena == arena && !b.fill && spec::same_name(&b.name, name))
    else {
        return;
    };
    let (skills, sensing) = (
        arena_skills(zone, Some(arena)),
        arena_senses(zone, Some(arena)),
    );
    let (before, running) = {
        let b = &bots(zone).list[i];
        (
            (skills.of(b.skill), sensing.of(b.senses)),
            matches!(b.stage, Stage::Joining | Stage::Playing),
        )
    };
    {
        let b = &mut bots(zone).list[i];
        b.skill = skill;
        b.senses = senses;
    }
    if !running || before == (skills.of(skill), sensing.of(senses)) {
        return;
    }
    // out now; the placement that follows brings it back in 3 to 15
    // seconds with a new program
    park(zone, i);
}

fn on_match(zone: &mut Zone, arena: ArenaId, team: u16, size: u8) -> u8 {
    let b = bots(zone);
    let pos = match b.matches.iter().position(|(a, _)| *a == arena) {
        Some(p) => p,
        None => {
            b.matches.push((arena, Vec::new()));
            b.matches.len() - 1
        }
    };
    let list = &mut b.matches[pos].1;
    let at = list.iter().position(|m| m.team == team);
    match (at, size) {
        (Some(k), 0) => {
            list.remove(k);
        }
        (None, 0) => {}
        (Some(k), s) => list[k].size = s,
        (None, _) if list.len() >= MAX_MATCHES => return code::TOO_MANY_MATCHES,
        (None, s) => {
            let k = list.partition_point(|m| m.team < team);
            list.insert(k, MatchSize { team, size: s });
        }
    }
    if b.matches[pos].1.is_empty() {
        b.matches.remove(pos);
    }
    code::DONE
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
    retire(zone, kick, gone)
}

/// Stops the bots `gone`, already out of the list, kicking each that is in
/// the zone if `kick`. The arenas they were in.
fn retire(zone: &mut Zone, kick: bool, gone: Vec<Bot>) -> Vec<ArenaId> {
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

/// The `RESULT` request byte of a request.
fn request_kind(m: &BotsMessage) -> u8 {
    match m {
        BotsMessage::ListReq => kind::LIST_REQ,
        BotsMessage::AddReq { .. } => kind::ADD_REQ,
        BotsMessage::RemoveReq { .. } => kind::REMOVE_REQ,
        BotsMessage::RemoveAllReq => kind::REMOVE_ALL_REQ,
        BotsMessage::SetReq { .. } => kind::SET_REQ,
        BotsMessage::MatchReq { .. } => kind::MATCH_REQ,
        BotsMessage::List { .. } => kind::LIST,
        BotsMessage::Result { .. } => kind::RESULT,
    }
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
            // A request the server can't decode counts toward the burst too.
            if let Some(arena) = ev.arena {
                let _ = take_request(zone, player, arena);
            }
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
    let req = request_kind(&msg);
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
    let team = match &msg {
        BotsMessage::AddReq { team, .. }
        | BotsMessage::SetReq { team, .. }
        | BotsMessage::MatchReq { team, .. } => Some(*team),
        _ => None,
    };
    if team.is_some_and(|t| spectators(zone, arena, t)) {
        result(zone, player, &ev.pack_id, req, code::BAD_TEAM, None);
        return;
    }
    let c = match msg {
        BotsMessage::ListReq => {
            let m = list_for(zone, player, arena);
            if let Ok(b) = m.encode() {
                extension::send_data(zone, player, &ev.pack_id, &b);
            }
            return;
        }
        BotsMessage::AddReq {
            ship,
            behaviour,
            team,
            priority,
            name,
            route,
            region,
            skill,
            senses,
        } => {
            let ask = Ask {
                ship,
                behaviour,
                team,
                priority,
                name,
                route,
                region,
                skill,
                senses,
            };
            on_add(zone, player, arena, &ev.pack_id, ask);
            return;
        }
        BotsMessage::RemoveReq { name } => {
            // a fill bot is code 6 too: only the zone removes one
            let gone = remove_where(zone, true, |b| {
                b.arena == arena && !b.fill && spec::same_name(&b.name, &name)
            });
            if gone.is_empty() {
                code::NO_SUCH_BOT
            } else {
                code::DONE
            }
        }
        BotsMessage::RemoveAllReq => {
            // leaves the fill bots; the placement after fills the arena
            let _ = remove_where(zone, true, |b| b.arena == arena && !b.fill);
            code::DONE
        }
        BotsMessage::SetReq {
            name,
            team,
            priority,
            skill,
            senses,
        } => {
            let c = on_set(zone, arena, &name, team, priority);
            if c == code::DONE && (skill.is_some() || senses.is_some()) {
                let now = bots(zone)
                    .list
                    .iter()
                    .find(|b| b.arena == arena && spec::same_name(&b.name, &name))
                    .map(|b| (b.skill, b.senses));
                if let Some((own_k, own_s)) = now {
                    // a byte the request doesn't have leaves the bot's own
                    let k = skill.map_or(own_k, |k| own_skill(zone, arena, k));
                    let s = senses.map_or(own_s, |s| own_senses(zone, arena, s));
                    set_play(zone, arena, &name, k, s);
                }
            }
            c
        }
        BotsMessage::MatchReq { team, size } => on_match(zone, arena, team, size),
        BotsMessage::List { .. } | BotsMessage::Result { .. } => return,
    };
    result(zone, player, &ev.pack_id, req, c, None);
    if c == code::DONE {
        changed(zone, arena);
    }
}

fn on_action(zone: &mut Zone, ev: &PlayerAction) {
    let arena = ev
        .arena
        .or_else(|| zone.players.get(ev.player).and_then(|p| p.arena));
    match ev.action {
        Action::EnterArena => {
            let Some(arena) = ev.arena else { return };
            let ours = bots(zone)
                .list
                .iter_mut()
                .find(|b| b.pid == Some(ev.player) && b.arena == arena)
                .map(|b| {
                    if b.stage == Stage::Joining {
                        b.stage = Stage::Playing;
                    }
                    (Ship(b.ship - 1), b.team)
                });
            if let Some((ship, team)) = ours {
                // A bot program may ask for its ship as it enters, and the
                // arena's frequency manager then picks its team: put it where
                // it was asked for. One stepping aside (back in a recycled
                // arena) is sent on to the spectators by `on_ship_freq`.
                game::set_ship_and_freq(zone, ev.player, ship, team);
                announce(zone, arena);
            }
            replace(zone, arena, None);
        }
        Action::LeaveArena | Action::Disconnect => {
            let pid = ev.player;
            // A recycled arena (`?recyclearena`, an owner's restart) sends
            // everyone out and straight back in: its bots, programs and all,
            // stay and enter it again. Leaving it places nobody; each entry
            // places the arena's bots again, as any entry does.
            if ev.action == Action::LeaveArena
                && let Some(arena) = arena
                && super::arenaman::resurrecting(zone, arena)
            {
                return;
            }
            let lost = bots(zone)
                .list
                .iter_mut()
                .find(|b| b.pid == Some(pid))
                .map(|b| {
                    (
                        b.name.clone(),
                        b.arena,
                        b.arena_name.clone(),
                        b.process.take(),
                    )
                });
            // Already on its way out: no kick from inside its own leave.
            let gone = remove_where(zone, false, |b| b.pid == Some(pid));
            if let Some((name, arena, arena_name, process)) = lost {
                // The module takes a bot's player away from it before it
                // stops a bot itself, so this one went on its own: its
                // connection dropped or its program left the arena.
                tracing::warn!(target: "bots", bot = %name, arena = %arena_name, action = ?ev.action, "a bot left the arena on its own; it is removed");
                tell(
                    zone,
                    arena,
                    &format!("Bot {name} left the arena unexpectedly and was removed."),
                );
                // A program that logs out before it exits (oss-bot does
                // on a socket error): give it a moment to end, so how it
                // ended reaches the log.
                if let Some(process) = process {
                    let stop_at = zone.now() + ENDING_GRACE;
                    bots(zone).ending.push(Ending {
                        name,
                        arena_name,
                        process,
                        stop_at,
                    });
                }
            }
            for a in &gone {
                place(zone, *a, Some(pid));
                announce(zone, *a);
            }
            if gone.is_empty()
                && let Some(arena) = arena
            {
                replace(zone, arena, Some(pid));
            }
        }
        _ => {}
    }
}

/// Holds a bot to the ship and team it plays with (or to spectating while it
/// steps aside), and places the arena's bots again when a pilot changes ship
/// or team.
fn on_ship_freq(zone: &mut Zone, ev: &ShipFreqChange) {
    let ours = bots(zone)
        .list
        .iter()
        .find(|b| b.pid == Some(ev.player))
        .map(|b| (b.stage, Ship(b.ship - 1), b.team));
    match ours {
        Some((Stage::Leaving { .. }, ..)) => {
            if ev.ship != Ship::SPEC {
                let spec_freq = zone
                    .arenas
                    .get(ev.arena)
                    .map_or(0, super::arenaman::spec_freq);
                game::set_ship_and_freq(zone, ev.player, Ship::SPEC, spec_freq);
            }
        }
        Some((_, ship, team)) => {
            if ev.ship != ship || ev.freq != team {
                game::set_ship_and_freq(zone, ev.player, ship, team);
            }
        }
        None => {
            if ev.ship != ev.old_ship || ev.freq != ev.old_freq {
                replace(zone, ev.arena, None);
            }
        }
    }
}

/// A destroyed arena takes its bots (waiting ones too) and its match sizes
/// with it: a later arena of the same name is a new one.
fn on_arena(zone: &mut Zone, ev: &ArenaAction) {
    // an arena restarting (recycled) keeps its bots: they enter it again
    if ev.action == ArenaActionKind::Destroy && !super::arenaman::resurrecting(zone, ev.arena) {
        let _ = remove_where(zone, true, |b| b.arena == ev.arena);
        let b = bots(zone);
        b.matches.retain(|(a, _)| *a != ev.arena);
        b.seen.retain(|(a, _)| *a != ev.arena);
    }
}

/// Logs how each program in `ending` ended, once it has, and stops those
/// still running at their `stop_at`.
fn finish_endings(zone: &mut Zone, now: Ticks) {
    let mut done = Vec::new();
    let ending = &mut bots(zone).ending;
    let mut i = 0;
    while i < ending.len() {
        let e = &mut ending[i];
        let stopped = if !e.process.running() {
            false
        } else if now.0 >= e.stop_at.0 {
            e.process.stop();
            true
        } else {
            i += 1;
            continue;
        };
        let mut e = ending.swap_remove(i);
        done.push((e.name, e.arena_name, stopped, e.process.ended()));
    }
    for (name, arena_name, stopped, how) in done {
        // `?` escapes the output, which may quote players' chat.
        if stopped {
            tracing::warn!(target: "bots", bot = %name, arena = %arena_name, status = %how.status, output = ?how.output, "the program of a bot that went on its own was still running; stopped");
        } else {
            tracing::warn!(target: "bots", bot = %name, arena = %arena_name, status = %how.status, output = ?how.output, "the program of a bot that went on its own ended");
        }
    }
}

/// Brings each running arena's bots up to its settings as they are now, for
/// example after `?recyclearena` re-read them: a program started with
/// another skill, senses or radar range than the arena gives its bot now
/// starts again, as a changed skill does (a fill bot is removed instead, and
/// the arena filled again), and the arena's teams are filled again by its
/// fill settings and limits. A lowered `Bots:Max` never removes bots players
/// added: they stay, and `ADD_REQ` is refused until there is room; fill bots
/// over it go, as [`spec::fill`] says. Returns the arenas whose bots
/// changed.
fn apply_settings(zone: &mut Zone) -> Vec<ArenaId> {
    let mut arenas: Vec<ArenaId> = {
        let b = bots(zone);
        b.list
            .iter()
            .map(|b| b.arena)
            .chain(b.matches.iter().map(|(a, _)| *a))
            .collect()
    };
    arenas.sort_by_key(|a| a.0);
    arenas.dedup();
    arenas.retain(|&a| {
        zone.arenas.get(a).map(|a| a.status) == Some(crate::arena::ArenaStatus::Running)
    });
    let mut changed = Vec::new();
    for arena in arenas {
        let (skills, sensing, radar) = (
            arena_skills(zone, Some(arena)),
            arena_senses(zone, Some(arena)),
            arena_radar(zone, Some(arena)),
        );
        let stale: Vec<usize> = (0..bots(zone).list.len())
            .filter(|&i| {
                let b = &bots(zone).list[i];
                let wanted: Played = (skills.of(b.skill), sensing.of(b.senses), radar);
                b.arena == arena
                    && matches!(b.stage, Stage::Joining | Stage::Playing)
                    && b.process.is_some()
                    && b.launched.is_some_and(|l| l != wanted)
            })
            .collect();
        if !stale.is_empty() {
            let mut gone = Vec::new();
            for &i in &stale {
                let (name, fill) = {
                    let b = &bots(zone).list[i];
                    (b.name.clone(), b.fill)
                };
                if fill {
                    // never waiting: out, and the arena filled again
                    tracing::info!(target: "bots", bot = %name, arena = arena.0, "the arena's skill, senses or radar changed; the fill bot is replaced");
                    gone.push(name);
                    continue;
                }
                tracing::info!(target: "bots", bot = %name, arena = arena.0, "the arena's skill, senses or radar changed; the bot's program starts again");
                // out now; the placement brings it back in 3 to 15 seconds
                // with a new program, as a changed skill does
                park(zone, i);
            }
            remove_where(zone, true, |b| b.fill && gone.contains(&b.name));
            changed.push(arena);
        }
        if place(zone, arena, None) {
            changed.push(arena);
        }
    }
    changed
}

/// Once a second: unused passes expire, ended programs and idle arenas lose
/// their bots, leaving bots leave the arena, and waiting ones come back;
/// each arena's bots follow its settings as they are now.
fn sweep(zone: &mut Zone) -> bool {
    let now = zone.now();
    let pass_ticks = global_int(zone, "PassSeconds", DEFAULT_PASS_SECONDS, 1, 3600) as u64 * 100;
    let arenas: Vec<ArenaId> = {
        let mut a: Vec<ArenaId> = bots(zone).list.iter().map(|b| b.arena).collect();
        a.sort_by_key(|a| a.0);
        a.dedup();
        a
    };
    let mut idle = Vec::new();
    for &arena in &arenas {
        let piloted = !pilots(zone, arena, None).is_empty();
        let limit = arena_int(
            zone,
            arena,
            "IdleLeave",
            DEFAULT_IDLE_LEAVE,
            1,
            MAX_IDLE_LEAVE,
        ) as u64
            * 100;
        let seen = &mut bots(zone).seen;
        let since = match seen.iter_mut().find(|(a, _)| *a == arena) {
            Some(e) => {
                if piloted {
                    e.1 = now;
                }
                e.1
            }
            None => {
                seen.push((arena, now));
                now
            }
        };
        if !piloted && now.since(since) >= limit {
            idle.push((arena, limit / 100));
        }
    }
    let mut changed: Vec<ArenaId> = Vec::new();
    for a in remove_where(zone, true, |b| idle.iter().any(|(a, _)| *a == b.arena)) {
        let secs = idle.iter().find(|(i, _)| *i == a).map_or(0, |i| i.1);
        tracing::info!(target: "bots", arena = a.0, seconds = secs, "no pilots left; bots out");
        tell(
            zone,
            a,
            &format!(
                "The bots left: nobody has flown here for {secs} seconds, and spectators don't keep bots."
            ),
        );
        changed.push(a);
    }
    // A program that never logged in is stopped below, through `ending`, so
    // the log has what it wrote.
    let never: Vec<(String, ArenaId)> = bots(zone)
        .list
        .iter()
        .filter(|b| {
            b.stage == Stage::Joining
                && b.pid.is_none()
                && b.pass
                    .as_ref()
                    .is_none_or(|(_, at)| now.since(*at) >= pass_ticks)
        })
        .map(|b| (b.name.clone(), b.arena))
        .collect();
    if !never.is_empty() {
        let mut programs = Vec::new();
        for b in &mut bots(zone).list {
            if never.iter().any(|(n, _)| *n == b.name)
                && let Some(process) = b.process.take()
            {
                programs.push(Ending {
                    name: b.name.clone(),
                    arena_name: b.arena_name.clone(),
                    process,
                    stop_at: now,
                });
            }
        }
        bots(zone).ending.extend(programs);
        changed.extend(remove_where(zone, true, |b| {
            never.iter().any(|(n, _)| *n == b.name)
        }));
        for (name, arena) in never {
            tracing::warn!(target: "bots", bot = %name, "a bot's program never logged in; the bot is out");
            tell(
                zone,
                arena,
                &format!("Bot {name} never came into the arena and was removed."),
            );
        }
    }
    finish_endings(zone, now);
    // A program that ended on its own: the module stops every program it
    // ends itself and drops it at once, so it is never seen here.
    let mut ended: Vec<(String, ArenaId, String, Ended)> = Vec::new();
    for b in &mut bots(zone).list {
        if let Some(p) = b.process.as_mut()
            && !p.running()
        {
            ended.push((b.name.clone(), b.arena, b.arena_name.clone(), p.ended()));
        }
    }
    if !ended.is_empty() {
        changed.extend(remove_where(zone, true, |b| {
            ended.iter().any(|(n, ..)| *n == b.name)
        }));
        for (name, arena, arena_name, how) in ended {
            // `?` escapes the output, which may quote players' chat.
            tracing::warn!(target: "bots", bot = %name, arena = %arena_name, status = %how.status, output = ?how.output, "a bot's program ended on its own; the bot is out");
            tell(
                zone,
                arena,
                &format!("Bot {name} stopped ({}) and was removed.", how.status),
            );
        }
    }
    changed.extend(apply_settings(zone));
    // Fill bots whose time is up: a leaving one is removed, and a pending
    // join is checked again (the arena is filled again first) and starts if
    // it is still wanted.
    let due: Vec<(String, ArenaId, bool)> = bots(zone)
        .list
        .iter()
        .filter(|b| b.fill)
        .filter_map(|b| match b.stage {
            Stage::Leaving { exit } if now.0 >= exit.0 => Some((b.name.clone(), b.arena, true)),
            Stage::Waiting { back: Some(back) } if now.0 >= back.0 => {
                Some((b.name.clone(), b.arena, false))
            }
            _ => None,
        })
        .collect();
    // an arena that isn't running (recycling, say) waits for its timers
    let due: Vec<(String, ArenaId, bool)> = due
        .into_iter()
        .filter(|(_, a, _)| {
            zone.arenas.get(*a).map(|a| a.status) == Some(crate::arena::ArenaStatus::Running)
        })
        .collect();
    for (name, arena, leaving) in due {
        changed.push(arena);
        if leaving {
            tracing::info!(target: "bots", bot = %name, arena = arena.0, "fill bot removed after stepping aside");
            remove_where(zone, true, |b| b.fill && b.name == name);
            place(zone, arena, None);
            continue;
        }
        place(zone, arena, None);
        let Some(i) = bots(zone)
            .list
            .iter()
            .position(|b| b.fill && b.name == name && matches!(b.stage, Stage::Waiting { .. }))
        else {
            continue;
        };
        if let Err(e) = start(zone, i) {
            tracing::warn!(target: "bots", bot = %name, "can't start a fill bot: {e}");
            remove_where(zone, true, |b| b.fill && b.name == name);
        }
    }
    // Leaving bots whose time is up leave the arena; waiting ones whose time
    // is up come back if they still should play.
    let mut i = 0;
    while i < bots(zone).list.len() {
        let (stage, arena, fill) = {
            let b = &bots(zone).list[i];
            (b.stage, b.arena, b.fill)
        };
        if fill {
            i += 1;
            continue;
        }
        match stage {
            Stage::Leaving { exit } if now.0 >= exit.0 => {
                park(zone, i);
                changed.push(arena);
                place(zone, arena, None);
            }
            Stage::Waiting { back: Some(back) } if now.0 >= back.0 => {
                let plays = placement(zone, arena, None)
                    .iter()
                    .any(|&(k, p)| k == i && p);
                if !plays {
                    bots(zone).list[i].stage = Stage::Waiting { back: None };
                } else if let Err(e) = start(zone, i) {
                    tracing::warn!(target: "bots", "can't bring a bot back: {e}");
                    let again = after(zone, BACK_SECONDS);
                    bots(zone).list[i].stage = Stage::Waiting { back: Some(again) };
                } else {
                    changed.push(arena);
                }
            }
            _ => {}
        }
        i += 1;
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

/// Checks a login under a bot's name. The core calls this for every login
/// after reserved names and bans and before the zone's [`super::core::Auth`],
/// so it holds whichever auth module is loaded (or none) and wherever `bots`
/// sits in the module list. There is no `Auth` wrapper: one layered over
/// `auth_file` would hide it from the check that closes a zone accepting any
/// login.
///
/// `Some(result)` for a bot's name: the bot's one login on its pass, within
/// `Bots:PassSeconds` (never authenticated, so a bot has no staff group), or
/// a refusal for anyone else. `None` for every other name, and always while
/// `bots` isn't loaded: the auth module decides.
pub fn check_login(zone: &mut Zone, player: PlayerId, login: &LoginRequest) -> Option<AuthData> {
    zone.res.get::<Served>()?;
    let now = zone.now();
    let pass_ticks = global_int(zone, "PassSeconds", DEFAULT_PASS_SECONDS, 1, 3600) as u64 * 100;
    let (ok, name) = bots(zone)
        .list
        .iter_mut()
        .find(|b| spec::same_name(&b.name, &login.name))
        .map(|b| {
            let ok = b.pid.is_none()
                && b.stage == Stage::Joining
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
        })?;
    if ok {
        if let Some(p) = zone.players.get_mut(player) {
            p.ext.insert(BotMark);
        }
        tracing::info!(target: "bots", pid = player.0, bot = %name, "bot logged in");
        // Not authenticated: a bot never gets a staff group.
        Some(AuthData::ok(&name))
    } else {
        tracing::info!(target: "bots", pid = player.0, bot = %name, "login under a bot's name refused");
        let mut ad = AuthData::ok(&name);
        ad.code = auth_code::CUSTOM_TEXT;
        ad.custom_text = "That name belongs to a bot here.".into();
        Some(ad)
    }
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// Warns about a served pack offered in `[Packs]` at a major version that
/// doesn't speak bots 0.2.0 or later.
fn check_offered(zone: &Zone) {
    let g = zone.cfg.global();
    let Ok(setting) = extension::parse_packs_setting(
        g.get("Packs", "Required").unwrap_or(""),
        g.get("Packs", "Optional").unwrap_or(""),
    ) else {
        return;
    };
    let served = packs(zone);
    for r in setting.required.iter().chain(&setting.optional) {
        let major = extension::parse_version(&r.version).map(|v| v[0]);
        if served.contains(&r.pack_id) && major != Some(PACK_MAJOR) {
            tracing::warn!(target: "bots", pack = %r.pack_id, version = %r.version,
                "the bots module speaks bots 0.2.0 to 0.5.0: offer version {PACK_MAJOR}.x of this pack");
        }
    }
}

// ---- the bot ops over the zone link (zone-link 0.6.0) ------------------------

/// Present while the module is loaded: the zone serves the Bots pack, so
/// the zone link offers the bot ops.
struct Served;

/// Whether this zone serves the Bots pack (the module is loaded), so the
/// zone link has `list_bots` and `set_bots`.
pub fn serves_link(zone: &Zone) -> bool {
    zone.res.get::<Served>().is_some()
}

/// When `set_bots` were begun, by arena, on a zone without arenaown (with
/// it they share arenaown's count with the owner writes).
#[derive(Default)]
struct LinkBegun(std::collections::BTreeMap<String, Vec<u64>>);

fn live_arena(zone: &Zone, name: &str) -> Option<ArenaId> {
    zone.arenas
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(name))
        .map(|a| a.id)
}

fn behaviour_named(name: &str) -> Option<Behaviour> {
    (1..=5)
        .filter_map(Behaviour::from_byte)
        .find(|b| b.name() == name)
}

/// The bots can be started: there is an address for them and a program
/// (or a launcher) to start.
fn can_start(zone: &Zone) -> bool {
    server_addr(zone).is_some()
        && (zone
            .res
            .get::<LauncherSlot>()
            .is_some_and(|s| s.0.is_some())
            || program(zone).is_some())
}

fn entry(b: &Bot) -> botops::BotEntry {
    let state = match b.stage {
        Stage::Joining => botops::BotState::Joining,
        Stage::Playing => botops::BotState::Playing,
        Stage::Leaving { .. } => botops::BotState::Leaving,
        Stage::Waiting { .. } => botops::BotState::Waiting,
    };
    botops::BotEntry {
        name: b.name.clone(),
        ship: b.ship,
        behaviour: b.behaviour.name().to_owned(),
        team: b.team,
        priority: b.priority,
        state,
        by: b.by.to_ascii_lowercase(),
        route: b
            .route
            .as_ref()
            .map(|r| r.iter().map(|&(x, y)| [x, y]).collect()),
        region: b.region.clone(),
        skill: b.skill,
        senses: b.senses,
    }
}

/// The live zone as the bot ops see it.
struct LinkBots<'a> {
    w: super::arenaown::World<'a>,
}

impl ArenaWorld for LinkBots<'_> {
    fn binding(&mut self, id: &str) -> Option<String> {
        self.w.binding(id)
    }
    fn has_global_cap(&mut self, player: &str, cap: &str) -> bool {
        self.w.has_global_cap(player, cap)
    }
    fn has_arena_cap(&mut self, player: &str, arena: &str, cap: &str) -> bool {
        self.w.has_arena_cap(player, arena, cap)
    }
    fn arenas(&mut self) -> Vec<String> {
        self.w.arenas()
    }
    fn occupied(&mut self, arena: &str) -> bool {
        self.w.occupied(arena)
    }
    fn knows(&mut self, name: &str) -> bool {
        self.w.knows(name)
    }
    fn now(&mut self) -> u64 {
        self.w.now()
    }

    fn begun(&mut self, arena: &str) -> Vec<u64> {
        let zone = &mut *self.w.zone;
        super::arenaown::begun_times(zone, arena).unwrap_or_else(|| {
            zone.res
                .get::<LinkBegun>()
                .and_then(|b| b.0.get(arena).cloned())
                .unwrap_or_default()
        })
    }

    fn begin(&mut self, arena: &str, at: u64) {
        let zone = &mut *self.w.zone;
        if !super::arenaown::note_begun(zone, arena, at) {
            let times = zone
                .res
                .get_or_default::<LinkBegun>()
                .0
                .entry(arena.to_owned())
                .or_default();
            times.retain(|&t| t + 60 > at);
            times.push(at);
        }
    }
}

impl BotWorld for LinkBots<'_> {
    fn serves_bots(&mut self) -> bool {
        serves_link(self.w.zone)
    }

    fn bot_limits(&mut self, arena: &str) -> botops::BotLimits {
        let zone = &*self.w.zone;
        let id = live_arena(zone, arena);
        let arena_max = id.map_or_else(
            || global_int(zone, "Max", DEFAULT_MAX, 0, MAX_BOTS as i32) as u8,
            |id| arena_max(zone, id),
        );
        let total = zone_max(zone);
        let recommended = u16::from(arena_max).min(total.div_ceil(2));
        let per = global_int(
            zone,
            "PerPlayer",
            i32::from(recommended),
            0,
            i32::from(u16::MAX),
        );
        botops::BotLimits {
            arena: arena_max,
            zone: total,
            player: (per > 0).then_some(per as u16),
            skills: arena_skills(zone, id),
            senses: arena_senses(zone, id),
        }
    }

    fn bot_arena(&mut self, arena: &str) -> Option<botops::BotArena> {
        let zone = &mut *self.w.zone;
        let id = live_arena(zone, arena)?;
        let spectator_team = zone.arenas.get(id).map(super::arenaman::spec_freq)?;
        let pilots = pilots(zone, id, None);
        let regions = super::mapdata::arena_map(zone, id)
            .map(|m| m.regions.iter().map(|r| r.name.clone()).collect())
            .unwrap_or_default();
        let b = bots(zone);
        Some(botops::BotArena {
            // the site sees and changes only the bots players added
            bots: b
                .list
                .iter()
                .filter(|x| x.arena == id && !x.fill)
                .map(entry)
                .collect(),
            matches: b
                .matches(id)
                .iter()
                .map(|m| botops::Match {
                    team: m.team,
                    size: m.size,
                })
                .collect(),
            pilots,
            regions,
            spectator_team,
        })
    }

    fn zone_bots(&mut self) -> Vec<(String, String, String)> {
        bots(self.w.zone)
            .list
            .iter()
            .filter(|b| !b.fill)
            .map(|b| {
                (
                    b.arena_name.to_ascii_lowercase(),
                    b.name.clone(),
                    b.by.to_ascii_lowercase(),
                )
            })
            .collect()
    }

    fn name_known(&mut self, name: &str) -> bool {
        // a fill bot's name is in use, though the site doesn't see the bot
        self.w.knows(name)
            || super::auth_file::has_user(self.w.zone, name)
            || bots(self.w.zone)
                .list
                .iter()
                .any(|b| b.fill && spec::same_name(&b.name, name))
    }

    fn apply(&mut self, applied: &botops::Applied) -> Result<(), ErrorObj> {
        apply_link(self.w.zone, applied)
    }

    /// The bots as they are now: a bot whose program failed to start stays
    /// `waiting`, whatever the placement said.
    fn bots_after(&mut self, applied: &botops::Applied) -> Vec<botops::BotEntry> {
        let zone = &mut *self.w.zone;
        let Some(id) = live_arena(zone, &applied.arena) else {
            return applied.bots.clone();
        };
        bots(zone)
            .list
            .iter()
            .filter(|b| b.arena == id && !b.fill)
            .map(entry)
            .collect()
    }
}

/// Carries out a checked `set_bots`, as the bots page's requests would,
/// then places the arena's bots again once and sends its players the new
/// `LIST`.
fn apply_link(zone: &mut Zone, applied: &botops::Applied) -> Result<(), ErrorObj> {
    let Some(id) = live_arena(zone, &applied.arena) else {
        return Err(ErrorObj::new("not_running", "The arena isn't running."));
    };
    // a bot that is to play now needs its program: refuse before changing
    // anything, as bots' `RESULT` 7 does
    if !applied.joining.is_empty() && !can_start(zone) {
        let index = applied
            .changes
            .iter()
            .position(
                |c| matches!(c, botops::BotChange::Add(b) if applied.joining.contains(&b.name)),
            )
            .unwrap_or(0);
        let mut e = ErrorObj::new("bots_off", "This zone can't start bots now.");
        e.extra.insert("index".into(), index.into());
        return Err(e);
    }
    let arena_name = zone
        .arenas
        .get(id)
        .map(|a| a.name.clone())
        .unwrap_or_default();
    // other arenas whose fill bots gave way, filled again only once every
    // change is in: earlier, they would take the room and the names just
    // freed for the site's bots
    let mut gave_way: Vec<ArenaId> = Vec::new();
    for c in &applied.changes {
        match c {
            botops::BotChange::Add(e) => {
                let Some(behaviour) = behaviour_named(&e.behaviour) else {
                    continue;
                };
                tracing::info!(target: "bots", bot = %e.name, arena = %arena_name, ship = e.ship, team = e.team, priority = e.priority, by = %applied.by, "bot added over the zone link");
                // its skill and senses as the checks left them: capped to
                // what the arena allows
                let placed = applied
                    .bots
                    .iter()
                    .find(|b| spec::same_name(&b.name, &e.name));
                let (skill, senses) = placed.map_or((None, None), |b| (b.skill, b.senses));
                // fill bots give way, as for an `ADD_REQ`
                for a in make_room(zone, id) {
                    if a != id && !gave_way.contains(&a) {
                        gave_way.push(a);
                    }
                }
                bots(zone).list.push(Bot {
                    name: e.name.clone(),
                    arena: id,
                    arena_name: arena_name.clone(),
                    ship: e.ship,
                    behaviour,
                    team: e.team,
                    priority: e.priority,
                    route: e
                        .route
                        .as_ref()
                        .map(|r| r.iter().map(|&[x, y]| (x, y)).collect()),
                    region: e.region.clone(),
                    skill,
                    senses,
                    by: applied.by.clone(),
                    fill: false,
                    stage: Stage::Waiting { back: None },
                    pass: None,
                    pid: None,
                    process: None,
                    launched: None,
                });
            }
            botops::BotChange::Remove(name) => {
                remove_where(zone, true, |b| {
                    b.arena == id && !b.fill && spec::same_name(&b.name, name)
                });
            }
            botops::BotChange::RemoveAll => {
                remove_where(zone, true, |b| b.arena == id && !b.fill);
            }
            botops::BotChange::Set {
                bot,
                team,
                priority,
                skill,
                senses,
            } => {
                on_set(zone, id, bot, *team, *priority);
                let entry = applied.bots.iter().find(|b| spec::same_name(&b.name, bot));
                if (skill.is_some() || senses.is_some())
                    && let Some(entry) = entry
                {
                    set_play(zone, id, bot, entry.skill, entry.senses);
                }
            }
            botops::BotChange::Match(m) => {
                on_match(zone, id, m.team, m.size);
            }
        }
    }
    for name in &applied.joining {
        let at = bots(zone)
            .list
            .iter()
            .position(|b| b.arena == id && !b.fill && spec::same_name(&b.name, name));
        if let Some(i) = at
            && let Err(e) = start(zone, i)
        {
            // it waits, and comes back as a waiting bot does
            tracing::warn!(target: "bots", "can't start a bot: {e}");
        }
    }
    changed(zone, id);
    for a in gave_way {
        changed(zone, a);
    }
    Ok(())
}

/// Answers a bot op from the zone link (zone-link 0.6.0) on the game
/// thread: the `res`, and the `changed` event to publish after it.
#[allow(clippy::too_many_arguments)]
pub fn link_answer(
    zone: &mut Zone,
    bindings: &std::collections::BTreeMap<String, String>,
    scopes: &[String],
    in_flight: usize,
    id: &str,
    op: &str,
    binding: &str,
    args: &serde_json::Map<String, serde_json::Value>,
) -> (Frame, Vec<Event>) {
    let (policy, _) = super::arenaown::owner_policy(zone);
    let book = super::arenaown::take_book(zone);
    let a = botops::answer(
        &book,
        &mut LinkBots {
            w: super::arenaown::World { zone, bindings },
        },
        &policy,
        scopes,
        in_flight,
        id,
        op,
        binding,
        args,
    );
    super::arenaown::put_book(zone, book);
    let events = match a.change {
        Some((arena, player, what)) => {
            super::arenaown::feature_changed(zone, &arena, &player, what)
        }
        None => Vec::new(),
    };
    (a.res, events)
}

/// The `bots` module. Needs `extension` to receive anything. It may load
/// before or after the auth module: the core calls [`check_login`].
pub struct BotsModule;

impl Module for BotsModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.on::<ExtensionData>(me, Scope::Global, on_data);
        zone.on::<PlayerAction>(me, Scope::Global, on_action);
        zone.on::<ShipFreqChange>(me, Scope::Global, on_ship_freq);
        zone.on::<ArenaAction>(me, Scope::Global, on_arena);
        zone.set_timer(me, SWEEP, SWEEP, sweep);
        check_offered(zone);
        check_settings(zone);
        zone.res.insert(Served);
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        let _ = remove_where(zone, true, |_| true);
        // programs still in their grace period go too, stopped and logged:
        // nothing would ever stop them once the module is gone
        let now = zone.now();
        for e in &mut bots(zone).ending {
            e.stop_at = now;
        }
        finish_endings(zone, now);
        zone.res.remove::<Served>();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    /// A program whose write handle is still open when it is run fails with
    /// "text file busy" on Linux; the spawn tries again and starts it once
    /// the handle is closed. The handle is closed by the busy hook on the
    /// first refusal, so no pause or timing decides the result.
    #[test]
    fn a_busy_program_starts_once_it_is_written() {
        let dir = std::env::temp_dir().join(format!(
            "oss-bots-busy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir(&dir).unwrap();
        let script = dir.join("busy-bot.sh");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&script)
            .unwrap();
        file.write_all(b"#!/bin/sh\nexit 0\n").unwrap();
        file.flush().unwrap();
        // still open for writing: a plain spawn is refused
        let err = std::process::Command::new(&script).spawn().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::ExecutableFileBusy);
        let mut open = Some(file);
        let mut refused = Vec::new();
        let started = super::spawn_retrying(&mut std::process::Command::new(&script), |n| {
            refused.push(n);
            drop(open.take());
        });
        let status = started.expect("started once written").wait().unwrap();
        assert!(status.success());
        assert_eq!(refused, [1], "refused once, while it was open");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
