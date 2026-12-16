//! The fake players an NPC flies: one for its body, and one for each of its
//! emitters (the `[[emitter]]` entries it fires from), through the `fake`
//! module.
//!
//! - A body is named after the NPC, in `stats.ship` on `stats.freq`. An
//!   emitter is named `<npc>·<emitter id>` (cut to 20 characters), in its own
//!   ship on the same frequency, with the stealth and cloak bits set, so
//!   players don't see it.
//! - Positions go out through `game::fake_position`, at most at the arena's
//!   `[Npc] PositionHz` and at the NPC's own `stats.position_hz`. Rotation
//!   follows the direction the NPC last moved in; velocity is its movement
//!   since the last position, in the classic unit (pixels per 10 seconds);
//!   energy is its health in percent.
//! - An emitter whose `at` is a point in pixels stays there; any other `at`
//!   (a region, a parameter) rides with the body for now.
//! - An NPC's `look.radius` is sent to clients granted `ship_visual` through
//!   `shipvisual`. Its sprite sheet is a file of the NPC pack, which clients
//!   get once packs are served from bundles, so only the radius goes out yet.

use std::collections::BTreeMap;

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
    /// Its emitters.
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
            })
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

/// One NPC's fake players and what was last sent for them.
#[derive(Debug, Clone)]
pub struct NpcFakes {
    /// The body.
    pub body: PlayerId,
    /// The emitters, each with its fixed point if it has one.
    pub emitters: Vec<(PlayerId, Option<(i64, i64)>)>,
    /// Its health at spawn, for energy in percent.
    pub hp_max: i64,
    /// The NPC's own `position_hz`.
    pub npc_hz: i64,
    /// The engine tick of the next position due.
    pub next_send: i64,
    /// The last position sent and its tick.
    pub last: Option<(i64, i64, i64)>,
    /// The rotation last sent, 0–39.
    pub rotation: i8,
}

impl NpcFakes {
    /// Every fake player of the NPC.
    pub fn all(&self) -> impl Iterator<Item = PlayerId> + '_ {
        std::iter::once(self.body).chain(self.emitters.iter().map(|(p, _)| *p))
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
            Some(p) => emitters.push((p, e.at)),
            None => {
                super::super::fake::end(zone, body);
                for (p, _) in emitters {
                    super::super::fake::end(zone, p);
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
        npc_hz: def.position_hz,
        next_send: now,
        last: None,
        rotation: 0,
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

/// Sends the NPC's position at engine tick `t`, if one is due (or `force`,
/// for a warp), with its health `hp`: at most at the arena's `arena_hz` and
/// the NPC's own rate.
#[allow(clippy::too_many_arguments)]
pub fn send_position(
    zone: &mut Zone,
    f: &mut NpcFakes,
    (x, y): (i64, i64),
    hp: i64,
    t: i64,
    force: bool,
    arena_hz: i64,
) {
    if !force && t < f.next_send {
        return;
    }
    f.next_send = t + (100 / arena_hz.min(f.npc_hz).max(1)).max(1);
    let (mut vx, mut vy) = (0, 0);
    if let Some((lx, ly, lt)) = f.last
        && !force
    {
        let (dx, dy, dt) = (x - lx, y - ly, (t - lt).max(1));
        if dx != 0 || dy != 0 {
            f.rotation = rotation_of(dx, dy);
        }
        // pixels per tick, times 100 ticks a second, times 10
        (vx, vy) = (dx * 1000 / dt, dy * 1000 / dt);
    }
    f.last = Some((x, y, t));
    let energy = (hp.clamp(0, f.hp_max) * 100 / f.hp_max) as i16;
    let wire = zone.now().wire();
    let pos = |px_: (i64, i64), status_bits: u8, rot: i8, v: (i64, i64)| {
        let mut p = C2SPosition {
            rotation: rot,
            time: wire,
            x_speed: speed(v.0),
            y_speed: speed(v.1),
            status: status_bits,
            x: px(px_.0),
            y: px(px_.1),
            energy,
            extra: Some(ExtraPositionData {
                energy: energy as u16,
                ..Default::default()
            }),
            ..Default::default()
        };
        p.weapon.set_kind(weapon_type::NONE);
        p
    };
    let body = pos((x, y), 0, f.rotation, (vx, vy));
    super::super::game::fake_position(zone, f.body, &body);
    let hidden = status::STEALTH | status::CLOAK;
    for &(p, at) in &f.emitters {
        let e = match at {
            Some(pt) => pos(pt, hidden, 0, (0, 0)),
            None => pos((x, y), hidden, f.rotation, (vx, vy)),
        };
        super::super::game::fake_position(zone, p, &e);
    }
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
    }
}
