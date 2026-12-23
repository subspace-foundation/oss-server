//! Generates the `quest-line` example pack's map, Harrow Cove.
//!
//! Run from the repository root, naming where the map goes:
//!
//! ```text
//! cargo run --example make_quest_line_map -- <zone>/arenas/cove/cove.lvl
//! ```
//!
//! A walled cove in the middle of the grid. Every place a quest names is an
//! eLVL region **and** something a player can see on the screen and on the
//! radar: the jetty the Keeper stands on, two walled pens (the storehouse
//! with the oil drum, the galley with the colours), the lamp house with its
//! two doors and the lamp inside (goal tiles, which the oil drum is fired
//! into), and three dotted rings of rocks (gull
//! rock, the channel shoal and the bar). It has no tileset (clients draw
//! their default tiles).
//!
//! The output is deterministic: the same bytes on every run.
//! `tests/example_quest_line.rs` builds it in memory, checks that, and plays
//! the quest line on it.

use std::collections::BTreeSet;
use std::ops::RangeInclusive;
use std::path::PathBuf;

use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap, TileEntry};

/// A plain wall tile.
const WALL: u8 = 1;
/// A goal tile: a ball fired into it scores.
const GOAL: u8 = 172;
/// The walled cove: tiles `FIELD` on both axes, walls included.
const FIELD: RangeInclusive<u16> = 380..=644;
/// The tiles of a pen's gate, along its open side.
const GATE: RangeInclusive<u16> = 437..=443;

/// A named rectangle of tiles, `x` and `y` inclusive.
pub struct Area(
    pub &'static str,
    pub RangeInclusive<u16>,
    pub RangeInclusive<u16>,
);

/// Every named region of the cove.
pub const AREAS: &[Area] = &[
    // the jetty: where players spawn and the Keeper stands
    Area("dock", 386..=410, 500..=524),
    // the storehouse pen, where the oil drum (the ball) spawns
    Area("storehouse", 431..=449, 421..=439),
    // the galley pen, where the cove's colours (the flags) spawn
    Area("galley", 431..=449, 581..=599),
    // inside the lamp house
    Area("lamp_room", 601..=615, 503..=517),
    // the dotted rings
    Area("gull_rock", 496..=520, 446..=470),
    Area("channel_shoal", 520..=548, 596..=616),
    Area("the_bar", 556..=584, 414..=432),
];

/// The area named `name`.
pub fn area(name: &str) -> &'static Area {
    AREAS
        .iter()
        .find(|a| a.0 == name)
        .expect("one of the cove's areas")
}

/// The map's walls, as tiles.
pub fn walls() -> BTreeSet<(u16, u16)> {
    let mut w = BTreeSet::new();
    let (lo, hi) = (*FIELD.start(), *FIELD.end());
    for i in FIELD {
        w.insert((i, lo));
        w.insert((i, hi));
        w.insert((lo, i));
        w.insert((hi, i));
    }
    // the jetty: two arms reaching out from the west wall
    for x in 381..=406 {
        w.insert((x, 497));
        w.insert((x, 527));
    }
    // the pens: a wall one tile outside the area, with a gate on one side
    for (name, gate_south) in [("storehouse", true), ("galley", false)] {
        let Area(_, x, y) = area(name);
        let (x0, x1, y0, y1) = (x.start() - 1, x.end() + 1, y.start() - 1, y.end() + 1);
        for tx in x0..=x1 {
            let gate = GATE.contains(&tx);
            if !(gate && !gate_south) {
                w.insert((tx, y0));
            }
            if !(gate && gate_south) {
                w.insert((tx, y1));
            }
        }
        for ty in y0..=y1 {
            w.insert((x0, ty));
            w.insert((x1, ty));
        }
    }
    // the lamp house: walls round the lamp room, a door west and east
    for x in 600..=616 {
        w.insert((x, 502));
        w.insert((x, 518));
    }
    for y in 502..=518 {
        if !(507..=513).contains(&y) {
            w.insert((600, y));
            w.insert((616, y));
        }
    }
    // the dotted rings: a rock every fourth tile round the area's edge
    for name in ["gull_rock", "channel_shoal", "the_bar"] {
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
    w
}

/// The lamp in the lamp house: four goal tiles, which a ball fired into
/// scores (any team's, with the default `Soccer:Mode` 0). Off the room's
/// middle, so its centre stays clear.
pub const LAMP: [(u16, u16); 4] = [(611, 506), (612, 506), (611, 507), (612, 507)];

/// The map.
pub fn level() -> Level {
    let tiles = walls()
        .into_iter()
        .map(|(x, y)| TileEntry { x, y, tile: WALL })
        .chain(LAMP.iter().map(|&(x, y)| TileEntry { x, y, tile: GOAL }))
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

/// The cove's region names, as the pack's places are checked against them.
pub fn region_names() -> BTreeSet<String> {
    AREAS.iter().map(|a| a.0.to_owned()).collect()
}

#[allow(dead_code)]
fn main() {
    let Some(out) = std::env::args().nth(1).map(PathBuf::from) else {
        eprintln!("usage: make_quest_line_map <path of the .lvl to write>");
        std::process::exit(2);
    };
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).expect("mkdir");
    }
    std::fs::write(&out, level().to_bytes()).expect("write the map");
    println!("wrote {}", out.display());
}
