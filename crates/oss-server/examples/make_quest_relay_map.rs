//! Generates the `quest-relay` example pack's map, the Belt.
//!
//! Run from the repository root, naming where the map goes:
//!
//! ```text
//! cargo run --example make_quest_relay_map -- <zone>/arenas/belt/belt.lvl
//! ```
//!
//! A walled field in the middle of the grid. Every place a quest names is an
//! eLVL region **and** something a player can see on the screen and on the
//! radar: the Cradle's walled yard where players spawn, the signal depot (a
//! pen holding the ball and the flags), four relays (Alpha, Gamma and Delta
//! are rings of single rocks; Beta is a walled hut with its receiver inside,
//! goal tiles a fired ball scores in), the debris field (a ring with rocks
//! inside), and the race course: a start line, three gates (each a pair of
//! posts) and a finish line. It has no tileset (clients draw their default
//! tiles).
//!
//! The output is deterministic: the same bytes on every run.
//! `tests/example_quest_relay.rs` builds it in memory, checks that, and plays
//! the quest line on it.

use std::collections::BTreeSet;
use std::ops::RangeInclusive;
use std::path::PathBuf;

use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap, TileEntry};

/// A plain wall tile.
const WALL: u8 = 1;
/// A goal tile: a ball fired into it scores.
const GOAL: u8 = 172;
/// The walled field: tiles `FIELD_X` and `FIELD_Y`, walls included.
const FIELD_X: RangeInclusive<u16> = 360..=664;
const FIELD_Y: RangeInclusive<u16> = 430..=594;

/// A named rectangle of tiles, `x` and `y` inclusive.
pub struct Area(
    pub &'static str,
    pub RangeInclusive<u16>,
    pub RangeInclusive<u16>,
);

/// Every named region of the Belt.
pub const AREAS: &[Area] = &[
    // the Cradle's yard: where players spawn and Nyx stands
    Area("cradle", 366..=386, 500..=524),
    // the pen the signal ball and the flags spawn in
    Area("signal_depot", 404..=420, 546..=562),
    // the four relays
    Area("relay_alpha", 412..=428, 470..=486),
    Area("relay_beta", 452..=464, 505..=519),
    Area("relay_gamma", 548..=564, 488..=504),
    Area("relay_delta", 620..=640, 456..=476),
    // the drift of scrap the drones work in
    Area("debris_field", 480..=528, 440..=480),
    // the race course, west to east: the start line, three gates, the finish
    Area("pit", 500..=516, 552..=568),
    Area("gate_a", 532..=540, 553..=567),
    Area("gate_b", 564..=572, 553..=567),
    Area("gate_c", 596..=604, 553..=567),
    Area("finish", 628..=648, 552..=568),
];

/// The area named `name`.
pub fn area(name: &str) -> &'static Area {
    AREAS
        .iter()
        .find(|a| a.0 == name)
        .expect("one of the Belt's areas")
}

/// The rows the Cradle's and Relay Beta's doors leave open.
const DOOR: RangeInclusive<u16> = 509..=515;
/// The columns the depot's gate leaves open, on its north side.
const DEPOT_GATE: RangeInclusive<u16> = 409..=415;
/// 2×2 rocks inside the debris field, at their top-left tiles.
const DEBRIS: &[(u16, u16)] = &[(490, 448), (516, 452), (494, 470), (518, 472)];

/// Relay Beta's receiver: four goal tiles, which a ball fired into scores
/// (any team's, with the default `Soccer:Mode` 0). Off the hut's middle, so
/// its centre stays clear.
pub const RECEIVER: [(u16, u16); 4] = [(461, 507), (462, 507), (461, 508), (462, 508)];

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
    // walls one tile outside an area; `door` says which side is left open
    // where: east or west rows `DOOR`, or the north columns `DEPOT_GATE`
    let walled = |w: &mut BTreeSet<(u16, u16)>, name: &str, door: &str| {
        let Area(_, x, y) = area(name);
        let (x0, x1, y0, y1) = (x.start() - 1, x.end() + 1, y.start() - 1, y.end() + 1);
        for tx in x0..=x1 {
            if !(door == "north" && DEPOT_GATE.contains(&tx)) {
                w.insert((tx, y0));
            }
            w.insert((tx, y1));
        }
        for ty in y0..=y1 {
            let open = DOOR.contains(&ty);
            if !(open && door == "west") {
                w.insert((x0, ty));
            }
            if !(open && door == "east") {
                w.insert((x1, ty));
            }
        }
    };
    walled(&mut w, "cradle", "east");
    walled(&mut w, "relay_beta", "west");
    walled(&mut w, "signal_depot", "north");
    // the rings: a rock every fourth tile round the area's edge
    for name in ["relay_alpha", "relay_gamma", "relay_delta", "debris_field"] {
        let Area(_, x, y) = area(name);
        let (x0, x1, y0, y1) = (*x.start(), *x.end(), *y.start(), *y.end());
        for tx in (x0..=x1).step_by(4) {
            w.insert((tx, y0));
            w.insert((tx, y1));
        }
        for ty in (y0..=y1).step_by(4) {
            w.insert((x0, ty));
            w.insert((x1, ty));
        }
    }
    for &(x, y) in DEBRIS {
        for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            w.insert((x + dx, y + dy));
        }
    }
    // the start and finish lines: a rock every other tile along the north
    // and south edges, the ends left open for the course
    for name in ["pit", "finish"] {
        let Area(_, x, y) = area(name);
        for tx in x.clone().step_by(2) {
            w.insert((tx, *y.start()));
            w.insert((tx, *y.end()));
        }
    }
    // the gates: a post four tiles long just north and south of each
    for name in ["gate_a", "gate_b", "gate_c"] {
        let Area(_, x, y) = area(name);
        let mid = (x.start() + x.end()) / 2;
        for d in 1..=4 {
            w.insert((mid, y.start() - d));
            w.insert((mid, y.end() + d));
        }
    }
    w
}

/// The map.
pub fn level() -> Level {
    let tiles = walls()
        .into_iter()
        .map(|(x, y)| TileEntry { x, y, tile: WALL })
        .chain(
            RECEIVER
                .iter()
                .map(|&(x, y)| TileEntry { x, y, tile: GOAL }),
        )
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

/// The Belt's region names, as the pack's places are checked against them.
pub fn region_names() -> BTreeSet<String> {
    AREAS.iter().map(|a| a.0.to_owned()).collect()
}

#[allow(dead_code)]
fn main() {
    let Some(out) = std::env::args().nth(1).map(PathBuf::from) else {
        eprintln!("usage: make_quest_relay_map <path of the .lvl to write>");
        std::process::exit(2);
    };
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).expect("mkdir");
    }
    std::fs::write(&out, level().to_bytes()).expect("write the map");
    println!("wrote {}", out.display());
}
