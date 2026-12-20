//! Generates the `quest-line` example pack's map, Harrow Cove.
//!
//! Run from the repository root:
//!
//! ```text
//! cargo run --example make_quest_line_map
//! ```
//!
//! A walled cove in the middle of the grid. The quest line's places are all
//! named eLVL regions: the lamp room the beacon burns in, the channel shoal
//! a flag is planted on, and the bar the wreckers gather over. Around them
//! are the cove's dock, galley, storehouse and gull rock. It has no tileset
//! (clients draw their default tiles). The output is deterministic, so
//! re-running this produces the same file byte for byte;
//! `tests/example_quest_line.rs` builds it in memory and plays the quest line
//! on it.

use std::collections::BTreeSet;
use std::ops::RangeInclusive;
use std::path::PathBuf;

use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap, TileEntry};

/// A plain wall tile.
const WALL: u8 = 1;
/// The walled cove: tiles `FIELD` on both axes, walls included.
const FIELD: RangeInclusive<u16> = 380..=644;

/// A named rectangle of tiles, `x` and `y` inclusive.
struct Area(&'static str, RangeInclusive<u16>, RangeInclusive<u16>);

/// Every named region of the cove. The quest line names `lamp_room`,
/// `channel_shoal` and `the_bar`; the rest are the cove itself.
const AREAS: &[Area] = &[
    // where the Keeper keeps, and where players come alongside
    Area("dock", 392..=412, 500..=524),
    // the cove's buildings and rocks
    Area("galley", 430..=450, 470..=490),
    Area("storehouse", 430..=450, 530..=550),
    Area("gull_rock", 500..=515, 450..=465),
    // the quest line's places
    Area("lamp_room", 598..=612, 502..=516),
    Area("channel_shoal", 470..=498, 596..=616),
    Area("the_bar", 556..=584, 414..=432),
];

/// 2x2 cover blocks around the cove, at their top-left tiles.
const COVER: &[(u16, u16)] = &[
    (420, 504),
    (462, 512),
    (508, 500),
    (540, 470),
    (540, 548),
    (588, 508),
    (470, 450),
    (520, 560),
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

/// The cove's region names, as the pack's places are checked against them.
pub fn region_names() -> BTreeSet<String> {
    AREAS.iter().map(|a| (*a.0).to_owned()).collect()
}

#[allow(dead_code)]
fn main() {
    // the map, by default, where the pack's README says to put it; an
    // argument names another path, so the bytes can be checked without
    // writing into the repository
    let out: PathBuf = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            ["examples", "npc", "quest-line", "quest-line.lvl"]
                .iter()
                .collect()
        });
    std::fs::create_dir_all(out.parent().expect("parent")).expect("mkdir");
    std::fs::write(&out, level().to_bytes()).expect("write the map");
    println!("wrote {}", out.display());
}
