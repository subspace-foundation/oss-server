//! The `server` profile of the Lua sandbox: the globals a server module gets
//! on top of the sandbox (spec page `lua-server-api`).
//!
//! The functions only record what a module asked for. A [`ServerApi`] holds
//! the module's view of its arena ([`Shared`]), which the host refreshes
//! before each call, and the effects of the current call, which the
//! [`engine`](super::engine) turns into [`Out`]s after it, in order with the
//! module's `print` lines.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;

use oss_sandbox::mlua::{self, Function, Lua, Table};
use oss_sandbox::{Api, Effect, ErrorClass, Host, limit};

/// Where a module's handlers live in its Lua state.
pub(crate) const HANDLERS: &str = "oss.server.handlers";

/// The events a module may register, with whether each is a request.
pub const EVENTS: &[(&str, bool)] = &[
    ("player.enter", false),
    ("player.leave", false),
    ("ext.data", false),
    ("player.kill", false),
    ("chat.message", false),
    ("ship_change.request", true),
    ("freq_change.request", true),
    ("module.unload", false),
    ("player.ship", false),
    ("player.freq", false),
    ("player.spawn", false),
    ("region.enter", false),
    ("region.leave", false),
    ("flag.touch", true),
    ("flag.pickup", false),
    ("flag.drop", false),
    ("ball.pickup", false),
    ("ball.fire", false),
    ("ball.goal", false),
    ("arena.empty", false),
    ("flag.win", false),
];

/// Whether `event` is a request (`None` for an unknown event).
pub fn is_request(event: &str) -> Option<bool> {
    EVENTS.iter().find(|(e, _)| *e == event).map(|&(_, r)| r)
}

/// The largest `DATA` payload `server.send` takes.
pub const MAX_SEND: usize = 472;
/// Sends per second of host time.
pub const SENDS_PER_SECOND: u32 = 100;
/// The largest payload `server.send_large` takes (0.7.0).
pub const MAX_SEND_LARGE: usize = 262_144;
/// Bytes of large sends one player may be sent in any [`LARGE_WINDOW_MS`],
/// by every module together (0.7.0).
pub const LARGE_PER_PLAYER: usize = 524_288;
/// The window of [`LARGE_PER_PLAYER`].
pub const LARGE_WINDOW_MS: u64 = 1000;

/// The large sends each player was sent in the last [`LARGE_WINDOW_MS`]:
/// one table for the zone, shared by every module.
#[derive(Debug, Default)]
pub struct LargeSends {
    sent: HashMap<u16, VecDeque<(u64, usize)>>,
}

impl LargeSends {
    /// Whether `len` more bytes at `now` keep every one of `to` within
    /// [`LARGE_PER_PLAYER`].
    fn fits(&mut self, to: &[u16], now: u64, len: usize) -> bool {
        to.iter().all(|p| {
            let q = self.sent.entry(*p).or_default();
            while q
                .front()
                .is_some_and(|&(at, _)| at + LARGE_WINDOW_MS <= now)
            {
                q.pop_front();
            }
            q.iter().map(|&(_, n)| n).sum::<usize>() + len <= LARGE_PER_PLAYER
        })
    }

    fn add(&mut self, to: &[u16], now: u64, len: usize) {
        for p in to {
            self.sent.entry(*p).or_default().push_back((now, len));
        }
    }
}
/// The longest chat line.
pub const MAX_MESSAGE: usize = 200;
/// Saved data per module: keys and values together.
pub const MAX_STORE: usize = 64 * 1024;
/// The longest store key.
pub const MAX_KEY: usize = 64;

/// A player as a module sees one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayerInfo {
    /// Player id.
    pub pid: u16,
    /// Name.
    pub name: String,
    /// Ship, 0–8 (8 spectator).
    pub ship: u8,
    /// Frequency.
    pub freq: u16,
    /// Last known position, world pixels.
    pub x: u16,
    /// Last known position, world pixels.
    pub y: u16,
    /// In a ship and not dead.
    pub alive: bool,
    /// Flags carried.
    pub flags: u16,
    /// Kill and flag points together.
    pub points: i64,
    /// A player the zone itself drives (a bot or another fake player), not
    /// a client (0.6.0).
    pub bot: bool,
    /// For an NPC's body, its id as `<pack_id>/<id>` (0.10.0).
    pub npc: Option<String>,
}

impl Default for PlayerInfo {
    fn default() -> Self {
        Self {
            pid: 0,
            name: String::new(),
            ship: 8,
            freq: 0,
            x: 0,
            y: 0,
            alive: true,
            flags: 0,
            points: 0,
            bot: false,
            npc: None,
        }
    }
}

/// A flag as a module sees one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FlagView {
    /// Flag id, from 0.
    pub id: u16,
    /// Position in world pixels, when on the map.
    pub pos: Option<(u16, u16)>,
    /// Owner, or `None` for neutral.
    pub freq: Option<u16>,
    /// Carrier's pid.
    pub carrier: Option<u16>,
}

impl FlagView {
    /// The flag as an event argument.
    pub fn value(&self) -> oss_sandbox::Value {
        use oss_sandbox::Value;
        let num = |n: Option<u16>| n.map_or(Value::Nil, |n| Value::Number(f64::from(n)));
        Value::Object(BTreeMap::from([
            ("id".into(), Value::Number(f64::from(self.id))),
            ("x".into(), num(self.pos.map(|p| p.0))),
            ("y".into(), num(self.pos.map(|p| p.1))),
            ("freq".into(), num(self.freq)),
            ("carrier".into(), num(self.carrier)),
        ]))
    }
}

/// A ball as a module sees one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BallView {
    /// Ball id, from 0.
    pub id: u16,
    /// Position in world pixels.
    pub x: u16,
    /// Position in world pixels.
    pub y: u16,
    /// Carrier's pid.
    pub carrier: Option<u16>,
}

impl BallView {
    /// The ball as an event argument.
    pub fn value(&self) -> oss_sandbox::Value {
        use oss_sandbox::Value;
        Value::Object(BTreeMap::from([
            ("id".into(), Value::Number(f64::from(self.id))),
            ("x".into(), Value::Number(f64::from(self.x))),
            ("y".into(), Value::Number(f64::from(self.y))),
            (
                "carrier".into(),
                self.carrier
                    .map_or(Value::Nil, |c| Value::Number(f64::from(c))),
            ),
        ]))
    }
}

impl PlayerInfo {
    /// The player as an event argument.
    pub fn value(&self) -> oss_sandbox::Value {
        use oss_sandbox::Value;
        Value::Object(
            [
                ("pid".into(), Value::Number(f64::from(self.pid))),
                ("name".into(), Value::str(&self.name)),
                ("ship".into(), Value::Number(f64::from(self.ship))),
                ("freq".into(), Value::Number(f64::from(self.freq))),
                ("bot".into(), Value::Bool(self.bot)),
            ]
            .into_iter()
            .chain(self.npc.as_deref().map(|n| ("npc".into(), Value::str(n))))
            .collect(),
        )
    }
}

/// Who `server.send` sends to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// One player.
    Player(u16),
    /// Everyone in the arena who holds the pack.
    Arena,
}

/// What a module asked the host to do, or what happened in a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Out {
    /// A `print` line.
    Print(String),
    /// `server.send`.
    Send {
        /// Recipient.
        to: Target,
        /// Payload.
        payload: Vec<u8>,
    },
    /// `server.send_large` (0.7.0).
    SendLarge {
        /// Recipient.
        to: Target,
        /// Payload, up to [`MAX_SEND_LARGE`].
        payload: Vec<u8>,
    },
    /// `server.message`.
    Message {
        /// Recipient.
        to: u16,
        /// Text.
        text: String,
    },
    /// `server.arena_message`, with its sound byte (0 for none).
    ArenaMessage {
        /// Text.
        text: String,
        /// Sound, 0–255.
        sound: u8,
    },
    /// A setting's warning when the module loaded: `invalid` or `unknown`.
    SettingWarning {
        /// The key.
        key: String,
        /// `invalid` or `unknown`.
        problem: &'static str,
    },
    /// A handler failed; the next one runs.
    HandlerError(ErrorClass),
    /// `player.set_freq`.
    SetFreq {
        /// Player.
        pid: u16,
        /// Frequency.
        freq: u16,
    },
    /// `player.set_ship`.
    SetShip {
        /// Player.
        pid: u16,
        /// Ship, 0–8.
        ship: u8,
    },
    /// `player.warp`.
    Warp {
        /// Player.
        pid: u16,
        /// World pixels.
        x: u16,
        /// World pixels.
        y: u16,
    },
    /// `player.reset`.
    Reset(u16),
    /// `player.prize` (`to` a player) or `server.prize_arena` (`to` `None`).
    Prize {
        /// The player, or `None` for the arena.
        to: Option<u16>,
        /// Prize number, negative to take away.
        prize: i8,
        /// How many.
        count: u8,
        /// Only this frequency (arena prizes).
        freq: Option<u16>,
    },
    /// `score.add`.
    Score {
        /// Player.
        pid: u16,
        /// Flag points to add.
        points: i32,
    },
    /// `flags.take`.
    FlagsTake(u16),
    /// `flags.place`.
    FlagPlace {
        /// Flag.
        id: u16,
        /// World pixels.
        x: u16,
        /// World pixels.
        y: u16,
        /// Owner, `None` neutral.
        freq: Option<u16>,
    },
    /// `flags.give`.
    FlagGive {
        /// Flag.
        id: u16,
        /// New carrier.
        pid: u16,
    },
    /// `flags.remove`.
    FlagRemove(u16),
    /// `balls.place`.
    BallPlace {
        /// Ball.
        id: u16,
        /// World pixels.
        x: u16,
        /// World pixels.
        y: u16,
    },
    /// `command.add` (added or replaced).
    CommandAdd(String),
    /// Since 0.12.0: a player below a command's `level` used it, and its
    /// function did not run. The server answers them as for one of its own
    /// commands they may not run.
    CommandDenied {
        /// The player who used it.
        to: u16,
        /// The command.
        name: String,
    },
    /// A `HUD_BANNER` or `HUD_POINT` payload from `hud.banner` or `hud.point`.
    Hud(Vec<u8>),
    /// A `HUD_MARKER` or `HUD_TRACK` payload from `hud.marker` or
    /// `hud.track`, kept and paced per marker and for the track.
    HudMark {
        /// Which marker, or the track.
        mark: super::hud::Mark,
        /// The payload.
        payload: Vec<u8>,
        /// False for a removal.
        live: bool,
    },
    /// The arena's HUD state from `hud.state`, encoded when it is sent so
    /// its clock is current.
    HudState(super::hud::State),
    /// A wallet change the ledger stored (0.5.0); the host tells the player.
    Wallet {
        /// Player.
        pid: u16,
        /// Money moved, negative for a debit.
        money: i64,
        /// Experience moved, negative for a debit.
        exp: i64,
        /// The module's reason.
        reason: String,
        /// The `REWARD` notice, if any.
        notice: Option<super::ledger::Notice>,
        /// The `ledger.transact` it was part of (0.7.0).
        txn: Option<i64>,
    },
    /// An item change the ledger stored (0.5.0).
    Item {
        /// Player.
        pid: u16,
        /// Item key.
        key: String,
        /// Hull, 0-7.
        ship: u8,
        /// Items moved, negative for a take.
        delta: i32,
        /// The hull's count afterwards.
        count: u16,
        /// The module's reason.
        reason: String,
        /// The `ledger.transact` it was part of (0.7.0).
        txn: Option<i64>,
    },
    /// `mm.score` (0.8.0).
    MmScore {
        /// The match.
        id: u32,
        /// The team.
        freq: u16,
        /// Its score.
        score: u16,
    },
    /// `mm.lives` (0.8.0).
    MmLives {
        /// The match.
        id: u32,
        /// The player.
        pid: u16,
        /// Lives left, 255 for no limit.
        lives: u8,
    },
    /// A match of the module's ended (0.8.0), however it ended.
    MmEnd {
        /// The match.
        id: u32,
        /// The winning team; `None` for a draw.
        winner: Option<u16>,
        /// The `MATCH_END` reason name.
        reason: &'static str,
        /// From `mm.finish`: a result the queue may rate. `false` for the
        /// zone's unrated draws.
        rated: bool,
    },
    /// `grants.give` (0.11.0) gave a player an item they did not hold; the
    /// host stores it.
    GrantGive {
        /// Player.
        pid: u16,
        /// Grant kind.
        kind: String,
        /// The item's name, in full.
        item: String,
        /// The item's id in the grant store.
        id: u32,
        /// The module's reason, if it gave one.
        reason: Option<String>,
    },
    /// `grants.take` (0.11.0) took an item a player held; the host stores
    /// it.
    GrantTake {
        /// Player.
        pid: u16,
        /// Grant kind.
        kind: String,
        /// The item's name, in full.
        item: String,
        /// The item's id in the grant store.
        id: u32,
        /// The module's reason, if it gave one.
        reason: Option<String>,
    },
    /// `npc.spawn` (0.10.0): the host spawns NPC `id` through the NPC
    /// module's spawn path.
    NpcSpawn {
        /// The module's handle for it.
        handle: u32,
        /// `<pack_id>/<id>`.
        id: String,
        /// Its player id, from a host that spawns as the call runs.
        pid: Option<u16>,
        /// Where, in pixels.
        x: u16,
        /// Where, in pixels.
        y: u16,
        /// Its spawn parameters, name and value as `?npc spawn` takes them.
        params: Vec<(String, String)>,
        /// Its group's number, for `npc.spawn_group` (0.10.0).
        group: Option<u32>,
    },
    /// `npc.spawner` (0.17.0): the host starts module spawner `number`
    /// of the arena's NPC world.
    NpcSpawner {
        /// The spawner's number, unique among the arena's running ones.
        number: u32,
        /// `<pack_id>/<id>`.
        id: String,
        /// The area as the module named it: a place of its packs that is
        /// an area, or a map region.
        region: String,
        /// 1–64.
        max_alive: i64,
        /// 0–86400.
        respawn_s: i64,
        /// 1–16.
        group_size: i64,
        /// Its spawn parameters, name and value as `?npc spawn` takes them.
        params: Vec<(String, String)>,
    },
    /// A spawner handle's `stop()` (0.17.0): module spawner `number` stops.
    NpcSpawnerStop {
        /// The spawner's number.
        number: u32,
    },
    /// A handle action (0.10.0) on a module's NPC.
    NpcAction {
        /// The module's handle.
        handle: u32,
        /// `<pack_id>/<id>`.
        id: String,
        /// What to do.
        act: NpcAct,
    },
    /// `npc.roll_loot` (0.18.0): one drop the engine rolled for a player,
    /// paid at the next tick if won.
    NpcLoot {
        /// Player.
        pid: u16,
        /// `<pack_id>/<id>`.
        table: String,
        /// The roll's number among the module version's rolls, so two
        /// rolls in one tick are paid and shown apart.
        roll: u64,
        /// The drop.
        row: super::npc::LootRoll,
    },
    /// `rpg.grant` (0.10.0): experience for a player.
    RpgGrant {
        /// Player.
        pid: u16,
        /// Experience added.
        xp: i64,
        /// The module's reason.
        reason: String,
        /// The total, as the module was answered.
        total: u64,
    },
    /// `rpg.set_flag` (0.10.0): a flag of the module's own pack.
    RpgFlag {
        /// Player.
        pid: u16,
        /// `<pack_id>/<name>`.
        name: String,
        /// Set or cleared.
        on: bool,
    },
}

impl Out {
    /// An NPC spawn, spawner or handle action (0.10.0, 0.17.0): it names a
    /// handle of the version that asked, so it is dropped when that version
    /// is gone (its `module.unload`, a load that failed). A spawner's stop
    /// is not one: the world's spawner outlives the version, and the stop
    /// has already freed its number, so it is made whatever ends the call
    /// (see [`Out::is_kept`]).
    pub fn is_npc_change(&self) -> bool {
        matches!(
            self,
            Out::NpcSpawn { .. } | Out::NpcAction { .. } | Out::NpcSpawner { .. }
        )
    }

    /// An effect made even when its call ends in a budget or memory error:
    /// a grant or take of the zone's ledger, a matchmaking end, and a
    /// spawner's stop (0.17.0), whose number the call has already freed.
    pub fn is_kept(&self) -> bool {
        matches!(
            self,
            Out::Wallet { .. }
                | Out::Item { .. }
                | Out::MmEnd { .. }
                | Out::GrantGive { .. }
                | Out::GrantTake { .. }
                | Out::NpcSpawnerStop { .. }
        )
    }
}

/// A handle action, each one the engine has a host call for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NpcAct {
    /// `h:signal(name)`.
    Signal(String),
    /// `h:heal(amount)`.
    Heal(i64),
    /// `h:despawn()`.
    Despawn,
    /// `h:set_state(state)` (0.17.0), the engine's host call.
    SetState(String),
    /// `h:say(text)` (0.17.0), the engine's host call.
    Say(String),
    /// `h:use_skill(skill, pid)` (0.17.0), the engine's host call.
    UseSkill {
        /// One of its skills, not a background one.
        skill: String,
        /// The target, a living player in the arena when called.
        pid: Option<u16>,
    },
    /// `h:move_to(x, y)` (0.17.0), the engine's host call.
    MoveTo {
        /// Pixels.
        x: u16,
        /// Pixels.
        y: u16,
    },
    /// `h:set_encounter_open(open)` (0.17.0), the engine's host call.
    SetEncounterOpen(bool),
    /// `h:damage(amount, pid)` (0.18.0), the engine's host call.
    Damage {
        /// 1 or more, as given: the engine takes at most 1,000,000.
        amount: i64,
        /// The player credited, a living player in the arena when called.
        pid: Option<u16>,
    },
}

/// What an arena's owner scripts may do together (zone-link's owner
/// scripts): at most [`OwnerLimits::MESSAGES_PER_SECOND`] messages a second
/// of host time, counted in whole seconds as the action quota is, a
/// message sound at most once in [`OwnerLimits::SOUND_EVERY_MS`], and one
/// [action quota](super::game::ACTIONS_PER_SECOND) between them.
#[derive(Debug, Default)]
pub struct OwnerLimits {
    /// Host second and the messages sent in it.
    messages: (u64, u32),
    /// Host second and the actions taken in it.
    actions: (u64, u32),
    /// When a message last played its sound.
    sound_at: Option<u64>,
}

impl OwnerLimits {
    pub const MESSAGES_PER_SECOND: u32 = 5;
    pub const SOUND_EVERY_MS: u64 = 10_000;

    /// Counts one message sent at `now_ms`: `false`, counting nothing, when
    /// the second's messages are spent.
    pub fn message(&mut self, now_ms: u64) -> bool {
        let second = now_ms / 1000;
        let sent = if self.messages.0 == second {
            self.messages.1
        } else {
            0
        };
        if sent >= Self::MESSAGES_PER_SECOND {
            return false;
        }
        self.messages = (second, sent + 1);
        true
    }

    /// Counts one action taken at `now_ms` against the arena's quota:
    /// `false`, counting nothing, when the second's actions are spent.
    pub fn action(&mut self, now_ms: u64) -> bool {
        let second = now_ms / 1000;
        let taken = if self.actions.0 == second {
            self.actions.1
        } else {
            0
        };
        if taken >= super::game::ACTIONS_PER_SECOND {
            return false;
        }
        self.actions = (second, taken + 1);
        true
    }

    /// Whether a message sent at `now_ms` plays its sound: only when none
    /// played one in the last [`Self::SOUND_EVERY_MS`].
    pub fn sound(&mut self, now_ms: u64) -> bool {
        if self
            .sound_at
            .is_some_and(|t| now_ms.saturating_sub(t) < Self::SOUND_EVERY_MS)
        {
            return false;
        }
        self.sound_at = Some(now_ms);
        true
    }
}

/// The module's data that outlives a version of its script: saved data, the
/// send quota, and the arena as the host last described it.
#[derive(Debug, Default)]
pub struct Shared {
    /// The players in the arena, in order.
    pub players: Vec<PlayerInfo>,
    /// Saved data.
    pub store: BTreeMap<String, String>,
    /// Set when `store` changed since the host last saved it.
    pub store_dirty: bool,
    /// The arena's name.
    pub arena: String,
    /// The arena's flags.
    pub flags: Vec<FlagView>,
    /// The arena's balls.
    pub balls: Vec<BallView>,
    /// The module's settings: its section of the arena's configuration.
    pub config: BTreeMap<String, String>,
    /// Command names the module may not add: the server's own and other
    /// modules' in the arena.
    pub taken_commands: std::collections::BTreeSet<String>,
    /// Another module runs the arena's flags.
    pub flags_taken: bool,
    /// The module's typed settings, from its manifest (0.4.0).
    pub settings: BTreeMap<String, oss_sandbox::Value>,
    /// The map's named regions, with [`owner_regions`](Self::owner_regions)
    /// over them.
    pub regions: Rc<super::map::Regions>,
    /// The regions an arena's owner gave this module as rectangles
    /// (zone-link 0.5.0), named `<module id>:<key>`, as its settings were
    /// last read.
    pub owner_regions: super::map::Regions,
    /// `map.pick`'s draws.
    pub prng: crate::prng::Prng,
    /// Host second and sends in it.
    sends: (u64, u32),
    /// Host second and actions in it.
    pub(crate) actions: (u64, u32),
    /// The module's name, as the ledger records it (0.5.0).
    pub module: String,
    /// The zone's ledger; `None`: none.
    pub ledger: Option<Rc<RefCell<dyn super::ledger::Store>>>,
    /// The ledger runs in the module's arena.
    pub here: bool,
    /// The per-call cap.
    pub cap: super::ledger::Cap,
    /// The module's ledger access; `None`: none.
    pub access: Option<super::ledger::Access>,
    /// Host times of the module's recent changing ledger calls.
    pub(crate) changes: std::collections::VecDeque<u64>,
    /// The module has changed a balance (staff are told when it stops).
    pub used_ledger: bool,
    /// The reasons of changes the ledger couldn't store since the host last
    /// looked (staff are told).
    pub failures: Vec<String>,
    /// The module's per-player data, zone-wide.
    pub pstore: Rc<RefCell<super::ledger::PlayerStore>>,
    /// The module keeps no saved data (a bundle's `store = "none"`).
    pub store_none: bool,
    /// The zone's large sends (0.7.0).
    pub large: Rc<RefCell<LargeSends>>,
    /// The module's matchmaking (0.8.0).
    pub mm: super::matchmaking::MmState,
    /// The players' staff standing in the arena (0.12.0), as the host read
    /// it for this call.
    pub staff: Staff,
    /// The module is an arena owner's script (zone-link): it has neither
    /// `player.level` nor `player.has`, and a command's level counts only
    /// the arena's record (0.12.0).
    pub owner_script: bool,
    /// An owner script's share of its arena's limits (zone-link's owner
    /// scripts): messages a second, the last message sound and the action
    /// quota. The host gives an arena's scripts one between them.
    pub owner_limits: Rc<RefCell<OwnerLimits>>,
    /// An owner script's `store`: its arena's script data, shared by the
    /// arena's scripts. `None` for a module, whose `store` is
    /// [`store`](Self::store).
    pub owner_store: Option<Rc<RefCell<super::owner::Store>>>,
    /// The arena's points reach other arenas: its `General:ScoreGroup` is
    /// set to anything but its base name ([`super::host::points_shared`]).
    /// An owner script's `score.add` does nothing there. Filled for owner
    /// scripts only.
    pub points_shared: bool,
    /// The arena's settings as an owner script's `config` reads them, by
    /// `(section, key)`, both lower-case: every setting but the locked ones
    /// (zone-link 0.27.0), which read as missing. Shared by the arena's
    /// owner scripts for the call.
    pub arena_settings: Rc<BTreeMap<(String, String), String>>,
    /// The zone's grant store as `grants` sees it (0.11.0), shared by the
    /// arena's modules for the call.
    pub grants: Rc<RefCell<super::grants::GrantView>>,
    /// For a module the zone admits to NPCs (0.10.0), what its `npc` and
    /// `rpg` calls answer from; `None`: it has neither.
    pub npc: Option<Rc<RefCell<super::npc::NpcView>>>,
    /// During a reload, the running version's `npc` view, which its
    /// `module.unload` handlers answer from while the new version's chunk
    /// has `npc` ([`super::engine::Engine::reload`]).
    pub npc_old: Option<Rc<RefCell<super::npc::NpcView>>>,
}

pub use crate::modules::zonelink::rights::Level;

pub use crate::modules::capman::RecordRole;

/// Where a group that counts for a player in the arena comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupFrom {
    /// Zone-wide: their zone-wide group, or a session group (`?grplogin`,
    /// `?setgroup -t`), which replaces every other. The zone-wide-only
    /// capabilities count from these alone.
    Zone,
    /// The staff list's entry for the arena's base name.
    Arena,
    /// The arena's `active` record.
    Record(RecordRole),
}

/// A player's groups that count in the module's arena, and their place in
/// the `active` record covering it (lua-server-api 0.13.0 "Staff levels").
/// Their level and capabilities are worked out only when a module asks, by
/// [`Staff`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Standing {
    groups: Vec<(String, GroupFrom)>,
    record: Option<RecordRole>,
}

impl Standing {
    /// From the groups that count, as the zone's capability manager holds
    /// them, and the player's place in the record, which counts on its own:
    /// a session group replaces their groups but not the record.
    pub fn from_groups(groups: Vec<(String, GroupFrom)>, record: Option<RecordRole>) -> Self {
        Self { groups, record }
    }

    /// From the zone-wide group, the staff list's group for the arena's
    /// base name, and the player's place in the `active` record that covers
    /// the arena (which also gives its group).
    pub fn new(zone_group: &str, arena_group: Option<&str>, record: Option<RecordRole>) -> Self {
        use crate::modules::zonelink::arenas::{COMOD_GROUP, OWNER_GROUP};
        let mut groups = vec![(zone_group.to_owned(), GroupFrom::Zone)];
        if let Some(g) = arena_group {
            groups.push((g.to_owned(), GroupFrom::Arena));
        }
        match record {
            Some(RecordRole::Owner) => {
                groups.push((OWNER_GROUP.to_owned(), GroupFrom::Record(RecordRole::Owner)));
            }
            Some(RecordRole::Comod) => {
                groups.push((COMOD_GROUP.to_owned(), GroupFrom::Record(RecordRole::Comod)));
            }
            None => {}
        }
        Self { groups, record }
    }

    /// Their place in the record.
    pub fn record(&self) -> Option<RecordRole> {
        self.record
    }
}

/// Whether group `.0` has capability `.1`, by the zone's group definitions.
pub type GroupHas = Rc<dyn Fn(&str, &str) -> bool>;
/// A group's staff level, by the zone's group definitions.
pub type LevelOf = Rc<dyn Fn(&str) -> Level>;

/// The players' staff standing in the module's arena (0.12.0): a player
/// with none is at `default` with no capabilities.
#[derive(Clone, Default)]
pub struct Staff {
    /// pid → their groups.
    pub players: HashMap<u16, Standing>,
    /// Whether a group's definition has a capability; `None`: none has any.
    pub group_has: Option<GroupHas>,
    /// A group's level; `None`: every group is at `default`.
    pub level_of: Option<LevelOf>,
}

impl std::fmt::Debug for Staff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Staff")
            .field("players", &self.players)
            .finish_non_exhaustive()
    }
}

impl Staff {
    fn level_of(&self, group: &str) -> Level {
        self.level_of.as_ref().map_or(Level::Default, |f| f(group))
    }

    fn group_has(&self, group: &str, cap: &str) -> bool {
        self.group_has.as_ref().is_some_and(|f| f(group, cap))
    }

    /// `pid`'s level: the highest of their groups' and their record's
    /// (`default` without a standing).
    pub fn level(&self, pid: u16) -> Level {
        self.players.get(&pid).map_or(Level::Default, |s| {
            s.groups
                .iter()
                .map(|(g, _)| self.level_of(g))
                .chain(s.record.map(RecordRole::level))
                .max()
                .unwrap_or(Level::Default)
        })
    }

    /// Whether `cap` holds for `pid`, by the game's rule
    /// ([`capman::holds`](crate::modules::capman::holds)): any of their
    /// groups has it, or their record grants it, whatever the group
    /// definitions say. The zone-wide-only capabilities count from a
    /// zone-wide group alone (a record never grants them).
    pub fn has(&self, pid: u16, cap: &str) -> bool {
        use crate::modules::zonelink::rights::ZONE_ONLY;
        let Some(s) = self.players.get(&pid) else {
            return false;
        };
        let zone_only = ZONE_ONLY.contains(&cap);
        let groups = s
            .groups
            .iter()
            .filter(|(_, f)| !zone_only || *f == GroupFrom::Zone)
            .map(|(g, _)| g.as_str());
        crate::modules::capman::holds(groups, s.record, cap, &|g, c| self.group_has(g, c))
    }

    /// `pid`'s level for a command's `level`: theirs, or for an owner
    /// script the record's alone (`smod` for its owner, `mod` for a
    /// co-mod, else `default`).
    pub fn command_level(&self, pid: u16, owner_script: bool) -> Level {
        if !owner_script {
            return self.level(pid);
        }
        self.players
            .get(&pid)
            .and_then(Standing::record)
            .map_or(Level::Default, RecordRole::level)
    }
}

impl Shared {
    fn store_size(&self) -> usize {
        self.store.iter().map(|(k, v)| k.len() + v.len()).sum()
    }
}

/// One version of a module's script: the profile, with that version's
/// handler counts and the effects of the call running now.
pub struct ServerApi {
    pub(crate) shared: Rc<RefCell<Shared>>,
    pub(crate) version: Rc<RefCell<Version>>,
}

#[derive(Default)]
pub(crate) struct Version {
    handlers: BTreeMap<String, usize>,
    pub(crate) effects: Vec<Out>,
    /// Commands this version added, name → help.
    pub(crate) commands: BTreeMap<String, String>,
    /// The lowest level that may use each command added with one above
    /// `default` (0.12.0).
    pub(crate) command_levels: BTreeMap<String, Level>,
    /// Flags, when this version runs the arena's flag game.
    pub(crate) flag_game: Option<u16>,
    /// The match types this version plays (0.8.0), with the callbacks each
    /// has.
    pub(crate) mm_types: BTreeMap<String, std::collections::BTreeSet<&'static str>>,
}

impl ServerApi {
    /// A profile over `shared`, with no handlers yet.
    pub fn new(shared: Rc<RefCell<Shared>>) -> Self {
        Self {
            shared,
            version: Rc::default(),
        }
    }

    /// How many handlers this version registered for `event`.
    pub fn handler_count(&self, event: &str) -> usize {
        self.version
            .borrow()
            .handlers
            .get(event)
            .copied()
            .unwrap_or(0)
    }

    /// The commands this version added, name → help.
    pub fn commands(&self) -> BTreeMap<String, String> {
        self.version.borrow().commands.clone()
    }

    /// The lowest level that may use command `name`, when it was added
    /// with one above `default` (0.12.0).
    pub fn command_level(&self, name: &str) -> Option<Level> {
        self.version.borrow().command_levels.get(name).copied()
    }

    /// Whether the player `pid` may use command `name` now: their level in
    /// the arena (for an owner script, the record's) is at least its level.
    /// A player not in the arena is at `default`.
    pub fn may_use(&self, name: &str, pid: u16) -> bool {
        let Some(need) = self.command_level(name) else {
            return true;
        };
        let s = self.shared.borrow();
        let here = s.players.iter().any(|p| p.pid == pid);
        let level = if here {
            s.staff.command_level(pid, s.owner_script)
        } else {
            Level::Default
        };
        level >= need
    }

    /// How many flags this version's flag game has, if it runs one.
    pub fn flag_game(&self) -> Option<u16> {
        self.version.borrow().flag_game
    }

    /// The data shared by every version.
    pub fn shared(&self) -> &Rc<RefCell<Shared>> {
        &self.shared
    }

    /// Turns a call's effects into [`Out`]s, in order.
    ///
    /// After a runaway (`budget` or `memory`) only the prints are kept: what
    /// the module asked of the zone before it was stopped is not done. Its
    /// ledger changes are kept, though: they were stored during the call, so
    /// the player is still told. So are its grant changes, which it was
    /// answered as made (a module may have charged for one), and a match it
    /// finished: the match is over for the module already.
    pub fn take(&self, effects: &[Effect], hard: bool) -> Vec<Out> {
        let mine = std::mem::take(&mut self.version.borrow_mut().effects);
        let kept = effects
            .iter()
            .filter_map(|e| match e {
                Effect::Print(line) => Some(Out::Print(line.clone())),
                Effect::Host(i) => mine
                    .get(*i as usize)
                    .filter(|o| !hard || o.is_kept())
                    .cloned(),
                _ => None,
            })
            .collect();
        // a spawner whose start is dropped never runs: its number is free
        if hard && let Some(view) = self.shared.borrow().npc.clone() {
            let mut view = view.borrow_mut();
            for o in &mine {
                if let Out::NpcSpawner { number, .. } = o {
                    view.unask_spawner(*number);
                }
            }
        }
        kept
    }
}

pub(crate) fn record(version: &Rc<RefCell<Version>>, host: &Host, out: Out) {
    let mut v = version.borrow_mut();
    v.effects.push(out);
    host.effect(Effect::Host((v.effects.len() - 1) as u64));
}

pub(crate) fn runtime(msg: impl Into<String>) -> mlua::Error {
    mlua::Error::runtime(msg.into())
}

/// A whole number from a Lua value, or a runtime error naming `what`.
pub(crate) fn integer(v: &mlua::Value, what: &str) -> mlua::Result<i64> {
    let n = match v {
        mlua::Value::Integer(i) => return Ok(*i),
        mlua::Value::Number(n) => *n,
        _ => return Err(runtime(format!("{what} must be a number"))),
    };
    if n.fract() != 0.0 || !n.is_finite() || n.abs() > 9.0e15 {
        return Err(runtime(format!("{what} must be a whole number")));
    }
    Ok(n as i64)
}

pub(crate) fn string(v: &mlua::Value, what: &str) -> mlua::Result<Vec<u8>> {
    match v {
        mlua::Value::String(s) => Ok(s.as_bytes().to_vec()),
        _ => Err(runtime(format!("{what} must be a string"))),
    }
}

pub(crate) fn text(v: &mlua::Value, what: &str, max: usize) -> mlua::Result<String> {
    let b = string(v, what)?;
    if b.len() > max {
        return Err(limit(format!("{what} is over {max} bytes")));
    }
    Ok(String::from_utf8_lossy(&b).into_owned())
}

fn player_table(lua: &Lua, p: &PlayerInfo) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.raw_set("pid", p.pid)?;
    t.raw_set("name", p.name.as_str())?;
    t.raw_set("ship", p.ship)?;
    t.raw_set("freq", p.freq)?;
    t.raw_set("bot", p.bot)?;
    t.raw_set("npc", p.npc.as_deref())?;
    Ok(t)
}

/// Adds `f` to the handlers of `event`, which
/// [`Engine::fire`](super::engine::Engine::fire) calls in order.
pub(crate) fn add_handler(
    lua: &Lua,
    version: &Rc<RefCell<Version>>,
    event: &str,
    f: Function,
) -> mlua::Result<()> {
    let handlers: Table = lua.named_registry_value(HANDLERS)?;
    let list: Table = match handlers.raw_get::<Option<Table>>(event)? {
        Some(t) => t,
        None => {
            let t = lua.create_table()?;
            handlers.raw_set(event, t.clone())?;
            t
        }
    };
    list.raw_push(f)?;
    *version
        .borrow_mut()
        .handlers
        .entry(event.to_owned())
        .or_insert(0) += 1;
    Ok(())
}

impl Api for ServerApi {
    fn install(&self, lua: &Lua, env: &Table, host: &Host) -> mlua::Result<()> {
        let handlers = lua.create_table()?;
        lua.set_named_registry_value(HANDLERS, handlers.clone())?;

        let (version, s) = (self.version.clone(), self.shared.clone());
        env.raw_set(
            "on",
            lua.create_function(move |lua, (event, f): (mlua::Value, mlua::Value)| {
                let name = String::from_utf8_lossy(&string(&event, "the event")?).into_owned();
                // zone-link: an owner script has every event but `ext.data`
                let unknown =
                    is_request(&name).is_none() || (name == "ext.data" && s.borrow().owner_script);
                if unknown {
                    return Err(runtime(format!("unknown event '{name}'")));
                }
                let mlua::Value::Function(f) = f else {
                    return Err(runtime("the handler must be a function"));
                };
                add_handler(lua, &version, &name, f)
            })?,
        )?;

        let server = lua.create_table()?;
        let (v, h, s) = (self.version.clone(), host.clone(), self.shared.clone());
        server.raw_set(
            "send",
            lua.create_function(move |_, (to, payload): (mlua::Value, mlua::Value)| {
                let to = match &to {
                    mlua::Value::String(s) if s.as_bytes() == b"arena".as_slice() => Target::Arena,
                    mlua::Value::String(_) => {
                        return Err(runtime("send to a player id or 'arena'"));
                    }
                    other => {
                        let pid = integer(other, "the player id")?;
                        Target::Player(
                            u16::try_from(pid).map_err(|_| runtime("no such player id"))?,
                        )
                    }
                };
                let payload = string(&payload, "the payload")?;
                if payload.len() > MAX_SEND {
                    return Err(limit(format!("the payload is over {MAX_SEND} bytes")));
                }
                let second = h.now_ms() / 1000;
                {
                    let mut sh = s.borrow_mut();
                    let count = if sh.sends.0 == second { sh.sends.1 } else { 0 };
                    if count >= SENDS_PER_SECOND {
                        return Ok(false);
                    }
                    sh.sends = (second, count + 1);
                }
                record(&v, &h, Out::Send { to, payload });
                Ok(true)
            })?,
        )?;
        let (v, h, s) = (self.version.clone(), host.clone(), self.shared.clone());
        server.raw_set(
            "send_large",
            lua.create_function(move |lua, (to, payload): (mlua::Value, mlua::Value)| {
                use mlua::IntoLuaMulti;
                let to = match &to {
                    mlua::Value::String(s) if s.as_bytes() == b"arena".as_slice() => Target::Arena,
                    mlua::Value::String(_) => {
                        return Err(runtime("send to a player id or 'arena'"));
                    }
                    other => {
                        let pid = integer(other, "the player id")?;
                        Target::Player(
                            u16::try_from(pid).map_err(|_| runtime("no such player id"))?,
                        )
                    }
                };
                let mlua::Value::String(payload) = &payload else {
                    return Err(runtime("the payload must be a string"));
                };
                let payload = payload.as_bytes().to_vec();
                if payload.is_empty() {
                    return Err(runtime("the payload is empty"));
                }
                if payload.len() > MAX_SEND_LARGE {
                    return Err(limit(format!("the payload is over {MAX_SEND_LARGE} bytes")));
                }
                let now = h.now_ms();
                let second = now / 1000;
                {
                    let mut sh = s.borrow_mut();
                    let count = if sh.sends.0 == second { sh.sends.1 } else { 0 };
                    let pids: Vec<u16> = match to {
                        Target::Player(p) => vec![p],
                        Target::Arena => sh.players.iter().map(|p| p.pid).collect(),
                    };
                    let large = sh.large.clone();
                    let mut large = large.borrow_mut();
                    if count >= SENDS_PER_SECOND || !large.fits(&pids, now, payload.len()) {
                        return (false, "busy").into_lua_multi(lua);
                    }
                    large.add(&pids, now, payload.len());
                    sh.sends = (second, count + 1);
                }
                record(&v, &h, Out::SendLarge { to, payload });
                true.into_lua_multi(lua)
            })?,
        )?;
        let (v, h, s) = (self.version.clone(), host.clone(), self.shared.clone());
        server.raw_set(
            "message",
            lua.create_function(move |lua, (pid, msg): (mlua::Value, mlua::Value)| {
                let pid = integer(&pid, "the player id")?;
                use mlua::IntoLuaMulti;
                if !s.borrow().owner_script {
                    let to = u16::try_from(pid).map_err(|_| runtime("no such player id"))?;
                    let text = text(&msg, "the message", MAX_MESSAGE)?;
                    record(&v, &h, Out::Message { to, text });
                    return Ok(mlua::MultiValue::new());
                }
                // zone-link's owner scripts: the arguments, then the player,
                // then the arena's message limit
                let text = text(&msg, "the message", MAX_MESSAGE)?;
                let here = u16::try_from(pid)
                    .ok()
                    .filter(|to| s.borrow().players.iter().any(|p| p.pid == *to));
                let Some(to) = here else {
                    return false.into_lua_multi(lua);
                };
                let limits = s.borrow().owner_limits.clone();
                if !limits.borrow_mut().message(h.now_ms()) {
                    return false.into_lua_multi(lua);
                }
                record(&v, &h, Out::Message { to, text });
                true.into_lua_multi(lua)
            })?,
        )?;
        let (v, h, s) = (self.version.clone(), host.clone(), self.shared.clone());
        server.raw_set(
            "arena_message",
            lua.create_function(move |lua, (msg, sound): (mlua::Value, mlua::Value)| {
                use mlua::IntoLuaMulti;
                let text = text(&msg, "the message", MAX_MESSAGE)?;
                let mut sound = match sound {
                    mlua::Value::Nil => 0,
                    n => {
                        let n = integer(&n, "the sound")?;
                        u8::try_from(n).map_err(|_| runtime("the sound must be 0 to 255"))?
                    }
                };
                if !s.borrow().owner_script {
                    record(&v, &h, Out::ArenaMessage { text, sound });
                    return Ok(mlua::MultiValue::new());
                }
                // zone-link's owner scripts: the arena's message limit, then
                // its sound, which plays at most once in 10 s
                let limits = s.borrow().owner_limits.clone();
                let mut limits = limits.borrow_mut();
                let now = h.now_ms();
                if !limits.message(now) {
                    return false.into_lua_multi(lua);
                }
                if sound != 0 && !limits.sound(now) {
                    sound = 0;
                }
                record(&v, &h, Out::ArenaMessage { text, sound });
                true.into_lua_multi(lua)
            })?,
        )?;
        let s = self.shared.clone();
        server.raw_set(
            "players",
            lua.create_function(move |lua, ()| {
                let list = lua.create_table()?;
                for p in &s.borrow().players {
                    list.raw_push(player_table(lua, p)?)?;
                }
                Ok(list)
            })?,
        )?;
        env.raw_set("server", server)?;

        let store = lua.create_table()?;
        let s = self.shared.clone();
        store.raw_set(
            "get",
            lua.create_function(move |lua, key: mlua::Value| {
                let key = store_key(&key)?;
                if s.borrow().store_none {
                    return Ok(mlua::Value::Nil);
                }
                let owner = s.borrow().owner_store.clone();
                if let Some(o) = owner {
                    return match o.borrow().get(&key) {
                        Some(v) => Ok(mlua::Value::String(lua.create_string(v)?)),
                        None => Ok(mlua::Value::Nil),
                    };
                }
                match s.borrow().store.get(&key) {
                    Some(v) => Ok(mlua::Value::String(lua.create_string(v)?)),
                    None => Ok(mlua::Value::Nil),
                }
            })?,
        )?;
        let s = self.shared.clone();
        store.raw_set(
            "set",
            lua.create_function(move |_, (key, value): (mlua::Value, mlua::Value)| {
                let key = store_key(&key)?;
                let value = match &value {
                    mlua::Value::Nil => None,
                    mlua::Value::String(v) => {
                        Some(String::from_utf8_lossy(&v.as_bytes()).into_owned())
                    }
                    _ => return Err(runtime("a saved value must be a string or nil")),
                };
                let owner = s.borrow().owner_store.clone();
                if let Some(o) = owner {
                    let mut o = o.borrow_mut();
                    let max = o.max;
                    if !o.set(key, value) {
                        return Err(limit(format!(
                            "the arena's script data would be over {max} bytes"
                        )));
                    }
                    return Ok(());
                }
                let mut sh = s.borrow_mut();
                if sh.store_none {
                    return Err(runtime("this module keeps no saved data"));
                }
                let old = sh.store.get(&key).map_or(0, |v| key.len() + v.len());
                let new = value.as_ref().map_or(0, |v| key.len() + v.len());
                if sh.store_size() - old + new > MAX_STORE {
                    return Err(limit(format!("saved data would be over {MAX_STORE} bytes")));
                }
                match value {
                    Some(v) => sh.store.insert(key, v),
                    None => sh.store.remove(&key),
                };
                sh.store_dirty = true;
                Ok(())
            })?,
        )?;
        env.raw_set("store", store)?;
        super::ledger::install(self, lua, env, host)?;
        super::matchmaking::install(self, lua, env, host)?;
        super::grants::install(self, lua, env, host)?;
        super::game::install(self, lua, env, host)?;
        super::npc::install(self, lua, env, host)?;
        if self.shared.borrow().owner_script {
            leave_out_for_owner_scripts(env)?;
        }
        Ok(())
    }
}

/// The globals zone-link's owner scripts have not: an owner script is one
/// chunk (no `require`), runs only when its load, an event or a command
/// calls it (no `timer`), and has no pack, ledger, matchmaking or grants.
pub const OWNER_SCRIPT_ABSENT: [&str; 12] = [
    "require", "timer", "settings", "wallet", "items", "ledger", "pstore", "mm", "npc", "rpg",
    "quest", "grants",
];

/// Takes [`OWNER_SCRIPT_ABSENT`] and `server.send` and `server.send_large`
/// out of an owner script's global table, whatever the zone configures
/// (`[Grants] ScriptKinds` included). The sandbox has set `require` and
/// `timer` before the API installs, so this runs last.
fn leave_out_for_owner_scripts(env: &Table) -> mlua::Result<()> {
    for name in OWNER_SCRIPT_ABSENT {
        env.raw_set(name, mlua::Value::Nil)?;
    }
    let server: Table = env.raw_get("server")?;
    server.raw_set("send", mlua::Value::Nil)?;
    server.raw_set("send_large", mlua::Value::Nil)
}

fn store_key(key: &mlua::Value) -> mlua::Result<String> {
    let b = string(key, "a saved-data key")?;
    if b.is_empty() || b.len() > MAX_KEY {
        return Err(runtime(format!("a saved-data key is 1 to {MAX_KEY} bytes")));
    }
    Ok(String::from_utf8_lossy(&b).into_owned())
}

/// Gets handler `i` (from 0) of `event` out of a module's state.
pub(crate) fn handler(lua: &Lua, event: &str, i: usize) -> mlua::Result<Function> {
    let t: Table = lua.named_registry_value(HANDLERS)?;
    let list: Table = t.raw_get(event)?;
    list.raw_get(i + 1)
}
