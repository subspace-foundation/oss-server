//! Generates the `ctf` arena's map, `zone/arenas/ctf/ctf.lvl`.
//!
//! Run from the repository root:
//!
//! ```text
//! cargo run --example make_ctf_map
//! ```
//!
//! An invented map, small enough to read here: a walled square in the
//! middle of the 1024x1024 grid, a pillar at each corner of the flag field
//! in its centre, and a short wall on the left and right where each team
//! can hold its flags. It has no tileset (clients draw their default
//! tiles) and no regions. The output is deterministic, so re-running this
//! produces the committed file byte for byte.

use std::path::PathBuf;

use oss_formats::{Level, TileEntry};

/// A plain wall tile.
const WALL: u8 = 1;
/// The middle of the grid, where the flags spawn and a spectator starts.
const CENTRE: u16 = 512;
/// Half the side of the walled square, in tiles.
const HALF: u16 = 48;

fn main() {
    let mut tiles = Vec::new();
    let mut wall = |x: u16, y: u16| tiles.push(TileEntry { x, y, tile: WALL });
    let (lo, hi) = (CENTRE - HALF, CENTRE + HALF);
    // the outer wall
    for i in lo..=hi {
        wall(i, lo);
        wall(i, hi);
        wall(lo, i);
        wall(hi, i);
    }
    // a 2x2 pillar at each corner of the flag field
    for (cx, cy) in [(-12, -12), (12, -12), (-12, 12), (12, 12)] {
        let (x, y) = (
            CENTRE.wrapping_add_signed(cx),
            CENTRE.wrapping_add_signed(cy),
        );
        for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            wall(x + dx, y + dy);
        }
    }
    // a holding wall on each side
    for y in CENTRE - 8..=CENTRE + 8 {
        wall(lo + 24, y);
        wall(hi - 24, y);
    }

    let level = Level {
        tiles,
        ..Level::default()
    };
    let out: PathBuf = ["zone", "arenas", "ctf", "ctf.lvl"].iter().collect();
    std::fs::create_dir_all(out.parent().expect("parent")).expect("mkdir");
    std::fs::write(&out, level.to_bytes()).expect("write the map");
    println!("wrote {}", out.display());
}
