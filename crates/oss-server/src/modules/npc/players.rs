//! The fake players an NPC flies: one for its body, and one for each of its
//! emitters (the `[[emitter]]` entries it fires from), through the `fake`
//! module.
//!
//! - A body is named after the NPC, in `stats.ship` on `stats.freq`. An
//!   emitter is named `<npc>·<emitter id>` (cut to 20 characters), in its own
//!   ship on the same frequency, with the stealth and cloak bits set, so
//!   players don't see it.
//! - Positions go out through `game::fake_position`, on the tick the engine
//!   has a change clients cannot extrapolate (a spawn or warp at once; a
//!   stop, a start, a new facing or direction of travel at most once every
//!   [`TURN_GAP`] ticks, held until then) and otherwise at most at the arena's `[Npc] PositionHz` and at
//!   the NPC's own `stats.position_hz`. Rotation
//!   is the NPC's facing and velocity the engine's own for the tick
//!   (`World::motion`), in the classic unit (pixels per 10 seconds, which is
//!   milli-pixels a tick), so a stop goes out at once with velocity zero and
//!   clients do not fly the NPC past it. A drone has no velocity of its own:
//!   its velocity is its movement over the tick. Energy is its health in
//!   percent. A dead NPC sends nothing: its motion keeps its last velocity.
//! - An emitter whose `at` is a point in pixels stays there. One whose `at`
//!   is a region or a parameter stands where the engine last fired it from
//!   (with the body until then), and a part with `emitter = true` rides with
//!   the body, as the engine fires a part's emits from the NPC.
//! - Weapons go out as the fake's position packets with a weapon, as
//!   `autoturret` sends them ([`fire`]).
//! - With `classic_hp_bounty`, the body's bounty is its health in percent,
//!   so classic clients see it.
//! - An NPC's `look.radius` is sent to clients granted `ship_visual` through
//!   `shipvisual`. Its sprite sheet is a file of the NPC pack, which clients
//!   get once packs are served from bundles, so only the radius goes out yet.

use std::collections::BTreeMap;

use oss_npc::engine::{NpcMotion, fdiv};
use oss_proto::position::{C2SPosition, ExtraPositionData, status, weapon_type};

use crate::arena::ArenaId;
use crate::player::{ClientKind, PlayerId, Ship};
use crate::zone::Zone;

use super::super::shipvisual::{OwnVisual, Visual};

/// What the module needs of one NPC definition, read from its file.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NpcDef {
    /// Its display name.
    pub name: String,
    /// Its ship, 0–7.
    pub ship: u8,
    /// Its frequency.
    pub freq: u16,
    /// `look.radius`, if it has a look.
    pub look_radius: Option<u16>,
    /// `stats.position_hz`.
    pub position_hz: i64,
    /// `classic_hp_bounty`: show its health as its bounty.
    pub hp_bounty: bool,
    /// `stats.radius`: its body's hit circle.
    pub radius: i64,
    /// Its parts' hit circles: id, offset from the body, radius.
    pub parts: Vec<(String, (i64, i64), i64)>,
    /// Its emitters: the `[[emitter]]` entries, then the parts with
    /// `emitter = true`.
    pub emitters: Vec<EmitterDef>,
}

/// One `[[emitter]]` of an NPC.
#[derive(Debug, Clone, PartialEq)]
pub struct EmitterDef {
    /// Its id.
    pub id: String,
    /// Its ship, 0–7.
    pub ship: u8,
    /// Where it stands, when `at` is a point in pixels.
    pub at: Option<(i64, i64)>,
    /// A part with `emitter = true`: it rides with the body.
    pub part: bool,
}

impl NpcDef {
    /// Fake players the NPC needs: its body and its emitters.
    pub fn fakes(&self) -> usize {
        1 + self.emitters.len()
    }
}

fn int(v: Option<&toml::Value>) -> Option<i64> {
    v.and_then(toml::Value::as_integer)
}

/// Reads the definition of an NPC file that passed the check. `None` if it
/// doesn't parse, which the check has already reported.
pub fn read_def(text: &str) -> Option<(String, NpcDef)> {
    let t: toml::Table = text.parse().ok()?;
    let id = t.get("id")?.as_str()?.to_owned();
    let stats = t.get("stats")?.as_table()?;
    let ship = int(stats.get("ship")).unwrap_or(1).clamp(1, 8) as u8 - 1;
    let emitters = t
        .get("emitter")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let at = e.get("at").and_then(toml::Value::as_array).and_then(|a| {
                match (int(a.first()), int(a.get(1)), a.len()) {
                    (Some(x), Some(y), 2) => Some((x, y)),
                    _ => None,
                }
            });
            Some(EmitterDef {
                id: e.get("id")?.as_str()?.to_owned(),
                ship: int(e.get("ship")).unwrap_or(1).clamp(1, 8) as u8 - 1,
                at,
                part: false,
            })
        })
        .collect::<Vec<_>>();
    let parts = t
        .get("part")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|p| p.get("emitter").and_then(toml::Value::as_bool) == Some(true))
        .filter_map(|p| {
            Some(EmitterDef {
                id: p.get("id")?.as_str()?.to_owned(),
                ship: int(p.get("ship")).map_or(ship, |s| s.clamp(1, 8) as u8 - 1),
                at: None,
                part: true,
            })
        });
    let emitters = emitters.into_iter().chain(parts).collect();
    let circles = t
        .get("part")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let off = p.get("offset").and_then(toml::Value::as_array);
            let (ox, oy) = off.map_or((0, 0), |o| {
                (int(o.first()).unwrap_or(0), int(o.get(1)).unwrap_or(0))
            });
            Some((
                p.get("id")?.as_str()?.to_owned(),
                (ox, oy),
                int(p.get("radius"))?.clamp(1, 1024),
            ))
        })
        .collect();
    let def = NpcDef {
        name: t
            .get("name")
            .and_then(toml::Value::as_str)
            .unwrap_or(&id)
            .to_owned(),
        ship,
        freq: int(stats.get("freq")).unwrap_or(9999).clamp(0, 9999) as u16,
        look_radius: t
            .get("look")
            .and_then(|l| int(l.get("radius")))
            .map(|r| r.clamp(1, 1024) as u16),
        position_hz: int(stats.get("position_hz")).unwrap_or(10).clamp(1, 100),
        hp_bounty: t.get("classic_hp_bounty").and_then(toml::Value::as_bool) == Some(true),
        radius: int(stats.get("radius")).unwrap_or(14).clamp(1, 1024),
        parts: circles,
        emitters,
    };
    Some((id, def))
}

/// The definitions of a pack's NPC files, by id.
pub fn read_defs(files: &BTreeMap<String, String>) -> BTreeMap<String, NpcDef> {
    files
        .iter()
        .filter(|(path, _)| path.starts_with("server/npcs/") && path.ends_with(".npc.toml"))
        .filter_map(|(_, text)| read_def(text))
        .collect()
}

/// One emitter's fake player.
#[derive(Debug, Clone)]
pub struct EmitterFake {
    /// The emitter's id.
    pub id: String,
    /// Its fake player.
    pub pid: PlayerId,
    /// Its point, when its `at` is a fixed point.
    pub fixed: Option<(i64, i64)>,
    /// A part's emitter, which rides with the body.
    pub part: bool,
    /// Where the engine last fired it from.
    pub fired_at: Option<(i64, i64)>,
}

impl EmitterFake {
    /// Where it stands while the body is at `body`.
    fn at(&self, body: (i64, i64)) -> (i64, i64) {
        if self.part {
            return body;
        }
        self.fixed.or(self.fired_at).unwrap_or(body)
    }
}

/// One NPC's fake players and what was last sent for them.
#[derive(Debug, Clone)]
pub struct NpcFakes {
    /// The body.
    pub body: PlayerId,
    /// The emitters.
    pub emitters: Vec<EmitterFake>,
    /// Its health at spawn, for energy in percent.
    pub hp_max: i64,
    /// Its health as last reported.
    pub hp: i64,
    /// Show its health as the body's bounty.
    pub hp_bounty: bool,
    /// The NPC's own `position_hz`.
    pub npc_hz: i64,
    /// The engine tick of the next position due.
    pub next_send: i64,
    /// The last position sent and its tick.
    pub last: Option<(i64, i64, i64)>,
    /// The rotation last sent, 0–39.
    pub rotation: i8,
    /// The velocity last sent, pixels per 10 seconds.
    pub velocity: (i64, i64),
    /// The engine position at the last tick, in milli-pixels: a drone's
    /// velocity is its movement since.
    pub prev: Option<(i64, i64)>,
}

/// An NPC's motion on a tick, as its position packet carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Motion {
    /// Where it is, in pixels.
    pub at: (i64, i64),
    /// Its velocity, in pixels per 10 seconds (milli-pixels a tick).
    pub v: (i64, i64),
    /// Its facing, 0–39.
    pub rot: i8,
}

impl Motion {
    /// The motion of a living NPC from the engine's `m`, `f`'s NPC. A ship's
    /// velocity is the engine's for the tick; a drone, which has none, gets
    /// its movement since the last tick, except across a `warp`.
    pub fn of(f: &mut NpcFakes, m: &NpcMotion, warp: bool) -> Motion {
        let mut v = (m.vx, m.vy);
        if v == (0, 0)
            && !warp
            && let Some((px, py)) = f.prev
        {
            v = (m.x - px, m.y - py);
        }
        if warp {
            v = (0, 0);
        }
        f.prev = Some((m.x, m.y));
        Motion {
            at: (fdiv(m.x, 1000), fdiv(m.y, 1000)),
            v,
            rot: (m.rot % 40) as i8,
        }
    }
}

impl NpcFakes {
    /// Every fake player of the NPC.
    pub fn all(&self) -> impl Iterator<Item = PlayerId> + '_ {
        std::iter::once(self.body).chain(self.emitters.iter().map(|e| e.pid))
    }

    /// Its health in percent of its health at spawn.
    pub fn hp_percent(&self) -> i64 {
        self.hp.clamp(0, self.hp_max) * 100 / self.hp_max
    }

    /// Where its body was last sent, if it was.
    pub fn position(&self) -> Option<(i64, i64)> {
        self.last.map(|(x, y, _)| (x, y))
    }
}

/// Fake players made by this module now, across the zone.
pub fn count(zone: &Zone) -> usize {
    super::with(zone, |n| n.arenas.values().map(|a| a.fake_count()).sum()).unwrap_or(0)
}

/// Creates the fakes of a spawned NPC. `None` (with nothing left behind) if
/// the zone ran out of player slots.
pub fn create(
    zone: &mut Zone,
    arena: ArenaId,
    def: &NpcDef,
    hp_max: i64,
    now: i64,
) -> Option<NpcFakes> {
    let body = super::super::fake::create(zone, &def.name, arena, Ship(def.ship), def.freq)?;
    let mut emitters = Vec::new();
    for e in &def.emitters {
        let name = format!("{}·{}", def.name, e.id);
        match super::super::fake::create(zone, &name, arena, Ship(e.ship), def.freq) {
            Some(pid) => emitters.push(EmitterFake {
                id: e.id.clone(),
                pid,
                fixed: e.at,
                part: e.part,
                fired_at: None,
            }),
            None => {
                super::super::fake::end(zone, body);
                for e in emitters {
                    super::super::fake::end(zone, e.pid);
                }
                return None;
            }
        }
    }
    if let Some(r) = def.look_radius {
        if let Some(p) = zone.players.get_mut(body) {
            p.ext.insert(OwnVisual(Visual {
                radius_px: r,
                sheet: None,
            }));
        }
        super::super::shipvisual::refresh(zone, body);
    }
    Some(NpcFakes {
        body,
        emitters,
        hp_max: hp_max.max(1),
        hp: hp_max.max(1),
        hp_bounty: def.hp_bounty,
        npc_hz: def.position_hz,
        next_send: now,
        last: None,
        rotation: 0,
        velocity: (0, 0),
        prev: None,
    })
}

/// Ends an NPC's fakes, skipping any that are already gone (`?killfake`).
pub fn end(zone: &mut Zone, f: &NpcFakes) {
    for p in f.all() {
        if zone
            .players
            .get(p)
            .is_some_and(|p| p.kind == ClientKind::Fake)
        {
            super::super::fake::end(zone, p);
        }
    }
}

/// The ship rotation (0–39, 0 up, 10 right) of moving by (`dx`, `dy`).
fn rotation_of(dx: i64, dy: i64) -> i8 {
    let turns = (dx as f64).atan2(-(dy as f64)) / std::f64::consts::TAU;
    ((turns * 40.0).round() as i64).rem_euclid(40) as i8
}

fn px(v: i64) -> i16 {
    v.clamp(0, i64::from(i16::MAX)) as i16
}

fn speed(v: i64) -> i16 {
    v.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16
}

/// A position packet of one of the NPC's fakes at `at`, for `pid`,
/// rotation `rot` and velocity `v`.
fn packet(
    zone: &Zone,
    f: &NpcFakes,
    at: (i64, i64),
    pid: PlayerId,
    rot: i8,
    v: (i64, i64),
) -> C2SPosition {
    let energy = f.hp_percent() as i16;
    let mut p = C2SPosition {
        rotation: rot,
        time: zone.now().wire(),
        x_speed: speed(v.0),
        y_speed: speed(v.1),
        status: if pid == f.body { 0 } else { HIDDEN },
        x: px(at.0),
        y: px(at.1),
        bounty: if pid == f.body && f.hp_bounty {
            energy as u16
        } else {
            0
        },
        energy,
        extra: Some(ExtraPositionData {
            energy: energy as u16,
            ..Default::default()
        }),
        ..Default::default()
    };
    p.weapon.set_kind(weapon_type::NONE);
    p
}

/// The fewest ticks between two position packets sent early for a stop, a
/// start, a new facing or a new direction of travel: at most 25 a second for
/// an NPC that turns, or stops and starts, every tick, while what players
/// see of it stays within 40 ms of the engine (shots leave the nose, so the
/// facing players see matters more than skipping small turns would save).
pub const TURN_GAP: i64 = 4;

/// The status bits of a hidden emitter: stealth and cloak.
const HIDDEN: u8 = status::STEALTH | status::CLOAK;

/// Sends the NPC's motion `m` at engine tick `t`, with its health `hp`: at
/// once when `force` (a spawn or warp); when it stopped, started, turned to
/// a new facing or changed its direction of travel, at once but at most once
/// every [`TURN_GAP`] ticks; and otherwise at most at the
/// arena's `arena_hz` and the NPC's own rate.
pub fn send_position(
    zone: &mut Zone,
    f: &mut NpcFakes,
    m: Motion,
    hp: i64,
    t: i64,
    force: bool,
    arena_hz: i64,
) {
    f.hp = hp;
    let moving = m.v != (0, 0);
    let was = f.velocity != (0, 0);
    // a stop, a start, a new facing or a new direction of travel goes out at
    // once (extrapolating past a stop or start is what players see as
    // sliding or snapping), but no more than once every TURN_GAP ticks: a
    // change held back goes out when the gap is over, as it still differs
    // from what was sent
    let changed = moving != was
        || m.rot != f.rotation
        || (moving && rotation_of(m.v.0, m.v.1) != rotation_of(f.velocity.0, f.velocity.1));
    let gap_over = f.last.is_none_or(|(_, _, lt)| t >= lt + TURN_GAP);
    if !force && !(changed && gap_over) && t < f.next_send {
        return;
    }
    f.next_send = t + (100 / arena_hz.min(f.npc_hz).max(1)).max(1);
    let (x, y) = m.at;
    f.rotation = m.rot;
    f.velocity = m.v;
    f.last = Some((x, y, t));
    let body = packet(zone, f, (x, y), f.body, f.rotation, m.v);
    super::super::game::fake_position(zone, f.body, &body);
    for e in &f.emitters {
        let at = e.at((x, y));
        let moving = at == (x, y);
        let (rot, v) = if moving {
            (f.rotation, m.v)
        } else {
            (0, (0, 0))
        };
        let pkt = packet(zone, f, at, e.pid, rot, v);
        super::super::game::fake_position(zone, e.pid, &pkt);
    }
}

/// A projectile as the wire carries it: weapon type, level (0–3), and the
/// alternate bit (a mine for a bomb).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireWeapon {
    /// `weapon_type::*`.
    pub kind: u8,
    /// Level 0–3.
    pub level: u8,
    /// The alternate bit.
    pub alternate: bool,
}

/// The wire form of an emit's `weapon` at `level` (1–4). `None` for a
/// weapon the wire has no projectile for.
pub fn wire_weapon(weapon: &str, level: i64) -> Option<WireWeapon> {
    let level = (level.clamp(1, 4) - 1) as u8;
    let (kind, alternate, level) = match weapon {
        "bullet" => (weapon_type::BULLET, false, level),
        "bomb" => (weapon_type::BOMB, false, level),
        "mine" => (weapon_type::BOMB, true, level),
        "thor" => (weapon_type::THOR, false, 0),
        "burst" => (weapon_type::BURST, false, 0),
        "repel" => (weapon_type::REPEL, false, 0),
        _ => return None,
    };
    Some(WireWeapon {
        kind,
        level,
        alternate,
    })
}

/// Fires one projectile from the NPC: from the emitter `from` (an
/// `[[emitter]]` or an emitting part), or from the body, at `at` with
/// rotation `rot` (0–39). A hidden emitter is left standing there; the body
/// is not moved, so `at` for the body should be where it is. Returns the
/// fake that fired and the position packet it sent, for the hit estimate
/// ([`super::combat`]).
pub fn fire(
    zone: &mut Zone,
    f: &mut NpcFakes,
    from: Option<&str>,
    at: (i64, i64),
    rot: i64,
    w: WireWeapon,
) -> (PlayerId, C2SPosition) {
    let pid = match from.and_then(|id| f.emitters.iter_mut().find(|e| e.id == id)) {
        Some(e) => {
            if !e.part && e.fixed.is_none() {
                e.fired_at = Some(at);
            }
            e.pid
        }
        None => f.body,
    };
    let mut pkt = packet(zone, f, at, pid, rot.rem_euclid(40) as i8, (0, 0));
    pkt.weapon.set_kind(w.kind);
    pkt.weapon.set_level(w.level);
    pkt.weapon.set_alternate(w.alternate);
    super::super::game::fake_position(zone, pid, &pkt);
    (pid, pkt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotations() {
        assert_eq!(rotation_of(0, -5), 0);
        assert_eq!(rotation_of(5, 0), 10);
        assert_eq!(rotation_of(0, 5), 20);
        assert_eq!(rotation_of(-5, 0), 30);
        assert_eq!(rotation_of(5, -5), 5);
    }

    #[test]
    fn a_definition_reads_what_the_module_uses() {
        let (id, d) = read_def(
            "format = 1\nid = \"boss\"\nname = \"Big Boss\"\nlook = { sheet = \"a.png\", sprite = \"s\", radius = 40 }\n\
             [stats]\nhp = 100\nship = 4\nfreq = 77\nposition_hz = 5\n\
             [[emitter]]\nid = \"gun\"\nship = 2\nat = [800, 900]\n\
             [[emitter]]\nid = \"arm\"\nship = 3\nat = \"home\"\n",
        )
        .unwrap();
        assert_eq!(id, "boss");
        assert_eq!((d.name.as_str(), d.ship, d.freq), ("Big Boss", 3, 77));
        assert_eq!((d.look_radius, d.position_hz), (Some(40), 5));
        assert_eq!(d.emitters.len(), 2);
        assert_eq!(d.emitters[0].at, Some((800, 900)));
        assert_eq!(d.emitters[1].at, None);
        assert_eq!(d.fakes(), 3);
        assert!(!d.hp_bounty);
    }

    #[test]
    fn emitting_parts_are_emitters_that_ride_with_the_body() {
        let (_, d) = read_def(
            "format = 1\nid = \"crab\"\nclassic_hp_bounty = true\n[stats]\nhp = 100\nship = 4\n\
             [[part]]\nid = \"claw\"\nradius = 10\nemitter = true\n\
             [[part]]\nid = \"shell\"\nradius = 30\n\
             [[part]]\nid = \"eye\"\nradius = 5\nemitter = true\nship = 2\n",
        )
        .unwrap();
        assert!(d.hp_bounty);
        let e: Vec<(&str, u8, bool)> = d
            .emitters
            .iter()
            .map(|e| (e.id.as_str(), e.ship, e.part))
            .collect();
        assert_eq!(e, vec![("claw", 3, true), ("eye", 1, true)]);
        assert_eq!(d.fakes(), 3);
    }
}
