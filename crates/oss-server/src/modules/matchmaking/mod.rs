//! `matchmaking`: queues, premade groups and matches, zone-wide.
//!
//! Players search in named queues (`?next 2v2`), alone or as a group. When a
//! queue can fill every team of its match type, the module makes a match in
//! the queue's arena and runs it through its phases, the ones the
//! `matchmaking` spec names:
//!
//! 1. **arriving**: the players are told where the match is, and put on their
//!    team's frequency as they get there;
//! 2. **ready check**: every player says `?ready`;
//! 3. **countdown**;
//! 4. **playing**: the match's game mode ([`Mode`]) runs it;
//! 5. **end**: the mode reports the result with [`lifecycle::finish`], or the
//!    time limit ends it as a draw that isn't rated.
//!
//! A player who doesn't arrive or ready in time is dropped and held
//! ([`Holds`]); the others go back to their old places in the queue. While
//! playing, a player who leaves the arena, goes to spectator, changes
//! frequency or disconnects is lagged out: they have `ReturnSeconds` to type
//! `?return`, after which their slot is open for `?sub`.
//!
//! The module owns the match; the game mode only plays it. Ratings
//! ([`Ratings`]), holds ([`Holds`]), how teams are picked ([`Matcher`]) and
//! what the client is told ([`Events`]) are interfaces, so each can be
//! replaced on its own. This file declares them and keeps the hooks; the
//! defaults live in [`matcher`], [`holds`], [`team_versus`] and [`wire`].
//!
//! Configuration and commands are documented in `docs/matchmaking.md`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use crate::arena::ArenaId;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::Owner;
use crate::time::Ticks;
use crate::zone::Zone;

pub mod board;
mod commands;
pub mod group;
pub mod holds;
pub mod lifecycle;
pub mod matcher;
pub mod queue;
pub mod team_versus;
pub mod wire;

/// A match's id, chosen by the module, the same for the whole match.
pub type MatchId = u32;

/// A request's outcome, as the spec's `RESULT` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Done.
    Ok,
    /// No such queue.
    UnknownQueue,
    /// The queue doesn't take this player, or this group.
    NotAllowed,
    /// Already searching there, or already in a match.
    Already,
    /// Not searching there.
    NotQueued,
    /// The player must wait before searching again.
    Hold,
    /// No open slot to take.
    NoSlot,
    /// Refused for another reason, given in the message.
    Refused,
    /// Not in a match's ready check, or not in a match at all.
    NoMatch,
    /// No such player, or no invite from them.
    NotFound,
}

impl Status {
    /// The spec's `RESULT` status number.
    pub fn code(self) -> u8 {
        match self {
            Status::Ok => 0,
            Status::UnknownQueue => 1,
            Status::NotAllowed => 2,
            Status::Already => 3,
            Status::NotQueued => 4,
            Status::Hold => 5,
            Status::NoSlot => 6,
            Status::Refused => 8,
            Status::NoMatch => 9,
            Status::NotFound => 10,
        }
    }
}

/// A request's outcome and the line to show the player.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// What happened.
    pub status: Status,
    /// What to tell the player; the commands print it.
    pub message: String,
}

impl Outcome {
    pub(crate) fn new(status: Status, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

/// One team of a match, as a game mode receives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Team {
    /// The team's frequency.
    pub freq: u16,
    /// Its players, already on `freq` and in a ship.
    pub players: Vec<PlayerId>,
}

/// A match handed to its game mode when play starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchInfo {
    /// The match.
    pub id: MatchId,
    /// The queue it came from.
    pub queue: String,
    /// Its arena.
    pub arena: ArenaId,
    /// Ticks until the time limit, if the queue has one.
    pub time_limit: Option<u64>,
    /// The teams, in order.
    pub teams: Vec<Team>,
}

/// How a match ended, as the spec's `MATCH_END` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// Won on score, or by knockout.
    Decided,
    /// The time limit ran out.
    TimeLimit,
    /// A team left or could not field enough players.
    Forfeit,
    /// Stopped by staff, or before it started.
    Cancelled,
}

impl EndReason {
    /// The spec's `reason` number.
    pub fn code(self) -> u8 {
        match self {
            EndReason::Decided => 1,
            EndReason::TimeLimit => 2,
            EndReason::Forfeit => 3,
            EndReason::Cancelled => 4,
        }
    }
}

/// One player's part in a finished match, for ratings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Played {
    /// The player's name.
    pub name: String,
    /// Ticks they played in the match (subs and lag-outs make this less
    /// than the whole match).
    pub ticks: u64,
    /// Their kills in the match's arena while they played in it.
    pub kills: u32,
    /// Their deaths there.
    pub deaths: u32,
}

/// The match type of the Duel game mode (`examples/lua/duel`): its rated
/// matches count toward each player's [`DuelStats`].
pub const DUEL_MODE: &str = "duel";
/// What the Duel mode's type was called before; a queue whose `Mode` says
/// it plays [`DUEL_MODE`].
pub const OLD_DUEL_MODE: &str = "lives-duel";

/// A player's duel record, as `?duelstats` shows it and a zone link op
/// (`duel_stats`, not yet in the zone-link spec) would serve it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct DuelStats {
    /// The player's name, as last written.
    pub name: String,
    /// Rated duels played.
    pub played: u32,
    pub wins: u32,
    pub losses: u32,
    pub draws: u32,
    pub kills: u32,
    pub deaths: u32,
    /// The displayed rating now, `None` while placing.
    pub rating: Option<u16>,
    /// One standard deviation of it, in display points.
    pub uncertainty: u16,
    /// The best displayed rating after a duel.
    pub best_rating: Option<u16>,
    /// Rated duels won in a row, up to the last.
    pub streak: u32,
    pub best_streak: u32,
    /// Rated duels left before the rating shows.
    pub placement_left: u32,
}

/// A finished match, given to [`Ratings::record`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchResult {
    /// The match.
    pub id: MatchId,
    /// Its queue.
    pub queue: String,
    /// The queue's rating group.
    pub rating_group: String,
    /// Each team's frequency and everyone who played for it.
    pub teams: Vec<(u16, Vec<Played>)>,
    /// The winning frequency; `None` for a draw.
    pub winner: Option<u16>,
    /// Why it ended.
    pub reason: EndReason,
    /// Whether the result counts for ratings. A match the module ended
    /// itself (no result from its mode by the time limit, or cancelled) is
    /// not rated.
    pub rated: bool,
    /// Ticks the match was played for.
    pub ticks: u64,
    /// The queue's match type (`Mode`).
    pub mode: String,
}

/// A rating change, as `MATCH_END` lists them: name, frequency, change.
pub type RatingChange = (String, u16, i16);

/// Where ratings come from and go to.
pub trait Ratings: Send + Sync {
    /// A player's displayed rating in a rating group, or `None` while they
    /// have none to show (new players).
    fn rating(&self, zone: &mut Zone, name: &str, group: &str) -> Option<u16>;
    /// Records a finished match and returns each player's change.
    fn record(&self, zone: &mut Zone, result: &MatchResult) -> Vec<RatingChange>;
    /// A player's duel record, if they have played a rated duel.
    fn duel_stats(&self, _zone: &mut Zone, _name: &str) -> Option<DuelStats> {
        None
    }
}

/// Why a player is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldKind {
    /// Didn't arrive or ready in time.
    NotReady,
    /// Left a match for good. `decided` is true when the match's outcome was
    /// already settled.
    Left {
        /// Whether the match was already decided.
        decided: bool,
    },
}

/// Queue holds after leaving or not readying.
pub trait Holds: Send + Sync {
    /// Seconds before `name` may search again; 0 for none.
    fn hold_left(&self, zone: &mut Zone, name: &str) -> u32;
    /// Records something that may earn a hold.
    fn record(&self, zone: &mut Zone, name: &str, kind: HoldKind);
}

/// One entry waiting in a queue: a solo player, or a group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    /// The players, a group's leader first.
    pub players: Vec<PlayerId>,
    /// When it started searching (kept when a match falls through).
    pub since: Ticks,
}

/// Picks the teams for a match from a queue's waiting entries.
pub trait Matcher: Send + Sync {
    /// Indices into `waiting` for each of `teams` teams of `size` players in
    /// a match from `queue`, or `None` when no match can be made yet.
    /// `ratings` has each player's rating (`None` when unknown), in the
    /// order of `waiting`. `waiting` holds only entries free to play now: an
    /// entry with a player in a match keeps its place but isn't offered.
    fn pick(
        &self,
        now: Ticks,
        queue: &str,
        teams: usize,
        size: usize,
        waiting: &[Waiting],
        ratings: &[Vec<Option<u16>>],
    ) -> Option<Vec<Vec<usize>>>;
    /// Seconds a player who joins `queue` now can expect to wait, for
    /// `QUEUES`' `est_wait`; `None` when there is no estimate.
    fn estimate(
        &self,
        _now: Ticks,
        _queue: &str,
        _teams: usize,
        _size: usize,
        _waiting: &[Waiting],
    ) -> Option<u32> {
        None
    }
}

/// What a game mode does with the matches it is given.
pub trait Mode: Send + Sync {
    /// Play starts: every player is on their team's frequency and in a ship.
    fn start(&self, zone: &mut Zone, m: &MatchInfo);
    /// A lagged-out player came back.
    fn returned(&self, _zone: &mut Zone, _id: MatchId, _player: PlayerId) {}
    /// `player` took the slot of `replaced` (a name) on `freq`.
    fn subbed(
        &self,
        _zone: &mut Zone,
        _id: MatchId,
        _freq: u16,
        _replaced: &str,
        _player: PlayerId,
    ) {
    }
    /// A player lagged out: `name`'s slot on `freq` waits `ReturnSeconds`
    /// for them to `?return`.
    fn lagged_out(&self, _zone: &mut Zone, _id: MatchId, _freq: u16, _name: &str) {}
    /// The slot on `freq` that `name` held is offered to substitutes: its
    /// player didn't return, or asked for a sub with `?requestsub` (and
    /// plays on until one comes).
    fn slot_opened(&self, _zone: &mut Zone, _id: MatchId, _freq: u16, _name: &str) {}
    /// Once a second while the match is played.
    fn tick(&self, _zone: &mut Zone, _id: MatchId) {}
    /// The time limit ran out. A mode that breaks ties calls
    /// [`lifecycle::finish`] here (with [`EndReason::TimeLimit`]); a match
    /// it leaves running ends as a draw that isn't rated.
    fn time_up(&self, _zone: &mut Zone, _id: MatchId) {}
    /// Whether the outcome is already settled (a leaver then earns no hold).
    fn decided(&self, _zone: &mut Zone, _id: MatchId) -> bool {
        false
    }
    /// The match is over, however it ended.
    fn ended(&self, _zone: &mut Zone, _id: MatchId) {}
}

/// A finished match, as [`Events::match_ended`] gets it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchEnd {
    /// The match.
    pub id: MatchId,
    /// Everyone still in it at the end.
    pub players: Vec<PlayerId>,
    /// The winning frequency; `None` for a draw.
    pub winner: Option<u16>,
    /// Why it ended.
    pub reason: EndReason,
    /// The rating changes.
    pub changes: Vec<RatingChange>,
}

/// What the client side is told. Every method has an empty default.
pub trait Events: Send + Sync {
    /// A queue's waiting list or estimate changed.
    fn queues_changed(&self, _zone: &mut Zone) {}
    /// A match's phase, a score, a slot or a ready flag changed.
    fn match_changed(&self, _zone: &mut Zone, _id: MatchId) {}
    /// A match ended.
    fn match_ended(&self, _zone: &mut Zone, _end: &MatchEnd) {}
    /// A slot opened for a substitute.
    fn sub_wanted(&self, _zone: &mut Zone, _id: MatchId, _freq: u16) {}
    /// These players' group, or the invite waiting for them, changed.
    fn group_changed(&self, _zone: &mut Zone, _players: &[PlayerId]) {}
    /// Whether the module's own chat lines to `player` (match found, ready
    /// check, lag-outs, sub offers, group news) are left out because the
    /// player sees the same another way, such as a matchmaking pack. Replies
    /// to the player's own commands are always sent.
    fn quiet(&self, _zone: &mut Zone, _player: PlayerId) -> bool {
        false
    }
}

/// The capability `?mm` needs, besides its `cmd_mm` permission.
pub const CAP_ADMIN: &str = "matchmaking_admin";

/// A `?mm` subcommand another module adds: it gets the sender and the
/// words after the subcommand's name, and replies itself.
pub type MmCommand = Arc<dyn Fn(&mut Zone, PlayerId, &str) + Send + Sync>;

/// The interfaces in use, kept as a zone resource.
pub(crate) struct Hooks {
    pub ratings: Arc<dyn Ratings>,
    pub holds: Arc<dyn Holds>,
    pub matcher: Arc<dyn Matcher>,
    pub events: Vec<Arc<dyn Events>>,
    pub modes: HashMap<String, Arc<dyn Mode>>,
    /// `?mm` subcommands from other modules: name, then usage and handler.
    pub mm: BTreeMap<String, (String, MmCommand)>,
    /// The keys [`add_events_once`] has added listeners for.
    pub once: std::collections::BTreeSet<&'static str>,
}

/// Ratings before a real system is installed: everyone is 500, nothing changes.
struct FlatRatings;

impl Ratings for FlatRatings {
    fn rating(&self, _: &mut Zone, _: &str, _: &str) -> Option<u16> {
        Some(500)
    }
    fn record(&self, _: &mut Zone, _: &MatchResult) -> Vec<RatingChange> {
        Vec::new()
    }
}

impl Default for Hooks {
    fn default() -> Self {
        Self {
            ratings: Arc::new(FlatRatings),
            holds: Arc::new(holds::NoHolds),
            matcher: Arc::new(matcher::FirstCome),
            events: Vec::new(),
            modes: HashMap::new(),
            mm: BTreeMap::new(),
            once: std::collections::BTreeSet::new(),
        }
    }
}

fn hooks(zone: &mut Zone) -> &mut Hooks {
    zone.res.get_or_default::<Hooks>()
}

/// Uses `r` for ratings.
pub fn set_ratings(zone: &mut Zone, r: Arc<dyn Ratings>) {
    hooks(zone).ratings = r;
}

/// Uses `h` for holds.
pub fn set_holds(zone: &mut Zone, h: Arc<dyn Holds>) {
    hooks(zone).holds = h;
}

/// Uses `m` to pick teams.
pub fn set_matcher(zone: &mut Zone, m: Arc<dyn Matcher>) {
    hooks(zone).matcher = m;
}

/// Adds a listener for what the client side is told.
pub fn add_events(zone: &mut Zone, e: Arc<dyn Events>) {
    hooks(zone).events.push(e);
}

/// [`add_events`], unless a listener was added for `key` already since the
/// module last loaded. Returns whether `e` was added.
pub fn add_events_once(zone: &mut Zone, key: &'static str, e: Arc<dyn Events>) -> bool {
    let h = hooks(zone);
    if !h.once.insert(key) {
        return false;
    }
    h.events.push(e);
    true
}

/// The names of the game modes registered now, built in or not.
pub fn mode_names(zone: &Zone) -> Vec<String> {
    zone.res
        .get::<Hooks>()
        .map(|h| h.modes.keys().cloned().collect())
        .unwrap_or_default()
}

/// Registers the game mode a queue's `Mode` names. Returns false if the name
/// is taken.
pub fn register_mode(zone: &mut Zone, name: &str, mode: Arc<dyn Mode>) -> bool {
    let key = mode_key(name);
    let h = hooks(zone);
    if h.modes.contains_key(&key) {
        return false;
    }
    h.modes.insert(key, mode);
    true
}

/// Removes a game mode. Matches it is playing end as a cancelled draw.
pub fn unregister_mode(zone: &mut Zone, name: &str) {
    let key = mode_key(name);
    hooks(zone).modes.remove(&key);
    lifecycle::cancel_mode(zone, &key);
}

/// Adds `?mm <name>`, for staff with [`CAP_ADMIN`]. `usage` is the
/// arguments, shown in `?mm`'s usage line. Returns false if the name is
/// taken (`queues`, `cancel`, `top` and `rating` are the module's own).
pub fn register_mm_command(zone: &mut Zone, name: &str, usage: &str, f: MmCommand) -> bool {
    let key = name.to_ascii_lowercase();
    let h = hooks(zone);
    if key.is_empty()
        || ["queues", "cancel", "top", "rating"].contains(&key.as_str())
        || h.mm.contains_key(&key)
    {
        return false;
    }
    h.mm.insert(key, (usage.to_owned(), f));
    true
}

/// Removes a `?mm` subcommand [`register_mm_command`] added.
pub fn unregister_mm_command(zone: &mut Zone, name: &str) {
    hooks(zone).mm.remove(&name.to_ascii_lowercase());
}

pub(crate) fn mm_command(zone: &mut Zone, name: &str) -> Option<MmCommand> {
    hooks(zone)
        .mm
        .get(&name.to_ascii_lowercase())
        .map(|(_, f)| f.clone())
}

pub(crate) fn mm_usages(zone: &mut Zone) -> Vec<(String, String)> {
    hooks(zone)
        .mm
        .iter()
        .map(|(k, (u, _))| (k.clone(), u.clone()))
        .collect()
}

/// Whether any listener asks for the module's chat lines to `player` to be
/// left out ([`Events::quiet`]).
pub(crate) fn quiet(zone: &mut Zone, player: PlayerId) -> bool {
    let events = hooks(zone).events.clone();
    events.iter().any(|e| e.quiet(zone, player))
}

pub(crate) fn mode_of(zone: &mut Zone, name: &str) -> Option<Arc<dyn Mode>> {
    hooks(zone).modes.get(&mode_key(name)).cloned()
}

/// A match type as the modes are kept: lower case, and the Duel mode's old
/// name as [`DUEL_MODE`], so a zone still running the module under its old
/// name plays the same queues.
pub(crate) fn mode_key(name: &str) -> String {
    let key = name.to_ascii_lowercase();
    if key == OLD_DUEL_MODE {
        DUEL_MODE.to_owned()
    } else {
        key
    }
}

pub(crate) fn ratings(zone: &mut Zone) -> Arc<dyn Ratings> {
    hooks(zone).ratings.clone()
}

pub(crate) fn hold_hooks(zone: &mut Zone) -> Arc<dyn Holds> {
    hooks(zone).holds.clone()
}

pub(crate) fn matcher_hook(zone: &mut Zone) -> Arc<dyn Matcher> {
    hooks(zone).matcher.clone()
}

pub(crate) fn emit(zone: &mut Zone, f: impl Fn(&dyn Events, &mut Zone)) {
    let events = hooks(zone).events.clone();
    for e in &events {
        f(e.as_ref(), zone);
    }
}

/// The `matchmaking` module.
pub struct MatchmakingModule;

impl Module for MatchmakingModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        queue::load_config(zone);
        matcher::install(zone, me);
        holds::install(zone, me);
        team_versus::install(zone, me);
        wire::install(zone, me);
        lifecycle::install(zone, me);
        commands::install(zone, me);
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        zone.res.remove::<queue::State>();
        zone.res.remove::<Hooks>();
        board::uninstall(zone);
        matcher::uninstall(zone);
    }
}
