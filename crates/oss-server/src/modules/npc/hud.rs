//! An arena's NPCs on the game HUD (0.3.0), through [`crate::lua::hud`],
//! for the players who hold a HUD pack:
//!
//! - **Units.** Each NPC is unit `n`, its index ([`dialogue::unit_of`]),
//!   riding its body's ship. From its file: its name, `title`, `level`,
//!   `attitude`, `prominence`, `marker` and `elite`, its number of phases,
//!   and a notch on the health bar at each phase's `until_hp` but the
//!   last's, which never ends a phase; `prominence`, `until_hp` and the
//!   enrage times as the arena's settings make them, as the engine reads
//!   them. From the engine's events: its health, phase, shield, enrage and the seconds to
//!   the next enrage stage (counted from the engage), its engaged players
//!   and its target. Its engaged players are its encounter's, and its
//!   threat table as the events show it: every player still in the arena
//!   that it targeted or whose hit was not blocked, since it last reset or
//!   entered a `return` state.
//! - **When units are set.** Every 100 ms, as often as the HUD host sends,
//!   a unit is set again if one of its events changed it or its enrage
//!   clock ticked; the host sends it within range at its own rate. On death
//!   it is set `defeated`, where it died, and the host takes it away 3
//!   seconds later (an NPC that dies and respawns within the same 100 ms
//!   shows only alive). A despawn or a dropped world removes it at the
//!   host's next send. Before an NPC with phases engages, no phase is shown.
//! - **Hits.** Each `hit` event goes to the player who landed it as a
//!   `HUD_HIT`, at the NPC's position, with its part (1 for the first
//!   `[[part]]`, up to 15; a later part shows as the body, 0). A hit of no
//!   damage that is not `blocked` sends nothing, as the message cannot carry
//!   it.
//! - **Telegraphs.** Each `telegraph` event goes to the holders near its
//!   origin as a `HUD_TELEGRAPH`, one per arm (at most [`MAX_ARMS`]), each
//!   with the arena's next of [`hud::MAX_TELEGRAPHS`] ids, so an attack
//!   replaces the oldest still shown to the players it goes to. A
//!   telegraph warns of an attack still to land from what made it: the
//!   skill the NPC runs, a background skill (one its phase listed when it
//!   started, which runs on into later phases; a skill that has run in the
//!   background counts as one until the NPC resets or dies), or its
//!   sequence (a phase's `on_exit` and `on_enter`, a part's `on_destroy`).
//!   While it still shows, it is cancelled when the engine stops that:
//!   everything on death, despawn, a dropped world or a reset; its skills,
//!   not its sequence, on entering a `return` state; the skill it runs on a
//!   hard enrage, and on entering a phase, with its sequence if the phase
//!   starts a new one; its sequence when a destroyed part starts a new one.
//!   A cancel goes only to the players still showing that telegraph, not
//!   to those whose id now shows another's.
//! - **Banners.** A boss (prominence 4) shows its name as a `boss` banner when
//!   its encounter engages, and every NPC its phase's `banner` text when it
//!   enters the phase; `say` to `banner` is an `info` banner. Each shows for
//!   [`BANNER_MS`], cut to [`hud::MAX_TEXT`] bytes.

use std::collections::{BTreeMap, BTreeSet};

use oss_npc::Value;
use oss_npc::engine::Event;

use crate::arena::ArenaId;
use crate::lua::hud::{
    self, Attitude, Hit, HitKind, Shape, Style, Telegraph, Unit, UnitMarker, unit_flags,
};
use crate::player::PlayerId;
use crate::time::TICKS_PER_SECOND;
use crate::zone::Zone;

use super::dialogue;
use super::world::ArenaNpcs;
use super::world::PackSettings;

/// How long an NPC's banner shows, in milliseconds.
pub const BANNER_MS: u16 = 3000;

/// The most arms one telegraph has, as a step's `arms` allows: an event
/// with more sends only these.
pub const MAX_ARMS: usize = 8;

/// How often units are set again, in ticks: the host sends them every
/// 100 ms, so changes between are folded into one.
const REFRESH_TICKS: i64 = 10;

/// What the HUD shows of an NPC, from its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HudDef {
    /// Its name.
    pub name: String,
    /// Its `title`.
    pub title: String,
    /// Its `level`, 1–99.
    pub level: u8,
    /// Its `attitude`.
    pub attitude: Attitude,
    /// Its `prominence`, 0–4.
    pub prominence: u8,
    /// Its `marker`.
    pub marker: UnitMarker,
    /// Its `elite`.
    pub elite: bool,
    /// Its number of phases, 0–8.
    pub phases: u8,
    /// Where its phases change on the health bar, 0–65535, increasing.
    pub notches: Vec<u16>,
    /// `enrage.soft_at` and `enrage.hard_at`, in seconds.
    pub enrage: (Option<i64>, Option<i64>),
    /// Whether it has an `[encounter]`.
    pub encounter: bool,
    /// Its parts' ids, in order.
    pub parts: Vec<String>,
    /// Its states of kind `return`: entering one drops its threat.
    pub returns: BTreeSet<String>,
    /// Each phase's `background` skills, which go on through a phase
    /// change and a hard enrage.
    pub background: Vec<BTreeSet<String>>,
    /// Whether each phase has `on_exit` and `on_enter` steps: entering a
    /// phase starts a new sequence, ending the last, only if one of them
    /// does.
    pub phase_steps: Vec<(bool, bool)>,
    /// Its parts with `on_destroy` steps, whose destruction starts a new
    /// sequence.
    pub sequenced_parts: BTreeSet<String>,
}

/// A number, or a setting reference's `default`.
fn number(v: Option<&toml::Value>) -> Option<f64> {
    match v? {
        toml::Value::Integer(i) => Some(*i as f64),
        toml::Value::Float(f) => Some(*f),
        toml::Value::Table(t) => number(t.get("default")),
        _ => None,
    }
}

/// A number field (`lo`–`hi`), with a setting
/// reference resolved as the checker resolves it: to the arena's value of
/// the pack setting it names, if the pack declares it and the value suits
/// the field's range, else to its `default`. (The pack is valid, so a
/// reference to a declared setting has a type the field takes, and the
/// arena's value is in the setting's range.)
fn resolved(v: Option<&toml::Value>, ps: &PackSettings, lo: f64, hi: f64) -> Option<f64> {
    let Some(toml::Value::Table(t)) = v else {
        return number(v);
    };
    let default = number(t.get("default"));
    let Some(key) = t.get("setting").and_then(toml::Value::as_str) else {
        return default;
    };
    // a standard key is not the pack's own, so a reference to one is unknown
    if !ps.decls.iter().any(|d| d.key.eq_ignore_ascii_case(key)) {
        return default;
    }
    let x = ps.values.iter().find_map(|(k, v)| {
        if !k.eq_ignore_ascii_case(key) {
            return None;
        }
        match v {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            _ => None,
        }
    });
    match x {
        Some(x) if lo <= x && x <= hi => Some(x),
        _ => default,
    }
}

/// The arena's `Prominence.<id>` for NPC `id`, if it sets a valid one.
fn prominence(ps: &PackSettings, id: &str) -> Option<u8> {
    let key = format!("Prominence.{id}");
    ps.values.iter().find_map(|(k, v)| match v {
        Value::Int(p) if k.eq_ignore_ascii_case(&key) && (0..=4).contains(p) => Some(*p as u8),
        _ => None,
    })
}

/// Whether a list of steps has any.
fn steps(v: Option<&toml::Value>) -> bool {
    v.and_then(toml::Value::as_array)
        .is_some_and(|a| !a.is_empty())
}

fn text(v: Option<&toml::Value>) -> String {
    v.and_then(toml::Value::as_str).unwrap_or("").to_owned()
}

/// Reads the HUD's part of each NPC file of `files` that parses, by id,
/// with the arena's values of the pack's settings `ps`.
pub fn defs(files: &BTreeMap<String, String>, ps: &PackSettings) -> BTreeMap<String, HudDef> {
    files
        .iter()
        .filter(|(path, _)| path.starts_with("server/npcs/") && path.ends_with(".npc.toml"))
        .filter_map(|(_, text_)| {
            let t: toml::Table = text_.parse().ok()?;
            let id = t.get("id")?.as_str()?.to_owned();
            let phases = t
                .get("phase")
                .and_then(toml::Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            // the last phase never ends, so its `until_hp` marks nothing
            let mut notches: Vec<u16> = phases[..phases.len().saturating_sub(1)]
                .iter()
                .filter_map(|p| resolved(p.get("until_hp"), ps, 0.0, 1.0))
                // a notch at either end marks nothing
                .filter(|f| *f > 0.0 && *f < 1.0)
                .map(|f| (f * 65535.0).round() as u16)
                .collect();
            notches.sort_unstable();
            notches.dedup();
            notches.truncate(hud::MAX_NOTCHES);
            let enrage = t.get("enrage");
            let secs = |k: &str| {
                resolved(enrage.and_then(|e| e.get(k)), ps, 1.0, 86400.0).map(|s| s as i64)
            };
            let def = HudDef {
                name: t
                    .get("name")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(&id)
                    .to_owned(),
                title: text(t.get("title")),
                level: number(t.get("level")).map_or(1, |l| l.clamp(1.0, 99.0) as u8),
                attitude: Attitude::parse(
                    t.get("attitude")
                        .and_then(toml::Value::as_str)
                        .unwrap_or("hostile"),
                )
                .unwrap_or(Attitude::Hostile),
                prominence: prominence(ps, &id).unwrap_or_else(|| {
                    number(t.get("prominence")).map_or(0, |p| p.clamp(0.0, 4.0) as u8)
                }),
                marker: UnitMarker::parse(
                    t.get("marker")
                        .and_then(toml::Value::as_str)
                        .unwrap_or("none"),
                )
                .unwrap_or(UnitMarker::None),
                elite: t.get("elite").and_then(toml::Value::as_bool) == Some(true),
                phases: phases.len().min(8) as u8,
                notches,
                enrage: (secs("soft_at"), secs("hard_at")),
                encounter: t.get("encounter").is_some_and(toml::Value::is_table),
                parts: t
                    .get("part")
                    .and_then(toml::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|p| Some(p.get("id")?.as_str()?.to_owned()))
                    .collect(),
                background: phases
                    .iter()
                    .map(|p| {
                        p.get("background")
                            .and_then(toml::Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(|k| Some(k.as_str()?.to_owned()))
                            .collect()
                    })
                    .collect(),
                phase_steps: phases
                    .iter()
                    .map(|p| (steps(p.get("on_exit")), steps(p.get("on_enter"))))
                    .collect(),
                sequenced_parts: t
                    .get("part")
                    .and_then(toml::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|p| steps(p.get("on_destroy")))
                    .filter_map(|p| Some(p.get("id")?.as_str()?.to_owned()))
                    .collect(),
                returns: t
                    .get("behaviour")
                    .and_then(|b| b.get("states"))
                    .and_then(toml::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|st| st.get("kind").and_then(toml::Value::as_str) == Some("return"))
                    .filter_map(|st| Some(st.get("id")?.as_str()?.to_owned()))
                    .collect(),
            };
            Some((id, def))
        })
        .collect()
}

/// One living NPC as its unit shows it.
#[derive(Debug, Clone, Default)]
struct View {
    id: String,
    at: (i64, i64),
    phase: u8,
    shielded: bool,
    enraged: bool,
    hard: bool,
    defeated: bool,
    /// Its encounter's engaged players.
    party: BTreeSet<i64>,
    /// Its threat table, as its events show it: the players it targeted
    /// or whose hit was not blocked, since it last reset or entered a
    /// `return` state.
    threat: BTreeSet<i64>,
    target: Option<i64>,
    /// Its full health, from its events, for when the engine has let a
    /// dead NPC go.
    hp_max: i64,
    /// The seconds to its next enrage stage last set.
    sent_enrage: Option<u16>,
    /// The engine tick it engaged at, for the enrage clock.
    engaged_at: Option<i64>,
    dirty: bool,
    /// Each skill it started, as running or in the background, until it
    /// resets or dies: a background run goes on after its phase ends,
    /// beside any run of the same skill a later phase starts, and the
    /// events cannot tell their telegraphs apart, so a skill once in the
    /// background stays so.
    runs: BTreeMap<String, By>,
}

impl View {
    /// Back home at full health: no phase, fight or enrage.
    fn reset(&mut self) {
        self.party.clear();
        self.threat.clear();
        self.target = None;
        self.phase = 0;
        self.shielded = false;
        self.enraged = false;
        self.hard = false;
        self.engaged_at = None;
        self.runs.clear();
        self.dirty = true;
    }
}

/// An arena's NPCs on the HUD.
#[derive(Debug)]
pub struct ArenaHud {
    arena: ArenaId,
    defs: BTreeMap<String, HudDef>,
    views: BTreeMap<usize, View>,
    /// Each NPC's encounter state, kept past its death for `?npc status`
    /// while the engine keeps the NPC to respawn.
    encounters: BTreeMap<usize, &'static str>,
    next_telegraph: u8,
    /// The telegraph each id shows each player it was sent to, while it
    /// shows: a new telegraph on the id goes only to the players near it,
    /// so those further off still show the last.
    live: [BTreeMap<PlayerId, Live>; hud::MAX_TELEGRAPHS as usize],
}

/// A telegraph still shown: whose, what made it, and the tick it ends.
#[derive(Debug, Clone, Copy)]
struct Live {
    npc: usize,
    by: By,
    until: i64,
}

/// What made a telegraph: each runs, and is stopped, on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum By {
    /// The skill the NPC runs.
    Running,
    /// A background skill of the phase it was in.
    Background,
    /// A sequence: a phase's `on_exit` and `on_enter`, or a part's
    /// `on_destroy` (an event with no `skill`).
    Sequence,
}

/// Which of an NPC's runs the engine stopped.
#[derive(Debug, Clone, Copy)]
struct Stopped {
    running: bool,
    background: bool,
    sequence: bool,
}

impl Stopped {
    /// All of them: it died, was despawned or reset, or its world dropped.
    const ALL: Self = Self {
        running: true,
        background: true,
        sequence: true,
    };
    /// Its skills, not its sequence: it entered a `return` state.
    const SKILLS: Self = Self {
        running: true,
        background: true,
        sequence: false,
    };
    /// The skill it runs: a hard enrage.
    const RUNNING: Self = Self {
        running: true,
        background: false,
        sequence: false,
    };
    /// Its sequence, for a new one.
    const SEQUENCE: Self = Self {
        running: false,
        background: false,
        sequence: true,
    };

    fn stops(self, by: By) -> bool {
        match by {
            By::Running => self.running,
            By::Background => self.background,
            By::Sequence => self.sequence,
        }
    }
}

impl ArenaHud {
    /// The HUD of `arena`'s world, whose NPC files gave `defs`.
    pub fn new(arena: ArenaId, defs: BTreeMap<String, HudDef>) -> Self {
        Self {
            arena,
            defs,
            views: BTreeMap::new(),
            encounters: BTreeMap::new(),
            next_telegraph: 0,
            live: Default::default(),
        }
    }

    /// NPC `n`'s encounter state (`idle`, `engaged`, `resetting` or
    /// `defeated`), if it has an encounter and the world still has it: it
    /// has not been despawned, nor let go after a death with no respawn.
    pub fn encounter(&self, n: usize) -> Option<&'static str> {
        self.encounters.get(&n).copied()
    }
}

/// Cuts `s` to at most `max` bytes, at a character boundary.
fn cut(s: &str, max: usize) -> &[u8] {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s.as_bytes()[..end]
}

fn pixel(v: i64) -> u16 {
    v.clamp(0, 16383) as u16
}

fn banner(zone: &mut Zone, arena: ArenaId, style: Style, text: &str) {
    let t = cut(text.trim(), hud::MAX_TEXT);
    if t.is_empty() {
        return;
    }
    if let Err(e) = hud::banner_to(zone, arena, style, None, BANNER_MS, t) {
        tracing::debug!(target: "npc", "banner not sent: {e:?}");
    }
}

/// Acts on the engine's event `ev` about NPC `n`, before the world does.
pub fn on_event(zone: &mut Zone, arena: ArenaId, st: &mut ArenaNpcs, n: usize, ev: &Event) {
    let tick = ev.tick;
    match ev.ev {
        "spawn" => {
            let id = ev.get("id").as_str().unwrap_or("").to_owned();
            if st.hud.defs.get(&id).is_some_and(|d| d.encounter) {
                st.hud.encounters.insert(n, "idle");
            } else {
                st.hud.encounters.remove(&n);
            }
            st.hud.views.insert(
                n,
                View {
                    id,
                    at: (
                        ev.get("x").as_int().unwrap_or(0),
                        ev.get("y").as_int().unwrap_or(0),
                    ),
                    // full at a spawn
                    hp_max: ev.get("hp").as_int().unwrap_or(1),
                    dirty: true,
                    ..View::default()
                },
            );
        }
        "pos" | "warp" => {
            if let Some(v) = st.hud.views.get_mut(&n) {
                v.at = (
                    ev.get("x").as_int().unwrap_or(v.at.0),
                    ev.get("y").as_int().unwrap_or(v.at.1),
                );
            }
        }
        "hit" => {
            let pid = ev.get("pid").as_int();
            let Some(v) = st.hud.views.get_mut(&n) else {
                return;
            };
            // a blocked hit (a late joiner's, under a locked encounter)
            // does not engage them
            if let Some(pid) = pid.filter(|_| ev.get("kind").as_str() != Some("blocked")) {
                v.threat.insert(pid);
            }
            v.dirty = true;
            let at = v.at;
            let part = ev
                .get("part")
                .as_str()
                .and_then(|p| {
                    st.hud
                        .defs
                        .get(&v.id)
                        .and_then(|d| d.parts.iter().position(|x| x == p))
                })
                .and_then(|i| u8::try_from(i + 1).ok().filter(|&k| k <= 15))
                // past the 15 parts a hit can name, it shows as the body
                .unwrap_or(0);
            hit(zone, n, pid, part, ev, at);
        }
        "heal" | "scale" => {
            if let Some(v) = st.hud.views.get_mut(&n) {
                v.hp_max = ev.get("hp_max").as_int().unwrap_or(v.hp_max);
                v.dirty = true;
            }
        }
        "state" => {
            // entering a `return` state drops its threat and target, with no
            // event of their own, and stops its skills; an encounter keeps
            // its players
            let Some(v) = st.hud.views.get_mut(&n) else {
                return;
            };
            let to = ev.get("to").as_str().unwrap_or("");
            if st
                .hud
                .defs
                .get(&v.id)
                .is_some_and(|d| d.returns.contains(to))
            {
                v.threat.clear();
                v.target = None;
                v.dirty = true;
                cancel(zone, arena, st, n, tick, Stopped::SKILLS);
            }
        }
        "reset" => {
            if let Some(v) = st.hud.views.get_mut(&n) {
                v.reset();
            }
            cancel(zone, arena, st, n, tick, Stopped::ALL);
        }
        "encounter" => {
            let state = match ev.get("state").as_str() {
                Some("engaged") => "engaged",
                Some("resetting") => "resetting",
                Some("defeated") => "defeated",
                _ => "idle",
            };
            st.hud.encounters.insert(n, state);
            let Some(v) = st.hud.views.get_mut(&n) else {
                return;
            };
            v.dirty = true;
            if state == "resetting" {
                // the engine resets it, with no `reset` event of its own,
                // and makes it `idle`
                v.reset();
                cancel(zone, arena, st, n, tick, Stopped::ALL);
                return;
            }
            if state == "engaged" {
                v.engaged_at = Some(tick);
                v.party.extend(
                    ev.get("players")
                        .as_list()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_int),
                );
                let boss = st.hud.defs.get(&v.id).filter(|d| d.prominence >= 4);
                if let Some(d) = boss {
                    let name = d.name.clone();
                    banner(zone, arena, Style::Boss, &name);
                }
            }
        }
        "phase" => {
            let Some(v) = st.hud.views.get_mut(&n) else {
                return;
            };
            let old = v.phase;
            v.phase = ev.get("phase").as_int().map_or(0, |k| k.clamp(0, 8) as u8);
            v.dirty = true;
            // the running skill stops; the sequence too, if the phase starts
            // a new one
            let steps = |k: u8, exit: bool| {
                st.hud
                    .defs
                    .get(&v.id)
                    .and_then(|d| d.phase_steps.get(usize::from(k).checked_sub(1)?))
                    .is_some_and(|&(x, e)| if exit { x } else { e })
            };
            let sequence = steps(old, true) || steps(v.phase, false);
            cancel(
                zone,
                arena,
                st,
                n,
                tick,
                Stopped {
                    sequence,
                    ..Stopped::RUNNING
                },
            );
            banner(
                zone,
                arena,
                Style::Boss,
                ev.get("banner").as_str().unwrap_or(""),
            );
        }
        "shield" => {
            if let Some(v) = st.hud.views.get_mut(&n) {
                v.shielded = matches!(ev.get("on"), Value::Bool(true));
                v.dirty = true;
            }
        }
        "enrage" => {
            let hard = ev.get("stage").as_str() == Some("hard");
            if let Some(v) = st.hud.views.get_mut(&n) {
                v.enraged = true;
                v.hard |= hard;
                v.dirty = true;
            }
            if hard {
                cancel(zone, arena, st, n, tick, Stopped::RUNNING);
            }
        }
        "aggro" | "target" => {
            let encounter = st
                .hud
                .views
                .get(&n)
                .and_then(|v| st.hud.defs.get(&v.id))
                .is_some_and(|d| d.encounter);
            if let Some(v) = st.hud.views.get_mut(&n) {
                v.target = ev.get("pid").as_int();
                v.threat.extend(v.target);
                // without an encounter, it engages when it takes its first target (`aggro`)
                if !encounter && v.engaged_at.is_none() && v.target.is_some() {
                    v.engaged_at = Some(tick);
                }
                v.dirty = true;
            }
        }
        "death" => {
            if let Some(v) = st.hud.views.get_mut(&n) {
                v.defeated = true;
                v.dirty = true;
            }
            cancel(zone, arena, st, n, tick, Stopped::ALL);
        }
        "skill" => {
            // a skill its phase lists as `background` runs as one until it
            // ends, in a later phase too; where a skill's runs cannot be
            // told apart (a phase lists it as both, or it runs in a phase's
            // background and also as another's skill or the hard enrage's)
            // its telegraphs are kept rather than wrongly cancelled
            let Some(v) = st.hud.views.get_mut(&n) else {
                return;
            };
            let skill = ev.get("skill").as_str().unwrap_or("");
            let background = st
                .hud
                .defs
                .get(&v.id)
                .and_then(|d| d.background.get(usize::from(v.phase).checked_sub(1)?))
                .is_some_and(|b| b.contains(skill));
            let by = if background || v.runs.get(skill) == Some(&By::Background) {
                By::Background
            } else {
                By::Running
            };
            v.runs.insert(skill.to_owned(), by);
        }
        "telegraph" => telegraph(zone, arena, st, n, ev),
        "part" if ev.get("state").as_str() == Some("destroyed") => {
            // its `on_destroy` steps replace the sequence
            let part = ev.get("part").as_str().unwrap_or("");
            let sequenced = st
                .hud
                .views
                .get(&n)
                .and_then(|v| st.hud.defs.get(&v.id))
                .is_some_and(|d| d.sequenced_parts.contains(part));
            if sequenced {
                cancel(zone, arena, st, n, tick, Stopped::SEQUENCE);
            }
        }
        "say" if ev.get("to").as_str() == Some("banner") => {
            banner(
                zone,
                arena,
                Style::Info,
                ev.get("text").as_str().unwrap_or(""),
            );
        }
        _ => {}
    }
}

fn hit(zone: &mut Zone, n: usize, pid: Option<i64>, part: u8, ev: &Event, at: (i64, i64)) {
    let (Some(unit), Some(shooter)) = (
        dialogue::unit_of(n),
        pid.and_then(|p| u16::try_from(p).ok()).map(PlayerId),
    ) else {
        return;
    };
    let Some(kind) = ev.get("kind").as_str().and_then(HitKind::parse) else {
        return;
    };
    let amount = ev
        .get("amount")
        .as_int()
        .map_or(0, |a| u32::try_from(a.max(0)).unwrap_or(u32::MAX));
    let amount = if kind == HitKind::Blocked { 0 } else { amount };
    if kind != HitKind::Blocked && amount == 0 {
        return;
    }
    let h = Hit {
        unit,
        part,
        kind,
        amount,
        x: pixel(at.0),
        y: pixel(at.1),
    };
    if let Err(e) = hud::hit(zone, shooter, &h) {
        tracing::debug!(target: "npc", npc = n, "hit not sent: {e:?}");
    }
}

fn int_in(v: &Value, lo: i64, hi: i64) -> u16 {
    v.as_int().unwrap_or(0).clamp(lo, hi) as u16
}

/// The tick a telegraph sent at `tick` stops showing: it fills for `ms`,
/// then holds for `hold_ms`, rounded up to whole ticks.
fn ends(tick: i64, t: &Telegraph) -> i64 {
    let ms = i64::from(t.ms) + i64::from(t.hold_ms);
    tick + (ms + 9) / 10
}

/// A telegraph's rotations, one for each arm: at most [`MAX_ARMS`], each
/// in 40ths of a turn.
fn rotations(rot: &Value) -> Vec<u8> {
    match rot {
        Value::List(l) => l
            .iter()
            .filter_map(Value::as_int)
            .take(MAX_ARMS)
            .map(|r| r.rem_euclid(40) as u8)
            .collect(),
        v => v
            .as_int()
            .map(|r| vec![r.rem_euclid(40) as u8])
            .unwrap_or_default(),
    }
}

fn telegraph(zone: &mut Zone, arena: ArenaId, st: &mut ArenaNpcs, n: usize, ev: &Event) {
    let Some(shape) = ev.get("shape").as_str().and_then(Shape::parse) else {
        return;
    };
    let rots = rotations(ev.get("rot"));
    let by = match ev.get("skill").as_str() {
        None => By::Sequence,
        Some(skill) => st
            .hud
            .views
            .get(&n)
            .and_then(|v| v.runs.get(skill).copied())
            .unwrap_or(By::Running),
    };
    for rotation in rots {
        let t = Telegraph {
            shape,
            safe: matches!(ev.get("safe"), Value::Bool(true)),
            unit: dialogue::unit_of(n),
            x: pixel(ev.get("x").as_int().unwrap_or(0)),
            y: pixel(ev.get("y").as_int().unwrap_or(0)),
            rotation,
            size: int_in(ev.get("size"), 1, 4096),
            size2: int_in(ev.get("size2"), 0, 1024),
            ms: int_in(ev.get("ms"), 0, 10000),
            hold_ms: int_in(ev.get("hold_ms"), 0, 10000),
        };
        let id = st.hud.next_telegraph;
        match hud::telegraph_near(zone, arena, id, &t) {
            Ok(sent) => {
                st.hud.next_telegraph = (id + 1) % hud::MAX_TELEGRAPHS;
                let l = Live {
                    npc: n,
                    by,
                    until: ends(ev.tick, &t),
                };
                let shown = &mut st.hud.live[usize::from(id)];
                shown.retain(|_, l| l.until > ev.tick);
                shown.extend(sent.into_iter().map(|p| (p, l)));
            }
            Err(e) => tracing::debug!(target: "npc", npc = n, "telegraph not sent: {e:?}"),
        }
    }
}

/// Cancels NPC `n`'s telegraphs still shown at `tick` whose run the
/// engine `stopped`.
fn cancel(
    zone: &mut Zone,
    arena: ArenaId,
    st: &mut ArenaNpcs,
    n: usize,
    tick: i64,
    stopped: Stopped,
) {
    for id in 0..hud::MAX_TELEGRAPHS {
        let shown = &mut st.hud.live[usize::from(id)];
        shown.retain(|_, l| l.until > tick);
        let to: Vec<PlayerId> = shown
            .iter()
            .filter(|(_, l)| l.npc == n && stopped.stops(l.by))
            .map(|(p, _)| *p)
            .collect();
        if to.is_empty() {
            continue;
        }
        for p in &to {
            shown.remove(p);
        }
        if let Err(e) = hud::telegraph_cancel(zone, arena, id, &to) {
            tracing::debug!(target: "npc", npc = n, "telegraph cancel not sent: {e:?}");
        }
    }
}

/// Seconds until NPC `v`'s next enrage stage, while its clock runs.
fn enrage_s(d: &HudDef, v: &View, now: i64) -> Option<u16> {
    let start = v.engaged_at?;
    if v.hard {
        return None;
    }
    let next = if v.enraged {
        d.enrage.1
    } else {
        d.enrage.0.or(d.enrage.1)
    }?;
    let left = next - (now - start) / TICKS_PER_SECOND as i64;
    Some(left.clamp(0, 65534) as u16)
}

/// Every 100 ms (10 ticks), sets the units whose NPCs changed since, and
/// those whose enrage clock ticked; then forgets the units of NPCs that
/// died.
pub fn refresh(zone: &mut Zone, arena: ArenaId, st: &mut ArenaNpcs) {
    let now = st.t;
    if now % REFRESH_TICKS != 0 {
        return;
    }
    let defs = &st.hud.defs;
    for v in st.hud.views.values_mut() {
        let clock = defs.get(&v.id).and_then(|d| enrage_s(d, v, now));
        if clock != v.sent_enrage {
            v.dirty = true;
        }
        // the engine drops a player who left from its threat each tick
        let before = v.threat.len();
        v.threat.retain(|p| st.players.contains(p));
        v.dirty |= v.threat.len() != before;
    }
    if !st.hud.views.values().any(|v| v.dirty) {
        return;
    }
    let summary = st.world.run(|eng| eng.summary()).unwrap_or_default();
    let hp: BTreeMap<usize, (i64, i64)> = summary
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| {
            Some((
                usize::try_from(x["npc"].as_u64()?).ok()?,
                (x["hp"].as_i64()?, x["hp_max"].as_i64()?),
            ))
        })
        .collect();
    // an encounter NPC the engine let go, never to respawn
    let views = &st.hud.views;
    st.hud
        .encounters
        .retain(|n, _| hp.contains_key(n) || views.contains_key(n));
    let dirty: Vec<usize> = st
        .hud
        .views
        .iter()
        .filter(|(_, v)| v.dirty)
        .map(|(n, _)| *n)
        .collect();
    for n in dirty {
        let Some(v) = st.hud.views.get_mut(&n) else {
            continue;
        };
        v.dirty = false;
        let (Some(id), Some(d)) = (dialogue::unit_of(n), st.hud.defs.get(&v.id)) else {
            continue;
        };
        let (hp_now, hp_max) = hp.get(&n).copied().unwrap_or((0, v.hp_max));
        v.hp_max = hp_max;
        v.sent_enrage = enrage_s(d, v, now);
        let hp_max = u32::try_from(hp_max.max(1)).unwrap_or(u32::MAX);
        let hp_now = if v.defeated {
            0
        } else {
            u32::try_from(hp_now.max(0)).unwrap_or(u32::MAX).min(hp_max)
        };
        let body = st.fakes.get(&n).filter(|_| !v.defeated).map(|f| f.body.0);
        let mut flags = 0;
        for (on, bit) in [
            (v.shielded, unit_flags::SHIELDED),
            (v.enraged, unit_flags::ENRAGED),
            (v.defeated, unit_flags::DEFEATED),
            (d.elite, unit_flags::ELITE),
        ] {
            if on {
                flags |= bit;
            }
        }
        let shown = v.phase > 0 && d.phases > 0;
        let unit = Unit {
            pid: body,
            x: if body.is_some() { 0 } else { pixel(v.at.0) },
            y: if body.is_some() { 0 } else { pixel(v.at.1) },
            prominence: d.prominence,
            attitude: d.attitude,
            level: d.level,
            marker: d.marker,
            flags,
            hp: hp_now,
            hp_max,
            phase: if shown { v.phase.min(d.phases) } else { 0 },
            phases: if shown { d.phases } else { 0 },
            enrage_s: v.sent_enrage,
            notches: d.notches.clone(),
            name: cut(&d.name, 32).to_vec(),
            title: cut(&d.title, 32).to_vec(),
        };
        let pids = |s: &mut dyn Iterator<Item = i64>| -> Vec<PlayerId> {
            s.filter_map(|p| u16::try_from(p).ok().map(PlayerId))
                .collect()
        };
        let engaged = pids(&mut v.party.union(&v.threat).copied());
        let targets = pids(&mut v.target.into_iter());
        if let Err(e) = hud::unit_set(zone, arena, id, unit, &engaged, &targets) {
            tracing::debug!(target: "npc", npc = n, "unit not set: {e:?}");
        }
    }
    // a dead NPC's unit stays with the host, defeated, until it removes it
    st.hud.views.retain(|_, v| !v.defeated);
}

/// NPC `n` is gone without a death (despawned, or its world dropped): its
/// unit goes at the host's next send, with no `defeated` wait, and its
/// telegraphs still shown are cancelled.
pub fn gone(zone: &mut Zone, st: &mut ArenaNpcs, n: usize) {
    let (arena, now) = (st.hud.arena, st.t);
    cancel(zone, arena, st, n, now, Stopped::ALL);
    st.hud.views.remove(&n);
    st.hud.encounters.remove(&n);
    if let Some(id) = dialogue::unit_of(n) {
        hud::unit_remove(zone, st.hud.arena, id);
    }
}

/// Every NPC of the world is gone.
pub fn gone_all(zone: &mut Zone, st: &mut ArenaNpcs) {
    st.hud.encounters.clear();
    let mut all: BTreeSet<usize> = st.hud.views.keys().copied().collect();
    // and any NPC with a telegraph recorded, without a view
    all.extend(st.hud.live.iter().flat_map(|m| m.values()).map(|l| l.npc));
    for n in all {
        gone(zone, st, n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_telegraph_shows_for_its_ms_and_hold_ms_in_whole_ticks() {
        let t = |ms, hold_ms| Telegraph {
            shape: Shape::Circle,
            safe: false,
            unit: None,
            x: 0,
            y: 0,
            rotation: 0,
            size: 1,
            size2: 0,
            ms,
            hold_ms,
        };
        assert_eq!(ends(100, &t(500, 0)), 150);
        assert_eq!(ends(100, &t(500, 300)), 180, "the hold counts");
        assert_eq!(ends(100, &t(501, 0)), 151, "a part tick counts whole");
        assert_eq!(ends(100, &t(0, 0)), 100);
    }

    #[test]
    fn a_telegraph_has_at_most_max_arms_rotations() {
        let many = Value::List((0..12).map(Value::Int).collect());
        assert_eq!(rotations(&many), (0..8).collect::<Vec<u8>>());
        assert_eq!(rotations(&Value::Int(-1)), vec![39]);
        assert_eq!(rotations(&Value::Null), Vec::<u8>::new());
    }
}
