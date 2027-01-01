//! NPC music: an NPC's `[music]` tracks, played from its encounter's events
//! as [`CUE`](oss_proto::ext::cues::Cue)s of kind `music` on the `pack_idx`
//! of the NPC's pack (npc 0.40.0, "Music"; pack-cues 0.1.0).
//!
//! - **When.** `engage` loops on the encounter engaging, phase entry *n* on
//!   the NPC entering phase *n*, and `enrage` on the soft enrage (the hard
//!   one sends nothing new). `victory` plays once on the defeat; with no
//!   `victory` track the defeat sends `stop`, as a reset does. A key with no
//!   track sends nothing, so the track already playing goes on. An
//!   `encounter` event that only reports a `set_encounter_open` setting
//!   sends nothing, and only an NPC with an `[encounter]` has these events.
//! - **To whom.** The encounter's audience: the players of its `engaged`
//!   event, and each player whose hit that isn't `blocked` lands while it is
//!   engaged, among those who hold the pack and were granted `pack_cues`
//!   ([`extension::can_cue`]). One who joins while a fight loop plays is sent
//!   it. A death keeps the music. One who leaves the arena or spectates is
//!   sent `stop` if they are a listener, and, if they were one, the current
//!   loop again once they are back in the arena in a ship while the
//!   encounter is engaged (of several encounters of the pack, only the
//!   latest loop). The defeat's `victory` goes to the audience in the arena
//!   and not spectating. A quest's `music` reaching one who is away means
//!   no loop is given back to them, unless a newer loop of the encounter was
//!   due or waiting for them when they went. One who leaves the zone is forgotten, so a player
//!   given their id later is no one's audience.
//! - **Despawns and dropped worlds.** An NPC removed without a death
//!   ([`gone`]), or its world going ([`gone_all`]), ends its encounter at
//!   once: `stop` to its listeners, its waiting loops dropped.
//! - **Listeners.** A `stop` (with an empty name) goes only to a player the
//!   encounter sent a fight loop that no later music cue of the pack has
//!   replaced: its own `stop` or `victory`, another encounter's cue, or a
//!   quest `music` action's ([`replaced`]). So an NPC with no fight track
//!   never sends `stop`, nor does an encounter whose `stop` a newer cue of
//!   the pack, due or waiting, would silence.
//! - **Timing.** Each player is sent at most one cue an encounter a tick:
//!   the last the rules give, in the engine's event order. Cues are paced
//!   as [`extension::send_cue`] paces them, [`extension::CUES_PER_SECOND`]
//!   a second for a player and pack: a cue due sooner waits, and when the
//!   pace allows only the latest waiting one is sent ([`flush`], wherever
//!   the player is by then), though a `stop` never takes a waiting fight
//!   loop's place. If that loop is then dropped, the `stop` it stood in for
//!   goes after all, and so does a `stop` that gave way to a loop due that
//!   tick, which the player leaving or spectating drops. A reset or a defeat, or the player leaving the arena or
//!   spectating, drops a loop of that encounter still waiting for them. The
//!   encounters of one pack share its one track: a later encounter's cue
//!   replaces an earlier's.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use oss_npc::engine::Event;
use oss_proto::ext::cues::{Cue, CueKind, CueOp};

use crate::arena::ArenaId;
use crate::player::PlayerId;
use crate::zone::Zone;

use super::super::extension;
use super::dialogue;
use super::world::ArenaNpcs;

/// An NPC's `[music]`: names of tracks in its pack's client half.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MusicDef {
    /// Looped on the engage.
    pub engage: Option<String>,
    /// Looped on the soft enrage.
    pub enrage: Option<String>,
    /// Played once on the defeat.
    pub victory: Option<String>,
    /// Entry *n* (counted from 1) looped on entering phase *n*.
    pub phase: Vec<String>,
}

/// The `[music]` of each NPC file of `files` that has one, by NPC id.
pub fn defs(files: &BTreeMap<String, String>) -> BTreeMap<String, MusicDef> {
    files
        .iter()
        .filter(|(path, _)| path.starts_with("server/npcs/") && path.ends_with(".npc.toml"))
        .filter_map(|(_, text)| {
            let t: toml::Table = text.parse().ok()?;
            let id = t.get("id")?.as_str()?.to_owned();
            let m = t.get("music")?.as_table()?;
            let track = |k: &str| {
                m.get(k)
                    .and_then(toml::Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            };
            let phase = m
                .get("phase")
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            Some((
                id,
                MusicDef {
                    engage: track("engage"),
                    enrage: track("enrage"),
                    victory: track("victory"),
                    phase,
                },
            ))
        })
        .collect()
}

/// One engaged encounter of an NPC with `[music]`.
#[derive(Debug)]
struct Encounter {
    /// The NPC's pack.
    pack: String,
    /// Its `[music]`.
    def: MusicDef,
    /// Its audience.
    audience: BTreeSet<PlayerId>,
    /// Those of it out of the arena or spectating, each with whether they
    /// were a listener (or had its loop due or waiting) when they went.
    away: BTreeMap<PlayerId, bool>,
    /// The fight loop playing, if any.
    current: Option<String>,
    /// When `current` was set, in [`ArenaMusic::seq`]'s count.
    since: u64,
}

/// An arena's NPC music.
#[derive(Debug)]
pub struct ArenaMusic {
    arena: ArenaId,
    defs: BTreeMap<String, MusicDef>,
    /// Engaged encounters, by NPC.
    encounters: BTreeMap<usize, Encounter>,
    /// This tick's cues, in the engine's event order: one each encounter
    /// and player, the last the rules gave.
    due: Vec<(usize, PlayerId, String, Cue)>,
    /// Encounters that ended this tick, for [`tick`] to send their last cue.
    ending: Vec<Ending>,
    /// Counts fight loop changes, so the latest of several can be told.
    seq: u64,
}

impl ArenaMusic {
    /// For `arena`, whose NPCs' `[music]` is `defs`.
    pub fn new(arena: ArenaId, defs: BTreeMap<String, MusicDef>) -> Self {
        ArenaMusic {
            arena,
            defs,
            encounters: BTreeMap::new(),
            due: Vec::new(),
            ending: Vec::new(),
            seq: 0,
        }
    }

    /// Makes `cue` the one encounter `n` sends `p` this tick, after any
    /// other cue due this tick.
    fn queue(&mut self, n: usize, p: PlayerId, pack: &str, cue: Cue) {
        self.unqueue(n, p);
        self.due.push((n, p, pack.to_owned(), cue));
    }

    /// Takes back what encounter `n` was to send `p` this tick.
    fn unqueue(&mut self, n: usize, p: PlayerId) {
        self.due.retain(|(m, q, _, _)| (*m, *q) != (n, p));
    }

    /// Takes back every cue NPC `n` was to send `to` this tick, and returns
    /// those of them one was a fight loop for. Cues to anyone else stay: an
    /// encounter of `n` that engaged again in the same step sends them.
    fn take_due_loops(&mut self, n: usize, to: &BTreeSet<PlayerId>) -> BTreeSet<PlayerId> {
        let looped = self
            .due
            .iter()
            .filter(|(m, p, _, c)| *m == n && to.contains(p) && c.op == CueOp::Loop)
            .map(|(_, p, _, _)| *p)
            .collect();
        self.due.retain(|(m, p, _, _)| *m != n || !to.contains(p));
        looped
    }

    /// Whether a cue of `pack` from an encounter other than `n` is due for
    /// `p` this tick.
    fn other_due(&self, n: usize, p: PlayerId, pack: &str) -> bool {
        self.due
            .iter()
            .any(|(m, q, k, _)| *m != n && *q == p && k == pack)
    }

    /// Forgets player `p`, who left the zone: a player given their id later
    /// is no one's audience.
    pub fn forget(&mut self, p: PlayerId) {
        for e in self.encounters.values_mut() {
            e.audience.remove(&p);
            e.away.remove(&p);
        }
        self.due.retain(|(_, q, _, _)| *q != p);
        for e in &mut self.ending {
            e.audience.retain(|q| *q != p);
        }
    }
}

/// Who last sent a player music for a pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// A fight loop of the encounter of NPC `npc` in `arena`.
    Loop(ArenaId, usize),
    /// A quest's `music`: it replaced the NPCs' music of the pack, so no
    /// encounter gives its loop back to a player it reached while away.
    Quest,
    /// Anything else: a `stop`, a `victory`.
    Other,
}

/// A player's music, by pack id: who sent the last cue, and the cue waiting
/// for the pace.
#[derive(Debug, Default)]
struct PlayerMusic {
    last: HashMap<String, Source>,
    waiting: HashMap<String, (Cue, Source)>,
}

/// The players some cue waits for, wherever they are: [`flush`] visits only
/// these.
#[derive(Debug, Default)]
struct Waiting(BTreeSet<PlayerId>);

fn play(op: CueOp, name: &str) -> Cue {
    Cue {
        version: 0,
        op,
        kind: CueKind::Music,
        name: name.to_owned(),
    }
}

fn stop() -> Cue {
    play(CueOp::Stop, "")
}

/// The engine pid `pid` as a player.
fn player(pid: i64) -> Option<PlayerId> {
    u16::try_from(pid).ok().map(PlayerId)
}

/// Acts on one of NPC `n`'s events; the cues go out in [`tick`].
pub fn on_event(st: &mut ArenaNpcs, n: usize, ev: &Event) {
    match ev.ev {
        "encounter" => {
            // a `set_encounter_open` setting's report, not a change of state
            if !ev.get("late_join").is_null() {
                return;
            }
            match ev.get("state").as_str() {
                Some("engaged") => engaged(st, n, ev),
                Some("defeated") => ended(st, n, true),
                Some("resetting") => ended(st, n, false),
                _ => {}
            }
        }
        "phase" => {
            let k = ev.get("phase").as_int().unwrap_or(0);
            let track = st.music.encounters.get(&n).and_then(|e| {
                let i = usize::try_from(k).ok()?.checked_sub(1)?;
                e.def.phase.get(i).cloned()
            });
            if let Some(t) = track {
                fight(st, n, t);
            }
        }
        "enrage" if ev.get("stage").as_str() == Some("soft") => {
            if let Some(t) = st
                .music
                .encounters
                .get(&n)
                .and_then(|e| e.def.enrage.clone())
            {
                fight(st, n, t);
            }
        }
        "hit" if ev.get("kind").as_str() != Some("blocked") => {
            let Some(p) = ev.get("pid").as_int().and_then(player) else {
                return;
            };
            let Some(e) = st.music.encounters.get_mut(&n) else {
                return;
            };
            if e.audience.insert(p)
                && let Some(t) = e.current.clone()
            {
                let pack = e.pack.clone();
                st.music.queue(n, p, &pack, play(CueOp::Loop, &t));
            }
        }
        _ => {}
    }
}

/// The encounter of NPC `n` engaged: its audience is the event's players.
fn engaged(st: &mut ArenaNpcs, n: usize, ev: &Event) {
    let Some(def) = st
        .at
        .get(&n)
        .and_then(|(id, _)| st.music.defs.get(id))
        .cloned()
    else {
        return;
    };
    let audience = ev
        .get("players")
        .as_list()
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_int().and_then(player))
        .collect();
    let pack = dialogue::npc_pack(st, n);
    let current = def.engage.clone();
    st.music.encounters.insert(
        n,
        Encounter {
            pack,
            def,
            audience,
            away: BTreeMap::new(),
            current: None,
            since: 0,
        },
    );
    if let Some(t) = current {
        fight(st, n, t);
    }
}

/// Encounter `n` loops `track` now, for its audience.
fn fight(st: &mut ArenaNpcs, n: usize, track: String) {
    st.music.seq += 1;
    let seq = st.music.seq;
    let Some(e) = st.music.encounters.get_mut(&n) else {
        return;
    };
    e.current = Some(track.clone());
    e.since = seq;
    let pack = e.pack.clone();
    let to: Vec<PlayerId> = e.audience.iter().copied().collect();
    for p in to {
        st.music.queue(n, p, &pack, play(CueOp::Loop, &track));
    }
}

/// Encounter `n` ended: defeated (`won`) or reset. Its cues are made in
/// [`tick`], which knows who is away and who listens.
fn ended(st: &mut ArenaNpcs, n: usize, won: bool) {
    if let Some(e) = st.music.encounters.remove(&n) {
        st.music.ending.push(Ending {
            npc: n,
            victory: if won { e.def.victory } else { None },
            pack: e.pack,
            audience: e.audience.into_iter().collect(),
        });
    }
}

/// NPC `n` was removed without a death (a despawn): its encounter ends now,
/// with a `stop` to its listeners.
pub fn gone(zone: &mut Zone, st: &mut ArenaNpcs, n: usize) {
    // a tick's cues are made and sent within the NPC step, and a despawn
    // (a command, a quest's action, a world dropped) comes between steps,
    // so no loop of it is due here: dropping one would need [`owed`], as the
    // ending path in [`tick`] has
    debug_assert!(
        st.music.due.iter().all(|(m, _, _, _)| *m != n),
        "a despawn inside the NPC step"
    );
    st.music.due.retain(|(m, _, _, _)| *m != n);
    if let Some(e) = st.music.encounters.remove(&n) {
        let audience: Vec<PlayerId> = e.audience.into_iter().collect();
        stop_now(zone, &st.music, n, &e.pack, &audience);
    }
}

/// The world is going (a rebuild, a drop, an unload): every encounter ends
/// now, with a `stop` to its listeners, and nothing of it stays due or
/// waiting.
pub fn gone_all(zone: &mut Zone, st: &mut ArenaNpcs) {
    let ns: Vec<usize> = st.music.encounters.keys().copied().collect();
    for n in ns {
        gone(zone, st, n);
    }
    for e in std::mem::take(&mut st.music.ending) {
        st.music.due.retain(|(m, _, _, _)| *m != e.npc);
        stop_now(zone, &st.music, e.npc, &e.pack, &e.audience);
    }
    st.music.due.clear();
}

/// Drops encounter `n`'s loops waiting for `audience`, and sends `stop` to
/// those of it who listen.
fn stop_now(zone: &mut Zone, music: &ArenaMusic, n: usize, pack: &str, audience: &[PlayerId]) {
    for &p in audience {
        let owed = drop_waiting(zone, music, n, p, pack);
        if stops(zone, music, n, p, pack) || owed.is_some() {
            deliver(zone, p, pack, stop(), Source::Other);
        }
    }
}

/// An encounter that ended this tick.
#[derive(Debug)]
struct Ending {
    npc: usize,
    pack: String,
    audience: Vec<PlayerId>,
    victory: Option<String>,
}

/// Whether `p` is in `arena` and not spectating.
fn present(zone: &Zone, arena: ArenaId, p: PlayerId) -> bool {
    zone.players
        .get(p)
        .is_some_and(|x| x.arena == Some(arena) && !x.ship.is_spec())
}

/// Whether encounter `n` of `arena` sent `p` the last music cue of `pack`,
/// a fight loop.
fn listens(zone: &Zone, arena: ArenaId, n: usize, p: PlayerId, pack: &str) -> bool {
    zone.players
        .get(p)
        .and_then(|x| x.ext.get::<PlayerMusic>())
        .and_then(|m| m.last.get(pack))
        == Some(&Source::Loop(arena, n))
}

/// Who sent `p` their last cue of `pack`, if anyone.
fn last(zone: &Zone, p: PlayerId, pack: &str) -> Option<Source> {
    zone.players
        .get(p)
        .and_then(|x| x.ext.get::<PlayerMusic>())
        .and_then(|m| m.last.get(pack))
        .copied()
}

/// Records `source` as who sent `p` their last cue of `pack`.
fn set_last(zone: &mut Zone, p: PlayerId, pack: &str, source: Source) {
    if let Some(m) = zone
        .players
        .get_mut(p)
        .and_then(|x| x.ext.get_mut::<PlayerMusic>())
    {
        m.last.insert(pack.to_owned(), source);
    }
}

/// The source of the cue of `pack` waiting for `p`, if any.
fn waiting(zone: &Zone, p: PlayerId, pack: &str) -> Option<Source> {
    zone.players
        .get(p)
        .and_then(|x| x.ext.get::<PlayerMusic>())
        .and_then(|m| m.waiting.get(pack))
        .map(|(_, s)| *s)
}

/// Whether encounter `n` is to send `p` a `stop` for `pack`: `p` listens,
/// and no newer cue of the pack, from another encounter, is due or waiting
/// (call after dropping `n`'s own waiting loop).
fn stops(zone: &Zone, music: &ArenaMusic, n: usize, p: PlayerId, pack: &str) -> bool {
    listens(zone, music.arena, n, p, pack)
        && !music.other_due(n, p, pack)
        && waiting(zone, p, pack).is_none()
}

/// Drops a loop of encounter `n` waiting for `p`, and returns the
/// encounter that then owes `p` a `stop`, if any ([`owed`]).
fn drop_waiting(
    zone: &mut Zone,
    music: &ArenaMusic,
    n: usize,
    p: PlayerId,
    pack: &str,
) -> Option<usize> {
    let arena = music.arena;
    let m = zone
        .players
        .get_mut(p)
        .and_then(|x| x.ext.get_mut::<PlayerMusic>())?;
    if !m
        .waiting
        .get(pack)
        .is_some_and(|(_, s)| *s == Source::Loop(arena, n))
    {
        return None;
    }
    m.waiting.remove(pack);
    owed(zone, music, n, p, pack)
}

/// After a loop of encounter `n` for `p` was dropped, waiting or due: if
/// that leaves `p` on the loop of another encounter of the arena that has
/// ended or that `p` left (whose `stop` gave way to the loop dropped), with
/// nothing else of the pack due or waiting, that encounter owes `p` a
/// `stop`.
fn owed(zone: &Zone, music: &ArenaMusic, n: usize, p: PlayerId, pack: &str) -> Option<usize> {
    let Some(Source::Loop(a, k)) = last(zone, p, pack) else {
        return None;
    };
    let over = music
        .encounters
        .get(&k)
        .is_none_or(|e| e.away.contains_key(&p));
    let due = music.due.iter().any(|(_, q, c, _)| *q == p && c == pack);
    (a == music.arena && k != n && over && !due && waiting(zone, p, pack).is_none()).then_some(k)
}

/// A quest's `music` was sent `p` for `pack`: it replaces any NPC's music
/// of the pack, so no encounter listens, and a cue waiting goes.
pub fn replaced(zone: &mut Zone, p: PlayerId, pack: &str) {
    if let Some(m) = zone
        .players
        .get_mut(p)
        .and_then(|x| x.ext.get_mut::<PlayerMusic>())
    {
        m.last.insert(pack.to_owned(), Source::Quest);
        m.waiting.remove(pack);
    }
}

/// Player `p` left the zone: no cue waits for them any more.
pub fn disconnected(zone: &mut Zone, p: PlayerId) {
    if let Some(w) = zone.res.get_mut::<Waiting>() {
        w.0.remove(&p);
    }
}

/// Sends `cue` to `p` for `pack` now if the pace allows, else leaves it
/// waiting in place of any cue already waiting; but a `stop` never takes
/// the place of a fight loop waiting, which is newer.
fn deliver(zone: &mut Zone, p: PlayerId, pack: &str, cue: Cue, source: Source) {
    if !extension::can_cue(zone, p, pack) {
        return;
    }
    let room = extension::cue_room(zone, p, pack);
    let Some(x) = zone.players.get_mut(p) else {
        return;
    };
    if x.ext.get::<PlayerMusic>().is_none() {
        x.ext.insert(PlayerMusic::default());
    }
    if !room {
        if let Some(m) = x.ext.get_mut::<PlayerMusic>() {
            let loop_waits = m
                .waiting
                .get(pack)
                .is_some_and(|(_, s)| matches!(s, Source::Loop(..)));
            if cue.op != CueOp::Stop || !loop_waits {
                m.waiting.insert(pack.to_owned(), (cue, source));
            }
        }
        zone.res.get_or_default::<Waiting>().0.insert(p);
        return;
    }
    if extension::send_cue(zone, p, pack, cue)
        && let Some(m) = zone
            .players
            .get_mut(p)
            .and_then(|x| x.ext.get_mut::<PlayerMusic>())
    {
        m.last.insert(pack.to_owned(), source);
        m.waiting.remove(pack);
    }
}

/// Sends the cues waiting that the pace now allows, to each player some cue
/// waits for, wherever they are. Once a tick, after every world's [`tick`].
pub fn flush(zone: &mut Zone) {
    let Some(w) = zone.res.get_mut::<Waiting>() else {
        return;
    };
    if w.0.is_empty() {
        return;
    }
    let ids = std::mem::take(&mut w.0);
    let mut still = BTreeSet::new();
    for p in ids {
        let cues: Vec<(String, (Cue, Source))> = zone
            .players
            .get(p)
            .and_then(|x| x.ext.get::<PlayerMusic>())
            .map(|m| {
                m.waiting
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for (pack, (cue, source)) in cues {
            if extension::cue_room(zone, p, &pack) {
                deliver(zone, p, &pack, cue, source);
            }
        }
        if zone
            .players
            .get(p)
            .and_then(|x| x.ext.get::<PlayerMusic>())
            .is_some_and(|m| !m.waiting.is_empty())
        {
            still.insert(p);
        }
    }
    zone.res.get_or_default::<Waiting>().0.extend(still);
}

/// Once a tick, after the world's events: follows the audiences in and out
/// of the arena, then sends this tick's cues; those the pace holds back
/// wait for [`flush`].
pub fn tick(zone: &mut Zone, st: &mut ArenaNpcs) {
    let arena = st.music.arena;
    for e in std::mem::take(&mut st.music.ending) {
        // an encounter of the NPC that engaged again in the same step (a
        // reset with players still in its trigger area) with a loop at once
        // has that loop due for its audience, which replaces the old one:
        // the end is only for the others. With no loop yet (no engage or
        // first-phase track), the old loop would play on, so its end goes
        // to all
        let again = st
            .music
            .encounters
            .get(&e.npc)
            .filter(|x| x.current.is_some())
            .map(|x| &x.audience);
        let to: BTreeSet<PlayerId> = e
            .audience
            .iter()
            .copied()
            .filter(|p| again.is_none_or(|a| !a.contains(p)))
            .collect();
        let due = st.music.take_due_loops(e.npc, &to);
        for &p in &to {
            // a loop of it dropped, waiting or due, may be one an earlier
            // encounter's `stop` gave way to (#686)
            let owed = drop_waiting(zone, &st.music, e.npc, p, &e.pack).or_else(|| {
                due.contains(&p)
                    .then(|| owed(zone, &st.music, e.npc, p, &e.pack))
                    .flatten()
            });
            let cue = match &e.victory {
                Some(t) if present(zone, arena, p) => Some(play(CueOp::Play, t)),
                Some(_) => None,
                None => stops(zone, &st.music, e.npc, p, &e.pack).then(stop),
            };
            match (cue, owed) {
                (Some(cue), _) => st.music.queue(e.npc, p, &e.pack, cue),
                (None, Some(k)) => st.music.queue(k, p, &e.pack, stop()),
                (None, None) => {}
            }
        }
    }
    // loops to send players back: (player, pack) → (since, npc, track)
    let mut back: BTreeMap<(PlayerId, String), (u64, usize, String)> = BTreeMap::new();
    let ns: Vec<usize> = st.music.encounters.keys().copied().collect();
    for n in ns {
        let Some(e) = st.music.encounters.get(&n) else {
            continue;
        };
        let (pack, current, since) = (e.pack.clone(), e.current.clone(), e.since);
        let members: Vec<(PlayerId, Option<bool>)> = e
            .audience
            .iter()
            .map(|&p| (p, e.away.get(&p).copied()))
            .collect();
        for (p, away) in members {
            let here = present(zone, arena, p);
            if here == away.is_none() {
                if !here {
                    // away all along: nothing of this tick reaches them
                    st.music.unqueue(n, p);
                }
                continue;
            }
            if here {
                if let Some(e) = st.music.encounters.get_mut(&n) {
                    e.away.remove(&p);
                }
                // only a listener when they went gets the loop back, and of
                // several encounters of the pack only the latest
                if away == Some(true)
                    && last(zone, p, &pack) != Some(Source::Quest)
                    && let Some(t) = &current
                    && back
                        .get(&(p, pack.clone()))
                        .is_none_or(|(s, _, _)| *s < since)
                {
                    back.insert((p, pack.clone()), (since, n, t.clone()));
                }
            } else {
                let due = st
                    .music
                    .due
                    .iter()
                    .any(|(m, q, _, c)| (*m, *q) == (n, p) && c.op == CueOp::Loop);
                let pending = due || waiting(zone, p, &pack) == Some(Source::Loop(arena, n));
                let listened = listens(zone, arena, n, p, &pack) || pending;
                if let Some(e) = st.music.encounters.get_mut(&n) {
                    e.away.insert(p, listened);
                }
                // a loop of this encounter due or waiting is newer than a
                // quest's music: it is the one they come back to (#686)
                if pending && last(zone, p, &pack) == Some(Source::Quest) {
                    set_last(zone, p, &pack, Source::Other);
                }
                st.music.unqueue(n, p);
                // the loop dropped, waiting or due, may be one an ended
                // encounter's `stop` gave way to (#686)
                let owed = drop_waiting(zone, &st.music, n, p, &pack)
                    .or_else(|| due.then(|| owed(zone, &st.music, n, p, &pack)).flatten());
                if stops(zone, &st.music, n, p, &pack) {
                    st.music.queue(n, p, &pack, stop());
                } else if let Some(k) = owed {
                    st.music.queue(k, p, &pack, stop());
                }
            }
        }
    }
    for ((p, pack), (_, n, t)) in back {
        st.music.queue(n, p, &pack, play(CueOp::Loop, &t));
    }
    for (n, p, pack, cue) in std::mem::take(&mut st.music.due) {
        let source = if cue.op == CueOp::Loop {
            Source::Loop(arena, n)
        } else {
            Source::Other
        };
        deliver(zone, p, &pack, cue, source);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ConfigManager, MemSource};
    use crate::player::ClientKind;

    /// A zone with player `p` hearing the loop of encounter 0 of `arena`,
    /// an encounter that has ended.
    fn hearing_an_ended_loop() -> (Zone, ArenaId, PlayerId, ArenaMusic) {
        let cfg = ConfigManager::new(MemSource::new([("conf/global.conf", "")])).expect("cfg");
        let mut zone = Zone::new(cfg, crate::module::ModuleCatalog::default());
        let arena = zone.arenas.create("yard");
        let now = zone.now();
        let p = zone.players.alloc(ClientKind::Vie, now).expect("a slot");
        let mut m = PlayerMusic::default();
        m.last.insert("pk".into(), Source::Loop(arena, 0));
        zone.players.get_mut(p).expect("player").ext.insert(m);
        (zone, arena, p, ArenaMusic::new(arena, BTreeMap::new()))
    }

    #[test]
    fn a_dropped_loop_leaves_an_ended_encounter_owing_its_stop() {
        let (zone, _, p, music) = hearing_an_ended_loop();
        assert_eq!(owed(&zone, &music, 1, p, "pk"), Some(0));
    }

    /// Another cue of the pack waiting will replace the track: no `stop` is
    /// owed, which would take that cue's place (#686).
    #[test]
    fn no_stop_is_owed_while_another_cue_of_the_pack_waits() {
        let (mut zone, _, p, music) = hearing_an_ended_loop();
        zone.players
            .get_mut(p)
            .and_then(|x| x.ext.get_mut::<PlayerMusic>())
            .expect("music")
            .waiting
            .insert("pk".into(), (play(CueOp::Play, "fanfare"), Source::Other));
        assert_eq!(owed(&zone, &music, 1, p, "pk"), None);
    }
}
