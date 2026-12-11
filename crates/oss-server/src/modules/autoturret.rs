//! `autoturret`: `?dropturret`, fake players that fire bombs at the nearest
//! ship (ASSS `funky/autoturret.c`).
//!
//! A turret is a fake player named `<autoturret>` in a Warbird, dropped where
//! the sender is. It lives 15 seconds, sends a position every 15 ticks and
//! fires a bomb every 150, each aimed with ASSS's fire-control algorithm at
//! the nearest player in a ship, leading the target by its speed relative to
//! the turret and the ship's `BombSpeed`. At most 15 turrets exist at once.
//! `?resetturrets` ends them all.
//!
//! Deliberate differences from ASSS:
//!
//! - a turret aims only at players in its own arena (ASSS looks at every
//!   player in the zone, whatever arena they are in);
//! - unloading the module ends its turrets (ASSS forgets them, leaving the
//!   fake players behind);
//! - a `BombSpeed` of 0 is taken as 1 (ASSS divides by it).

use oss_proto::position::{C2SPosition, ExtraPositionData, weapon_type};

use crate::clientset::names::SHIP_NAMES;
use crate::commands::Invocation;
use crate::module::{Module, ModuleError};
use crate::player::{ClientKind, PlayerId, Ship};
use crate::registry::Owner;
use crate::time::Ticks;
use crate::zone::Zone;

use super::fake::Fake;

/// The most turrets at once (ASSS `MAXTURRETS`).
pub const MAX_TURRETS: usize = 15;
/// How long a turret lives, in ticks.
const LIFETIME: u64 = 1500;
/// Ticks between bombs.
const INTERVAL: u64 = 150;
/// Ticks between positions.
const SEND_EVERY: u64 = 15;

struct Turret {
    p: PlayerId,
    interval: u64,
    weapon: u8,
    end: Ticks,
    to_fire: Ticks,
    to_send: Ticks,
    pos: C2SPosition,
}

#[derive(Default)]
struct Turrets(Vec<Turret>);

/// The number of turrets now.
pub fn count(zone: &Zone) -> usize {
    zone.res.get::<Turrets>().map_or(0, |t| t.0.len())
}

/// ASSS's `strtol(params, &next, 0)`: a leading integer in decimal, `0x` hex
/// or `0` octal, after any spaces; None if there's no number.
fn strtol(s: &str) -> Option<i64> {
    let s = s.trim_start();
    let (neg, s) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let (radix, digits) = if (s.starts_with("0x") || s.starts_with("0X"))
        && s[2..].starts_with(|c: char| c.is_ascii_hexdigit())
    {
        (16, &s[2..])
    } else if s.starts_with('0') {
        (8, s)
    } else {
        (10, s)
    };
    let end = digits
        .find(|c: char| !c.is_digit(radix))
        .unwrap_or(digits.len());
    if end == 0 {
        return None;
    }
    let v = digits[..end].chars().fold(0i64, |v, c| {
        v.saturating_mul(i64::from(radix))
            .saturating_add(i64::from(c.to_digit(radix).unwrap_or(0)))
    });
    Some(if neg { -v } else { v })
}

const DROPTURRET_HELP: &str = "Module: autoturret\nTargets: none\nArgs: [<freq>]\nDrops a turret right where your ship is. The turret will fire 10 level 1\nbombs, 1.5 seconds apart, and then disappear.\n";

fn c_dropturret(zone: &mut Zone, inv: &Invocation<'_>) {
    let Some(p) = zone.players.get(inv.sender) else {
        return;
    };
    let Some(arena) = p.arena else {
        return;
    };
    let (src, own_freq) = (p.pos, p.freq);
    let freq = match strtol(inv.params) {
        Some(f) if (0..=9999).contains(&f) => f as u16,
        _ => own_freq,
    };
    if count(zone) >= MAX_TURRETS {
        return;
    }
    let Some(t) = super::fake::create(zone, "<autoturret>", arena, Ship(0), freq) else {
        return;
    };
    let now = zone.now();
    let mut pos = C2SPosition {
        rotation: src.rotation as i8,
        x: src.x,
        y: src.y,
        energy: 1000,
        extra: Some(ExtraPositionData {
            energy: 1000,
            ..Default::default()
        }),
        ..Default::default()
    };
    pos.weapon.set_kind(weapon_type::NONE);
    zone.res.get_or_default::<Turrets>().0.push(Turret {
        p: t,
        interval: INTERVAL,
        weapon: weapon_type::PROX_BOMB,
        end: Ticks(now.0 + LIFETIME),
        to_fire: now,
        to_send: now,
        pos,
    });
}

fn c_resetturrets(zone: &mut Zone, _inv: &Invocation<'_>) {
    let now = zone.now();
    if let Some(ts) = zone.res.get_mut::<Turrets>() {
        for t in &mut ts.0 {
            t.end = now - 10;
        }
    }
}

/// ASSS's `lhypot`: a quick integer square root of dx² + dy², done in C
/// `long`s.
fn lhypot(dx: i64, dy: i64) -> i64 {
    let dd = dx.wrapping_mul(dx).wrapping_add(dy.wrapping_mul(dy)) as u64;
    let (dx, dy) = (dx.wrapping_abs(), dy.wrapping_abs());
    let mut r = if dx > dy {
        dx.wrapping_add(dy >> 1)
    } else {
        dy.wrapping_add(dx >> 1)
    } as u64;
    if r == 0 {
        return 0;
    }
    for _ in 0..3 {
        r = (dd / r).wrapping_add(r) >> 1;
        if r == 0 {
            return 0;
        }
    }
    r as i64
}

/// ASSS's `fileAngle`: the ship rotation (0..40, 0 = up) of direction
/// (x, y).
fn file_angle(x: i32, y: i32) -> u8 {
    let pi = f64::from(std::f32::consts::PI);
    let angle = f64::from(y).atan2(f64::from(x)) + pi;
    ((angle * 40.0 / (2.0 * pi) + 30.0) as u8) % 40
}

/// ASSS's `fireControl`: the rotation to fire at a target at (x1, y1),
/// moving at (vx, vy) relative to a turret at (x, y), with bombs of speed
/// `vp`.
fn fire_control(x: i32, y: i32, x1: i32, y1: i32, vx: i32, vy: i32, vp: i32) -> u8 {
    let (x, y, x1, y1) = (
        x.wrapping_abs(),
        y.wrapping_abs(),
        x1.wrapping_abs(),
        y1.wrapping_abs(),
    );
    let vp = if vp == 0 { 1 } else { vp };
    let mut t: i32 = 0;
    let (mut a, mut b);
    let mut iteration = 0;
    loop {
        a = x1.wrapping_add(vx.wrapping_mul(t));
        b = y1.wrapping_add(vy.wrapping_mul(t));
        let guess = (lhypot(i64::from(a.wrapping_sub(x)), i64::from(b.wrapping_sub(y)))
            / i64::from(vp)) as i32;
        let err = guess.wrapping_sub(t).wrapping_abs();
        t = guess;
        iteration += 1;
        if iteration == 100 || err <= 100 {
            break;
        }
    }
    file_angle(a.wrapping_sub(x), b.wrapping_sub(y))
}

/// ASSS's `findTurretTarget`: the nearest player in a ship, within 16384
/// pixels, who isn't fake -- in the turret's own arena.
fn find_target(zone: &Zone, t: &Turret) -> Option<PlayerId> {
    let arena = zone.players.get(t.p)?.arena?;
    let (x, y) = (i64::from(t.pos.x).abs(), i64::from(t.pos.y).abs());
    let mut best = None;
    let mut bd = 1024 * 16;
    for i in zone.players.iter() {
        if i.kind == ClientKind::Fake || i.arena != Some(arena) {
            continue;
        }
        let (x1, y1) = (i64::from(i.pos.x).abs(), i64::from(i.pos.y).abs());
        let dist = lhypot(x - x1, y - y1);
        if dist < bd && i.ship.0 < 8 {
            best = Some(i.id);
            bd = dist;
        }
    }
    best
}

/// The rotation turret `t` aims at its target with, or 0 with none.
fn aim(zone: &Zone, t: &Turret) -> i8 {
    let Some(target) = find_target(zone, t) else {
        return 0;
    };
    let (Some(me), Some(bp)) = (zone.players.get(t.p), zone.players.get(target)) else {
        return 0;
    };
    let speed = me
        .arena
        .and_then(|a| zone.arenas.get(a))
        .zip(SHIP_NAMES.get(usize::from(me.ship.0)))
        .map_or(10, |(a, ship)| a.cfg.get_int(ship, "BombSpeed", 10));
    fire_control(
        i32::from(me.pos.x),
        i32::from(me.pos.y),
        i32::from(bp.pos.x),
        i32::from(bp.pos.y),
        i32::from(bp.pos.xspeed) - i32::from(me.pos.xspeed),
        i32::from(bp.pos.yspeed) - i32::from(me.pos.yspeed),
        speed,
    ) as i8
}

/// ASSS's main-loop function: ends turrets whose time is up and sends the
/// others' positions and bombs.
fn tick(zone: &mut Zone) {
    let Some(mut ts) = zone.res.remove::<Turrets>() else {
        return;
    };
    let mut keep = Vec::with_capacity(ts.0.len());
    for mut t in ts.0.drain(..) {
        let now = zone.now();
        let (alive, in_arena) = zone
            .players
            .get(t.p)
            .filter(|p| p.kind == ClientKind::Fake)
            .map_or((false, false), |p| (true, p.arena.is_some()));
        if !alive {
            // ?killfake was used
            continue;
        }
        if now > t.end || !in_arena {
            super::fake::end(zone, t.p);
            continue;
        }
        let fire = now > t.to_fire;
        if fire || now > t.to_send {
            if fire {
                t.to_fire = Ticks(now.0 + t.interval);
            }
            t.to_send = Ticks(now.0 + SEND_EVERY);
            let left = t.end.0.saturating_sub(now.0) / 100;
            t.pos.bounty = left as u16;
            t.pos.time = now.wire();
            t.pos
                .weapon
                .set_kind(if fire { t.weapon } else { weapon_type::NONE });
            t.pos.energy = left as i16;
            if let Some(e) = &mut t.pos.extra {
                e.energy = left as u16;
            }
            t.pos.rotation = aim(zone, &t);
            super::game::fake_position(zone, t.p, &t.pos);
        }
        keep.push(t);
    }
    // turrets dropped while this ran (by a handler) go after these
    if let Some(added) = zone.res.remove::<Turrets>() {
        keep.extend(added.0);
    }
    ts.0 = keep;
    zone.res.insert(ts);
}

/// The `autoturret` module.
pub struct AutoTurretModule;

impl Module for AutoTurretModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        if zone.iface::<dyn Fake>().is_none() {
            return Err(ModuleError::Missing {
                module: "autoturret".into(),
                needs: "fake".into(),
            });
        }
        zone.res.insert(Turrets::default());
        zone.set_timer(me, 1, 1, |z| {
            tick(z);
            true
        });
        zone.add_command(me, "dropturret", None, Some(DROPTURRET_HELP), c_dropturret);
        zone.add_command(me, "resetturrets", None, None, c_resetturrets);
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        if let Some(ts) = zone.res.remove::<Turrets>() {
            for t in ts.0 {
                super::fake::end(zone, t.p);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strtol_reads_like_c() {
        assert_eq!(strtol("12"), Some(12));
        assert_eq!(strtol("  7 x"), Some(7));
        assert_eq!(strtol("0x10"), Some(16));
        assert_eq!(strtol("010"), Some(8));
        assert_eq!(strtol("0"), Some(0));
        assert_eq!(strtol("-3"), Some(-3));
        assert_eq!(strtol("12abc"), Some(12));
        assert_eq!(strtol(""), None);
        assert_eq!(strtol("abc"), None);
    }

    #[test]
    fn lhypot_is_close() {
        assert_eq!(lhypot(0, 0), 0);
        assert_eq!(lhypot(3, 4), 5);
        assert_eq!(lhypot(-300, 400), 500);
        assert_eq!(lhypot(1000, 0), 1000);
    }

    #[test]
    fn angles() {
        // rotation 0 points up (-y), 10 right. ASSS's float pi is a little
        // over the real one and the result is truncated, so straight down
        // gives 19 and left 29, as in ASSS
        assert_eq!(file_angle(0, -100), 0);
        assert_eq!(file_angle(100, 0), 10);
        assert_eq!(file_angle(0, 100), 19);
        assert_eq!(file_angle(-100, 0), 29);
        assert_eq!(file_angle(100, -100), 5);
    }

    #[test]
    fn fire_control_leads_the_target() {
        // a still target straight to the right
        assert_eq!(fire_control(1000, 1000, 2000, 1000, 0, 0, 2000), 10);
        // a target straight above, moving right: ASSS's loop stops when a
        // guess moves by 100 or less and aims where the target was at the
        // guess before. With fast bombs that's the target as it is...
        assert_eq!(fire_control(1000, 5000, 1000, 1000, 10, 0, 2000), 0);
        // ...and with slow ones the turret leads it, up and to the right
        let r = fire_control(1000, 5000, 1000, 1000, 10, 0, 20);
        assert!((1..5).contains(&r), "{r}");
    }
}
