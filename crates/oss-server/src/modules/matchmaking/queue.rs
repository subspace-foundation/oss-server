//! Queues: their configuration, who is searching, and joining and leaving.

use std::collections::BTreeMap;

use super::{MatchId, Outcome, Status, Waiting, group, lifecycle};
use crate::player::PlayerId;
use crate::time::{TICKS_PER_SECOND, Ticks};
use crate::zone::Zone;

/// Longest queue name, as the spec allows.
pub const MAX_NAME: usize = 16;
/// Longest queue description, as the spec allows.
pub const MAX_DESCRIPTION: usize = 32;
/// Most queues, as the spec's `QUEUES` allows.
pub const MAX_QUEUES: usize = 8;

/// One queue, from `[Queue.<name>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueConf {
    /// Its name, as `?next` takes it.
    pub name: String,
    /// One line for the player.
    pub description: String,
    /// The game mode that plays its matches.
    pub mode: String,
    /// Teams in a match, 2–4.
    pub teams: usize,
    /// Players on a team, 1–8.
    pub size: usize,
    /// The arena its matches are played in.
    pub arena: String,
    /// Whether a player may search alone.
    pub solo: bool,
    /// Whether a group may search.
    pub groups: bool,
    /// The rating group its results count towards.
    pub rating_group: String,
    /// Ticks a match may last; `None` for no limit.
    pub time_limit: Option<u64>,
    /// The first frequency its matches use.
    pub freq_base: u16,
}

/// Zone-wide limits, from `[Matchmaking]`, in ticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// To get to the arena.
    pub arrive: u64,
    /// For the ready check.
    pub ready: u64,
    /// The countdown.
    pub countdown: u64,
    /// For a lagged-out player to `?return`.
    pub ret: u64,
    /// Until a group invite lapses.
    pub invite: u64,
    /// The largest group.
    pub max_group: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            arrive: 30 * TICKS_PER_SECOND,
            ready: 30 * TICKS_PER_SECOND,
            countdown: 5 * TICKS_PER_SECOND,
            ret: 30 * TICKS_PER_SECOND,
            invite: 60 * TICKS_PER_SECOND,
            max_group: 8,
        }
    }
}

/// Everything the module keeps, as a zone resource.
#[derive(Default)]
pub(crate) struct State {
    pub queues: Vec<QueueConf>,
    /// Entries searching in each queue, in the order of `queues`.
    pub waiting: Vec<Vec<Waiting>>,
    pub settings: Settings,
    pub groups: group::Groups,
    pub matches: BTreeMap<MatchId, lifecycle::Match>,
    pub next_match: MatchId,
}

pub(crate) fn st(zone: &mut Zone) -> &mut State {
    zone.res.get_or_default::<State>()
}

fn secs(zone: &Zone, key: &str, default: i32) -> u64 {
    let v = zone.cfg.global().get_int("Matchmaking", key, default);
    v.max(0) as u64 * TICKS_PER_SECOND
}

/// Reads `[Matchmaking]` and every `[Queue.<name>]` it lists.
pub(crate) fn load_config(zone: &mut Zone) {
    let settings = Settings {
        arrive: secs(zone, "ArriveSeconds", 30),
        ready: secs(zone, "ReadySeconds", 30),
        countdown: secs(zone, "CountdownSeconds", 5),
        ret: secs(zone, "ReturnSeconds", 30),
        invite: secs(zone, "InviteSeconds", 60),
        max_group: zone
            .cfg
            .global()
            .get_int("Matchmaking", "MaxGroupSize", 8)
            .clamp(1, 8) as usize,
    };
    let list = zone
        .cfg
        .global()
        .get("Matchmaking", "Queues")
        .unwrap_or("")
        .to_owned();
    let mut queues: Vec<QueueConf> = Vec::new();
    for name in list.split([',', ' ', '\t']).filter(|n| !n.is_empty()) {
        match read_queue(zone, name) {
            Ok(q) if queues.iter().any(|o| o.name.eq_ignore_ascii_case(&q.name)) => {
                tracing::warn!(target: "matchmaking", queue = name, "queue listed twice; ignored");
            }
            Ok(_) if queues.len() == MAX_QUEUES => {
                tracing::warn!(target: "matchmaking", queue = name, "more than 8 queues; ignored");
            }
            Ok(q) => queues.push(q),
            Err(why) => {
                tracing::warn!(target: "matchmaking", queue = name, why, "queue ignored");
            }
        }
    }
    let s = st(zone);
    s.waiting = vec![Vec::new(); queues.len()];
    s.queues = queues;
    s.settings = settings;
}

fn read_queue(zone: &Zone, name: &str) -> Result<QueueConf, &'static str> {
    if name.len() > MAX_NAME {
        return Err("name longer than 16 bytes");
    }
    let g = zone.cfg.global();
    let sec = format!("Queue.{name}");
    let teams = g.get_int(&sec, "Teams", 2);
    let size = g.get_int(&sec, "TeamSize", 1);
    if !(2..=4).contains(&teams) {
        return Err("Teams must be 2 to 4");
    }
    if !(1..=8).contains(&size) || teams * size > 16 {
        return Err("TeamSize must be 1 to 8, and at most 16 players in all");
    }
    let solo = g.get_int(&sec, "Solo", 1) != 0;
    let groups = g.get_int(&sec, "Groups", 1) != 0;
    if !solo && !groups {
        return Err("a queue must take solo players, groups or both");
    }
    let mut description = g.get(&sec, "Description").unwrap_or("").to_owned();
    while description.len() > MAX_DESCRIPTION {
        description.pop();
    }
    let limit = g.get_int(&sec, "TimeLimitSeconds", 0).max(0) as u64;
    Ok(QueueConf {
        name: name.to_owned(),
        description,
        mode: g
            .get(&sec, "Mode")
            .unwrap_or(super::team_versus::NAME)
            .to_ascii_lowercase(),
        teams: teams as usize,
        size: size as usize,
        arena: g.get(&sec, "Arena").unwrap_or(name).to_owned(),
        solo,
        groups,
        rating_group: g.get(&sec, "RatingGroup").unwrap_or(name).to_owned(),
        time_limit: (limit > 0).then_some(limit * TICKS_PER_SECOND),
        freq_base: g.get_int(&sec, "FreqBase", 100).clamp(0, 9000) as u16,
    })
}

/// The configured queues, in order.
pub fn queues(zone: &mut Zone) -> Vec<QueueConf> {
    st(zone).queues.clone()
}

pub(crate) fn find(zone: &mut Zone, name: &str) -> Option<usize> {
    st(zone)
        .queues
        .iter()
        .position(|q| q.name.eq_ignore_ascii_case(name))
}

fn names(zone: &mut Zone) -> String {
    let n: Vec<String> = st(zone).queues.iter().map(|q| q.name.clone()).collect();
    if n.is_empty() {
        "none".to_owned()
    } else {
        n.join(", ")
    }
}

fn name_of(zone: &Zone, p: PlayerId) -> String {
    zone.players
        .get(p)
        .map(|x| x.name.clone())
        .unwrap_or_default()
}

pub(crate) fn tell(zone: &mut Zone, p: PlayerId, text: &str) {
    super::super::chat::message(zone, p, text);
}

/// Starts a search in `queue` for the player, or their whole group.
pub fn join(zone: &mut Zone, player: PlayerId, queue: &str) -> Outcome {
    let Some(qi) = find(zone, queue) else {
        let list = names(zone);
        return Outcome::new(
            Status::UnknownQueue,
            format!("No queue named {queue}. Queues: {list}."),
        );
    };
    let q = st(zone).queues[qi].clone();
    if super::mode_of(zone, &q.mode).is_none() {
        return Outcome::new(
            Status::Refused,
            format!("The {} queue's game mode isn't running.", q.name),
        );
    }
    let members = group::of(zone, player).unwrap_or_else(|| vec![player]);
    if members.len() > 1 {
        if !q.groups {
            return Outcome::new(
                Status::NotAllowed,
                format!("The {} queue doesn't take groups.", q.name),
            );
        }
        if members.len() > q.size {
            return Outcome::new(
                Status::NotAllowed,
                format!(
                    "Your group of {} is larger than a {} team ({}).",
                    members.len(),
                    q.name,
                    q.size
                ),
            );
        }
    } else if !q.solo {
        return Outcome::new(
            Status::NotAllowed,
            format!("The {} queue is for groups only.", q.name),
        );
    }
    let holds = super::hold_hooks(zone);
    for &m in &members {
        if lifecycle::match_of(zone, m).is_some() {
            let who = if m == player {
                "You're".to_owned()
            } else {
                format!("{} is", name_of(zone, m))
            };
            return Outcome::new(Status::Already, format!("{who} already in a match."));
        }
        let name = name_of(zone, m);
        if st(zone).matches.values().any(|x| x.awaits(&name)) {
            return Outcome::new(
                Status::Already,
                format!("{name} has a match to ?return to."),
            );
        }
        let left = holds.hold_left(zone, &name);
        if left > 0 {
            let who = if m == player { "You" } else { name.as_str() };
            return Outcome::new(
                Status::Hold,
                format!("{who} may search again in {}.", clock(left)),
            );
        }
    }
    if st(zone).waiting[qi]
        .iter()
        .any(|w| w.players.contains(&player))
    {
        return Outcome::new(
            Status::Already,
            format!("Already searching for a {} match.", q.name),
        );
    }
    let now = zone.now();
    st(zone).waiting[qi].push(Waiting {
        players: members.clone(),
        since: now,
    });
    let me = name_of(zone, player);
    for &m in members.iter().filter(|&&m| m != player) {
        tell(
            zone,
            m,
            &format!("{me} started your group's search for a {} match.", q.name),
        );
    }
    super::emit(zone, |e, z| e.queues_changed(z));
    Outcome::new(
        Status::Ok,
        format!("Searching for a {} match. Type ?cancel to stop.", q.name),
    )
}

/// Stops the player's searches: in `queue`, or in every queue for `None`.
pub fn leave(zone: &mut Zone, player: PlayerId, queue: Option<&str>) -> Outcome {
    let only = match queue {
        Some(q) => match find(zone, q) {
            Some(i) => Some(i),
            None => {
                let list = names(zone);
                return Outcome::new(
                    Status::UnknownQueue,
                    format!("No queue named {q}. Queues: {list}."),
                );
            }
        },
        None => None,
    };
    let mut left: Vec<String> = Vec::new();
    let mut others: Vec<PlayerId> = Vec::new();
    {
        let s = st(zone);
        for (i, w) in s.waiting.iter_mut().enumerate() {
            if only.is_some_and(|o| o != i) {
                continue;
            }
            let before = w.len();
            w.retain(|e| {
                if e.players.contains(&player) {
                    others.extend(e.players.iter().copied().filter(|&p| p != player));
                    false
                } else {
                    true
                }
            });
            if w.len() != before {
                left.push(s.queues[i].name.clone());
            }
        }
    }
    if left.is_empty() {
        return Outcome::new(Status::NotQueued, "You aren't searching for a match there.");
    }
    others.sort();
    others.dedup();
    let me = name_of(zone, player);
    let list = left.join(", ");
    for o in others {
        tell(
            zone,
            o,
            &format!("{me} stopped your group's search: {list}."),
        );
    }
    super::emit(zone, |e, z| e.queues_changed(z));
    Outcome::new(Status::Ok, format!("Stopped searching: {list}."))
}

/// Takes every entry holding any of `players` out of every queue. Returns
/// whether any was taken.
pub(crate) fn drop_entries(zone: &mut Zone, players: &[PlayerId]) -> bool {
    let mut any = false;
    for w in st(zone).waiting.iter_mut() {
        let before = w.len();
        w.retain(|e| !e.players.iter().any(|p| players.contains(p)));
        any |= w.len() != before;
    }
    any
}

/// Puts an entry back in its queue at its old place.
pub(crate) fn requeue(zone: &mut Zone, qi: usize, entry: Waiting) {
    let s = st(zone);
    let Some(w) = s.waiting.get_mut(qi) else {
        return;
    };
    let at = w.partition_point(|e| e.since <= entry.since);
    w.insert(at, entry);
}

/// The receiving player's state in a queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueState {
    /// Not in it.
    None,
    /// Searching.
    Searching,
    /// Playing a match from it.
    Playing,
}

/// One queue, as a player sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueView {
    /// Its name.
    pub name: String,
    /// Its description.
    pub description: String,
    /// Whether a player may search alone.
    pub solo: bool,
    /// Whether a group may search.
    pub groups: bool,
    /// Players searching now, group members included.
    pub queued: u16,
    /// The player's state in it.
    pub state: QueueState,
    /// Seconds the player has searched, while searching.
    pub wait: u16,
}

/// Every queue as `player` sees it, and their hold in seconds.
pub fn view(zone: &mut Zone, player: PlayerId) -> (Vec<QueueView>, u32) {
    let now = zone.now();
    let playing = lifecycle::match_of(zone, player).and_then(|id| lifecycle::queue_of(zone, id));
    let s = st(zone);
    let out = s
        .queues
        .iter()
        .zip(&s.waiting)
        .enumerate()
        .map(|(i, (q, w))| {
            let mine = w.iter().find(|e| e.players.contains(&player));
            let state = if playing == Some(i) {
                QueueState::Playing
            } else if mine.is_some() {
                QueueState::Searching
            } else {
                QueueState::None
            };
            QueueView {
                name: q.name.clone(),
                description: q.description.clone(),
                solo: q.solo,
                groups: q.groups,
                queued: w.iter().map(|e| e.players.len()).sum::<usize>().min(0xFFFF) as u16,
                state,
                wait: mine.map_or(0, |e| {
                    ((now.0.saturating_sub(e.since.0)) / TICKS_PER_SECOND).min(0xFFFF) as u16
                }),
            }
        })
        .collect();
    let name = name_of(zone, player);
    let hold = super::hold_hooks(zone).hold_left(zone, &name);
    (out, hold)
}

/// Makes every match the queues can fill now.
pub(crate) fn run_matching(zone: &mut Zone) {
    let matcher = super::matcher_hook(zone);
    let ratings = super::ratings(zone);
    let now = zone.now();
    let count = st(zone).queues.len();
    for qi in 0..count {
        // at most a few matches a queue a second, so one pass stays short
        for _ in 0..8 {
            let (q, waiting) = {
                let s = st(zone);
                (s.queues[qi].clone(), s.waiting[qi].clone())
            };
            if waiting.iter().map(|e| e.players.len()).sum::<usize>() < q.teams * q.size {
                break;
            }
            let rated: Vec<Vec<Option<u16>>> = waiting
                .iter()
                .map(|e| {
                    e.players
                        .iter()
                        .map(|&p| {
                            let n = name_of(zone, p);
                            ratings.rating(zone, &n, &q.rating_group)
                        })
                        .collect()
                })
                .collect();
            let Some(pick) = matcher.pick(now, q.teams, q.size, &waiting, &rated) else {
                break;
            };
            if !valid_pick(&pick, &waiting, q.teams, q.size) {
                tracing::warn!(target: "matchmaking", queue = q.name, "matcher gave an invalid pick");
                break;
            }
            let teams: Vec<Vec<Waiting>> = pick
                .iter()
                .map(|t| t.iter().map(|&i| waiting[i].clone()).collect())
                .collect();
            let everyone: Vec<PlayerId> = teams
                .iter()
                .flatten()
                .flat_map(|e| e.players.iter().copied())
                .collect();
            drop_entries(zone, &everyone);
            lifecycle::create(zone, qi, teams);
            super::emit(zone, |e, z| e.queues_changed(z));
        }
    }
}

fn valid_pick(pick: &[Vec<usize>], waiting: &[Waiting], teams: usize, size: usize) -> bool {
    if pick.len() != teams {
        return false;
    }
    let mut seen = vec![false; waiting.len()];
    for t in pick {
        let mut n = 0;
        for &i in t {
            if i >= waiting.len() || seen[i] {
                return false;
            }
            seen[i] = true;
            n += waiting[i].players.len();
        }
        if n != size {
            return false;
        }
    }
    true
}

/// `75` as `1:15`.
pub(crate) fn clock(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// The tick `ticks` after `now`.
pub(crate) fn after(now: Ticks, ticks: u64) -> Ticks {
    Ticks(now.0.saturating_add(ticks))
}
