// The ordering of a leaderboard and its shared places ([`placed`]) are
// ported from Match Engine's ladder, which carries this notice:
//
// MIT License
//
// Copyright (c) 2026 Reclamation Labs LLC
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! Leaderboards and ranks: where a player stands in a rating group this
//! season.
//!
//! **Who is ranked:** the players who have finished this season's
//! [`PLACEMENT_MATCHES`] placement matches in the group. **Order:** by
//! displayed rating, decay included, highest first. **Place:** from 1;
//! players with the same displayed rating share a place, and the next
//! place skips as many (1, 2, 2, 4). Within a tie, players are listed by
//! name, case ignored. A player's **rank** is their place, out of everyone
//! ranked in the group.
//!
//! A group's board is worked out from the ratings in memory
//! ([`matcher`](super::matcher)'s book), never from a query to the store, and only when
//! someone asks for it. It is worked out again at the next ask after a
//! rated match or a new season in any group, or once it is
//! [`REFRESH_SECONDS`] old, so decay, which lowers displayed ratings slowly,
//! shows within a minute.
//!
//! Commands, for everyone (no staff capability): `?mm top <group> [page]`
//! lists the board, [`PAGE_LINES`] lines a page; `?mm rating [name]
//! [group]` shows a player's rating, rank and record, or how many
//! placement matches are left. Its text is a name, a name and a group
//! (the last word, when a queue uses it), or a group alone (the asker's
//! own); names may hold spaces, group names can't (a group whose name
//! has a space can't be typed in `?mm top` or `?mm rating`). A ranked player's rating and record are
//! the board's, from the same moment as the rank. Staff
//! (`matchmaking_admin`) also see the mean, uncertainty and matches behind
//! the rating, as of now.

use std::collections::HashMap;

use oss_mm::rating::{self, PLACEMENT_MATCHES};

use super::matcher::{book, rating_groups, unix};
use super::queue::say;
use crate::player::PlayerId;
use crate::zone::Zone;

/// Lines on a page of `?mm top`.
pub const PAGE_LINES: usize = 10;

/// How old a board may be before it is worked out again, for decay.
pub const REFRESH_SECONDS: u64 = 60;

/// A line of a leaderboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// From 1; players with the same rating share it.
    pub place: usize,
    /// The name as the player last played under.
    pub name: String,
    /// The displayed rating, decay included.
    pub rating: u16,
    /// Rated matches won, lost and drawn this season.
    pub wins: u32,
    /// See `wins`.
    pub losses: u32,
    /// See `wins`.
    pub draws: u32,
}

/// A group's board as last worked out.
struct Board {
    /// The book's [`changes`](super::matcher::Book::changes) it was worked out at.
    changes: u64,
    season: String,
    /// When, in Unix seconds.
    at: u64,
    lines: Vec<Line>,
    /// Lower-case name → index in `lines`.
    index: HashMap<String, usize>,
}

/// The boards worked out so far, by lower-case group: a zone resource.
#[derive(Default)]
struct Boards(HashMap<String, Board>);

/// Sorts `lines` and gives them their places: by rating, highest first,
/// then by name, case ignored; equal ratings share a place (1, 2, 2, 4).
fn placed(mut lines: Vec<(String, Line)>) -> Vec<(String, Line)> {
    lines.sort_by(|(a, x), (b, y)| y.rating.cmp(&x.rating).then_with(|| a.cmp(b)));
    for at in 0..lines.len() {
        lines[at].1.place = match at.checked_sub(1).map(|up| &lines[up].1) {
            Some(up) if up.rating == lines[at].1.rating => up.place,
            _ => at + 1,
        };
    }
    lines
}

/// Works out `group`'s board from the ratings in memory.
fn work_out(zone: &mut Zone, group: &str, now: u64) -> Board {
    let b = book(zone);
    let season = b.season(group, now);
    let lines: Vec<(String, Line)> = b
        .rows(group)
        .filter(|r| r.season == season)
        .filter_map(|r| {
            let shown = rating::display(b.decayed(r, now), r.games)?;
            let name = if r.name.is_empty() {
                r.player.clone()
            } else {
                r.name.clone()
            };
            Some((
                r.player.to_ascii_lowercase(),
                Line {
                    place: 0,
                    name,
                    rating: shown,
                    wins: r.wins,
                    losses: r.losses,
                    draws: r.draws,
                },
            ))
        })
        .collect();
    let lines = placed(lines);
    let index = lines
        .iter()
        .enumerate()
        .map(|(i, (k, _))| (k.clone(), i))
        .collect();
    Board {
        changes: b.changes(),
        season,
        at: now,
        lines: lines.into_iter().map(|(_, l)| l).collect(),
        index,
    }
}

/// `group`'s board, worked out again if it is stale.
fn board<'a>(zone: &'a mut Zone, group: &str) -> &'a Board {
    let now = unix(zone);
    let (changes, season) = {
        let b = book(zone);
        (b.changes(), b.season(group, now))
    };
    let key = group.to_ascii_lowercase();
    let fresh = zone
        .res
        .get::<Boards>()
        .and_then(|bs| bs.0.get(&key))
        .is_some_and(|x| {
            x.changes == changes && x.season == season && now < x.at + REFRESH_SECONDS
        });
    if !fresh {
        let made = work_out(zone, group, now);
        zone.res
            .get_or_default::<Boards>()
            .0
            .insert(key.clone(), made);
    }
    &zone.res.get_or_default::<Boards>().0[&key]
}

/// The queue's name for `group`, case ignored, if a queue uses it.
fn known_group(zone: &mut Zone, group: &str) -> Option<String> {
    rating_groups(zone)
        .into_iter()
        .find(|g| g.eq_ignore_ascii_case(group))
}

/// `group`'s leaderboard this season, best first: for tools and the zone
/// link. Empty for a group no queue uses.
pub fn leaderboard(zone: &mut Zone, group: &str) -> Vec<Line> {
    match known_group(zone, group) {
        Some(g) => board(zone, &g).lines.clone(),
        None => Vec::new(),
    }
}

/// `name`'s rank in `group` this season and how many are ranked, `None`
/// while they are placing (or for a group no queue uses).
pub fn rank(zone: &mut Zone, name: &str, group: &str) -> Option<(usize, usize)> {
    let g = known_group(zone, group)?;
    let b = board(zone, &g);
    let i = *b.index.get(&name.to_ascii_lowercase())?;
    Some((b.lines[i].place, b.lines.len()))
}

/// Wins-losses, with draws when there are any: `12-5` or `12-5-2`.
fn record(wins: u32, losses: u32, draws: u32) -> String {
    if draws > 0 {
        format!("{wins}-{losses}-{draws}")
    } else {
        format!("{wins}-{losses}")
    }
}

/// `?mm top <group> [page]`.
pub(crate) fn top(zone: &mut Zone, sender: PlayerId, args: &str) {
    let mut words = args.split_whitespace();
    let Some(asked) = words.next() else {
        let groups = rating_groups(zone);
        let text = if groups.is_empty() {
            "This zone has no rating groups.".to_owned()
        } else {
            format!(
                "Usage: ?mm top <group> [page]. Groups: {}.",
                groups.join(", ")
            )
        };
        say(zone, sender, &text);
        return;
    };
    let page = match words.next().map(str::parse::<usize>) {
        None => 1,
        Some(Ok(p)) if p >= 1 => p,
        Some(_) => {
            say(zone, sender, "Usage: ?mm top <group> [page]");
            return;
        }
    };
    let Some(group) = known_group(zone, asked) else {
        say(
            zone,
            sender,
            &format!("No queue uses the rating group {asked}."),
        );
        return;
    };
    let text: Vec<String> = {
        let b = board(zone, &group);
        let pages = b.lines.len().div_ceil(PAGE_LINES);
        if b.lines.is_empty() {
            vec![format!(
                "Nobody in {group} has finished this season's {PLACEMENT_MATCHES} placement matches yet."
            )]
        } else if page > pages {
            vec![format!(
                "{group} has {pages} page{} of rankings this season.",
                if pages == 1 { "" } else { "s" }
            )]
        } else {
            let mut text = vec![format!(
                "{group}, season {}: page {page} of {pages}, {} ranked.",
                b.season,
                b.lines.len()
            )];
            text.extend(
                b.lines
                    .iter()
                    .skip((page - 1) * PAGE_LINES)
                    .take(PAGE_LINES)
                    .map(|l| {
                        format!(
                            "{:>4}. {} {} ({})",
                            l.place,
                            l.name,
                            l.rating,
                            record(l.wins, l.losses, l.draws)
                        )
                    }),
            );
            text
        }
    };
    for t in text {
        say(zone, sender, &t);
    }
}

/// `?mm rating [name] [group]`: everyone sees rating, rank and record;
/// `staff` also sees the mean, uncertainty and matches.
pub(crate) fn rating(zone: &mut Zone, sender: PlayerId, args: &str, staff: bool) {
    let (name, group) = who_and_group(zone, sender, args);
    let groups = match group {
        Some(g) => vec![g],
        None => rating_groups(zone),
    };
    if groups.is_empty() {
        say(zone, sender, "This zone has no rating groups.");
        return;
    }
    let now = unix(zone);
    let key = name.to_ascii_lowercase();
    let mut lines = Vec::new();
    for g in &groups {
        // the rank, rating and record from one board
        let ranked = {
            let b = board(zone, g);
            b.index
                .get(&key)
                .map(|&i| (b.lines[i].clone(), b.lines.len()))
        };
        let b = book(zone);
        let row = b.current(&key, g, now);
        let r = b.decayed(&row, now);
        let shown = match ranked {
            Some((l, of)) => format!(
                "rating {}, rank {} of {of}, {}",
                l.rating,
                l.place,
                record(l.wins, l.losses, l.draws)
            ),
            None => {
                let left = PLACEMENT_MATCHES.saturating_sub(row.games);
                format!(
                    "placement, {} of {PLACEMENT_MATCHES} played; not ranked until {left} more",
                    row.games
                )
            }
        };
        let mut line = format!("{name} in {g} (season {}): {shown}", row.season);
        if staff {
            line.push_str(&format!(
                "; mu {:.2}, sigma {:.2}, {} game(s)",
                r.mu, r.sigma, row.games
            ));
        }
        lines.push(line);
    }
    for l in lines {
        say(zone, sender, &l);
    }
}

/// Reads `?mm rating`'s text: empty, the asker in every group; a group a
/// queue uses alone, the asker there; a name then such a group; else all
/// of it is a name (names may hold spaces).
fn who_and_group(zone: &mut Zone, sender: PlayerId, args: &str) -> (String, Option<String>) {
    let text = args.trim();
    let me = |zone: &Zone| {
        zone.players
            .get(sender)
            .map(|p| p.name.clone())
            .unwrap_or_default()
    };
    if text.is_empty() {
        return (me(zone), None);
    }
    if let Some(g) = known_group(zone, text) {
        return (me(zone), Some(g));
    }
    if let Some((name, last)) = text.rsplit_once(char::is_whitespace)
        && let Some(g) = known_group(zone, last)
    {
        return (name.trim_end().to_owned(), Some(g));
    }
    (text.to_owned(), None)
}

/// Forgets every board worked out: when the module unloads.
pub(crate) fn uninstall(zone: &mut Zone) {
    zone.res.remove::<Boards>();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(name: &str, rating: u16) -> (String, Line) {
        (
            name.to_ascii_lowercase(),
            Line {
                place: 0,
                name: name.to_owned(),
                rating,
                wins: 0,
                losses: 0,
                draws: 0,
            },
        )
    }

    #[test]
    fn equal_ratings_share_a_place_and_are_listed_by_name() {
        let got: Vec<(usize, String)> = placed(vec![
            line("moth", 480),
            line("Zed", 520),
            line("ace", 520),
            line("Bolt", 520),
            line("kite", 610),
        ])
        .into_iter()
        .map(|(_, l)| (l.place, l.name))
        .collect();
        let want = [
            (1, "kite"),
            (2, "ace"),
            (2, "Bolt"),
            (2, "Zed"),
            (5, "moth"),
        ];
        assert_eq!(got, want.map(|(p, n)| (p, n.to_owned())).to_vec());
    }

    #[test]
    fn nobody_ranked_is_an_empty_board() {
        assert!(placed(Vec::new()).is_empty());
    }
}
