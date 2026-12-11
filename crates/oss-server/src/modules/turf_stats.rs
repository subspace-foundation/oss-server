//! `turf_stats`: each team's stats for past turf dings (ASSS
//! `turf/turf_stats.c`). Attach it to arenas that run `turf_reward`.
//!
//! On each [`TurfPostReward`] the teams are kept, and once `StatsOnDing`
//! dings have been seen the latest ding's table goes to the arena after every
//! ding. `?turfstats` sends the latest to the sender; `?forcestats` to the
//! arena. A table lists the teams that earned points:
//!
//! ```text
//! Freq Plyrs Flags %Flgs  Wghts %Wghts   PerCap   %JP    Pts
//! ---- ----- ----- ----- ------ ------ -------- ----- ------
//! 0001     3     4  40.0     12   37.5      4.0  40.0    120
//! ```
//!
//! Settings, read when attached and when the arena's config changes:
//! `TurfStats:MaxHistory` (default 0, at least 0) and `TurfStats:StatsOnDing`
//! (default 1, at least 1). A changed `MaxHistory` erases the history.
//!
//! This keeps ASSS's bookkeeping exactly, including what it does that its
//! comments don't say:
//!
//! - when the history is full, the stored ding dropped is the newest, not
//!   the oldest (only the newest is ever shown, so this can't be seen);
//! - with `MaxHistory` 0 (the default) the stored count goes to -1 and back
//!   to 0 on each ding, so no table is ever shown and `?turfstats` says the
//!   history isn't available;
//! - `StatsOnDing` 0 counts as 1, and once reached, every later ding shows
//!   its table (the ding count isn't reset).

use std::collections::VecDeque;

use crate::arena::ArenaId;
use crate::commands::Invocation;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

use super::arenaman::{ArenaAction, ArenaActionKind};
use super::chat::{Chat, message};
use super::turf_reward::{TurfPostReward, TurfTeam};

/// An arena's history (ASSS `TurfStats`).
#[derive(Default)]
struct TurfStats {
    max_history: i32,
    stats_on_ding: i32,
    ding_count: i32,
    /// ASSS's `numStats`, which can drift from the list's length.
    num_stats: i32,
    /// The kept dings' teams, the newest first.
    stats: VecDeque<Vec<TurfTeam>>,
}

fn settings(zone: &Zone, arena: ArenaId) -> (i32, i32) {
    zone.arenas.get(arena).map_or((0, 1), |a| {
        (
            a.cfg.get_int("TurfStats", "MaxHistory", 0).max(0),
            a.cfg.get_int("TurfStats", "StatsOnDing", 1).max(1),
        )
    })
}

fn stats(zone: &mut Zone, arena: ArenaId) -> Option<&mut TurfStats> {
    zone.arenas
        .get_mut(arena)
        .and_then(|a| a.ext.get_mut::<TurfStats>())
}

fn clear_history(ts: &mut TurfStats) {
    ts.stats.clear();
    ts.num_stats = 0;
    ts.ding_count = 0;
}

fn conf_changed(zone: &mut Zone, arena: ArenaId) {
    let (max_history, stats_on_ding) = settings(zone, arena);
    if let Some(ts) = stats(zone, arena) {
        ts.stats_on_ding = stats_on_ding;
        if max_history != ts.max_history {
            ts.max_history = max_history;
            clear_history(ts);
        }
    }
}

fn post_reward(zone: &mut Zone, ev: &TurfPostReward) {
    let arena = ev.arena;
    let show = {
        let Some(ts) = stats(zone, arena) else {
            return;
        };
        if ts.num_stats >= ts.max_history {
            ts.stats.pop_front();
            ts.num_stats -= 1;
        }
        ts.stats.push_front(ev.data.teams.clone());
        ts.num_stats += 1;
        ts.ding_count += 1;
        ts.ding_count >= ts.stats_on_ding
    };
    if show {
        let lines = table(zone, arena);
        if let (Some(lines), Some(chat)) = (lines, zone.iface::<dyn Chat>()) {
            for l in lines {
                chat.send_arena_message(zone, arena, &l);
            }
        }
    }
}

/// The latest ding's table, or None if ASSS's count says there's none.
fn table(zone: &Zone, arena: ArenaId) -> Option<Vec<String>> {
    let ts = zone.arenas.get(arena)?.ext.get::<TurfStats>()?;
    if ts.num_stats < 1 {
        return None;
    }
    let teams = ts.stats.front()?;
    let mut out = vec![
        "Freq Plyrs Flags %Flgs  Wghts %Wghts   PerCap   %JP    Pts".to_owned(),
        "---- ----- ----- ----- ------ ------ -------- ----- ------".to_owned(),
    ];
    for t in teams.iter().filter(|t| t.num_points > 0) {
        let rest = format!(
            "{:5} {:5} {:5.1} {:6} {:6.1} {:8.1} {:5.1} {:6}",
            t.num_players,
            t.num_flags,
            t.percent_flags,
            t.num_weights,
            t.percent_weights,
            t.per_capita_weights,
            t.percent,
            t.num_points
        );
        out.push(if t.freq < 100 {
            format!("{:04} {rest}", t.freq)
        } else {
            format!("priv {rest}")
        });
    }
    Some(out)
}

fn not_available(zone: &mut Zone, p: PlayerId) {
    message(zone, p, "History from 0 dings ago is not available.");
}

const TURFSTATS_HELP: &str =
    "Module: turf_stats\nTargets: none\nArgs: none\nGets stats to previous dings.\n";
const FORCESTATS_HELP: &str =
    "Module: turf_stats\nTargets: none\nArgs: none\nDisplays stats to arena for previous dings.\n";

fn attached(zone: &Zone, arena: ArenaId) -> bool {
    zone.arenas
        .get(arena)
        .is_some_and(|a| a.ext.get::<TurfStats>().is_some())
}

fn c_turfstats(zone: &mut Zone, inv: &Invocation<'_>) {
    let Some(arena) = zone.players.get(inv.sender).and_then(|p| p.arena) else {
        return;
    };
    if !attached(zone, arena) {
        return;
    }
    match table(zone, arena) {
        Some(lines) => {
            for l in lines {
                message(zone, inv.sender, &l);
            }
        }
        None => not_available(zone, inv.sender),
    }
}

fn c_forcestats(zone: &mut Zone, inv: &Invocation<'_>) {
    let Some(arena) = zone.players.get(inv.sender).and_then(|p| p.arena) else {
        return;
    };
    if !attached(zone, arena) {
        return;
    }
    match table(zone, arena) {
        Some(lines) => {
            if let Some(chat) = zone.iface::<dyn Chat>() {
                for l in lines {
                    chat.send_arena_message(zone, arena, &l);
                }
            }
        }
        None => not_available(zone, inv.sender),
    }
}

/// The `turf_stats` module (attach to arenas, with `turf_reward`).
pub struct TurfStatsModule;

impl Module for TurfStatsModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.add_command(me, "turfstats", None, Some(TURFSTATS_HELP), c_turfstats);
        zone.add_command(me, "forcestats", None, Some(FORCESTATS_HELP), c_forcestats);
        Ok(())
    }

    fn attach(&self, zone: &mut Zone, me: Owner, arena: ArenaId) -> Result<(), ModuleError> {
        let (max_history, stats_on_ding) = settings(zone, arena);
        if let Some(a) = zone.arenas.get_mut(arena) {
            a.ext.insert(TurfStats {
                max_history,
                stats_on_ding,
                ..Default::default()
            });
        }
        zone.on::<ArenaAction>(me, Scope::Arena(arena), |z, ev| {
            if ev.action == ArenaActionKind::ConfChanged {
                conf_changed(z, ev.arena);
            }
        });
        zone.on::<TurfPostReward>(me, Scope::Arena(arena), post_reward);
        Ok(())
    }

    fn detach(&self, zone: &mut Zone, _me: Owner, arena: ArenaId) {
        if let Some(a) = zone.arenas.get_mut(arena) {
            a.ext.remove::<TurfStats>();
        }
    }
}
