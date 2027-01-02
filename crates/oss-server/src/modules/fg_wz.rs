//! `fg_wz`: the warzone flag game (attach to arenas; ASSS `fg_wz.py`).
//!
//! `Flag:FlagCount` flags (a number or a `min-max` range, picked per game)
//! spawn around `Flag:SpawnX/SpawnY` within `Flag:SpawnRadius`. Players carry
//! them (`Flag:CarryFlags`); dropped flags land near the carrier (or in the
//! center) and are owned by the carrier's team or neutral depending on how
//! they were dropped (`Drop*`, `Neut*`, `TK*`, `Safe*` settings). When every
//! flag on the map belongs to one team for `Flag:WinDelay` ticks, that team
//! wins: [`WarzoneWin`] handlers add points (1000 if none do) and the game
//! resets.
//!
//! Flags another module holds ([`flagcore::hold_flag`], a quest's flags) are
//! not the game's: they are not counted toward a win, their landing does not
//! restart the win countdown, they are never respawned, and they do not count
//! toward `Flag:CarryFlags`.

use std::cell::Cell;
use std::sync::Arc;

use crate::arena::ArenaId;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::prng::Prng;
use crate::registry::{Event, Owner, Scope};
use crate::timers::TimerId;
use crate::zone::Zone;

use super::flagcore::{
    self, CARRY_ALL, Cleanup, FlagGame, FlagInfo, FlagOnMap, FlagState, MAX_FLAGS,
};

/// ASSS `CB_WARZONEWIN`: a team won; handlers add to `points`.
#[derive(Debug)]
pub struct WarzoneWin {
    /// Arena.
    pub arena: ArenaId,
    /// Winning frequency.
    pub freq: i16,
    /// Points to award.
    pub points: Cell<i32>,
}

impl Event for WarzoneWin {
    fn arena(&self) -> Option<ArenaId> {
        Some(self.arena)
    }
}

#[derive(Clone)]
pub struct Settings {
    /// `Flag:SpawnX`.
    pub spawn_x: i32,
    /// Parsed from `[Flag]`.
    pub spawn_y: i32,
    /// Parsed from `[Flag]`.
    pub spawn_r: i32,
    /// Parsed from `[Flag]`.
    pub drop_r: i32,
    /// Parsed from `[Flag]`.
    pub friendly_transfer: bool,
    /// Parsed from `[Flag]`.
    pub carry_flags: i32,
    /// Parsed from `[Flag]`.
    pub drop_owned: bool,
    /// Parsed from `[Flag]`.
    pub drop_center: bool,
    /// Parsed from `[Flag]`.
    pub neut_owned: bool,
    /// Parsed from `[Flag]`.
    pub neut_center: bool,
    /// Parsed from `[Flag]`.
    pub tk_owned: bool,
    /// Parsed from `[Flag]`.
    pub tk_center: bool,
    /// Parsed from `[Flag]`.
    pub safe_owned: bool,
    /// Parsed from `[Flag]`.
    pub safe_center: bool,
    /// Parsed from `[Flag]`.
    pub win_delay: u64,
    /// Parsed from `[Flag]`.
    pub min: usize,
    /// Parsed from `[Flag]`.
    pub max: usize,
}

impl Settings {
    fn load(cfg: &crate::config::ConfigFile) -> Self {
        let b = |k: &str, d: i32| cfg.get_int("Flag", k, d) != 0;
        let count = cfg.get("Flag", "FlagCount").unwrap_or("0");
        let (min, max) = match count.split_once('-') {
            Some((a, b)) => (a.trim().parse().unwrap_or(0), b.trim().parse().unwrap_or(0)),
            None => {
                let n = count.trim().parse().unwrap_or(0);
                (n, n)
            }
        };
        let max: usize = max.min(MAX_FLAGS);
        Self {
            spawn_x: cfg.get_int("Flag", "SpawnX", 512),
            spawn_y: cfg.get_int("Flag", "SpawnY", 512),
            spawn_r: cfg.get_int("Flag", "SpawnRadius", 50),
            drop_r: cfg.get_int("Flag", "DropRadius", 2),
            friendly_transfer: b("FriendlyTransfer", 1),
            // the client settings send it in one byte: read the same low
            // 8 bits, so server and client agree, and flagcore's i16 sums
            // stay in range
            carry_flags: cfg.get_int("Flag", "CarryFlags", CARRY_ALL) & 0xFF,
            drop_owned: b("DropOwned", 1),
            drop_center: b("DropCenter", 0),
            neut_owned: b("NeutOwned", 0),
            neut_center: b("NeutCenter", 0),
            tk_owned: b("TKOwned", 1),
            tk_center: b("TKCenter", 0),
            safe_owned: b("SafeOwned", 1),
            safe_center: b("SafeCenter", 0),
            win_delay: u64::try_from(cfg.get_int("Flag", "WinDelay", 200)).unwrap_or(200),
            min: min.min(max),
            max,
        }
    }
}

struct Wz {
    sets: Settings,
    current: usize,
    neuts: Vec<usize>,
    win_timer: Option<TimerId>,
}

/// The arena's parsed `[Flag]` settings.
pub fn settings(zone: &Zone, a: ArenaId) -> Option<Settings> {
    zone.arenas.get(a)?.ext.get::<Wz>().map(|w| w.sets.clone())
}

/// How many flags the game is currently trying to keep out.
pub fn current(zone: &Zone, a: ArenaId) -> usize {
    zone.arenas
        .get(a)
        .and_then(|x| x.ext.get::<Wz>())
        .map_or(0, |w| w.current)
}

/// Sets that count, standing in for whatever the spawn timer had done.
pub fn set_current(zone: &mut Zone, a: ArenaId, n: usize) {
    if let Some(w) = wz(zone, a) {
        w.current = n;
    }
}

/// Flags neuted and waiting to respawn where they were lost.
pub fn neuts(zone: &Zone, a: ArenaId) -> Vec<usize> {
    zone.arenas
        .get(a)
        .and_then(|x| x.ext.get::<Wz>())
        .map(|w| w.neuts.clone())
        .unwrap_or_default()
}

/// Runs the spawn timer now (ASSS `fg_wz.py`'s own timer).
pub fn run_spawn_timer(zone: &mut Zone, a: ArenaId) {
    spawn_timer(zone, a);
}

/// Runs the win check now.
pub fn run_check_win(zone: &mut Zone, a: ArenaId) {
    check_win(zone, a);
}

fn wz(zone: &mut Zone, a: ArenaId) -> Option<&mut Wz> {
    zone.arenas.get_mut(a)?.ext.get_mut::<Wz>()
}

/// Whether a player holding `held` flags may pick up another, under
/// `Flag:CarryFlags` `carry`. Compared as i32, as ASSS does: the setting may
/// be any i32.
fn can_carry_another(carry: i32, held: usize) -> bool {
    let can_carry = if carry == CARRY_ALL {
        MAX_FLAGS as i32
    } else {
        carry.saturating_sub(1)
    };
    i32::try_from(held).unwrap_or(i32::MAX) < can_carry
}

/// Reflects `v` back into `lo..=hi` (ASSS `wrap`), in `i64`: `Flag:SpawnX`,
/// `SpawnY` and the radii may be any i32.
fn wrap(v: i32, lo: i32, hi: i32) -> i32 {
    let (mut v, lo, hi) = (i64::from(v), i64::from(lo), i64::from(hi));
    for _ in 0..8 {
        if v < lo {
            v = 2 * lo - v;
        } else if v > hi {
            v = 2 * hi - v;
        } else {
            return v as i32;
        }
    }
    v.clamp(lo, hi) as i32
}

fn circular_random(rng: &mut Prng, cx: i32, cy: i32, radius: i32) -> (i32, i32) {
    let uniform = |rng: &mut Prng| f64::from(rng.next_u32()) / 4_294_967_296.0;
    let r = uniform(rng) * f64::from(radius);
    let theta = uniform(rng) * std::f64::consts::TAU;
    let x = (f64::from(cx) + 0.5 + r * theta.cos()) as i32;
    let y = (f64::from(cy) + 0.5 + r * theta.sin()) as i32;
    (wrap(x, 0, 1023), wrap(y, 0, 1023))
}

/// Places flag `fid` near `(cx, cy)`, avoiding walls and other flags, falling
/// back to the spawn center (ASSS `spawn_flag`). A drop near a carrier
/// (`near_carrier`) also takes only a tile the carrier's ship can reach from
/// `(cx, cy)` ([`flagcore::reachable_tiles`]), so it never lands beyond a
/// wall; ASSS has no such check, and with no wall in the way the draws are
/// ASSS's.
#[allow(clippy::too_many_arguments)]
fn spawn_flag(
    zone: &mut Zone,
    a: ArenaId,
    fid: usize,
    cx: i32,
    cy: i32,
    r: i32,
    freq: i16,
    fallback: bool,
    near_carrier: bool,
) {
    let current = wz(zone, a).map_or(0, |w| w.current);
    let map = super::mapdata::arena_map(zone, a).cloned();
    // every try draws within r + 29 of the centre (plus a tile for the
    // empty-tile search)
    let reach: Option<std::collections::HashSet<(i32, i32)>> = near_carrier
        .then(|| flagcore::reachable_tiles(zone, a, (cx, cy), r.saturating_add(31)).collect());
    let mut placed = None;
    for tries in 0..30 {
        let mut rng = std::mem::take(zone.res.get_or_default::<Prng>());
        let (mut x, mut y) = circular_random(&mut rng, cx, cy, r.saturating_add(tries));
        *zone.res.get_or_default::<Prng>() = rng;
        if let Some(m) = &map {
            (x, y) = m.find_empty_tile_near(x, y);
        }
        let clash = (0..current).any(|j| {
            j != fid
                && flagcore::get_flag(zone, a, j).is_some_and(|f| {
                    f.state == FlagState::OnMap && i32::from(f.x) == x && i32::from(f.y) == y
                })
        });
        // a region with a NOFLAGS chunk refuses flags as firmly as another
        // flag already standing there does
        let no_flags = map.as_ref().is_some_and(|m| {
            m.regions_at(x, y)
                .any(|i| m.regions.get(i).is_some_and(|r| r.no_flag_drops))
        });
        let beyond = reach.as_ref().is_some_and(|s| !s.contains(&(x, y)));
        if !clash && !no_flags && !beyond {
            placed = Some((x, y));
            break;
        }
    }
    match placed {
        Some((x, y)) => {
            flagcore::set_flag(zone, a, fid, FlagInfo::on_map(x as i16, y as i16, freq))
        }
        None if fallback => {
            tracing::warn!(target: "fg_wz", arena = a.0, cx, cy, r, "failed to place a flag, falling back to center");
            if let Some(s) = wz(zone, a).map(|w| w.sets.clone()) {
                spawn_flag(
                    zone, a, fid, s.spawn_x, s.spawn_y, s.spawn_r, freq, false, false,
                );
            }
        }
        None => {
            tracing::error!(target: "fg_wz", arena = a.0, "failed to place a flag, fallback disabled")
        }
    }
}

fn neut_flag(zone: &mut Zone, a: ArenaId, fid: usize, x: i32, y: i32, freq: i16) {
    if let Some(w) = wz(zone, a) {
        w.neuts.push(fid);
    }
    flagcore::set_flag(
        zone,
        a,
        fid,
        FlagInfo {
            state: FlagState::None,
            carrier: None,
            x: x as i16,
            y: y as i16,
            freq,
        },
    );
}

fn spawn_timer(zone: &mut Zone, a: ArenaId) -> bool {
    let Some(w) = wz(zone, a) else { return false };
    if w.current < w.sets.min {
        let (lo, hi) = (w.sets.min, w.sets.max);
        let n = lo
            + zone
                .res
                .get_or_default::<Prng>()
                .below((hi - lo + 1) as u32) as usize;
        if let Some(w) = wz(zone, a) {
            w.current = n;
        }
    }
    let Some(w) = wz(zone, a) else { return false };
    let (current, sets) = (w.current, w.sets.clone());
    for fid in 0..current {
        let Some(f) = flagcore::get_flag(zone, a, fid) else {
            continue;
        };
        if f.state != FlagState::None || flagcore::is_held(zone, a, fid) {
            continue;
        }
        let was_neut = wz(zone, a).is_some_and(|w| {
            let i = w.neuts.iter().position(|&n| n == fid);
            if let Some(i) = i {
                w.neuts.remove(i);
            }
            i.is_some()
        });
        if was_neut {
            let r = if sets.neut_center {
                sets.spawn_r
            } else {
                sets.drop_r
            };
            spawn_flag(
                zone,
                a,
                fid,
                i32::from(f.x),
                i32::from(f.y),
                r,
                f.freq,
                true,
                !sets.neut_center,
            );
        } else {
            spawn_flag(
                zone,
                a,
                fid,
                sets.spawn_x,
                sets.spawn_y,
                sets.spawn_r,
                -1,
                true,
                false,
            );
        }
    }
    true
}

fn check_win(zone: &mut Zone, a: ArenaId) {
    let Some(current) = wz(zone, a).map(|w| w.current) else {
        return;
    };
    let mut owned = 0;
    let mut win_freq = -1i16;
    // the game's own flags: a slot another module holds is not one
    let mut needed = 0;
    for fid in 0..current {
        if flagcore::is_held(zone, a, fid) {
            continue;
        }
        needed += 1;
        let Some(f) = flagcore::get_flag(zone, a, fid) else {
            continue;
        };
        if f.state == FlagState::OnMap {
            if f.freq == win_freq {
                owned += 1;
            } else {
                win_freq = f.freq;
                owned = 1;
            }
        }
    }
    if needed > 0 && owned == needed && win_freq != -1 {
        let ev = WarzoneWin {
            arena: a,
            freq: win_freq,
            points: Cell::new(0),
        };
        zone.fire(&ev);
        let points = match ev.points.get() {
            0 => 1000,
            p => p,
        };
        flagcore::flag_reset(zone, a, win_freq, points);
        if let Some(w) = wz(zone, a) {
            w.current = 0;
        }
    }
}

/// The warzone game.
pub struct Warzone {
    me: Owner,
}

impl FlagGame for Warzone {
    fn init(&self, zone: &mut Zone, arena: ArenaId) {
        let Some(cfg) = zone.arenas.get(arena).map(|a| a.cfg.clone()) else {
            return;
        };
        let sets = Settings::load(&cfg);
        if sets.carry_flags < CARRY_ALL {
            tracing::error!(target: "fg_wz", arena = arena.0, "invalid Flag:CarryFlags for warzone-style game");
            return;
        }
        flagcore::set_carry_mode(zone, arena, sets.carry_flags);
        flagcore::reserve_flags(zone, arena, sets.max);
        let me = self.me;
        if let Some(a) = zone.arenas.get_mut(arena) {
            a.ext.insert(Wz {
                sets,
                current: 0,
                neuts: Vec::new(),
                win_timer: None,
            });
        }
        zone.set_timer(me, 500, 500, move |z| spawn_timer(z, arena));
    }

    fn flag_touch(&self, zone: &mut Zone, arena: ArenaId, player: PlayerId, fid: usize) {
        let Some(carry) = wz(zone, arena).map(|w| w.sets.carry_flags) else {
            return;
        };
        // the game's flags only: not those another module holds
        let held = flagcore::count_player_flags(zone, arena, player);
        if !can_carry_another(carry, held) {
            tracing::warn!(target: "fg_wz", pid = player.0, "tried to pick up too many flags");
            return;
        }
        flagcore::set_flag(zone, arena, fid, FlagInfo::carried(player));
    }

    fn cleanup(
        &self,
        zone: &mut Zone,
        arena: ArenaId,
        fid: usize,
        reason: Cleanup,
        carrier: PlayerId,
        freq: i16,
    ) {
        let Some(s) = wz(zone, arena).map(|w| w.sets.clone()) else {
            return;
        };
        let (px, py) = zone
            .players
            .get(carrier)
            .map_or((s.spawn_x, s.spawn_y), |p| {
                (i32::from(p.pos.x) >> 4, i32::from(p.pos.y) >> 4)
            });
        // the centre and radius, and whether that is near the carrier
        let at = |center: bool| {
            if center {
                (s.spawn_x, s.spawn_y, s.spawn_r, false)
            } else {
                (px, py, s.drop_r, true)
            }
        };
        let owner = |owned: bool| if owned { freq } else { -1 };
        match reason {
            Cleanup::Dropped | Cleanup::KillCantCarry | Cleanup::KillFake => {
                let (x, y, r, near) = at(s.drop_center);
                spawn_flag(zone, arena, fid, x, y, r, owner(s.drop_owned), true, near);
            }
            Cleanup::InSafe => {
                let (x, y, r, near) = at(s.safe_center);
                spawn_flag(zone, arena, fid, x, y, r, owner(s.safe_owned), true, near);
            }
            Cleanup::KillTk => {
                if !s.friendly_transfer {
                    let (x, y, r, near) = at(s.tk_center);
                    spawn_flag(zone, arena, fid, x, y, r, owner(s.tk_owned), true, near);
                }
            }
            Cleanup::ShipChange | Cleanup::FreqChange | Cleanup::LeftArena | Cleanup::Other => {
                let (x, y, _, _) = at(s.neut_center);
                neut_flag(zone, arena, fid, x, y, owner(s.neut_owned));
            }
            Cleanup::KillNormal => {}
        }
    }
}

/// The `fg_wz` module (attach to arenas).
pub struct FgWzModule;

impl Module for FgWzModule {
    fn load(&self, _zone: &mut Zone, _me: Owner) -> Result<(), ModuleError> {
        Ok(())
    }

    fn attach(&self, zone: &mut Zone, me: Owner, arena: ArenaId) -> Result<(), ModuleError> {
        zone.reg
            .provide::<dyn FlagGame>(me, Scope::Arena(arena), Arc::new(Warzone { me }));
        zone.on::<FlagOnMap>(me, Scope::Arena(arena), move |z, ev| {
            // any of the game's flags landing restarts the win countdown; a
            // flag another module holds is not one
            if flagcore::is_held(z, ev.arena, ev.fid) {
                return;
            }
            let Some(delay) = wz(z, ev.arena).map(|w| w.sets.win_delay) else {
                return;
            };
            if let Some(old) = wz(z, ev.arena).and_then(|w| w.win_timer.take()) {
                z.timers.cancel(old);
            }
            let a = ev.arena;
            let t = z.set_timer(me, delay, 0, move |z| {
                if let Some(w) = wz(z, a) {
                    w.win_timer = None;
                }
                check_win(z, a);
                false
            });
            if let Some(w) = wz(z, ev.arena) {
                w.win_timer = Some(t);
            }
        });
        Ok(())
    }

    fn detach(&self, zone: &mut Zone, me: Owner, arena: ArenaId) {
        let _ = me;
        if let Some(a) = zone.arenas.get_mut(arena) {
            a.ext.remove::<Wz>();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_reflects() {
        assert_eq!(wrap(-3, 0, 1023), 3);
        assert_eq!(wrap(1030, 0, 1023), 1016);
        assert_eq!(wrap(500, 0, 1023), 500);
    }

    #[test]
    fn flag_count_ranges() {
        let s = Settings::load(&crate::config::ConfigFile::from_text(
            "[Flag]\nFlagCount = 3-7\n",
        ));
        assert_eq!((s.min, s.max), (3, 7));
        let s = Settings::load(&crate::config::ConfigFile::from_text(
            "[Flag]\nFlagCount = 999\n",
        ));
        assert_eq!((s.min, s.max), (255, 255));
    }

    #[test]
    fn extreme_spawn_points_reflect_without_overflow() {
        assert_eq!(wrap(i32::MIN, 0, 1023), 0);
        assert_eq!(wrap(i32::MAX, 0, 1023), 1023);
        let mut rng = Prng::new(1);
        for (cx, r) in [
            (i32::MIN, 50),
            (i32::MAX, 50),
            (512, i32::MAX),
            (512, i32::MIN),
        ] {
            let (x, y) = circular_random(&mut rng, cx, 512, r);
            assert!((0..1024).contains(&x) && (0..1024).contains(&y), "{cx} {r}");
        }
    }

    /// `Settings` from an arena configuration holding `flag`, a `[Flag]`
    /// section's lines.
    fn settings(flag: &str) -> Settings {
        Settings::load(&crate::config::ConfigFile::from_text(&format!(
            "[Flag]\n{flag}\n"
        )))
    }

    #[test]
    fn extreme_flag_spawn_settings_draw_on_the_map() {
        let mut rng = Prng::new(1);
        for v in ["-2147483648", "2147483647"] {
            let s = settings(&format!(
                "SpawnX = {v}\nSpawnY = {v}\nSpawnRadius = {v}\nDropRadius = {v}"
            ));
            for r in [s.spawn_r, s.drop_r, s.spawn_r.saturating_add(29)] {
                let (x, y) = circular_random(&mut rng, s.spawn_x, s.spawn_y, r);
                assert!((0..1024).contains(&x) && (0..1024).contains(&y), "{v}");
            }
        }
    }

    #[test]
    fn carry_flags_are_read_as_the_client_gets_them() {
        let carry = |v: &str| settings(&format!("CarryFlags = {v}")).carry_flags;
        assert_eq!(carry("3"), 3);
        assert_eq!(carry("255"), 255);
        assert_eq!(carry("256"), 0);
        assert_eq!(carry("65536"), 0);
        assert_eq!(carry("65539"), 3);
        assert_eq!(carry("2147483647"), 255);
        assert_eq!(carry("-1"), 255);
        assert_eq!(settings("").carry_flags, CARRY_ALL);
    }

    #[test]
    fn a_huge_carry_limit_lets_a_player_carry() {
        assert!(can_carry_another(255, 0));
        assert!(can_carry_another(i32::MAX, 5));
        assert!(can_carry_another(3, 1) && !can_carry_another(3, 2));
        // 1 is CARRY_ALL: any number, up to every flag there can be
        assert!(
            can_carry_another(CARRY_ALL, MAX_FLAGS - 1) && !can_carry_another(CARRY_ALL, MAX_FLAGS)
        );
    }
}
