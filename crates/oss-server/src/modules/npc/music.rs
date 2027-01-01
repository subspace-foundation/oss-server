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
//!   sent `stop` if they are a listener, and the current loop again once
//!   they are back in the arena in a ship while the encounter is engaged.
//!   The defeat's `victory` goes to the audience in the arena and not
//!   spectating.
//! - **Listeners.** A `stop` (with an empty name) goes only to a player the
//!   encounter sent a fight loop that no later music cue of the pack has
//!   replaced: its own `stop` or `victory`, another encounter's cue, or a
//!   quest `music` action's ([`replaced`]). So an NPC with no fight track
//!   never sends `stop`.
//! - **Timing.** Each player is sent at most one cue an encounter a tick:
//!   the last the rules give, in the engine's event order. Cues are paced
//!   as [`extension::send_cue`] paces them, [`extension::CUES_PER_SECOND`]
//!   a second for a player and pack: a cue due sooner waits, and when the
//!   pace allows only the latest waiting one is sent. A reset or a defeat,
//!   or the player leaving the arena or spectating, drops a loop of that
//!   encounter still waiting for them. The encounters of one pack share its
//!   one track: a later encounter's cue replaces an earlier's.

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
    /// Those of it out of the arena or spectating.
    away: BTreeSet<PlayerId>,
    /// The fight loop playing, if any.
    current: Option<String>,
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
}

/// Who last sent a player music for a pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// A fight loop of the encounter of NPC `npc` in `arena`.
    Loop(ArenaId, usize),
    /// Anything else: a `stop`, a `victory`, a quest's `music`.
    Other,
}

/// A player's music, by pack id: who sent the last cue, and the cue waiting
/// for the pace.
#[derive(Debug, Default)]
struct PlayerMusic {
    last: HashMap<String, Source>,
    waiting: HashMap<String, (Cue, Source)>,
}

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
            away: BTreeSet::new(),
            current: None,
        },
    );
    if let Some(t) = current {
        fight(st, n, t);
    }
}

/// Encounter `n` loops `track` now, for its audience.
fn fight(st: &mut ArenaNpcs, n: usize, track: String) {
    let Some(e) = st.music.encounters.get_mut(&n) else {
        return;
    };
    e.current = Some(track.clone());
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

/// Drops a loop of encounter `n` of `arena` waiting for `p`.
fn drop_waiting(zone: &mut Zone, arena: ArenaId, n: usize, p: PlayerId, pack: &str) {
    if let Some(m) = zone
        .players
        .get_mut(p)
        .and_then(|x| x.ext.get_mut::<PlayerMusic>())
        && m.waiting
            .get(pack)
            .is_some_and(|(_, s)| *s == Source::Loop(arena, n))
    {
        m.waiting.remove(pack);
    }
}

/// A quest's `music` was sent `p` for `pack`: it replaces any NPC's music
/// of the pack, so no encounter listens, and a cue waiting goes.
pub fn replaced(zone: &mut Zone, p: PlayerId, pack: &str) {
    if let Some(m) = zone
        .players
        .get_mut(p)
        .and_then(|x| x.ext.get_mut::<PlayerMusic>())
    {
        m.last.insert(pack.to_owned(), Source::Other);
        m.waiting.remove(pack);
    }
}

/// Sends `cue` to `p` for `pack` now if the pace allows, else leaves it
/// waiting in place of any cue already waiting.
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
            m.waiting.insert(pack.to_owned(), (cue, source));
        }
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

/// Sends the cues waiting for players of `arena` that the pace now allows.
fn flush(zone: &mut Zone, arena: ArenaId) {
    let ids: Vec<PlayerId> = zone.players.in_arena(arena).map(|p| p.id).collect();
    for p in ids {
        let waiting: Vec<(String, (Cue, Source))> = zone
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
        for (pack, (cue, source)) in waiting {
            if extension::cue_room(zone, p, &pack) {
                deliver(zone, p, &pack, cue, source);
            }
        }
    }
}

/// Once a tick, after the world's events: follows the audiences in and out
/// of the arena, then sends this tick's cues and those waiting that the
/// pace allows.
pub fn tick(zone: &mut Zone, st: &mut ArenaNpcs) {
    let arena = st.music.arena;
    for e in std::mem::take(&mut st.music.ending) {
        for &p in &e.audience {
            st.music.unqueue(e.npc, p);
            drop_waiting(zone, arena, e.npc, p, &e.pack);
            let cue = match &e.victory {
                Some(t) if present(zone, arena, p) => Some(play(CueOp::Play, t)),
                Some(_) => None,
                None => listens(zone, arena, e.npc, p, &e.pack).then(stop),
            };
            if let Some(cue) = cue {
                st.music.queue(e.npc, p, &e.pack, cue);
            }
        }
    }
    let ns: Vec<usize> = st.music.encounters.keys().copied().collect();
    for n in ns {
        let Some(e) = st.music.encounters.get(&n) else {
            continue;
        };
        let (pack, current) = (e.pack.clone(), e.current.clone());
        let members: Vec<(PlayerId, bool)> = e
            .audience
            .iter()
            .map(|&p| (p, e.away.contains(&p)))
            .collect();
        for (p, was_away) in members {
            let here = present(zone, arena, p);
            if here == !was_away {
                if !here {
                    // away all along: nothing of this tick reaches them
                    st.music.unqueue(n, p);
                }
                continue;
            }
            let Some(e) = st.music.encounters.get_mut(&n) else {
                break;
            };
            if here {
                e.away.remove(&p);
                if let Some(t) = &current {
                    st.music.queue(n, p, &pack, play(CueOp::Loop, t));
                }
            } else {
                e.away.insert(p);
                st.music.unqueue(n, p);
                drop_waiting(zone, arena, n, p, &pack);
                if listens(zone, arena, n, p, &pack) {
                    st.music.queue(n, p, &pack, stop());
                }
            }
        }
    }
    for (n, p, pack, cue) in std::mem::take(&mut st.music.due) {
        let source = if cue.op == CueOp::Loop {
            Source::Loop(arena, n)
        } else {
            Source::Other
        };
        deliver(zone, p, &pack, cue, source);
    }
    flush(zone, arena);
}
