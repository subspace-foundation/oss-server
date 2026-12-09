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
/// along its heading. The path is walked through every tile the line
/// crosses ([`blink_path`]), so it never slips through a diagonal wall or a
/// closed corner, and the ship's radius (its `Radius` setting) must stay
/// clear of walls along the way and where it lands. Refused while dead, in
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
/// 0 or missing means [`DEFAULT_RADIUS`]).
pub fn ship_radius(zone: &Zone, arena: ArenaId, ship: u8) -> i32 {
    let Some(name) = crate::clientset::names::SHIP_NAMES.get(usize::from(ship)) else {
        return DEFAULT_RADIUS;
    };
    match zone
        .arenas
        .get(arena)
        .map_or(0, |a| a.cfg.get_int(name, "Radius", 0))
    {
        r if r > 0 => r,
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

/// Walks the line from the pixel position `from` along `rotation` (0-39,
/// 0 = up, clockwise) for `tiles` tiles, through every tile the line
/// crosses (a supercover walk: where it passes exactly through a corner,
/// both tiles beside the corner must be free). Returns the last tile the
/// ship can stop on before the first it can't pass: a tile it passes or
/// stops on must be `free`, and so must every tile within `radius` pixels
/// of it (the ship's footprint, as the square of tiles around it). `None`
/// if it can't move at all.
pub fn blink_path(
    from: (i32, i32),
    rotation: u8,
    tiles: i32,
    radius: i32,
    free: impl Fn(i32, i32) -> bool,
) -> Option<(i32, i32)> {
    const EPS: f64 = 1e-9;
    let angle = f64::from(rotation % 40) * std::f64::consts::TAU / 40.0;
    let (dx, dy) = (angle.sin(), -angle.cos());
    let (sx, sy) = (f64::from(from.0) / 16.0, f64::from(from.1) / 16.0);
    let len = f64::from(tiles);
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
    let (step_x, step_y) = (step(dx), step(dy));
    // Distance along the line to the next vertical / horizontal tile edge.
    let first = |s: i32, p: f64, t: i32, d: f64| match s {
        1 => (f64::from(t) + 1.0 - p) / d,
        -1 => (p - f64::from(t)) / -d,
        _ => f64::INFINITY,
    };
    let mut t_max_x = first(step_x, sx, tx, dx);
    let mut t_max_y = first(step_y, sy, ty, dy);
    let t_delta_x = if step_x == 0 {
        f64::INFINITY
    } else {
        1.0 / dx.abs()
    };
    let t_delta_y = if step_y == 0 {
        f64::INFINITY
    } else {
        1.0 / dy.abs()
    };
    let reach = (radius.max(0) + 15) / 16;
    let clear =
        |x: i32, y: i32| (-reach..=reach).all(|ox| (-reach..=reach).all(|oy| free(x + ox, y + oy)));
    let mut last = None;
    loop {
        let t = t_max_x.min(t_max_y);
        if t > len {
            break;
        }
        if (t_max_x - t_max_y).abs() < EPS {
            // Through a corner: both tiles beside it must be free.
            if !free(tx + step_x, ty) || !free(tx, ty + step_y) {
                break;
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
        if !free(tx, ty) || !clear(tx, ty) {
            break;
        }
        last = Some((tx, ty));
    }
    last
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

/// Out of play until this tick.
struct DeadUntil(Ticks);

/// Whether `player` was killed and is not back yet.
pub fn is_dead(zone: &Zone, player: PlayerId) -> bool {
    zone.players
        .get(player)
        .and_then(|p| p.ext.get::<DeadUntil>())
        .is_some_and(|d| zone.now() < d.0)
}

/// Marks the killed player dead for `Kill:EnterDelay` ticks.
pub fn on_kill(zone: &mut Zone, ev: &Kill) {
    let delay = zone.arenas.get(ev.arena).map_or(100, |a| {
        u64::try_from(a.cfg.get_int("Kill", "EnterDelay", 100).max(0)).unwrap_or(0)
    });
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

    #[test]
    fn blink_walks_the_heading_and_stops_before_a_wall() {
        // Tile (100, 100), facing up (rotation 0): a wall at y = 94.
        let from = (100 * 16 + 8, 100 * 16 + 8);
        let wall = |x: i32, y: i32| !(x == 100 && y <= 94);
        assert_eq!(blink_path(from, 0, 10, 0, wall), Some((100, 95)));
        // Facing right (10), nothing in the way: the full distance.
        assert_eq!(blink_path(from, 10, 10, 0, |_, _| true), Some((110, 100)));
        // Facing down (20).
        assert_eq!(blink_path(from, 20, 3, 0, |_, _| true), Some((100, 103)));
        // A wall on the very next tile: no room.
        assert_eq!(blink_path(from, 0, 10, 0, |_, y| y > 99), None);
    }

    #[test]
    fn blink_never_crosses_a_diagonal_wall_or_a_closed_corner() {
        let from = (100 * 16 + 8, 100 * 16 + 8);
        // A one-tile diagonal wall: every tile with x - y == 1.
        let diagonal = |x: i32, y: i32| x - y != 1;
        // A closed corner: only (101, 100) and (100, 99) are solid.
        let corner = |x: i32, y: i32| (x, y) != (101, 100) && (x, y) != (100, 99);
        for rot in 0..40u8 {
            for (name, free) in [
                ("diagonal", &diagonal as &dyn Fn(i32, i32) -> bool),
                ("corner", &corner),
            ] {
                // Every tile the path reaches is on the ship's side.
                if let Some((x, y)) = blink_path(from, rot, 10, 0, free) {
                    match name {
                        "diagonal" => assert!(x - y < 1, "rotation {rot}: {x},{y}"),
                        _ => assert!(
                            !(x > 100 && y < 100),
                            "rotation {rot}: through the corner to {x},{y}"
                        ),
                    }
                }
            }
        }
        for rot in [4u8, 5, 6] {
            assert_eq!(
                blink_path(from, rot, 10, 0, diagonal),
                None,
                "rotation {rot}"
            );
            assert_eq!(blink_path(from, rot, 10, 0, corner), None, "rotation {rot}");
        }
    }

    #[test]
    fn blink_keeps_the_ship_radius_clear_of_walls() {
        let from = (100 * 16 + 8, 100 * 16 + 8);
        // A wall at y = 94: a 14 px ship stops two tiles short, not one.
        let wall = |x: i32, y: i32| !(x == 100 && y <= 94);
        assert_eq!(blink_path(from, 0, 10, 14, wall), Some((100, 96)));
        // A one-tile corridor (x = 100 only, walls beside it): a ship
        // with a radius can't enter it.
        let corridor = |x: i32, y: i32| y >= 100 || x == 100;
        assert_eq!(blink_path(from, 0, 10, 0, corridor), Some((100, 90)));
        assert_eq!(blink_path(from, 0, 10, 14, corridor), None);
    }
}
