//! Generates the `quest-relay` example pack's map, `quest-relay.lvl`.
//!
//! Run from the repository root:
//!
//! ```text
//! cargo run --example make_quest_relay_map
//! ```
//!
//! An invented map for the quest-relay example: a west-to-east belt across an
//! asteroid field, with the four relay stations the player re-lights along
//! it, a signal depot, a debris field, three gates and a finish line, all
//! named eLVL regions. The pack's `server/places.toml` names the same places
//! in pixels (each tile is 16 pixels), so a quest's places and the map's
//! labels agree. A few 2×2 asteroid clusters sit off the belt as cover. It
//! has no tileset (clients draw their default tiles). The output is
//! deterministic, so re-running this produces the same file byte for byte.

use std::path::PathBuf;

use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap, TileEntry};

/// A plain wall tile (an asteroid block).
const WALL: u8 = 1;

/// The tile coords of each named place, on or beside the belt. The pack's
/// `server/places.toml` gives the same places as pixels (`px`).
pub const CRADLE: (u16, u16) = (64, 512);
pub const RELAY_ALPHA: (u16, u16) = (160, 512);
pub const SIGNAL_DEPOT: (u16, u16) = (224, 512);
pub const RELAY_BETA: (u16, u16) = (320, 512);
pub const DEBRIS_FIELD: (u16, u16) = (400, 512);
pub const GATE_A: (u16, u16) = (480, 512);
pub const GATE_B: (u16, u16) = (544, 512);
pub const GATE_C: (u16, u16) = (608, 512);
pub const RELAY_GAMMA: (u16, u16) = (672, 512);
pub const RELAY_DELTA: (u16, u16) = (800, 512);
pub const FINISH: (u16, u16) = (880, 512);
pub const PIT: (u16, u16) = (736, 576);

/// A tile's pixel position (its top-left corner): tiles are 16 pixels.
pub fn px(t: (u16, u16)) -> (i16, i16) {
    let x = i32::from(t.0) * 16;
    let y = i32::from(t.1) * 16;
    (
        i16::try_from(x).expect("a tile's pixel position fits in i16"),
        i16::try_from(y).expect("a tile's pixel position fits in i16"),
    )
}

/// A named square of tiles around a centre tile: `half` tiles each way.
struct Site(&'static str, (u16, u16), u16);

/// Every place a quest names, as a labelled region of the map.
const SITES: &[Site] = &[
    Site("cradle", CRADLE, 4),
    Site("relay_alpha", RELAY_ALPHA, 4),
    Site("signal_depot", SIGNAL_DEPOT, 4),
    Site("relay_beta", RELAY_BETA, 4),
    Site("debris_field", DEBRIS_FIELD, 8),
    Site("gate_a", GATE_A, 3),
    Site("gate_b", GATE_B, 3),
    Site("gate_c", GATE_C, 3),
    Site("relay_gamma", RELAY_GAMMA, 4),
    Site("relay_delta", RELAY_DELTA, 4),
    Site("finish", FINISH, 4),
    Site("pit", PIT, 4),
];

/// 2×2 asteroid clusters, off the belt so the route stays clear.
const ASTEROIDS: &[(u16, u16)] = &[
    (288, 448),
    (480, 448),
    (640, 576),
    (800, 448),
    (352, 576),
    (544, 448),
];

/// The map.
pub fn level() -> Level {
    let mut tiles = Vec::new();
    let mut wall = |x: u16, y: u16| tiles.push(TileEntry { x, y, tile: WALL });
    for &(x, y) in ASTEROIDS {
        for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            wall(x + dx, y + dy);
        }
    }

    let square = |name: &str, (cx, cy): (u16, u16), half: u16| {
        let mut b = RegionBitmap::new();
        for tx in cx.saturating_sub(half)..=cx.saturating_add(half) {
            for ty in cy.saturating_sub(half)..=cy.saturating_add(half) {
                b.set(u32::from(tx), u32::from(ty), true);
            }
        }
        Chunk::Region(Region::new(name, &b))
    };
    let chunks: Vec<Chunk> = SITES
        .iter()
        .map(|Site(name, at, half)| square(name, *at, *half))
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
    let out: PathBuf = ["zone", "arenas", "quest-relay", "quest-relay.lvl"]
        .iter()
        .collect();
    std::fs::create_dir_all(out.parent().expect("parent")).expect("mkdir");
    std::fs::write(&out, level().to_bytes()).expect("write the map");
    println!("wrote {}", out.display());
}
