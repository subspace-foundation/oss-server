//! `mapdata`: each arena's map as tiles (the part of ASSS `mapdata.c` the
//! server needs so far): tile lookups, the security map checksum and the
//! Continuum map CRC. The level is found and read like `mapnewsdl` does
//! (`General:Map` on the level search path) and big objects are expanded the
//! way the server-side reference does. eLVL regions are kept for region
//! tracking (see `game`).
//!
//! The map is loaded when the arena is created and kept until it is
//! destroyed, as ASSS does and as `mapnewsdl` serves it to clients: a
//! config change doesn't load it again, since that would drop the bricks
//! drawn into it and could leave the server with a different map from the
//! one its players downloaded.

use std::path::Path;
use std::sync::Arc;

use oss_formats::elvl::AutoWarp;
use oss_formats::lvl::{Level, TileGrid};
use oss_formats::region::RegionBitmap;

use crate::arena::ArenaId;
use crate::module::{Module, ModuleError};
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

use super::arenaman::{ArenaAction, ArenaActionKind};

/// An arena's parsed map.
#[derive(Clone)]
pub struct ArenaMap {
    /// The 1024x1024 grid with big objects expanded, and bricks drawn in
    /// ([`ArenaMap::do_brick`]).
    pub grid: Arc<TileGrid>,
    /// The grid as loaded, without bricks: what a lifted brick gives back.
    base: Arc<TileGrid>,
    /// [`oss_proto::checksum::map_crc32`] of the grid as loaded (bricks
    /// don't change it).
    pub crc: u32,
    /// Number of turf (static) flags in the map.
    pub turf_flags: usize,
    /// eLVL regions, in file order (a region's index is its id).
    pub regions: Arc<Vec<MapRegion>>,
}

/// An eLVL region (ASSS `Region`).
#[derive(Debug, Clone)]
pub struct MapRegion {
    /// Name.
    pub name: String,
    /// Its tiles, shared (a bitmap is 128 KB).
    pub tiles: Arc<RegionBitmap>,
    /// Marked as a base.
    pub is_base: bool,
    /// Antiwarp doesn't work here.
    pub no_antiwarp: bool,
    /// Weapons don't work here.
    pub no_weapons: bool,
    /// Flags dropped here respawn.
    pub no_flag_drops: bool,
    /// Where entering players are warped, if anywhere.
    pub auto_warp: Option<AutoWarp>,
}

impl ArenaMap {
    /// Builds from level file bytes (an empty map if they don't parse).
    pub fn from_bytes(data: &[u8]) -> Self {
        let (grid, turf_flags, regions) = match Level::parse(data) {
            Ok(level) => {
                let (g, stats) = level.server_tile_grid();
                let regions = level
                    .metadata
                    .as_ref()
                    .map(|m| {
                        m.regions()
                            .filter_map(|r| match r.tiles() {
                                Ok(tiles) => Some(MapRegion {
                                    name: r.name().unwrap_or_default().to_owned(),
                                    tiles: Arc::new(tiles),
                                    is_base: r.is_base(),
                                    no_antiwarp: r.no_antiwarp(),
                                    no_weapons: r.no_weapons(),
                                    no_flag_drops: r.no_flag_drops(),
                                    auto_warp: r.auto_warp(),
                                }),
                                Err(e) => {
                                    tracing::warn!(target: "mapdata", "bad region {:?}: {e}", r.name());
                                    None
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (g, stats.turf_flags, regions)
            }
            Err(e) => {
                tracing::warn!(target: "mapdata", "bad level file: {e}");
                (TileGrid::new(), 0, Vec::new())
            }
        };
        let crc = oss_proto::checksum::map_crc32(grid.cells());
        let grid = Arc::new(grid);
        Self {
            base: grid.clone(),
            grid,
            crc,
            turf_flags,
            regions: Arc::new(regions),
        }
    }

    /// Ids of the regions containing tile (`x`, `y`), ascending (ASSS
    /// `EnumContaining`).
    pub fn regions_at(&self, x: i32, y: i32) -> impl Iterator<Item = usize> + '_ {
        let (x, y) = (u32::try_from(x).ok(), u32::try_from(y).ok());
        self.regions
            .iter()
            .enumerate()
            .filter(move |(_, r)| match (x, y) {
                (Some(x), Some(y)) => r.tiles.contains(x, y),
                _ => false,
            })
            .map(|(i, _)| i)
    }

    /// The tile at `(x, y)` with coordinates wrapped mod 1024, the way ASSS's
    /// sparse tile array looks them up.
    pub fn tile_wrapped(&self, x: i32, y: i32) -> u8 {
        self.grid
            .get(x.rem_euclid(1024) as u32, y.rem_euclid(1024) as u32)
    }

    /// The tile at `(x, y)` (0 outside the map).
    pub fn tile(&self, x: i32, y: i32) -> u8 {
        if (0..1024).contains(&x) && (0..1024).contains(&y) {
            self.grid.get(x as u32, y as u32)
        } else {
            0
        }
    }

    /// The map's own tile at `(x, y)`, as loaded, without bricks (0 outside
    /// the map).
    pub fn base_tile(&self, x: i32, y: i32) -> u8 {
        if (0..1024).contains(&x) && (0..1024).contains(&y) {
            self.base.get(x as u32, y as u32)
        } else {
            0
        }
    }

    /// The security map checksum for `key` (ASSS `GetChecksum`).
    pub fn checksum(&self, key: u32) -> u32 {
        oss_proto::checksum::map_checksum(key, |x, y| self.tile(x, y))
    }
}

/// The parsed map of `arena`, if it has one.
pub fn arena_map(zone: &Zone, arena: ArenaId) -> Option<&ArenaMap> {
    zone.arenas.get(arena)?.ext.get::<ArenaMap>()
}

fn load(zone: &mut Zone, arena: ArenaId) {
    let data = super::mapnewsdl::map_path(zone, arena, None)
        .and_then(|p| zone.cfg.source().read(Path::new(&p)));
    let map = match data {
        Some(d) => ArenaMap::from_bytes(&d),
        // matches mapnewsdl's fallback: an empty "tinymap"
        None => ArenaMap::from_bytes(&[]),
    };
    if let Some(a) = zone.arenas.get_mut(arena) {
        a.ext.insert(map);
    }
}

/// The `mapdata` module.
pub struct MapDataModule;

impl Module for MapDataModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.on::<ArenaAction>(me, Scope::Global, |z, ev| match ev.action {
            // once, as mapnewsdl serves it: a reload drops bricks, diverges from clients
            ArenaActionKind::Create => load(z, ev.arena),
            ArenaActionKind::Destroy => {
                if let Some(a) = z.arenas.get_mut(ev.arena) {
                    a.ext.remove::<ArenaMap>();
                }
            }
            _ => {}
        });
        Ok(())
    }
}

impl ArenaMap {
    /// ASSS `FindEmptyTileNear`: walks an outward square spiral from
    /// `(x, y)` and returns the first empty tile, or `(x, y)` unchanged if
    /// none is found within ~35 tiles.
    pub fn find_empty_tile_near(&self, x: i32, y: i32) -> (i32, i32) {
        #[derive(Clone, Copy, PartialEq)]
        enum Dir {
            Up,
            Right,
            Down,
            Left,
        }
        let next = |d: Dir| match d {
            Dir::Up => Dir::Right,
            Dir::Right => Dir::Down,
            Dir::Down => Dir::Left,
            Dir::Left => Dir::Up,
        };
        // one step before the real start, as in ASSS
        let (mut dir, mut upto, mut remaining, mut cx, mut cy) = (Dir::Left, 0, 1, x + 1, y);
        loop {
            match dir {
                Dir::Down => cy += 1,
                Dir::Right => cx += 1,
                Dir::Up => cy -= 1,
                Dir::Left => cx -= 1,
            }
            remaining -= 1;
            if remaining == 0 {
                dir = next(dir);
                if dir == Dir::Up || dir == Dir::Down {
                    upto += 1;
                }
                remaining = upto;
            }
            if self.tile_wrapped(cx, cy) != 0 {
                if upto < 35 {
                    continue;
                }
                return (x, y);
            }
            return (cx, cy);
        }
    }
}

/// ASSS `TILE_BRICK`.
pub const TILE_BRICK: u8 = 250;

impl ArenaMap {
    /// Sets one tile (copy-on-write if the grid is shared).
    pub fn set_tile(&mut self, x: i32, y: i32, tile: u8) {
        if (0..1024).contains(&x) && (0..1024).contains(&y) {
            Arc::make_mut(&mut self.grid).set(x as u32, y as u32, tile);
        }
    }

    /// ASSS `DoBrick`: places (or clears) a horizontal or vertical brick.
    ///
    /// Unlike ASSS, a brick is drawn only over tiles that are empty in the
    /// map as loaded, and clearing one gives back the map's own tile: a
    /// brick laid across a wall (by `brickwriter`, say) leaves the wall
    /// there when it goes. ASSS writes the brick over any tile and clears
    /// it to empty, opening the wall on the server's map.
    pub fn do_brick(&mut self, drop: bool, x1: i32, y1: i32, x2: i32, y2: i32) {
        for (x, y) in brick_cells(x1, y1, x2, y2) {
            self.brick_tile(drop, x, y);
        }
    }

    /// One tile of [`ArenaMap::do_brick`]: the map's own tile, where it has
    /// one, is neither covered nor cleared.
    fn brick_tile(&mut self, drop: bool, x: i32, y: i32) {
        if (0..1024).contains(&x)
            && (0..1024).contains(&y)
            && self.base.get(x as u32, y as u32) == 0
        {
            self.set_tile(x, y, if drop { TILE_BRICK } else { 0 });
        }
    }
}

/// The tiles [`ArenaMap::do_brick`] walks for a brick from `(x1, y1)` to
/// `(x2, y2)`: a vertical line when `x1 == x2`, else a horizontal one when
/// `y1 == y2`, from the first end to the second; none for any other brick.
pub fn brick_cells(x1: i32, y1: i32, x2: i32, y2: i32) -> impl Iterator<Item = (i32, i32)> {
    let vertical = (x1 == x2).then(|| (y1..=y2).map(move |y| (x1, y)));
    let horizontal = (x1 != x2 && y1 == y2).then(|| (x1..=x2).map(move |x| (x, y1)));
    vertical
        .into_iter()
        .flatten()
        .chain(horizontal.into_iter().flatten())
}

/// Mutable access to an arena's map.
pub fn arena_map_mut(zone: &mut Zone, arena: ArenaId) -> Option<&mut ArenaMap> {
    zone.arenas.get_mut(arena)?.ext.get_mut::<ArenaMap>()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(tiles: &[(u32, u32, u32)]) -> ArenaMap {
        let mut b = Vec::new();
        for &(x, y, t) in tiles {
            b.extend_from_slice(&(x | (y << 12) | (t << 24)).to_le_bytes());
        }
        ArenaMap::from_bytes(&b)
    }

    #[test]
    fn empty_tile_search_spirals_out() {
        let m = map(&[
            (10, 10, 1),
            (9, 10, 1),
            (9, 9, 1),
            (10, 9, 1),
            (11, 9, 1),
            (11, 10, 1),
        ]);
        assert_eq!(m.find_empty_tile_near(50, 50), (50, 50));
        let (x, y) = m.find_empty_tile_near(10, 10);
        assert_eq!(m.tile(x, y), 0);
        assert!((x - 10).abs() <= 2 && (y - 10).abs() <= 2);
        let turf = map(&[(5, 5, 170), (6, 6, 170)]);
        assert_eq!(turf.turf_flags, 2);
    }

    #[test]
    fn a_brick_walks_one_straight_line() {
        let cells = |x1, y1, x2, y2| brick_cells(x1, y1, x2, y2).collect::<Vec<_>>();
        assert_eq!(cells(4, 1, 4, 3), vec![(4, 1), (4, 2), (4, 3)]);
        assert_eq!(cells(1, 7, 3, 7), vec![(1, 7), (2, 7), (3, 7)]);
        assert_eq!(cells(5, 5, 5, 5), vec![(5, 5)]);
        // do_brick draws nothing for these
        assert!(cells(0, 0, 900, 900).is_empty());
        assert!(cells(4, 3, 4, 1).is_empty());
        assert!(cells(3, 7, 1, 7).is_empty());
    }

    #[test]
    fn the_maps_own_tile_outlasts_a_brick() {
        let mut m = map(&[(4, 2, 250)]);
        m.do_brick(true, 4, 1, 4, 3);
        assert_eq!((m.tile(4, 1), m.tile(4, 2), m.tile(4, 3)), (250, 250, 250));
        assert_eq!((m.base_tile(4, 1), m.base_tile(4, 2)), (0, 250));
        m.do_brick(false, 4, 1, 4, 3);
        assert_eq!((m.tile(4, 1), m.tile(4, 2), m.tile(4, 3)), (0, 250, 0));
        assert_eq!(m.base_tile(-1, 2), 0);
        assert_eq!(m.base_tile(4, 1024), 0);
    }
}
