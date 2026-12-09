//! Generates the `escort` arena's map, `zone/arenas/escort/escort.lvl`.
//!
//! Run from the repository root:
//!
//! ```text
//! cargo run --example make_escort_map
//! ```
//!
//! An invented map for the Escort example module: a walled field in the
//! middle of the grid with a route that zigzags from west to east. The
//! beacon travels along that route (the arena's `Route` setting lists the
//! same corners as [`ROUTE`]) through four checkpoints. Around it are cover
//! blocks, six hold areas the defenders can make a stand in, five flank
//! corridors, the attackers' two spawn areas and the defenders' four, all
//! named eLVL regions. It has no tileset (clients draw their default tiles).
//! The output is deterministic, so re-running this produces the committed
//! file byte for byte; `tests/lua_escort.rs` checks that it does.

use std::ops::RangeInclusive;
use std::path::PathBuf;

use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap, TileEntry};

/// A plain wall tile.
const WALL: u8 = 1;
/// The walled field: tiles `FIELD` on both axes, walls included.
const FIELD: RangeInclusive<u16> = 380..=644;

/// The route's corners, in tiles, start to end. The checkpoints are at
/// corners 2, 4, 6 and 8 (the end).
pub const ROUTE: [(u16, u16); 9] = [
    (404, 512),
    (440, 512),
    (440, 470),
    (500, 470),
    (500, 540),
    (560, 540),
    (560, 490),
    (610, 490),
    (610, 512),
];

/// The route corners that are checkpoints.
pub const CHECKPOINTS: [usize; 4] = [2, 4, 6, 8];

/// A named rectangle of tiles, `x` and `y` inclusive.
struct Area(&'static str, RangeInclusive<u16>, RangeInclusive<u16>);

/// Every region but the checkpoints, which are drawn around their corners.
const AREAS: &[Area] = &[
    // where each side's players come back into play
    Area("AttackStart", 386..=396, 500..=524),
    Area("AttackForward", 470..=480, 486..=498),
    Area("DefendFirst", 462..=474, 440..=450),
    Area("DefendSecond", 520..=532, 556..=566),
    Area("DefendThird", 578..=590, 466..=476),
    Area("DefendLast", 626..=638, 500..=524),
    // places worth holding
    Area("HoldA", 448..=458, 480..=490),
    Area("HoldB", 486..=494, 452..=462),
    Area("HoldC", 508..=518, 520..=530),
    Area("HoldD", 544..=552, 552..=562),
    Area("HoldE", 568..=578, 500..=510),
    Area("HoldF", 596..=604, 474..=484),
    // ways round the route
    Area("FlankA", 410..=430, 440..=446),
    Area("FlankB", 470..=530, 432..=438),
    Area("FlankC", 470..=530, 576..=582),
    Area("FlankD", 540..=600, 444..=450),
    Area("FlankE", 616..=630, 540..=560),
];

/// 2×2 cover blocks beside the route, at their top-left tiles.
const COVER: &[(u16, u16)] = &[
    (420, 504),
    (432, 490),
    (452, 462),
    (470, 478),
    (490, 500),
    (512, 548),
    (530, 532),
    (552, 512),
    (572, 482),
    (590, 498),
    (600, 520),
];

/// The map.
pub fn level() -> Level {
    let mut tiles = Vec::new();
    let mut wall = |x: u16, y: u16| tiles.push(TileEntry { x, y, tile: WALL });
    let (lo, hi) = (*FIELD.start(), *FIELD.end());
    for i in FIELD {
        wall(i, lo);
        wall(i, hi);
        wall(lo, i);
        wall(hi, i);
    }
    for &(x, y) in COVER {
        for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            wall(x + dx, y + dy);
        }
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
    let mut chunks = Vec::new();
    for (n, &i) in CHECKPOINTS.iter().enumerate() {
        let (x, y) = ROUTE[i];
        chunks.push(square(
            format!("Checkpoint{}", n + 1),
            x - 3..=x + 3,
            y - 3..=y + 3,
        ));
    }
    for Area(name, x, y) in AREAS {
        chunks.push(square((*name).to_owned(), x.clone(), y.clone()));
    }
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
    let out: PathBuf = ["zone", "arenas", "escort", "escort.lvl"].iter().collect();
    std::fs::create_dir_all(out.parent().expect("parent")).expect("mkdir");
    std::fs::write(&out, level().to_bytes()).expect("write the map");
    println!("wrote {}", out.display());
}
