//! Generates the `quest-frontier` example pack's map, the Frontier road.
//!
//! Run from the repository root, naming where the map goes:
//!
//! ```text
//! cargo run --example make_quest_frontier_map -- <zone>/arenas/frontier/frontier.lvl
//! ```
//!
//! A walled field in the middle of the grid with one supply road across it,
//! west to east. Every place a quest names is an eLVL region **and**
//! something a player can see on the screen and on the radar: the Colony's
//! walled yard where players spawn, three beacons that are each a pair of
//! posts across the road, the gate wall at Beacon Three that splits the
//! field in two (its gap is what a quest bricks shut), the walled depot north
//! of the road, and the walled Frontier mine at the east end. It has no
//! tileset (clients draw their default tiles).
//!
//! The output is deterministic: the same bytes on every run.
//! `tests/example_quest_frontier.rs` builds it in memory, checks that, and
//! plays the quest line on it.

use std::collections::BTreeSet;
use std::ops::RangeInclusive;
use std::path::PathBuf;

use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap, TileEntry};

/// A plain wall tile.
const WALL: u8 = 1;
/// The walled field: tiles `FIELD_X` and `FIELD_Y`, walls included.
const FIELD_X: RangeInclusive<u16> = 420..=604;
const FIELD_Y: RangeInclusive<u16> = 440..=564;
/// The rows the road's openings leave free: the Colony's and the Frontier's
/// doors.
const DOOR: RangeInclusive<u16> = 508..=516;
/// The gate wall at Beacon Three: column `GATE_X`, from the field's north
/// wall to its south wall, except the road's gap `GATE_GAP`.
pub const GATE_X: u16 = 543;
/// The road's gap in the gate wall, the rows a quest bricks shut.
pub const GATE_GAP: RangeInclusive<u16> = 506..=518;

/// A named rectangle of tiles, `x` and `y` inclusive.
pub struct Area(
    pub &'static str,
    pub RangeInclusive<u16>,
    pub RangeInclusive<u16>,
);

/// Every named region of the field, west to east along the road, then the
/// depot.
pub const AREAS: &[Area] = &[
    // the Colony's yard: where players spawn and the Foreman stands
    Area("colony", 430..=446, 500..=524),
    // the three beacons, each between two posts across the road
    Area("beacon_1", 468..=482, 500..=524),
    Area("beacon_2", 506..=520, 500..=524),
    Area("beacon_3", 544..=558, 500..=524),
    // the mine at the far end of the road
    Area("frontier", 582..=598, 500..=524),
    // the supply depot, a walled compound north of the road
    Area("depot", 500..=528, 446..=458),
];

/// The area named `name`.
pub fn area(name: &str) -> &'static Area {
    AREAS
        .iter()
        .find(|a| a.0 == name)
        .expect("one of the field's areas")
}

/// 2×2 rocks off the road, at their top-left tiles: cover in the fights.
const COVER: &[(u16, u16)] = &[(452, 452), (470, 472), (586, 456), (600, 548), (490, 540)];

/// The map's walls, as tiles.
pub fn walls() -> BTreeSet<(u16, u16)> {
    let mut w = BTreeSet::new();
    for x in FIELD_X {
        w.insert((x, *FIELD_Y.start()));
        w.insert((x, *FIELD_Y.end()));
    }
    for y in FIELD_Y {
        w.insert((*FIELD_X.start(), y));
        w.insert((*FIELD_X.end(), y));
    }
    // a yard one tile outside an area, its door where the road runs through
    let yard = |w: &mut BTreeSet<(u16, u16)>, name: &str, door_east: bool| {
        let Area(_, x, y) = area(name);
        let (x0, x1, y0, y1) = (x.start() - 1, x.end() + 1, y.start() - 1, y.end() + 1);
        for tx in x0..=x1 {
            w.insert((tx, y0));
            w.insert((tx, y1));
        }
        for ty in y0..=y1 {
            let door = DOOR.contains(&ty);
            if !(door && !door_east) {
                w.insert((x0, ty));
            }
            if !(door && door_east) {
                w.insert((x1, ty));
            }
        }
    };
    yard(&mut w, "colony", true);
    yard(&mut w, "frontier", false);
    // the beacons: a post four tiles long at each edge of the beacon, across
    // the road, so the road runs between them
    for name in ["beacon_1", "beacon_2", "beacon_3"] {
        let Area(_, x, y) = area(name);
        let mid = (x.start() + x.end()) / 2;
        for dy in 0..4 {
            w.insert((mid, y.start() + dy));
            w.insert((mid, y.end() - dy));
        }
    }
    // the gate wall at Beacon Three, north wall to south wall but the gap
    for y in FIELD_Y {
        if !GATE_GAP.contains(&y) {
            w.insert((GATE_X, y));
        }
    }
    // the depot: walls one tile outside it, its door to the south
    {
        let Area(_, x, y) = area("depot");
        let (x0, x1, y0, y1) = (x.start() - 1, x.end() + 1, y.start() - 1, y.end() + 1);
        for tx in x0..=x1 {
            w.insert((tx, y0));
            if !(510..=518).contains(&tx) {
                w.insert((tx, y1));
            }
        }
        for ty in y0..=y1 {
            w.insert((x0, ty));
            w.insert((x1, ty));
        }
    }
    for &(x, y) in COVER {
        for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            w.insert((x + dx, y + dy));
        }
    }
    w
}

/// The map.
pub fn level() -> Level {
    let tiles = walls()
        .into_iter()
        .map(|(x, y)| TileEntry { x, y, tile: WALL })
        .collect();
    let chunks: Vec<Chunk> = AREAS
        .iter()
        .map(|Area(name, x, y)| {
            let mut b = RegionBitmap::new();
            for tx in x.clone() {
                for ty in y.clone() {
                    b.set(u32::from(tx), u32::from(ty), true);
                }
            }
            Chunk::Region(Region::new((*name).to_owned(), &b))
        })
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

/// The field's region names, as the pack's places are checked against them.
pub fn region_names() -> BTreeSet<String> {
    AREAS.iter().map(|a| a.0.to_owned()).collect()
}

#[allow(dead_code)]
fn main() {
    let Some(out) = std::env::args().nth(1).map(PathBuf::from) else {
        eprintln!("usage: make_quest_frontier_map <path of the .lvl to write>");
        std::process::exit(2);
    };
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).expect("mkdir");
    }
    std::fs::write(&out, level().to_bytes()).expect("write the map");
    println!("wrote {}", out.display());
}
