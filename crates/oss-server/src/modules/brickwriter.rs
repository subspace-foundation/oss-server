//! `brickwriter`: text written in bricks (ASSS `funky/brickwriter.c`, listed
//! as `funky:brickwriter`).
//!
//! `?brickwrite <text>` writes the text in bricks for the sender's team,
//! centred on their ship. Other modules call [`BrickWriter::brick_write`]
//! (ASSS's `brickwriter-2` interface).
//!
//! **The letters** are ASSS's: `brickwriter/banner.font` is ASSS's
//! `scripts/banner.font` unchanged (95 letters, ' ' to '~', 8 rows each).
//! ASSS turns it into brick segments at build time with
//! `scripts/processfont.py`; [`letters`] is a port of that script and runs
//! once, when first needed. For every run length `n` from the letter's
//! larger side down to 1 it takes the horizontal runs of `n` or more `#`,
//! then the vertical ones, each a brick; a run may cross a `#` already used
//! by another brick, so bricks can overlap, as in ASSS.
//!
//! **Placement**, as ASSS: the text is as wide as its letters plus one tile
//! after each, it starts half that width to the left of `(x, y)` and half a
//! letter height up, and each letter's bricks are dropped where the letter
//! falls. Characters outside ' '..'~' are skipped. The command has no help
//! text in ASSS, and none here.

use std::sync::{Arc, OnceLock};

use crate::arena::ArenaId;
use crate::commands::Invocation;
use crate::module::{Module, ModuleError};
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

use super::bricks::BrickDrop;

const FONT: &str = include_str!("brickwriter/banner.font");
const FIRST: u8 = b' ';
const LAST: u8 = b'~';
const LETTERS: usize = (LAST - FIRST + 1) as usize;

/// One letter: its width in tiles and its bricks, `(x1, y1, x2, y2)` from
/// the letter's top left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Letter {
    /// Width in tiles.
    pub width: i32,
    /// Brick segments.
    pub bricks: Vec<(i32, i32, i32, i32)>,
}

/// The font: every letter from ' ' to '~', and the letter height.
#[derive(Debug)]
pub struct Font {
    /// Letter height in tiles (ASSS `letterheight`).
    pub height: i32,
    /// The letters, ' ' first.
    pub letters: Vec<Letter>,
}

const YES: u8 = b'#';
const MAYBE: u8 = b'@';
const NO: u8 = b'.';

/// processfont.py's `gethoriz`: runs of at least `min` along each row.
fn horizontal(mat: &mut [Vec<u8>], min: usize, out: &mut Vec<(i32, i32, i32, i32)>) {
    let width = mat.first().map_or(0, Vec::len);
    for (y, row) in mat.iter_mut().enumerate() {
        let mut x = 0;
        while x < width {
            if row[x] == YES {
                let mut nx = x;
                while nx < width && row[nx] != NO {
                    nx += 1;
                }
                if nx - x >= min {
                    row[x..nx].fill(MAYBE);
                    out.push((x as i32, y as i32, nx as i32 - 1, y as i32));
                }
                x = nx;
            } else {
                x += 1;
            }
        }
    }
}

/// processfont.py's `getvert`: runs of at least `min` down each column.
fn vertical(mat: &mut [Vec<u8>], min: usize, out: &mut Vec<(i32, i32, i32, i32)>) {
    let height = mat.len();
    let width = mat.first().map_or(0, Vec::len);
    for x in 0..width {
        let mut y = 0;
        while y < height {
            if mat[y][x] == YES {
                let mut ny = y;
                while ny < height && mat[ny][x] != NO {
                    ny += 1;
                }
                if ny - y >= min {
                    for row in &mut mat[y..ny] {
                        row[x] = MAYBE;
                    }
                    out.push((x as i32, y as i32, x as i32, ny as i32 - 1));
                }
                y = ny;
            } else {
                y += 1;
            }
        }
    }
}

/// processfont.py's `processfile`, on ASSS's `banner.font`.
fn build(text: &str) -> Font {
    let rows: Vec<&str> = text.lines().map(str::trim).collect();
    let per = rows.len() / LETTERS;
    let letters = rows
        .chunks(per)
        .take(LETTERS)
        .map(|rows| {
            let mut mat: Vec<Vec<u8>> = rows.iter().map(|r| r.as_bytes().to_vec()).collect();
            let width = mat.first().map_or(0, Vec::len);
            let mut bricks = Vec::new();
            for n in (1..=mat.len().max(width)).rev() {
                horizontal(&mut mat, n, &mut bricks);
                vertical(&mut mat, n, &mut bricks);
            }
            Letter {
                width: width as i32,
                bricks,
            }
        })
        .collect();
    Font {
        height: per as i32,
        letters,
    }
}

/// The letters, built from ASSS's font the first time they are needed.
pub fn letters() -> &'static Font {
    static FONT_DATA: OnceLock<Font> = OnceLock::new();
    FONT_DATA.get_or_init(|| build(FONT))
}

/// The bricks that write `text` centred on tile `(x, y)` (ASSS
/// `BrickWrite`, without dropping them).
pub fn layout(text: &[u8], x: i32, y: i32) -> Vec<(i32, i32, i32, i32)> {
    let font = letters();
    let shown = || {
        text.iter()
            .filter(|c| (FIRST..=LAST).contains(c))
            .map(|&c| &font.letters[usize::from(c - FIRST)])
    };
    let wide: i32 = shown().map(|l| l.width + 1).sum();
    let mut x = x - wide / 2;
    let y = y - font.height / 2;
    let mut out = Vec::new();
    for l in shown() {
        out.extend(
            l.bricks
                .iter()
                .map(|&(x1, y1, x2, y2)| (x + x1, y + y1, x + x2, y + y2)),
        );
        x += l.width + 1;
    }
    out
}

/// Writing text in bricks, for other modules (ASSS `Ibrickwriter`).
pub trait BrickWriter: Send + Sync {
    /// Drops the bricks that write `text` for `freq`, centred on tile
    /// `(x, y)` of `arena`.
    fn brick_write(&self, zone: &mut Zone, arena: ArenaId, freq: i16, x: i32, y: i32, text: &[u8]);
}

struct Writer;

impl BrickWriter for Writer {
    fn brick_write(&self, zone: &mut Zone, arena: ArenaId, freq: i16, x: i32, y: i32, text: &[u8]) {
        let Some(bricks) = zone.iface::<dyn BrickDrop>() else {
            return;
        };
        for seg in layout(text, x, y) {
            bricks.drop_brick(zone, arena, freq, seg);
        }
    }
}

fn c_brickwrite(zone: &mut Zone, inv: &Invocation<'_>) {
    let Some(p) = zone.players.get(inv.sender) else {
        return;
    };
    let Some(arena) = p.arena else { return };
    // ASSS: p->p_freq, and the ship's pixel position >> 4
    let (freq, x, y) = (
        p.freq as i16,
        i32::from(p.pos.x) >> 4,
        i32::from(p.pos.y) >> 4,
    );
    let text = inv.params.as_bytes().to_vec();
    if let Some(w) = zone.iface::<dyn BrickWriter>() {
        w.brick_write(zone, arena, freq, x, y, &text);
    }
}

/// The `brickwriter` module. Like ASSS's, it needs `bricks` loaded first.
pub struct BrickWriterModule;

impl Module for BrickWriterModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        if zone.iface::<dyn BrickDrop>().is_none() {
            return Err(ModuleError::Missing {
                module: "brickwriter".into(),
                needs: "bricks".into(),
            });
        }
        zone.reg
            .provide::<dyn BrickWriter>(me, Scope::Global, Arc::new(Writer));
        zone.add_command(me, "brickwrite", None, None, c_brickwrite);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn letter(c: char) -> &'static Letter {
        &letters().letters[c as usize - FIRST as usize]
    }

    #[test]
    fn the_font_has_every_letter_eight_rows_high() {
        let f = letters();
        assert_eq!(f.letters.len(), 95);
        assert_eq!(f.height, 8);
        // every row of a letter is as wide as its first
        let rows: Vec<&str> = FONT.lines().map(str::trim).collect();
        for (i, l) in rows.chunks(8).enumerate() {
            assert!(l.iter().all(|r| r.len() == l[0].len()), "letter {i}");
        }
    }

    // Worked by hand from processfont.py.
    #[test]
    fn letters_match_processfont() {
        assert_eq!(
            letter(' '),
            &Letter {
                width: 2,
                bricks: vec![]
            }
        );
        assert_eq!(
            letter('-'),
            &Letter {
                width: 5,
                bricks: vec![(0, 3, 4, 3)]
            }
        );
        // the bottom row first (7 long), then the column through it
        assert_eq!(
            letter('L'),
            &Letter {
                width: 7,
                bricks: vec![(0, 6, 6, 6), (0, 0, 0, 6)]
            }
        );
        // the middle column (4 long) first; the rows then cross it
        assert_eq!(
            letter('!'),
            &Letter {
                width: 3,
                bricks: vec![
                    (1, 0, 1, 3),
                    (0, 0, 2, 0),
                    (0, 1, 2, 1),
                    (0, 2, 2, 2),
                    (0, 5, 2, 5),
                    (0, 6, 2, 6)
                ]
            }
        );
        // every '#' of every letter is covered by some brick
        let rows: Vec<&str> = FONT.lines().map(str::trim).collect();
        for (i, l) in rows.chunks(8).enumerate() {
            let bricks = &letters().letters[i].bricks;
            for (y, r) in l.iter().enumerate() {
                for (x, c) in r.bytes().enumerate() {
                    let (x, y) = (x as i32, y as i32);
                    let covered = bricks
                        .iter()
                        .any(|&(x1, y1, x2, y2)| (x1..=x2).contains(&x) && (y1..=y2).contains(&y));
                    assert_eq!(c == YES, covered, "letter {i} at ({x}, {y})");
                }
            }
        }
    }

    #[test]
    fn layout_centres_and_spaces_letters() {
        // "-" is 5 wide plus 1: starts 3 left of x, 4 up from y
        assert_eq!(layout(b"-", 100, 200), vec![(97, 199, 101, 199)]);
        // "--": 12 wide, so 6 left; the second dash starts 6 further on
        assert_eq!(
            layout(b"--", 100, 200),
            vec![(94, 199, 98, 199), (100, 199, 104, 199)]
        );
        // characters outside ' '..'~' are skipped, in the width too
        assert_eq!(layout(b"\t-\x7f\xe9", 100, 200), layout(b"-", 100, 200));
        assert_eq!(layout(b"", 100, 200), vec![]);
    }
}
