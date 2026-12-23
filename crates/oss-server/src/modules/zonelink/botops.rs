//! The bot ops of zone-link 0.6.0: `list_bots` and `set_bots`, an arena's
//! headless bots seen and managed from the site; since 0.11.0 with each
//! bot's skill and since 0.12.0 its senses (bots 0.3.0 and 0.4.0).
//!
//! This is the zone's side without the game: [`answer`] authorizes a
//! request, checks a `set_bots` against the arena as a [`BotWorld`] shows
//! it, all or nothing, and works out where every bot ends up. The `bots`
//! module gives the live world and carries the changes out; the
//! conformance vectors give a modelled one.
//!
//! Everything a site sends is untrusted: each member is bounded at step 4
//! of authorizing (the names, teams, priorities, ships, routes and
//! regions), and a change is checked by the bots page's own rules before
//! anything changes.

use oss_proto::ext::bots::{self as spec, Seat};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::arenas::{self, ArenaWorld, Book, CAP_ARENAS, Event, Kind, SCOPE, State};
use super::proto::{ErrorObj, Frame};
use super::writes::OwnerPolicy;

/// The bot ops, in the order the spec lists them.
pub const OPS: &[&str] = &["list_bots", "set_bots"];

/// The `OwnerWrites` kind that lets owners use `set_bots`.
pub const OWNER_KIND: &str = "bots";

/// The most changes one `set_bots` carries.
pub const MAX_CHANGES: usize = 16;

/// A bot's state as the bots page's `LIST` gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BotState {
    /// Its program is starting.
    Joining,
    /// In its ship.
    Playing,
    /// Stepping aside: spectating, then out of the arena.
    Leaving,
    /// Out of the arena until a seat opens.
    Waiting,
}

/// How well a bot plays (bots 0.3.0, Skill), lowest first. A bot without
/// one plays at its arena's default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Skill {
    /// 1.
    Easy,
    /// 2.
    Normal,
    /// 3.
    Hard,
    /// 4.
    Expert,
}

impl Skill {
    /// The level of this name.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "easy" => Self::Easy,
            "normal" => Self::Normal,
            "hard" => Self::Hard,
            "expert" => Self::Expert,
            _ => return None,
        })
    }

    /// Its name, as `oss-bot --skill` and the link take it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Easy => "easy",
            Self::Normal => "normal",
            Self::Hard => "hard",
            Self::Expert => "expert",
        }
    }
}

/// How fast and how far a bot takes in the arena (bots 0.4.0, Senses). A
/// bot without them has its arena's default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Senses {
    /// A player's: late, with a reaction time, about a screen around it.
    Human,
    /// The bot at its fastest.
    Machine,
}

impl Senses {
    /// The senses of this name.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "human" => Some(Self::Human),
            "machine" => Some(Self::Machine),
            _ => None,
        }
    }

    /// Their name, as `oss-bot --senses` and the link take it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Machine => "machine",
        }
    }
}

/// An arena's skill levels (`list_bots`' `skills`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skills {
    /// The level a bot without its own plays at.
    pub default: Skill,
    /// The highest a bot gets; a higher one asked for is lowered to it.
    pub max: Skill,
}

impl Default for Skills {
    fn default() -> Self {
        Self {
            default: Skill::Normal,
            max: Skill::Expert,
        }
    }
}

impl Skills {
    /// The level a bot asked for `asked` plays at.
    pub fn of(self, asked: Option<Skill>) -> Skill {
        asked.unwrap_or(self.default).min(self.max)
    }
}

/// An arena's senses (`list_bots`' `senses`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SensesPolicy {
    /// The senses a bot without its own has; `human` when `machine` isn't
    /// allowed.
    pub default: Senses,
    /// Whether the arena allows `machine`.
    pub machine: bool,
}

impl Default for SensesPolicy {
    fn default() -> Self {
        Self {
            default: Senses::Human,
            machine: true,
        }
    }
}

impl SensesPolicy {
    /// The policy as an arena has it: the default is `human` where
    /// `machine` isn't allowed.
    pub fn new(default: Senses, machine: bool) -> Self {
        Self {
            default: if machine { default } else { Senses::Human },
            machine,
        }
    }

    /// The senses a bot asked for `asked` has.
    pub fn of(self, asked: Option<Senses>) -> Senses {
        match asked.unwrap_or(self.default) {
            Senses::Machine if !self.machine => Senses::Human,
            s => s,
        }
    }

    /// What a bot asked for `asked` keeps: `machine` where it isn't
    /// allowed becomes `human`.
    pub fn allowed(self, asked: Option<Senses>) -> Option<Senses> {
        asked.map(|s| self.of(Some(s)))
    }
}

/// One bot as the bot ops show it (spec: Bot entries).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotEntry {
    /// Its name, as it was added.
    pub name: String,
    /// 1 (Warbird) to 8 (Shark).
    pub ship: u8,
    /// `idle`, `roam`, `chase`, `patrol` or `guard`.
    pub behaviour: String,
    /// Its frequency, 0–9999.
    pub team: u16,
    /// 1–9.
    pub priority: u8,
    /// Where it is now.
    pub state: BotState,
    /// The player whose request added it, in lower case.
    pub by: String,
    /// `patrol`'s waypoints, in tiles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<Vec<[u16; 2]>>,
    /// `guard`'s map region.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Since 0.11.0: its own skill; `None` plays at the arena's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<Skill>,
    /// Since 0.12.0: its own senses; `None` has the arena's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub senses: Option<Senses>,
}

/// A team's match size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Match {
    /// The team.
    pub team: u16,
    /// How many players it fields; 0 in a change removes it.
    pub size: u8,
}

/// The zone's bot limits for one arena (bots: Limits).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BotLimits {
    /// The most bots the arena has.
    pub arena: u8,
    /// The most bots the zone has; 0 turns bots off.
    pub zone: u16,
    /// The most bots one player has added, if the zone states one.
    pub player: Option<u16>,
    /// Since 0.11.0: the arena's default and highest skill.
    pub skills: Skills,
    /// Since 0.12.0: the arena's default senses, and whether it allows
    /// `machine`.
    pub senses: SensesPolicy,
}

/// A live arena's bots, as a [`BotWorld`] shows them.
#[derive(Debug, Clone, Default)]
pub struct BotArena {
    /// Its bots, in the order they were added.
    pub bots: Vec<BotEntry>,
    /// Its match sizes, in increasing order of team.
    pub matches: Vec<Match>,
    /// Its pilots (players who are not bots, in a ship) by team.
    pub pilots: Vec<(u16, u32)>,
    /// Its map's region names.
    pub regions: Vec<String>,
    /// The team its spectators are on.
    pub spectator_team: u16,
}

/// One change of a `set_bots`, checked for shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotChange {
    /// `add`: a new bot.
    Add(BotEntry),
    /// `remove`: the bot of this name, compared without regard to case.
    Remove(String),
    /// `remove_all`.
    RemoveAll,
    /// `set`: a bot's new team and priority, and its skill and senses
    /// when given (`Some(None)` puts it back on the arena's default).
    Set {
        /// The bot.
        bot: String,
        /// Its new team.
        team: u16,
        /// Its new priority.
        priority: u8,
        /// Its new skill, if the change has one.
        skill: Option<Option<Skill>>,
        /// Its new senses, if the change has them.
        senses: Option<Option<Senses>>,
    },
    /// `match`: a team's match size, 0 to remove it.
    Match(Match),
}

/// What a `set_bots` that passed its checks does, for [`BotWorld::apply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// The arena's name, in lower case.
    pub arena: String,
    /// The player who asked, in lower case: the one added bots count
    /// against.
    pub by: String,
    /// The changes, in the order given, each checked.
    pub changes: Vec<BotChange>,
    /// The arena's bots afterwards, placed.
    pub bots: Vec<BotEntry>,
    /// The arena's match sizes afterwards.
    pub matches: Vec<Match>,
    /// The bots this request added that are to play now (`joining`).
    pub joining: Vec<String>,
}

/// The zone as the bot ops see it.
pub trait BotWorld: ArenaWorld {
    /// Whether the zone serves the Bots pack; without it the bot ops are
    /// `unknown_op`.
    fn serves_bots(&mut self) -> bool;
    /// The limits for `arena`.
    fn bot_limits(&mut self, arena: &str) -> BotLimits;
    /// The arena's bots, or `None` when it is not live.
    fn bot_arena(&mut self, arena: &str) -> Option<BotArena>;
    /// Every bot in the zone, `(arena, name, by)`, `by` in lower case.
    fn zone_bots(&mut self) -> Vec<(String, String, String)>;
    /// Whether a player the zone knows has this name (bots aside).
    fn name_known(&mut self, name: &str) -> bool;
    /// Makes the changes, all at once; an error leaves the arena as it was.
    fn apply(&mut self, applied: &Applied) -> Result<(), ErrorObj>;
    /// The arena's bots once `applied` is made, as `set_bots` answers them.
    /// By default the placement; a zone that started their programs gives
    /// their real states, so a bot whose program didn't start is `waiting`.
    fn bots_after(&mut self, applied: &Applied) -> Vec<BotEntry> {
        applied.bots.clone()
    }
}

/// A bot op's answer: the `res`, and the `changed` event's `change` when
/// `set_bots` changed an arena (the caller appends it when the arena has a
/// record, [`changed_event`]).
pub struct BotAnswer {
    /// The `res` frame.
    pub res: Frame,
    /// The arena and `{"what": "bots", ...}`, after a `set_bots` that
    /// changed it.
    pub change: Option<(String, String, Value)>,
}

fn err(code: &str, msg: &str) -> ErrorObj {
    ErrorObj::new(code, msg)
}

fn limit(code: &str, msg: &str, limit: &str, index: Option<usize>) -> ErrorObj {
    let mut e = err(code, msg);
    if let Some(i) = index {
        e.extra.insert("index".into(), i.into());
    }
    e.extra.insert("limit".into(), limit.into());
    e
}

fn at(mut e: ErrorObj, index: usize) -> ErrorObj {
    e.extra.insert("index".into(), index.into());
    e
}

// ---- arguments ---------------------------------------------------------------

/// A string of `lo`–`hi` printable ASCII characters.
fn printable(v: &Value, lo: usize, hi: usize) -> Option<String> {
    let s = v.as_str()?;
    ((lo..=hi).contains(&s.len()) && s.bytes().all(|b| (0x20..=0x7e).contains(&b)))
        .then(|| s.to_owned())
}

/// A whole number `lo`–`hi`.
fn whole(v: &Value, lo: u64, hi: u64) -> Option<u64> {
    v.as_u64().filter(|n| (lo..=hi).contains(n))
}

fn route(v: &Value) -> Option<Vec<[u16; 2]>> {
    let list = v.as_array()?;
    if list.is_empty() || list.len() > spec::MAX_WAYPOINTS {
        return None;
    }
    list.iter()
        .map(|w| match w.as_array()?.as_slice() {
            [x, y] => Some([
                whole(x, 0, u64::from(spec::MAX_TILE))? as u16,
                whole(y, 0, u64::from(spec::MAX_TILE))? as u16,
            ]),
            _ => None,
        })
        .collect()
}

fn region(v: &Value) -> Option<String> {
    printable(v, 1, spec::MAX_REGION).filter(|s| !s.starts_with(' ') && !s.ends_with(' '))
}

const BEHAVIOURS: &[&str] = &["idle", "roam", "chase", "patrol", "guard"];

/// A change's `skill`: `None` when left out, `Some(None)` for `default`.
/// Only a level's own name, in lower case.
fn skill_of(o: &Map<String, Value>) -> Option<Option<Option<Skill>>> {
    match o.get("skill") {
        None => Some(None),
        Some(v) => match v.as_str()? {
            "default" => Some(Some(None)),
            s if s == s.to_ascii_lowercase() => Some(Some(Some(Skill::parse(s)?))),
            _ => None,
        },
    }
}

/// A change's `senses`, as [`skill_of`].
fn senses_of(o: &Map<String, Value>) -> Option<Option<Option<Senses>>> {
    match o.get("senses") {
        None => Some(None),
        Some(v) => match v.as_str()? {
            "default" => Some(Some(None)),
            s if s == s.to_ascii_lowercase() => Some(Some(Some(Senses::parse(s)?))),
            _ => None,
        },
    }
}

/// One member of `changes`, with exactly the members its kind lists.
fn change(v: &Value) -> Option<BotChange> {
    let full = v.as_object()?;
    // `add` and `set` may have `skill` (0.11.0) and `senses` (0.12.0); the
    // other kinds never
    let skill = skill_of(full)?;
    let senses = senses_of(full)?;
    let mut o = full.clone();
    o.remove("skill");
    o.remove("senses");
    let extra = o.len() != full.len();
    if extra && !matches!(o.get("do").and_then(Value::as_str), Some("add" | "set")) {
        return None;
    }
    let o = &o;
    let has = |keys: &[&str]| o.len() == keys.len() && keys.iter().all(|k| o.contains_key(*k));
    let team = |k: &str| whole(&o[k], 0, u64::from(spec::MAX_TEAM)).map(|n| n as u16);
    let priority = || whole(&o["priority"], 1, 9).map(|n| n as u8);
    let bot = || printable(&o["bot"], 1, spec::MAX_NAME);
    match o.get("do")?.as_str()? {
        "add" => {
            let behaviour = o.get("behaviour")?.as_str()?;
            if !BEHAVIOURS.contains(&behaviour) {
                return None;
            }
            let base = ["do", "bot", "ship", "behaviour", "team", "priority"];
            let (route, region) = match behaviour {
                "patrol" => {
                    if !has(&[&base[..], &["route"]].concat()) {
                        return None;
                    }
                    (Some(route(&o["route"])?), None)
                }
                "guard" => {
                    if !has(&[&base[..], &["region"]].concat()) {
                        return None;
                    }
                    (None, Some(region(&o["region"])?))
                }
                _ => {
                    if !has(&base) {
                        return None;
                    }
                    (None, None)
                }
            };
            Some(BotChange::Add(BotEntry {
                name: bot()?,
                ship: whole(&o["ship"], 1, 8)? as u8,
                behaviour: behaviour.to_owned(),
                team: team("team")?,
                priority: priority()?,
                state: BotState::Waiting,
                by: String::new(),
                route,
                region,
                skill: skill.flatten(),
                senses: senses.flatten(),
            }))
        }
        "remove" if has(&["do", "bot"]) => Some(BotChange::Remove(bot()?)),
        "remove_all" if has(&["do"]) => Some(BotChange::RemoveAll),
        "set" if has(&["do", "bot", "team", "priority"]) => Some(BotChange::Set {
            bot: bot()?,
            team: team("team")?,
            priority: priority()?,
            skill,
            senses,
        }),
        "match" if has(&["do", "team", "size"]) => Some(BotChange::Match(Match {
            team: team("team")?,
            size: whole(&o["size"], 0, u64::from(spec::MAX_MATCH_SIZE))? as u8,
        })),
        _ => None,
    }
}

/// The op's arguments: the arena's name in lower case, and `set_bots`'s
/// changes.
fn parse_args(op: &str, args: &Map<String, Value>) -> Option<(String, Vec<BotChange>)> {
    let name = arenas::arena_name(args.get("name")?.as_str()?)?;
    if op == "list_bots" {
        return (args.len() == 1).then_some((name, Vec::new()));
    }
    if args.len() != 2 {
        return None;
    }
    let list = args.get("changes")?.as_array()?;
    if list.is_empty() || list.len() > MAX_CHANGES {
        return None;
    }
    let changes = list.iter().map(change).collect::<Option<Vec<_>>>()?;
    Some((name, changes))
}

// ---- answers -------------------------------------------------------------------

/// `list_bots`'s answer for `arena` (its bots and match sizes, `None` when
/// it is not live) for `player`.
fn list_json(
    arena: &str,
    live: Option<(&[BotEntry], &[Match])>,
    limits: BotLimits,
    zone_bots: &[(String, String, String)],
    player: &str,
) -> Value {
    let (bots, matches) = live.unwrap_or((&[], &[]));
    let arena_bots = zone_bots.iter().filter(|b| b.0 == arena).count() as u16;
    let room = spec::room(spec::Limits {
        arena_limit: limits.arena,
        zone_limit: limits.zone,
        player_limit: limits.player,
        arena_bots,
        zone_bots: zone_bots.len() as u16,
        player_bots: 0,
    });
    json!({
        "arena": arena,
        "bots": bots,
        "matches": matches,
        "max": room.max,
        "limits": {"arena": limits.arena, "zone": limits.zone, "player": limits.player},
        "zone_bots": zone_bots.len(),
        "your_bots": zone_bots.iter().filter(|b| b.2 == player).count(),
        "skills": limits.skills,
        "senses": limits.senses,
    })
}

/// Places the arena's bots again (bots: Making room for pilots). `new`
/// marks the bots this request added: `joining` if they play, else
/// `waiting`; the others step aside or come back.
fn place(bots: &mut [BotEntry], new: &[bool], matches: &[Match], pilots: &[(u16, u32)]) {
    let seats: Vec<Seat> = bots
        .iter()
        .map(|b| Seat {
            team: b.team,
            priority: b.priority,
        })
        .collect();
    let play = spec::who_plays(
        &seats,
        |t| matches.iter().find(|m| m.team == t).map(|m| m.size),
        |t| pilots.iter().find(|p| p.0 == t).map_or(0, |p| p.1),
    );
    for ((b, &new), play) in bots.iter_mut().zip(new).zip(play) {
        b.state = match (new, b.state, play) {
            (true, _, true) => BotState::Joining,
            (true, _, false) | (false, BotState::Joining, false) => BotState::Waiting,
            (false, BotState::Playing, false) => BotState::Leaving,
            (false, BotState::Leaving, true) => BotState::Playing,
            (false, s, _) => s,
        };
    }
}

/// The checks of `set_bots`'s step 3, each change against the arena as the
/// changes before it left it; the [`Applied`] or the error, with `index`.
#[allow(clippy::too_many_lines)]
fn check_changes(
    world: &mut dyn BotWorld,
    name: &str,
    player: &str,
    mut arena: BotArena,
    limits: BotLimits,
    zone_bots: &mut Vec<(String, String, String)>,
    changes: Vec<BotChange>,
) -> Result<(Applied, Value), ErrorObj> {
    let mut new = vec![false; arena.bots.len()];
    let (mut added, mut removed, mut set, mut sizes) = (vec![], vec![], vec![], vec![]);
    let spectators = arena.spectator_team;
    let find =
        |bots: &[BotEntry], bot: &str| bots.iter().position(|b| spec::same_name(&b.name, bot));
    for (i, c) in changes.iter().enumerate() {
        let team = match c {
            BotChange::Add(b) => Some(b.team),
            BotChange::Set { team, .. } => Some(*team),
            BotChange::Match(m) => Some(m.team),
            _ => None,
        };
        if team == Some(spectators) {
            return Err(at(
                err("bad_team", "A bot can't join the spectators' team."),
                i,
            ));
        }
        match c {
            BotChange::Add(b) => {
                if limits.zone == 0 {
                    return Err(at(err("bots_off", "This zone has bots turned off."), i));
                }
                let mine = zone_bots.iter().filter(|z| z.2 == player).count() as u16;
                let room = spec::room(spec::Limits {
                    arena_limit: limits.arena,
                    zone_limit: limits.zone,
                    player_limit: limits.player,
                    arena_bots: arena.bots.len() as u16,
                    zone_bots: zone_bots.len() as u16,
                    player_bots: mine,
                });
                if room.add == spec::code::FULL {
                    return Err(limit(
                        "limit_reached",
                        "The arena or the zone has as many bots as it may.",
                        "bots",
                        Some(i),
                    ));
                }
                if room.add == spec::code::YOUR_LIMIT {
                    return Err(limit(
                        "limit_reached",
                        "You have added as many bots as you may.",
                        "bots_per_player",
                        Some(i),
                    ));
                }
                if spec::check_name(&b.name).is_err() {
                    return Err(at(
                        err("name_refused", "That name isn't allowed for a bot."),
                        i,
                    ));
                }
                if world.name_known(&b.name)
                    || zone_bots.iter().any(|z| spec::same_name(&z.1, &b.name))
                {
                    return Err(at(err("name_taken", "A player or a bot has that name."), i));
                }
                if let Some(r) = &b.region
                    && !arena.regions.contains(r)
                {
                    return Err(at(
                        err(
                            "no_such_region",
                            "The arena's map has no region of that name.",
                        ),
                        i,
                    ));
                }
                let mut b = b.clone();
                b.by = player.to_owned();
                // above the highest skill gets the highest, and machine
                // senses where they aren't allowed human: not errors
                b.skill = b.skill.map(|s| s.min(limits.skills.max));
                b.senses = limits.senses.allowed(b.senses);
                added.push(b.name.clone());
                zone_bots.push((name.to_owned(), b.name.clone(), player.to_owned()));
                arena.bots.push(b);
                new.push(true);
            }
            BotChange::Remove(bot) => {
                let Some(k) = find(&arena.bots, bot) else {
                    return Err(at(
                        err("no_such_bot", "The arena has no bot of that name."),
                        i,
                    ));
                };
                let gone = arena.bots.remove(k);
                new.remove(k);
                zone_bots.retain(|z| !(z.0 == name && spec::same_name(&z.1, &gone.name)));
                removed.push(gone.name);
            }
            BotChange::RemoveAll => {
                removed.extend(arena.bots.drain(..).map(|b| b.name));
                new.clear();
                zone_bots.retain(|z| z.0 != name);
            }
            BotChange::Set {
                bot,
                team,
                priority,
                skill,
                senses,
            } => {
                let Some(k) = find(&arena.bots, bot) else {
                    return Err(at(
                        err("no_such_bot", "The arena has no bot of that name."),
                        i,
                    ));
                };
                arena.bots[k].team = *team;
                arena.bots[k].priority = *priority;
                if let Some(s) = skill {
                    arena.bots[k].skill = s.map(|s| s.min(limits.skills.max));
                }
                if let Some(s) = senses {
                    arena.bots[k].senses = limits.senses.allowed(*s);
                }
                set.push(arena.bots[k].name.clone());
            }
            BotChange::Match(m) => {
                let k = arena.matches.iter().position(|x| x.team == m.team);
                match (k, m.size) {
                    (Some(k), 0) => {
                        arena.matches.remove(k);
                    }
                    (None, 0) => {}
                    (Some(k), s) => arena.matches[k].size = s,
                    (None, _) if arena.matches.len() >= spec::MAX_MATCHES => {
                        return Err(limit(
                            "limit_reached",
                            "Eight teams in the arena already have a match size.",
                            "matches",
                            Some(i),
                        ));
                    }
                    (None, _) => {
                        let k = arena.matches.partition_point(|x| x.team < m.team);
                        arena.matches.insert(k, *m);
                    }
                }
                sizes.push(*m);
            }
        }
    }
    place(&mut arena.bots, &new, &arena.matches, &arena.pilots);
    let joining = arena
        .bots
        .iter()
        .zip(&new)
        .filter(|(b, n)| **n && b.state == BotState::Joining)
        .map(|(b, _)| b.name.clone())
        .collect();
    let what = json!({
        "what": "bots",
        "added": added,
        "removed": removed,
        "set": set,
        "matches": sizes,
    });
    Ok((
        Applied {
            arena: name.to_owned(),
            by: player.to_owned(),
            changes,
            bots: arena.bots,
            matches: arena.matches,
            joining,
        },
        what,
    ))
}

/// Answers a bot op (zone-link 0.6.0, Bots), on the game thread.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn answer(
    book: &Book,
    world: &mut dyn BotWorld,
    policy: &OwnerPolicy,
    scopes: &[String],
    in_flight: usize,
    id: &str,
    op: &str,
    binding: &str,
    args: &Map<String, Value>,
) -> BotAnswer {
    let done = |r: Result<Value, ErrorObj>| BotAnswer {
        res: match r {
            Ok(ok) => Frame::Res {
                id: id.to_owned(),
                ok: ok.as_object().cloned(),
                error: None,
            },
            Err(e) => Frame::Res {
                id: id.to_owned(),
                ok: None,
                error: Some(e),
            },
        },
        change: None,
    };
    let fail = |code: &str, msg: &str| done(Err(err(code, msg)));
    if !OPS.contains(&op) || !world.serves_bots() {
        return fail("unknown_op", "This zone does not offer that operation.");
    }
    if !scopes.iter().any(|s| s == SCOPE) {
        return fail("scope_denied", "This zone does not allow arena requests.");
    }
    let Some(player) = world.binding(binding) else {
        return fail("unknown_binding", "This zone has no such binding.");
    };
    let player = player.to_ascii_lowercase();
    let Some((name, changes)) = parse_args(op, args) else {
        return fail(
            "bad_request",
            "Those arguments aren't right for this operation.",
        );
    };
    if !world.arenas().contains(&name) {
        return fail("not_found", "No arena of that name exists.");
    }
    // since 0.28.0 `arena_bots` in the arena's scope (an `active`
    // record's grant included), or zone-wide `zonelink_arenas`; `set_bots`
    // also needs `bots` on `OwnerWrites`, unless the zone-wide group has
    // `arena_bots` or `zonelink_arenas`
    let switch = op == "list_bots"
        || policy.writes.contains(&OWNER_KIND)
        || world.has_global_cap(&player, CAP_ARENAS)
        || world.has_global_cap(&player, "arena_bots");
    let may = super::rights::allows(world, book, op, &name, &player) && switch;
    if !may {
        return fail("forbidden", "Only the arena's owner or staff may do that.");
    }
    if in_flight >= super::ops::MAX_IN_FLIGHT {
        return fail("busy", "Too many requests are in progress; try again.");
    }
    let limits = world.bot_limits(&name);
    let mut zone_bots = world.zone_bots();
    let live = world.bot_arena(&name);
    if op == "list_bots" {
        let list = live
            .as_ref()
            .map(|a| (a.bots.as_slice(), a.matches.as_slice()));
        return done(Ok(list_json(&name, list, limits, &zone_bots, &player)));
    }
    // 1. the arena is live: a suspended or archived one does not run
    // (Arena records), even while it still has players being sent out
    let stopped = book
        .records
        .get(&name)
        .is_some_and(|r| matches!(r.state, State::Suspended | State::Archived));
    let Some(arena) = live.filter(|_| !stopped) else {
        return fail("not_running", "The arena isn't running.");
    };
    // 2. the per-minute limit, shared with the owner writes and feature ops
    let now = world.now();
    let recent = world
        .begun(&name)
        .into_iter()
        .filter(|&t| t + 60 > now)
        .count();
    if recent >= policy.writes_per_minute as usize {
        return done(Err(limit(
            "limit_reached",
            "Too many changes to this arena in a minute; try again soon.",
            "per_minute",
            None,
        )));
    }
    world.begin(&name, now);
    // 3. each change, in order
    let (applied, what) = match check_changes(
        world,
        &name,
        &player,
        arena,
        limits,
        &mut zone_bots,
        changes,
    ) {
        Ok(a) => a,
        Err(e) => return done(Err(e)),
    };
    if let Err(e) = world.apply(&applied) {
        return done(Err(e));
    }
    let bots = world.bots_after(&applied);
    let list = Some((bots.as_slice(), applied.matches.as_slice()));
    let mut a = done(Ok(list_json(&name, list, limits, &zone_bots, &player)));
    a.change = Some((name, player, what));
    a
}

/// What `list_bots` answers for `arena` now, for `player` (lower case),
/// whoever may ask.
pub fn list_now(world: &mut dyn BotWorld, arena: &str, player: &str) -> Value {
    let limits = world.bot_limits(arena);
    let zone_bots = world.zone_bots();
    let live = world.bot_arena(arena);
    let list = live
        .as_ref()
        .map(|a| (a.bots.as_slice(), a.matches.as_slice()));
    list_json(arena, list, limits, &zone_bots, player)
}

/// Appends a `set_bots`'s `changed` event to the log when the arena has a
/// record; gives it, for publishing after the `res`.
pub fn changed_event(
    book: &mut Book,
    arena: &str,
    player: &str,
    change: Value,
    at: u64,
) -> Option<Event> {
    let owner = book.records.get(arena)?.owner.clone();
    let seq = book.log.last().map_or(1, |e| e.seq + 1);
    let event = Event {
        seq,
        at,
        arena: arena.to_owned(),
        kind: Kind::Changed,
        owner,
        by: Some(player.to_owned()),
        reason: None,
        change: Some(change),
    };
    book.log.push(event.clone());
    Some(event)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(v: Value) -> Option<BotChange> {
        change(&v)
    }

    #[test]
    fn changes_are_bounded() {
        let add = json!({"do": "add", "bot": "Swift", "ship": 1, "behaviour": "idle", "team": 0, "priority": 5});
        assert!(one(add.clone()).is_some());
        for (k, v) in [
            ("ship", json!(0)),
            ("ship", json!(9)),
            ("team", json!(10000)),
            ("team", json!(-1)),
            ("team", json!(1.5)),
            ("priority", json!(0)),
            ("priority", json!(true)),
            ("bot", json!("")),
            ("bot", json!("A".repeat(21))),
            ("bot", json!("tab\there")),
            ("behaviour", json!("hunt")),
        ] {
            let mut c = add.clone();
            c[k] = v;
            assert!(one(c).is_none(), "{k}");
        }
        let mut extra = add.clone();
        extra["route"] = json!([[1, 2]]);
        assert!(one(extra).is_none());
        let patrol = json!({"do": "add", "bot": "P", "ship": 1, "behaviour": "patrol", "team": 0, "priority": 5, "route": [[0, 1023]]});
        assert!(one(patrol.clone()).is_some());
        for r in [
            json!([]),
            json!([[0, 1024]]),
            json!([[0]]),
            json!(vec![[1, 1]; 17]),
        ] {
            let mut c = patrol.clone();
            c["route"] = r;
            assert!(one(c).is_none());
        }
        let guard = json!({"do": "add", "bot": "G", "ship": 1, "behaviour": "guard", "team": 0, "priority": 5, "region": "North Base"});
        assert!(one(guard.clone()).is_some());
        for r in [
            json!(" North"),
            json!("North "),
            json!(""),
            json!("x".repeat(33)),
        ] {
            let mut c = guard.clone();
            c["region"] = r;
            assert!(one(c).is_none());
        }
        assert!(one(json!({"do": "remove_all", "bot": "x"})).is_none());
        assert!(one(json!({"do": "match", "team": 0, "size": 17})).is_none());
        assert!(one(json!({"do": "match", "team": 0, "size": 0})).is_some());
    }

    #[test]
    fn placement_states() {
        let bot = |name: &str, priority, state| BotEntry {
            name: name.into(),
            ship: 1,
            behaviour: "idle".into(),
            team: 0,
            priority,
            state,
            by: "p".into(),
            route: None,
            region: None,
            skill: None,
            senses: None,
        };
        let mut bots = vec![
            bot("a", 9, BotState::Playing),
            bot("b", 5, BotState::Leaving),
            bot("c", 1, BotState::Playing),
            bot("d", 7, BotState::Waiting),
        ];
        let m = [Match { team: 0, size: 3 }];
        place(&mut bots, &[false, false, false, true], &m, &[(0, 1)]);
        let s: Vec<BotState> = bots.iter().map(|b| b.state).collect();
        let want = [
            BotState::Playing,
            BotState::Leaving,
            BotState::Leaving,
            BotState::Joining,
        ];
        assert_eq!(s, want);
    }
}
