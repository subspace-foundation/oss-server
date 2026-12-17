//! An arena's NPCs on the game HUD (0.3.0), through [`crate::lua::hud`],
//! for the players who hold a HUD pack:
//!
//! - **Units.** Each NPC is unit `n`, its index ([`dialogue::unit_of`]),
//!   riding its body's ship. From its file: its name, `title`, `level`,
//!   `attitude`, `prominence`, `marker` and `elite`, its number of phases,
//!   and a notch on the health bar at each phase's `until_hp`. From the
//!   engine's events: its health, phase, shield, enrage and the seconds to
//!   the next enrage stage (counted from the engage), its engaged players (an
//!   encounter's, and every player who hit it since it last reset or
//!   leashed) and its target. A unit is set again only when one of its
//!   events changes it, and once a second while its enrage clock runs; the
//!   HUD host sends it within range at its own rate. On death it is set
//!   `defeated`, where it died, and the host takes it away 3 seconds later;
//!   a despawn or a dropped world removes it at the host's next send. Before an NPC with
//!   phases engages, no phase is shown.
//! - **Hits.** Each `hit` event goes to the player who landed it as a
//!   `HUD_HIT`, at the NPC's position, with its part (1 for the first
//!   `[[part]]`, up to 15) or 0 for the body. A hit of no damage that is not
//!   `blocked` sends nothing, as the message cannot carry it.
//! - **Telegraphs.** Each `telegraph` event goes to the holders near its
//!   origin as a `HUD_TELEGRAPH`, one per arm, each with the arena's next of
//!   [`TELEGRAPH_IDS`] ids, so an attack replaces the oldest still shown.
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

/// How long an NPC's banner shows, in milliseconds.
pub const BANNER_MS: u16 = 3000;

/// Telegraph ids an arena's NPCs share, as many as a client keeps.
pub const TELEGRAPH_IDS: u8 = 16;

/// The most notches a unit's health bar has.
const MAX_NOTCHES: usize = 7;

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
}

/// A number, or a setting reference's `default` (which stands for it until
/// the arena gives a value).
fn number(v: Option<&toml::Value>) -> Option<f64> {
    match v? {
        toml::Value::Integer(i) => Some(*i as f64),
        toml::Value::Float(f) => Some(*f),
        toml::Value::Table(t) => number(t.get("default")),
        _ => None,
    }
}

fn text(v: Option<&toml::Value>) -> String {
    v.and_then(toml::Value::as_str).unwrap_or("").to_owned()
}

/// Reads the HUD's part of each NPC file of `files` that parses, by id.
pub fn defs(files: &BTreeMap<String, String>) -> BTreeMap<String, HudDef> {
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
            let mut notches: Vec<u16> = phases
                .iter()
                .filter_map(|p| number(p.get("until_hp")))
                // a notch at either end marks nothing
                .filter(|f| *f > 0.0 && *f < 1.0)
                .map(|f| (f * 65535.0).round() as u16)
                .collect();
            notches.sort_unstable();
            notches.dedup();
            notches.truncate(MAX_NOTCHES);
            let enrage = t.get("enrage");
            let secs = |k: &str| number(enrage.and_then(|e| e.get(k))).map(|s| s as i64);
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
                prominence: number(t.get("prominence")).map_or(0, |p| p.clamp(0.0, 4.0) as u8),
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
    /// An encounter's state, for `?npc status`.
    encounter: Option<&'static str>,
    engaged: BTreeSet<i64>,
    target: Option<i64>,
    /// The engine tick it engaged at, for the enrage clock.
    engaged_at: Option<i64>,
    dirty: bool,
}

/// An arena's NPCs on the HUD.
#[derive(Debug)]
pub struct ArenaHud {
    arena: ArenaId,
    defs: BTreeMap<String, HudDef>,
    views: BTreeMap<usize, View>,
    next_telegraph: u8,
    second: i64,
}

impl ArenaHud {
    /// The HUD of `arena`'s world, whose NPC files gave `defs`.
    pub fn new(arena: ArenaId, defs: BTreeMap<String, HudDef>) -> Self {
        Self {
            arena,
            defs,
            views: BTreeMap::new(),
            next_telegraph: 0,
            second: 0,
        }
    }

    /// NPC `n`'s encounter state (`idle`, `engaged`, `resetting` or
    /// `defeated`), if it is alive and has an encounter.
    pub fn encounter(&self, n: usize) -> Option<&'static str> {
        self.views.get(&n).and_then(|v| v.encounter)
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
            let encounter = st.hud.defs.get(&id).filter(|d| d.encounter).map(|_| "idle");
            st.hud.views.insert(
                n,
                View {
                    id,
                    at: (
                        ev.get("x").as_int().unwrap_or(0),
                        ev.get("y").as_int().unwrap_or(0),
                    ),
                    encounter,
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
            if let Some(pid) = pid {
                v.engaged.insert(pid);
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
                .map_or(0, |i| (i + 1).min(15) as u8);
            hit(zone, n, pid, part, ev, at);
        }
        "heal" => {
            if let Some(v) = st.hud.views.get_mut(&n) {
                v.dirty = true;
            }
        }
        "reset" | "leash" => {
            if let Some(v) = st.hud.views.get_mut(&n) {
                v.engaged.clear();
                v.target = None;
                v.dirty = true;
                if ev.ev == "reset" {
                    v.phase = 0;
                    v.shielded = false;
                    v.enraged = false;
                    v.hard = false;
                    v.engaged_at = None;
                }
            }
        }
        "encounter" => {
            let state = match ev.get("state").as_str() {
                Some("engaged") => "engaged",
                Some("resetting") => "resetting",
                Some("defeated") => "defeated",
                _ => "idle",
            };
            let Some(v) = st.hud.views.get_mut(&n) else {
                return;
            };
            v.encounter = Some(state);
            v.dirty = true;
            if state == "resetting" {
                // the engine resets it and makes it idle at once, with no
                // `reset` event of its own
                v.encounter = Some("idle");
                v.engaged.clear();
                v.target = None;
                v.phase = 0;
                v.shielded = false;
                v.enraged = false;
                v.hard = false;
                v.engaged_at = None;
            }
            if state == "engaged" {
                v.engaged_at = Some(tick);
                v.engaged.extend(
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
            v.phase = ev.get("phase").as_int().map_or(0, |k| k.clamp(0, 8) as u8);
            v.dirty = true;
            let text = ev.get("banner").as_str().unwrap_or("").to_owned();
            banner(zone, arena, Style::Boss, &text);
        }
        "shield" => {
            if let Some(v) = st.hud.views.get_mut(&n) {
                v.shielded = matches!(ev.get("on"), Value::Bool(true));
                v.dirty = true;
            }
        }
        "enrage" => {
            if let Some(v) = st.hud.views.get_mut(&n) {
                v.enraged = true;
                v.hard |= ev.get("stage").as_str() == Some("hard");
                v.dirty = true;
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
        }
        "telegraph" => telegraph(zone, arena, st, n, ev),
        "say" if ev.get("to").as_str() == Some("banner") => {
            let text = ev.get("text").as_str().unwrap_or("").to_owned();
            banner(zone, arena, Style::Info, &text);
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

fn telegraph(zone: &mut Zone, arena: ArenaId, st: &mut ArenaNpcs, n: usize, ev: &Event) {
    let Some(shape) = ev.get("shape").as_str().and_then(Shape::parse) else {
        return;
    };
    let rots: Vec<u8> = match ev.get("rot") {
        Value::List(l) => l
            .iter()
            .filter_map(Value::as_int)
            .map(|r| r.rem_euclid(40) as u8)
            .collect(),
        v => v
            .as_int()
            .map(|r| vec![r.rem_euclid(40) as u8])
            .unwrap_or_default(),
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
        st.hud.next_telegraph = (id + 1) % TELEGRAPH_IDS;
        if let Err(e) = hud::telegraph(zone, arena, id, Some(&t)) {
            tracing::debug!(target: "npc", npc = n, "telegraph not sent: {e:?}");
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

/// Sets the units whose NPCs changed this tick, and those whose enrage
/// clock ticked a second; then forgets the units of NPCs that died.
pub fn refresh(zone: &mut Zone, arena: ArenaId, st: &mut ArenaNpcs) {
    let now = st.t;
    let second = now / TICKS_PER_SECOND as i64;
    if second != st.hud.second {
        st.hud.second = second;
        for v in st.hud.views.values_mut() {
            if v.engaged_at.is_some() && !v.hard {
                v.dirty = true;
            }
        }
    }
    if !st.hud.views.values().any(|v| v.dirty) {
        return;
    }
    let summary = st.world.summary();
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
        let (hp_now, hp_max) = hp.get(&n).copied().unwrap_or((0, 1));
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
            enrage_s: enrage_s(d, v, now),
            notches: d.notches.clone(),
            name: cut(&d.name, 32).to_vec(),
            title: cut(&d.title, 32).to_vec(),
        };
        let pids = |s: &mut dyn Iterator<Item = i64>| -> Vec<PlayerId> {
            s.filter_map(|p| u16::try_from(p).ok().map(PlayerId))
                .collect()
        };
        let engaged = pids(&mut v.engaged.iter().copied());
        let targets = pids(&mut v.target.into_iter());
        if let Err(e) = hud::unit_set(zone, arena, id, unit, &engaged, &targets) {
            tracing::debug!(target: "npc", npc = n, "unit not set: {e:?}");
        }
    }
    // a dead NPC's unit stays with the host, defeated, until it removes it
    st.hud.views.retain(|_, v| !v.defeated);
}

/// NPC `n` is gone without a death (despawned, or its world dropped): its
/// unit goes at the host's next send, with no `defeated` wait.
pub fn gone(zone: &mut Zone, st: &mut ArenaNpcs, n: usize) {
    st.hud.views.remove(&n);
    if let Some(id) = dialogue::unit_of(n) {
        hud::unit_remove(zone, st.hud.arena, id);
    }
}

/// Every NPC of the world is gone.
pub fn gone_all(zone: &mut Zone, st: &mut ArenaNpcs) {
    let all: Vec<usize> = st.hud.views.keys().copied().collect();
    for n in all {
        gone(zone, st, n);
    }
}
