//! Generates the `quest-frontier` example pack's map, `frontier.lvl`.
//!
//! Run from the repository root:
//!
//! ```text
//! cargo run --example make_quest_frontier_map
//! ```
//!
//! An invented map for the Frontier quest line (`examples/npc/quest-frontier`):
//! a walled field in the middle of the grid, with a supply route running west
//! to east from the Colony to the Frontier. The route passes three beacons,
//! each a named eLVL region with a visible post at its centre, and a depot
//! that sits just north of the route, drawn as a small building, all named
//! eLVL regions the quests read. Two short "gate" walls flank the route at
//! the third beacon, the bricks the raiders threw across the road. It has no
//! tileset (clients draw their default tiles). The output is deterministic, so
//! re-running this produces the same file byte for byte.

use std::ops::RangeInclusive;
use std::path::PathBuf;

use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap, TileEntry};

/// A plain wall tile.
const WALL: u8 = 1;
/// The walled field: tiles `FIELD_X` and `FIELD_Y`, walls included.
const FIELD_X: RangeInclusive<u16> = 420..=604;
const FIELD_Y: RangeInclusive<u16> = 440..=564;

/// A named rectangle of tiles, `x` and `y` inclusive. Every place a quest
/// uses is one of these labels on the map.
#[derive(Debug, Clone)]
pub struct Area(
    pub &'static str,
    pub RangeInclusive<u16>,
    pub RangeInclusive<u16>,
);

/// The places the quests name, west to east along the route, plus the depot.
pub const AREAS: &[Area] = &[
    // where the player starts and the supply run leaves from
    Area("colony", 430..=446, 500..=524),
    // the three beacons the quests send the player through
    Area("beacon_1", 468..=482, 500..=524),
    Area("beacon_2", 506..=520, 500..=524),
    Area("beacon_3", 544..=558, 500..=524),
    // the mining colony at the far edge of the map
    Area("frontier", 582..=598, 500..=524),
    // the supply depot, just north of Beacon Two
    Area("depot", 500..=528, 444..=458),
];

/// 2×2 cover blocks off the route, at their top-left tiles.
const COVER: &[(u16, u16)] = &[(424, 444), (452, 452), (470, 472), (600, 548), (586, 456)];

/// The gate walls that flank the route at Beacon Three, one tile thick.
/// The gap between them is the open road the quests send the player through.
const GATE_X: u16 = 543;
const GATE_NORTH: RangeInclusive<u16> = 484..=496;
const GATE_SOUTH: RangeInclusive<u16> = 528..=540;

/// The beacon posts: a short post at each beacon's centre, standing on the
/// route's north edge (tile `x`, top `y`), so the player can see the beacons.
const BEACON_POSTS: &[(u16, u16)] = &[(475, 500), (513, 500), (551, 500)];
/// How tall each beacon post is, in tiles.
const POST_H: u16 = 4;
/// The depot building, a small block at the depot's centre (top-left tile).
const DEPOT: (u16, u16) = (512, 450);

/// The pixel centre of area `name`, as the quest host resolves a place.
pub fn centre(name: &str) -> (i16, i16) {
    let a = AREAS
        .iter()
        .find(|a| a.0 == name)
        .expect("an area of the map");
    let mid = |r: &RangeInclusive<u16>| (*r.start() as i64 + *r.end() as i64) / 2;
    ((mid(&a.1) * 16 + 8) as i16, (mid(&a.2) * 16 + 8) as i16)
}

/// The map.
pub fn level() -> Level {
    let mut tiles = Vec::new();
    let mut wall = |x: u16, y: u16| tiles.push(TileEntry { x, y, tile: WALL });
    for i in FIELD_X {
        wall(i, *FIELD_Y.start());
        wall(i, *FIELD_Y.end());
    }
    for i in FIELD_Y {
        wall(*FIELD_X.start(), i);
        wall(*FIELD_X.end(), i);
    }
    for &(x, y) in COVER {
        for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            wall(x + dx, y + dy);
        }
    }
    for y in GATE_NORTH.chain(GATE_SOUTH) {
        wall(GATE_X, y);
    }
    for &(x, y) in BEACON_POSTS {
        for dy in 0..POST_H {
            wall(x, y + dy);
        }
    }
    for (dx, dy) in [
        (0, 0),
        (1, 0),
        (2, 0),
        (3, 0),
        (0, 1),
        (1, 1),
        (2, 1),
        (3, 1),
        (0, 2),
        (1, 2),
        (2, 2),
        (3, 2),
    ] {
        wall(DEPOT.0 + dx, DEPOT.1 + dy);
    }

    let square = |name: String, x: RangeInclusive<u16>, y: RangeInclusive<u16>| {
        let mut b = RegionBitmap::new();
        for tx in x {
            for ty in y.clone() {
                b.set(u32::from(tx), u32::from(ty), true);
            }
        }
        Chunk::Region(Region::new(name, &b))
    };
    let chunks: Vec<Chunk> = AREAS
        .iter()
        .map(|Area(name, x, y)| square((*name).to_owned(), x.clone(), y.clone()))
        .collect();
    Level {
        tiles,
        metadata: Some(Metadata {
            reserved: 0,
            chunks,
        }),
        ..Level::default()
    }
}

#[allow(dead_code)]
fn main() {
    let out: PathBuf = ["zone", "arenas", "frontier", "frontier.lvl"]
        .iter()
        .collect();
    std::fs::create_dir_all(out.parent().expect("parent")).expect("mkdir");
    std::fs::write(&out, level().to_bytes()).expect("write the map");
    println!("wrote {}", out.display());
}
