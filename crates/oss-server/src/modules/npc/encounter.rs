//! Encounter bricks: an encounter's `lock` areas, and the `bricks` steps of
//! NPCs' skills, as bricks in the arena (the `bricks` module).
//!
//! - **Locks.** When an encounter engages, each area of its `lock` becomes
//!   bricks over the area's tiles (`World::area_tiles`): rows of the same
//!   tiles are merged, and each block is one brick a row, or one a column
//!   when it is taller than it is wide. They stay
//!   while the encounter is engaged: a client drops a brick after
//!   `Brick:BrickTime`, so they are dropped again before that.
//! - **Steps.** A `bricks` step makes bricks along its path, from point to
//!   point, for its `ms`, dropped again as locks are if `Brick:BrickTime`
//!   is shorter.
//! - **Lifting.** An NPC's bricks are lifted when its encounter resets or
//!   is defeated, when it is reset, dies or is removed, and when its world
//!   is dropped; a step's also when its `ms` have passed. A client cannot
//!   remove one brick, so a lift sends the arena a clear and then the
//!   bricks still live (`bricks::lift_bricks`).
//! - **Not on the map's tiles.** A brick is split around any tile of the
//!   map that is not empty (a wall, a door, a safe zone and so on), so
//!   that lifting it gives the map back as it was. Players' own bricks
//!   don't count: they may share tiles.
//! - **Whose bricks.** They are on the NPC's own frequency (`stats.freq`),
//!   so players on that frequency pass them, as with any team's bricks.
//! - **How many.** At most [`MAX_BRICKS`] bricks each lock or step; the
//!   rest are left out, with a warning.
//!
//! Without the `bricks` module loaded, nothing is dropped.

use oss_npc::engine::Event;
use oss_proto::common::Brick;

use crate::arena::ArenaId;
use crate::zone::Zone;

use super::super::bricks;
use super::super::mapdata::{self, ArenaMap, TILE_BRICK};
use super::world::ArenaNpcs;

/// The most bricks one lock or one `bricks` step makes.
pub const MAX_BRICKS: usize = 64;

/// A map is 1024 tiles square.
const MAP_TILES: i64 = 1024;

/// Pixels a tile.
const TILE_PX: i64 = 16;

/// Ticks a brick is kept before it is dropped again, at the least.
const MIN_REDROP: i64 = 10;

/// What made a set of bricks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Lock,
    Step,
}

/// One lock or step of one NPC.
#[derive(Debug)]
struct Set {
    npc: usize,
    kind: Kind,
    freq: i16,
    /// Tile segments `(x1, y1, x2, y2)`.
    segs: Vec<(i32, i32, i32, i32)>,
    /// The engine tick it ends on, for a step.
    until: Option<i64>,
    /// The engine tick to drop it again on.
    redrop: i64,
    /// The bricks dropped for it that may still be live.
    dropped: Vec<Brick>,
}

/// An arena's NPC bricks.
#[derive(Debug)]
pub struct ArenaBricks {
    arena: ArenaId,
    sets: Vec<Set>,
}

impl ArenaBricks {
    /// None yet, for `arena`.
    pub fn new(arena: ArenaId) -> Self {
        ArenaBricks {
            arena,
            sets: Vec::new(),
        }
    }

    /// The bricks NPC `n` has up, for `?npc status`: none without the
    /// `bricks` module.
    pub fn count(&self, n: usize) -> usize {
        self.sets
            .iter()
            .filter(|s| s.npc == n && !s.dropped.is_empty())
            .map(|s| s.segs.len())
            .sum()
    }
}

/// Acts on one of NPC `n`'s events.
pub fn on_event(zone: &mut Zone, st: &mut ArenaNpcs, n: usize, ev: &Event) {
    match ev.ev {
        "encounter" => match ev.get("state").as_str() {
            Some("engaged") => {
                lift(zone, st, n);
                let mut segs = Vec::new();
                for area in ev.get("lock").as_list().into_iter().flatten() {
                    let rects = st
                        .world
                        .run(|eng| eng.area_tiles(n, area))
                        .flatten()
                        .unwrap_or_default();
                    segs.extend(merge_rows(rects).into_iter().flat_map(rect_segments));
                }
                add(zone, st, n, Kind::Lock, segs, None);
            }
            _ => lift(zone, st, n),
        },
        "bricks" => {
            let path: Vec<(i64, i64)> = ev
                .get("path")
                .as_list()
                .into_iter()
                .flatten()
                .filter_map(|p| {
                    let p = p.as_list()?;
                    Some((p.first()?.as_int()?, p.get(1)?.as_int()?))
                })
                .collect();
            let ms = ev.get("ms").as_int().unwrap_or(0).clamp(0, 60_000);
            // whole ticks, rounded up
            let until = st.t + (ms + 9) / 10;
            add(zone, st, n, Kind::Step, path_segments(&path), Some(until));
        }
        "death" | "reset" => lift(zone, st, n),
        _ => {}
    }
}

/// Drops sets due again and lifts steps that have run out; once a tick,
/// after the world's events.
pub fn tick(zone: &mut Zone, st: &mut ArenaNpcs) {
    let (arena, t) = (st.bricks.arena, st.t);
    let mut ended = Vec::new();
    for (i, s) in st.bricks.sets.iter_mut().enumerate() {
        if s.until.is_some_and(|u| t >= u) {
            ended.push(i);
        } else if t >= s.redrop {
            drop_set(zone, arena, s, t);
        }
    }
    for i in ended.into_iter().rev() {
        let s = st.bricks.sets.remove(i);
        bricks::lift_bricks(zone, arena, &s.dropped);
    }
}

/// Lifts every brick of NPC `n`.
pub fn lift(zone: &mut Zone, st: &mut ArenaNpcs, n: usize) {
    let arena = st.bricks.arena;
    let mut gone = Vec::new();
    st.bricks.sets.retain_mut(|s| {
        if s.npc == n {
            gone.append(&mut s.dropped);
            false
        } else {
            true
        }
    });
    if !gone.is_empty() {
        bricks::lift_bricks(zone, arena, &gone);
    }
}

/// Lifts every NPC brick of the arena.
pub fn lift_all(zone: &mut Zone, st: &mut ArenaNpcs) {
    let arena = st.bricks.arena;
    let gone: Vec<Brick> = std::mem::take(&mut st.bricks.sets)
        .into_iter()
        .flat_map(|s| s.dropped)
        .collect();
    if !gone.is_empty() {
        bricks::lift_bricks(zone, arena, &gone);
    }
}

fn add(
    zone: &mut Zone,
    st: &mut ArenaNpcs,
    n: usize,
    kind: Kind,
    segs: Vec<(i32, i32, i32, i32)>,
    until: Option<i64>,
) {
    // The split is made once, here, against the map as it is now; the set
    // is dropped again with the same segments. A map tile that changes
    // while the set is up is not followed: a brick over a tile that becomes
    // a wall would clear that wall when lifted, and a tile that becomes
    // empty stays a gap. That is acceptable because the server's map tiles
    // do not change while an arena runs: only bricks are drawn into it (and
    // `split_open` passes those), and a door opens and closes on clients
    // only, while the server's map keeps the door tile, which the split
    // leaves out; and the map is loaded once, when the arena is created,
    // not again on a config change (`mapdata`).
    let mut segs = match mapdata::arena_map(zone, st.bricks.arena) {
        Some(m) => segs.into_iter().flat_map(|s| split_open(m, s)).collect(),
        None => segs,
    };
    if segs.len() > MAX_BRICKS {
        tracing::warn!(target: "npc", npc = n, bricks = segs.len(), "more bricks than MAX_BRICKS; the rest are left out");
        segs.truncate(MAX_BRICKS);
    }
    if segs.is_empty() {
        return;
    }
    let freq = st
        .at
        .get(&n)
        .and_then(|(id, _)| st.defs.get(id))
        .map_or(9999, |d| d.freq);
    let mut s = Set {
        npc: n,
        kind,
        freq: i16::try_from(freq).unwrap_or(9999),
        segs,
        until,
        redrop: st.t,
        dropped: Vec::new(),
    };
    drop_set(zone, st.bricks.arena, &mut s, st.t);
    tracing::debug!(target: "npc", npc = n, kind = ?s.kind, bricks = s.segs.len(), "NPC bricks dropped");
    st.bricks.sets.push(s);
}

fn drop_set(zone: &mut Zone, arena: ArenaId, s: &mut Set, t: i64) {
    let Some(time) = bricks::brick_time(zone, arena) else {
        // no bricks module: nothing to drop, now or later
        s.redrop = i64::MAX;
        return;
    };
    // drop again a quarter of the brick time early
    let every = (i64::from(time) * 3 / 4).max(MIN_REDROP);
    if s.until.is_some_and(|u| t + i64::from(time) >= u) {
        // these last as long as the step: not again
        s.redrop = i64::MAX;
    } else {
        s.redrop = t + every;
    }
    // the bricks of the last drop are about to go: forget those gone
    let now = zone.now().wire();
    s.dropped
        .retain(|b| (now.wrapping_sub(b.start_time.wrapping_add(time)) as i32) <= 0);
    for &seg in &s.segs {
        if let Some(b) = bricks::drop_brick_as(zone, arena, s.freq, seg) {
            s.dropped.push(b);
        }
    }
}

/// Tile rectangles with the rows of the same columns merged: `area_tiles`
/// gives an area other than a map region one rectangle a run of tiles in a
/// row.
fn merge_rows(rects: Vec<(i64, i64, i64, i64)>) -> Vec<(i64, i64, i64, i64)> {
    let mut out: Vec<(i64, i64, i64, i64)> = Vec::new();
    for (tx, ty, tw, th) in rects {
        match out
            .iter_mut()
            .find(|r| r.0 == tx && r.2 == tw && r.1.saturating_add(r.3) == ty)
        {
            Some(r) => r.3 = r.3.saturating_add(th),
            None => out.push((tx, ty, tw, th)),
        }
    }
    out
}

/// A tile rectangle `(tx, ty, tw, th)` as bricks, within the map: one a
/// row, or one a column when it is taller than wide.
fn rect_segments((tx, ty, tw, th): (i64, i64, i64, i64)) -> Vec<(i32, i32, i32, i32)> {
    let span = |at: i64, len: i64| {
        let (lo, hi) = (at.max(0), at.saturating_add(len).min(MAP_TILES) - 1);
        (lo <= hi).then_some((lo as i32, hi as i32))
    };
    let (Some((x1, x2)), Some((y1, y2))) = (span(tx, tw), span(ty, th)) else {
        return Vec::new();
    };
    if tw >= th {
        (y1..=y2).map(|y| (x1, y, x2, y)).collect()
    } else {
        (x1..=x2).map(|x| (x, y1, x, y2)).collect()
    }
}

/// The parts of brick `seg` over empty tiles of the map (or players'
/// bricks).
pub(super) fn split_open(
    m: &ArenaMap,
    (x1, y1, x2, y2): (i32, i32, i32, i32),
) -> Vec<(i32, i32, i32, i32)> {
    let open = |x: i32, y: i32| matches!(m.tile(x, y), 0 | TILE_BRICK);
    let tiles: Vec<(i32, i32)> = if y1 == y2 {
        (x1.min(x2)..=x1.max(x2)).map(|x| (x, y1)).collect()
    } else {
        (y1.min(y2)..=y1.max(y2)).map(|y| (x1, y)).collect()
    };
    let mut out = Vec::new();
    let mut run: Option<((i32, i32), (i32, i32))> = None;
    for (x, y) in tiles {
        if open(x, y) {
            run = Some(run.map_or(((x, y), (x, y)), |(a, _)| (a, (x, y))));
        } else if let Some((a, b)) = run.take() {
            out.push((a.0, a.1, b.0, b.1));
        }
    }
    if let Some((a, b)) = run {
        out.push((a.0, a.1, b.0, b.1));
    }
    out
}

/// A path in pixels as bricks: each leg from point to point as the tiles
/// a line through them crosses, one brick a run of tiles in a row.
pub(super) fn path_segments(path: &[(i64, i64)]) -> Vec<(i32, i32, i32, i32)> {
    let tile = |(x, y): (i64, i64)| {
        let c = |v: i64| (v.clamp(0, MAP_TILES * TILE_PX - 1) / TILE_PX) as i32;
        (c(x), c(y))
    };
    let mut out: Vec<(i32, i32, i32, i32)> = Vec::new();
    let mut push = |x: i32, y: i32| {
        // extend the last brick if this tile continues its row or column
        if let Some(last) = out.last_mut() {
            let (x1, y1, x2, y2) = *last;
            if (x1, y1, x2, y2) == (x, y, x, y) || (x1 <= x && x <= x2 && y1 <= y && y <= y2) {
                return;
            }
            if y1 == y2 && y == y1 && x == x2 + 1 {
                last.2 = x;
                return;
            }
            if y1 == y2 && y == y1 && x + 1 == x1 {
                last.0 = x;
                return;
            }
            if x1 == x2 && x == x1 && (y == y2 + 1 || y + 1 == y1) {
                if y == y2 + 1 {
                    last.3 = y;
                } else {
                    last.1 = y;
                }
                return;
            }
        }
        out.push((x, y, x, y));
    };
    match path {
        [] => {}
        [only] => {
            let (x, y) = tile(*only);
            push(x, y);
        }
        _ => {
            for leg in path.windows(2) {
                let (a, b) = (tile(leg[0]), tile(leg[1]));
                for (x, y) in line(a, b) {
                    push(x, y);
                }
            }
        }
    }
    out
}

/// The tiles from `a` to `b` on a line (Bresenham), both ends included.
fn line((x0, y0): (i32, i32), (x1, y1): (i32, i32)) -> Vec<(i32, i32)> {
    let (dx, dy) = ((x1 - x0).abs(), -(y1 - y0).abs());
    let (sx, sy) = (if x0 < x1 { 1 } else { -1 }, if y0 < y1 { 1 } else { -1 });
    let (mut x, mut y, mut err) = (x0, y0, dx + dy);
    let mut out = vec![(x, y)];
    while (x, y) != (x1, y1) {
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x += sx;
        }
        if e2 <= dx {
            err += dx;
            y += sy;
        }
        out.push((x, y));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_rect_is_a_brick_a_row_and_a_tall_one_a_brick_a_column() {
        assert_eq!(
            rect_segments((10, 20, 4, 2)),
            vec![(10, 20, 13, 20), (10, 21, 13, 21)]
        );
        assert_eq!(rect_segments((10, 20, 1, 3)), vec![(10, 20, 10, 22)]);
        assert_eq!(rect_segments((1020, 5, 10, 1)), vec![(1020, 5, 1023, 5)]);
        assert!(rect_segments((0, 0, 0, 3)).is_empty());
        // wholly off the map: nothing, not a brick on its edge
        assert!(rect_segments((-5, 7, 2, 1)).is_empty());
        assert!(rect_segments((1024, 7, 2, 1)).is_empty());
        assert!(rect_segments((i64::MAX, 7, 2, 1)).is_empty());
    }

    #[test]
    fn runs_of_the_same_columns_merge_into_a_column() {
        // a place 1 wide and 3 high comes as three runs
        let rects = vec![
            (10, 20, 1, 1),
            (10, 21, 1, 1),
            (10, 22, 1, 1),
            (12, 21, 2, 1),
        ];
        assert_eq!(merge_rows(rects), vec![(10, 20, 1, 3), (12, 21, 2, 1)]);
        assert_eq!(rect_segments((10, 20, 1, 3)), vec![(10, 20, 10, 22)]);
    }

    #[test]
    fn a_brick_is_split_around_the_map_s_tiles() {
        let mut b = Vec::new();
        for (x, y, tile) in [(12u32, 5u32, 1u32), (13, 5, 171), (7, 9, 1), (14, 5, 250)] {
            b.extend_from_slice(&(x | (y << 12) | (tile << 24)).to_le_bytes());
        }
        let m = ArenaMap::from_bytes(&b);
        assert_eq!(
            split_open(&m, (10, 5, 16, 5)),
            vec![(10, 5, 11, 5), (14, 5, 16, 5)]
        );
        assert_eq!(
            split_open(&m, (7, 8, 7, 10)),
            vec![(7, 8, 7, 8), (7, 10, 7, 10)]
        );
        assert!(split_open(&m, (12, 5, 13, 5)).is_empty());
    }

    #[test]
    fn a_path_is_bricks_along_its_legs() {
        // across, then down: one row brick and one column brick
        let p = [(8000, 8000), (8100, 8000), (8100, 8100)];
        assert_eq!(
            path_segments(&p),
            vec![(500, 500, 506, 500), (506, 501, 506, 506)]
        );
        // a diagonal: one tile a row
        let d = path_segments(&[(0, 0), (48, 48)]);
        assert_eq!(
            d,
            vec![(0, 0, 0, 0), (1, 1, 1, 1), (2, 2, 2, 2), (3, 3, 3, 3)]
        );
        // off the map is clamped to it
        assert_eq!(path_segments(&[(-50, 20000)]), vec![(0, 1023, 0, 1023)]);
        assert!(path_segments(&[]).is_empty());
    }
}
