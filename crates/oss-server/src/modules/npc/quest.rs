//! The quest host: each arena's quests and world events, run by an
//! `oss_npc` quest engine (the npc page's "Running quests").
//!
//! - **One engine an arena.** An arena whose pack has quest files gets an
//!   engine when its world is built, from the same pack files, map regions,
//!   seed and pack settings ([`world::inputs`]). It lives while the world
//!   is not rebuilt: the world may be dropped when idle and built again
//!   meanwhile, and a quest that spawns an NPC builds it. When the arena's
//!   packs, its engine limits or its values for the pack's settings change,
//!   the world is rebuilt and the engine with it, and when the arena goes
//!   the engine goes: its running attempts end, stored as failed for their
//!   players, and its world flags are gone. An engine that
//!   doesn't build is warned of, and dialogue's `start_quest` then keeps
//!   its own session state ([`takes_start`]). A build or drop asked for
//!   while the engines step waits for the end of their tick.
//! - **Players.** A player entering the arena is added with the ledger the
//!   zone keeps for them (level, experience, flags and standing, through
//!   [`Progression`](super::dialogue::Progression) and the dialogue's
//!   session; money and items from the zone's ledger), which is sent again
//!   when it changes: at once after a dialogue action or a quest reward,
//!   else within a second. Fake players and the zone's bots
//!   take no part. A player leaving is removed after the tick's step, once
//!   its events are carried out, so what they did in that tick counts and
//!   is stored; that last step has their position and life as they left.
//!   Players entering are added after every arena has stepped, so one
//!   changing arenas in a tick is given what their old arena stored. A pid
//!   is a member's while the zone's player of it has their name: nothing
//!   of theirs goes to another player given it back in the same tick.
//! - **Participation.** A quest's or event's `who` says who takes part, as
//!   the engine decides it: `solo` (a quest's default) the player who
//!   started it; `party` them and, up to `party_max`, players on their team
//!   within `join_range` pixels of them (their team as it is when the
//!   attempt starts: every frequency change is fed as `freq_change`; a
//!   starter on the arena's spectator frequency takes part alone, npc
//!   0.17.0); `nearby` (an event's default, and
//!   only an event's) the players in or within `join_range` of its area (all
//!   players when it has none), and any who come near while it runs;
//!   `arena` everyone in the arena. Only participants are told of its
//!   progress and earn its rewards. Fake players and bots are never
//!   participants. A player's team is the one they had on entering the
//!   arena: the engine takes no later change, so one who changed team or
//!   went into spectator mode since is still matched on their old team
//!   (oss-core#166).
//! - **Instance limit and queue.** The engine runs at most two attempts of
//!   a quest at once. A start past that waits in the arena's queue, first in
//!   first out, up to `[Npc] QuestQueue` starts (default [`QUEST_QUEUE`]),
//!   and begins in the first step with room, as if started then. A start
//!   that finds the queue full (any, with 0) is refused, as "too many are
//!   running". A change to the setting applies from the next step; a
//!   lower one also refuses then the starts already queued past it, the
//!   oldest first (all of them, at 0). A queued start
//!   says nothing until it begins; one by a player who leaves is dropped.
//! - **What lasts.** Each player's repeat state (cooldowns, daily repeats,
//!   daily experience) and quest states are kept by name, not pid, in the
//!   zone's database ([`store`], table `npc_quest_state`), written when an
//!   attempt of theirs ends and when they leave, and given back when they
//!   enter any arena running the pack. A stored state that doesn't read is
//!   warned of and never written over. An attempt running at a restart is
//!   lost, and its state is read back as `failed`. World flags, running
//!   attempts and their timers belong to the arena's engine and end with it.
//! - **Clock.** The engine's clock is set to Unix seconds before its first
//!   step and every second after: the zone's time since the module first
//!   asked, from the real time then, or the real time if that is later;
//!   or, while a [`WallClock`] stands in for the real clock, its value
//!   plus the zone's time since it was first read.
//! - **Subscriptions.** A player's own state reaches the engine always: their
//!   position, `death`, `respawn`, `ship_change`, entering and leaving, which
//!   it keeps for conditions and for `enter` and `leave`. The other triggers
//!   are fed only while one of the arena's quests or events runs, or those
//!   its quests start on; an arena whose quests start only from a schedule,
//!   a signal, a world flag or a dialogue's `start_quest` is fed none of
//!   them while none runs ([`status`]). Its engine still steps each tick,
//!   for its schedules, timers and world flags. The exception is where
//!   the pack NPCs a quest's `near` centres on are. The host keeps where
//!   each one last was, from its spawn on, and sends the engine the
//!   `npc_move` of each that moved since the engine was last told: in
//!   every step while a quest or event runs, in any other step that has a
//!   trigger for the engine, and in every step of an arena whose pack can
//!   start a quest with none (`self_starts`: a start on `enter` or `leave`,
//!   which the engine finds from positions, a schedule, a world flag, a
//!   signal one of the pack's quests raises, or any start the host doesn't
//!   feed), and in the step after the last attempt running ended, where a
//!   start the queue held begins. So a quest always has the centres in the
//!   step it starts, as the engine reads `near` then. Only an arena whose quests all start on
//!   what the host feeds (dialogue, `start_quest`, a death, ...) skips the
//!   moves of a patrolling NPC while nothing runs: `near` can't start a
//!   quest.
//! - **Triggers.** From the zone: `enter_arena`, `leave_arena` (the player's
//!   removal), `death`, `ship_change` and `respawn` (a player killed is back
//!   when the NPCs see them again). From the world: `npc_hp` (health as a
//!   fraction, when it changes, of the NPCs the quests track; 0 at a death),
//!   then a death as [`npc_died`] says (a player's `kill` is also the
//!   NPC's death, npc 0.12.0, and every NPC of an id that dies counts,
//!   npc 0.13.0), `npc_move`, `npc_state`, `npc_phase`
//!   and `npc_arrive` (an NPC coming into an area, or within [`ARRIVE_PX`]
//!   of a point, that a quest's `npc_arrive` names). From dialogue: `talk`,
//!   `choice` and `start_quest`. From the zone's balls, flags, prizes and
//!   turrets: `ball_carry`, `ball_drop` and `ball_goal` (a ball picked up,
//!   dropped or scoring), `flag_pickup` and `flag_drop` (at the place the
//!   flag is put back), `prize` (a green) and `attach` (to a host).
//!   `hit_taken` comes from the client's own damage reports, over
//!   `watchdamage`, while it is wanted (`watch`), and from the server's
//!   own estimate of NPCs' shots ([`hit_estimated`]), so a client that
//!   doesn't report still fails a no-hit goal it is shot through; its own
//!   report, where it sends one, is the hit instead of the estimate
//!   ([`combat`](super::combat)). `watchdamage` is opt-in (the shipped
//!   `modules.conf` leaves it out), and without it no client's report
//!   reaches a quest, only the estimate of NPCs' shots (not players' or
//!   turrets'): where a pack's quests read hits (a `hit_taken` trigger, or
//!   a condition on `hits_taken`) and it isn't loaded, the engine's build
//!   warns, and the arena's staff (as the `[Rpg] EntryFlag` judges them)
//!   are told on entering while it stays out (read then, so `?rmmod` and
//!   `?insmod` count at once). An estimated hit reaches a quest a second
//!   after the shot, so one in a timed goal's last second can land after
//!   the goal is done; a report more than a second late is a second hit.
//! - **Several NPCs of one id.** The host gives each NPC of a pack id its
//!   own `instance` number (npc 0.20.0) on every `npc_move`, `npc_hp`,
//!   `kill`, `npc_death` and `npc_gone` it reports, so the engine keeps
//!   them apart:
//!   an `npc_hp` threshold on the id reads the lowest health among the
//!   living ones, a `near` on the id is near any living one, and each
//!   death counts once. Numbers come from a counter per id in the arena's
//!   engine, one after another from 0, and each spawn (a respawn too)
//!   takes the next: the engine keeps dead numbers as merged ranges, which
//!   stay one range only while numbers are given in order. A number is
//!   taken at the NPC's first report after its spawn, and let go at its
//!   death, or at its despawn, sent as an `npc_gone` (npc 0.24.0) that
//!   counts no death. Past 2147483647, the largest the spec allows, the counter
//!   starts again at 0; an old number given again is a new NPC to the
//!   engine, as a move brings a dead instance back afresh. `npc_state` and
//!   `npc_phase` name the id alone, as the spec has them. A quest's own
//!   spawn, named by `@<ref>`, is one NPC and needs no number.
//! - **Actions.** `spawn` and `spawn_group` spawn into the arena's world at
//!   the place or pixels given, within the zone's NPC limits as the
//!   engine's own spawns are (one with no room is refused, logged). A
//!   refused spawn with a `ref` is tried again once a second while its
//!   attempt runs, before the step's new spawns and under the same limits
//!   (never the boss reserve), so a goal on its `@ref` can still be met: one
//!   for each of the attempt's refs (a new spawn of the ref drops it), at
//!   most [`MAX_WAITING_SPAWNS`] in the arena, and none once the arena's
//!   world is dropped as idle. One without a `ref` is not retried; a count
//!   by NPC id is met by any NPC of the id. When a quest's attempt ends with
//!   none of its players left (the last one left), the NPCs it spawned are
//!   despawned; an event's stay, since it goes on with nobody in it.
//!   `despawn` and `bark` act on the quest's NPC, or on the living NPCs of the
//!   id. A `despawn` by `@ref` also drops the spawn it names still waiting for
//!   room. One by NPC id despawns no quest NPC (npc.md, "A quest's NPCs"), so
//!   it leaves the quest's own spawns of the id alone, those made and those
//!   still waiting for room alike. `message` goes to the participants or the
//!   arena as an arena message, `banner` to the HUD (and as a message to
//!   players without a game HUD), and `sound` as the sound byte of an empty
//!   arena message, at most [`TEXTS_PER_SECOND`] of the three each second to
//!   each audience:
//!   an attempt's participants, or the arena. One busy rule uses up only
//!   its own audience's, so another attempt's texts still go.
//!   `bricks` are kept along a path until the attempt's `clear_bricks` or
//!   its end, at most [`MAX_QUEST_BRICKS`] in an arena at once (a set past
//!   that is refused, warned); `lvz` shows or hides a map object.
//! - **Quest balls and flags.** `spawn_ball` puts a ball on the map at the
//!   place given, in an arena with no goal game (no balls of its own, and
//!   no `points_goal`): there the quests' balls are the arena's only balls,
//!   in slots the host adds to its ball count, so no score counts them. In
//!   an arena with a goal game, with a ball the quests don't hold in play
//!   (a staff `?ballcount`), or with a game being played back, it places
//!   nothing and warns once. If the ball count is raised past what the host
//!   left it at, or the arena takes on a goal game, while quest balls are
//!   out, the quests let go of them and leave every ball to the zone; while
//!   a game is played back they are left as the playback has them.
//!   `spawn_flag` puts a flag there. In an arena whose flag game carries
//!   flags it is held apart from the game (`flagcore::hold_flag`): the game
//!   leaves it out of its counts, its carry limit, its win and its resets.
//!   In one with no flag game it is placed with `flagcore::spawn_flag`, and
//!   taken, dropped and reset as such flags are. In a turf game it places
//!   nothing and warns once, so its `@ref` names no flag.
//!   An arena holds at most [`MAX_QUEST_BALLS`] quest balls and
//!   [`MAX_QUEST_FLAGS`] quest flags at once; more are refused (warned).
//!   Each ball or flag is the attempt's. While the attempt runs, one the
//!   zone takes away (a reset game, a goal, a ball count set lower, a flag
//!   taken off the map) is put back where it was spawned at the next step. When
//!   the attempt ends it is taken off the map: the ball count shrinks back
//!   while its last slots are free, a free slot below a live one is held off
//!   the map where no client can take it, and a flag's slot is kept, beyond
//!   the engine's life, for the arena's next quest flag, and given back to
//!   the game (`flagcore::release_flag`). A ball or flag the
//!   quests didn't spawn reaches the engine under an index no spawn is
//!   given ([`ARENA_BALL`] plus its id, npc 0.19.0; a flag [`ARENA_FLAG`]
//!   plus its id, npc 0.25.0), so a goal on a `@ref` counts only the one it
//!   names, and the engine follows the carrier of a zone ball or flag as of
//!   a quest's. A flag the carrier's client drops, by hand or by its drop
//!   timer, is a `flag_drop`, or, while nothing wants a `flag_drop`, a
//!   `flag_lost`, so it still ends a carry an earlier attempt saw begin
//!   (oss-server#575). A flag that leaves its carrier with no drop
//!   is a `flag_lost` (npc 0.26.0): a flag game's reset or victory, for
//!   each flag still carried that no module holds, and any other take-back
//!   (`Cleanup::Other`), such as a standalone reset or a quest flag taken
//!   back when its attempt ends. A ball taken from its carrier with no
//!   throw is a `ball_lost` (npc 0.27.0), quest running or not: a death, a
//!   ship or team change or leaving the arena (whose drop is no
//!   `ball_drop`), and a ball the zone places anew or takes off the map
//!   (a game's end, a lower ball count, a quest ball taken back). So is a
//!   throw while nothing wants a `ball_drop`, which ends a carry an
//!   earlier attempt saw begin (oss-server#517). The carries and the
//!   losses are kept apart from the arena's engine, so a loss during the
//!   engine's own step is still no `ball_drop`.
//! - **Other world actions.** `prize` gives each
//!   participant in a ship the prize, as a purchase does; `warp` sends them
//!   to the place's point. A ball's `lvz` has no host call to draw an object
//!   on a ball and is logged. `music` is sent as a `CUE` (`play`, `music`)
//!   on the `pack_idx` of the pack whose quest file it is in (the world's own
//!   when that is not known), to each player `to` names who holds that pack
//!   and was granted `pack_cues` ([`extension::send_cue`], npc 0.37.2);
//!   others hear nothing. `npc_state`, `npc_path` and `npc_attitude` have no
//!   host call yet, and each is logged at debug.
//! - **Rewards.** The engine gives each participant their rewards and
//!   reports each change; the host carries it out on their lasting records
//!   (`reward`): experience (reason `quest`), flags and standing through
//!   the RPG layer, credits into their wallet with a `REWARD` notice named
//!   for the quest, items into their current hull (taken from it first),
//!   and a won loot drop of points as `FlagPoints`. Loot is rolled for each
//!   participant. Bots and fake players earn nothing. The engine is then
//!   given the zone's values again, so an item the catalogue doesn't have
//!   (or past what a hull holds) is gone from the engine too; without the
//!   RPG layer, experience, flags and standing, and without the items
//!   module money and items, are kept only in the engine's copy.
//! - **Titles, looks, banners and records.** A `title`, `look` or
//!   `grant_banner` is given by name through the zone's grants, so it
//!   lasts: the item is the pack's own id among the rewards its
//!   `rewards.toml` registered ([`packrewards`]).
//!   A banner of a banner pack the quest pack uses comes by its reference
//!   (`<banner pack>/<key>`) and is found as the banner kind names it; a
//!   bare key is the quest pack's own reward. Another pack's quest names a
//!   bare key `<pack_id>:<key>` (npc 0.38.0), resolved among that pack's
//!   own `uses_banners`; a key none or several of them have is not granted
//!   (npc 0.39.0). One the zone doesn't know is logged at debug. The
//!   engine is given the titles, looks and banners the player holds,
//!   banner packs' by reference (and as `<pack_id>:<key>` for each other
//!   pack that resolves its key to it). A `record` keeps the member's time to
//!   finish on its board when it beats their best: one best (lowest) time a
//!   board per player in the zone, whatever pack's quest or arena kept it,
//!   as npc.md's "Lasting results" says (`npc_records`,
//!   [`store::save_record`]). The engine's own record starts empty each time
//!   a player enters, so its `best` is not used.
//! - **Progress.** A player's tracker is their latest running quest, sent
//!   as `HUD_QUEST` to players with a game HUD; others get its starts,
//!   stages, goals, ends and the last minute of a time limit as messages.
//!   `?quest` lists the player's running quests and their stages.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use oss_npc::engine::{Region, SpawnFrom};
use oss_npc::quest::{Action as Do, Engine, Event as QuestEvent, Npc, Spot, Trigger};
use oss_proto::common::{Brick, chat_type};
use oss_proto::ext::cues::{Cue, CueKind, CueOp};
use oss_proto::s2c::{PrizeReceive, WarpTo};
use serde_json::{Value as J, json};

use crate::arena::ArenaId;
use crate::commands::{Invocation, Target};
use crate::lua::hud::{self, Goal, Quest, QuestTimer, Style};
use crate::lua::ledger::Store;
use crate::net::SendFlags;
use crate::player::{ClientKind, PlayerId};
use crate::registry::{Owner, Scope};
use crate::time::TICKS_PER_SECOND;
use crate::zone::Zone;

use super::super::arenaman::{ArenaAction, ArenaActionKind};
use super::super::chat::{self, Chat};
use super::super::stats::{Stats, stat};
use super::super::watchdamage;
use super::super::{anticheat, balls, bricks, flagcore, game, mapdata, objects, record};
use super::super::{banners, bots, extension, grants, items, packrewards, persist};
use super::dialogue;
use super::encounter;
use super::store;
use super::world::{self, ArenaNpcs};

/// How near a point an NPC comes to arrive there, in pixels. The spec
/// doesn't fix it; this is the host's choice.
pub const ARRIVE_PX: i64 = 32;

/// How long a quest's banner shows, in milliseconds.
const BANNER_MS: u16 = 3000;

/// The most quest `message`, `banner` and `sound` actions, together, sent
/// to one audience (an attempt's participants, or the arena) in one whole
/// second; the rest are dropped. As for barks
/// ([`dialogue::BARKS_PER_SECOND`]): a rule on a trigger that can come
/// every tick, such as `enter` and `leave` for a player going back and
/// forth across a region's edge, can't flood its audience, and leaves the
/// other attempts' texts alone.
pub const TEXTS_PER_SECOND: u32 = 3;

/// The seconds left of a time limit that classic participants are told.
const COUNTDOWN: [i64; 3] = [60, 30, 10];

/// The triggers of a player's own state, always fed: the engine keeps
/// whether they are alive and present and their ship from them.
const STATE_KINDS: [&str; 5] = [
    "death",
    "enter_arena",
    "leave_arena",
    "respawn",
    "ship_change",
];

/// The other triggers a host feeds, only while they are wanted.
pub const PURE_KINDS: [&str; 17] = [
    "choice",
    "hit_taken",
    "kill",
    "npc_arrive",
    "npc_death",
    "npc_hp",
    "npc_move",
    "npc_phase",
    "npc_state",
    "talk",
    "attach",
    "ball_carry",
    "ball_drop",
    "ball_goal",
    "flag_drop",
    "flag_pickup",
    "prize",
];

const QUEST_HELP: &str = "Module: npc\nTargets: none\nArgs: none\nLists your running quests and what each asks of you now.\n";

/// What an arena's engine is fed: everything while a quest or event runs
/// in it (`all`), else its players' state and the triggers its quests
/// start on (`idle`). `hp_ids` are the NPC ids whose health its quests
/// read, and `near_ids` those a `near` centres on, whose positions it is
/// always given.
#[derive(Debug, Clone, Default)]
struct Wants {
    all: bool,
    idle: BTreeSet<&'static str>,
    hp_ids: BTreeSet<String>,
    near_ids: BTreeSet<String>,
}

impl Wants {
    fn has(&self, kind: &str) -> bool {
        self.all || STATE_KINDS.contains(&kind) || self.idle.contains(kind)
    }

    /// Whether NPC `n` of `st` is one a `near` centres on: a pack NPC, by
    /// id. A quest's own spawn is named by `@ref` (npc 0.12.0).
    fn near(&self, st: &ArenaNpcs, n: usize) -> bool {
        !self.near_ids.is_empty()
            && !st.quest_spawns.contains_key(&n)
            && st
                .at
                .get(&n)
                .is_some_and(|(id, _)| self.near_ids.contains(id))
    }

    /// Whether the health of NPC `n` of `st` is tracked.
    fn tracks(&self, st: &ArenaNpcs, n: usize) -> bool {
        st.quest_spawns.contains_key(&n)
            || st
                .at
                .get(&n)
                .is_some_and(|(id, _)| self.hp_ids.contains(id))
    }
}

/// Each arena's [`Wants`], where the zone's handlers read them.
#[derive(Default)]
struct Feeds(HashMap<ArenaId, Wants>);

/// What happened since the last quest tick.
enum In {
    Join(ArenaId, PlayerId),
    /// `p` left, as they were then.
    Leave(ArenaId, PlayerId, Option<Last>),
    Fire(ArenaId, Trigger),
    /// NPC `n` moved.
    Move(ArenaId, usize, Npc, i64, i64),
    /// NPC `n`'s health, as a fraction.
    Hp(ArenaId, usize, Npc, f64),
    /// NPC `n` died, killed by a player or not.
    Died(ArenaId, usize, Npc, Option<PlayerId>),
    /// A new NPC at index `n`.
    Fresh(ArenaId, usize),
    /// NPC `n`, of a pack id, left without dying (npc 0.24.0).
    Gone(ArenaId, usize, String),
    /// A player's ledger changed.
    Refresh(PlayerId),
    /// The arena's `[Npc] QuestQueue` changed: this many starts queue.
    QueueLimit(ArenaId, usize),
    /// The arena's spectator frequency, read again when its settings change.
    SpecFreq(ArenaId, i64),
}

#[derive(Default)]
struct Inbox(Vec<In>);

/// The zone's clocks for the engines ([`unix_now`]): the real clock's
/// first Unix second and the zone tick then, and the [`WallClock`]'s value
/// and the zone tick it was first read.
#[derive(Default)]
struct Clock {
    real: Option<(i64, u64)>,
    wall: Option<(i64, u64)>,
}

/// The quest table is made.
struct Tables;

/// How many takes of the engines out of the zone's worlds
/// ([`take_engines`]) are not yet put back: while any is, a [`build`] or
/// [`drop_arena`] waits in `later`, in order, until the last is back, so
/// that no engine is made beside one being stepped, or put back over one
/// dropped. A count, not a flag, so that a take within a take can't end
/// the wait while the outer one is still out.
#[derive(Default)]
struct Stepping {
    out: u32,
    later: Vec<(ArenaId, bool)>,
}

/// Whether the engines are out; if so, `arena`'s build (`true`) or drop
/// waits until they are back.
fn deferred(zone: &mut Zone, arena: ArenaId, build: bool) -> bool {
    let s = zone.res.get_or_default::<Stepping>();
    if s.out > 0 {
        s.later.push((arena, build));
        tracing::debug!(target: "npc", arena = arena.0, build, "quest engine change waits for the quest tick's end");
    }
    s.out > 0
}

/// The arenas told of having no engine for dialogue's `start_quest`.
#[derive(Default)]
struct NoEngine(BTreeSet<ArenaId>);

/// What the arena's quests are, as the host shows them.
#[derive(Debug, Default)]
struct Info {
    name: String,
    quiet: bool,
    time_limit: i64,
    /// Its start's `region`, its attempts' anchor unless one is picked.
    region: String,
    stages: Vec<StageInfo>,
    /// An event (`kind = "event"`): it runs on when nobody is in it.
    event: bool,
}

#[derive(Debug, Default)]
struct StageInfo {
    id: String,
    text: String,
    goals: Vec<GoalInfo>,
}

#[derive(Debug, Default)]
struct GoalInfo {
    id: String,
    text: String,
    count: i64,
    hidden: bool,
    optional: bool,
}

/// A place a pack names, as the host reads it.
#[derive(Debug, Clone)]
enum Shape {
    Circle(i64, i64, i64),
    Rect(i64, i64, i64, i64),
    Polygon(Vec<(i64, i64)>),
    Point(i64, i64),
}

/// The pack's places, over the map's regions.
#[derive(Debug, Default)]
struct Places {
    shapes: BTreeMap<String, Shape>,
    paths: BTreeMap<String, Vec<(i64, i64)>>,
    regions: BTreeMap<String, Region>,
}

/// A leaving player as they were when they left: their last step is
/// given these, since their pid may be another player's by then.
#[derive(Debug, Clone)]
struct Last {
    name: String,
    at: (i64, i64),
    alive: bool,
}

/// A player the engine has.
#[derive(Debug)]
struct Member {
    /// Their name: the pid is theirs while the zone's player of it has it.
    name: String,
    /// Their [`store::player_key`].
    key: String,
    /// As they were when they left, while they wait to be removed.
    last: Option<Last>,
    /// The packs whose stored state for them didn't read: left as it is,
    /// never written over.
    unreadable: BTreeSet<String>,
    /// Their quest states.
    quests: BTreeMap<String, String>,
    /// The pack each quest's state and repeat state in play is stored
    /// under ([`place`]).
    from: BTreeMap<String, String>,
    /// What each pack stored that is not in play (another pack's entry of
    /// the same quest is), as it was read: stored again with that pack's
    /// part, never moved or dropped.
    held: BTreeMap<String, J>,
    /// The ledger fields last given the engine.
    sent: J,
    /// Dead to the NPCs since a `death` trigger.
    dead: bool,
    /// The attempt on their tracker.
    shown: Option<usize>,
    /// Their damage is being watched ([`watch`]).
    watching: bool,
}

/// A quest spawn the NPC room refused, waiting for a place.
#[derive(Debug, Clone)]
struct WaitingSpawn {
    /// The attempt that spawned it.
    inst: usize,
    /// The NPC's id.
    npc: String,
    /// Where, in pixels.
    at: (i64, i64),
    /// Its quest NPC index.
    index: usize,
    /// The `ref` it was spawned under.
    name: String,
}

/// A running attempt, as its events tell it.
#[derive(Debug)]
struct Run {
    quest: String,
    members: BTreeSet<i64>,
    stage: Option<usize>,
    goals: BTreeMap<String, (i64, bool)>,
    /// The zone tick it started.
    start: u64,
    told: BTreeSet<i64>,
    ended: bool,
    /// The area its `@` areas name, when a `npc_arrive` of its quest does.
    anchor: Option<String>,
}

/// Bricks a running attempt keeps along one path place.
#[derive(Debug)]
struct PathBricks {
    /// Tile segments `(x1, y1, x2, y2)`.
    segs: Vec<(i32, i32, i32, i32)>,
    /// The zone tick to drop them again on.
    redrop: u64,
    /// The bricks dropped for it that may still be live.
    dropped: Vec<Brick>,
}

/// Which of an arena's packs keeps what of a player's quest state: each
/// pack keeps its own quests' states and repeat state under its own id, as
/// npc.md's "Lasting results" says (record times are the zone's, not a
/// pack's: [`record`]). Quest ids are file
/// stems, which a merged pack holds once, so a quest's pack is that of its
/// quest file.
#[derive(Debug, Default)]
struct QuestPacks {
    /// The arena's pack ids, the world's own first.
    ids: Vec<String>,
    /// The pack of each quest file, by quest id.
    quests: BTreeMap<String, String>,
    /// The `uses_banners` of each of the arena's packs that has a
    /// `server/rewards.toml`, in its order: where that pack's bare banner
    /// keys are resolved.
    uses_banners: BTreeMap<String, Vec<String>>,
}

impl QuestPacks {
    /// The world's own pack id.
    fn own(&self) -> &str {
        self.ids
            .first()
            .map_or(dialogue::FALLBACK_PACK_ID, String::as_str)
    }

    /// The pack `m`'s state of `quest` is stored under: where [`place`] put
    /// it, else (a quest first played here) its quest file's pack, else the
    /// world's own.
    fn of_quest<'a>(&'a self, m: &'a Member, quest: &str) -> &'a str {
        m.from
            .get(quest)
            .or_else(|| self.quests.get(quest))
            .map_or(self.own(), String::as_str)
    }

    /// The pack and bare name of flag `flag` as the engine names it: bare
    /// for the world's own pack, `<pack_id>/<flag>` for another of the
    /// arena's.
    fn flag<'a>(&'a self, flag: &'a str) -> (&'a str, &'a str) {
        match flag.split_once('/') {
            Some((pack, bare)) if self.ids.iter().any(|i| i == pack) => (pack, bare),
            _ => (self.own(), flag),
        }
    }

    /// The banner pack banner that `pack`'s bare banner `key` names among
    /// that pack's own `uses_banners` (npc.md, "Banner references"): the
    /// zone's banner id when exactly one of those banner packs the zone has
    /// holds the key.
    fn pack_banner(&self, zone: &Zone, pack: &str, key: &str) -> Banner {
        let mut found: Vec<u32> = self
            .uses_banners
            .get(pack)
            .into_iter()
            .flatten()
            .filter_map(|used| {
                let reference = format!("{used}/{key}");
                grants::find(zone, "banner", &reference).filter(|&id| {
                    banners::reference(zone, id).is_some_and(|r| r.eq_ignore_ascii_case(&reference))
                })
            })
            .collect();
        found.sort_unstable();
        found.dedup();
        match found[..] {
            [] => Banner::None,
            [id] => Banner::One(id),
            _ => Banner::Several,
        }
    }
}

/// What a pack's bare banner key names among its `uses_banners`
/// ([`QuestPacks::pack_banner`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Banner {
    /// No banner pack it uses has the key.
    None,
    /// The one banner that has it.
    One(u32),
    /// More than one banner pack it uses has the key.
    Several,
}

/// `uses_banners` of the arena's `server/rewards.toml`, under the pack that
/// file came from (`file_packs`): no pack without one, and an empty list
/// for one that doesn't parse.
fn uses_banners(
    files: &BTreeMap<String, String>,
    file_packs: &BTreeMap<String, String>,
) -> BTreeMap<String, Vec<String>> {
    const REWARDS: &str = "server/rewards.toml";
    let (Some(text), Some(pack)) = (files.get(REWARDS), file_packs.get(REWARDS)) else {
        return BTreeMap::new();
    };
    let used: Vec<String> = text
        .parse::<toml::Table>()
        .ok()
        .and_then(|t| t.get("uses_banners").and_then(|v| v.as_array()).cloned())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    BTreeMap::from([(pack.clone(), used)])
}

/// The repeat state's fields, each keyed by quest ([`Engine::run_state`]).
const RUN_FIELDS: [&str; 3] = ["last_end", "day", "xp_day"];

/// One arena's quests.
pub struct ArenaQuests {
    engine: Engine,
    packs: QuestPacks,
    info: BTreeMap<String, Info>,
    wants: Wants,
    places: Places,
    /// The places `npc_arrive` triggers name.
    arrive: BTreeSet<String>,
    /// The points `npc_arrive` triggers give as pixels.
    pixels: Vec<(i64, i64)>,
    /// The quests whose `npc_arrive` names an `@` area.
    anchored: BTreeSet<String>,
    players: BTreeMap<i64, Member>,
    runs: BTreeMap<usize, Run>,
    /// The bricks each running attempt keeps, by its engine instance and
    /// the path place's id.
    bricks: BTreeMap<(usize, String), PathBricks>,
    /// Triggers for the next step: the players added since.
    next: Vec<Trigger>,
    /// Players who left, removed after this tick's step.
    leaving: Vec<i64>,
    /// The quest NPC indices each attempt spawned, by its engine instance,
    /// while it runs ([`abandoned`]).
    spawned: BTreeMap<usize, BTreeSet<usize>>,
    /// The quest spawns the arena's NPC room refused, tried again at each
    /// step while their attempt runs ([`respawn_waiting`]).
    waiting: Vec<WaitingSpawn>,
    /// The zone tick at which the waiting spawns are next tried.
    retry_at: u64,
    /// NPCs inside the places `npc_arrive` names (`""` for any point given
    /// as pixels).
    inside: BTreeSet<(usize, String)>,
    /// Each NPC's health as last sent.
    hp: BTreeMap<usize, f64>,
    /// The position last sent of each NPC a `near` centres on
    /// ([`Wants::near`]): one that hasn't moved isn't sent again.
    placed: BTreeMap<usize, (i64, i64)>,
    /// Where each NPC a `near` centres on is, by its id, if it moved since
    /// the engine was last told: sent with the step's next triggers.
    centres: BTreeMap<usize, (Npc, (i64, i64))>,
    /// The instance number of each pack NPC the engine has been told of
    /// since its spawn, by NPC index (npc 0.20.0).
    instances: BTreeMap<usize, u32>,
    /// Each pack NPC id's next instance number.
    next_instance: BTreeMap<String, u32>,
    /// Whether a quest of the pack can start with no trigger from the host
    /// (see the module doc): then `centres` go every step.
    self_starts: bool,
    /// Whether the last step ended the last attempt running: a start
    /// waiting in the queue may begin in the next, so `centres` go then.
    drained: bool,
    /// The whole second of the last quest text, and how many each audience
    /// was sent in it ([`TEXTS_PER_SECOND`]): `None` the arena, else the
    /// participants they went to, by their pids, so an attempt failed and
    /// started again by the same players shares theirs.
    texts: (u64, BTreeMap<Option<BTreeSet<i64>>, u32>),
    /// [`PURE_KINDS`] triggers given the engine.
    fed: u64,
    /// Ledger updates given the engine (`set_player_data`).
    sends: u64,
    /// The quest balls `spawn_ball` made, by the zone's ball id.
    balls: BTreeMap<usize, Held>,
    /// The quest flags `spawn_flag` made, by the zone's flag id.
    flags: BTreeMap<usize, Held>,
    /// Quest balls scored, put back where they were spawned at the next
    /// step: the zone puts a scored ball back as a game ball.
    rehome: BTreeSet<usize>,
    /// The ball count the host last left the arena at, while it holds
    /// quest balls: a count above it was set by someone else.
    ball_count: Option<usize>,
    /// A `spawn_ball` the arena's balls kept out was warned of.
    ball_warned: bool,
    /// A `spawn_flag` with no flag game to carry it was warned of.
    flag_warned: bool,
    /// Flags dropped and not yet placed: `fid` → the carrier's pid, from
    /// `FlagLost`, resolved by the next `FlagOnMap`.
    drops: BTreeMap<usize, i64>,
    /// The place each dropped flag was put, by the carrier's pid, used as
    /// their position for the `flag_drop` trigger's `at`.
    drop_at: BTreeMap<i64, (i64, i64)>,
    /// The quests that read hits, by name: while the watchdamage module
    /// isn't loaded, the arena's staff are told on entering.
    no_hit: Vec<String>,
}

/// An arena's quest host as tests and staff see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// Running attempts.
    pub running: usize,
    /// The [`PURE_KINDS`] triggers the engine is fed now; its players'
    /// state always is.
    pub subscribed: Vec<&'static str>,
    /// [`PURE_KINDS`] triggers fed so far.
    pub fed: u64,
    /// Ledger updates given the engine so far, after the ones players
    /// entered with.
    pub ledger_sends: u64,
}

/// The ids of the quests among a pack's files.
pub fn quest_ids(files: &BTreeMap<String, String>) -> BTreeSet<String> {
    files
        .keys()
        .filter_map(|p| {
            p.strip_prefix("server/quests/")?
                .strip_suffix(".quest.toml")
        })
        .filter(|id| !id.contains('/'))
        .map(str::to_owned)
        .collect()
}

/// The arena's quest host, if it has one.
pub fn status(zone: &Zone, arena: ArenaId) -> Option<Status> {
    super::with(zone, |n| {
        n.quests.get(&arena).map(|q| Status {
            running: running(q),
            subscribed: PURE_KINDS.into_iter().filter(|k| q.wants.has(k)).collect(),
            fed: q.fed,
            ledger_sends: q.sends,
        })
    })
    .flatten()
}

fn running(q: &ArenaQuests) -> usize {
    q.runs.values().filter(|r| !r.ended).count()
}

/// Whether `arena`'s quest engine takes dialogue's `start_quest`: it has
/// one. An arena whose engine didn't build is warned of, once.
pub fn takes_start(zone: &mut Zone, arena: ArenaId) -> bool {
    if zone
        .res
        .get::<Feeds>()
        .is_some_and(|f| f.0.contains_key(&arena))
    {
        return true;
    }
    if zone.res.get_or_default::<NoEngine>().0.insert(arena) {
        tracing::warn!(target: "npc", arena = arena.0, "no quest engine: dialogue keeps start_quest's state itself");
    }
    false
}

fn wants(zone: &Zone, arena: ArenaId, kind: &str) -> bool {
    zone.res
        .get::<Feeds>()
        .and_then(|f| f.0.get(&arena))
        .is_some_and(|w| w.has(kind))
}

fn push(zone: &mut Zone, e: In) {
    zone.res.get_or_default::<Inbox>().0.push(e);
}

fn kind(t: &Trigger) -> &'static str {
    match t {
        Trigger::Death { .. } => "death",
        Trigger::Kill { .. } => "kill",
        Trigger::ShipChange { .. } => "ship_change",
        Trigger::FreqChange { .. } => "freq_change",
        Trigger::Respawn { .. } => "respawn",
        Trigger::EnterArena { .. } => "enter_arena",
        Trigger::LeaveArena { .. } => "leave_arena",
        Trigger::NpcHp { .. } => "npc_hp",
        Trigger::NpcMove { .. } => "npc_move",
        Trigger::NpcState { .. } => "npc_state",
        Trigger::NpcPhase { .. } => "npc_phase",
        Trigger::NpcArrive { .. } => "npc_arrive",
        Trigger::NpcDeath { .. } => "npc_death",
        Trigger::Talk { .. } => "talk",
        Trigger::Choice { .. } => "choice",
        Trigger::StartQuest { .. } => "start_quest",
        Trigger::BallCarry { .. } => "ball_carry",
        Trigger::BallGoal { .. } => "ball_goal",
        Trigger::BallDrop { .. } => "ball_drop",
        Trigger::FlagPickup { .. } => "flag_pickup",
        Trigger::FlagDrop { .. } => "flag_drop",
        Trigger::FlagLost { .. } => "flag_lost",
        Trigger::BallLost { .. } => "ball_lost",
        Trigger::Prize { .. } => "prize",
        Trigger::Attach { .. } => "attach",
        Trigger::HitTaken { .. } => "hit_taken",
        _ => "",
    }
}

/// Passes `t` to `arena`'s engine at its next step, if it wants it now. A
/// `start_quest` always goes. An NPC's death or kill never comes this way:
/// it goes only through [`npc_died`], which sends a kill while `kill` or
/// `npc_death` is wanted (a kill is also the NPC's death, npc 0.12.0).
pub fn fire(zone: &mut Zone, arena: ArenaId, t: Trigger) {
    let k = kind(&t);
    // a freq_change is no quest's trigger, but what parties match on
    // (npc 0.17.0), so it always goes; so do a flag_lost (npc 0.26.0) and a
    // ball_lost (npc 0.27.0), which only end a carry: with no quest running
    // they end one an earlier attempt saw begin, which a later quest would
    // otherwise still count
    if k == "start_quest"
        || k == "freq_change"
        || k == "flag_lost"
        || k == "ball_lost"
        || wants(zone, arena, k)
    {
        push(zone, In::Fire(arena, t));
    }
}

/// `p`'s ledger changed: the engine is given it at its next step.
pub fn refresh(zone: &mut Zone, p: PlayerId) {
    push(zone, In::Refresh(p));
}

/// `p` entered `arena`.
pub fn enter(zone: &mut Zone, arena: ArenaId, p: PlayerId) {
    push(zone, In::Join(arena, p));
}

/// `p` left `arena`: how they were is kept for their last step.
pub fn leave(zone: &mut Zone, arena: ArenaId, p: PlayerId) {
    let last = zone.players.get(p).map(|x| Last {
        name: x.name.clone(),
        at: (i64::from(x.pos.x), i64::from(x.pos.y)),
        alive: !x.ship.is_spec() && !super::is_dead(zone, p),
    });
    push(zone, In::Leave(arena, p, last));
}

/// The prize names by SubSpace prize number (1-based), as the pack checker
/// (`check/quest.rs` in oss-npc) names them.
const PRIZES: [&str; 28] = [
    "recharge",
    "energy",
    "rotation",
    "stealth",
    "cloak",
    "xradar",
    "warp",
    "guns",
    "bombs",
    "bounce",
    "thrust",
    "speed",
    "full_charge",
    "shutdown",
    "multifire",
    "proximity",
    "super",
    "shields",
    "shrapnel",
    "antiwarp",
    "repel",
    "burst",
    "decoy",
    "thor",
    "multiprize",
    "brick",
    "rocket",
    "portal",
];

/// The quest engine's prize name for SubSpace prize `n` (1-based), or none
/// for no prize or one the checker doesn't name.
fn prize_name(n: i16) -> Option<&'static str> {
    PRIZES
        .get(usize::try_from(n).ok()?.checked_sub(1)?)
        .copied()
}

/// Where the indices of the balls and flags the quests didn't spawn start:
/// the zone's id plus this (npc 0.19.0's arena balls). The engine gives its
/// spawns indices from 0 up, one each, so none reaches it, and a goal on a
/// `@ref` never counts a ball or flag the quest didn't make. A goal naming
/// no ball or flag counts any.
pub use oss_npc::quest::ARENA_BALL;

/// Where the indices of the zone's own flags start: the flag's id plus this
/// (npc 0.25.0's arena flags, after the arena balls'). Like [`ARENA_BALL`],
/// no spawn reaches it and no `@ref` names it.
pub use oss_npc::quest::ARENA_FLAG;

/// The quest engine's ball index for the zone's ball `ball`: the index of
/// the quest ball `spawn_ball` made there, else [`ARENA_BALL`] plus its id.
fn ball_index(zone: &Zone, arena: ArenaId, ball: usize) -> usize {
    super::with(zone, |n| {
        n.quests
            .get(&arena)
            .and_then(|q| q.balls.get(&ball).map(|h| h.index))
    })
    .flatten()
    .unwrap_or(ARENA_BALL.saturating_add(ball))
}

/// The quest engine's flag index for the zone's flag `fid`: the index of
/// the quest flag `spawn_flag` made there, else [`ARENA_FLAG`] plus its id
/// (an id past 255 reaches no quest).
fn flag_index(zone: &Zone, arena: ArenaId, fid: usize) -> usize {
    super::with(zone, |n| {
        n.quests
            .get(&arena)
            .and_then(|q| q.flags.get(&fid).map(|h| h.index))
    })
    .flatten()
    .unwrap_or(ARENA_FLAG.saturating_add(fid))
}

/// `BallPickup`: the zone's ball `ev.ball` was picked up: `ball_carry`. The
/// carry is kept, with the engine's index for the ball, so a ball later
/// taken from its carrier ends the carry under the index it began with.
pub fn on_ball_pickup(zone: &mut Zone, ev: &balls::BallPickup) {
    let ball = ball_index(zone, ev.arena, ev.ball);
    let mine = zone
        .res
        .get_or_default::<BallCarries>()
        .0
        .entry(ev.arena)
        .or_default();
    mine.carried.insert(ev.ball, (ev.player, ball));
    mine.lost.remove(&ev.ball);
    fire(
        zone,
        ev.arena,
        Trigger::BallCarry {
            pid: i64::from(ev.player.0),
            ball,
        },
    );
}

/// `BallLost`: the zone's ball `ev.ball` was taken from its carrier without
/// a throw: a `ball_lost` (npc 0.27.0), which ends the carry and meets no
/// goal. The carrier died, changed ship or team, or left, and the
/// [`balls::BallFire`] that follows is no `ball_drop` (npc 0.19.0, as for
/// `flag_drop`); or the zone placed the ball anew or took it off the map
/// (a game's end, a lower ball count), with no throw to follow
/// (oss-server#517). Fed quest running or not. A ball the zone placed
/// straight on another carrier is theirs from then on, as a flag a kill
/// hands over is: after the `ball_lost`, a `ball_carry` by the new carrier
/// under the same index, and no lost mark, so their throw is a `ball_drop`
/// (oss-server#595).
pub fn on_ball_lost(zone: &mut Zone, ev: &balls::BallLost) {
    let taker = balls::balls(zone, ev.arena)
        .get(ev.ball)
        .filter(|b| b.state == balls::BallState::Carried)
        .and_then(|b| b.carrier)
        .filter(|&c| c != ev.player);
    let carried = zone
        .res
        .get_or_default::<BallCarries>()
        .0
        .entry(ev.arena)
        .or_default()
        .carried
        .remove(&ev.ball);
    let ball = carried.map_or_else(|| ball_index(zone, ev.arena, ev.ball), |(_, b)| b);
    {
        let mine = zone
            .res
            .get_or_default::<BallCarries>()
            .0
            .entry(ev.arena)
            .or_default();
        if let Some(c) = taker {
            mine.carried.insert(ev.ball, (c, ball));
            mine.lost.remove(&ev.ball);
        } else {
            mine.lost.insert(ev.ball);
        }
    }
    lose_ball(zone, ev.arena, ev.player, ball);
    // after the loss, so the engine ends the old carry before the new one
    if let Some(c) = taker {
        fire(
            zone,
            ev.arena,
            Trigger::BallCarry {
                pid: i64::from(c.0),
                ball,
            },
        );
    }
}

/// `BallFire`: the zone's ball `ev.ball` was thrown or dropped: `ball_drop`,
/// unless its carrier lost it ([`on_ball_lost`]). While the arena's engine
/// wants no `ball_drop` (no quest running, and none starting on one) it is
/// a `ball_lost`: it ends a carry an earlier attempt saw begin, which a
/// later quest would otherwise still count, and meets no goal
/// (oss-server#517).
pub fn on_ball_fire(zone: &mut Zone, ev: &balls::BallFire) {
    let (carried, lost) = zone
        .res
        .get_mut::<BallCarries>()
        .and_then(|c| c.0.get_mut(&ev.arena))
        .map_or((None, false), |mine| {
            (mine.carried.remove(&ev.ball), mine.lost.remove(&ev.ball))
        });
    if lost {
        return;
    }
    if !wants(zone, ev.arena, "ball_drop") {
        let ball = carried.map_or_else(|| ball_index(zone, ev.arena, ev.ball), |(_, b)| b);
        lose_ball(zone, ev.arena, ev.player, ball);
        return;
    }
    fire(
        zone,
        ev.arena,
        Trigger::BallDrop {
            pid: i64::from(ev.player.0),
            ball: ball_index(zone, ev.arena, ev.ball),
        },
    );
}

/// Feeds `arena`'s engine a `ball_lost` by `player` of the ball the engine
/// knows as `ball`.
fn lose_ball(zone: &mut Zone, arena: ArenaId, player: PlayerId, ball: usize) {
    let pid = i64::from(player.0);
    tracing::debug!(target: "npc", arena = arena.0, pid, ball, "ball_lost");
    fire(zone, arena, Trigger::BallLost { pid, ball });
}

/// Each arena's zone balls as the quest host last heard of them, kept out
/// of the arena's engine (`ArenaQuests`), so an event that comes while the
/// engines are out for a step still finds them (oss-server#517).
#[derive(Default)]
struct BallCarries(HashMap<ArenaId, ArenaBallCarries>);

/// One arena's part of [`BallCarries`].
#[derive(Default)]
struct ArenaBallCarries {
    /// Carried balls by id, from `BallPickup`: the carrier and the engine's
    /// index for the ball at its pickup.
    carried: BTreeMap<usize, (PlayerId, usize)>,
    /// Balls whose carrier just lost them, from `BallLost`: the next
    /// `BallFire` for each is no `ball_drop`. A pickup clears the mark of a
    /// ball taken with no throw to follow.
    lost: BTreeSet<usize>,
}

/// What the quest host holds of `arena`'s zone balls: the carried balls by
/// id, with their carriers, and the balls marked lost. `None` while it
/// holds nothing for the arena.
///
/// Public for the integration tests only (oss-server#595).
#[doc(hidden)]
pub fn ball_record(
    zone: &Zone,
    arena: ArenaId,
) -> Option<(BTreeMap<usize, PlayerId>, BTreeSet<usize>)> {
    let mine = zone.res.get::<BallCarries>()?.0.get(&arena)?;
    let carried = mine.carried.iter().map(|(&b, &(p, _))| (b, p)).collect();
    Some((carried, mine.lost.clone()))
}

/// `Goal`: the zone's ball `ev.ball` scored: `ball_goal`, at the pixel
/// centre of the goal tile (npc 0.18.1), which a `ball_goal`'s `at` is
/// matched on. A quest ball scored is put back where it was spawned at the
/// next step.
pub fn on_goal(zone: &mut Zone, ev: &balls::Goal) {
    super::with(zone, |n| {
        if let Some(q) = n.quests.get_mut(&ev.arena)
            && q.balls.contains_key(&ev.ball)
        {
            q.rehome.insert(ev.ball);
        }
    });
    fire(
        zone,
        ev.arena,
        Trigger::BallGoal {
            ball: ball_index(zone, ev.arena, ev.ball),
            x: Some(tile_centre(ev.x)),
            y: Some(tile_centre(ev.y)),
        },
    );
}

/// The pixel centre of map tile `t`.
fn tile_centre(t: i16) -> i64 {
    i64::from(t) * 16 + 8
}

/// `FlagGain`: `ev.fid` was taken: `flag_pickup`, at the player's position.
/// A kill transfer that hands the flag to the killer clears any pending
/// drop for it, so the next `FlagOnMap` is not read as the dead carrier's
/// drop.
pub fn on_flag_gain(zone: &mut Zone, ev: &flagcore::FlagGain) {
    super::with(zone, |n| {
        if let Some(q) = n.quests.get_mut(&ev.arena) {
            q.drops.remove(&ev.fid);
        }
    });
    // the engine's index for the flag, kept: a quest flag's is gone from
    // `flags` by the time its attempt's end takes it back
    let flag = flag_index(zone, ev.arena, ev.fid);
    zone.res
        .get_or_default::<FlagCarriers>()
        .0
        .entry(ev.arena)
        .or_default()
        .insert(ev.fid, (ev.player, flag));
    fire(
        zone,
        ev.arena,
        Trigger::FlagPickup {
            pid: i64::from(ev.player.0),
            flag: flag_index(zone, ev.arena, ev.fid),
        },
    );
}

/// `FlagLost`: `ev.fid` left its carrier, before the flag is placed; the
/// drop is reported at [`on_flag_on_map`]. Only the reasons that put the
/// flag on the map (`Dropped` and `InSafe`) record a drop: a kill transfer
/// hands it to the killer via `FlagGain`, and a ship change, a frequency
/// change and leaving the arena are carry-ending entries of their own. Any
/// other take-back (`Cleanup::Other`) is a `flag_lost` (npc 0.26.0): the
/// carry ends with no drop and no trigger. So is a drop while the arena's
/// engine wants no `flag_drop` (no quest running, and none starting on one):
/// it ends a carry an earlier attempt saw begin, which a later quest would
/// otherwise still count, and meets no goal (oss-server#575).
pub fn on_flag_lost(zone: &mut Zone, ev: &flagcore::FlagLost) {
    let carried = zone
        .res
        .get_mut::<FlagCarriers>()
        .and_then(|c| c.0.get_mut(&ev.arena))
        .and_then(|c| c.remove(&ev.fid));
    if ev.reason == flagcore::Cleanup::Other {
        let flag = carried.map_or_else(|| flag_index(zone, ev.arena, ev.fid), |(_, f)| f);
        lose_flag(zone, ev.arena, ev.player, flag);
        return;
    }
    if !matches!(
        ev.reason,
        flagcore::Cleanup::Dropped | flagcore::Cleanup::InSafe
    ) {
        return;
    }
    if !wants(zone, ev.arena, "flag_drop") {
        if let Some((_, flag)) = carried {
            lose_flag(zone, ev.arena, ev.player, flag);
        }
        return;
    }
    super::with(zone, |n| {
        if let Some(q) = n.quests.get_mut(&ev.arena) {
            q.drops.insert(ev.fid, i64::from(ev.player.0));
        }
    });
}

/// `FlagReset`: a flag game was reset, by a victory or with no winner, and
/// every flag no module holds left its carrier with no `FlagLost`: each is a
/// `flag_lost` (npc 0.26.0). Only flags still carried by the quest host's
/// own count go, so one already dropped, handed over or lost is not lost
/// again. (A standalone reset fires no `FlagReset`: it reports each carried
/// flag as `FlagLost` with `Cleanup::Other`.)
pub fn on_flag_reset(zone: &mut Zone, ev: &flagcore::FlagReset) {
    let carried: Vec<(usize, (PlayerId, usize))> = zone
        .res
        .get::<FlagCarriers>()
        .and_then(|c| c.0.get(&ev.arena))
        .map(|c| c.iter().map(|(&f, &e)| (f, e)).collect())
        .unwrap_or_default();
    for (fid, (player, flag)) in carried {
        if flagcore::is_held(zone, ev.arena, fid) {
            continue;
        }
        if let Some(c) = zone
            .res
            .get_mut::<FlagCarriers>()
            .and_then(|c| c.0.get_mut(&ev.arena))
        {
            c.remove(&fid);
        }
        lose_flag(zone, ev.arena, player, flag);
    }
}

/// Feeds `arena`'s engine a `flag_lost` by `player` of the flag the engine
/// knows as `flag`.
fn lose_flag(zone: &mut Zone, arena: ArenaId, player: PlayerId, flag: usize) {
    let pid = i64::from(player.0);
    tracing::debug!(target: "npc", arena = arena.0, pid, flag, "flag_lost");
    fire(zone, arena, Trigger::FlagLost { pid, flag });
}

/// Each arena's carried flags, by flag id, as the quest host last heard of
/// them from `FlagGain` and `FlagLost`, so a reset reports only real carries:
/// the carrier and the engine's index for the flag at its pickup.
#[derive(Default)]
struct FlagCarriers(HashMap<ArenaId, BTreeMap<usize, (PlayerId, usize)>>);

/// `FlagOnMap`: a flag `ev.fid` was placed; if it was just dropped, that
/// drop is `flag_drop`, at the place the flag was put. A turf flag's owner
/// change comes as an `x` of -1 and is no drop.
pub fn on_flag_on_map(zone: &mut Zone, ev: &flagcore::FlagOnMap) {
    if ev.x < 0 {
        return;
    }
    let Some(pid) = super::with(zone, |n| {
        n.quests
            .get_mut(&ev.arena)
            .and_then(|q| q.drops.remove(&ev.fid))
    })
    .flatten() else {
        return;
    };
    let at = (i64::from(ev.x) * 16, i64::from(ev.y) * 16);
    super::with(zone, |n| {
        if let Some(q) = n.quests.get_mut(&ev.arena) {
            q.drop_at.insert(pid, at);
        }
    });
    let flag = flag_index(zone, ev.arena, ev.fid);
    fire(zone, ev.arena, Trigger::FlagDrop { pid, flag });
}

/// `GreenPickup`: a prize was taken: `prize`, with its checker's name.
pub fn on_green(zone: &mut Zone, ev: &game::GreenPickup) {
    let Some(kind) = prize_name(ev.prize) else {
        return;
    };
    fire(
        zone,
        ev.arena,
        Trigger::Prize {
            pid: i64::from(ev.player.0),
            kind: kind.to_owned(),
        },
    );
}

/// `Attach`: a player attached to a host: `attach`.
pub fn on_attach(zone: &mut Zone, ev: &game::Attach) {
    if ev.host.is_none() {
        return;
    }
    fire(
        zone,
        ev.arena,
        Trigger::Attach {
            pid: i64::from(ev.player.0),
        },
    );
}

/// `PlayerDamage`: a watched player's client reported damage: `hit_taken`.
/// The event only comes while a module watches them ([`watch`]), so while
/// `hit_taken` is wanted; `fire` drops it if that changed.
fn on_player_damage(zone: &mut Zone, ev: &watchdamage::PlayerDamage) {
    // the report is the hit: an estimate of the same hit is dropped
    super::combat::reported(zone, ev.arena, i64::from(ev.player.0));
    fire(
        zone,
        ev.arena,
        Trigger::HitTaken {
            pid: i64::from(ev.player.0),
        },
    );
}

/// The server's estimate says an NPC's shot hit player `pid` in `arena`
/// ([`combat`](super::combat)), and no report of theirs answered it: a
/// `hit_taken`, as a report would be. `fire` drops it while no quest wants
/// `hit_taken`.
pub fn hit_estimated(zone: &mut Zone, arena: ArenaId, pid: i64) {
    fire(zone, arena, Trigger::HitTaken { pid });
}

/// The quest states the host keeps for `p` in their arena.
pub fn states(zone: &Zone, p: PlayerId) -> BTreeMap<String, String> {
    let Some(arena) = zone.players.get(p).and_then(|x| x.arena) else {
        return BTreeMap::new();
    };
    super::with(zone, |n| {
        n.quests
            .get(&arena)
            .and_then(|q| q.players.get(&i64::from(p.0)))
            .filter(|m| owner(zone, i64::from(p.0), &m.name).is_some())
            .map(|m| m.quests.clone())
    })
    .flatten()
    .unwrap_or_default()
}

/// NPC `n` as its quest engine names it: by its index there for a quest's
/// NPC, else by its id.
pub fn npc_of(st: &ArenaNpcs, n: usize) -> Option<Npc> {
    match st.quest_spawns.get(&n) {
        Some(&i) => Some(Npc::Spawn(i)),
        None => st.at.get(&n).map(|(id, _)| Npc::Id(id.clone())),
    }
}

/// An event of NPC `n` from `arena`'s world: what its quests want goes to
/// them; health changes of the NPCs they track are gathered in `hp`.
pub fn on_world_event(
    zone: &mut Zone,
    arena: ArenaId,
    st: &ArenaNpcs,
    n: usize,
    ev: &oss_npc::engine::Event,
    hp: &mut BTreeSet<usize>,
) {
    let Some(w) = zone.res.get::<Feeds>().and_then(|f| f.0.get(&arena)) else {
        return;
    };
    let at = (ev.get("x").as_int(), ev.get("y").as_int());
    if ev.ev == "spawn" {
        // where a pack NPC a `near` centres on is, from the start: one that
        // never moves is sent no other position while no quest runs
        let placed = match (ev.get("id").as_str(), at) {
            (Some(id), (Some(x), Some(y)))
                if w.near_ids.contains(id) && !st.quest_spawns.contains_key(&n) =>
            {
                Some(In::Move(arena, n, Npc::Id(id.to_owned()), x, y))
            }
            _ => None,
        };
        // every spawn says so: a new NPC takes a new instance number
        push(zone, In::Fresh(arena, n));
        if let Some(e) = placed {
            push(zone, e);
        }
        return;
    }
    let e = match ev.ev {
        // positions while a quest runs, for a quest starting on one, and of
        // the NPCs a `near` centres on (sent on to the engine when they move)
        "pos" | "warp" if w.all || w.idle.contains("npc_arrive") || w.near(st, n) => {
            match (npc_of(st, n), at) {
                (Some(npc), (Some(x), Some(y))) => Some(In::Move(arena, n, npc, x, y)),
                _ => None,
            }
        }
        // any change of health, while no quest reads it too: the engine
        // keeps the health it was last sent, which would hold an id's lowest
        // down after a heal, a reset or a rescale (see `In::Hp`)
        "hit" | "heal" | "reset" | "scale" if w.tracks(st, n) => {
            hp.insert(n);
            None
        }
        "state" if w.has("npc_state") => match (npc_of(st, n), ev.get("to").as_str()) {
            (Some(npc), Some(state)) => {
                let state = state.to_owned();
                Some(In::Fire(arena, Trigger::NpcState { npc, state }))
            }
            _ => None,
        },
        "phase" if w.has("npc_phase") => match (npc_of(st, n), ev.get("id").as_str()) {
            (Some(npc), Some(phase)) => {
                let phase = phase.to_owned();
                Some(In::Fire(arena, Trigger::NpcPhase { npc, phase }))
            }
            _ => None,
        },
        _ => None,
    };
    if let Some(e) = e {
        push(zone, e);
    }
}

/// NPC `n` of `arena` died, named `who` to the quests, its kill credited to
/// `to`. Its health is 0 first. Then a player's kill is a `kill`, which is
/// also the NPC's death (npc 0.12.0): `npc_death` triggers match it too, so
/// it is sent while either is wanted. A death with no player killer is an
/// `npc_death`. One death is never sent as both.
///
/// An NPC of a pack id dies under its own instance number (npc 0.20.0),
/// which no other NPC of the id has, so every NPC of the id that dies
/// counts, once, and the others stay alive to `npc_hp` and `near`.
///
/// The player a `kill` is credited to is the one who did the NPC the most
/// damage, the same player its experience goes to (the world's death,
/// [`outputs::credit`](super::outputs::credit)), not the last hit's: so
/// kill goals and experience never disagree about who killed it, and a
/// last hit can't steal a quest goal. The spec leaves the credited player
/// to the host.
pub fn npc_died(
    zone: &mut Zone,
    arena: ArenaId,
    st: &mut ArenaNpcs,
    n: usize,
    who: Option<Npc>,
    to: Option<PlayerId>,
) {
    st.quest_spawns.remove(&n);
    let Some(npc) = who else {
        return;
    };
    if zone
        .res
        .get::<Feeds>()
        .is_some_and(|f| f.0.contains_key(&arena))
    {
        push(zone, In::Died(arena, n, npc, to));
    }
}

/// NPC `n` is about to leave `arena`'s world without dying, as by a
/// despawn: a pack NPC the quests have numbered leaves them as gone
/// (npc 0.24.0), counting no death, so its health and place are no longer
/// read. A quest spawn's index is not sent: the quest's own `despawn`
/// takes its spawns away. One already dead was let go at its death.
pub fn npc_gone(zone: &mut Zone, arena: ArenaId, st: &ArenaNpcs, n: usize) {
    let Some(Npc::Id(id)) = npc_of(st, n) else {
        return;
    };
    if !st
        .world
        .run(|eng| eng.motion(n))
        .flatten()
        .is_some_and(|m| m.alive)
    {
        return;
    }
    if zone
        .res
        .get::<Feeds>()
        .is_some_and(|f| f.0.contains_key(&arena))
    {
        push(zone, In::Gone(arena, n, id));
    }
}

/// The health of the living NPCs among `changed` (those the quests track
/// that were hit or healed), after a step.
pub fn hp_changes(zone: &mut Zone, arena: ArenaId, st: &ArenaNpcs, changed: &BTreeSet<usize>) {
    if changed.is_empty() {
        return;
    }
    let all = st.world.run(|eng| eng.summary()).unwrap_or_default();
    for x in all.as_array().into_iter().flatten() {
        let Some(n) = x["npc"].as_u64().and_then(|n| usize::try_from(n).ok()) else {
            continue;
        };
        if !changed.contains(&n) || x["alive"].as_bool() != Some(true) {
            continue;
        }
        let (Some(hp), Some(max)) = (x["hp"].as_i64(), x["hp_max"].as_i64()) else {
            continue;
        };
        if let Some(npc) = npc_of(st, n).filter(|_| max > 0) {
            push(zone, In::Hp(arena, n, npc, hp as f64 / max as f64));
        }
    }
}

/// The milliseconds left of a `time_limit` of `limit` seconds, `ticks`
/// zone ticks (1/100 s) into the attempt, for the HUD's quest timer. The
/// limit comes from a pack, so the arithmetic saturates, and the result
/// is clamped to the timer's `u32`.
fn time_left_ms(limit: i64, ticks: u64) -> u32 {
    let gone = i64::try_from(ticks.saturating_mul(10)).unwrap_or(i64::MAX);
    let left = limit.saturating_mul(1000).saturating_sub(gone);
    u32::try_from(left.max(0)).unwrap_or(u32::MAX)
}

// ---- the clock and the store

/// Stands in for the real clock the engines' Unix seconds are read
/// against, in seconds since the epoch; absent means the real clock. While
/// it is present, whenever it was put in, the engines' clock is its value
/// when first read plus the zone's whole seconds since, whatever the real
/// time does, as chat's [`WallClock`](super::super::chat::WallClock) is for
/// chat masks. Another value put in is read from afresh.
#[derive(Debug, Clone, Copy)]
pub struct WallClock(pub i64);

/// The engines' clock, in Unix seconds: the [`WallClock`]'s while there is
/// one, else the real clock's, never going back.
fn unix_now(zone: &mut Zone) -> i64 {
    let tick = zone.now().0;
    let wall = zone.res.get::<WallClock>().map(|w| w.0);
    let since =
        |at: u64| i64::try_from(tick.saturating_sub(at) / TICKS_PER_SECOND).unwrap_or(i64::MAX);
    let c = zone.res.get_or_default::<Clock>();
    if let Some(value) = wall {
        let at = match c.wall {
            Some((v, at)) if v == value => at,
            _ => {
                c.wall = Some((value, tick));
                tick
            }
        };
        return value.saturating_add(since(at));
    }
    let real = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let (base, at) = *c.real.get_or_insert((real, tick));
    base.saturating_add(since(at)).max(real)
}

/// Runs `f` on the zone's database, with the quest table made. `None`
/// without `persist`, or when the tables can't be made (warned of).
fn db<R>(zone: &mut Zone, f: impl FnOnce(&rusqlite::Connection) -> R) -> Option<R> {
    if zone.res.get::<Tables>().is_none() {
        match persist::with_db(zone, store::quest_init)? {
            Ok(()) => {
                zone.res.insert(Tables);
            }
            Err(e) => {
                tracing::warn!(target: "npc", "quest table not made: {e}");
                return None;
            }
        }
    }
    persist::with_db(zone, f)
}

/// Stores `m`'s state: `run` from the engine, and their quest states and
/// record times, each part under the pack that keeps it ([`QuestPacks`]).
fn save(zone: &mut Zone, packs: &QuestPacks, m: &Member, run: Option<J>) {
    let run = run.unwrap_or_else(|| json!({}));
    for pack in &packs.ids {
        if m.unreadable.contains(pack) {
            continue;
        }
        let mine = |quest: &str| packs.of_quest(m, quest) == pack;
        let held = m.held.get(pack.as_str());
        let mut quests: serde_json::Map<String, J> = m
            .quests
            .iter()
            .filter(|(k, _)| mine(k))
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        for (k, v) in held
            .and_then(|h| h["quests"].as_object())
            .into_iter()
            .flatten()
        {
            quests.entry(k.clone()).or_insert_with(|| v.clone());
        }
        let mut part = serde_json::Map::new();
        for field in RUN_FIELDS {
            let mut kept: serde_json::Map<String, J> = run[field]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(k, _)| mine(k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            for (k, v) in held
                .and_then(|h| h["run"][field].as_object())
                .into_iter()
                .flatten()
            {
                kept.entry(k.clone()).or_insert_with(|| v.clone());
            }
            part.insert(field.to_owned(), J::Object(kept));
        }
        let data = json!({
            "run": part,
            "quests": quests,
        })
        .to_string();
        if let Some(Err(e)) = db(zone, |db| store::save_quest_state(db, &m.key, pack, &data)) {
            tracing::warn!(target: "npc", player = m.key, pack, "quest state not stored: {e}");
        }
    }
}

// ---- reading the pack

fn int(t: &toml::Table, k: &str) -> Option<i64> {
    t.get(k).and_then(toml::Value::as_integer)
}

fn text(t: &toml::Table, k: &str) -> String {
    t.get(k)
        .and_then(toml::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn flag(t: &toml::Table, k: &str) -> bool {
    t.get(k).and_then(toml::Value::as_bool).unwrap_or(false)
}

fn tables(v: Option<&toml::Value>) -> impl Iterator<Item = &toml::Table> {
    v.and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_table)
}

/// What the host reads of a pack's quests.
#[derive(Debug, Default)]
struct Read {
    /// What it shows of each.
    info: BTreeMap<String, Info>,
    /// The [`PURE_KINDS`] they start on.
    idle: BTreeSet<&'static str>,
    /// The places their `npc_arrive` triggers name.
    arrive: BTreeSet<String>,
    /// The points their `npc_arrive` triggers give as pixels.
    pixels: Vec<(i64, i64)>,
    /// Those whose `npc_arrive` names an `@` area.
    anchored: BTreeSet<String>,
    /// The NPC ids their `npc_hp` triggers name.
    hp_ids: BTreeSet<String>,
    /// The NPC ids their `near` triggers centre on.
    near_ids: BTreeSet<String>,
    /// Whether one of them can start with no trigger from the host.
    self_starts: bool,
    /// The names of those a hit can fail or end: a `hit_taken` trigger, or
    /// a condition on `hits_taken`.
    no_hit: Vec<String>,
}

/// Whether `v` holds an action `do = "<what>"`, at any depth.
fn has_action(v: &toml::Value, what: &str) -> bool {
    match v {
        toml::Value::Table(t) => {
            t.get("do").and_then(toml::Value::as_str) == Some(what)
                || t.values().any(|x| has_action(x, what))
        }
        toml::Value::Array(a) => a.iter().any(|x| has_action(x, what)),
        _ => false,
    }
}

/// Whether `v` has a `hit_taken` trigger or a condition reading
/// `hits_taken`, at any depth: what only the client's damage reports feed.
fn reads_hits(v: &toml::Value) -> bool {
    match v {
        toml::Value::Table(t) => {
            t.get("on").and_then(toml::Value::as_str) == Some("hit_taken")
                || ["if", "requires"].iter().any(|k| {
                    t.get(*k)
                        .and_then(toml::Value::as_str)
                        .is_some_and(|c| c.contains("hits_taken"))
                })
                || t.values().any(reads_hits)
        }
        toml::Value::Array(a) => a.iter().any(reads_hits),
        _ => false,
    }
}

fn read_quests(files: &BTreeMap<String, String>) -> Read {
    let mut out = Read::default();
    let (mut signal_starts, mut raises_signal) = (false, false);
    for id in quest_ids(files) {
        let Some(t) = files
            .get(&format!("server/quests/{id}.quest.toml"))
            .and_then(|s| s.parse::<toml::Table>().ok())
        else {
            continue;
        };
        let start = t.get("start").and_then(toml::Value::as_table);
        let on = match start {
            Some(s) if s.contains_key("talk") => "talk".to_owned(),
            Some(s) => text(s, "on"),
            None => String::new(),
        };
        if let Some(k) = PURE_KINDS.into_iter().find(|k| *k == on) {
            out.idle.insert(k);
        }
        // a start on what the host feeds comes with a trigger in its step;
        // the engine raises the rest itself (a signal only if a quest of the
        // pack raises one)
        let fed = on.is_empty()
            || on == "talk"
            || STATE_KINDS.contains(&on.as_str())
            || PURE_KINDS.contains(&on.as_str());
        if on == "signal" {
            signal_starts = true;
        } else if !fed {
            out.self_starts = true;
        }
        raises_signal |= has_action(&toml::Value::Table(t.clone()), "signal");
        if reads_hits(&toml::Value::Table(t.clone())) {
            out.no_hit.push(match text(&t, "name") {
                n if n.is_empty() => id.clone(),
                n => n,
            });
        }
        let mut stages = Vec::new();
        let mut all: Vec<&toml::Table> = start.into_iter().collect();
        for st in tables(t.get("stage")) {
            let goals: Vec<GoalInfo> = tables(st.get("goals"))
                .map(|g| GoalInfo {
                    id: text(g, "id"),
                    text: text(g, "text"),
                    count: int(g, "count").unwrap_or(1),
                    hidden: flag(g, "hidden"),
                    optional: flag(g, "optional"),
                })
                .collect();
            all.extend(tables(st.get("goals")).chain(tables(st.get("rules"))));
            stages.push(StageInfo {
                id: text(st, "id"),
                text: text(st, "text"),
                goals,
            });
        }
        for trig in all {
            match text(trig, "on").as_str() {
                "npc_arrive" => match trig.get("at") {
                    Some(toml::Value::String(at)) if at.starts_with('@') => {
                        out.anchored.insert(id.clone());
                    }
                    Some(toml::Value::String(at)) => {
                        out.arrive.insert(at.clone());
                    }
                    Some(v) => out.pixels.extend(pair(v)),
                    None => {}
                },
                "npc_hp" => {
                    let npc = text(trig, "npc");
                    if !npc.is_empty() && !npc.starts_with('@') {
                        out.hp_ids.insert(npc);
                    }
                }
                "near" => {
                    let npc = text(trig, "npc");
                    if !npc.is_empty() && !npc.starts_with('@') {
                        out.near_ids.insert(npc);
                    }
                }
                _ => {}
            }
        }
        let name = text(&t, "name");
        out.info.insert(
            id.clone(),
            Info {
                name: if name.is_empty() { id } else { name },
                quiet: flag(&t, "quiet"),
                time_limit: int(&t, "time_limit").unwrap_or(0),
                region: start.map(|s| text(s, "region")).unwrap_or_default(),
                stages,
                event: text(&t, "kind") == "event",
            },
        );
    }
    out.self_starts |= signal_starts && raises_signal;
    out
}

fn pair(v: &toml::Value) -> Option<(i64, i64)> {
    let a = v.as_array()?;
    Some((a.first()?.as_integer()?, a.get(1)?.as_integer()?))
}

/// The pack's places (`server/places.toml`), over the map's `regions`.
fn read_places(files: &BTreeMap<String, String>, regions: BTreeMap<String, Region>) -> Places {
    let mut shapes = BTreeMap::new();
    let t = files
        .get("server/places.toml")
        .and_then(|s| s.parse::<toml::Table>().ok())
        .unwrap_or_default();
    let section = |k: &str| t.get(k).and_then(toml::Value::as_table).cloned();
    for (name, v) in section("circle").unwrap_or_default() {
        if let Some(c) = v.as_table() {
            let r = int(c, "r").unwrap_or(0);
            shapes.insert(
                name,
                Shape::Circle(int(c, "x").unwrap_or(0), int(c, "y").unwrap_or(0), r),
            );
        }
    }
    for (name, v) in section("rect").unwrap_or_default() {
        if let Some(c) = v.as_table() {
            let [x, y, w, h] = ["x", "y", "w", "h"].map(|k| int(c, k).unwrap_or(0));
            shapes.insert(name, Shape::Rect(x, y, w, h));
        }
    }
    for (name, v) in section("polygon").unwrap_or_default() {
        let pts: Vec<(i64, i64)> = v
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(pair)
            .collect();
        shapes.insert(name, Shape::Polygon(pts));
    }
    for (name, v) in section("point").unwrap_or_default() {
        if let Some((x, y)) = pair(&v) {
            shapes.insert(name, Shape::Point(x, y));
        }
    }
    let mut paths = BTreeMap::new();
    for (name, v) in section("path").unwrap_or_default() {
        let pts: Vec<(i64, i64)> = v
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(pair)
            .collect();
        paths.insert(name, pts);
    }
    Places {
        shapes,
        paths,
        regions,
    }
}

impl Places {
    /// The points of path `name`, in pixels.
    fn path(&self, name: &str) -> Option<&[(i64, i64)]> {
        self.paths.get(name).map(Vec::as_slice)
    }

    /// Where a spawn at `name` goes, as the engine places it.
    fn point(&self, name: &str) -> Option<(i64, i64)> {
        match self.shapes.get(name) {
            Some(Shape::Point(x, y) | Shape::Circle(x, y, _)) => Some((*x, *y)),
            Some(Shape::Rect(x, y, w, h)) => Some((
                x.saturating_add(w.div_euclid(2)),
                y.saturating_add(h.div_euclid(2)),
            )),
            Some(Shape::Polygon(pts)) => {
                let len = i128::try_from(pts.len().max(1)).unwrap_or(1);
                let mean = |f: fn(&(i64, i64)) -> i64| {
                    let sum: i128 = pts.iter().map(|p| i128::from(f(p))).sum();
                    i64::try_from(sum / len).unwrap_or(0)
                };
                Some((mean(|p| p.0), mean(|p| p.1)))
            }
            None => self.regions.get(name).map(Region::centre),
        }
    }

    /// Whether `(x, y)` is in area `name`, or within [`ARRIVE_PX`] of
    /// point `name`.
    fn contains(&self, name: &str, (x, y): (i64, i64)) -> bool {
        let near = |cx: i64, cy: i64, r: i64| {
            let (dx, dy) = (
                i128::from(x) - i128::from(cx),
                i128::from(y) - i128::from(cy),
            );
            dx * dx + dy * dy <= i128::from(r) * i128::from(r)
        };
        match self.shapes.get(name) {
            Some(Shape::Point(px, py)) => near(*px, *py, ARRIVE_PX),
            Some(Shape::Circle(cx, cy, r)) => near(*cx, *cy, *r),
            Some(Shape::Rect(rx, ry, w, h)) => {
                let (dx, dy) = (
                    i128::from(x) - i128::from(*rx),
                    i128::from(y) - i128::from(*ry),
                );
                dx >= 0 && dy >= 0 && dx < i128::from(*w) && dy < i128::from(*h)
            }
            Some(Shape::Polygon(pts)) => {
                let wide = |v: i64| i128::from(v.clamp(-(1 << 61), 1 << 61));
                let (x, y) = (wide(x), wide(y));
                let mut inside = false;
                for (a, b) in pts.iter().zip(pts.iter().cycle().skip(1)) {
                    let (ax, ay, bx, by) = (wide(a.0), wide(a.1), wide(b.0), wide(b.1));
                    if (ay > y) != (by > y) {
                        let cross = (x - ax) * (by - ay) - (y - ay) * (bx - ax);
                        if (by > ay && cross < 0) || (by < ay && cross > 0) {
                            inside = !inside;
                        }
                    }
                }
                inside
            }
            None => self.regions.get(name).is_some_and(|r| r.contains(x, y)),
        }
    }
}

// ---- building and dropping

/// Builds `arena`'s quest engine, if its pack has quests and it has none.
/// The players already there are added at its first step.
pub fn build(zone: &mut Zone, arena: ArenaId) {
    if deferred(zone, arena, true) {
        return;
    }
    if super::with(zone, |n| n.quests.contains_key(&arena)).unwrap_or(true) {
        return;
    }
    let Ok(inp) = world::inputs(zone, arena) else {
        return;
    };
    if quest_ids(&inp.pack.files).is_empty() {
        return;
    }
    let Some(arena_name) = zone.arenas.get(arena).map(|a| a.name.clone()) else {
        return;
    };
    let ids = dialogue::pack_ids(&inp.packs);
    let pack = ids[0].clone();
    let now = unix_now(zone);
    let regions: serde_json::Map<String, J> = inp
        .regions
        .iter()
        .filter_map(|(k, r)| {
            let rects: Vec<J> = r
                .tile_rects()?
                .iter()
                .map(|&(x, y, w, h)| json!([x, y, w, h]))
                .collect();
            Some((k.clone(), json!({ "tiles": rects })))
        })
        .collect();
    let settings: Vec<J> = inp
        .ps
        .decls
        .iter()
        .map(|d| {
            let mut s = json!({ "key": d.key, "type": d.kind });
            if let Some(m) = d.min {
                s["min"] = json!(m);
            }
            if let Some(m) = d.max {
                s["max"] = json!(m);
            }
            s
        })
        .collect();
    let values: serde_json::Map<String, J> = inp
        .ps
        .values
        .iter()
        .map(|(k, v)| (k.clone(), v.to_json()))
        .collect();
    let reserved: Vec<i64> = (0..8)
        .filter(|&s| inp.reserved[s])
        .map(|s| s as i64 + 1)
        .collect();
    let input = json!({
        "files": inp.pack.files,
        "regions": regions,
        "settings": settings,
        "values": values,
        "reserved_ships": reserved,
        "seed": inp.seed,
        "pack_id": pack,
        "clock": now,
    });
    let mut engine = match Engine::new(&input) {
        Ok(e) => e,
        Err(problems) => {
            for p in problems {
                tracing::warn!(target: "npc", arena = arena_name, "quests not run: {}", p.message);
            }
            return;
        }
    };
    // each quest keys a bare faction and flag by the pack of its file
    if let Err(e) = engine.set_file_packs(inp.file_packs.clone()) {
        tracing::warn!(target: "npc", arena = arena_name, "quests not run: {e}");
        return;
    }
    engine.set_clock(now);
    engine.set_queue_limit(queue_limit(zone, arena));
    engine.set_spec_freq(spec_freq(zone, arena));
    for w in &engine.warnings {
        tracing::debug!(target: "npc", arena = arena_name, "quest pack: {}", w.message);
    }
    let read = read_quests(&inp.pack.files);
    // clients' hit reports reach the engine only over watchdamage, which a
    // zone loads by choice: without it only NPCs' estimated hits reach
    // these quests, so say so (and the arena's staff are told on entering
    // while it stays out: see `join`)
    if !read.no_hit.is_empty() && !zone.modules.is_loaded("watchdamage") {
        tracing::warn!(
            target: "npc",
            arena = arena_name,
            quests = read.no_hit.join(", "),
            "quests read hits, but the watchdamage module isn't loaded: only NPCs' estimated hits reach them"
        );
    }
    let no_hit = read.no_hit.clone();
    let wants = Wants {
        all: false,
        idle: read.idle,
        hp_ids: read.hp_ids,
        near_ids: read.near_ids,
    };
    let q = ArenaQuests {
        engine,
        info: read.info,
        wants: wants.clone(),
        arrive: read.arrive,
        pixels: read.pixels,
        anchored: read.anchored,
        places: read_places(&inp.pack.files, inp.regions),
        players: BTreeMap::new(),
        runs: BTreeMap::new(),
        bricks: BTreeMap::new(),
        next: Vec::new(),
        leaving: Vec::new(),
        spawned: BTreeMap::new(),
        waiting: Vec::new(),
        retry_at: 0,
        inside: BTreeSet::new(),
        hp: BTreeMap::new(),
        placed: BTreeMap::new(),
        centres: BTreeMap::new(),
        instances: BTreeMap::new(),
        next_instance: BTreeMap::new(),
        self_starts: read.self_starts,
        drained: false,
        texts: (0, BTreeMap::new()),
        fed: 0,
        sends: 0,
        balls: BTreeMap::new(),
        flags: BTreeMap::new(),
        rehome: BTreeSet::new(),
        ball_count: None,
        ball_warned: false,
        flag_warned: false,
        drops: BTreeMap::new(),
        drop_at: BTreeMap::new(),
        no_hit,
        packs: QuestPacks {
            ids,
            quests: inp
                .file_packs
                .iter()
                .filter_map(|(path, p)| {
                    let id = path
                        .strip_prefix("server/quests/")?
                        .strip_suffix(".quest.toml")?;
                    Some((id.to_owned(), p.clone()))
                })
                .collect(),
            uses_banners: uses_banners(&inp.pack.files, &inp.file_packs),
        },
    };
    zone.res.get_or_default::<Feeds>().0.insert(arena, wants);
    super::with(zone, |n| n.quests.insert(arena, q));
    let here: Vec<PlayerId> = zone.players.in_arena(arena).map(|p| p.id).collect();
    for p in here {
        enter(zone, arena, p);
    }
}

/// Drops `arena`'s quest engine, keeping its players' state.
pub fn drop_arena(zone: &mut Zone, arena: ArenaId) {
    if let Some(f) = zone.res.get_mut::<Feeds>() {
        f.0.remove(&arena);
    }
    if deferred(zone, arena, false) {
        return;
    }
    let Some(q) = super::with(zone, |n| n.quests.remove(&arena)).flatten() else {
        return;
    };
    retire(zone, arena, q);
}

/// Ends engine `q` of `arena`, out of the zone's worlds: each of its
/// players is removed and their state stored, and its bricks are lifted.
fn retire(zone: &mut Zone, arena: ArenaId, mut q: ArenaQuests) {
    lift_quest_bricks(zone, arena, std::mem::take(&mut q.bricks).into_values());
    let insts: BTreeSet<usize> = q
        .balls
        .values()
        .chain(q.flags.values())
        .map(|h| h.inst)
        .collect();
    for inst in insts {
        release_inst(zone, arena, &mut q, inst);
    }
    let pids: Vec<i64> = q.players.keys().copied().collect();
    for pid in pids {
        remove(zone, &mut q, pid);
    }
}

/// Removes `pid` from `q`'s engine and stores their state.
fn remove(zone: &mut Zone, q: &mut ArenaQuests, pid: i64) {
    let run = q.engine.remove_player(pid);
    watch(zone, q, pid, false);
    let Some(mut m) = q.players.remove(&pid) else {
        return;
    };
    for st in m.quests.values_mut() {
        if st == "active" {
            *st = "failed".into();
        }
    }
    save(zone, &q.packs, &m, run);
    if let Some(p) = owner(zone, pid, &m.name).filter(|_| m.shown.is_some()) {
        let _ = hud::quest(zone, p, None);
    }
}

/// Registers `?quest` and the `hit_taken` feed.
pub fn register(zone: &mut Zone, me: Owner) {
    zone.add_command(me, "quest", None, Some(QUEST_HELP), c_quest);
    zone.on::<watchdamage::PlayerDamage>(me, Scope::Global, on_player_damage);
    zone.on::<flagcore::FlagReset>(me, Scope::Global, on_flag_reset);
    zone.on::<ArenaAction>(me, Scope::Global, |z, ev| {
        if ev.action == ArenaActionKind::Destroy {
            if let Some(k) = z.res.get_mut::<KeptFlags>() {
                k.0.remove(&ev.arena);
            }
            if let Some(c) = z.res.get_mut::<FlagCarriers>() {
                c.0.remove(&ev.arena);
            }
            if let Some(c) = z.res.get_mut::<BallCarries>() {
                c.0.remove(&ev.arena);
            }
        }
    });
}

/// Drops every engine, keeping their players' state, at unload.
pub fn unregister(zone: &mut Zone) {
    let arenas: Vec<ArenaId> =
        super::with(zone, |n| n.quests.keys().copied().collect()).unwrap_or_default();
    for a in arenas {
        drop_arena(zone, a);
    }
    zone.res.remove::<Feeds>();
    zone.res.remove::<Inbox>();
    zone.res.remove::<KeptFlags>();
    zone.res.remove::<FlagCarriers>();
    zone.res.remove::<BallCarries>();
}

// ---- players

fn player(pid: i64) -> Option<PlayerId> {
    u16::try_from(pid).ok().map(PlayerId)
}

/// The zone's player of `pid`, if it is still the one named `name`: a pid
/// given back may be another player's within the tick.
fn owner(zone: &Zone, pid: i64, name: &str) -> Option<PlayerId> {
    let p = player(pid)?;
    zone.players.get(p).filter(|x| x.name == name).map(|x| x.id)
}

/// Turns member `pid`'s damage watching on or off, if it isn't already. The
/// host watches a member while `hit_taken` is wanted, so that their client
/// is told to report damage and the reports reach the engine
/// ([`on_player_damage`]). Off again once it isn't wanted: the quest ends,
/// fails or completes, the player leaves, or the engine is dropped.
///
/// A client that doesn't report is still caught by the server's estimate
/// of NPCs' shots ([`hit_estimated`]), which needs no watching.
fn watch(zone: &mut Zone, q: &mut ArenaQuests, pid: i64, want: bool) {
    let Some(m) = q.players.get_mut(&pid) else {
        return;
    };
    if m.watching == want {
        return;
    }
    m.watching = want;
    // the pid may be another player's within the tick
    let Some(p) = owner(zone, pid, &m.name) else {
        return;
    };
    watchdamage::module_watch(zone, p, want);
}

impl ArenaQuests {
    /// The zone's player of member `pid`, while the pid is still theirs:
    /// what the host sends goes only to them.
    fn whose(&self, zone: &Zone, pid: i64) -> Option<PlayerId> {
        owner(zone, pid, &self.players.get(&pid)?.name)
    }
}

/// The engine's ledger fields of the grants, and the grant kind of each.
const GRANTS: [(&str, &str); 3] = [
    ("titles", "title"),
    ("looks", "skin"),
    ("banners", "banner"),
];

/// The ledger fields the zone keeps for `p`: their level, experience,
/// flags and standing; their titles, looks and banners, as a quest names
/// them (a pack reward by its local id, or `<pack>:<id>` for another
/// pack's; a banner pack's banner by its reference, `<banner pack>/<key>`),
/// which `title:` conditions read; and, where the items module runs, their
/// money and their items (by catalogue key, summed over their hulls), which
/// `items` conditions and `take_item` read.
fn ledger(zone: &Zone, p: PlayerId, packs: &QuestPacks) -> J {
    let prog = dialogue::progression(zone);
    let level = dialogue::level_with(prog.as_deref(), zone, p);
    let xp = prog.and_then(|g| g.xp(zone, p)).unwrap_or(0);
    let (flags, standing) = dialogue::ledger(zone, p, &packs.ids);
    let pack = packs.own();
    let mut out = json!({ "level": level, "xp": xp, "flags": flags, "standing": standing });
    // what the zone's grants hold, by the ids a quest names them with: a
    // pack reward by its local id (another pack's with it), a banner pack's
    // banner by its reference
    for (field, kind) in GRANTS {
        let mut held: Vec<String> = grants::held(zone, p, kind)
            .into_iter()
            .flat_map(|id| {
                let Some(key) = packrewards::key(zone, kind, id) else {
                    // a banner pack's banner, by its reference, as the
                    // engine names it
                    return (kind == "banner")
                        .then(|| banners::reference(zone, id))
                        .flatten()
                        .map(|r| banner_names(zone, packs, id, r))
                        .unwrap_or_default();
                };
                let local = key
                    .strip_prefix(pack)
                    .and_then(|k| k.strip_prefix(':'))
                    .unwrap_or(key);
                vec![local.to_owned()]
            })
            .collect();
        // a pack's reward and its banner pack banner of one key share a name
        held.sort_unstable();
        held.dedup();
        out[field] = json!(held);
    }
    // without the items module the engine keeps its own
    if let Some(acc) = items::accounts(zone) {
        let purse = acc.borrow().purse(p.0);
        let mut held: BTreeMap<String, i64> = BTreeMap::new();
        for (k, c) in purse.iter().flat_map(|w| w.hulls.iter().flatten()) {
            *held.entry(k.clone()).or_insert(0) += i64::from(*c);
        }
        out["credits"] = json!(purse.as_ref().map_or(0, |w| w.money));
        out["items"] = json!(held);
    }
    out
}

/// The names banner pack banner `id` (`reference`, `<banner pack>/<key>`)
/// has in the engine: its reference, and `<pack_id>:<key>` for each other
/// pack of the arena whose own `uses_banners` resolve its key to it, as
/// that pack's quests name it (npc 0.38.0).
fn banner_names(zone: &Zone, packs: &QuestPacks, id: u32, reference: &str) -> Vec<String> {
    let mut out = vec![reference.to_owned()];
    if let Some((_, key)) = reference.split_once('/') {
        out.extend(
            packs
                .ids
                .iter()
                .skip(1)
                .filter(|pack| packs.pack_banner(zone, pack, key) == Banner::One(id))
                .map(|pack| format!("{pack}:{key}")),
        );
    }
    out
}

/// What `arena`'s quest engine was last given of `p`'s ledger, while they
/// are in it.
///
/// Public for the integration tests only.
#[doc(hidden)]
pub fn sent_ledger(zone: &Zone, arena: ArenaId, p: PlayerId) -> Option<J> {
    super::with(zone, |n| {
        let m = n.quests.get(&arena)?.players.get(&i64::from(p.0))?;
        Some(m.sent.clone())
    })
    .flatten()
}

/// What the arena's staff are told on entering while `quests` read hits
/// that only NPCs' estimated hits reach.
fn unwatched_line(quests: &[String]) -> String {
    // the names last, so a long list is what the cut shortens, and a cut
    // list ends in "..." (ASCII: chat goes out as Latin-1, where "…" is "?")
    let line = format!(
        "Quest warning: the watchdamage module isn't loaded, so only NPCs' estimated hits reach these quests: {}.",
        quests.join(", ")
    );
    if line.len() <= 200 {
        return line;
    }
    let mut kept = String::from_utf8_lossy(&cut(&line, 197)).into_owned();
    kept.push_str("...");
    kept
}

/// Adds `p` to `q`'s engine, with what is stored of them; their
/// `enter_arena` goes at the next step.
/// What [`place`] makes of a player's stored state.
#[derive(Debug, Default, PartialEq)]
struct Placed {
    /// Their quest states in play (an `active` one read as `failed`).
    quests: BTreeMap<String, String>,
    /// Their repeat state in play.
    run: J,
    /// Whether any pack stored repeat state.
    any_run: bool,
    /// The pack each quest in play is stored under.
    from: BTreeMap<String, String>,
    /// What each pack stored that is not in play.
    held: BTreeMap<String, J>,
}

/// Places what each readable pack in `read` stored of a player, as
/// npc.md's "Lasting results" keeps it: under the pack that earned it.
///
/// Each quest's state and repeat state go together. Those of a quest with a
/// file here are in play from its file's pack's record; while that pack has
/// none, from the world's own pack's (`packs.own()`), which kept every
/// pack's before each kept its own, and they move to the file's pack (not
/// while that pack's record is `unreadable`: then they stay with the world's
/// own). Those of a quest with no file here are in play from the first pack
/// that has them. Whatever is not in play is
/// held, and stored again under the pack it came from: nothing is moved
/// from a pack other than the world's own, and nothing is written over.
fn place(packs: &QuestPacks, read: &[(String, J)], unreadable: &BTreeSet<String>) -> Placed {
    let own = packs.own();
    let stored = |pack: &str| read.iter().find(|(p, _)| p == pack).map(|(_, v)| v);
    let mentions = |v: &J, k: &str| {
        v["quests"].get(k).is_some_and(J::is_string)
            || RUN_FIELDS.iter().any(|f| v["run"][f].get(k).is_some())
    };
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for (_, v) in read {
        ids.extend(
            v["quests"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, _)| k.clone()),
        );
        for f in RUN_FIELDS {
            ids.extend(
                v["run"][f]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(k, _)| k.clone()),
            );
        }
    }
    let mut out = Placed {
        run: json!({}),
        any_run: read.iter().any(|(_, v)| v["run"].is_object()),
        ..Placed::default()
    };
    for k in &ids {
        // (the pack it is stored under, the pack its values are read from)
        let chosen = match packs.quests.get(k) {
            Some(o) if stored(o).is_some_and(|v| mentions(v, k)) => Some((o.as_str(), o.as_str())),
            Some(o) if o != own && stored(own).is_some_and(|v| mentions(v, k)) => {
                if unreadable.contains(o) {
                    Some((own, own))
                } else {
                    Some((o.as_str(), own))
                }
            }
            // a quest of this file's pack it has never played: what
            // another pack stored of a quest of that id is that pack's own
            Some(_) => None,
            None => read
                .iter()
                .find(|(_, v)| mentions(v, k))
                .map(|(p, _)| (p.as_str(), p.as_str())),
        };
        if let Some((home, src)) = chosen
            && let Some(v) = stored(src)
        {
            if let Some(st) = v["quests"].get(k).and_then(J::as_str) {
                let st = if st == "active" { "failed" } else { st };
                out.quests.insert(k.clone(), st.to_owned());
            }
            for f in RUN_FIELDS {
                if let Some(x) = v["run"][f].get(k) {
                    out.run[f][k] = x.clone();
                }
            }
            out.from.insert(k.clone(), home.to_owned());
        }
        let src = chosen.map(|(_, s)| s);
        for (pack, v) in read {
            if Some(pack.as_str()) == src || !mentions(v, k) {
                continue;
            }
            let h = out.held.entry(pack.clone()).or_insert_with(|| json!({}));
            if let Some(st) = v["quests"].get(k).filter(|x| x.is_string()) {
                h["quests"][k] = st.clone();
            }
            for f in RUN_FIELDS {
                if let Some(x) = v["run"][f].get(k) {
                    h["run"][f][k] = x.clone();
                }
            }
        }
    }
    out
}

fn join(zone: &mut Zone, arena: ArenaId, q: &mut ArenaQuests, p: PlayerId) {
    let now = unix_now(zone);
    let pid = i64::from(p.0);
    if q.players.contains_key(&pid) {
        return;
    }
    let Some(pl) = zone.players.get(p).filter(|x| x.arena == Some(arena)) else {
        return;
    };
    if pl.kind == ClientKind::Fake
        || bots::is_bot(zone, p)
        || super::rpg::turned_away(zone, p, arena)
    {
        return;
    }
    // read now, so a ?rmmod or ?insmod of watchdamage counts from then on
    if !q.no_hit.is_empty()
        && !zone.modules.is_loaded("watchdamage")
        && super::rpg::is_arena_staff(zone, p)
    {
        chat::message(zone, p, &unwatched_line(&q.no_hit));
    }
    let Some(pl) = zone.players.get(p) else {
        return;
    };
    let (name, ship, freq) = (pl.name.clone(), pl.ship, pl.freq);
    let key = store::player_key(&name);
    let mut unreadable = BTreeSet::new();
    let mut read = Vec::new();
    for pack in &q.packs.ids {
        match db(zone, |db| store::load_quest_state(db, &key, pack)) {
            Some(Ok(v)) => read.push((pack.clone(), v.unwrap_or_default())),
            Some(Err(e)) => {
                tracing::warn!(target: "npc", player = key, pack, "quest state not read, and kept as it is: {e}");
                unreadable.insert(pack.clone());
            }
            // a database whose quest tables can't be made (warned of) holds
            // what it held: nothing is stored over it while they are read
            // as empty
            None if persist::with_db(zone, |_| ()).is_some() => {
                unreadable.insert(pack.clone());
            }
            None => read.push((pack.clone(), J::Null)),
        }
    }
    let Placed {
        quests,
        mut run,
        any_run,
        from,
        held,
    } = place(&q.packs, &read, &unreadable);
    let sent = ledger(zone, p, &q.packs);
    let mut data = sent.clone();
    data["name"] = json!(&name);
    data["freq"] = json!(freq);
    data["quests"] = json!(quests);
    if !ship.is_spec() {
        data["ship"] = json!(i64::from(ship.0.min(7)) + 1);
    }
    q.engine.add_player(pid, &data);
    // npc 0.27.0: a starting ship is never 9, so a player already
    // spectating (who entered so, or was when this engine was built) is
    // added as on a ship and then changes ship to 9, the spectator ship, at
    // the engine's next step, as a switch into spectator mode does
    if ship.is_spec() {
        push(zone, In::Fire(arena, Trigger::ShipChange { pid, ship: 9 }));
    }
    if any_run {
        // an end later than now (a clock that went back) is now
        if let Some(ends) = run["last_end"].as_object_mut() {
            for v in ends.values_mut() {
                if v.as_i64().is_some_and(|t| t > now) {
                    *v = json!(now);
                }
            }
        }
        q.engine.set_run_state(pid, &run);
    }
    q.players.insert(
        pid,
        Member {
            name,
            last: None,
            key,
            unreadable,
            quests,
            from,
            held,
            sent,
            dead: false,
            shown: None,
            watching: false,
        },
    );
    q.next.push(Trigger::EnterArena { pid });
    let want = q.wants.has("hit_taken");
    watch(zone, q, pid, want);
}

/// Gives the engine what changed of `pid`'s ledger.
fn update(zone: &Zone, q: &mut ArenaQuests, pid: i64) {
    let Some(p) = q
        .whose(zone, pid)
        .filter(|_| q.players.get(&pid).is_some_and(|m| m.last.is_none()))
    else {
        return;
    };
    let Some(m) = q.players.get_mut(&pid) else {
        return;
    };
    let mut now = ledger(zone, p, &q.packs);
    // the zone doesn't keep `wearing`: what the engine was last given of it
    // ([`grant`]) stays as it was
    if let Some(w) = m.sent.get("wearing") {
        now["wearing"] = w.clone();
    }
    let mut changed = serde_json::Map::new();
    for (k, v) in now.as_object().into_iter().flatten() {
        if m.sent.get(k) != Some(v) {
            changed.insert(k.clone(), v.clone());
        }
    }
    if !changed.is_empty() {
        q.engine.set_player_data(pid, &J::Object(changed));
        q.sends += 1;
        m.sent = now;
    }
}

// ---- the tick

/// Steps every arena's quests: what happened since the last tick, then
/// the step, then what the engine asks for; then the players who entered.
///
/// The inbox is emptied every tick. What it holds is for an arena's engine:
/// for an arena with none (none built yet, or none at all) it is dropped,
/// which loses nothing, since an engine built later is given the players
/// already in its arena ([`build`]) and the triggers before it don't
/// concern it; the others are fed only to an arena that has one.
pub fn tick(zone: &mut Zone) {
    let inbox = zone
        .res
        .get_mut::<Inbox>()
        .map(|i| std::mem::take(&mut i.0))
        .unwrap_or_default();
    let Some(Engines(mut all)) = take_engines(zone) else {
        return;
    };
    if all.is_empty() {
        put_engines(zone, Engines(all));
        return;
    }
    let dropped = removed(zone, &inbox);
    let now = unix_now(zone);
    let second = zone.now().0.is_multiple_of(100);
    let mut fires: BTreeMap<ArenaId, Vec<Trigger>> = BTreeMap::new();
    let mut fresh: BTreeSet<PlayerId> = BTreeSet::new();
    let mut joins = Vec::new();
    for e in inbox {
        match e {
            In::Join(a, p) => joins.push((a, p)),
            In::QueueLimit(a, limit) => {
                if let Some(q) = all.get_mut(&a) {
                    q.engine.set_queue_limit(limit);
                }
            }
            In::SpecFreq(a, freq) => {
                if let Some(q) = all.get_mut(&a) {
                    q.engine.set_spec_freq(freq);
                }
            }
            In::Leave(a, p, last) => {
                let pid = i64::from(p.0);
                if let Some(q) = all.get_mut(&a)
                    && let Some(m) = q.players.get_mut(&pid)
                {
                    m.last = last.filter(|l| l.name == m.name);
                    q.leaving.push(pid);
                }
            }
            In::Fire(a, t) => {
                if let Some(q) = all.get_mut(&a) {
                    if let Trigger::Death { pid } = &t {
                        match q.players.get_mut(pid) {
                            Some(m) => m.dead = true,
                            None => continue,
                        }
                    }
                    fires.entry(a).or_default().push(t);
                }
            }
            In::Move(a, n, ..) | In::Fresh(a, n) if dropped.contains(&(a, n)) => {}
            In::Move(a, n, npc, x, y) => {
                if let Some(q) = all.get_mut(&a) {
                    let npc = numbered(q, n, npc);
                    moved(q, n, npc, (x, y), fires.entry(a).or_default());
                }
            }
            In::Hp(a, n, npc, hp) => {
                // while health is wanted, or to replace one the engine holds
                if let Some(q) = all.get_mut(&a)
                    && (q.wants.has("npc_hp") || q.hp.contains_key(&n))
                    && q.hp.insert(n, hp) != Some(hp)
                {
                    let npc = numbered(q, n, npc);
                    fires.entry(a).or_default().push(Trigger::NpcHp { npc, hp });
                }
            }
            In::Died(a, n, npc, by) => {
                if let Some(q) = all.get_mut(&a) {
                    let npc = numbered(q, n, npc);
                    q.instances.remove(&n);
                    died(q, n, npc, by, fires.entry(a).or_default());
                }
            }
            In::Gone(a, n, id) => {
                if let Some(q) = all.get_mut(&a) {
                    gone(q, n, id, fires.entry(a).or_default());
                }
            }
            In::Fresh(a, n) => {
                if let Some(q) = all.get_mut(&a) {
                    q.instances.remove(&n);
                    q.hp.remove(&n);
                    q.placed.remove(&n);
                    q.centres.remove(&n);
                    q.inside.retain(|(m, _)| *m != n);
                }
            }
            In::Refresh(p) => {
                fresh.insert(p);
            }
        }
    }
    for (&arena, q) in all.iter_mut() {
        for p in &fresh {
            update(zone, q, i64::from(p.0));
        }
        let fired = fires.remove(&arena).unwrap_or_default();
        step(zone, arena, q, fired, now, second);
    }
    // after every arena's leavers are stored
    for (a, p) in joins {
        if let Some(q) = all.get_mut(&a) {
            join(zone, a, q, p);
        }
    }
    if let Some(f) = zone.res.get_mut::<Feeds>() {
        for (a, q) in &all {
            if let Some(w) = f.0.get_mut(a) {
                w.all = q.wants.all;
            }
        }
    }
    put_engines(zone, Engines(all));
}

/// The arenas' engines, out of the zone's worlds ([`take_engines`]).
#[doc(hidden)]
pub struct Engines(BTreeMap<ArenaId, ArenaQuests>);

/// Takes the engines out of the zone's worlds, as [`tick`] does to step
/// them with the zone; give them back with [`put_engines`]. Meanwhile a
/// [`build`] or [`drop_arena`] waits until they are back. A take while
/// they are out gets none, and the wait lasts until every take is put
/// back. `None` while the module is not loaded.
///
/// Public for the integration tests only, which stand in for a handler
/// running during the quest tick; the zone's own tick is the only caller.
#[doc(hidden)]
pub fn take_engines(zone: &mut Zone) -> Option<Engines> {
    let all = super::with(zone, |n| std::mem::take(&mut n.quests))?;
    let s = zone.res.get_or_default::<Stepping>();
    s.out = s.out.saturating_add(1);
    Some(Engines(all))
}

/// Gives back the engines from [`take_engines`]; once every take is back,
/// builds and drops what was asked for meanwhile, in order.
///
/// An engine found in the zone's worlds in their place (puts out of the
/// order of their takes) is dropped as [`drop_arena`] drops one: its
/// players are removed and their state stored. As for [`take_engines`],
/// public for the integration tests only.
#[doc(hidden)]
pub fn put_engines(zone: &mut Zone, engines: Engines) {
    let back: BTreeSet<ArenaId> = engines.0.keys().copied().collect();
    let stray =
        super::with(zone, |n| std::mem::replace(&mut n.quests, engines.0)).unwrap_or_default();
    for (arena, q) in stray {
        tracing::warn!(target: "npc", arena = arena.0, "a quest engine in the place of those put back: dropped, its players' state stored");
        if !back.contains(&arena)
            && let Some(f) = zone.res.get_mut::<Feeds>()
        {
            f.0.remove(&arena);
        }
        retire(zone, arena, q);
    }
    let s = zone.res.get_or_default::<Stepping>();
    s.out = s.out.saturating_sub(1);
    if s.out > 0 {
        return;
    }
    let later = std::mem::take(&mut s.later);
    for (arena, make) in later {
        if make {
            build(zone, arena);
        } else {
            drop_arena(zone, arena);
        }
    }
}

/// Whether `(x, y)` is within `r` pixels of `(cx, cy)`.
fn within((x, y): (i64, i64), (cx, cy): (i64, i64), r: i64) -> bool {
    let (dx, dy) = (
        i128::from(x) - i128::from(cx),
        i128::from(y) - i128::from(cy),
    );
    dx * dx + dy * dy <= i128::from(r) * i128::from(r)
}

/// NPC `n`, `npc` to the quests, died, killed by `by` or not
/// ([`npc_died`]): its health 0 while the quests read health, then its
/// death while it is wanted, or while a `near` or an `npc_hp` reads its
/// pack id.
fn died(q: &mut ArenaQuests, n: usize, npc: Npc, by: Option<PlayerId>, fires: &mut Vec<Trigger>) {
    q.placed.remove(&n);
    q.centres.remove(&n);
    if q.wants.has("npc_hp") && q.hp.insert(n, 0.0) != Some(0.0) {
        let npc = npc.clone();
        fires.push(Trigger::NpcHp { npc, hp: 0.0 });
    }
    // a kill is also the NPC's death (npc 0.12.0); and the death of a pack
    // NPC whose id a `near` or an `npc_hp` reads goes too, so its instance
    // stops counting there (npc 0.20.0)
    let reads = matches!(&npc, Npc::Instance { id, .. }
        if q.wants.near_ids.contains(id) || q.wants.hp_ids.contains(id));
    let wanted = q.wants.has("npc_death") || (by.is_some() && q.wants.has("kill")) || reads;
    if !wanted {
        return;
    }
    fires.push(match by {
        Some(p) => Trigger::Kill {
            pid: i64::from(p.0),
            npc,
        },
        None => Trigger::NpcDeath { npc },
    });
}

/// NPC `n` left without dying (npc 0.24.0): its instance, if the quests
/// numbered it, leaves the living with no death, and what the host keeps
/// of it goes.
fn gone(q: &mut ArenaQuests, n: usize, id: String, fires: &mut Vec<Trigger>) {
    q.hp.remove(&n);
    q.placed.remove(&n);
    q.centres.remove(&n);
    q.inside.retain(|(m, _)| *m != n);
    let Some(instance) = q.instances.remove(&n) else {
        return;
    };
    fires.push(Trigger::NpcGone {
        npc: Npc::Instance { id, instance },
    });
}

/// NPC `n`, `npc` to the quests, moved to `at`: an `npc_move`, and an
/// `npc_arrive` for each place it came into. The engine reads a `@` area
/// as its attempt's anchor and a point given as pixels as the empty name,
/// so those are sent: any point given as pixels is one `""`. A pack NPC a
/// `near` centres on is sent its `npc_move` only when it moved: at once
/// while `npc_move` is wanted, else kept in `centres` for `send_centres`.
fn moved(q: &mut ArenaQuests, n: usize, npc: Npc, at: (i64, i64), fires: &mut Vec<Trigger>) {
    if q.wants.has("npc_arrive") {
        let anchors = q
            .runs
            .values()
            .filter(|r| !r.ended)
            .filter_map(|r| r.anchor.as_deref());
        let named: BTreeSet<&str> = q.arrive.iter().map(String::as_str).chain(anchors).collect();
        let pixel = q.pixels.iter().any(|&p| within(at, p, ARRIVE_PX));
        let here = named
            .into_iter()
            .map(|name| (name, q.places.contains(name, at)))
            .chain((!q.pixels.is_empty()).then_some(("", pixel)));
        for (name, now) in here {
            let key = (n, name.to_owned());
            if !now {
                q.inside.remove(&key);
            } else if q.inside.insert(key) {
                let (npc, at) = (npc.clone(), name.to_owned());
                fires.push(Trigger::NpcArrive { npc, at });
            }
        }
    }
    let near = matches!(&npc, Npc::Id(id) | Npc::Instance { id, .. }
        if q.wants.near_ids.contains(id));
    if q.wants.has("npc_move") {
        if near {
            q.placed.insert(n, at);
            q.centres.remove(&n);
        }
        fires.push(Trigger::NpcMove {
            npc,
            x: at.0,
            y: at.1,
        });
    } else if near {
        if q.placed.get(&n) == Some(&at) {
            q.centres.remove(&n);
        } else {
            q.centres.insert(n, (npc, at));
        }
    }
}

/// The NPCs of `inbox`'s spawns and moves that their world no longer holds
/// alive: one the world removed at its spawn (no room for its fake players,
/// or no free slot) is never told to the engine, which would keep it as a
/// living instance at its spawn point.
fn removed(zone: &Zone, inbox: &[In]) -> BTreeSet<(ArenaId, usize)> {
    let asked: BTreeSet<(ArenaId, usize)> = inbox
        .iter()
        .filter_map(|e| match *e {
            In::Move(a, n, ..) | In::Fresh(a, n) => Some((a, n)),
            _ => None,
        })
        .collect();
    if asked.is_empty() {
        return asked;
    }
    super::with(zone, |w| {
        asked
            .into_iter()
            .filter(|(a, n)| {
                !w.arenas
                    .get(a)
                    .and_then(|st| st.world.run(|eng| eng.motion(*n)).flatten())
                    .is_some_and(|m| m.alive)
            })
            .collect()
    })
    .unwrap_or_default()
}

/// The largest instance number the spec allows (npc 0.20.0).
const MAX_INSTANCE: u32 = 2_147_483_647;

/// NPC `n`, `npc` to the quests, with its instance number if it is a pack
/// NPC: the one it took since its spawn, else the next of its id's
/// counter, one after another from 0 (see the module doc).
fn numbered(q: &mut ArenaQuests, n: usize, npc: Npc) -> Npc {
    let Npc::Id(id) = npc else {
        return npc;
    };
    let instance = match q.instances.get(&n) {
        Some(&k) => k,
        None => {
            let next = q.next_instance.entry(id.clone()).or_insert(0);
            let k = *next;
            *next = if k >= MAX_INSTANCE { 0 } else { k + 1 };
            q.instances.insert(n, k);
            k
        }
    };
    Npc::Instance { id, instance }
}

/// Sends the engine where each NPC a `near` centres on is now, of those
/// that moved since it was last told.
fn send_centres(q: &mut ArenaQuests, fired: &mut Vec<Trigger>) {
    for (n, (npc, at)) in std::mem::take(&mut q.centres) {
        if q.placed.insert(n, at) != Some(at) {
            fired.push(Trigger::NpcMove {
                npc,
                x: at.0,
                y: at.1,
            });
        }
    }
}

fn step(
    zone: &mut Zone,
    arena: ArenaId,
    q: &mut ArenaQuests,
    fired: Vec<Trigger>,
    now: i64,
    second: bool,
) {
    if second {
        q.engine.set_clock(now);
        let pids: Vec<i64> = q.players.keys().copied().collect();
        for pid in pids {
            update(zone, q, pid);
        }
        countdown(zone, q);
    }
    let mut fired: Vec<Trigger> = std::mem::take(&mut q.next)
        .into_iter()
        .chain(fired)
        .collect();
    // the `near` centres, in any step a quest may start in (one with a
    // trigger, any where the engine starts quests by itself, or the one
    // after the last attempt ended, where a queued start begins) and in
    // every step while something runs
    if !q.centres.is_empty() && (q.wants.all || q.self_starts || q.drained || !fired.is_empty()) {
        send_centres(q, &mut fired);
    }
    // a player's position and life, always; a leaver's as they left
    for (&pid, m) in q.players.iter_mut() {
        let dropped = q.drop_at.remove(&pid);
        let (at, alive) = match &m.last {
            Some(l) => (l.at, l.alive),
            None => match owner(zone, pid, &m.name).and_then(|p| zone.players.get(p)) {
                Some(pl) => (
                    dropped.unwrap_or_else(|| (i64::from(pl.pos.x), i64::from(pl.pos.y))),
                    !pl.ship.is_spec() && !super::is_dead(zone, pl.id),
                ),
                None => continue,
            },
        };
        q.engine.set_position(pid, at.0, at.1);
        if m.dead && alive {
            m.dead = false;
            fired.push(Trigger::Respawn { pid });
        }
    }
    q.fed += fired
        .iter()
        .filter(|t| PURE_KINDS.contains(&kind(t)))
        .count() as u64;
    // the spawns waiting for room, before this step's new ones take it
    if !q.waiting.is_empty() && zone.now().0 >= q.retry_at {
        q.retry_at = zone.now().0 + TICKS_PER_SECOND;
        respawn_waiting(zone, arena, q);
    }
    q.engine.step(fired);
    drain(zone, arena, q);
    // the leavers, once what they did this tick is carried out and stored
    let leaving = std::mem::take(&mut q.leaving);
    if !leaving.is_empty() {
        for pid in leaving {
            remove(zone, q, pid);
        }
        drain(zone, arena, q);
    }
    let ended: Vec<usize> = q
        .runs
        .iter()
        .filter(|(_, r)| r.ended)
        .map(|(i, _)| *i)
        .collect();
    for inst in ended {
        lift_inst_bricks(zone, arena, q, inst);
        release_inst(zone, arena, q, inst);
        let spawned = q.spawned.remove(&inst).unwrap_or_default();
        q.waiting.retain(|w| w.inst != inst);
        // a quest ends with nobody in it only when its last participant
        // left; an event runs on without them, and ends as its pack says
        if q.runs
            .get(&inst)
            .is_some_and(|r| r.members.is_empty() && !q.info.get(&r.quest).is_some_and(|i| i.event))
        {
            abandoned(zone, arena, &spawned);
        }
        if let Some(r) = q.runs.remove(&inst) {
            for pid in r.members {
                retrack(zone, q, pid, inst);
            }
        }
    }
    redrop_bricks(zone, arena, q);
    if !q.balls.is_empty() {
        heal_balls(zone, arena, q);
    }
    if !q.flags.is_empty() {
        heal_flags(zone, arena, q);
    }
    let ran = q.wants.all;
    q.wants.all = running(q) > 0;
    q.drained = ran && !q.wants.all;
    // damage watching follows hit_taken: on for each member while wanted
    // (a quest or event runs, or one starts on it), off once it isn't
    let hit = q.wants.has("hit_taken");
    let pids: Vec<i64> = q.players.keys().copied().collect();
    for pid in pids {
        watch(zone, q, pid, hit);
    }
}

/// Carries out the events the engine has.
fn drain(zone: &mut Zone, arena: ArenaId, q: &mut ArenaQuests) {
    for ev in q.engine.take_events() {
        match ev {
            QuestEvent::Action(a, row) => action(zone, arena, q, a, &row),
            QuestEvent::Stage(row) => staged(zone, q, &row),
            QuestEvent::Goal(row) => goal(zone, q, &row),
            QuestEvent::Change(row) => change(zone, q, &row),
        }
    }
}

// ---- the engine's events

fn pids(row: &J) -> Vec<i64> {
    row["pids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(J::as_i64)
        .collect()
}

fn inst(row: &J) -> Option<usize> {
    row["inst"].as_u64().and_then(|i| usize::try_from(i).ok())
}

fn change(zone: &mut Zone, q: &mut ArenaQuests, row: &J) {
    let ev = row["ev"].as_str().unwrap_or_default();
    match ev {
        "start" => {
            let (Some(i), Some(quest)) = (inst(row), row["quest"].as_str()) else {
                return;
            };
            let members: BTreeSet<i64> = pids(row).into_iter().collect();
            for pid in &members {
                if let Some(m) = q.players.get_mut(pid) {
                    m.quests.insert(quest.to_owned(), "active".into());
                }
            }
            q.runs.insert(
                i,
                Run {
                    quest: quest.to_owned(),
                    members: members.clone(),
                    stage: None,
                    goals: BTreeMap::new(),
                    start: zone.now().0,
                    told: BTreeSet::new(),
                    ended: false,
                    anchor: q.anchored.contains(quest).then(|| {
                        row["region"].as_str().map_or_else(
                            || {
                                q.info
                                    .get(quest)
                                    .map(|x| x.region.clone())
                                    .unwrap_or_default()
                            },
                            str::to_owned,
                        )
                    }),
                },
            );
            let name = q.name(quest);
            if !q.info.get(quest).is_some_and(|i| i.quiet) {
                tell(
                    zone,
                    q,
                    members.iter().copied(),
                    &format!("{name}: started."),
                );
            }
        }
        "join" => {
            let (Some(i), Some(pid)) = (inst(row), row["pid"].as_i64()) else {
                return;
            };
            if let Some(r) = q.runs.get_mut(&i) {
                r.members.insert(pid);
                let quest = r.quest.clone();
                if let Some(m) = q.players.get_mut(&pid) {
                    m.quests.insert(quest, "active".into());
                }
                show(zone, q, i);
            }
        }
        "complete" | "fail" | "leave" => {
            let Some(i) = inst(row) else {
                return;
            };
            let Some(quest) = q.runs.get(&i).map(|r| r.quest.clone()) else {
                return;
            };
            let gone = if ev == "leave" {
                row["pid"].as_i64().into_iter().collect()
            } else {
                pids(row)
            };
            let state = if ev == "complete" { "done" } else { "failed" };
            for pid in &gone {
                let run = q.engine.run_state(*pid);
                if let Some(m) = q.players.get_mut(pid) {
                    m.quests.insert(quest.clone(), state.into());
                }
                if let Some(m) = q.players.get(pid) {
                    save(zone, &q.packs, m, run);
                }
            }
            let name = q.name(&quest);
            if ev == "leave" {
                if let Some(r) = q.runs.get_mut(&i) {
                    r.members.retain(|p| !gone.contains(p));
                }
                for pid in gone {
                    retrack(zone, q, pid, i);
                }
                return;
            }
            if let Some(r) = q.runs.get_mut(&i) {
                r.ended = true;
            }
            if row["silent"] != true {
                let line = match (ev, row["text"].as_str().filter(|t| !t.is_empty())) {
                    ("complete", _) => format!("{name}: complete."),
                    (_, Some(t)) => format!("{name}: failed. {t}"),
                    _ => format!("{name}: failed."),
                };
                tell(zone, q, gone.iter().copied(), &line);
            }
        }
        "refused" => {
            let (Some(pid), Some(quest)) = (row["pid"].as_i64(), row["quest"].as_str()) else {
                return;
            };
            let why = match row["why"].as_str().unwrap_or_default() {
                "active" => "you are already on it",
                "limit" => "too many are running",
                "repeat" => "it can't be done again yet",
                "cooldown" => "it is cooling down",
                "requires" => "you don't meet its requirements",
                _ => "it can't start now",
            };
            let line = format!("{}: not started: {why}.", q.name(quest));
            if let Some(p) = q.whose(zone, pid) {
                chat::message(zone, p, &line);
            }
        }
        // world flags are the engine's own, for the arena's life
        "world" => {}
        "xp" | "credits" | "item" | "standing" | "flag" | "loot" => reward(zone, q, ev, row),
        "grant" => grant(zone, q, row),
        "record" => record(zone, q, row),
        _ => {
            tracing::debug!(target: "npc", ev, "quest ledger change not applied yet");
        }
    }
}

/// Carries out the engine's reward `row` (an `ev` of `xp`, `credits`,
/// `item`, `standing`, `flag` or `loot`) on the lasting records of the
/// member it names: experience, flags and standing through the
/// [`Progression`](dialogue::Progression), money and items through the
/// zone's ledger. A `loot` row pays only a won drop of points: the engine
/// follows a won drop of credits or an item with its own `credits` or
/// `item` row. The engine has already changed its own copy; the changed
/// field of the member's ledger goes to it again at its next step
/// ([`refresh`]), even when the zone's value looks as it was last sent,
/// so the engine holds what the zone kept.
///
/// Nothing goes to a pid that is no longer the member's, a fake player or
/// one of the zone's bots (who never join, [`join`]). Without the RPG layer
/// experience, flags and standing are logged at debug and kept only in the
/// engine's copy, for as long as the member is in the arena; without the
/// items module, so are credits and items. An item the catalogue doesn't
/// have, or past what a hull holds, isn't kept by the zone: the engine is
/// given the zone's count again, so a pack's quest-only item, not in the
/// catalogue, doesn't last past the reward's step.
fn reward(zone: &mut Zone, q: &mut ArenaQuests, ev: &str, row: &J) {
    let Some(pid) = row["pid"].as_i64() else {
        return;
    };
    let Some(p) = earner(zone, q, pid) else {
        return;
    };
    let amount = row["amount"].as_i64().unwrap_or(0);
    let quest = row["quest"]
        .as_str()
        .map_or_else(String::new, |id| q.name(id).to_owned());
    let prog = dialogue::progression(zone);
    match ev {
        "xp" if amount > 0 => match prog {
            Some(prog) => prog.give_xp(zone, p, amount, "quest"),
            None => {
                // kept only in the engine's copy: sending the zone's 0
                // again would undo it
                tracing::debug!(target: "npc", pid = p.0, amount, "quest experience with no progression module");
                return;
            }
        },
        "credits" if amount != 0 => {
            if items::accounts(zone).is_none() {
                // kept only in the engine's copy, as experience is
                tracing::debug!(target: "npc", pid = p.0, amount, "quest credits with no items module");
                return;
            }
            let notice = items::Notice::new(oss_proto::ext::shop::reason::OBJECTIVE, quest);
            let done = items::reward_wallets(zone, &[(p, amount, 0)], "npc quest", &notice);
            if done.first().is_none_or(Option::is_none) {
                tracing::warn!(target: "npc", pid = p.0, amount, "quest credits not given: no wallet");
            }
        }
        "item" => {
            let (Some(item), Some(count)) = (row["item"].as_str(), row["count"].as_i64()) else {
                return;
            };
            if items::accounts(zone).is_none() {
                tracing::debug!(target: "npc", pid = p.0, item, count, "quest item with no items module");
                return;
            }
            if count == 0 {
                return;
            }
            let moved = dialogue::move_items(zone, p, item, count, "npc quest");
            if moved != count.abs() {
                tracing::debug!(target: "npc", pid = p.0, item, count, moved, "quest item reward cut to what the ledger holds");
            }
        }
        "standing" => {
            let (Some(id), Some(value)) = (row["faction"].as_str(), row["value"].as_i64()) else {
                return;
            };
            let Some((pack, faction)) = id.split_once('/') else {
                return;
            };
            let Some(prog) = prog else {
                tracing::debug!(target: "npc", pid = p.0, id, "quest standing with no progression module");
                return;
            };
            // the layer is moved to where the engine put them
            let kept = prog
                .standing(zone, p)
                .and_then(|s| s.get(id).copied())
                .unwrap_or(0);
            if !prog.add_standing(zone, p, pack, faction, value.saturating_sub(kept)) {
                tracing::debug!(target: "npc", pid = p.0, id, "quest standing not kept by the progression module");
            }
        }
        "flag" => {
            let (Some(flag), Some(on)) = (row["flag"].as_str(), row["set"].as_bool()) else {
                return;
            };
            let Some(prog) = prog else {
                // kept only in the engine's copy, as experience is
                tracing::debug!(target: "npc", pid = p.0, flag, "quest flag with no progression module");
                return;
            };
            // another of the arena's packs' flag comes as `<pack_id>/<flag>`
            let (pack, flag) = q.packs.flag(flag);
            prog.set_flag(zone, p, pack, flag, on);
        }
        "loot" if row["won"] == true && row["kind"] == "points" && amount > 0 => {
            let Some(st) = zone.iface::<dyn Stats>() else {
                return;
            };
            st.increment(
                zone,
                p,
                stat::FLAG_POINTS,
                i32::try_from(amount).unwrap_or(i32::MAX),
            );
            st.send_updates(zone, None);
        }
        _ => return,
    }
    // the engine counted the reward in its copy, which may not be what the
    // zone kept (an item past what a hull holds, a wallet that refused):
    // the field is sent again at the next step, even if it looks unchanged
    let field = match ev {
        "item" => "items",
        "flag" => "flags",
        "loot" => return,
        other => other,
    };
    if let Some(sent) = q.players.get_mut(&pid).and_then(|m| m.sent.as_object_mut()) {
        sent.remove(field);
    }
    refresh(zone, p);
}

/// The zone's player of member `pid` who may earn: the pid still theirs,
/// not a fake player, not one of the zone's bots.
fn earner(zone: &Zone, q: &ArenaQuests, pid: i64) -> Option<PlayerId> {
    q.whose(zone, pid).filter(|&p| {
        zone.players
            .get(p)
            .is_some_and(|x| x.kind != ClientKind::Fake)
            && !bots::is_bot(zone, p)
    })
}

/// Gives the member the engine's `grant` row names its title, look
/// (`skin`) or banner, by name through the zone's grants (`?grants`), so it
/// lasts. The item is the pack's local id, looked up in the rewards the
/// pack registered (its `rewards.toml`); `<pack>:<id>` names another
/// pack's. A banner of a banner pack the quest pack uses comes as its
/// reference (`<banner pack>/<key>`: the engine names it so when the pack
/// `uses` a banner pack) and is found as the banner kind names it
/// (`grants::find`); a bare banner key is the quest pack's own reward.
/// Another pack's bare banner key comes as `<pack_id>:<key>` (npc 0.38.0)
/// and is resolved among that pack's own `uses_banners`: the one banner
/// that has it. When none of them has it, or several do, it names no
/// banner and nothing is granted (npc 0.39.0). An item the zone doesn't
/// know is logged at debug. Either way the engine is then given the
/// member's grants again (`ledger`): it holds what the zone gave, so a
/// `title:` condition never passes on a grant the zone didn't make. A
/// banner the engine wore at once (the row's `worn`) that the zone didn't
/// give is taken off in the engine too: it wears `still` again, as the
/// player did before.
fn grant(zone: &mut Zone, q: &mut ArenaQuests, row: &J) {
    let (Some(pid), Some(kind), Some(item)) = (
        row["pid"].as_i64(),
        row["kind"].as_str(),
        row["item"].as_str(),
    ) else {
        return;
    };
    let Some(p) = earner(zone, q, pid) else {
        return;
    };
    let name = q
        .players
        .get(&pid)
        .map(|m| m.name.clone())
        .unwrap_or_default();
    let given = give(zone, &q.packs, p, &name, kind, item);
    if !given
        && kind == "banner"
        && row["worn"].as_bool() == Some(true)
        && let Some(m) = q.players.get_mut(&pid)
    {
        let wearing = json!({ "wearing": "still" });
        q.engine.set_player_data(pid, &wearing);
        if let Some(sent) = m.sent.as_object_mut() {
            sent.insert("wearing".into(), wearing["wearing"].clone());
        }
    }
    // the engine is given what the zone holds, given or not, as for the
    // other rewards: a grant the zone couldn't give is gone from it too
    if let Some((field, _)) = GRANTS.iter().find(|(_, k)| *k == kind)
        && let Some(sent) = q.players.get_mut(&pid).and_then(|m| m.sent.as_object_mut())
    {
        sent.remove(*field);
    }
    refresh(zone, p);
}

/// Gives player `p` (`name`) grant `item` of `kind` from a quest of the
/// arena's `packs`, as [`grant`] describes. Whether it was given.
fn give(
    zone: &mut Zone,
    packs: &QuestPacks,
    p: PlayerId,
    name: &str,
    kind: &str,
    item: &str,
) -> bool {
    let id = if item.contains('/') {
        // a banner pack's banner, as the kind's own module names it
        grants::find(zone, kind, item)
    } else {
        let (pack, local) = item.split_once(':').unwrap_or((packs.own(), item));
        if kind == "banner" && pack != packs.own() {
            // another pack's bare banner key, among that pack's banner packs
            match packs.pack_banner(zone, pack, local) {
                Banner::One(id) => Some(id),
                found => {
                    tracing::debug!(target: "npc", pid = p.0, kind, item, ?found, "quest grant of a banner key that names no banner: not given");
                    return false;
                }
            }
        } else {
            packrewards::id(zone, pack, kind, local).map(u32::from)
        }
    };
    let Some(id) = id else {
        tracing::debug!(target: "npc", pid = p.0, kind, item, "quest grant of an item the zone doesn't know");
        return false;
    };
    match grants::grant(zone, kind, name, id, "npc", "quest reward") {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(target: "npc", pid = p.0, kind, item, ?e, "quest grant not given");
            false
        }
    }
}

/// Keeps the member's time on the engine's `record` row's board when it
/// beats the one stored (or none is): their best (lowest) time on each
/// board, in milliseconds, one for the zone whatever pack's quest or arena
/// kept it (npc.md, "Lasting results"), so it holds across arenas and
/// restarts. The database compares it with the stored one, so two arenas
/// recording at once keep the lower. The engine's `best` is ignored: its
/// records start empty each time a player enters.
fn record(zone: &mut Zone, q: &mut ArenaQuests, row: &J) {
    let (Some(pid), Some(board), Some(ms)) = (
        row["pid"].as_i64(),
        row["board"].as_str(),
        row["ms"].as_i64(),
    ) else {
        return;
    };
    if earner(zone, q, pid).is_none() || ms < 0 {
        return;
    }
    let Some(key) = q.players.get(&pid).map(|m| m.key.clone()) else {
        return;
    };
    if let Some(Err(e)) = db(zone, |db| store::save_record(db, &key, board, ms)) {
        tracing::warn!(target: "npc", player = key, board, "record time not stored: {e}");
    }
}

fn staged(zone: &mut Zone, q: &mut ArenaQuests, row: &J) {
    let (Some(i), Some(id)) = (inst(row), row["stage"].as_str()) else {
        return;
    };
    let Some(r) = q.runs.get_mut(&i) else {
        return;
    };
    let stages = q.info.get(&r.quest).map(|x| &x.stages);
    r.stage = stages.and_then(|s| s.iter().position(|st| st.id == id));
    r.goals.clear();
    let text = r
        .stage
        .and_then(|k| stages?.get(k))
        .map(|s| s.text.clone())
        .unwrap_or_default();
    let (quest, members) = (r.quest.clone(), r.members.clone());
    if !text.is_empty() && !q.info.get(&quest).is_some_and(|x| x.quiet) {
        let name = q.name(&quest);
        tell(zone, q, members.into_iter(), &format!("{name}: {text}"));
    }
    show(zone, q, i);
}

fn goal(zone: &mut Zone, q: &mut ArenaQuests, row: &J) {
    let (Some(i), Some(id)) = (inst(row), row["goal"].as_str()) else {
        return;
    };
    let Some(r) = q.runs.get_mut(&i) else {
        return;
    };
    let count = row["count"].as_i64().unwrap_or(0);
    let met = row["met"] == true;
    r.goals.insert(id.to_owned(), (count, met));
    let g = q
        .info
        .get(&r.quest)
        .and_then(|x| x.stages.get(r.stage?))
        .and_then(|s| s.goals.iter().find(|g| g.id == id));
    let line = g.filter(|g| met || !g.hidden).map(|g| {
        let what = if g.text.is_empty() { &g.id } else { &g.text };
        match (met, g.count > 1) {
            (true, _) => format!("{what}: done."),
            (false, true) => format!("{what}: {}/{}.", count.min(g.count), g.count),
            (false, false) => format!("{what}."),
        }
    });
    let to = match row["pid"].as_i64() {
        Some(pid) => vec![pid],
        None => r.members.iter().copied().collect(),
    };
    let quest = r.quest.clone();
    if let Some(line) = line {
        let name = q.name(&quest);
        tell(zone, q, to.into_iter(), &format!("{name}: {line}"));
    }
    show(zone, q, i);
}

impl ArenaQuests {
    /// Quest `id`'s name.
    fn name(&self, id: &str) -> String {
        self.info
            .get(id)
            .map_or_else(|| id.to_owned(), |i| i.name.clone())
    }

    /// The tracker of attempt `inst` at zone tick `now`, if it shows.
    fn tracker(&self, inst: usize, now: u64) -> Option<Quest> {
        let r = self.runs.get(&inst)?;
        let info = self.info.get(&r.quest)?;
        if info.quiet && !r.goals.values().any(|(_, met)| *met) {
            return None;
        }
        let stage = r.stage.and_then(|k| info.stages.get(k));
        let goals = stage
            .map(|s| s.goals.as_slice())
            .unwrap_or_default()
            .iter()
            .take(hud::MAX_GOALS)
            .map(|g| {
                let (count, done) = r.goals.get(&g.id).copied().unwrap_or((0, false));
                let of = u16::try_from(g.count.clamp(1, i64::from(u16::MAX))).unwrap_or(1);
                let what = if g.text.is_empty() { &g.id } else { &g.text };
                Goal {
                    text: (done || !g.hidden).then(|| cut(what, hud::MAX_LINE)),
                    done,
                    hidden: g.hidden,
                    optional: g.optional,
                    count: (g.count > 1).then(|| {
                        (
                            u16::try_from(count.clamp(0, i64::from(of))).unwrap_or(0),
                            of,
                        )
                    }),
                }
            })
            .collect();
        let mut timers = Vec::new();
        if info.time_limit > 0 {
            timers.push(QuestTimer {
                ms: time_left_ms(info.time_limit, now.saturating_sub(r.start)),
                running: true,
                up: false,
                label: b"Time left".to_vec(),
            });
        }
        let mut name = cut(&info.name, hud::MAX_NAME);
        if name.is_empty() {
            name = cut(&r.quest, hud::MAX_NAME);
        }
        Some(Quest {
            name,
            stage: cut(stage.map_or("", |s| s.text.as_str()), hud::MAX_LINE),
            goals,
            timers,
        })
    }
}

/// `text` cut to at most `max` bytes, at a character boundary.
fn cut(text: &str, max: usize) -> Vec<u8> {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.as_bytes()[..end].to_vec()
}

/// Shows attempt `inst` on the trackers of its participants who show it or
/// nothing.
fn show(zone: &mut Zone, q: &mut ArenaQuests, inst: usize) {
    let members: Vec<i64> = q
        .runs
        .get(&inst)
        .map(|r| r.members.iter().copied().collect())
        .unwrap_or_default();
    let tracker = q.tracker(inst, zone.now().0);
    for pid in members {
        let to = q.whose(zone, pid);
        let Some(m) = q.players.get_mut(&pid) else {
            continue;
        };
        if m.shown.is_some_and(|s| s != inst) {
            continue;
        }
        m.shown = Some(inst);
        if let Some(p) = to.filter(|p| hud::npc_pack(zone, *p).is_some())
            && let Err(e) = hud::quest(zone, p, tracker.as_ref())
        {
            tracing::warn!(target: "npc", pid, "quest tracker not sent: {e:?}");
        }
    }
}

/// `pid` is no longer in attempt `inst`: their tracker shows their latest
/// other attempt, or is cleared.
fn retrack(zone: &mut Zone, q: &mut ArenaQuests, pid: i64, inst: usize) {
    let to = q.whose(zone, pid);
    let Some(m) = q.players.get_mut(&pid) else {
        return;
    };
    if m.shown != Some(inst) {
        return;
    }
    m.shown = None;
    let next = q
        .runs
        .iter()
        .rev()
        .find(|(i, r)| **i != inst && !r.ended && r.members.contains(&pid))
        .map(|(i, _)| *i);
    match next {
        Some(i) => show(zone, q, i),
        None => {
            if let Some(p) = to.filter(|p| hud::npc_pack(zone, *p).is_some()) {
                let _ = hud::quest(zone, p, None);
            }
        }
    }
}

/// Tells the classic clients among `q`'s members `to` `line`, those whose
/// pid is still theirs.
fn tell(zone: &mut Zone, q: &ArenaQuests, to: impl Iterator<Item = i64>, line: &str) {
    let to: Vec<PlayerId> = to.filter_map(|pid| q.whose(zone, pid)).collect();
    tell_to(zone, &to, line);
}

/// Tells the classic clients among `to` `line`.
fn tell_to(zone: &mut Zone, to: &[PlayerId], line: &str) {
    for &p in to {
        if hud::npc_pack(zone, p).is_none() {
            chat::message(zone, p, line);
        }
    }
}

/// Tells classic participants the last seconds of their time limits.
fn countdown(zone: &mut Zone, q: &mut ArenaQuests) {
    let now = zone.now().0;
    let mut lines = Vec::new();
    for r in q.runs.values_mut().filter(|r| !r.ended) {
        let Some(info) = q.info.get(&r.quest).filter(|i| i.time_limit > 0) else {
            continue;
        };
        let gone =
            i64::try_from(now.saturating_sub(r.start) / TICKS_PER_SECOND).unwrap_or(i64::MAX);
        let left = info.time_limit.saturating_sub(gone);
        if COUNTDOWN.contains(&left) && r.told.insert(left) {
            let line = format!("{}: {left} seconds left.", info.name);
            lines.push((r.members.clone(), line));
        }
    }
    for (to, line) in lines {
        tell(zone, q, to.into_iter(), &line);
    }
}

// ---- actions

fn action(zone: &mut Zone, arena: ArenaId, q: &mut ArenaQuests, a: Do, row: &J) {
    let i = inst(row);
    match a {
        Do::Spawn { npc, at, index } => {
            // only a spawn with a `ref` waits for room: a goal or rule on
            // its `@ref` names that spawn alone, while one counting by NPC
            // id counts any of the id, which other spawns can meet
            let named = row["ref"].as_str();
            spawn(zone, arena, q, (i, named), &npc, &at, &[index]);
        }
        Do::SpawnGroup { npc, at, index } => spawn(zone, arena, q, (i, None), &npc, &at, &index),
        Do::Despawn { npc, index } => {
            // by `@ref`, the spawn it names, made or still waiting for room
            // (then it is never made). By NPC id it despawns no quest NPC
            // (npc.md, "A quest's NPCs"): `targets` takes only the id's
            // living NPCs no quest spawned, and the quest's waiting spawns of
            // the id stay queued, as its made ones stay, whether or not the
            // room let them in
            if let Some(n) = index {
                q.waiting.retain(|w| w.index != n);
            }
            let ns = targets(zone, arena, &npc, index);
            on_world(zone, arena, |zone, st| {
                for n in ns {
                    world::despawn(zone, arena, st, n);
                }
            });
        }
        Do::Bark { npc, index, text } => {
            let ns = targets(zone, arena, &npc, index);
            bark(zone, arena, &ns, &text);
        }
        Do::Message { text, to } => {
            if !text_allowed(zone, q, i, &to) {
                tracing::debug!(target: "npc", arena = arena.0, "quest message dropped: over its audience's limit a second");
                return;
            }
            let to = audience(zone, arena, q, i, &to);
            if let Some(c) = zone.iface::<dyn Chat>() {
                c.send_any_message(zone, &to, chat_type::ARENA, 0, -1, &text);
            }
        }
        Do::Banner { text, style, to } => {
            if !text_allowed(zone, q, i, &to) {
                tracing::debug!(target: "npc", arena = arena.0, "quest banner dropped: over its audience's limit a second");
                return;
            }
            banner(zone, arena, q, i, (&text, &style, &to));
        }
        Do::Bricks { id } => quest_bricks(zone, arena, q, i, &id),
        Do::ClearBricks { id } => clear_bricks(zone, arena, q, i, &id),
        Do::Lvz {
            show,
            hide,
            location: _,
            to,
        } => lvz(zone, arena, q, i, &show, &hide, &to),
        Do::SpawnBall { at, index, lvz } => {
            if let Some(id) = lvz {
                tracing::debug!(target: "npc", id, "quest ball lvz: no host call draws an object on a ball");
            }
            spawn_ball(zone, arena, q, i, &at, index);
        }
        Do::SpawnFlag { at, index } => spawn_flag(zone, arena, q, i, &at, index),
        Do::Prize { kind } => prize(zone, arena, q, i, &kind),
        Do::Warp { to } => warp(zone, arena, q, i, &to),
        Do::Sound { id, to } => {
            if !text_allowed(zone, q, i, &to) {
                tracing::debug!(target: "npc", arena = arena.0, "quest sound dropped: over its audience's limit a second");
                return;
            }
            sound(zone, arena, q, i, &id, &to);
        }
        Do::Music { id, to } => music(zone, arena, q, i, &id, &to),
        Do::WorldFlag { .. }
        | Do::Stage { .. }
        | Do::Timer { .. }
        | Do::Start { .. }
        | Do::Signal { .. } => {}
        other => {
            tracing::debug!(target: "npc", action = ?other, "quest action not carried out by this zone yet");
        }
    }
}

/// True if attempt `inst` may send another quest `message`, `banner` or
/// `sound` to `to` now: at most [`TEXTS_PER_SECOND`] to each audience in
/// each whole second, as barks are limited ([`dialogue::bark_allowed`]).
/// The audience is the arena for `to = "arena"`, else the attempt's
/// participants, by their pids. Counts the one sent.
fn text_allowed(zone: &Zone, q: &mut ArenaQuests, inst: Option<usize>, to: &str) -> bool {
    let second = zone.now().0 / TICKS_PER_SECOND;
    if q.texts.0 != second {
        q.texts = (second, BTreeMap::new());
    }
    let key = if to == "arena" {
        None
    } else {
        Some(
            inst.and_then(|i| q.runs.get(&i))
                .map(|r| r.members.clone())
                .unwrap_or_default(),
        )
    };
    let sent = q.texts.1.entry(key).or_insert(0);
    if *sent >= TEXTS_PER_SECOND {
        return false;
    }
    *sent += 1;
    true
}

/// Runs `f` on `arena`'s world with the zone, if it has one.
fn on_world(zone: &mut Zone, arena: ArenaId, f: impl FnOnce(&mut Zone, &mut ArenaNpcs)) {
    let Some(mut npcs) = super::take(zone) else {
        return;
    };
    if let Some(st) = npcs.arenas.get_mut(&arena) {
        f(zone, st);
    }
    super::put(zone, npcs);
}

/// The living NPCs an action names: its quest's NPC `index`, else every
/// living NPC of id `npc` the quests didn't spawn.
fn targets(zone: &Zone, arena: ArenaId, npc: &str, index: Option<usize>) -> Vec<usize> {
    super::with(zone, |w| {
        let st = w.arenas.get(&arena)?;
        Some(match index {
            Some(i) => st
                .quest_spawns
                .iter()
                .filter(|(_, q)| **q == i)
                .map(|(n, _)| *n)
                .collect(),
            None => st
                .at
                .iter()
                .filter(|(n, (id, _))| id == npc && !st.quest_spawns.contains_key(n))
                .map(|(n, _)| *n)
                .collect(),
        })
    })
    .flatten()
    .unwrap_or_default()
}

/// Spawns NPC `npc` at `at` into `arena`'s world, once for each of the
/// quest's indices `index`, for attempt `inst` (with the spawn's `ref`, if
/// it has one). Each is recorded as the attempt's ([`abandoned`]). A spawn
/// with a `ref` that the arena's NPC room refuses waits for a place
/// ([`respawn_waiting`]), so a goal or rule on its `@ref` can still be met:
/// at most one for each of the attempt's refs, as the ref names its newest
/// spawn (a new one, refused or not, drops the one waiting), and at most
/// [`MAX_WAITING_SPAWNS`] in the arena. One without a `ref` is not
/// retried: only a count by NPC id can name it, and another NPC of the id
/// meets that.
fn spawn(
    zone: &mut Zone,
    arena: ArenaId,
    q: &mut ArenaQuests,
    (inst, named): (Option<usize>, Option<&str>),
    npc: &str,
    at: &Spot,
    index: &[usize],
) {
    let point = match at {
        Spot::Pixels(x, y) => Some((*x, *y)),
        Spot::Place(name) => q.places.point(name),
    };
    let Some(point) = point else {
        tracing::warn!(target: "npc", npc, "quest spawn: no such place");
        return;
    };
    if let Some(i) = inst {
        q.spawned.entry(i).or_default().extend(index);
    }
    let named = inst.zip(named);
    if let Some((i, name)) = named {
        // the ref names this spawn now: an older one could never meet it
        q.waiting.retain(|w| w.inst != i || w.name != name);
    }
    let refused = spawn_at(zone, arena, npc, point, index).refused;
    if let Some((i, name)) = named {
        for index in refused {
            if q.waiting.len() >= MAX_WAITING_SPAWNS {
                tracing::warn!(target: "npc", npc, index, "quest spawn dropped: the arena's NPC room is full, and {MAX_WAITING_SPAWNS} quest spawns already wait for it");
                continue;
            }
            tracing::info!(target: "npc", npc, index, "quest spawn waiting: the arena's NPC room is full");
            q.waiting.push(WaitingSpawn {
                inst: i,
                npc: npc.to_owned(),
                at: point,
                index,
                name: name.to_owned(),
            });
        }
    }
}

/// What [`spawn_at`] did with each of the quest's indices: an index in
/// neither list was refused for another reason (an unknown or disabled
/// NPC, no world), which it warns of.
#[derive(Debug, Default)]
struct Spawned {
    /// The indices spawned.
    made: Vec<usize>,
    /// The indices the arena's NPC room refused.
    refused: Vec<usize>,
}

/// Spawns NPC `npc` at `point` into `arena`'s world, once for each of the
/// quest's indices `index`.
fn spawn_at(
    zone: &mut Zone,
    arena: ArenaId,
    npc: &str,
    point: (i64, i64),
    index: &[usize],
) -> Spawned {
    if let Err(e) = super::ensure_world(zone, arena, false) {
        tracing::warn!(target: "npc", npc, "quest spawn: no world: {e:?}");
        return Spawned::default();
    }
    let mut out = Spawned::default();
    super::with(zone, |w| {
        // the room the zone's limits leave, as for the engine's own spawns:
        // the queue's places and the boss reserve kept
        let room = super::places(zone, w, None).room(arena, Vec::new());
        let Some(st) = w.arenas.get_mut(&arena) else {
            return;
        };
        st.world.run(|eng| eng.set_spawn_room(Some(room)));
        for &i in index {
            match st
                .world
                .run(|eng| eng.spawn(npc, point, BTreeMap::new()))
                .flatten()
            {
                Some(n) => {
                    st.pending += 1;
                    st.quest_spawns.insert(n, i);
                    out.made.push(i);
                }
                None => {
                    // the room's refusals are listed as the host's
                    let room = st
                        .world
                        .run(|eng| eng.take_waiting())
                        .unwrap_or_default()
                        .iter()
                        .any(|x| x.id == npc && x.from == SpawnFrom::Host);
                    if room {
                        out.refused.push(i);
                    } else {
                        tracing::warn!(target: "npc", npc, index = i, "quest spawn refused: unknown, disabled or over the arena's limit");
                    }
                }
            }
        }
    });
    out
}

/// Tries again, once a second, the quest spawns the arena's NPC room
/// refused, for the attempts still running, in the order refused; those
/// that still find no place wait on. The room is the one a quest spawn
/// always has, so a retry never takes the boss reserve. A world dropped as
/// idle is not built again for them: they are dropped with it.
fn respawn_waiting(zone: &mut Zone, arena: ArenaId, q: &mut ArenaQuests) {
    // the worlds taken (never while the engines step): tried next second
    let Some(world) =
        super::with(zone, |w| (!w.taken).then(|| w.arenas.contains_key(&arena))).flatten()
    else {
        return;
    };
    if !world {
        tracing::debug!(target: "npc", arena = arena.0, count = q.waiting.len(), "waiting quest spawns dropped: the NPC world was dropped");
        q.waiting.clear();
        return;
    }
    let waiting = std::mem::take(&mut q.waiting);
    for w in waiting {
        if !q.runs.get(&w.inst).is_some_and(|r| !r.ended) {
            continue;
        }
        let s = spawn_at(zone, arena, &w.npc, w.at, &[w.index]);
        if s.made.contains(&w.index) {
            tracing::info!(target: "npc", npc = w.npc, index = w.index, "quest spawn made, after waiting for room");
        } else if s.refused.contains(&w.index) {
            q.waiting.push(w);
        } else {
            // spawn_at has warned why
            tracing::warn!(target: "npc", npc = w.npc, index = w.index, "waiting quest spawn dropped: refused for a reason other than room");
        }
    }
}

/// Despawns the NPCs attempt `inst` spawned, once it ended with nobody
/// left in it: its last participant left the arena, and nothing a pack
/// could catch ended it, so its NPCs would otherwise stay (hostile, or
/// parked at their path's end) and take the arena's NPC room. An attempt
/// that completes or fails while it has participants leaves its NPCs to
/// the pack, as the npc spec has them outlive it.
fn abandoned(zone: &mut Zone, arena: ArenaId, spawned: &BTreeSet<usize>) {
    let ns: Vec<usize> = super::with(zone, |w| {
        let st = w.arenas.get(&arena)?;
        Some(
            st.quest_spawns
                .iter()
                .filter(|(_, i)| spawned.contains(i))
                .map(|(n, _)| *n)
                .collect(),
        )
    })
    .flatten()
    .unwrap_or_default();
    if ns.is_empty() {
        return;
    }
    tracing::debug!(target: "npc", arena = arena.0, count = ns.len(), "quest NPCs despawned: their attempt ended with nobody in it");
    on_world(zone, arena, |zone, st| {
        for n in ns {
            world::despawn(zone, arena, st, n);
        }
    });
}

/// NPCs `ns` bark `text` to the players near them.
fn bark(zone: &mut Zone, arena: ArenaId, ns: &[usize], text: &str) {
    let said: Vec<(String, (i64, i64))> = super::with(zone, |w| {
        let st = w.arenas.get(&arena)?;
        Some(
            ns.iter()
                .filter_map(|n| {
                    let (id, at) = st.at.get(n)?;
                    Some((st.defs.get(id)?.name.clone(), *at))
                })
                .collect(),
        )
    })
    .flatten()
    .unwrap_or_default();
    for (name, (x, y)) in said {
        if !dialogue::bark_allowed(zone, arena) {
            return;
        }
        let r = super::outputs::LOCAL_PX;
        let to: Vec<PlayerId> = zone
            .players
            .in_arena(arena)
            .filter(|p| p.kind != ClientKind::Fake)
            .filter(|p| {
                let (dx, dy) = (i64::from(p.pos.x) - x, i64::from(p.pos.y) - y);
                dx * dx + dy * dy <= r * r
            })
            .map(|p| p.id)
            .collect();
        if let Some(c) = zone.iface::<dyn Chat>().filter(|_| !to.is_empty()) {
            c.send_any_message(
                zone,
                &to,
                chat_type::ARENA,
                0,
                -1,
                &format!("{name}: {text}"),
            );
        }
    }
}

/// Sends quest music `id` as a `CUE` (`play`, `music`) to the players `to`
/// names who hold the pack of attempt `inst`'s quest file and were granted
/// `pack_cues`; others hear nothing (npc 0.37.2).
fn music(
    zone: &mut Zone,
    arena: ArenaId,
    q: &ArenaQuests,
    inst: Option<usize>,
    id: &str,
    to: &str,
) {
    let pack = inst
        .and_then(|i| q.runs.get(&i))
        .and_then(|r| q.packs.quests.get(&r.quest))
        .map_or_else(|| q.packs.own().to_owned(), String::clone);
    let cue = Cue {
        version: 0,
        op: CueOp::Play,
        kind: CueKind::Music,
        name: id.to_owned(),
    };
    let mut sent = 0usize;
    for p in audience(zone, arena, q, inst, to) {
        if extension::send_cue(zone, p, &pack, cue.clone()) {
            // it replaces any NPC's music of the pack for them
            super::music::replaced(zone, p, &pack);
            sent += 1;
        }
    }
    tracing::debug!(target: "npc", arena = arena.0, id, pack, sent, "quest music");
}

/// The players an action's `to` names: the arena's, or attempt `inst`'s.
fn audience(
    zone: &Zone,
    arena: ArenaId,
    q: &ArenaQuests,
    inst: Option<usize>,
    to: &str,
) -> Vec<PlayerId> {
    if to == "arena" {
        return zone
            .players
            .in_arena(arena)
            .filter(|p| p.kind != ClientKind::Fake)
            .map(|p| p.id)
            .collect();
    }
    inst.and_then(|i| q.runs.get(&i))
        .map(|r| {
            r.members
                .iter()
                .filter_map(|&pid| q.whose(zone, pid))
                .collect()
        })
        .unwrap_or_default()
}

fn banner(
    zone: &mut Zone,
    arena: ArenaId,
    q: &ArenaQuests,
    inst: Option<usize>,
    (text, style, to): (&str, &str, &str),
) {
    let style = match style {
        "info" => Style::Info,
        "boss" => Style::Boss,
        _ => Style::Quest,
    };
    let bytes = cut(text, hud::MAX_TEXT);
    let who = audience(zone, arena, q, inst, to);
    if to == "arena" {
        if let Err(e) = hud::banner_to(zone, arena, style, None, BANNER_MS, &bytes) {
            tracing::debug!(target: "npc", "quest banner not sent: {e:?}");
        }
    } else {
        let msg = hud::Message::Banner {
            style,
            freq: None,
            ms: BANNER_MS,
            text: bytes,
        };
        let Ok(payload) = msg.encode() else {
            return;
        };
        for &p in &who {
            if let Some(pack) = hud::npc_pack(zone, p) {
                extension::send_data(zone, p, &pack, &payload);
            }
        }
    }
    tell_to(zone, &who, text);
}

/// The most quest spawns that wait for the NPC room in one arena at once
/// (tried again once a second); one refused past that is dropped, warned.
pub const MAX_WAITING_SPAWNS: usize = 16;

// ---- bricks and LVZ objects

/// The frequency quest bricks are on: the pack's default NPC frequency
/// (the spec's `freq` default), which no player shares unless they chose
/// it, so the bricks block everyone else.
const QUEST_BRICK_FREQ: i16 = 9999;

/// The most quest bricks an arena keeps at once, over every attempt and
/// path: four sets of [`encounter::MAX_BRICKS`]. A set that would pass it
/// is refused, warned, as a whole: part of a wall could leave a gap.
pub const MAX_QUEST_BRICKS: usize = 4 * encounter::MAX_BRICKS;

/// Drops bricks along the path place `path` for attempt `inst`, and keeps
/// them until that attempt's `clear_bricks` of the same path or its end. A
/// repeated `bricks` on a path the attempt already keeps does nothing
/// (npc 0.14.0).
fn quest_bricks(
    zone: &mut Zone,
    arena: ArenaId,
    q: &mut ArenaQuests,
    inst: Option<usize>,
    path: &str,
) {
    let Some(inst) = inst else {
        return;
    };
    let key = (inst, path.to_owned());
    if q.bricks.contains_key(&key) {
        return;
    }
    let Some(points) = q.places.path(path) else {
        tracing::warn!(target: "npc", path, "quest bricks: no such path");
        return;
    };
    let segs = encounter::path_segments(points);
    let mut segs: Vec<(i32, i32, i32, i32)> = match mapdata::arena_map(zone, arena) {
        Some(m) => segs
            .into_iter()
            .flat_map(|s| encounter::split_open(m, s))
            .collect(),
        None => segs,
    };
    if segs.len() > encounter::MAX_BRICKS {
        tracing::warn!(target: "npc", path, bricks = segs.len(), "more bricks than MAX_BRICKS; the rest are left out");
        segs.truncate(encounter::MAX_BRICKS);
    }
    if segs.is_empty() {
        return;
    }
    // an attempt that ended this step has its sets lifted after the step
    let kept: usize = q
        .bricks
        .iter()
        .filter(|((i, _), _)| q.runs.get(i).is_some_and(|r| !r.ended))
        .map(|(_, s)| s.segs.len())
        .sum();
    if kept.saturating_add(segs.len()) > MAX_QUEST_BRICKS {
        tracing::warn!(target: "npc", arena = arena.0, path, bricks = segs.len(), kept, "quest bricks refused: MAX_QUEST_BRICKS in the arena");
        return;
    }
    let t = zone.now().0;
    let mut s = PathBricks {
        segs,
        redrop: t,
        dropped: Vec::new(),
    };
    drop_quest_bricks(zone, arena, &mut s, t);
    tracing::debug!(target: "npc", path, bricks = s.segs.len(), "quest bricks dropped");
    q.bricks.insert(key, s);
}

/// Lifts the bricks attempt `inst` keeps along path `path`, if it does.
fn clear_bricks(
    zone: &mut Zone,
    arena: ArenaId,
    q: &mut ArenaQuests,
    inst: Option<usize>,
    path: &str,
) {
    let Some(inst) = inst else {
        return;
    };
    let Some(s) = q.bricks.remove(&(inst, path.to_owned())) else {
        return;
    };
    lift_quest_bricks(zone, arena, [s].into_iter());
}

/// Drops `s`'s bricks again now, and sets when to drop them again.
fn drop_quest_bricks(zone: &mut Zone, arena: ArenaId, s: &mut PathBricks, t: u64) {
    let Some(time) = bricks::brick_time(zone, arena) else {
        // no bricks module: nothing to drop, now or later
        s.redrop = u64::MAX;
        return;
    };
    // drop again a quarter of the brick time early, as encounter bricks are:
    // a brick lasts its BrickTime and 10 ticks, so at least every 7 ticks
    let every = (u64::from(time) * 3 / 4).max(1);
    s.redrop = t.saturating_add(every);
    // the bricks of the last drop are about to go: forget those gone
    let now = zone.now().wire();
    s.dropped
        .retain(|b| (now.wrapping_sub(b.start_time.wrapping_add(time)) as i32) <= 0);
    for &seg in &s.segs {
        if let Some(b) = bricks::drop_brick_as(zone, arena, QUEST_BRICK_FREQ, seg) {
            s.dropped.push(b);
        }
    }
}

/// Lifts the dropped bricks of every set in `sets`, if any are live.
fn lift_quest_bricks(zone: &mut Zone, arena: ArenaId, sets: impl Iterator<Item = PathBricks>) {
    let gone: Vec<Brick> = sets.flat_map(|s| s.dropped).collect();
    if !gone.is_empty() {
        bricks::lift_bricks(zone, arena, &gone);
    }
}

/// Lifts every brick attempt `inst` keeps.
fn lift_inst_bricks(zone: &mut Zone, arena: ArenaId, q: &mut ArenaQuests, inst: usize) {
    let keys: Vec<(usize, String)> = q
        .bricks
        .keys()
        .filter(|(i, _)| *i == inst)
        .cloned()
        .collect();
    for key in keys {
        if let Some(s) = q.bricks.remove(&key) {
            lift_quest_bricks(zone, arena, [s].into_iter());
        }
    }
}

/// Drops the bricks due again.
fn redrop_bricks(zone: &mut Zone, arena: ArenaId, q: &mut ArenaQuests) {
    let t = zone.now().0;
    for s in q.bricks.values_mut() {
        if t >= s.redrop {
            drop_quest_bricks(zone, arena, s, t);
        }
    }
}

/// The object id a quest `lvz` action names, if it is one: 15 bits, so the
/// high bit of the toggle word stays ours, as objects::parse_id keeps it.
fn lvz_id(id: &str) -> Option<u16> {
    id.parse::<u16>().ok().filter(|&id| id < 0x8000)
}

/// Shows or hides the LVZ object `show`/`hide` names, to the attempt's
/// participants or the arena.
fn lvz(
    zone: &mut Zone,
    arena: ArenaId,
    q: &ArenaQuests,
    inst: Option<usize>,
    show: &Option<String>,
    hide: &Option<String>,
    to: &str,
) {
    let (id, on) = match (show, hide) {
        (Some(id), None) => (id, true),
        (None, Some(id)) => (id, false),
        _ => return,
    };
    let Some(id) = lvz_id(id) else {
        tracing::warn!(target: "npc", id, "quest lvz: not an object number");
        return;
    };
    if to == "arena" {
        objects::toggle(zone, Target::Arena(arena), id, on);
        return;
    }
    for p in audience(zone, arena, q, inst, to) {
        objects::toggle(zone, Target::Player(p), id, on);
    }
}

// ---- balls, flags, prizes, warps and sounds

/// Pixels as a ball's position: on the map, `0..16384`.
fn map_px(v: i64) -> i16 {
    i16::try_from(v.clamp(0, 16383)).unwrap_or(0)
}

/// Pixels as a tile: on the map, `0..1024`.
fn map_tile(v: i64) -> i16 {
    i16::try_from(v.clamp(0, 16383) / 16).unwrap_or(0)
}

/// The point a ball or flag action's `at` names, in pixels.
fn spot_point(q: &ArenaQuests, at: &Spot) -> Option<(i64, i64)> {
    match at {
        Spot::Pixels(x, y) => Some((*x, *y)),
        Spot::Place(name) => q.places.point(name),
    }
}

/// The most quest balls an arena holds at once.
pub const MAX_QUEST_BALLS: usize = 8;

/// The most quest flags an arena holds at once.
pub const MAX_QUEST_FLAGS: usize = 8;

/// The starts an arena queues past the instance limit by default
/// (`[Npc] QuestQueue`).
pub const QUEST_QUEUE: usize = 8;

/// `arena`'s config changed: its engine, if it has one, queues as many
/// starts as its `[Npc] QuestQueue` now says, from the next quest tick.
pub fn conf_changed(zone: &mut Zone, arena: ArenaId) {
    let limit = queue_limit(zone, arena);
    push(zone, In::QueueLimit(arena, limit));
    let freq = spec_freq(zone, arena);
    push(zone, In::SpecFreq(arena, freq));
}

/// `arena`'s spectator frequency, as the zone uses it (`Team:SpectatorFrequency`,
/// read by the arena manager): no one on it is a party mate (npc 0.17.0).
fn spec_freq(zone: &Zone, arena: ArenaId) -> i64 {
    i64::from(
        zone.arenas
            .get(arena)
            .map_or(8025, super::super::arenaman::spec_freq),
    )
}

/// `arena`'s `[Npc] QuestQueue`: 0 to 64, default [`QUEST_QUEUE`].
fn queue_limit(zone: &Zone, arena: ArenaId) -> usize {
    let Some(a) = zone.arenas.get(arena) else {
        return QUEST_QUEUE;
    };
    let v = a.cfg.get_int("Npc", "QuestQueue", QUEST_QUEUE as i32);
    if !(0..=64).contains(&v) {
        tracing::warn!(target: "npc", arena = a.name, "Npc:QuestQueue = {v} is outside 0-64; {} used", v.clamp(0, 64));
    }
    usize::try_from(v.clamp(0, 64)).unwrap_or(QUEST_QUEUE)
}

/// A quest ball or flag: the attempt that made it, its index in the engine,
/// and where it was put (pixels for a ball, tiles for a flag).
#[derive(Debug, Clone, Copy)]
struct Held {
    inst: usize,
    index: usize,
    home: (i16, i16),
}

/// The flag slots quest flags gave back, by arena: kept beyond an engine's
/// life (a rebuild, an unload), so the arena's next quest flag takes one of
/// them before the flags grow, and forgotten when the arena goes.
#[derive(Default)]
struct KeptFlags(HashMap<ArenaId, BTreeSet<usize>>);

/// The arena's own balls (`Soccer:BallCount`), below the quests' slots.
fn own_balls(zone: &Zone, arena: ArenaId) -> usize {
    zone.arenas.get(arena).map_or(0, |a| {
        usize::try_from(a.cfg.get_int("Soccer", "BallCount", 0)).unwrap_or(0)
    })
}

/// Whether `arena` runs a goal game: balls of its own, or `points_goal`,
/// which would score a quest ball.
fn goal_game(zone: &Zone, arena: ArenaId) -> bool {
    let scored = zone.modules.owner_of("points_goal").is_some_and(|o| {
        zone.arenas
            .get(arena)
            .is_some_and(|a| a.attached.contains(&o))
    });
    scored || own_balls(zone, arena) > 0
}

/// Puts a ball for attempt `inst` on the map at `at`, as quest ball `index`,
/// in an arena with no goal game: in the first quest slot free, else one
/// the arena's ball count grows by.
fn spawn_ball(
    zone: &mut Zone,
    arena: ArenaId,
    q: &mut ArenaQuests,
    inst: Option<usize>,
    at: &Spot,
    index: usize,
) {
    let Some(inst) = inst else {
        return;
    };
    let all = balls::balls(zone, arena);
    let foreign = all
        .iter()
        .enumerate()
        .any(|(b, ball)| ball.state != balls::BallState::None && !q.balls.contains_key(&b));
    if goal_game(zone, arena) || foreign || record::playing_back(zone, arena) {
        if !std::mem::replace(&mut q.ball_warned, true) {
            tracing::warn!(target: "npc", arena = arena.0, "quest spawn_ball: the arena's balls are in another game; nothing placed");
        }
        return;
    }
    if q.balls.len() >= MAX_QUEST_BALLS {
        tracing::warn!(target: "npc", arena = arena.0, "quest spawn_ball refused: MAX_QUEST_BALLS in the arena");
        return;
    }
    let Some((x, y)) = spot_point(q, at) else {
        tracing::warn!(target: "npc", "quest spawn_ball: no such place");
        return;
    };
    let have = balls::balls(zone, arena).len();
    let bid = (own_balls(zone, arena)..have)
        .find(|b| !q.balls.contains_key(b))
        .unwrap_or(have);
    if bid >= balls::MAX_BALLS {
        tracing::warn!(target: "npc", arena = arena.0, "quest spawn_ball refused: the arena has MAX_BALLS balls");
        return;
    }
    let home = (map_px(x), map_px(y));
    q.balls.insert(bid, Held { inst, index, home });
    heal_balls(zone, arena, q);
    place_home(zone, arena, bid, home);
    if balls::balls(zone, arena)
        .get(bid)
        .is_none_or(|b| b.state != balls::BallState::OnMap)
    {
        q.balls.remove(&bid);
        tracing::warn!(target: "npc", arena = arena.0, "quest spawn_ball refused: the arena has no balls");
    }
}

/// Puts quest ball `bid` on the map at `home`, at rest.
fn place_home(zone: &mut Zone, arena: ArenaId, bid: usize, (x, y): (i16, i16)) {
    let ball = balls::Ball {
        state: balls::BallState::OnMap,
        x,
        y,
        time: zone.now().wire(),
        ..balls::Ball::default()
    };
    balls::place_ball(zone, arena, bid, ball);
}

/// Keeps the arena's balls as `q`'s quest balls need them: as many slots as
/// they take, each quest ball the zone took away (waiting to respawn, or
/// scored) put back where it was spawned, the free slots at the end taken
/// away, and a free slot below a live one held off the map, not to be
/// picked up or respawned by the zone.
fn heal_balls(zone: &mut Zone, arena: ArenaId, q: &mut ArenaQuests) {
    if record::playing_back(zone, arena) {
        return;
    }
    let base = own_balls(zone, arena);
    let mut all = balls::balls(zone, arena);
    // checked also once the last claim is gone (the attempt ended this
    // step), so the count someone else raised isn't shrunk away
    if q.ball_count.is_some_and(|n| all.len() > n)
        || (!q.balls.is_empty() && goal_game(zone, arena))
    {
        // someone else has the arena's balls now: they keep every one
        tracing::warn!(target: "npc", arena = arena.0, "quest balls let go: the arena's ball count or goal game changed");
        q.balls.clear();
        q.rehome.clear();
        q.ball_count = None;
        return;
    }
    let need = q.balls.keys().next_back().map_or(0, |b| b + 1);
    // a slot the count grows by again was taken away, and comes back as a
    // game ball somewhere else
    let had = all.len();
    if all.len() < need {
        balls::set_ball_count(zone, arena, need);
        all = balls::balls(zone, arena);
        if all.len() < need {
            return;
        }
    }
    let rehome = std::mem::take(&mut q.rehome);
    for (&bid, h) in &q.balls {
        let gone = bid >= had
            || all.get(bid).is_none_or(|b| {
                matches!(b.state, balls::BallState::Waiting | balls::BallState::None)
            });
        if gone || rehome.contains(&bid) {
            place_home(zone, arena, bid, h.home);
        }
    }
    let mut len = all.len();
    while len > base.max(need) && !q.balls.contains_key(&(len - 1)) {
        len -= 1;
    }
    if len < all.len() {
        balls::set_ball_count(zone, arena, len);
    }
    q.ball_count = (!q.balls.is_empty()).then_some(len);
    for (bid, b) in all.iter().enumerate().take(len).skip(base) {
        if !q.balls.contains_key(&bid) && b.state != balls::BallState::None {
            // off the playable area, as a ball count shrinking takes one,
            // then out of play: no pickup, resend or respawn
            let off = balls::Ball {
                state: balls::BallState::OnMap,
                x: 30000,
                y: 30000,
                ..balls::Ball::default()
            };
            balls::place_ball(zone, arena, bid, off);
            balls::place_ball(zone, arena, bid, balls::Ball::default());
        }
    }
}

/// Whether `arena` has a flag game that carries flags: not none, not turf.
fn flag_game(zone: &Zone, arena: ArenaId) -> bool {
    flagcore::carry_mode(zone, arena).is_some_and(|m| m != flagcore::CARRY_NONE)
}

/// Puts a flag for attempt `inst` on the map at `at`, as quest flag `index`
/// ([`place_flag`]): in a slot a quest flag gave back, else the next after
/// the arena's flags. In a turf game, whose flags are never carried, it
/// places nothing and warns, once an engine, so no flag is ever reported as
/// `index`.
fn spawn_flag(
    zone: &mut Zone,
    arena: ArenaId,
    q: &mut ArenaQuests,
    inst: Option<usize>,
    at: &Spot,
    index: usize,
) {
    let Some(inst) = inst else {
        return;
    };
    if flagcore::carry_mode(zone, arena) == Some(flagcore::CARRY_NONE) {
        if !std::mem::replace(&mut q.flag_warned, true) {
            tracing::warn!(target: "npc", arena = arena.0, "quest spawn_flag: no flag game that carries flags (a turf game); nothing placed");
        }
        return;
    }
    if q.flags.len() >= MAX_QUEST_FLAGS {
        tracing::warn!(target: "npc", arena = arena.0, "quest spawn_flag refused: MAX_QUEST_FLAGS in the arena");
        return;
    }
    let Some((x, y)) = spot_point(q, at) else {
        tracing::warn!(target: "npc", "quest spawn_flag: no such place");
        return;
    };
    let free = |zone: &Zone, fid: usize| {
        flagcore::get_flag(zone, arena, fid).is_none_or(|f| f.state == flagcore::FlagState::None)
    };
    let kept: Vec<usize> = zone
        .res
        .get::<KeptFlags>()
        .and_then(|k| k.0.get(&arena))
        .map(|s| s.iter().copied().collect())
        .unwrap_or_default();
    let fid = kept
        .into_iter()
        .find(|&f| !q.flags.contains_key(&f) && free(zone, f))
        .unwrap_or_else(|| flagcore::flag_count(zone, arena));
    if fid >= flagcore::MAX_FLAGS {
        tracing::warn!(target: "npc", "quest spawn_flag refused: the arena has MAX_FLAGS flags");
        return;
    }
    let home = (map_tile(x), map_tile(y));
    if !place_flag(zone, arena, fid, home) {
        tracing::warn!(target: "npc", fid, "quest spawn_flag refused by the zone's flags");
        flagcore::release_flag(zone, arena, fid);
        return;
    }
    if let Some(k) = zone.res.get_mut::<KeptFlags>()
        && let Some(s) = k.0.get_mut(&arena)
    {
        s.remove(&fid);
    }
    q.flags.insert(fid, Held { inst, index, home });
}

/// Places quest flag `fid` neutral on the map at tile `home`, held apart
/// from any flag game (`flagcore::hold_flag`): the game doesn't count or
/// reset it, and an NPC that kills its carrier doesn't carry it off. In an
/// arena whose flag game carries flags it is set there; in one with no flag
/// game, placed with `flagcore::spawn_flag`. Whether it is out.
fn place_flag(zone: &mut Zone, arena: ArenaId, fid: usize, home: (i16, i16)) -> bool {
    if !flagcore::hold_flag(zone, arena, fid) {
        return false;
    }
    if flag_game(zone, arena) {
        flagcore::set_flag(
            zone,
            arena,
            fid,
            flagcore::FlagInfo::on_map(home.0, home.1, -1),
        );
        flagcore::get_flag(zone, arena, fid).is_some_and(|f| f.state == flagcore::FlagState::OnMap)
    } else {
        flagcore::spawn_flag(zone, arena, fid, home.0, home.1, -1)
    }
}

/// Puts back where it was spawned each of `q`'s quest flags the zone took
/// off the map (a flag game's reset, or a carrier's flag neutered).
fn heal_flags(zone: &mut Zone, arena: ArenaId, q: &ArenaQuests) {
    for (&fid, h) in &q.flags {
        if flagcore::get_flag(zone, arena, fid)
            .is_some_and(|f| f.state == flagcore::FlagState::None)
        {
            place_flag(zone, arena, fid, h.home);
        }
    }
}

/// Takes the balls and flags attempt `inst` made off the map: the balls'
/// slots go back as [`heal_balls`] says, and the flags' slots are kept for
/// the arena's next quest flag.
fn release_inst(zone: &mut Zone, arena: ArenaId, q: &mut ArenaQuests, inst: usize) {
    let before = q.balls.len();
    q.balls.retain(|_, h| h.inst != inst);
    if q.balls.len() != before {
        heal_balls(zone, arena, q);
    }
    let gone: Vec<usize> = q
        .flags
        .iter()
        .filter(|(_, h)| h.inst == inst)
        .map(|(f, _)| *f)
        .collect();
    for fid in gone {
        q.flags.remove(&fid);
        if flagcore::get_flag(zone, arena, fid)
            .is_some_and(|f| f.state != flagcore::FlagState::None)
        {
            let none = flagcore::FlagInfo {
                state: flagcore::FlagState::None,
                carrier: None,
                ..flagcore::FlagInfo::default()
            };
            flagcore::set_flag(zone, arena, fid, none);
        }
        // off the map first: a flag still out when released is the game's
        flagcore::release_flag(zone, arena, fid);
        zone.res
            .get_or_default::<KeptFlags>()
            .0
            .entry(arena)
            .or_default()
            .insert(fid);
    }
}

/// The SubSpace prize number of a quest prize name.
fn prize_number(kind: &str) -> Option<i16> {
    let i = PRIZES.iter().position(|k| *k == kind)?;
    i16::try_from(i + 1).ok()
}

/// The participants of attempt `inst` in a ship.
fn playing(zone: &Zone, arena: ArenaId, q: &ArenaQuests, inst: Option<usize>) -> Vec<PlayerId> {
    audience(zone, arena, q, inst, "participants")
        .into_iter()
        .filter(|&p| zone.players.get(p).is_some_and(|x| !x.ship.is_spec()))
        .collect()
}

/// Gives each participant of attempt `inst` in a ship the prize `kind`, as
/// a purchase does: the prize, then what the anti-cheat lets them hold.
fn prize(zone: &mut Zone, arena: ArenaId, q: &ArenaQuests, inst: Option<usize>, kind: &str) {
    let Some(prize) = prize_number(kind) else {
        tracing::warn!(target: "npc", kind, "quest prize: no such prize");
        return;
    };
    let mut buf = Vec::with_capacity(8);
    oss_proto::Packet::encode(&PrizeReceive { count: 1, prize }, &mut buf);
    for p in playing(zone, arena, q, inst) {
        zone.send(p, &buf, SendFlags::RELIABLE);
        anticheat::prize_taken(zone, p, i32::from(prize));
    }
}

/// Warps each participant of attempt `inst` in a ship to the point of place
/// `to`, excused the jump.
fn warp(zone: &mut Zone, arena: ArenaId, q: &ArenaQuests, inst: Option<usize>, to: &str) {
    let Some((x, y)) = q.places.point(to) else {
        tracing::warn!(target: "npc", to, "quest warp: no such place");
        return;
    };
    let mut buf = Vec::with_capacity(5);
    oss_proto::Packet::encode(
        &WarpTo {
            x: map_tile(x),
            y: map_tile(y),
        },
        &mut buf,
    );
    for p in playing(zone, arena, q, inst) {
        zone.send(p, &buf, SendFlags::RELIABLE_URGENT);
        anticheat::excuse(zone, p, anticheat::Excuse::Jump);
    }
}

/// The sound number a quest `sound` names: 1-255.
fn sound_id(id: &str) -> Option<u8> {
    id.parse::<u8>().ok().filter(|&n| n > 0)
}

/// Plays sound `id` to the players `to` names: the sound byte of an empty
/// arena message.
fn sound(
    zone: &mut Zone,
    arena: ArenaId,
    q: &ArenaQuests,
    inst: Option<usize>,
    id: &str,
    to: &str,
) {
    let Some(n) = sound_id(id) else {
        tracing::warn!(target: "npc", id, "quest sound: not a sound number");
        return;
    };
    let who = audience(zone, arena, q, inst, to);
    if let Some(c) = zone.iface::<dyn Chat>() {
        c.send_any_message(zone, &who, chat_type::ARENA, n, -1, "");
    }
}

// ---- ?quest

fn c_quest(zone: &mut Zone, inv: &Invocation<'_>) {
    let p = inv.sender;
    let pid = i64::from(p.0);
    let Some(arena) = inv.arena else {
        return;
    };
    let lines = super::with(zone, |n| {
        let q = n
            .quests
            .get(&arena)
            .filter(|q| q.whose(zone, pid).is_some())?;
        Some(
            q.runs
                .values()
                .filter(|r| !r.ended && r.members.contains(&pid))
                .map(|r| {
                    let info = q.info.get(&r.quest);
                    let stage = r.stage.and_then(|k| info?.stages.get(k));
                    let what =
                        stage.map_or("", |s| if s.text.is_empty() { &s.id } else { &s.text });
                    format!("{}: {what}", q.name(&r.quest))
                })
                .collect::<Vec<_>>(),
        )
    })
    .flatten()
    .unwrap_or_default();
    if lines.is_empty() {
        chat::message(zone, p, "You have no quest running.");
    }
    for l in lines {
        chat::message(zone, p, &l);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places() -> Places {
        let files = BTreeMap::from([(
            "server/places.toml".to_owned(),
            "[circle]\nring = { x = 100, y = 100, r = 10 }\n[rect]\nbox = { x = 0, y = 0, w = 20, h = 10 }\n\
             [polygon]\ntri = [[0, 0], [40, 0], [0, 40]]\n[point]\npin = [500, 500]\n"
                .to_owned(),
        )]);
        read_places(&files, BTreeMap::new())
    }

    #[test]
    fn places_place_and_hold_as_the_engine_does() {
        let p = places();
        assert_eq!(p.point("ring"), Some((100, 100)));
        assert_eq!(p.point("box"), Some((10, 5)));
        assert_eq!(p.point("tri"), Some((13, 13)));
        assert_eq!(p.point("pin"), Some((500, 500)));
        assert_eq!(p.point("nowhere"), None);
        assert!(p.contains("ring", (108, 104)));
        assert!(!p.contains("ring", (111, 100)));
        assert!(p.contains("box", (19, 9)));
        assert!(!p.contains("box", (20, 9)));
        assert!(p.contains("tri", (5, 5)));
        assert!(!p.contains("tri", (35, 35)));
        assert!(p.contains("pin", (500 + ARRIVE_PX, 500)));
        assert!(!p.contains("pin", (501 + ARRIVE_PX, 500)));
    }

    #[test]
    fn a_time_limit_of_any_size_gives_a_timer_without_overflow() {
        assert_eq!(time_left_ms(90, 0), 90_000);
        assert_eq!(time_left_ms(90, 1_000), 80_000);
        assert_eq!(time_left_ms(90, 9_000), 0);
        assert_eq!(time_left_ms(90, 20_000), 0);
        assert_eq!(time_left_ms(i64::MAX, 0), u32::MAX);
        assert_eq!(time_left_ms(i64::MAX, 360_000), u32::MAX);
        assert_eq!(time_left_ms(i64::MIN, 5), 0);
        assert_eq!(time_left_ms(1, u64::MAX), 0);
    }

    #[test]
    fn quests_read_their_names_goals_and_starts() {
        let quest = "format = 1\nid = \"run\"\nname = \"The Run\"\ntime_limit = 90\n\
            start = { on = \"npc_hp\", npc = \"barge\", below = 0.5, region = \"box\" }\n\
            [[stage]]\nid = \"a\"\ntext = \"Go.\"\n\
            goals = [ { id = \"g\", on = \"npc_arrive\", npc = \"barge\", at = \"pin\", count = 3, hidden = true },\n\
              { id = \"h\", on = \"npc_arrive\", npc = \"barge\", at = [10, 20] },\n\
              { id = \"i\", on = \"npc_arrive\", npc = \"barge\", at = \"@spot\" } ]\n";
        let files = BTreeMap::from([("server/quests/run.quest.toml".to_owned(), quest.to_owned())]);
        let read = read_quests(&files);
        let i = &read.info["run"];
        assert_eq!((i.name.as_str(), i.time_limit), ("The Run", 90));
        assert_eq!(i.region, "box");
        assert_eq!(i.stages[0].goals[0].count, 3);
        assert!(i.stages[0].goals[0].hidden);
        assert_eq!(read.idle, BTreeSet::from(["npc_hp"]));
        assert_eq!(read.hp_ids, BTreeSet::from(["barge".to_owned()]));
        assert_eq!(read.arrive, BTreeSet::from(["pin".to_owned()]));
        assert_eq!(read.pixels, vec![(10, 20)]);
        assert_eq!(read.anchored, BTreeSet::from(["run".to_owned()]));
    }

    #[test]
    fn lvz_object_ids_are_15_bits() {
        assert_eq!(lvz_id("0"), Some(0));
        assert_eq!(lvz_id("32767"), Some(32767));
        assert_eq!(lvz_id("32768"), None);
        assert_eq!(lvz_id("40000"), None);
        assert_eq!(lvz_id("65535"), None);
        assert_eq!(lvz_id("not-a-number"), None);
    }

    /// Whether a pack of these quests (id, start, actions) can start one
    /// with no trigger from the host.
    fn self_starts(quests: &[(&str, &str, &str)]) -> bool {
        let files = quests
            .iter()
            .map(|(id, start, does)| {
                (
                    format!("server/quests/{id}.quest.toml"),
                    format!(
                        "format = 1\nid = \"{id}\"\nstart = {start}\n[[stage]]\nid = \"s\"\non_enter = [{does}]\n"
                    ),
                )
            })
            .collect();
        read_quests(&files).self_starts
    }

    #[test]
    fn a_pack_self_starts_on_any_start_the_host_does_not_feed() {
        let talk = r#"{ talk = "warden", node = "q" }"#;
        let death = r#"{ on = "npc_death", npc = "skiff" }"#;
        let signal = r#"{ on = "signal", name = "go" }"#;
        let raise = r#"{ do = "signal", name = "go" }"#;
        // what the host feeds comes with a trigger in its step
        assert!(!self_starts(&[("a", talk, ""), ("b", death, "")]));
        // a signal only the host sends
        assert!(!self_starts(&[("a", signal, "")]));
        // a signal one of the pack's quests raises
        assert!(self_starts(&[("a", signal, ""), ("b", death, raise)]));
        for start in [
            r#"{ on = "enter", region = "r" }"#,
            r#"{ on = "leave", region = "r" }"#,
            r#"{ on = "schedule", every_s = 60 }"#,
            r#"{ on = "world", flag = "f", set = true }"#,
        ] {
            assert!(self_starts(&[("a", talk, ""), ("b", start, "")]), "{start}");
        }
    }

    #[test]
    fn a_long_list_of_unwatched_quests_keeps_the_reason() {
        let names: Vec<String> = (0..40).map(|i| format!("Quest number {i}")).collect();
        let line = unwatched_line(&names);
        assert!(line.len() <= 200, "{line}");
        // as a player is sent it
        let sent = crate::config::to_latin1(&line);
        assert!(
            sent.ends_with(b"...") && !sent.contains(&b'?'),
            "a cut list ends in an ellipsis: {line}"
        );
        assert!(!unwatched_line(&names[..1]).ends_with("..."));
        assert!(
            line.starts_with(
                "Quest warning: the watchdamage module isn't loaded, so only NPCs' estimated hits reach these quests: Quest number 0"
            ),
            "{line}"
        );
    }

    /// Two packs, `alpha` the world's own: `quests` gives each quest file's
    /// pack.
    fn two_packs(quests: &[(&str, &str)]) -> QuestPacks {
        QuestPacks {
            ids: vec!["alpha".into(), "beta".into()],
            quests: quests
                .iter()
                .map(|(q, p)| ((*q).into(), (*p).into()))
                .collect(),
            uses_banners: BTreeMap::new(),
        }
    }

    #[test]
    fn quest_state_the_first_pack_kept_moves_only_to_a_pack_with_none() {
        let packs = two_packs(&[("pass", "beta")]);
        let legacy = json!({"quests": {"pass": "done"}, "run": {"last_end": {"pass": 7}}});
        // beta has none: it moves to beta
        let read = vec![("alpha".into(), legacy.clone()), ("beta".into(), json!({}))];
        let got = place(&packs, &read, &BTreeSet::new());
        assert_eq!(got.quests["pass"], "done");
        assert_eq!(got.run["last_end"]["pass"], 7);
        assert_eq!(got.from["pass"], "beta");
        assert!(got.held.is_empty(), "{:?}", got.held);
        // beta has its own: beta's is in play, alpha's stays with alpha
        let read = vec![
            ("alpha".into(), legacy.clone()),
            ("beta".into(), json!({"quests": {"pass": "failed"}})),
        ];
        let got = place(&packs, &read, &BTreeSet::new());
        assert_eq!(got.quests["pass"], "failed");
        assert_eq!(got.from["pass"], "beta");
        assert_eq!(got.held["alpha"]["quests"]["pass"], "done");
        assert_eq!(got.held["alpha"]["run"]["last_end"]["pass"], 7);
        // beta's record unreadable: it stays with alpha, in play
        let read = vec![("alpha".into(), legacy)];
        let got = place(&packs, &read, &BTreeSet::from(["beta".to_owned()]));
        assert_eq!(got.quests["pass"], "done");
        assert_eq!(got.from["pass"], "alpha");
    }

    #[test]
    fn quest_state_another_pack_stored_never_becomes_the_first_pack_s() {
        // beta dropped its `pass`; alpha has a quest `pass` it never played
        let packs = two_packs(&[("pass", "alpha")]);
        let read = vec![
            ("alpha".into(), json!({})),
            ("beta".into(), json!({"quests": {"pass": "done"}})),
        ];
        let got = place(&packs, &read, &BTreeSet::new());
        assert!(!got.quests.contains_key("pass"), "{:?}", got.quests);
        assert_eq!(got.held["beta"]["quests"]["pass"], "done");
        // a quest with no file here is in play from the first pack with it,
        // and the others keep theirs
        let packs = two_packs(&[]);
        let read = vec![
            ("alpha".into(), json!({"quests": {"gone": "done"}})),
            ("beta".into(), json!({"quests": {"gone": "failed"}})),
        ];
        let got = place(&packs, &read, &BTreeSet::new());
        assert_eq!(got.quests["gone"], "done");
        assert_eq!(got.from["gone"], "alpha");
        assert_eq!(got.held["beta"]["quests"]["gone"], "failed");
    }
}
