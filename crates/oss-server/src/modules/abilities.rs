//! Abilities: what a usable item does when its owner sends `USE` (spec page
//! `shop`, which leaves the effect to the server). The `items` module runs
//! the page's request rules, then asks the item's [`Ability`] whether the
//! use can happen now, stores the use (one item consumed, the cooldown
//! started), and only then applies the ability.
//!
//! An item becomes an ability with `Ability = <name>` in its catalogue
//! section; see [`ABILITIES`] for the names. Abilities work only in arenas
//! that set `Items:Abilities = 1` (default 0: every item answers
//! `not_usable` there, with [`ABILITIES_OFF`]).
//!
//! **Refusals.** An ability that can't act now refuses with one of the
//! messages below, sent as `RESULT` `refused` (11). A refused use consumes
//! nothing and starts no cooldown. A pack may match these strings to show
//! its own text:
//!
//! - [`ABILITIES_OFF`] (status `not_usable`, not `refused`)
//! - [`REPAIR_DEAD`]
//! - [`BLINK_DEAD`]
//! - [`BLINK_SAFE`]
//! - [`BLINK_NO_ROOM`]
//! - [`BLINK_NO_MAP`]
//! - [`NO_ABILITY`]
//!
//! **Repeated refusals.** A refused use starts no cooldown, and an ability's
//! check can cost real time (blink at radius 255). So a player may be
//! refused [`REFUSAL_BURST`] times within [`REFUSAL_WINDOW`] ticks; after
//! that, a `USE` is answered `busy` without the ability being asked, until
//! the oldest refusal leaves the window ([`check_use`]).
//!
//! A spectator's `USE` is answered `wrong_ship` by the page's own rules,
//! before any ability is asked.
//!
//! **Dead** means killed and not yet back: from the kill until
//! `Kill:EnterDelay` ticks later, or an earlier ship change.

use oss_proto::common::prize;
use oss_proto::s2c::{PrizeReceive, WarpTo};

use crate::arena::ArenaId;
use crate::net::SendFlags;
use crate::player::PlayerId;
use crate::time::Ticks;
use crate::zone::Zone;

use super::anticheat;
use super::game::{Kill, ShipFreqChange};
use super::mapdata;

/// `USE` in an arena without `Items:Abilities = 1`.
pub const ABILITIES_OFF: &str = "Abilities are off in this arena.";
/// `repair` while dead.
pub const REPAIR_DEAD: &str = "You can't repair while dead.";
/// `blink` while dead.
pub const BLINK_DEAD: &str = "You can't blink while dead.";
/// `blink` in a safe zone.
pub const BLINK_SAFE: &str = "You can't blink in a safe zone.";
/// `blink` with a wall right ahead.
pub const BLINK_NO_ROOM: &str = "There's no room to blink ahead.";
/// `blink` in an arena with no map loaded (`mapdata` not loaded). An arena
/// without a map file is not this case: clients are sent an empty fallback
/// map and the server loads the same, so blink sees open space.
pub const BLINK_NO_MAP: &str = "Blink needs the arena's map.";
/// `USE` of an item whose `Ability` is no longer one the server knows
/// (the configuration changed after the catalogue was loaded).
pub const NO_ABILITY: &str = "That item does nothing here.";

/// `blink`'s distance when the item doesn't set `BlinkTiles`.
pub const DEFAULT_BLINK_TILES: i32 = 10;
/// The longest blink `BlinkTiles` may ask for.
pub const MAX_BLINK_TILES: i32 = 100;

/// The position-packet status bit for "in a safe zone".
const SAFE_ZONE: u8 = 0x20;
/// The safe-zone map tile.
pub const SAFE_TILE: u8 = 171;
/// A ship's radius in pixels when its `Radius` setting is 0 or missing.
pub const DEFAULT_RADIUS: i32 = 14;
/// The largest radius blink honours: the client keeps `Radius` in 8 bits.
pub const MAX_RADIUS: i32 = 255;
/// How far a ship warped to a tile's centre may sit from where its path
/// actually ends: the warp packet names tiles, so up to half a tile. A
/// landing that falls back on this slack may overlap a wall by up to this
/// much, though the path to it never crosses one.
const SNAP_SLACK: f64 = 8.0;
/// Refused uses a player may have within [`REFUSAL_WINDOW`] before further
/// uses are answered `busy` without being checked.
pub const REFUSAL_BURST: usize = 4;
/// The window, in ticks, [`REFUSAL_BURST`] counts refusals in.
pub const REFUSAL_WINDOW: u64 = 100;

/// One use of an ability: who, where, and the item's catalogue section (for
/// settings of the ability's own, such as `BlinkTiles`).
#[derive(Debug, Clone, Copy)]
pub struct Use<'a> {
    /// The player using it.
    pub player: PlayerId,
    /// Their arena.
    pub arena: ArenaId,
    /// The item.
    pub item_id: u16,
    /// The item's section in the global configuration (`Item<id>`).
    pub section: &'a str,
}

/// What an item does when used.
pub trait Ability: Send + Sync {
    /// The name `Ability = ` gives in the catalogue.
    fn name(&self) -> &'static str;
    /// Whether the use can happen now: `Err` with the message to send
    /// refuses it, and nothing is consumed or started.
    fn check(&self, zone: &Zone, u: &Use<'_>) -> Result<(), &'static str>;
    /// Does it. Runs only after [`Ability::check`] passed and the use was
    /// stored.
    fn apply(&self, zone: &mut Zone, u: &Use<'_>);
}

/// Fills the ship's energy (the full-charge prize).
pub struct Repair;

impl Ability for Repair {
    fn name(&self) -> &'static str {
        "repair"
    }

    fn check(&self, zone: &Zone, u: &Use<'_>) -> Result<(), &'static str> {
        if is_dead(zone, u.player) {
            return Err(REPAIR_DEAD);
        }
        Ok(())
    }

    fn apply(&self, zone: &mut Zone, u: &Use<'_>) {
        let mut buf = Vec::with_capacity(8);
        oss_proto::Packet::encode(
            &PrizeReceive {
                count: 1,
                prize: prize::FULL_CHARGE,
            },
            &mut buf,
        );
        zone.send(u.player, &buf, SendFlags::RELIABLE);
        anticheat::prize_taken(zone, u.player, i32::from(prize::FULL_CHARGE));
    }
}

/// Moves the ship up to `BlinkTiles` tiles (default [`DEFAULT_BLINK_TILES`])
/// along its heading. The ship's disc (its `Radius` setting) is swept along
/// the path in pixels ([`blink_path`]), so the path never crosses a wall,
/// however thin or diagonal, and a ship already touching a wall can still
/// blink along it or away from it. The landing is a tile's centre, which may
/// overlap a wall by up to half a tile where no centre fits cleanly. Refused while dead, in
/// a safe zone (the client's safe-zone bit, or the server's map tile under
/// the ship), with no room to move, or with no map loaded.
pub struct Blink;

impl Blink {
    fn tiles(zone: &Zone, section: &str) -> i32 {
        zone.cfg
            .global()
            .get_int(section, "BlinkTiles", DEFAULT_BLINK_TILES)
            .clamp(1, MAX_BLINK_TILES)
    }
}

impl Ability for Blink {
    fn name(&self) -> &'static str {
        "blink"
    }

    fn check(&self, zone: &Zone, u: &Use<'_>) -> Result<(), &'static str> {
        if is_dead(zone, u.player) {
            return Err(BLINK_DEAD);
        }
        let Some(p) = zone.players.get(u.player) else {
            return Err(BLINK_NO_ROOM);
        };
        let Some(map) = mapdata::arena_map(zone, u.arena) else {
            return Err(BLINK_NO_MAP);
        };
        // The client's safe-zone bit, or the server's own map under the ship.
        let under = map.tile(i32::from(p.pos.x) / 16, i32::from(p.pos.y) / 16);
        if p.pos.status & SAFE_ZONE != 0 || under == SAFE_TILE {
            return Err(BLINK_SAFE);
        }
        blink_target(zone, u).map(|_| ()).ok_or(BLINK_NO_ROOM)
    }

    fn apply(&self, zone: &mut Zone, u: &Use<'_>) {
        let Some((x, y)) = blink_target(zone, u) else {
            return;
        };
        let mut buf = Vec::with_capacity(5);
        oss_proto::Packet::encode(
            &WarpTo {
                x: x as i16,
                y: y as i16,
            },
            &mut buf,
        );
        zone.send(u.player, &buf, SendFlags::RELIABLE);
        anticheat::excuse(zone, u.player, anticheat::Excuse::Jump);
    }
}

/// The ship's radius in pixels (`<ship>:Radius` in the arena's settings;
/// 0 or missing means [`DEFAULT_RADIUS`], and more than [`MAX_RADIUS`] is
/// [`MAX_RADIUS`]).
pub fn ship_radius(zone: &Zone, arena: ArenaId, ship: u8) -> i32 {
    let Some(name) = crate::clientset::names::SHIP_NAMES.get(usize::from(ship)) else {
        return DEFAULT_RADIUS;
    };
    match zone
        .arenas
        .get(arena)
        .map_or(0, |a| a.cfg.get_int(name, "Radius", 0))
    {
        r if r > 0 => r.min(MAX_RADIUS),
        _ => DEFAULT_RADIUS,
    }
}

/// The tile `blink` lands on, or `None` if there's no room ahead (or no map).
fn blink_target(zone: &Zone, u: &Use<'_>) -> Option<(i32, i32)> {
    let p = zone.players.get(u.player)?;
    let map = mapdata::arena_map(zone, u.arena)?;
    let free =
        |x: i32, y: i32| (0..1024).contains(&x) && (0..1024).contains(&y) && map.tile(x, y) == 0;
    blink_path(
        (i32::from(p.pos.x), i32::from(p.pos.y)),
        p.pos.rotation,
        Blink::tiles(zone, u.section),
        ship_radius(zone, u.arena, p.ship.0),
        free,
    )
}

/// A wall face a ship can press against: the line along a tile edge
/// (vertical?, coordinate in pixels, the side the ship is on), or a wall
/// tile the ship's centre is inside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Face {
    Line(bool, i32, i8),
    Inside(i32, i32),
}

/// The tile a blink lands on, or `None` if the ship can't move off its
/// tile. The ship is a disc of `radius` pixels (clamped to 1-255) at the
/// pixel position `from`, moving up to `tiles` tiles along `rotation`
/// (0-39, 0 = up, clockwise; `tiles` is capped at [`MAX_BLINK_TILES`]); a
/// tile is a wall unless `free`.
///
/// - **The path:** the disc is swept along the line in steps of at most a
///   quarter of its radius, and stops before it overlaps any wall more than
///   it overlapped that same wall face at the start. Overlap at the start is
///   allowed (a ship touching a wall), so the ship can slide along a wall or
///   move away from it, never further into it; a face it did not touch at
///   the start may not be entered at all, even where it joins the one it
///   did (a corner). A wall the line crosses, even at a single corner,
///   overlaps the disc for at least its diameter, so no step skips one.
/// - **The landing:** the warp packet names a tile and the ship appears at
///   its centre, up to half a tile from where the path ends. Of the tiles
///   the path passes, the ship lands on the furthest whose centre it fits
///   at as cleanly as the path did; where none fits (a corridor barely
///   wider than the ship, which a tile centre can't sit in the middle of),
///   on the furthest within the half tile a centre can be off. So the
///   landing, unlike the path, may overlap a wall by up to half a tile.
pub fn blink_path(
    from: (i32, i32),
    rotation: u8,
    tiles: i32,
    radius: i32,
    free: impl Fn(i32, i32) -> bool,
) -> Option<(i32, i32)> {
    let r = f64::from(radius.clamp(1, MAX_RADIUS));
    let angle = f64::from(rotation % 40) * std::f64::consts::TAU / 40.0;
    let (dx, dy) = (angle.sin(), -angle.cos());
    let start = (f64::from(from.0), f64::from(from.1));
    let tile_of = |x: f64, y: f64| ((x / 16.0).floor() as i32, (y / 16.0).floor() as i32);
    let full = f64::from(tiles.clamp(0, MAX_BLINK_TILES)) * 16.0;
    // Every tile the sweep can touch, looked up once: whether it is a wall.
    let end = (start.0 + dx * full, start.1 + dy * full);
    let (bx0, by0) = tile_of(start.0.min(end.0) - r - 1.0, start.1.min(end.1) - r - 1.0);
    let (bx1, by1) = tile_of(start.0.max(end.0) + r + 1.0, start.1.max(end.1) + r + 1.0);
    let bw = (bx1 - bx0 + 1) as usize;
    let mut wall: Vec<bool> = Vec::with_capacity(bw * (by1 - by0 + 1) as usize);
    for ty in by0..=by1 {
        for tx in bx0..=bx1 {
            wall.push(!free(tx, ty));
        }
    }
    let is_wall = |tx: i32, ty: i32| wall[((ty - by0) as usize) * bw + (tx - bx0) as usize];
    // Calls `f` with each wall tile the disc at (x, y) overlaps: how far into
    // it the disc reaches, and the faces of the tile its nearest point lies
    // on (two at a corner; the tile itself if the centre is inside it).
    let overlaps = |x: f64, y: f64, f: &mut dyn FnMut(f64, &[Face])| {
        let (x0, y0) = tile_of(x - r, y - r);
        let (x1, y1) = tile_of(x + r, y + r);
        for ty in y0.max(by0)..=y1.min(by1) {
            for tx in x0.max(bx0)..=x1.min(bx1) {
                if !is_wall(tx, ty) {
                    continue;
                }
                let (left, top) = (tx * 16, ty * 16);
                let (lf, tf) = (f64::from(left), f64::from(top));
                let d = r - (x - x.clamp(lf, lf + 16.0)).hypot(y - y.clamp(tf, tf + 16.0));
                if d <= 0.0 {
                    continue;
                }
                let mut faces = [Face::Inside(tx, ty); 2];
                let mut n = 0;
                if x < lf {
                    faces[n] = Face::Line(true, left, -1);
                    n += 1;
                } else if x > lf + 16.0 {
                    faces[n] = Face::Line(true, left + 16, 1);
                    n += 1;
                }
                if y < tf {
                    faces[n] = Face::Line(false, top, -1);
                    n += 1;
                } else if y > tf + 16.0 {
                    faces[n] = Face::Line(false, top + 16, 1);
                    n += 1;
                }
                f(d, &faces[..n.max(1)]);
            }
        }
    };
    // Each face the disc touches at the start, and how deep it is there: the
    // ship may stay that deep against that face (sliding along a wall), and
    // no deeper; a face it did not touch may not be entered at all.
    let mut at_start: Vec<(Face, f64)> = Vec::new();
    overlaps(start.0, start.1, &mut |d, faces| {
        for &face in faces {
            match at_start.iter_mut().find(|(g, _)| *g == face) {
                Some(e) => e.1 = e.1.max(d),
                None => at_start.push((face, d)),
            }
        }
    });
    let allowed = |faces: &[Face]| {
        faces
            .iter()
            .filter_map(|f| at_start.iter().find(|(g, _)| g == f).map(|(_, d)| *d))
            .fold(0.0, f64::max)
    };
    // How much deeper the disc at (x, y) reaches into a wall than its faces
    // allow (0: nowhere deeper).
    let deeper = |x: f64, y: f64| {
        let mut most: f64 = 0.0;
        overlaps(x, y, &mut |d, faces| most = most.max(d - allowed(faces)));
        most
    };
    const EPS: f64 = 1e-6;
    // The centre line itself never enters a wall tile, nor passes a corner
    // between two (a supercover walk): a ship that starts deep in a wall
    // still can't cross it.
    let reach = centre_reach(start, (dx, dy), &free);
    // Short of the wall's edge, not on it.
    let len = if reach < full { reach - 0.01 } else { full };
    let step = (r / 4.0).clamp(0.5, 4.0);
    let home = tile_of(start.0, start.1);
    // The tiles the path passes, in order, each with how cleanly the ship
    // fits at its centre.
    let mut passed: Vec<((i32, i32), f64)> = Vec::new();
    let mut t = 0.0;
    loop {
        let next = (t + step).min(len);
        if next <= t {
            break;
        }
        let (x, y) = (start.0 + dx * next, start.1 + dy * next);
        if deeper(x, y) > EPS {
            break;
        }
        t = next;
        // Nudged back towards the start, so a path ending exactly on a tile
        // edge lands short of it rather than past it.
        let tile = tile_of(x - dx * 0.01, y - dy * 0.01);
        if tile != home && passed.last().is_none_or(|(p, _)| *p != tile) {
            let centre = (
                f64::from(tile.0) * 16.0 + 8.0,
                f64::from(tile.1) * 16.0 + 8.0,
            );
            passed.push((tile, deeper(centre.0, centre.1)));
        }
    }
    passed
        .iter()
        .rev()
        .find(|(_, d)| *d <= EPS)
        .or_else(|| passed.iter().rev().find(|(_, d)| *d <= SNAP_SLACK))
        .map(|(tile, _)| *tile)
}

/// How far, in pixels, the point `from` can move along `dir` (a unit
/// vector) before it enters a tile that isn't `free` or passes exactly
/// through a corner with a wall on either side; at most 100 tiles' worth.
fn centre_reach(from: (f64, f64), dir: (f64, f64), free: &impl Fn(i32, i32) -> bool) -> f64 {
    const EPS: f64 = 1e-9;
    let limit = f64::from(MAX_BLINK_TILES) * 16.0 + 16.0;
    let (sx, sy) = (from.0 / 16.0, from.1 / 16.0);
    let (mut tx, mut ty) = (sx.floor() as i32, sy.floor() as i32);
    let step = |d: f64| {
        if d > EPS {
            1
        } else if d < -EPS {
            -1
        } else {
            0
        }
    };
    let (step_x, step_y) = (step(dir.0), step(dir.1));
    let first = |s: i32, p: f64, t: i32, d: f64| match s {
        1 => (f64::from(t) + 1.0 - p) / d,
        -1 => (p - f64::from(t)) / -d,
        _ => f64::INFINITY,
    };
    let mut t_max_x = first(step_x, sx, tx, dir.0);
    let mut t_max_y = first(step_y, sy, ty, dir.1);
    let t_delta_x = if step_x == 0 {
        f64::INFINITY
    } else {
        1.0 / dir.0.abs()
    };
    let t_delta_y = if step_y == 0 {
        f64::INFINITY
    } else {
        1.0 / dir.1.abs()
    };
    loop {
        let t = t_max_x.min(t_max_y);
        if t * 16.0 > limit {
            return limit;
        }
        if (t_max_x - t_max_y).abs() < EPS {
            if !free(tx + step_x, ty) || !free(tx, ty + step_y) {
                return t * 16.0;
            }
            tx += step_x;
            ty += step_y;
            t_max_x += t_delta_x;
            t_max_y += t_delta_y;
        } else if t_max_x < t_max_y {
            tx += step_x;
            t_max_x += t_delta_x;
        } else {
            ty += step_y;
            t_max_y += t_delta_y;
        }
        if !free(tx, ty) {
            return t * 16.0;
        }
    }
}

/// Every ability, by name.
pub static ABILITIES: &[&dyn Ability] = &[&Repair, &Blink];

/// The ability called `name` (case-insensitive).
pub fn find(name: &str) -> Option<&'static dyn Ability> {
    ABILITIES
        .iter()
        .copied()
        .find(|a| a.name().eq_ignore_ascii_case(name.trim()))
}

/// Whether `arena` has abilities on (`Items:Abilities`).
pub fn enabled_in(zone: &Zone, arena: ArenaId) -> bool {
    zone.arenas
        .get(arena)
        .is_some_and(|a| a.cfg.get_int("Items", "Abilities", 0) != 0)
}

/// A player's recent refused uses, oldest first.
#[derive(Default)]
struct Refusals(std::collections::VecDeque<Ticks>);

/// What [`check_use`] decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checked {
    /// The use can happen.
    Ok,
    /// The ability refused it, with this message.
    Refused(&'static str),
    /// Too many refusals lately: answer `busy`; the ability was not asked.
    Busy,
}

/// Asks `ability` whether the use can happen, unless the player has been
/// refused [`REFUSAL_BURST`] times in the last [`REFUSAL_WINDOW`] ticks.
/// A refusal is recorded; a use that passes is not.
pub fn check_use(zone: &mut Zone, ability: &dyn Ability, u: &Use<'_>) -> Checked {
    let now = zone.now();
    if let Some(p) = zone.players.get_mut(u.player) {
        if p.ext.get::<Refusals>().is_none() {
            p.ext.insert(Refusals::default());
        }
        if let Some(r) = p.ext.get_mut::<Refusals>() {
            while r.0.front().is_some_and(|t| now.since(*t) >= REFUSAL_WINDOW) {
                r.0.pop_front();
            }
            if r.0.len() >= REFUSAL_BURST {
                return Checked::Busy;
            }
        }
    }
    match ability.check(zone, u) {
        Ok(()) => Checked::Ok,
        Err(msg) => {
            if let Some(r) = zone
                .players
                .get_mut(u.player)
                .and_then(|p| p.ext.get_mut::<Refusals>())
            {
                r.0.push_back(now);
            }
            Checked::Refused(msg)
        }
    }
}

/// Out of play until this tick.
struct DeadUntil(Ticks);

/// Whether `player` was killed and is not back yet.
pub fn is_dead(zone: &Zone, player: PlayerId) -> bool {
    zone.players
        .get(player)
        .and_then(|p| p.ext.get::<DeadUntil>())
        .is_some_and(|d| zone.now() < d.0)
}

/// `Kill:EnterDelay` in ticks, as the client has it: the client settings
/// send it in 16 bits, so the server reads the same low 16 bits, as a signed
/// number, and a negative one as 0. 100 when the arena doesn't set it.
pub fn enter_delay(cfg: &crate::config::ConfigFile) -> u64 {
    let v = cfg.get_int("Kill", "EnterDelay", 100) as u16 as i16;
    u64::try_from(v).unwrap_or(0)
}

/// Marks the killed player dead for `Kill:EnterDelay` ticks.
pub fn on_kill(zone: &mut Zone, ev: &Kill) {
    let delay = zone
        .arenas
        .get(ev.arena)
        .map_or(100, |a| enter_delay(&a.cfg));
    let until = Ticks(zone.now().0 + delay);
    if let Some(p) = zone.players.get_mut(ev.killed) {
        p.ext.insert(DeadUntil(until));
    }
}

/// A ship change brings the player back at once.
pub fn on_ship_change(zone: &mut Zone, ev: &ShipFreqChange) {
    if ev.ship != ev.old_ship
        && let Some(p) = zone.players.get_mut(ev.player)
    {
        p.ext.remove::<DeadUntil>();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_found_whatever_the_case() {
        assert_eq!(find("Repair").map(|a| a.name()), Some("repair"));
        assert_eq!(find(" BLINK ").map(|a| a.name()), Some("blink"));
        assert!(find("teleport").is_none());
    }

    /// The pixel centre of tile (x, y).
    fn centre(x: i32, y: i32) -> (i32, i32) {
        (x * 16 + 8, y * 16 + 8)
    }

    #[test]
    fn blink_walks_the_heading_and_stops_before_a_wall() {
        let from = centre(100, 100);
        // Facing up (rotation 0) to a wall at y = 94: a 14 px ship stops
        // where it clears the wall, landing two tiles short of it.
        let wall = |x: i32, y: i32| !(x == 100 && y <= 94);
        assert_eq!(blink_path(from, 0, 10, 14, wall), Some((100, 96)));
        // Facing right (10) and down (20), nothing in the way: the full
        // distance.
        assert_eq!(blink_path(from, 10, 10, 14, |_, _| true), Some((110, 100)));
        assert_eq!(blink_path(from, 20, 3, 14, |_, _| true), Some((100, 103)));
        // A wall on the very next tile: no room.
        assert_eq!(blink_path(from, 0, 10, 14, |_, y| y > 99), None);
    }

    #[test]
    fn blink_never_crosses_a_diagonal_wall_or_a_closed_corner() {
        // A one-tile diagonal wall (every tile with x - y == 1), and a
        // closed corner (only (101, 100) and (100, 99) solid), from every
        // sub-tile start in tile (100, 100) at every rotation and a range of
        // radii: no landing on the far side.
        let diagonal = |x: i32, y: i32| x - y != 1;
        let corner = |x: i32, y: i32| (x, y) != (101, 100) && (x, y) != (100, 99);
        // The other diagonal: every tile with x + y == 201.
        let anti = |x: i32, y: i32| x + y != 201;
        let mut runs = 0;
        for px in 0..16 {
            for py in 0..16 {
                let from = (1600 + px, 1600 + py);
                for rot in 0..40u8 {
                    for radius in [1, 2, 7, 14, 30] {
                        if let Some((x, y)) = blink_path(from, rot, 10, radius, diagonal) {
                            assert!(x - y < 1, "diagonal: {from:?} {rot} r{radius} -> {x},{y}");
                        }
                        if let Some((x, y)) = blink_path(from, rot, 10, radius, corner) {
                            assert!(
                                !(x > 100 && y < 100),
                                "corner: {from:?} {rot} r{radius} -> {x},{y}"
                            );
                        }
                        if let Some((x, y)) = blink_path(from, rot, 10, radius, anti) {
                            assert!(x + y < 201, "anti: {from:?} {rot} r{radius} -> {x},{y}");
                        }
                        runs += 3;
                    }
                }
            }
        }
        assert_eq!(runs, 16 * 16 * 40 * 5 * 3);
        // A centre starting exactly on a corner the wall's tiles share
        // still can't squeeze through it at any heading.
        for rot in 0..40u8 {
            for radius in [1, 14] {
                if let Some((x, y)) = blink_path((1616, 1616), rot, 10, radius, anti) {
                    assert!(x + y > 201, "corner start {rot} r{radius} -> {x},{y}");
                }
            }
        }
        // Straight at either from the tile's centre: no room at all.
        for rot in [4u8, 5, 6] {
            assert_eq!(
                blink_path(centre(100, 100), rot, 10, 1, diagonal),
                None,
                "{rot}"
            );
            assert_eq!(
                blink_path(centre(100, 100), rot, 10, 1, corner),
                None,
                "{rot}"
            );
        }
    }

    #[test]
    fn a_ship_touching_a_wall_blinks_along_it_and_away_but_not_into_it() {
        // A flat wall along y = 99; a 14 px ship 13 px below its edge
        // (overlapping it by 1 px, as a ship resting on a wall may).
        let wall = |_: i32, y: i32| y != 99;
        let from = (1608, 1600 + 13);
        assert_eq!(blink_path(from, 10, 5, 14, wall), Some((105, 100)), "along");
        assert_eq!(
            blink_path(from, 30, 5, 14, wall),
            Some((95, 100)),
            "along, left"
        );
        assert_eq!(blink_path(from, 20, 5, 14, wall), Some((100, 105)), "away");
        assert_eq!(blink_path(from, 0, 5, 14, wall), None, "into");
        assert_eq!(blink_path(from, 5, 5, 14, wall), None, "into, at an angle");
    }

    #[test]
    fn every_heading_out_of_a_concave_corner_works() {
        // Walls along y = 99 and x = 99; the ship rests in the corner they
        // make, overlapping each by 1 px.
        let walls = |x: i32, y: i32| x != 99 && y != 99;
        let from = (1600 + 13, 1600 + 13);
        for rot in 0..40u8 {
            let got = blink_path(from, rot, 5, 14, walls);
            // Right (10) to down (20), and everything between, leads out.
            if (10..=20).contains(&rot) {
                assert!(got.is_some(), "rotation {rot} leads out of the corner");
            } else {
                assert_eq!(got, None, "rotation {rot} leads into a wall");
            }
        }
    }

    #[test]
    fn a_ship_blinks_along_a_corridor_it_fits_but_not_into_one_it_doesnt() {
        // Two tiles wide (x = 100 and 101): a 28 px ship fits, centred on
        // the line between them, and blinks the full distance.
        let two = |x: i32, _: i32| x == 100 || x == 101;
        assert_eq!(blink_path((1616, 1608), 0, 10, 14, two), Some((101, 90)));
        assert_eq!(blink_path((1616, 1608), 20, 10, 14, two), Some((101, 110)));
        // One tile wide, entered from open space below: it doesn't fit.
        let one = |x: i32, y: i32| y >= 100 || x == 100;
        assert_eq!(blink_path(centre(100, 100), 0, 10, 14, one), None);
        // A small ship fits the narrow one.
        assert_eq!(blink_path(centre(100, 100), 0, 10, 6, one), Some((100, 90)));
    }

    #[test]
    fn a_huge_radius_is_clamped_and_cheap() {
        let open = |_: i32, _: i32| true;
        for radius in [5000, i32::MAX, i32::MIN] {
            assert_eq!(
                blink_path(centre(500, 500), 7, 100, radius, open),
                blink_path(centre(500, 500), 7, 100, radius.clamp(1, MAX_RADIUS), open),
            );
        }
        // A huge distance is capped, not sized into the lookup box.
        assert_eq!(
            blink_path(centre(500, 500), 7, i32::MAX, 14, open),
            blink_path(centre(500, 500), 7, MAX_BLINK_TILES, 14, open),
        );
        // The cost is tile lookups: count them for the worst case, the
        // largest radius over the longest blink, on a diagonal (the biggest
        // box). Each tile of the box the sweep can touch is looked up once,
        // at most (1600 + 2 * 255 + 32) / 16 + 1 = 135 tiles a side, plus
        // the centre line's walk of at most 2 * 101 tiles.
        for rotation in [5, 7, 10] {
            let looked = std::cell::Cell::new(0u64);
            let counting = |_: i32, _: i32| {
                looked.set(looked.get() + 1);
                true
            };
            blink_path(centre(500, 500), rotation, MAX_BLINK_TILES, 5000, counting);
            assert!(
                looked.get() <= 135 * 135 + 202,
                "{} lookups at rotation {rotation}",
                looked.get()
            );
        }
    }

    #[test]
    fn a_start_on_a_tile_edge_lands_no_further_than_asked() {
        let open = |_: i32, _: i32| true;
        // From a tile's centre, 10 tiles right: the centre of the tile 10 on.
        assert_eq!(
            blink_path(centre(100, 100), 10, 10, 14, open),
            Some((110, 100))
        );
        // From its left edge, the path ends on an edge too: the tile short
        // of it, 152 px on rather than 168.
        assert_eq!(blink_path((1600, 1608), 10, 10, 14, open), Some((109, 100)));
    }

    #[test]
    fn a_wall_touched_at_the_start_does_not_let_the_ship_into_another() {
        // Wall A: the column x = 99 from y = 95 down, which the ship starts
        // 10 px into. Wall B: a row at y = 90 straight ahead (up), not
        // touching A, so a separate wall.
        let walls = |x: i32, y: i32| !(x == 99 && y >= 95) && !(y == 90 && (95..=110).contains(&x));
        let from = (1604, 1608);
        // B may not be entered at all: the ship lands on the tile whose
        // centre keeps it clear of B (one short of the 10 px a single
        // allowance for every wall would give).
        assert_eq!(blink_path(from, 0, 20, 14, walls), Some((100, 92)));
        // The same, with B joined to A (as walls on a real map are): B's
        // face is still one the ship did not touch.
        let joined =
            |x: i32, y: i32| !(x == 99 && y >= 90) && !(y == 90 && (95..=110).contains(&x));
        assert_eq!(blink_path(from, 0, 20, 14, joined), Some((100, 92)));
        // An L: A and B meet at a corner the ship slides into.
        let l = |x: i32, y: i32| !(x == 99 && y >= 90) && !(y == 90 && (99..=110).contains(&x));
        assert_eq!(blink_path(from, 0, 20, 14, l), Some((100, 92)));
        // Without wall B in the way it goes the whole way.
        let only_a = |x: i32, _: i32| x != 99;
        assert_eq!(blink_path(from, 0, 5, 14, only_a), Some((100, 95)));
    }

    #[test]
    fn enter_delay_is_read_as_the_client_gets_it() {
        let delay = |v: &str| {
            enter_delay(&crate::config::ConfigFile::from_text(&format!(
                "[Kill]\nEnterDelay = {v}\n"
            )))
        };
        assert_eq!(delay("250"), 250);
        assert_eq!(delay("32767"), 32767);
        assert_eq!(delay("-5"), 0);
        assert_eq!(delay("2147483647"), 0);
        assert_eq!(delay("65636"), 100);
        assert_eq!(enter_delay(&crate::config::ConfigFile::default()), 100);
    }
}
