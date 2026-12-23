//! The `server` profile of the Lua sandbox: the globals a server module gets
//! on top of the sandbox (spec page `lua-server-api`).
//!
//! The functions only record what a module asked for. A [`ServerApi`] holds
//! the module's view of its arena ([`Shared`]), which the host refreshes
//! before each call, and the effects of the current call, which the
//! [`engine`](super::engine) turns into [`Out`]s after it, in order with the
//! module's `print` lines.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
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
/// The longest reason a `grants` call takes (0.11.0).
pub const MAX_GRANT_REASON: usize = 64;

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
        Value::Object(BTreeMap::from([
            ("pid".into(), Value::Number(f64::from(self.pid))),
            ("name".into(), Value::str(&self.name)),
            ("ship".into(), Value::Number(f64::from(self.ship))),
            ("freq".into(), Value::Number(f64::from(self.freq))),
            ("bot".into(), Value::Bool(self.bot)),
        ]))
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

/// A zone's grants as a module sees them (0.11.0): the kinds its modules may
/// touch, the items of each, and what each player holds. The host fills it
/// before a call and keeps what the call changed, so a later call sees it.
#[derive(Clone, Debug, Default)]
pub struct GrantStore {
    /// The kinds `[Grants] ScriptKinds` lists.
    pub script_kinds: BTreeSet<String>,
    /// Each kind's items, in full (`<pack_id>/<key>` for a banner), so a
    /// bare key can be told apart when two packs have one. A kind the zone
    /// cannot list has no entry here.
    pub items: BTreeMap<String, Vec<String>>,
    /// What each player holds, one `"<kind>:<item>"` per grant.
    pub held: BTreeMap<u16, BTreeSet<String>>,
}

impl GrantStore {
    /// The item of `kind` that `item` names, in full: the ref itself, or the
    /// one bare key that belongs to a single item. `None` when no item, or
    /// more than one, goes by that name. A kind the zone does not list its
    /// items of takes whatever it is given, so `skin` and `title` work with
    /// the ids a script knows.
    pub fn resolve(&self, kind: &str, item: &str) -> Option<String> {
        let Some(items) = self.items.get(kind) else {
            // the kind does not list its items: the item goes to it as it is
            return Some(item.to_owned());
        };
        // a ref in full, or a bare key only one of the items has
        let named = |i: &str| {
            i.eq_ignore_ascii_case(item)
                || i.rsplit('/')
                    .next()
                    .is_some_and(|k| k.eq_ignore_ascii_case(item))
        };
        let mut hits = items.iter().filter(|i| named(i)).map(String::as_str);
        let one = hits.next()?;
        hits.next().is_none().then(|| one.to_owned())
    }

    /// Whether `pid` holds `entry`, a `"<kind>:<item>"`.
    pub fn holds(&self, pid: u16, entry: &str) -> bool {
        self.held.get(&pid).is_some_and(|h| h.contains(entry))
    }

    /// Records that `pid` now holds `entry`.
    pub fn give(&mut self, pid: u16, entry: String) {
        self.held.entry(pid).or_default().insert(entry);
    }

    /// Takes `entry` back from `pid`: `false` if they did not hold it.
    pub fn take(&mut self, pid: u16, entry: &str) -> bool {
        self.held.get_mut(&pid).is_some_and(|h| h.remove(entry))
    }
}

/// What a `grants` call does to the store (0.11.0).
#[derive(Clone, Copy, PartialEq, Eq)]
enum GrantOp {
    /// `grants.give`.
    Give,
    /// `grants.take`.
    Take,
    /// `grants.has`, a read.
    Has,
}

impl GrantOp {
    /// Whether the call costs a unit of the action quota.
    fn pays(self) -> bool {
        self != GrantOp::Has
    }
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
    /// `grants.give` (0.11.0).
    GrantGive {
        /// Player.
        pid: u16,
        /// Grant kind.
        kind: String,
        /// The item, in full.
        item: String,
        /// The module's reason.
        reason: Option<String>,
    },
    /// `grants.take` (0.11.0).
    GrantTake {
        /// Player.
        pid: u16,
        /// Grant kind.
        kind: String,
        /// The item, in full.
        item: String,
        /// The module's reason.
        reason: Option<String>,
    },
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
    /// The zone's grants and what each player holds (0.11.0).
    pub grants: GrantStore,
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
    /// the player is still told. So is a match it finished: the match is
    /// over for the module already.
    pub fn take(&self, effects: &[Effect], hard: bool) -> Vec<Out> {
        let mine = std::mem::take(&mut self.version.borrow_mut().effects);
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::Print(line) => Some(Out::Print(line.clone())),
                Effect::Host(i) => mine
                    .get(*i as usize)
                    .filter(|o| {
                        !hard
                            || matches!(
                                o,
                                Out::Wallet { .. } | Out::Item { .. } | Out::MmEnd { .. }
                            )
                    })
                    .cloned(),
                _ => None,
            })
            .collect()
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
    Ok(t)
}

impl Api for ServerApi {
    fn install(&self, lua: &Lua, env: &Table, host: &Host) -> mlua::Result<()> {
        let handlers = lua.create_table()?;
        lua.set_named_registry_value(HANDLERS, handlers.clone())?;

        let version = self.version.clone();
        env.raw_set(
            "on",
            lua.create_function(move |lua, (event, f): (mlua::Value, mlua::Value)| {
                let name = String::from_utf8_lossy(&string(&event, "the event")?).into_owned();
                if is_request(&name).is_none() {
                    return Err(runtime(format!("unknown event '{name}'")));
                }
                let mlua::Value::Function(f) = f else {
                    return Err(runtime("the handler must be a function"));
                };
                let list: Table = match handlers.raw_get::<Option<Table>>(name.as_str())? {
                    Some(t) => t,
                    None => {
                        let t = lua.create_table()?;
                        handlers.raw_set(name.as_str(), t.clone())?;
                        t
                    }
                };
                list.raw_push(f)?;
                *version.borrow_mut().handlers.entry(name).or_insert(0) += 1;
                Ok(())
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
        let (v, h) = (self.version.clone(), host.clone());
        server.raw_set(
            "message",
            lua.create_function(move |_, (pid, msg): (mlua::Value, mlua::Value)| {
                let pid = integer(&pid, "the player id")?;
                let to = u16::try_from(pid).map_err(|_| runtime("no such player id"))?;
                let text = text(&msg, "the message", MAX_MESSAGE)?;
                record(&v, &h, Out::Message { to, text });
                Ok(())
            })?,
        )?;
        let (v, h) = (self.version.clone(), host.clone());
        server.raw_set(
            "arena_message",
            lua.create_function(move |_, (msg, sound): (mlua::Value, mlua::Value)| {
                let text = text(&msg, "the message", MAX_MESSAGE)?;
                let sound = match sound {
                    mlua::Value::Nil => 0,
                    s => {
                        let n = integer(&s, "the sound")?;
                        u8::try_from(n).map_err(|_| runtime("the sound must be 0 to 255"))?
                    }
                };
                record(&v, &h, Out::ArenaMessage { text, sound });
                Ok(())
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
        super::game::install(self, lua, env, host)?;
        install_grants(self, lua, env, host)
    }
}

/// A `grants` call's arguments: the pid, the kind, the item, the reason.
type GrantArgs = (mlua::Value, mlua::Value, mlua::Value, mlua::Value);

/// A `grants` call's arguments, checked: the pid, the kind, the item and the
/// module's reason, a string of 0 to [`MAX_GRANT_REASON`] bytes.
fn grant_args(args: &GrantArgs) -> mlua::Result<(i64, String, String, Option<String>)> {
    let pid = integer(&args.0, "the player id")?;
    let kind = String::from_utf8_lossy(&string(&args.1, "the grant kind")?).into_owned();
    let item = String::from_utf8_lossy(&string(&args.2, "the item")?).into_owned();
    let reason = match &args.3 {
        mlua::Value::Nil => None,
        v => {
            let b = string(v, "the reason")?;
            if b.len() > MAX_GRANT_REASON {
                return Err(runtime(format!(
                    "the reason is over {MAX_GRANT_REASON} bytes"
                )));
            }
            Some(String::from_utf8_lossy(&b).into_owned())
        }
    };
    Ok((pid, kind, item, reason))
}

/// Runs one `grants` call. `Ok(true)`: the store changed, or (for `has`) the
/// player holds the item. `Ok(false)`: nothing changed. `Err(code)`: the call
/// is refused and changes nothing.
///
/// The arguments are checked before this, then the kind against
/// `script_kinds` (which costs nothing), then the quota, then the player, the
/// item and the bot.
#[allow(clippy::too_many_arguments)]
fn grant_call(
    v: &Rc<RefCell<Version>>,
    s: &Rc<RefCell<Shared>>,
    host: &Host,
    op: GrantOp,
    pid: i64,
    kind: &str,
    item: &str,
    reason: Option<&str>,
) -> Result<bool, &'static str> {
    if !s.borrow().grants.script_kinds.iter().any(|k| k == kind) {
        return Err("not_allowed");
    }
    if op.pays() && !super::game::quota(s, host) {
        return Err("quota");
    }
    let (pid, bot) = {
        let sh = s.borrow();
        let Some(player) = u16::try_from(pid)
            .ok()
            .and_then(|p| sh.players.iter().find(|pl| pl.pid == p))
        else {
            return Err("unknown");
        };
        (player.pid, player.bot)
    };
    let Some(item) = s.borrow().grants.resolve(kind, item) else {
        return Err("unknown");
    };
    if bot {
        return if op == GrantOp::Give {
            Err("bot")
        } else {
            Ok(false)
        };
    }
    let entry = format!("{kind}:{item}");
    let held = s.borrow().grants.holds(pid, &entry);
    if op == GrantOp::Has {
        return Ok(held);
    }
    let take = op == GrantOp::Take;
    let changed = held == take;
    if !changed {
        return Ok(false);
    }
    if take {
        s.borrow_mut().grants.take(pid, &entry);
    } else {
        s.borrow_mut().grants.give(pid, entry.clone());
    }
    let reason = reason.map(str::to_owned);
    record(
        v,
        host,
        if op == GrantOp::Give {
            Out::GrantGive {
                pid,
                kind: kind.to_owned(),
                item: item.clone(),
                reason,
            }
        } else {
            Out::GrantTake {
                pid,
                kind: kind.to_owned(),
                item,
                reason,
            }
        },
    );
    Ok(true)
}

/// Adds `grants` (0.11.0): what a module may give, take and read of the
/// zone's grants, over the kinds `[Grants] ScriptKinds` lists.
fn install_grants(api: &ServerApi, lua: &Lua, env: &Table, host: &Host) -> mlua::Result<()> {
    let grants = lua.create_table()?;
    for (name, op) in [
        ("give", GrantOp::Give),
        ("take", GrantOp::Take),
        ("has", GrantOp::Has),
    ] {
        let (v, s, h) = (api.version.clone(), api.shared.clone(), host.clone());
        grants.raw_set(
            name,
            lua.create_function(move |lua, args: GrantArgs| {
                use mlua::IntoLuaMulti;
                let (pid, kind, item, reason) = grant_args(&args)?;
                match grant_call(&v, &s, &h, op, pid, &kind, &item, reason.as_deref()) {
                    Ok(true) => true.into_lua_multi(lua),
                    Ok(false) => false.into_lua_multi(lua),
                    Err(code) => (mlua::Value::Nil, code).into_lua_multi(lua),
                }
            })?,
        )?;
    }
    env.raw_set("grants", grants)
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
