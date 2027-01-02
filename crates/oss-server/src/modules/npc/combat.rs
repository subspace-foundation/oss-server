//! Players' shots at NPCs: the weapon tap.
//!
//! While an arena has an NPC world, a player's C2S position packet that
//! fires a weapon is recreated in an oss-sim copy of the arena (its map, and
//! the client settings the first shooter there has; rebuilt when the arena's
//! config changes), as a client recreates other players' shots
//! (`fire_remote`), if the shooter is within `[Npc] TrackPx` of a living
//! NPC. Like a client recreating another player's shot, the tap flies the
//! shot on by the packet's age (the shooter's latency, from its timestamp,
//! at most a second), so it is where it is on the shooter's screen now. The
//! NPCs it is tested against are where the engine has them on this tick,
//! which is where clients draw them: their positions go out with the
//! engine's own velocity, and at once on every stop and turn, so a client's
//! extrapolation keeps up with the engine. Each tick the copy flies its projectiles against the map's walls,
//! and the module tests each one's path against the NPCs' hit circles: their
//! parts first, then their bodies (`stats.radius`). A projectile that
//! strikes one ends there, and the hit goes to the world as `World::hit`
//! with the player, the part, the weapon and the arena's damage for it:
//!
//! - a bullet: `BulletDamageLevel` + `BulletDamageUpgrade` × its level;
//!   shrapnel that share in `ShrapnelDamagePercent`, or
//!   `InactiveShrapDamage` × its level while it is new; a burst,
//!   `BurstDamageLevel` once it has bounced;
//! - a bomb, mine or thor explodes where it strikes, or where it bursts on
//!   a wall: every NPC within its blast radius takes `BombDamageLevel`
//!   falling off with distance, as a ship would (with a thor's, an EMP's
//!   and a bouncing bomb's changes).
//!
//! Damage is the most a shot can do, not a random draw: the engine applies
//! armor, parts and phases to it. NPCs on the shooter's frequency are not
//! hit. The copy has no ships to hit, so proximity bombs go off only when
//! they strike, and a bomb that strikes an NPC leaves no shrapnel.
//!
//! **NPCs' shots at players: the hit estimate.** A quest's `hit_taken`
//! comes from the clients' own damage reports, so a client that never
//! reports would pass a no-hit goal. So each shot an NPC fires is also
//! flown in the copy ([`Tap::fire_npc`]; the copy is built at an NPC's first
//! shot too), and each tick its path is tested against the players in the
//! arena ([`victims`]): real players in a ship, alive, not on the shot's
//! frequency and not in a safe zone, where their last position puts them
//! now (moved on by its velocity for its age, at most [`MAX_AGE`]). A
//! player's circle is their ship's radius less [`ESTIMATE_SLACK_PX`], so a
//! shot that only grazes them, as the server places them, doesn't count. A
//! bullet, shrapnel or an armed burst that crosses it, or a bomb, mine or
//! thor that strikes it or bursts within its blast radius (less the same
//! slack), is a struck player; NPC shots never hit NPCs here.
//!
//! An estimate waits [`MAX_AGE`] before it counts ([`Estimates`]), and is
//! then checked twice. A struck player's own report wins: it is dropped if
//! the player's client reported damage within [`MAX_AGE`] of it, before or
//! after (the quest host tells it of each report, [`reported`]). And it is
//! checked against the positions that have since arrived for the moment it
//! struck: where the player's packets either side of that moment put them
//! (between the two, or moved on from the nearer one by its velocity when
//! only one side has come), the shot's path or blast must still reach them,
//! or it is dropped. So a dodger whose last position was stale when the
//! shot passed, and who had turned away, isn't hit. Otherwise it becomes a
//! `hit_taken` ([`quest::hit_estimated`](super::quest::hit_estimated)).
//! Struck again within [`MAX_AGE`] of a counted estimate, it is the same
//! hit.
//!
//! So an estimated hit reaches a quest [`MAX_AGE`] after the shot: one in a
//! timed goal's last second can land after the goal is done, and isn't
//! counted. And a client's report that arrives more than [`MAX_AGE`] after
//! the shot it reports is a second hit: the estimate had already counted.
//! NPCs' shots are told from players' by the projectile, not by its owner's
//! pid, which a real player may be given once the NPC's fake is freed.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use oss_formats::lvl::TileGrid;
use oss_proto::common::Brick;

use oss_proto::Packet;
use oss_proto::position::{C2SPosition, status, weapon_type};
use oss_sim::{
    ArenaSettings, POS_SCALE, Pos, Projectile, ProjectileKind, RemoteState, RemoteWeapon,
    RemoteWeaponKind, TileMap,
};

use crate::arena::ArenaId;
use crate::player::{ClientKind, PlayerId};
use crate::zone::Zone;

use super::super::mapdata::{TILE_BRICK, brick_cells};

use super::players::NpcDef;

/// The oldest a shot is flown on by, in ticks: a second. `fire_remote` flies
/// a weapon on by at most a second itself, and a packet older than that is
/// a stalled or lying connection rather than latency, so flying its shot
/// further would only let it hit what nobody saw it aim at.
pub const MAX_AGE: u32 = 100;

/// An NPC as the tap aims at it.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    /// Its index.
    pub npc: usize,
    /// Where it is, in pixels.
    pub at: (i64, i64),
    /// Its body's radius.
    pub radius: i64,
    /// Its frequency.
    pub freq: u16,
    /// Its parts: id, offset from the body, radius.
    pub parts: Vec<(String, (i64, i64), i64)>,
}

impl Target {
    /// The NPC `npc` of definition `def` at `at`.
    pub fn of(npc: usize, def: &NpcDef, at: (i64, i64)) -> Target {
        Target {
            npc,
            at,
            radius: def.radius,
            freq: def.freq,
            parts: def.parts.clone(),
        }
    }
}

/// One hit for the world: `World::hit(npc, pid, part, weapon, damage)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// The NPC.
    pub npc: usize,
    /// The shooter's pid.
    pub pid: i64,
    /// The part struck, if one was.
    pub part: Option<String>,
    /// `bullet`, `bomb`, `shrapnel`, `burst` or `thor`.
    pub weapon: &'static str,
    /// The arena's damage.
    pub damage: i64,
}

/// Pixels taken off a ship's radius when an NPC's shot is tested against a
/// player: the server places them where their last position says, which
/// may be a few pixels from where their client has them.
pub const ESTIMATE_SLACK_PX: i64 = 4;

/// A player as an NPC's shot is tested against them.
#[derive(Debug, Clone, PartialEq)]
pub struct Victim {
    /// Their pid.
    pub pid: i64,
    /// Where they are now, in pixels.
    pub at: (i64, i64),
    /// Their ship's radius less [`ESTIMATE_SLACK_PX`].
    pub radius: i64,
    /// Their frequency.
    pub freq: u16,
}

/// What a tick of the copy hit.
#[derive(Debug, Default, PartialEq)]
pub struct Stepped {
    /// Players' shots that hit NPCs.
    pub hits: Vec<Hit>,
    /// Where NPCs' shots struck players, one a player.
    pub struck: Vec<Strike>,
}

/// Where an NPC's shot struck player `pid` in the copy: its path this tick
/// (`from` to `to`; one point for a blast), and how near a player must be
/// to it to be struck. [`Estimates`] checks it against the positions that
/// arrive for that moment.
#[derive(Debug, Clone, PartialEq)]
pub struct Strike {
    /// The player struck.
    pub pid: i64,
    /// Where the shot was at the tick's start, in pixels.
    pub from: (i64, i64),
    /// Where it was at its end.
    pub to: (i64, i64),
    /// How near the player's centre must be, in pixels.
    pub reach: i64,
}

/// An arena's oss-sim copy, built at the first shot near an NPC or by an
/// NPC.
///
/// Its tile map follows the arena's, and its bricks follow the clients':
/// [`Tap::sync`] brings both into the copy wherever its projectiles move,
/// before each step and in [`Tap::fire`], which flies a player's shot over
/// the packet's age at once.
///
/// The copy's bricks are the arena's live bricks ([`LiveBricks`]) placed
/// as clients place them, not the bricks drawn in the arena's grid:
/// - each with its team, so a team's own bricks let its ships' shots (and
///   its NPCs') through;
/// - a brick takes only the tiles that are empty when it arrives, so of two
///   bricks on a tile the older has it, and when the older one expires the
///   tile is empty, though the newer one still covers it;
/// - a brick expires at `Brick:BrickTime` after its start, as on clients,
///   though the server keeps it a little longer and lets it go only at its
///   next brick event;
/// - bricks lifted early make clients clear their bricks and place the
///   rest again, oldest first, at once, and the copy does the same;
/// - a tile of the map's own is never a brick's, so it has no team;
/// - with `Brick:CountBricksAsWalls = 0` the arena's grid holds no bricks,
///   but clients still have them, so the copy does too.
pub struct Tap {
    sim: oss_sim::World,
    /// The arena's grid the copy's tile map was made from. Holding it keeps
    /// the arena from changing it in place ([`super::super::mapdata::ArenaMap::set_tile`]
    /// copies a shared grid first), so the same grid means the same tiles.
    grid: Arc<TileGrid>,
    /// The projectiles NPCs fired, by id (and the shrapnel of their bombs).
    npcs: BTreeSet<u32>,
    /// The arena's live bricks at the last [`Tap::sync`], oldest first, as
    /// (brick id, start time).
    listed: Vec<(u16, u32)>,
    /// The bricks clients still keep, oldest first, each with the tiles it
    /// took when it arrived.
    held: Vec<Held>,
    /// When the next brick in the copy expires, if any.
    due: Option<u32>,
}

/// A brick in the copy, and the tiles it took when it arrived, all on the
/// map: as many as it has (a brick is as long as `Brick:BrickSpan`, up to
/// 2048 tiles, more than the map, and an encounter's walls run as long as
/// they need).
struct Held {
    brick: Brick,
    taken: Vec<(i32, i32)>,
}

/// An arena's live bricks as the copy takes them ([`Tap::sync`]): the
/// bricks module's list, oldest first, the server's tick, and how long a
/// client keeps a brick (`Brick:BrickTime`).
pub struct LiveBricks<'a> {
    live: &'a [Brick],
    now: u32,
    lifetime: u32,
}

impl<'a> LiveBricks<'a> {
    /// `arena`'s live bricks as they are now.
    pub fn of(zone: &'a Zone, arena: ArenaId) -> Self {
        LiveBricks {
            live: super::super::bricks::live_bricks(zone, arena),
            now: zone.now().wire(),
            lifetime: super::super::bricks::brick_lifetime(zone, arena).unwrap_or(0),
        }
    }

    /// Whether a client still has `b`: within `Brick:BrickTime` of its
    /// start.
    fn kept(&self, b: &Brick) -> bool {
        (self.now.wrapping_sub(b.start_time) as i32) < self.lifetime as i32
    }
}

/// The arena's client settings for the oss-sim copy, as player `p` gets them.
fn settings(zone: &Zone, p: PlayerId) -> Option<ArenaSettings> {
    let block = zone
        .iface::<dyn super::super::clientset::ClientSettings>()?
        .effective(zone, p)?;
    let cs = oss_proto::ClientSettings::decode(block.as_bytes()).ok()?;
    Some(ArenaSettings::from_client_settings(&cs))
}

/// Whether tile (`x`, `y`) is on one of `bricks`' live bricks, as
/// [`brick_cells`] lays a brick out: a vertical one when its x ends are
/// equal, else a horizontal one when its y ends are, over the range from
/// its first end to its second (none when the second is before the first).
fn listed_brick_at(bricks: &LiveBricks, x: i32, y: i32) -> bool {
    bricks.live.iter().any(|b| {
        let (x1, y1, x2, y2) = (
            i32::from(b.x1),
            i32::from(b.y1),
            i32::from(b.x2),
            i32::from(b.y2),
        );
        if x1 == x2 {
            x == x1 && (y1..=y2).contains(&y)
        } else {
            y1 == y2 && y == y1 && (x1..=x2).contains(&x)
        }
    })
}

/// `arena`'s grid as it is now, bricks included.
pub fn arena_grid(zone: &Zone, arena: ArenaId) -> Option<Arc<TileGrid>> {
    super::super::mapdata::arena_map(zone, arena).map(|m| m.grid.clone())
}

impl Tap {
    /// The copy of `arena`, with the settings player `p` has there.
    pub fn new(zone: &mut Zone, arena: ArenaId, p: PlayerId) -> Option<Tap> {
        let settings = settings(zone, p)?;
        let map = super::super::mapdata::arena_map(zone, arena)?;
        let mut tap = Tap::of_grid(map.grid.clone(), settings);
        tap.take_bricks_out(&LiveBricks::of(zone, arena), |x, y| map.base_tile(x, y));
        tap.place_bricks(&LiveBricks::of(zone, arena));
        Some(tap)
    }

    /// Empties the tiles of the copy's map that the arena's grid has bricks
    /// drawn on (the tiles of `bricks` where `base`, the map as loaded, has
    /// none), so that [`Tap::place_bricks`] places them as clients do.
    fn take_bricks_out(&mut self, bricks: &LiveBricks, base: impl Fn(i32, i32) -> u8) {
        for b in bricks.live {
            for (x, y) in brick_cells(b.x1.into(), b.y1.into(), b.x2.into(), b.y2.into()) {
                if self.sim.map.get(x, y) == TILE_BRICK && base(x, y) == 0 {
                    self.sim.map.set(x, y, 0);
                }
            }
        }
    }

    /// A copy of `grid` with default settings, for the world's tests.
    #[cfg(test)]
    pub(super) fn for_test(grid: Arc<TileGrid>) -> Tap {
        Tap::of_grid(grid, ArenaSettings::default())
    }

    /// The copy's tile at (`x`, `y`), for the world's tests.
    #[cfg(test)]
    pub(super) fn tile(&self, x: i32, y: i32) -> u8 {
        self.sim.map.get(x, y)
    }

    /// A copy of the arena whose grid is `grid`.
    fn of_grid(grid: Arc<TileGrid>, settings: ArenaSettings) -> Tap {
        Tap {
            sim: oss_sim::World::new(TileMap::from_cells(grid.cells()), settings, 0),
            grid,
            npcs: BTreeSet::new(),
            listed: Vec::new(),
            held: Vec::new(),
            due: None,
        }
    }

    /// Brings the arena's grid, as `grid` is now, and its live bricks,
    /// `bricks`, into the copy (see [`Tap`] for how bricks are placed).
    /// The grid costs nothing while it is the one the copy has (a pointer
    /// compare); after it changed, the tiles that changed are written in,
    /// but not the bricks drawn in it, which come from `bricks`. A change
    /// to or from the brick tile on a tile no listed brick covers is
    /// another module's `set_tile`, or a brick that left the list clearing
    /// its tiles, and is written in too (oss-server#672). oss-sim writes its
    /// bricks into the copy's map, but a brick leaving the list changes it,
    /// so `place_bricks`, after the tiles are written, clears the
    /// copy's bricks and places those clients still keep again.
    pub fn sync(&mut self, grid: &Arc<TileGrid>, bricks: &LiveBricks) {
        if !Arc::ptr_eq(&self.grid, grid) {
            // Both are 1024x1024. A row at a time, so the rows a brick
            // missed cost a memcmp.
            let rows = self
                .grid
                .cells()
                .chunks(1024)
                .zip(grid.cells().chunks(1024));
            for (y, (a, b)) in rows.enumerate() {
                if a == b {
                    continue;
                }
                for (x, (&was, &is)) in a.iter().zip(b).enumerate() {
                    if was == is {
                        continue;
                    }
                    let (x, y) = (x as i32, y as i32);
                    if (was != TILE_BRICK && is != TILE_BRICK) || !listed_brick_at(bricks, x, y) {
                        self.sim.map.set(x, y, is);
                    }
                }
            }
            self.grid = Arc::clone(grid);
        }
        self.place_bricks(bricks);
    }

    /// Brings the copy's bricks up to `bricks`. Nothing is done while the
    /// list is as it was and no brick in the copy is due to expire.
    ///
    /// Each brick new to the list takes, when it arrives, the tiles of the
    /// map that are empty and that no brick held then (one past its time
    /// by the new brick's start holds nothing), and keeps those tiles
    /// until it expires: the same tiles however late the copy syncs.
    ///
    /// A brick gone from the list before `Brick:BrickTime` was lifted early
    /// (the server lets bricks go by time only after it), so clients
    /// cleared their bricks and placed those still listed again, oldest
    /// first, one after another before any expires: an older one past its
    /// time still takes its tiles from a newer one. The copy does that at
    /// the sync that sees the lift: the arena's NPC step syncs its copy
    /// each tick, so at most a tick after it. A lift of only bricks past
    /// their time, inside the server's few ticks of margin, is not told
    /// apart from the server letting them go, and a brick dropped and
    /// lifted between two syncs is not seen at all.
    ///
    /// Then the bricks a client no longer keeps are dropped (no brick that
    /// arrives from now on can find them holding a tile) and the rest are
    /// placed again: oss-sim forgets bricks only all at once.
    fn place_bricks(&mut self, bricks: &LiveBricks) {
        let unchanged = self.listed.len() == bricks.live.len()
            && self
                .listed
                .iter()
                .zip(bricks.live)
                .all(|(&(id, start), b)| id == b.brick_id && start == b.start_time);
        let due = self
            .due
            .is_some_and(|d| (bricks.now.wrapping_sub(d) as i32) >= 0);
        if unchanged && !due {
            return;
        }
        self.sim.clear_bricks();
        if !unchanged {
            // both oldest first, and the new list is the old one less some
            // bricks, with any new ones after: one walk finds the gone and
            // the new
            let mut next = bricks.live.iter().peekable();
            let mut lifted = false;
            for &(id, start) in &self.listed {
                if next
                    .next_if(|b| b.brick_id == id && b.start_time == start)
                    .is_none()
                    && (bricks.now.wrapping_sub(start) as i32) < bricks.lifetime as i32
                {
                    lifted = true;
                }
            }
            // each tile's latest taker, by start time
            let mut holders = HashMap::new();
            if lifted {
                self.held.clear();
                for b in bricks.live {
                    // placed again together: any earlier one holds its tiles
                    let taken = self.arrive(b, &mut holders, |_| true);
                    self.held.push(Held { brick: *b, taken });
                }
            } else {
                for h in &self.held {
                    for &tile in &h.taken {
                        holders.insert(tile, h.brick.start_time);
                    }
                }
                let lifetime = bricks.lifetime as i32;
                for b in next {
                    let taken = self.arrive(b, &mut holders, |start| {
                        (b.start_time.wrapping_sub(start) as i32) < lifetime
                    });
                    self.held.push(Held { brick: *b, taken });
                }
            }
            self.listed = bricks
                .live
                .iter()
                .map(|b| (b.brick_id, b.start_time))
                .collect();
        }
        self.held.retain(|h| bricks.kept(&h.brick));
        // oss-sim looks for ships to warp off each tile it places: a few in
        // the copy, for each tile the copy's bricks hold, and only when the
        // list changes or a brick expires
        let mut due: Option<u32> = None;
        for h in &self.held {
            let b = &h.brick;
            for &tile in &h.taken {
                self.sim
                    .place_server_brick(tile, tile, b.freq as u16, Self::never(&self.sim));
            }
            let end = b.start_time.wrapping_add(bricks.lifetime);
            if due.is_none_or(|d| (end.wrapping_sub(d) as i32) < 0) {
                due = Some(end);
            }
        }
        self.due = due;
    }

    /// The tiles `b` takes as it arrives: those of the map that are empty
    /// (the copy's bricks cleared) and whose latest taker in `holders` (by
    /// start time) doesn't still hold, by `holds`. They become `b`'s in
    /// `holders`.
    fn arrive(
        &self,
        b: &Brick,
        holders: &mut HashMap<(i32, i32), u32>,
        holds: impl Fn(u32) -> bool,
    ) -> Vec<(i32, i32)> {
        let mut taken = Vec::new();
        for (x, y) in brick_cells(b.x1.into(), b.y1.into(), b.x2.into(), b.y2.into()) {
            // the map's own tiles are never a brick's
            if !(0..1024).contains(&x) || !(0..1024).contains(&y) || self.sim.map.get(x, y) != 0 {
                continue;
            }
            if holders.get(&(x, y)).is_some_and(|&start| holds(start)) {
                continue;
            }
            holders.insert((x, y), b.start_time);
            taken.push((x, y));
        }
        taken
    }

    /// A start for a brick that puts its end far in the copy's future: the
    /// copy expires its bricks itself ([`Tap::place_bricks`]), not oss-sim.
    fn never(sim: &oss_sim::World) -> u32 {
        sim.tick
            .wrapping_add(i32::MAX as u32)
            .wrapping_sub(sim.settings.brick_time)
    }

    /// Recreates a shot an NPC's fake `p` sent (`pos`, from
    /// [`super::players::fire`]), in `ship` on `freq`. It is tested against
    /// players, not NPCs.
    pub fn fire_npc(&mut self, p: PlayerId, ship: u8, freq: u16, pos: &C2SPosition) {
        let before: BTreeSet<u32> = self.sim.projectiles.iter().map(|p| p.id).collect();
        // no age: nothing flies until the next step, which syncs first
        self.fire_at(p, ship, freq, pos, 0);
        let new: Vec<u32> = self
            .sim
            .projectiles
            .iter()
            .map(|p| p.id)
            .filter(|id| !before.contains(id))
            .collect();
        self.npcs.extend(new);
    }

    /// A ship's radius in the copy's settings, in pixels.
    pub fn ship_radius(&self, ship: u8) -> i64 {
        match self.sim.settings.ships[usize::from(ship) % 8].radius {
            0 => 14,
            r => i64::from(r),
        }
    }

    /// Projectiles in flight.
    pub fn in_flight(&self) -> usize {
        self.sim.projectiles.len()
    }

    /// Recreates the shot `pos` fired by player `p` in `ship` (0–7) on
    /// `freq`, `age` ticks ago (the packet's age: see the module docs), in
    /// the arena whose grid is now `grid` and whose live bricks are
    /// `bricks`. The shot flies its age at once, so the copy takes the
    /// arena's bricks in first.
    #[allow(clippy::too_many_arguments)]
    pub fn fire(
        &mut self,
        grid: &Arc<TileGrid>,
        bricks: &LiveBricks,
        p: PlayerId,
        ship: u8,
        freq: u16,
        pos: &C2SPosition,
        age: u32,
    ) {
        self.sync(grid, bricks);
        self.fire_at(p, ship, freq, pos, age);
    }

    /// [`Tap::fire`] against the copy's walls as they are.
    fn fire_at(&mut self, p: PlayerId, ship: u8, freq: u16, pos: &C2SPosition, age: u32) {
        let Some(w) = remote_weapon(pos) else {
            return;
        };
        let index = match self.sim.ship_index(p.0) {
            Some(i) if self.sim.ships[i].kind == ship.min(7) && self.sim.ships[i].freq == freq => i,
            _ => self.sim.add_remote_ship(p.0, ship, freq),
        };
        let st = RemoteState {
            x: i32::from(pos.x),
            y: i32::from(pos.y),
            x_speed: i32::from(pos.x_speed),
            y_speed: i32::from(pos.y_speed),
            direction: (pos.rotation.rem_euclid(40)) as u8,
            toggles: pos.status,
            bounty: u32::from(pos.bounty),
            energy: None,
        };
        let mut events = Vec::new();
        self.sim
            .fire_remote(index, &st, w, age.min(MAX_AGE), &mut events);
    }

    /// Whether an NPC fired the projectile.
    fn npcs(&self, pr: &Projectile) -> bool {
        self.npcs.contains(&pr.id)
    }

    /// Flies the projectiles one tick: what players' shots hit of the NPCs
    /// `targets`, and which of `victims` NPCs' shots struck.
    pub fn step(&mut self, targets: &[Target], victims: &[Victim]) -> Stepped {
        let mut out = Stepped::default();
        if self.sim.projectiles.is_empty() {
            return out;
        }
        let before: BTreeMap<u32, Projectile> = self
            .sim
            .projectiles
            .iter()
            .filter(|p| p.is_bomb_like())
            .map(|p| (p.id, p.clone()))
            .collect();
        let known: BTreeSet<u32> = self.sim.projectiles.iter().map(|p| p.id).collect();
        // whose NPC bombs may burst into shrapnel this tick
        let npc_owners: BTreeSet<u16> = before
            .values()
            .filter(|p| self.npcs(p))
            .map(|p| p.owner)
            .collect();
        let events = self.sim.step(&[]);
        // the shrapnel of an NPC's bomb is the NPC's too
        let shrapnel: Vec<u32> = self
            .sim
            .projectiles
            .iter()
            .filter(|p| !known.contains(&p.id) && npc_owners.contains(&p.owner))
            .map(|p| p.id)
            .collect();
        self.npcs.extend(shrapnel);
        let hits = &mut out.hits;
        // bombs that burst on their own (a wall, their time): splash
        let alive: Vec<u32> = self.sim.projectiles.iter().map(|p| p.id).collect();
        let mut gone: Vec<&Projectile> =
            before.values().filter(|p| !alive.contains(&p.id)).collect();
        for ev in &events {
            if let oss_sim::world::Event::Explosion {
                pos, kind, level, ..
            } = ev
                && let Some(k) = gone
                    .iter()
                    .position(|p| p.kind == *kind && p.level == *level)
            {
                let pr = gone.remove(k);
                if self.npcs(pr) {
                    out.struck
                        .extend(blasted(self.blast(pr), px(*pos), pr.freq, victims));
                } else {
                    hits.extend(self.splash(pr, *pos, targets));
                }
            }
        }
        // what struck an NPC, or a player
        let mut struck = Vec::new();
        for pr in &self.sim.projectiles {
            if self.npcs(pr) {
                let Some(v) = strike_victim(pr, victims) else {
                    continue;
                };
                // a burst not yet armed flies on through, as past an NPC
                if pr.is_bomb_like() {
                    struck.push(pr.id);
                    out.struck
                        .extend(blasted(self.blast(pr), px(pr.pos), pr.freq, victims));
                } else if self.direct(pr).is_some_and(|(_, d)| d > 0) {
                    struck.push(pr.id);
                    out.struck.push(Strike {
                        pid: v.pid,
                        from: px(pr.prev_pos),
                        to: px(pr.pos),
                        reach: v.radius,
                    });
                }
                continue;
            }
            let Some((t, part)) = strike(pr, targets) else {
                continue;
            };
            struck.push(pr.id);
            if pr.is_bomb_like() {
                hits.extend(self.splash(pr, pr.pos, targets));
            } else if let Some((weapon, damage)) = self.direct(pr) {
                hits.push(Hit {
                    npc: t.npc,
                    pid: i64::from(pr.owner),
                    part,
                    weapon,
                    damage,
                });
            }
        }
        self.sim.projectiles.retain(|p| !struck.contains(&p.id));
        let alive: BTreeSet<u32> = self.sim.projectiles.iter().map(|p| p.id).collect();
        self.npcs.retain(|id| alive.contains(id));
        out.struck.sort_by_key(|s| s.pid);
        out.struck.dedup_by_key(|s| s.pid);
        out
    }

    /// A bomb's, mine's or thor's blast radius, in pixels.
    fn blast(&self, pr: &Projectile) -> i64 {
        let level = i64::from(pr.level)
            + if pr.kind == ProjectileKind::Thor {
                3
            } else {
                0
            };
        i64::from(self.sim.settings.bomb_explode_pixels) * (1 + level)
    }

    /// A bullet's, shrapnel's or burst's damage; `None` for a burst not yet
    /// armed and a decoy.
    fn direct(&self, pr: &Projectile) -> Option<(&'static str, i64)> {
        let a = &self.sim.settings;
        let bullet = i64::from(a.bullet_damage_level)
            + i64::from(a.bullet_damage_upgrade) * i64::from(pr.level);
        match pr.kind {
            ProjectileKind::Bullet => Some(("bullet", bullet)),
            ProjectileKind::Shrapnel => {
                let young = self.sim.tick.wrapping_sub(pr.spawn_tick) <= 25;
                let d = if young {
                    i64::from(a.inactive_shrap_damage) * i64::from(pr.level)
                } else {
                    bullet * i64::from(a.shrapnel_damage_percent) / 1000
                };
                Some(("shrapnel", d))
            }
            ProjectileKind::Burst if pr.armed => Some(("burst", i64::from(a.burst_damage_level))),
            _ => None,
        }
    }

    /// A bomb's, mine's or thor's blast at `at`: each target within its
    /// radius, its damage falling off with distance.
    fn splash(&self, pr: &Projectile, at: Pos, targets: &[Target]) -> Vec<Hit> {
        let a = &self.sim.settings;
        let (mut dmg, mut level) = (i64::from(a.bomb_damage_level), i64::from(pr.level));
        let weapon = if pr.kind == ProjectileKind::Thor {
            dmg += dmg * level * level;
            level += 3;
            "thor"
        } else {
            "bomb"
        };
        if pr.emp {
            dmg = dmg * i64::from(a.ebomb_damage_percent) / 1000;
        }
        let bounces = self
            .sim
            .ships
            .iter()
            .find(|s| s.id == pr.owner)
            .is_some_and(|s| a.ships[usize::from(s.kind) % 8].bomb_bounce_count > 0);
        if bounces {
            dmg = dmg * i64::from(a.bbomb_damage_percent) / 1000;
        }
        let radius = i64::from(a.bomb_explode_pixels) * (1 + level);
        if radius <= 0 || dmg <= 0 {
            return Vec::new();
        }
        let (x, y) = px(at);
        targets
            .iter()
            .filter(|t| t.freq != pr.freq)
            .filter_map(|t| {
                let d = dist((x, y), t.at);
                (d < radius).then(|| Hit {
                    npc: t.npc,
                    pid: i64::from(pr.owner),
                    part: None,
                    weapon,
                    damage: (radius - d) * dmg / radius,
                })
            })
            .filter(|h| h.damage > 0)
            .collect()
    }
}

/// The oss-sim weapon of a position packet's weapon, if it fires one.
fn remote_weapon(pos: &C2SPosition) -> Option<RemoteWeapon> {
    let w = pos.weapon;
    let kind = match w.kind() {
        weapon_type::BULLET => RemoteWeaponKind::Bullet,
        weapon_type::BOUNCE_BULLET => RemoteWeaponKind::BouncingBullet,
        weapon_type::BOMB => RemoteWeaponKind::Bomb,
        weapon_type::PROX_BOMB => RemoteWeaponKind::ProximityBomb,
        weapon_type::BURST => RemoteWeaponKind::Burst,
        weapon_type::THOR => RemoteWeaponKind::Thor,
        _ => return None,
    };
    Some(RemoteWeapon {
        kind,
        level: w.level(),
        alternate: w.alternate(),
        shrap: w.shrap(),
        shrap_level: w.shrap_level(),
        shrap_bouncing: w.shrap_bouncing(),
    })
}

fn px(p: Pos) -> (i64, i64) {
    (p.x.div_euclid(POS_SCALE), p.y.div_euclid(POS_SCALE))
}

fn dist(a: (i64, i64), b: (i64, i64)) -> i64 {
    let (dx, dy) = (a.0 - b.0, a.1 - b.1);
    ((dx * dx + dy * dy) as f64).sqrt() as i64
}

/// The nearest distance from `c` to the segment `a`–`b`, in pixels.
fn seg_dist(a: (i64, i64), b: (i64, i64), c: (i64, i64)) -> i64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    if len2 == 0 {
        return dist(a, c);
    }
    let t = ((c.0 - a.0) * dx + (c.1 - a.1) * dy).clamp(0, len2);
    let p = (a.0 + dx * t / len2, a.1 + dy * t / len2);
    dist(p, c)
}

/// The target `pr` struck this tick, and the part, if any: the first along
/// its path among those it passed within reach of.
fn strike<'t>(pr: &Projectile, targets: &'t [Target]) -> Option<(&'t Target, Option<String>)> {
    if pr.kind == ProjectileKind::Decoy {
        return None;
    }
    let (from, to) = (px(pr.prev_pos), px(pr.pos));
    let mut best: Option<(i64, &Target, Option<String>)> = None;
    for t in targets.iter().filter(|t| t.freq != pr.freq) {
        // its parts first: a part struck takes the hit, not the body under it
        let circles = t
            .parts
            .iter()
            .map(|(id, (ox, oy), r)| ((t.at.0 + ox, t.at.1 + oy), *r, Some(id.clone())))
            .chain(std::iter::once((t.at, t.radius, None)));
        for (centre, r, part) in circles {
            if seg_dist(from, to, centre) > r {
                continue;
            }
            let along = dist(from, centre);
            let mine = best.as_ref().is_some_and(|b| b.1.npc == t.npc);
            if part.is_none() && mine {
                break;
            }
            if best.as_ref().is_none_or(|b| along < b.0) {
                best = Some((along, t, part));
            }
        }
    }
    best.map(|(_, t, part)| (t, part))
}

/// The victim `pr` crossed this tick, if any: the first along its path.
fn strike_victim<'v>(pr: &Projectile, victims: &'v [Victim]) -> Option<&'v Victim> {
    if pr.kind == ProjectileKind::Decoy {
        return None;
    }
    let (from, to) = (px(pr.prev_pos), px(pr.pos));
    victims
        .iter()
        .filter(|v| v.freq != pr.freq && seg_dist(from, to, v.at) <= v.radius)
        .min_by_key(|v| dist(from, v.at))
}

/// The players within a blast of `radius` at `at` (less the slack), not on
/// `freq`.
fn blasted(radius: i64, at: (i64, i64), freq: u16, victims: &[Victim]) -> Vec<Strike> {
    let reach = radius - ESTIMATE_SLACK_PX;
    victims
        .iter()
        .filter(|v| v.freq != freq && dist(at, v.at) < reach)
        .map(|v| Strike {
            pid: v.pid,
            from: at,
            to: at,
            reach,
        })
        .collect()
}

/// Where a position packet stamped `time` puts a player at wire time `now`:
/// moved on by its velocity (pixels per 10 s) for its age in ticks, from 0
/// (a stamp ahead of `now` is as new) to [`MAX_AGE`].
fn placed((x, y): (i64, i64), (vx, vy): (i64, i64), time: u32, now: u32) -> (i64, i64) {
    let age = i64::from((now.wrapping_sub(time) as i32).clamp(0, MAX_AGE as i32));
    (x + vx * age / 1000, y + vy * age / 1000)
}

/// The players NPCs' shots in `arena` are tested against now (see the
/// module docs), with ship radii from `tap`.
pub fn victims(zone: &Zone, arena: ArenaId, tap: &Tap) -> Vec<Victim> {
    let now = zone.now().wire();
    zone.players
        .in_arena(arena)
        .filter(|p| p.kind != ClientKind::Fake && !p.ship.is_spec())
        .filter(|p| p.pos.status & status::SAFEZONE == 0 && !super::is_dead(zone, p.id))
        .map(|p| {
            let at = placed(
                (i64::from(p.pos.x), i64::from(p.pos.y)),
                (i64::from(p.pos.xspeed), i64::from(p.pos.yspeed)),
                p.pos.time,
                now,
            );
            Victim {
                pid: i64::from(p.id.0),
                at,
                radius: (tap.ship_radius(p.ship.0) - ESTIMATE_SLACK_PX).max(1),
                freq: p.freq,
            }
        })
        .collect()
}

/// An arena's estimated hits waiting on the players' own reports and on
/// the positions that arrive for them (see the module docs), by tick.
#[derive(Debug, Default)]
pub struct Estimates {
    /// Strikes waiting, oldest first.
    pending: Vec<Pending>,
    /// The tick of each player's last damage report.
    reported: BTreeMap<i64, u64>,
    /// The tick of the strike each player's last counted estimate was.
    counted: BTreeMap<i64, u64>,
    /// Each player's recent position packets, oldest first.
    seen: BTreeMap<i64, VecDeque<Sample>>,
}

/// A strike waiting: where, at which tick, and at which wire time.
#[derive(Debug)]
struct Pending {
    strike: Strike,
    tick: u64,
    wire: u32,
}

/// A position packet: its stamp (wire time), place and velocity.
#[derive(Debug, Clone, Copy)]
struct Sample {
    time: u32,
    at: (i64, i64),
    vel: (i64, i64),
}

/// The most strikes kept waiting for one player.
const PENDING_PER_PLAYER: usize = 16;
/// The most position packets kept for one player.
const SEEN_PER_PLAYER: usize = 64;

impl Estimates {
    /// `strike` happened at tick `now`, wire time `wire`.
    pub fn struck(&mut self, strike: Strike, now: u64, wire: u32) {
        let pid = strike.pid;
        if self.pending.iter().filter(|p| p.strike.pid == pid).count() >= PENDING_PER_PLAYER {
            return;
        }
        self.pending.push(Pending {
            strike,
            tick: now,
            wire,
        });
    }

    /// Player `pid`'s client reported damage at tick `now`.
    pub fn reported(&mut self, pid: i64, now: u64) {
        self.reported.insert(pid, now);
    }

    /// Player `pid` sent a position packet stamped `time`, at `at` moving
    /// at `vel` (pixels per 10 s). A stamp already kept is ignored.
    pub fn seen(&mut self, pid: i64, time: u32, at: (i64, i64), vel: (i64, i64)) {
        let q = self.seen.entry(pid).or_default();
        if q.back().is_some_and(|s| s.time == time) {
            return;
        }
        q.push_back(Sample { time, at, vel });
        // a few seconds is all a waiting strike looks at
        while q.len() > SEEN_PER_PLAYER
            || q.front()
                .is_some_and(|s| time.wrapping_sub(s.time) as i32 > 3 * MAX_AGE as i32)
        {
            q.pop_front();
        }
    }

    /// Forgets player `pid` (they left the arena).
    pub fn forget(&mut self, pid: i64) {
        self.pending.retain(|p| p.strike.pid != pid);
        self.reported.remove(&pid);
        self.counted.remove(&pid);
        self.seen.remove(&pid);
    }

    /// Where player `pid`'s packets put them at wire time `wire`: between
    /// the packets either side of it, or moved on from the one side that
    /// has come. `None` with none at all.
    fn where_at(&self, pid: i64, wire: u32) -> Option<(i64, i64)> {
        let q = self.seen.get(&pid)?;
        let ahead = |s: &Sample| wire.wrapping_sub(s.time) as i32;
        let before = q.iter().filter(|s| ahead(s) >= 0).min_by_key(|s| ahead(s));
        let after = q.iter().filter(|s| ahead(s) < 0).max_by_key(|s| ahead(s));
        match (before, after) {
            (Some(a), Some(b)) => {
                let span = i64::from(b.time.wrapping_sub(a.time));
                let k = i64::from(wire.wrapping_sub(a.time));
                Some((
                    a.at.0 + (b.at.0 - a.at.0) * k / span,
                    a.at.1 + (b.at.1 - a.at.1) * k / span,
                ))
            }
            (Some(s), None) => Some(placed(s.at, s.vel, s.time, wire)),
            (None, Some(s)) => {
                // moved back from the later one
                let back = i64::from((s.time.wrapping_sub(wire) as i32).clamp(0, MAX_AGE as i32));
                Some((
                    s.at.0 - s.vel.0 * back / 1000,
                    s.at.1 - s.vel.1 * back / 1000,
                ))
            }
            (None, None) => None,
        }
    }

    /// Whether the positions that arrived still put `p`'s player within
    /// its strike's reach.
    fn confirmed(&self, p: &Pending) -> bool {
        let s = &p.strike;
        self.where_at(s.pid, p.wire)
            .is_none_or(|at| seg_dist(s.from, s.to, at) <= s.reach)
    }

    /// The estimates now [`MAX_AGE`] old that count: each a `hit_taken`
    /// for its player. Those a report answered, those the positions that
    /// arrived don't bear out, and those within [`MAX_AGE`] of a counted
    /// one (the same hit) are dropped.
    pub fn due(&mut self, now: u64) -> Vec<i64> {
        let window = u64::from(MAX_AGE);
        let mut due = Vec::new();
        let mut keep = Vec::new();
        for p in std::mem::take(&mut self.pending) {
            if now.saturating_sub(p.tick) < window {
                keep.push(p);
                continue;
            }
            let pid = p.strike.pid;
            let answered = self
                .reported
                .get(&pid)
                .is_some_and(|r| r.abs_diff(p.tick) <= window);
            let same_hit = self
                .counted
                .get(&pid)
                .is_some_and(|c| p.tick.saturating_sub(*c) < window);
            if answered || same_hit || !self.confirmed(&p) {
                continue;
            }
            self.counted.insert(pid, p.tick);
            due.push(pid);
        }
        self.pending = keep;
        self.reported
            .retain(|_, r| now.saturating_sub(*r) <= 2 * window);
        self.counted
            .retain(|_, c| now.saturating_sub(*c) <= 2 * window);
        due
    }

    /// Whether nothing waits.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Player `pid`'s client in `arena` reported damage: an estimate of a hit
/// on them within [`MAX_AGE`] is dropped, their report being the hit.
pub fn reported(zone: &mut Zone, arena: ArenaId, pid: i64) {
    let now = zone.now().0;
    super::with(zone, |n| {
        if let Some(st) = n.arenas.get_mut(&arena) {
            st.estimates.reported(pid, now);
        }
    });
}

/// Whether player `p` may shoot NPCs now: a real player, in a ship.
pub fn shooter(zone: &Zone, p: PlayerId) -> Option<(ArenaId, u8, u16)> {
    let pl = zone.players.get(p)?;
    if pl.kind == ClientKind::Fake || pl.ship.is_spec() {
        return None;
    }
    Some((pl.arena?, pl.ship.0, pl.freq))
}

/// The weapon tap: a C2S position packet from player `p`. A shot fired
/// within `TrackPx` of a living NPC is recreated in the arena's copy. A shot
/// taken counts in the arena's hit tracking time
/// ([`Timings`](super::world::Timings)), from its arena's lookup on; a
/// position with no shot, or one far from every NPC, is not counted.
pub fn on_position(zone: &mut Zone, p: PlayerId, pkt: &[u8]) {
    let Ok(pos) = C2SPosition::decode(pkt) else {
        return;
    };
    if remote_weapon(&pos).is_none() {
        return;
    }
    let Some((arena, ship, freq)) = shooter(zone, p) else {
        return;
    };
    let start = Instant::now();
    if take_shot(zone, p, &pos, (arena, ship, freq)) {
        let ns = super::world::ns_since(start);
        super::with(zone, |n| {
            if let Some(st) = n.arenas.get_mut(&arena) {
                st.timings.track_ns = st.timings.track_ns.saturating_add(ns);
                st.timings.track_calls += 1;
            }
        });
    }
}

/// [`on_position`]'s shot from `p`, in `arena` in `ship` on `freq`:
/// whether the tap took it.
fn take_shot(
    zone: &mut Zone,
    p: PlayerId,
    pos: &C2SPosition,
    (arena, ship, freq): (ArenaId, u8, u16),
) -> bool {
    let at = (i64::from(pos.x), i64::from(pos.y));
    // the packet's age in ticks, as `game` reads a position's latency
    let age = (zone.now().wire().wrapping_sub(pos.time) as i32).clamp(0, MAX_AGE as i32) as u32;
    let (near, has_tap) = super::with(zone, |n| {
        n.arenas.get(&arena).map_or((false, false), |st| {
            (super::world::tracked(st, at), st.tap.is_some())
        })
    })
    .unwrap_or((false, false));
    if !near {
        return false;
    }
    let new = if has_tap {
        None
    } else {
        match Tap::new(zone, arena, p) {
            Some(t) => Some(t),
            None => return false,
        }
    };
    let Some(grid) = arena_grid(zone, arena) else {
        return false;
    };
    super::with(zone, |n| {
        if let Some(st) = n.arenas.get_mut(&arena) {
            if let Some(t) = new {
                st.tap.get_or_insert(t);
            }
            if let Some(t) = st.tap.as_mut() {
                t.fire(&grid, &LiveBricks::of(zone, arena), p, ship, freq, pos, age);
            }
        }
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_and_circles() {
        assert_eq!(seg_dist((0, 0), (10, 0), (5, 3)), 3);
        assert_eq!(seg_dist((0, 0), (10, 0), (13, 4)), 5);
        assert_eq!(seg_dist((0, 0), (0, 0), (3, 4)), 5);
    }

    fn target(npc: usize, at: (i64, i64), parts: Vec<(String, (i64, i64), i64)>) -> Target {
        Target {
            npc,
            at,
            radius: 14,
            freq: 9999,
            parts,
        }
    }

    fn bullet(from: (i64, i64), to: (i64, i64), freq: u16) -> Projectile {
        let mut p = Projectile {
            id: 1,
            owner: 3,
            freq,
            kind: ProjectileKind::Bullet,
            level: 0,
            pos: Pos::new(to.0 * POS_SCALE, to.1 * POS_SCALE),
            vel: Default::default(),
            spawn_tick: 0,
            end_tick: 100,
            prev_pos: Pos::new(from.0 * POS_SCALE, from.1 * POS_SCALE),
            bouncing: false,
            bounces_left: 0,
            emp: false,
            proximity: false,
            shrap: 0,
            shrap_level: 0,
            shrap_bouncing: false,
            armed: false,
            prox: None,
            rng_seed: 0,
            launch_rotation: 0,
        };
        p.level = 1;
        p
    }

    fn victim(pid: i64, at: (i64, i64), freq: u16) -> Victim {
        Victim {
            pid,
            at,
            radius: 10,
            freq,
        }
    }

    #[test]
    fn an_npcs_shot_strikes_the_first_player_on_its_path_not_on_its_freq() {
        let vs = vec![
            victim(1, (100, 0), 0),
            victim(2, (50, 0), 0),
            victim(3, (30, 0), 9999),
        ];
        let pr = bullet((0, 0), (120, 0), 9999);
        assert_eq!(strike_victim(&pr, &vs).map(|v| v.pid), Some(2));
        // a graze, outside the circle less the slack, misses
        assert!(strike_victim(&bullet((0, 11), (120, 11), 9999), &vs).is_none());
        assert!(strike_victim(&bullet((0, 10), (120, 10), 9999), &vs).is_some());
        let pids = |s: Vec<Strike>| s.into_iter().map(|s| s.pid).collect::<Vec<_>>();
        assert_eq!(pids(blasted(30, (60, 0), 9999, &vs)), vec![2]);
        assert_eq!(pids(blasted(30, (60, 0), 0, &vs)), Vec::<i64>::new());
    }

    /// A strike on `pid` by a shot passing (0, 0) to (20, 0).
    fn strike_on(pid: i64) -> Strike {
        Strike {
            pid,
            from: (0, 0),
            to: (20, 0),
            reach: 10,
        }
    }

    #[test]
    fn a_position_is_moved_on_by_its_age_never_back_by_a_stamp_ahead() {
        let v = (3000, -1000);
        assert_eq!(placed((0, 0), v, 990, 1000), (30, -10));
        // older than MAX_AGE: a second's worth at most
        assert_eq!(placed((0, 0), v, 500, 1000), (300, -100));
        // stamped a tick or more ahead of now: where it says
        assert_eq!(placed((0, 0), v, 1001, 1000), (0, 0));
        assert_eq!(placed((0, 0), v, 1050, 1000), (0, 0));
        // across the wire clock's wrap
        assert_eq!(placed((0, 0), v, u32::MAX - 9, 0), (30, -10));
    }

    #[test]
    fn a_report_within_the_window_wins_over_an_estimate() {
        let w = u64::from(MAX_AGE);
        let mut e = Estimates::default();
        // unanswered: due once MAX_AGE old, and only once for one hit
        e.struck(strike_on(1), 1000, 1000);
        e.struck(strike_on(1), 1050, 1050);
        assert!(e.due(1000 + w - 1).is_empty());
        assert_eq!(e.due(1000 + w), vec![1]);
        assert!(e.due(1000 + 3 * w).is_empty());
        // a report after it, within the window, drops it
        e.struck(strike_on(2), 2000, 2000);
        e.reported(2, 2000 + w);
        assert!(e.due(2000 + w).is_empty());
        assert!(e.is_empty());
        // and one before it
        e.reported(3, 3000);
        e.struck(strike_on(3), 3000 + w, 3000);
        assert!(e.due(3000 + 2 * w).is_empty());
        // one too long before it doesn't
        e.reported(4, 4000);
        e.struck(strike_on(4), 4000 + w + 1, 4000);
        assert_eq!(e.due(4000 + 2 * w + 1), vec![4]);
    }

    /// The positions that arrive for the moment of a strike decide it: a
    /// player whose stale packet put them in the shot's path, and whose
    /// later packets show they had turned away, isn't hit.
    #[test]
    fn a_strike_the_later_positions_dont_bear_out_is_dropped() {
        let w = u64::from(MAX_AGE);
        let mut e = Estimates::default();
        // pid 1, heading south at 300 px/s, last seen 15 ticks before the
        // shot passed: moved on, that put them on its path at (10, 5)
        e.seen(1, 985, (10, -40), (0, 3000));
        e.struck(strike_on(1), 0, 1000);
        // they had turned back north
        e.seen(1, 1005, (10, -60), (0, -3000));
        assert!(e.due(w).is_empty(), "turned away");
        // pid 2, the same, but still coming on
        e.seen(2, 985, (10, -40), (0, 3000));
        e.struck(strike_on(2), 0, 1000);
        e.seen(2, 1005, (10, 20), (0, 3000));
        assert_eq!(e.due(w), vec![2], "still in its path");
        // pid 3: no packet since: moved on from the last one, in its path
        e.seen(3, 985, (10, -40), (0, 3000));
        e.struck(strike_on(3), 0, 1000);
        assert_eq!(e.due(w), vec![3]);
        // pid 4: a missed first strike doesn't hide a later one that hits
        e.seen(4, 985, (10, -40), (0, 0));
        e.struck(strike_on(4), w, 1000);
        e.seen(4, 1030, (10, 0), (0, 0));
        e.struck(strike_on(4), w + 30, 1030);
        assert!(e.due(2 * w).is_empty(), "40 px off");
        assert_eq!(e.due(2 * w + 30), vec![4]);
    }

    /// A copy with no walls and the default settings.
    fn open_tap() -> Tap {
        Tap::of_grid(Arc::new(TileGrid::new()), ArenaSettings::default())
    }

    /// Who an NPC's shot due east from (1000, 1000) strikes, with a player
    /// at (1100, 1000).
    fn struck_east(tap: &mut Tap) -> Vec<i64> {
        struck_east_at(tap, 1000)
    }

    /// [`struck_east`] at pixel row `y`.
    fn struck_east_at(tap: &mut Tap, y: i16) -> Vec<i64> {
        tap.fire_npc(PlayerId(5), 0, 9999, &shot(1000, y, 10));
        let victims = vec![victim(1, (1100, y.into()), 0)];
        let targets = vec![target(0, (2000, 2000), vec![])];
        let mut struck = Vec::new();
        for _ in 0..200 {
            struck.extend(tap.step(&targets, &victims).struck);
        }
        struck.iter().map(|s| s.pid).collect()
    }

    /// A live brick of team `freq` from tile `(x1, y1)` to `(x2, y2)`, with
    /// id `id`, dropped at tick `start`.
    fn live(id: u16, freq: i16, (x1, y1, x2, y2): (i16, i16, i16, i16), start: u32) -> Brick {
        Brick {
            x1,
            y1,
            x2,
            y2,
            freq,
            brick_id: id,
            start_time: start,
        }
    }

    /// A vertical brick at x tile 65 (pixels 1040-1055), between the NPC's
    /// shot (or a player's) from (1000, 1000) and its target at (1100, 1000).
    const WALL: (i16, i16, i16, i16) = (65, 60, 65, 65);

    /// `live` at server tick `now`, kept 1000 ticks from their starts.
    fn at(live: &[Brick], now: u32) -> LiveBricks<'_> {
        LiveBricks {
            live,
            now,
            lifetime: 1000,
        }
    }

    /// The hit estimates follow the arena's bricks: a brick between an NPC
    /// and a player blocks the shot, and once lifted it doesn't. Another
    /// arena on the same map doesn't see the first arena's brick.
    #[test]
    fn the_copy_follows_the_arenas_bricks() {
        use super::super::super::mapdata::ArenaMap;
        let mut here = ArenaMap::from_bytes(&[]);
        let there = here.clone();
        let mut tap = Tap::of_grid(here.grid.clone(), ArenaSettings::default());
        let mut other = Tap::of_grid(there.grid.clone(), ArenaSettings::default());
        assert_eq!(struck_east(&mut tap), vec![1], "open");

        // team 5's brick, drawn in as the bricks module does
        let brick = [live(0, 5, WALL, 10)];
        here.do_brick(true, 65, 60, 65, 65);
        tap.sync(&here.grid, &at(&brick, 20));
        other.sync(&there.grid, &at(&[], 20));
        assert!(struck_east(&mut tap).is_empty(), "the brick blocks it");
        assert_eq!(struck_east(&mut other), vec![1], "not in the other arena");

        here.do_brick(false, 65, 60, 65, 65);
        tap.sync(&here.grid, &at(&[], 30));
        assert_eq!(struck_east(&mut tap), vec![1], "lifted");
    }

    /// A brick tile another module sets with `set_tile` on a tile no brick
    /// covers reaches the copy, both ways; a listed brick's drawn tiles
    /// still come from the brick list, not the grid (oss-server#672).
    #[test]
    fn an_unlisted_brick_tile_reaches_the_copy() {
        use super::super::super::mapdata::ArenaMap;
        let mut here = ArenaMap::from_bytes(&[]);
        let mut tap = Tap::of_grid(here.grid.clone(), ArenaSettings::default());
        assert_eq!(struck_east(&mut tap), vec![1], "open");

        // set_tile draws the wall's tiles as brick tiles, no brick listed
        for y in 60..=65 {
            here.set_tile(65, y, TILE_BRICK);
        }
        tap.sync(&here.grid, &at(&[], 20));
        assert!(
            struck_east(&mut tap).is_empty(),
            "the unlisted brick tiles block it"
        );
        for y in 60..=65 {
            here.set_tile(65, y, 0);
        }
        tap.sync(&here.grid, &at(&[], 30));
        assert_eq!(struck_east(&mut tap), vec![1], "cleared again");

        // a listed brick of the NPCs' own team: drawn in the grid, but the
        // copy places it by team, so the NPC's shot passes, as today
        let own = [live(0, 9999, WALL, 40)];
        here.do_brick(true, 65, 60, 65, 65);
        tap.sync(&here.grid, &at(&own, 50));
        assert_eq!(struck_east(&mut tap), vec![1], "the NPC's own listed brick");
        // lifted: the grid clears it and the copy holds nothing there
        here.do_brick(false, 65, 60, 65, 65);
        tap.sync(&here.grid, &at(&[], 60));
        assert_eq!(struck_east(&mut tap), vec![1], "lifted");

        // a brick tile set on the shot's row before a brick is dropped over
        // it: the brick's lift clears that tile in the grid, and the copy
        // follows, leaving no wall of its own behind
        here.set_tile(65, 62, TILE_BRICK);
        tap.sync(&here.grid, &at(&[], 70));
        assert!(struck_east(&mut tap).is_empty(), "the set tile blocks it");
        let over = [live(1, 9999, WALL, 80)];
        here.do_brick(true, 65, 60, 65, 65);
        tap.sync(&here.grid, &at(&over, 90));
        here.do_brick(false, 65, 60, 65, 65);
        assert_eq!(
            here.grid.get(65_u32, 62_u32),
            0,
            "the lift cleared it in the grid"
        );
        tap.sync(&here.grid, &at(&[], 100));
        assert_eq!(
            struck_east(&mut tap),
            vec![1],
            "no stale wall after the lift"
        );
    }

    /// `listed_brick_at` covers the tiles `brick_cells` lays a brick on,
    /// and no others.
    #[test]
    fn a_listed_brick_covers_the_cells_brick_cells_gives() {
        let shapes = [
            (5, 60, 5, 65),
            (10, 7, 14, 7),
            (3, 3, 3, 3),
            (9, 5, 9, 2),
            (8, 4, 2, 4),
            (1, 1, 4, 6),
        ];
        for (x1, y1, x2, y2) in shapes {
            let b = [live(0, 0, (x1, y1, x2, y2), 0)];
            let list = at(&b, 0);
            let cells: std::collections::HashSet<(i32, i32)> =
                brick_cells(x1.into(), y1.into(), x2.into(), y2.into()).collect();
            for x in 0..20 {
                for y in 0..70 {
                    assert_eq!(
                        listed_brick_at(&list, x, y),
                        cells.contains(&(x, y)),
                        "{x1},{y1},{x2},{y2} at {x},{y}"
                    );
                }
            }
        }
    }

    /// Whether a player's shot due east from (1000, 1000), `age` ticks old,
    /// hits the NPC at (1100, 1000), fired in the arena whose grid is
    /// `grid`. Nothing syncs the copy but [`Tap::fire`].
    fn player_hits_east(
        tap: &mut Tap,
        grid: &Arc<TileGrid>,
        bricks: &LiveBricks,
        age: u32,
    ) -> bool {
        player_on_hits_east(tap, grid, bricks, 0, age)
    }

    /// [`player_hits_east`] for a player on `freq`.
    fn player_on_hits_east(
        tap: &mut Tap,
        grid: &Arc<TileGrid>,
        bricks: &LiveBricks,
        freq: u16,
        age: u32,
    ) -> bool {
        tap.fire(
            grid,
            bricks,
            PlayerId(7),
            0,
            freq,
            &shot(1000, 1000, 10),
            age,
        );
        let targets = vec![target(0, (1100, 1000), vec![])];
        let mut hits = Vec::new();
        for _ in 0..200 {
            if tap.in_flight() == 0 {
                break;
            }
            // the step's own sync is the caller's, in `step_world`
            hits.extend(tap.step(&targets, &[]).hits);
        }
        !hits.is_empty()
    }

    /// A player's shot, flown over its packet's age as it is fired, meets
    /// the arena's bricks as they are, though nothing was in flight when
    /// they changed: a new brick stops it, a lifted one doesn't.
    #[test]
    fn an_aged_shot_meets_the_arenas_bricks_as_they_are() {
        use super::super::super::mapdata::ArenaMap;
        let mut m = ArenaMap::from_bytes(&[]);
        let mut tap = Tap::of_grid(m.grid.clone(), ArenaSettings::default());
        assert!(player_hits_east(&mut tap, &m.grid, &at(&[], 0), 30), "open");
        // the brick is 40 px out: a 30-tick-old shot has passed it
        let brick = [live(0, 5, WALL, 10)];
        m.do_brick(true, 65, 60, 65, 65);
        assert!(
            !player_hits_east(&mut tap, &m.grid, &at(&brick, 20), 30),
            "a new brick stops it"
        );
        m.do_brick(false, 65, 60, 65, 65);
        assert!(
            player_hits_east(&mut tap, &m.grid, &at(&[], 30), 30),
            "a lifted brick doesn't"
        );
    }

    /// An empty copy, as of an arena whose grid has no bricks drawn in
    /// (`Brick:CountBricksAsWalls = 0`, or before any brick).
    fn open() -> (Tap, Arc<TileGrid>) {
        let grid = Arc::new(TileGrid::new());
        (Tap::of_grid(grid.clone(), ArenaSettings::default()), grid)
    }

    /// A brick lets its own team's shots through in the copy, as on
    /// clients, and stops another team's: a player's shot through their
    /// team's brick reaches the NPC behind it, and an NPC's through its
    /// frequency's brick reaches the player. The arena's grid need not have
    /// the brick drawn in: with `Brick:CountBricksAsWalls = 0` it doesn't,
    /// and clients still have it.
    #[test]
    fn a_brick_lets_its_own_team_through_in_the_copy() {
        let team_one = [live(0, 1, WALL, 10)];
        let (mut tap, grid) = open();
        assert!(
            player_on_hits_east(&mut tap, &grid, &at(&team_one, 20), 1, 0),
            "through its own team's brick"
        );
        assert!(
            !player_on_hits_east(&mut tap, &grid, &at(&team_one, 20), 2, 0),
            "another team's stops it"
        );
        // the NPC's shots, from frequency 9999 (see `struck_east`)
        let npcs = [live(0, 9999, WALL, 10)];
        let (mut tap, grid) = open();
        tap.sync(&grid, &at(&npcs, 20));
        assert_eq!(struck_east(&mut tap), vec![1], "the NPC's own brick");
        // and the copy doesn't age its bricks out by its own clock
        let targets = vec![target(0, (2000, 2000), vec![])];
        for _ in 0..13_000 {
            tap.step(&targets, &[]);
        }
        let (mut tap, grid) = open();
        tap.sync(&grid, &at(&team_one, 20));
        for _ in 0..13_000 {
            tap.step(&targets, &[]);
        }
        assert!(struck_east(&mut tap).is_empty(), "past oss-sim's BrickTime");
    }

    /// Two bricks on the same tiles: the older takes them, as on clients,
    /// and when it expires they are empty, though the newer one still
    /// covers them, however late the copy first sees them.
    #[test]
    fn of_two_bricks_on_a_tile_the_older_has_it_and_leaves_it_empty() {
        let both = [live(0, 1, WALL, 10), live(1, 9999, WALL, 500)];
        let (mut tap, grid) = open();
        tap.sync(&grid, &at(&both, 600));
        assert!(struck_east(&mut tap).is_empty(), "the older brick's team");
        // tick 1010: the older is past its 1000 ticks, the newer isn't; the
        // server hasn't let the older go yet, so it is still listed
        tap.sync(&grid, &at(&both, 1010));
        assert_eq!(struck_east(&mut tap), vec![1], "empty after the older");
        assert!(
            player_on_hits_east(&mut tap, &grid, &at(&both, 1010), 2, 0),
            "and another team's shot passes"
        );
        // a copy that first syncs at 1010
        let (mut tap, grid) = open();
        tap.sync(&grid, &at(&both, 1010));
        assert_eq!(struck_east(&mut tap), vec![1], "empty, first seen late");
        // one that saw the older alone at 20, and both only at 1010
        let (mut tap, grid) = open();
        tap.sync(&grid, &at(&both[..1], 20));
        tap.sync(&grid, &at(&both, 1010));
        assert_eq!(struck_east(&mut tap), vec![1], "empty, the newer seen late");
        // and once the server lets the older go, the tile stays empty
        tap.sync(&grid, &at(&both[1..], 1030));
        assert!(
            player_on_hits_east(&mut tap, &grid, &at(&both[1..], 1030), 2, 0),
            "empty after the server lets it go"
        );
        // a brick that arrives after the older expired takes the tile
        let later = [live(0, 1, WALL, 10), live(1, 9999, WALL, 1500)];
        let (mut tap, grid) = open();
        tap.sync(&grid, &at(&later[..1], 20));
        tap.sync(&grid, &at(&later[1..], 1600));
        assert_eq!(struck_east(&mut tap), vec![1], "the later brick's");
        assert!(
            !player_on_hits_east(&mut tap, &grid, &at(&later[1..], 1600), 2, 0),
            "and a wall to team 2"
        );
    }

    /// A brick keeps the tiles it took when it arrived, and only those: a
    /// newer one it found already holding a tile never holds it, so a
    /// third that arrives once the first expired takes it, though the
    /// copy has long forgotten the first.
    #[test]
    fn a_brick_holds_only_the_tiles_it_took_when_it_arrived() {
        let h = live(0, 5, WALL, 10);
        let b = live(1, 9999, WALL, 900);
        let c = live(2, 1, WALL, 1100);
        let (mut tap, grid) = open();
        tap.sync(&grid, &at(&[h], 20));
        tap.sync(&grid, &at(&[h, b], 900));
        tap.sync(&grid, &at(&[b, c], 1100));
        tap.sync(&grid, &at(&[c], 2050));
        assert!(struck_east(&mut tap).is_empty(), "the third brick's wall");
        assert!(
            player_on_hits_east(&mut tap, &grid, &at(&[c], 2050), 1, 0),
            "its own team passes"
        );
    }

    /// A brick longer than 64 tiles holds all its tiles: a shot at its
    /// 101st blocks, when it arrives, after the copy works its bricks out
    /// again, and after a lift places it again.
    #[test]
    fn a_long_brick_holds_every_tile() {
        // x tile 65 from y 0 to 200: pixel row 1608 is tile 100
        let long = live(0, 1, (65, 0, 65, 200), 10);
        let other = live(1, 5, (20, 20, 20, 22), 20);
        let (mut tap, grid) = open();
        tap.sync(&grid, &at(&[long], 30));
        assert!(struck_east_at(&mut tap, 1608).is_empty(), "when it arrives");
        tap.sync(&grid, &at(&[long, other], 40));
        assert!(
            struck_east_at(&mut tap, 1608).is_empty(),
            "worked out again"
        );
        tap.sync(&grid, &at(&[long], 50));
        assert!(struck_east_at(&mut tap, 1608).is_empty(), "placed again");
        assert_eq!(struck_east_at(&mut tap, 3400), vec![1], "past its end");
    }

    /// Lifting a brick early makes clients place the rest again at once,
    /// oldest first: the newer of two bricks on a tile then takes it, when
    /// the older is lifted, whenever the copy last synced.
    #[test]
    fn a_lifted_brick_leaves_its_tiles_to_the_rest_placed_again() {
        let both = [live(0, 1, WALL, 10), live(1, 9999, WALL, 500)];
        let newer = [both[1]];
        let (mut tap, grid) = open();
        tap.sync(&grid, &at(&both, 600));
        tap.sync(&grid, &at(&newer, 700));
        assert_eq!(struck_east(&mut tap), vec![1], "placed again: the newer's");
        assert!(
            !player_on_hits_east(&mut tap, &grid, &at(&newer, 700), 2, 0),
            "and a wall to team 2"
        );
        // last synced at 20 with the older alone: the newer dropped, and
        // the older was lifted, before the next sync
        let (mut tap, grid) = open();
        tap.sync(&grid, &at(&both[..1], 20));
        tap.sync(&grid, &at(&newer, 700));
        assert_eq!(struck_east(&mut tap), vec![1], "the newer's, synced late");
        // two placed again at once: the older of them holds the tile
        let three = [
            live(0, 5, (65, 70, 65, 72), 10),
            live(1, 1, WALL, 100),
            live(2, 9999, WALL, 500),
        ];
        let (mut tap, grid) = open();
        tap.sync(&grid, &at(&three, 600));
        tap.sync(&grid, &at(&three[1..], 700));
        assert!(struck_east(&mut tap).is_empty(), "team 1's, placed first");
        // an older one placed again past its time (the server keeps it a
        // few ticks more) holds the tile from the newer until it expires
        let three = [
            live(0, 1, WALL, 10),
            live(1, 9999, WALL, 500),
            live(2, 5, (65, 70, 65, 72), 600),
        ];
        let (mut tap, grid) = open();
        tap.sync(&grid, &at(&three, 700));
        tap.sync(&grid, &at(&three[..2], 1015));
        assert!(
            player_on_hits_east(&mut tap, &grid, &at(&three[..2], 1015), 2, 0),
            "empty: the newer was placed on a held tile"
        );
    }

    /// A brick past `Brick:BrickTime` is gone from the copy, as from
    /// clients, though the server still lists it until its next brick
    /// event.
    #[test]
    fn a_brick_past_its_time_is_gone_though_the_server_still_lists_it() {
        let brick = [live(0, 5, WALL, 10)];
        let (mut tap, grid) = open();
        tap.sync(&grid, &at(&brick, 500));
        assert!(struck_east(&mut tap).is_empty(), "in its time");
        tap.sync(&grid, &at(&brick, 1010));
        assert_eq!(struck_east(&mut tap), vec![1], "past it");
        // a copy made after its time doesn't place it
        let (mut tap, grid) = open();
        tap.sync(&grid, &at(&brick, 1010));
        assert_eq!(struck_east(&mut tap), vec![1], "never placed");
    }

    /// A copy made from a grid the bricks are already drawn in places them
    /// as clients do. A tile the map itself has as a brick tile is the
    /// map's: a brick over it doesn't give it a team, so it stops every
    /// shot, the brick's own team's too.
    #[test]
    fn a_copy_made_with_bricks_in_places_them_and_leaves_the_map_s_own() {
        use super::super::super::mapdata::ArenaMap;
        use oss_formats::{Level, TileEntry};
        // the map's own brick tile at (65, 62), on the wall's line
        let level = Level {
            tiles: vec![TileEntry {
                x: 65,
                y: 62,
                tile: TILE_BRICK,
            }],
            ..Level::default()
        };
        let mut m = ArenaMap::from_bytes(&level.to_bytes());
        // the NPC's brick across it, drawn in as the bricks module does
        let npcs = [live(0, 9999, WALL, 10)];
        m.do_brick(true, 65, 60, 65, 65);
        let mut tap = Tap::of_grid(m.grid.clone(), ArenaSettings::default());
        tap.take_bricks_out(&at(&npcs, 20), |x, y| m.base_tile(x, y));
        tap.place_bricks(&at(&npcs, 20));
        assert!(
            struck_east(&mut tap).is_empty(),
            "the map's own tile stops it"
        );
        // without the map's tile the same brick lets the NPC's shot through
        let mut m = ArenaMap::from_bytes(&[]);
        m.do_brick(true, 65, 60, 65, 65);
        let mut tap = Tap::of_grid(m.grid.clone(), ArenaSettings::default());
        tap.take_bricks_out(&at(&npcs, 20), |x, y| m.base_tile(x, y));
        tap.place_bricks(&at(&npcs, 20));
        assert_eq!(struck_east(&mut tap), vec![1], "its own brick");
    }

    fn shot(x: i16, y: i16, rotation: i8) -> C2SPosition {
        let mut weapon = oss_proto::position::WeaponInfo(0);
        weapon.set_kind(weapon_type::BULLET);
        C2SPosition {
            x,
            y,
            rotation,
            weapon,
            time: 0,
            energy: 1000,
            ..Default::default()
        }
    }

    /// NPCs' shots are told by the projectile: once an NPC's fake is gone
    /// and a real player has its pid, that player's shots hit NPCs and
    /// strike no one.
    #[test]
    fn a_real_player_given_a_freed_npc_pid_shoots_as_a_player() {
        let mut tap = open_tap();
        let pid = PlayerId(5);
        // the NPC's shot, due east
        tap.fire_npc(pid, 0, 9999, &shot(1000, 1000, 10));
        let victims = vec![victim(1, (1100, 1000), 0)];
        let targets = vec![target(0, (1100, 1000), vec![])];
        let mut struck = Vec::new();
        for _ in 0..200 {
            struck.extend(tap.step(&targets, &victims).struck);
        }
        assert_eq!(struck.iter().map(|s| s.pid).collect::<Vec<_>>(), vec![1]);
        // the fake is freed and a real player gets pid 5
        tap.fire_at(pid, 0, 0, &shot(1000, 1200, 10), 0);
        let victims = vec![victim(1, (1100, 1200), 1)];
        let targets = vec![target(0, (1100, 1200), vec![])];
        let (mut struck, mut hits) = (Vec::new(), Vec::new());
        for _ in 0..200 {
            let s = tap.step(&targets, &victims);
            struck.extend(s.struck);
            hits.extend(s.hits);
        }
        assert!(struck.is_empty(), "{struck:?}");
        assert_eq!(hits.iter().map(|h| h.pid).collect::<Vec<_>>(), vec![5]);
    }

    #[test]
    fn a_path_strikes_the_first_npc_and_its_part() {
        let ts = vec![
            target(0, (100, 0), vec![]),
            target(1, (50, 0), vec![("eye".into(), (0, -20), 6)]),
        ];
        let (t, part) = strike(&bullet((0, 0), (120, 0), 0), &ts).unwrap();
        assert_eq!((t.npc, part), (1, None));
        let (t, part) = strike(&bullet((0, -20), (120, -20), 0), &ts).unwrap();
        assert_eq!((t.npc, part.as_deref()), (1, Some("eye")));
        assert!(strike(&bullet((0, 40), (120, 40), 0), &ts).is_none());
        // its own frequency passes through
        assert!(strike(&bullet((0, 0), (120, 0), 9999), &ts).is_none());
    }
}
