//! Players' shots at NPCs: the weapon tap.
//!
//! While an arena has an NPC world, a player's C2S position packet that
//! fires a weapon is recreated in an oss-sim copy of the arena (its map, and
//! the client settings the first shooter there has; rebuilt when the arena's
//! config changes), as a client recreates other players' shots
//! (`fire_remote`), if the shooter is within `[Npc] TrackPx` of a living
//! NPC. Like a client recreating another player's shot, the tap flies the
//! shot on by the packet's age (the shooter's latency, from its timestamp,
//! at most a second), so it is where it is on the shooter's screen now. The
//! NPCs it is tested against are where the engine has them on this tick,
//! which is where clients draw them: their positions go out with the
//! engine's own velocity, and at once on every stop and turn, so a client's
//! extrapolation keeps up with the engine. Each tick the copy flies its projectiles against the map's walls,
//! and the module tests each one's path against the NPCs' hit circles: their
//! parts first, then their bodies (`stats.radius`). A projectile that
//! strikes one ends there, and the hit goes to the world as `World::hit`
//! with the player, the part, the weapon and the arena's damage for it:
//!
//! - a bullet: `BulletDamageLevel` + `BulletDamageUpgrade` × its level;
//!   shrapnel that share in `ShrapnelDamagePercent`, or
//!   `InactiveShrapDamage` × its level while it is new; a burst,
//!   `BurstDamageLevel` once it has bounced;
//! - a bomb, mine or thor explodes where it strikes, or where it bursts on
//!   a wall: every NPC within its blast radius takes `BombDamageLevel`
//!   falling off with distance, as a ship would (with a thor's, an EMP's
//!   and a bouncing bomb's changes).
//!
//! Damage is the most a shot can do, not a random draw: the engine applies
//! armor, parts and phases to it. NPCs on the shooter's frequency are not
//! hit. The copy has no ships to hit, so proximity bombs go off only when
//! they strike, and a bomb that strikes an NPC leaves no shrapnel.
//!
//! **NPCs' shots at players: the hit estimate.** A quest's `hit_taken`
//! comes from the clients' own damage reports, so a client that never
//! reports would pass a no-hit goal. So each shot an NPC fires is also
//! flown in the copy ([`Tap::fire_npc`]; the copy is built at an NPC's first
//! shot too), and each tick its path is tested against the players in the
//! arena ([`victims`]): real players in a ship, alive, not on the shot's
//! frequency and not in a safe zone, where their last position puts them
//! now (moved on by its velocity for its age, at most [`MAX_AGE`]). A
//! player's circle is their ship's radius less [`ESTIMATE_SLACK_PX`], so a
//! shot that only grazes them, as the server places them, doesn't count. A
//! bullet, shrapnel or an armed burst that crosses it, or a bomb, mine or
//! thor that strikes it or bursts within its blast radius (less the same
//! slack), is a struck player; NPC shots never hit NPCs here.
//!
//! A struck player's own report wins ([`Estimates`]): the estimate waits
//! [`MAX_AGE`], and is dropped if the player's client reported damage within
//! [`MAX_AGE`] of it, before or after (the quest host tells it of each
//! report, [`reported`]); otherwise it becomes a `hit_taken`
//! ([`quest::hit_estimated`](super::quest::hit_estimated)). Struck again
//! while one waits, it stays one estimate.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Instant;

use oss_proto::Packet;
use oss_proto::position::{C2SPosition, status, weapon_type};
use oss_sim::{
    ArenaSettings, POS_SCALE, Pos, Projectile, ProjectileKind, RemoteState, RemoteWeapon,
    RemoteWeaponKind, TileMap,
};

use crate::arena::ArenaId;
use crate::player::{ClientKind, PlayerId};
use crate::zone::Zone;

use super::players::NpcDef;

/// The oldest a shot is flown on by, in ticks: a second. `fire_remote` flies
/// a weapon on by at most a second itself, and a packet older than that is
/// a stalled or lying connection rather than latency, so flying its shot
/// further would only let it hit what nobody saw it aim at.
pub const MAX_AGE: u32 = 100;

/// An NPC as the tap aims at it.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    /// Its index.
    pub npc: usize,
    /// Where it is, in pixels.
    pub at: (i64, i64),
    /// Its body's radius.
    pub radius: i64,
    /// Its frequency.
    pub freq: u16,
    /// Its parts: id, offset from the body, radius.
    pub parts: Vec<(String, (i64, i64), i64)>,
}

impl Target {
    /// The NPC `npc` of definition `def` at `at`.
    pub fn of(npc: usize, def: &NpcDef, at: (i64, i64)) -> Target {
        Target {
            npc,
            at,
            radius: def.radius,
            freq: def.freq,
            parts: def.parts.clone(),
        }
    }
}

/// One hit for the world: `World::hit(npc, pid, part, weapon, damage)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// The NPC.
    pub npc: usize,
    /// The shooter's pid.
    pub pid: i64,
    /// The part struck, if one was.
    pub part: Option<String>,
    /// `bullet`, `bomb`, `shrapnel`, `burst` or `thor`.
    pub weapon: &'static str,
    /// The arena's damage.
    pub damage: i64,
}

/// Pixels taken off a ship's radius when an NPC's shot is tested against a
/// player: the server places them where their last position says, which
/// may be a few pixels from where their client has them.
pub const ESTIMATE_SLACK_PX: i64 = 4;

/// A player as an NPC's shot is tested against them.
#[derive(Debug, Clone, PartialEq)]
pub struct Victim {
    /// Their pid.
    pub pid: i64,
    /// Where they are now, in pixels.
    pub at: (i64, i64),
    /// Their ship's radius less [`ESTIMATE_SLACK_PX`].
    pub radius: i64,
    /// Their frequency.
    pub freq: u16,
}

/// What a tick of the copy hit.
#[derive(Debug, Default, PartialEq)]
pub struct Stepped {
    /// Players' shots that hit NPCs.
    pub hits: Vec<Hit>,
    /// The pids NPCs' shots struck.
    pub struck: Vec<i64>,
}

/// An arena's oss-sim copy, built at the first shot near an NPC or by an
/// NPC.
pub struct Tap {
    sim: oss_sim::World,
    /// The fakes whose shots are NPCs'.
    npcs: BTreeSet<u16>,
}

/// The arena's client settings for the oss-sim copy, as player `p` gets them.
fn settings(zone: &Zone, p: PlayerId) -> Option<ArenaSettings> {
    let block = zone
        .iface::<dyn super::super::clientset::ClientSettings>()?
        .effective(zone, p)?;
    let cs = oss_proto::ClientSettings::decode(block.as_bytes()).ok()?;
    Some(ArenaSettings::from_client_settings(&cs))
}

/// The tile maps of arenas with a tap, by map checksum, shared: each
/// distinct map is kept for the life of the process, as anticheat's are.
#[derive(Default)]
struct TapMaps(HashMap<u32, TileMap>);

impl Tap {
    /// The copy of `arena`, with the settings player `p` has there.
    pub fn new(zone: &mut Zone, arena: ArenaId, p: PlayerId) -> Option<Tap> {
        let (crc, grid) = {
            let m = super::super::mapdata::arena_map(zone, arena)?;
            (m.crc, m.grid.clone())
        };
        let settings = settings(zone, p)?;
        let maps = zone.res.get_or_default::<TapMaps>();
        let map = maps
            .0
            .entry(crc)
            .or_insert_with(|| TileMap::from_cells(grid.cells()))
            .clone();
        Some(Tap {
            sim: oss_sim::World::new(map, settings, 0),
            npcs: BTreeSet::new(),
        })
    }

    /// Recreates a shot an NPC's fake `p` sent (`pos`, from
    /// [`super::players::fire`]), in `ship` on `freq`. It is tested against
    /// players, not NPCs.
    pub fn fire_npc(&mut self, p: PlayerId, ship: u8, freq: u16, pos: &C2SPosition) {
        self.npcs.insert(p.0);
        self.fire(p, ship, freq, pos, 0);
    }

    /// A ship's radius in the copy's settings, in pixels.
    pub fn ship_radius(&self, ship: u8) -> i64 {
        match self.sim.settings.ships[usize::from(ship) % 8].radius {
            0 => 14,
            r => i64::from(r),
        }
    }

    /// Projectiles in flight.
    pub fn in_flight(&self) -> usize {
        self.sim.projectiles.len()
    }

    /// Recreates the shot `pos` fired by player `p` in `ship` (0–7) on
    /// `freq`, `age` ticks ago (the packet's age: see the module docs).
    pub fn fire(&mut self, p: PlayerId, ship: u8, freq: u16, pos: &C2SPosition, age: u32) {
        let Some(w) = remote_weapon(pos) else {
            return;
        };
        let index = match self.sim.ship_index(p.0) {
            Some(i) if self.sim.ships[i].kind == ship.min(7) && self.sim.ships[i].freq == freq => i,
            _ => self.sim.add_remote_ship(p.0, ship, freq),
        };
        let st = RemoteState {
            x: i32::from(pos.x),
            y: i32::from(pos.y),
            x_speed: i32::from(pos.x_speed),
            y_speed: i32::from(pos.y_speed),
            direction: (pos.rotation.rem_euclid(40)) as u8,
            toggles: pos.status,
            bounty: u32::from(pos.bounty),
            energy: None,
        };
        let mut events = Vec::new();
        self.sim
            .fire_remote(index, &st, w, age.min(MAX_AGE), &mut events);
    }

    /// Whether NPC `owner`'s fake fired the projectile.
    fn npcs(&self, pr: &Projectile) -> bool {
        self.npcs.contains(&pr.owner)
    }

    /// Flies the projectiles one tick: what players' shots hit of the NPCs
    /// `targets`, and which of `victims` NPCs' shots struck.
    pub fn step(&mut self, targets: &[Target], victims: &[Victim]) -> Stepped {
        let mut out = Stepped::default();
        if self.sim.projectiles.is_empty() {
            return out;
        }
        let before: BTreeMap<u32, Projectile> = self
            .sim
            .projectiles
            .iter()
            .filter(|p| p.is_bomb_like())
            .map(|p| (p.id, p.clone()))
            .collect();
        let events = self.sim.step(&[]);
        let hits = &mut out.hits;
        // bombs that burst on their own (a wall, their time): splash
        let alive: Vec<u32> = self.sim.projectiles.iter().map(|p| p.id).collect();
        let mut gone: Vec<&Projectile> =
            before.values().filter(|p| !alive.contains(&p.id)).collect();
        for ev in &events {
            if let oss_sim::world::Event::Explosion {
                pos, kind, level, ..
            } = ev
                && let Some(k) = gone
                    .iter()
                    .position(|p| p.kind == *kind && p.level == *level)
            {
                let pr = gone.remove(k);
                if self.npcs(pr) {
                    out.struck
                        .extend(blasted(self.blast(pr), px(*pos), pr.freq, victims));
                } else {
                    hits.extend(self.splash(pr, *pos, targets));
                }
            }
        }
        // what struck an NPC, or a player
        let mut struck = Vec::new();
        for pr in &self.sim.projectiles {
            if self.npcs(pr) {
                let Some(v) = strike_victim(pr, victims) else {
                    continue;
                };
                // a burst not yet armed flies on through, as past an NPC
                if pr.is_bomb_like() {
                    struck.push(pr.id);
                    out.struck
                        .extend(blasted(self.blast(pr), px(pr.pos), pr.freq, victims));
                } else if self.direct(pr).is_some_and(|(_, d)| d > 0) {
                    struck.push(pr.id);
                    out.struck.push(v.pid);
                }
                continue;
            }
            let Some((t, part)) = strike(pr, targets) else {
                continue;
            };
            struck.push(pr.id);
            if pr.is_bomb_like() {
                hits.extend(self.splash(pr, pr.pos, targets));
            } else if let Some((weapon, damage)) = self.direct(pr) {
                hits.push(Hit {
                    npc: t.npc,
                    pid: i64::from(pr.owner),
                    part,
                    weapon,
                    damage,
                });
            }
        }
        self.sim.projectiles.retain(|p| !struck.contains(&p.id));
        out.struck.sort_unstable();
        out.struck.dedup();
        out
    }

    /// A bomb's, mine's or thor's blast radius, in pixels.
    fn blast(&self, pr: &Projectile) -> i64 {
        let level = i64::from(pr.level)
            + if pr.kind == ProjectileKind::Thor {
                3
            } else {
                0
            };
        i64::from(self.sim.settings.bomb_explode_pixels) * (1 + level)
    }

    /// A bullet's, shrapnel's or burst's damage; `None` for a burst not yet
    /// armed and a decoy.
    fn direct(&self, pr: &Projectile) -> Option<(&'static str, i64)> {
        let a = &self.sim.settings;
        let bullet = i64::from(a.bullet_damage_level)
            + i64::from(a.bullet_damage_upgrade) * i64::from(pr.level);
        match pr.kind {
            ProjectileKind::Bullet => Some(("bullet", bullet)),
            ProjectileKind::Shrapnel => {
                let young = self.sim.tick.wrapping_sub(pr.spawn_tick) <= 25;
                let d = if young {
                    i64::from(a.inactive_shrap_damage) * i64::from(pr.level)
                } else {
                    bullet * i64::from(a.shrapnel_damage_percent) / 1000
                };
                Some(("shrapnel", d))
            }
            ProjectileKind::Burst if pr.armed => Some(("burst", i64::from(a.burst_damage_level))),
            _ => None,
        }
    }

    /// A bomb's, mine's or thor's blast at `at`: each target within its
    /// radius, its damage falling off with distance.
    fn splash(&self, pr: &Projectile, at: Pos, targets: &[Target]) -> Vec<Hit> {
        let a = &self.sim.settings;
        let (mut dmg, mut level) = (i64::from(a.bomb_damage_level), i64::from(pr.level));
        let weapon = if pr.kind == ProjectileKind::Thor {
            dmg += dmg * level * level;
            level += 3;
            "thor"
        } else {
            "bomb"
        };
        if pr.emp {
            dmg = dmg * i64::from(a.ebomb_damage_percent) / 1000;
        }
        let bounces = self
            .sim
            .ships
            .iter()
            .find(|s| s.id == pr.owner)
            .is_some_and(|s| a.ships[usize::from(s.kind) % 8].bomb_bounce_count > 0);
        if bounces {
            dmg = dmg * i64::from(a.bbomb_damage_percent) / 1000;
        }
        let radius = i64::from(a.bomb_explode_pixels) * (1 + level);
        if radius <= 0 || dmg <= 0 {
            return Vec::new();
        }
        let (x, y) = px(at);
        targets
            .iter()
            .filter(|t| t.freq != pr.freq)
            .filter_map(|t| {
                let d = dist((x, y), t.at);
                (d < radius).then(|| Hit {
                    npc: t.npc,
                    pid: i64::from(pr.owner),
                    part: None,
                    weapon,
                    damage: (radius - d) * dmg / radius,
                })
            })
            .filter(|h| h.damage > 0)
            .collect()
    }
}

/// The oss-sim weapon of a position packet's weapon, if it fires one.
fn remote_weapon(pos: &C2SPosition) -> Option<RemoteWeapon> {
    let w = pos.weapon;
    let kind = match w.kind() {
        weapon_type::BULLET => RemoteWeaponKind::Bullet,
        weapon_type::BOUNCE_BULLET => RemoteWeaponKind::BouncingBullet,
        weapon_type::BOMB => RemoteWeaponKind::Bomb,
        weapon_type::PROX_BOMB => RemoteWeaponKind::ProximityBomb,
        weapon_type::BURST => RemoteWeaponKind::Burst,
        weapon_type::THOR => RemoteWeaponKind::Thor,
        _ => return None,
    };
    Some(RemoteWeapon {
        kind,
        level: w.level(),
        alternate: w.alternate(),
        shrap: w.shrap(),
        shrap_level: w.shrap_level(),
        shrap_bouncing: w.shrap_bouncing(),
    })
}

fn px(p: Pos) -> (i64, i64) {
    (p.x.div_euclid(POS_SCALE), p.y.div_euclid(POS_SCALE))
}

fn dist(a: (i64, i64), b: (i64, i64)) -> i64 {
    let (dx, dy) = (a.0 - b.0, a.1 - b.1);
    ((dx * dx + dy * dy) as f64).sqrt() as i64
}

/// The nearest distance from `c` to the segment `a`–`b`, in pixels.
fn seg_dist(a: (i64, i64), b: (i64, i64), c: (i64, i64)) -> i64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    if len2 == 0 {
        return dist(a, c);
    }
    let t = ((c.0 - a.0) * dx + (c.1 - a.1) * dy).clamp(0, len2);
    let p = (a.0 + dx * t / len2, a.1 + dy * t / len2);
    dist(p, c)
}

/// The target `pr` struck this tick, and the part, if any: the first along
/// its path among those it passed within reach of.
fn strike<'t>(pr: &Projectile, targets: &'t [Target]) -> Option<(&'t Target, Option<String>)> {
    if pr.kind == ProjectileKind::Decoy {
        return None;
    }
    let (from, to) = (px(pr.prev_pos), px(pr.pos));
    let mut best: Option<(i64, &Target, Option<String>)> = None;
    for t in targets.iter().filter(|t| t.freq != pr.freq) {
        // its parts first: a part struck takes the hit, not the body under it
        let circles = t
            .parts
            .iter()
            .map(|(id, (ox, oy), r)| ((t.at.0 + ox, t.at.1 + oy), *r, Some(id.clone())))
            .chain(std::iter::once((t.at, t.radius, None)));
        for (centre, r, part) in circles {
            if seg_dist(from, to, centre) > r {
                continue;
            }
            let along = dist(from, centre);
            let mine = best.as_ref().is_some_and(|b| b.1.npc == t.npc);
            if part.is_none() && mine {
                break;
            }
            if best.as_ref().is_none_or(|b| along < b.0) {
                best = Some((along, t, part));
            }
        }
    }
    best.map(|(_, t, part)| (t, part))
}

/// The victim `pr` crossed this tick, if any: the first along its path.
fn strike_victim<'v>(pr: &Projectile, victims: &'v [Victim]) -> Option<&'v Victim> {
    if pr.kind == ProjectileKind::Decoy {
        return None;
    }
    let (from, to) = (px(pr.prev_pos), px(pr.pos));
    victims
        .iter()
        .filter(|v| v.freq != pr.freq && seg_dist(from, to, v.at) <= v.radius)
        .min_by_key(|v| dist(from, v.at))
}

/// The pids within a blast of `radius` at `at` (less the slack), not on
/// `freq`.
fn blasted(radius: i64, at: (i64, i64), freq: u16, victims: &[Victim]) -> Vec<i64> {
    victims
        .iter()
        .filter(|v| v.freq != freq && dist(at, v.at) < radius - ESTIMATE_SLACK_PX)
        .map(|v| v.pid)
        .collect()
}

/// The players NPCs' shots in `arena` are tested against now (see the
/// module docs), with ship radii from `tap`.
pub fn victims(zone: &Zone, arena: ArenaId, tap: &Tap) -> Vec<Victim> {
    let now = zone.now().wire();
    zone.players
        .in_arena(arena)
        .filter(|p| p.kind != ClientKind::Fake && !p.ship.is_spec())
        .filter(|p| p.pos.status & status::SAFEZONE == 0 && !super::is_dead(zone, p.id))
        .map(|p| {
            let age = i64::from(now.wrapping_sub(p.pos.time).min(MAX_AGE));
            // speeds are pixels per 10 s, ages in ticks of 10 ms
            let at = (
                i64::from(p.pos.x) + i64::from(p.pos.xspeed) * age / 1000,
                i64::from(p.pos.y) + i64::from(p.pos.yspeed) * age / 1000,
            );
            Victim {
                pid: i64::from(p.id.0),
                at,
                radius: (tap.ship_radius(p.ship.0) - ESTIMATE_SLACK_PX).max(1),
                freq: p.freq,
            }
        })
        .collect()
}

/// An arena's estimated hits waiting on the players' own reports (see the
/// module docs), by tick.
#[derive(Debug, Default)]
pub struct Estimates {
    /// Struck players, and the tick of the estimate.
    pending: BTreeMap<i64, u64>,
    /// The tick of each player's last damage report.
    reported: BTreeMap<i64, u64>,
}

impl Estimates {
    /// Player `pid` was struck at tick `now`; one estimate already waiting
    /// stays the one.
    pub fn struck(&mut self, pid: i64, now: u64) {
        self.pending.entry(pid).or_insert(now);
    }

    /// Player `pid`'s client reported damage at tick `now`.
    pub fn reported(&mut self, pid: i64, now: u64) {
        self.reported.insert(pid, now);
    }

    /// Forgets player `pid` (they left the arena).
    pub fn forget(&mut self, pid: i64) {
        self.pending.remove(&pid);
        self.reported.remove(&pid);
    }

    /// The estimates no report answered, now [`MAX_AGE`] old: each a
    /// `hit_taken` for its player. Those a report answered are dropped.
    pub fn due(&mut self, now: u64) -> Vec<i64> {
        let window = u64::from(MAX_AGE);
        let reported = &self.reported;
        let mut due = Vec::new();
        self.pending.retain(|pid, at| {
            if reported.get(pid).is_some_and(|r| r.abs_diff(*at) <= window) {
                return false;
            }
            if now.saturating_sub(*at) < window {
                return true;
            }
            due.push(*pid);
            false
        });
        self.reported
            .retain(|_, r| now.saturating_sub(*r) <= 2 * window);
        due
    }

    /// Whether nothing waits.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Player `pid`'s client in `arena` reported damage: an estimate of a hit
/// on them within [`MAX_AGE`] is dropped, their report being the hit.
pub fn reported(zone: &mut Zone, arena: ArenaId, pid: i64) {
    let now = zone.now().0;
    super::with(zone, |n| {
        if let Some(st) = n.arenas.get_mut(&arena) {
            st.estimates.reported(pid, now);
        }
    });
}

/// Whether player `p` may shoot NPCs now: a real player, in a ship.
pub fn shooter(zone: &Zone, p: PlayerId) -> Option<(ArenaId, u8, u16)> {
    let pl = zone.players.get(p)?;
    if pl.kind == ClientKind::Fake || pl.ship.is_spec() {
        return None;
    }
    Some((pl.arena?, pl.ship.0, pl.freq))
}

/// The weapon tap: a C2S position packet from player `p`. A shot fired
/// within `TrackPx` of a living NPC is recreated in the arena's copy. A shot
/// taken counts in the arena's hit tracking time
/// ([`Timings`](super::world::Timings)), from its arena's lookup on; a
/// position with no shot, or one far from every NPC, is not counted.
pub fn on_position(zone: &mut Zone, p: PlayerId, pkt: &[u8]) {
    let Ok(pos) = C2SPosition::decode(pkt) else {
        return;
    };
    if remote_weapon(&pos).is_none() {
        return;
    }
    let Some((arena, ship, freq)) = shooter(zone, p) else {
        return;
    };
    let start = Instant::now();
    if take_shot(zone, p, &pos, (arena, ship, freq)) {
        let ns = super::world::ns_since(start);
        super::with(zone, |n| {
            if let Some(st) = n.arenas.get_mut(&arena) {
                st.timings.track_ns = st.timings.track_ns.saturating_add(ns);
                st.timings.track_calls += 1;
            }
        });
    }
}

/// [`on_position`]'s shot from `p`, in `arena` in `ship` on `freq`:
/// whether the tap took it.
fn take_shot(
    zone: &mut Zone,
    p: PlayerId,
    pos: &C2SPosition,
    (arena, ship, freq): (ArenaId, u8, u16),
) -> bool {
    let at = (i64::from(pos.x), i64::from(pos.y));
    // the packet's age in ticks, as `game` reads a position's latency
    let age = (zone.now().wire().wrapping_sub(pos.time) as i32).clamp(0, MAX_AGE as i32) as u32;
    let (near, has_tap) = super::with(zone, |n| {
        n.arenas.get(&arena).map_or((false, false), |st| {
            (super::world::tracked(st, at), st.tap.is_some())
        })
    })
    .unwrap_or((false, false));
    if !near {
        return false;
    }
    let new = if has_tap {
        None
    } else {
        match Tap::new(zone, arena, p) {
            Some(t) => Some(t),
            None => return false,
        }
    };
    super::with(zone, |n| {
        if let Some(st) = n.arenas.get_mut(&arena) {
            if let Some(t) = new {
                st.tap.get_or_insert(t);
            }
            if let Some(t) = st.tap.as_mut() {
                t.fire(p, ship, freq, pos, age);
            }
        }
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_and_circles() {
        assert_eq!(seg_dist((0, 0), (10, 0), (5, 3)), 3);
        assert_eq!(seg_dist((0, 0), (10, 0), (13, 4)), 5);
        assert_eq!(seg_dist((0, 0), (0, 0), (3, 4)), 5);
    }

    fn target(npc: usize, at: (i64, i64), parts: Vec<(String, (i64, i64), i64)>) -> Target {
        Target {
            npc,
            at,
            radius: 14,
            freq: 9999,
            parts,
        }
    }

    fn bullet(from: (i64, i64), to: (i64, i64), freq: u16) -> Projectile {
        let mut p = Projectile {
            id: 1,
            owner: 3,
            freq,
            kind: ProjectileKind::Bullet,
            level: 0,
            pos: Pos::new(to.0 * POS_SCALE, to.1 * POS_SCALE),
            vel: Default::default(),
            spawn_tick: 0,
            end_tick: 100,
            prev_pos: Pos::new(from.0 * POS_SCALE, from.1 * POS_SCALE),
            bouncing: false,
            bounces_left: 0,
            emp: false,
            proximity: false,
            shrap: 0,
            shrap_level: 0,
            shrap_bouncing: false,
            armed: false,
            prox: None,
            rng_seed: 0,
            launch_rotation: 0,
        };
        p.level = 1;
        p
    }

    fn victim(pid: i64, at: (i64, i64), freq: u16) -> Victim {
        Victim {
            pid,
            at,
            radius: 10,
            freq,
        }
    }

    #[test]
    fn an_npcs_shot_strikes_the_first_player_on_its_path_not_on_its_freq() {
        let vs = vec![
            victim(1, (100, 0), 0),
            victim(2, (50, 0), 0),
            victim(3, (30, 0), 9999),
        ];
        let pr = bullet((0, 0), (120, 0), 9999);
        assert_eq!(strike_victim(&pr, &vs).map(|v| v.pid), Some(2));
        // a graze, outside the circle less the slack, misses
        assert!(strike_victim(&bullet((0, 11), (120, 11), 9999), &vs).is_none());
        assert!(strike_victim(&bullet((0, 10), (120, 10), 9999), &vs).is_some());
        assert_eq!(blasted(30, (60, 0), 9999, &vs), vec![2]);
        assert_eq!(blasted(30, (60, 0), 0, &vs), Vec::<i64>::new());
    }

    #[test]
    fn a_report_within_the_window_wins_over_an_estimate() {
        let w = u64::from(MAX_AGE);
        let mut e = Estimates::default();
        // unanswered: due once MAX_AGE old, and only once
        e.struck(1, 1000);
        e.struck(1, 1050);
        assert!(e.due(1000 + w - 1).is_empty());
        assert_eq!(e.due(1000 + w), vec![1]);
        assert!(e.due(1000 + 3 * w).is_empty());
        // a report after it, within the window, drops it
        e.struck(2, 2000);
        e.reported(2, 2000 + w);
        assert!(e.due(2000 + w).is_empty());
        assert!(e.is_empty());
        // and one before it
        e.reported(3, 3000);
        e.struck(3, 3000 + w);
        assert!(e.due(3000 + 2 * w).is_empty());
        // one too long before it doesn't
        e.reported(4, 4000);
        e.struck(4, 4000 + w + 1);
        assert_eq!(e.due(4000 + 2 * w + 1), vec![4]);
    }

    #[test]
    fn a_path_strikes_the_first_npc_and_its_part() {
        let ts = vec![
            target(0, (100, 0), vec![]),
            target(1, (50, 0), vec![("eye".into(), (0, -20), 6)]),
        ];
        let (t, part) = strike(&bullet((0, 0), (120, 0), 0), &ts).unwrap();
        assert_eq!((t.npc, part), (1, None));
        let (t, part) = strike(&bullet((0, -20), (120, -20), 0), &ts).unwrap();
        assert_eq!((t.npc, part.as_deref()), (1, Some("eye")));
        assert!(strike(&bullet((0, 40), (120, 40), 0), &ts).is_none());
        // its own frequency passes through
        assert!(strike(&bullet((0, 0), (120, 0), 9999), &ts).is_none());
    }
}
