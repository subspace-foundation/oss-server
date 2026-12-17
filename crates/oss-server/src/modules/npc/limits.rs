//! The npc module's limits and settings, read from config (`[Npc]`).
//!
//! The zone-wide ones (`MaxPerZone`, `MaxNpcFake`) come from the zone's
//! global config, the rest from the arena's. A value outside its range is
//! clamped into it, with a warning.
//!
//! The arena's values for its NPC pack's settings are in the section named
//! after the pack, `[<pack id>]` ([`pack_section`]), as a module's are in
//! the section named after the module.

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use oss_npc::engine::{Room, SpawnFrom};

use crate::arena::ArenaId;
use crate::clientset::names::SHIP_NAMES;
use crate::config::ConfigFile;

/// The config section.
pub const SECTION: &str = "Npc";

/// Engine ticks between the NPC positions the engine reports: 20 a second,
/// the most `PositionHz` allows, so a change to `PositionHz` applies at once.
pub const SAMPLE_EVERY: i64 = 5;

/// How long an arena's NPC world outlives its last NPC: 60 s.
pub const TEARDOWN_TICKS: u64 = 6000;

/// The zone's NPC limits (the NPC system design §8.3), each with its range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// NPCs alive in one arena (1–64, default 24).
    pub max_per_arena: i64,
    /// NPCs alive in the zone (1–256, default 64).
    pub max_per_zone: i64,
    /// Fake players NPCs use in the zone, bodies and emitters (1–256,
    /// default 96).
    pub max_npc_fake: i64,
    /// Places kept for prominent NPCs (0–8, default 2): the last places
    /// under whichever limit binds, the arena's or the zone's, go to the
    /// engine's spawns and spawn lines only for NPCs of prominence
    /// [`BOSS_PROMINENCE`] and above ([`Places`]). A staff spawn is a
    /// deliberate choice: it may take them, and obeys only the limits.
    pub boss_reserve: i64,
    /// Projectiles one NPC may fire in a second (1–200, default 60).
    pub emits_per_npc: i64,
    /// Projectiles an arena's NPCs may fire in a second (1–1000, default
    /// 160).
    pub emits_per_arena: i64,
    /// Positions sent for an NPC a second, at most (10–20, default 10).
    pub position_hz: i64,
    /// How far, in pixels, players are tracked for NPCs (256–4096, default
    /// 1500); used with combat inputs.
    pub track_px: i64,
    /// A fingerprint of the arena's [`pack_section`], which the world is
    /// built with, to tell when they changed.
    pub settings: u64,
}

/// One `[Npc]` key: its name, default and range.
struct Key(&'static str, i64, i64, i64);

const MAX_PER_ARENA: Key = Key("MaxPerArena", 24, 1, 64);
const MAX_PER_ZONE: Key = Key("MaxPerZone", 64, 1, 256);
const MAX_NPC_FAKE: Key = Key("MaxNpcFake", 96, 1, 256);
const BOSS_RESERVE: Key = Key("BossReserve", 2, 0, 8);
const EMITS_PER_NPC: Key = Key("EmitsPerNpc", 60, 1, 200);
const EMITS_PER_ARENA: Key = Key("EmitsPerArena", 160, 1, 1000);
const POSITION_HZ: Key = Key("PositionHz", 10, 10, 20);
const TRACK_PX: Key = Key("TrackPx", 1500, 256, 4096);

fn read_key(cfg: &ConfigFile, k: &Key) -> i64 {
    let Key(name, def, lo, hi) = *k;
    let v = i64::from(cfg.get_int(SECTION, name, def as i32));
    if !(lo..=hi).contains(&v) {
        tracing::warn!(target: "npc", "{SECTION}:{name} = {v} is outside {lo}-{hi}; {} used", v.clamp(lo, hi));
    }
    v.clamp(lo, hi)
}

impl Limits {
    /// The limits for an arena: zone-wide keys from `global`, the others
    /// from `arena`.
    pub fn read(global: &ConfigFile, arena: &ConfigFile) -> Limits {
        Limits {
            max_per_arena: read_key(arena, &MAX_PER_ARENA),
            max_per_zone: read_key(global, &MAX_PER_ZONE),
            max_npc_fake: read_key(global, &MAX_NPC_FAKE),
            boss_reserve: read_key(arena, &BOSS_RESERVE),
            emits_per_npc: read_key(arena, &EMITS_PER_NPC),
            emits_per_arena: read_key(arena, &EMITS_PER_ARENA),
            position_hz: read_key(arena, &POSITION_HZ),
            track_px: read_key(arena, &TRACK_PX),
            settings: fingerprint(&pack_section(arena)),
        }
    }

    /// The limits and settings the world is built with, to tell when they
    /// changed. `MaxPerArena` and `MaxPerZone` are among them, so a change
    /// to either rebuilds the world, though the module applies them itself
    /// ([`Limits::engine`]).
    pub fn engine_key(&self) -> (i64, i64, i64, i64, u64) {
        (
            self.max_per_arena,
            self.max_per_zone,
            self.emits_per_npc,
            self.emits_per_arena,
            self.settings,
        )
    }

    /// The limits as the engine takes them. Its NPC limits are the most
    /// either may be: the module bounds its spawns itself, across the zone,
    /// with the room it gives it each tick ([`Places`]), so a spawn it
    /// refuses waits for room rather than being refused outright.
    pub fn engine(&self) -> oss_npc::engine::ZoneLimits {
        oss_npc::engine::ZoneLimits {
            max_per_arena: MAX_PER_ARENA.3,
            max_per_zone: MAX_PER_ZONE.3,
            emits_per_npc: self.emits_per_npc,
            emits_per_arena: self.emits_per_arena,
        }
    }
}

/// The zone's `MaxPerZone`, clamped into its range without the warning
/// [`Limits::read`] gives, as it is read every tick.
pub fn max_per_zone(global: &ConfigFile) -> i64 {
    let Key(name, def, lo, hi) = MAX_PER_ZONE;
    i64::from(global.get_int(SECTION, name, def as i32)).clamp(lo, hi)
}

/// The least prominence that may take a place of the boss reserve.
pub const BOSS_PROMINENCE: i64 = 3;

/// A spawn waiting for room, in the zone's spawn queue.
#[derive(Debug, Clone, PartialEq)]
pub struct Queued {
    /// Its arena.
    pub arena: ArenaId,
    /// The NPC's id.
    pub id: String,
    /// Its prominence, for the boss reserve.
    pub prominence: i64,
    /// What asks for it.
    pub from: Asker,
    /// The zone tick it was last listed refused, for a spawner's entry.
    pub seen: u64,
    /// The ticks between its last two listings: a spawner's retry period,
    /// once seen.
    pub every: Option<u64>,
}

/// The most entries the queue keeps for staff spawns asked to wait.
pub const MAX_STAFF_QUEUED: usize = 64;

/// What a queued spawn is for.
#[derive(Debug, Clone, PartialEq)]
pub enum Asker {
    /// One of the world's own: a spawner or an encounter's respawn, which
    /// the engine tries again itself.
    Engine(SpawnFrom),
    /// A spawn line or a staff spawn asked to wait, which the module makes
    /// when its place comes: at (`x`, `y`) pixels, with these parameters.
    Host {
        /// Where, in pixels.
        at: (i64, i64),
        /// Its parameters, key and value.
        params: Vec<(String, String)>,
        /// A staff spawn's, which may take the boss reserve; otherwise a
        /// spawn line's.
        staff: bool,
    },
}

/// The places for spawns, across the zone, for one tick.
///
/// The queue goes first, in order: each entry takes a place if its arena
/// and the zone both have one, outside the boss reserve unless it is
/// prominent or a staff spawn. An entry that can't is passed over, so an ordinary spawn
/// waiting in a full arena, or for the reserve, doesn't hold up one that
/// can go. What is left is each arena's open places, for spawns that
/// aren't queued, shared with the other arenas as they step.
#[derive(Debug, Clone, Default)]
pub struct Places {
    zone: i64,
    arenas: BTreeMap<ArenaId, (i64, i64)>,
}

impl Places {
    /// `max_zone` places in the zone, less `arenas`' living NPCs; each
    /// arena given as (arena, its `MaxPerArena`, its living NPCs, its
    /// `BossReserve`).
    pub fn new(
        max_zone: i64,
        arenas: impl IntoIterator<Item = (ArenaId, i64, i64, i64)>,
    ) -> Places {
        let mut zone = max_zone;
        let arenas = arenas
            .into_iter()
            .map(|(a, max, alive, reserve)| {
                zone -= alive;
                (a, (max - alive, reserve))
            })
            .collect();
        Places { zone, arenas }
    }

    /// Gives places to the queue's entries, in order: whether each got
    /// one.
    pub fn grant(&mut self, queue: &[Queued]) -> Vec<bool> {
        queue
            .iter()
            .map(|e| {
                let Some((free, reserve)) = self.arenas.get_mut(&e.arena) else {
                    return false;
                };
                let room = (*free).min(self.zone);
                let staff = matches!(e.from, Asker::Host { staff: true, .. });
                let need = if staff || e.prominence >= BOSS_PROMINENCE {
                    1
                } else {
                    *reserve + 1
                };
                let ok = room >= need;
                if ok {
                    *free -= 1;
                    self.zone -= 1;
                }
                ok
            })
            .collect()
    }

    /// `arena`'s room for a step or a spawn now, with `grants` for its
    /// queued spawns: its open places, or none when only the reserve is
    /// left and then the reserve for prominent NPCs. While ordinary
    /// spawns may take a place, the reserve waits for the next room.
    pub fn room(&self, arena: ArenaId, grants: Vec<SpawnFrom>) -> Room {
        let (free, reserve) = self.arenas.get(&arena).copied().unwrap_or((0, 0));
        let open = free.min(self.zone).max(0);
        let (open, min_prominence) = if open > reserve {
            (open - reserve, 0)
        } else {
            (open, BOSS_PROMINENCE)
        };
        Room {
            grants,
            open: usize::try_from(open).unwrap_or(0),
            min_prominence,
        }
    }

    /// `arena`'s room for a staff spawn now: every place left once the
    /// queue has its own, the boss reserve's too.
    pub fn staff_room(&self, arena: ArenaId) -> Room {
        let (free, _) = self.arenas.get(&arena).copied().unwrap_or((0, 0));
        Room::open(usize::try_from(free.min(self.zone)).unwrap_or(0))
    }

    /// Notes that `arena`'s living NPCs went from `before` to `after` over
    /// its step, of which `granted` came from its grants (already counted).
    pub fn stepped(&mut self, arena: ArenaId, before: i64, after: i64, granted: i64) {
        let more = after - before - granted;
        self.zone -= more;
        if let Some((free, _)) = self.arenas.get_mut(&arena) {
            *free -= more;
        }
    }
}

/// The arena's values for its NPC pack's settings: the section named after
/// the pack (the first of `[Npc] Packs`), key as written → text. A pack
/// whose id is [`FALLBACK_PACK_ID`](super::dialogue::FALLBACK_PACK_ID) (its
/// directory isn't a pack id, or is `npc`) has none: that section is
/// `[Npc]`, the module's own.
pub fn pack_section(arena: &ConfigFile) -> BTreeMap<String, String> {
    let id = super::dialogue::pack_id(&packs(arena));
    if id.eq_ignore_ascii_case(SECTION) {
        return BTreeMap::new();
    }
    arena
        .iter()
        .filter_map(|(k, v)| {
            let (section, key) = k.split_once(':')?;
            section
                .eq_ignore_ascii_case(&id)
                .then(|| (key.to_owned(), v.to_owned()))
        })
        .collect()
}

/// The same for the same section, keys in any case.
fn fingerprint(section: &BTreeMap<String, String>) -> u64 {
    let mut h = DefaultHasher::new();
    let lower: BTreeMap<String, &str> = section
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.as_str()))
        .collect();
    lower.hash(&mut h);
    h.finish()
}

/// `[Npc] ReservedShips`: ship names or numbers 1–8, separated by commas or
/// spaces. Unknown entries are skipped with a warning.
pub fn reserved_ships(arena: &ConfigFile) -> [bool; 8] {
    let mut out = [false; 8];
    let Some(text) = arena.get(SECTION, "ReservedShips") else {
        return out;
    };
    for word in text
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|w| !w.is_empty())
    {
        let ship = match word.parse::<usize>() {
            Ok(n) if (1..=8).contains(&n) => Some(n - 1),
            _ => SHIP_NAMES.iter().position(|s| s.eq_ignore_ascii_case(word)),
        };
        match ship {
            Some(s) => out[s] = true,
            None => {
                tracing::warn!(target: "npc", "{SECTION}:ReservedShips: {word:?} is no ship; skipped")
            }
        }
    }
    out
}

/// `[Npc] Packs`: the pack directories, relative to the zone's directory.
pub fn packs(arena: &ConfigFile) -> Vec<String> {
    arena
        .get(SECTION, "Packs")
        .map(|t| t.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// One `[Npc] SpawnN` line: `<npc id> <x> <y> [key=value ...]`, in pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct SpawnLine {
    /// The NPC's id.
    pub id: String,
    /// Where, in pixels.
    pub at: (i64, i64),
    /// Its spawn parameters; numbers are read as numbers.
    pub params: Vec<(String, String)>,
}

/// `[Npc] Spawn1` .. `SpawnN`, up to the first missing number. A line that
/// doesn't read is skipped with a warning.
pub fn spawn_lines(arena: &ConfigFile) -> Vec<SpawnLine> {
    let mut out = Vec::new();
    for n in 1.. {
        let key = format!("Spawn{n}");
        let Some(text) = arena.get(SECTION, &key) else {
            break;
        };
        match parse_spawn(text) {
            Some(l) => out.push(l),
            None => {
                tracing::warn!(target: "npc", "{SECTION}:{key}: expected <npc id> <x> <y> [key=value ...]; skipped")
            }
        }
    }
    out
}

fn parse_spawn(text: &str) -> Option<SpawnLine> {
    let mut words = text.split_whitespace();
    let id = words.next()?.to_owned();
    let x = words.next()?.parse().ok()?;
    let y = words.next()?.parse().ok()?;
    let params = words
        .map(|w| w.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned())))
        .collect::<Option<Vec<_>>>()?;
    Some(SpawnLine {
        id,
        at: (x, y),
        params,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_default_and_clamp() {
        let empty = ConfigFile::from_text("");
        let l = Limits::read(&empty, &empty);
        assert_eq!(
            (
                l.max_per_arena,
                l.max_per_zone,
                l.max_npc_fake,
                l.position_hz
            ),
            (24, 64, 96, 10)
        );
        let arena = ConfigFile::from_text("[Npc]\nMaxPerArena = 500\nPositionHz = 1\n");
        let l = Limits::read(&empty, &arena);
        assert_eq!((l.max_per_arena, l.position_hz), (64, 10));
    }

    #[test]
    fn the_pack_s_section_rebuilds_and_the_npc_section_does_not() {
        let empty = ConfigFile::from_text("");
        let key = |text: &str| Limits::read(&empty, &ConfigFile::from_text(text)).engine_key();
        let base = "[Npc]\nPacks = packs/yard.npcs\nPositionHz = 10\n[yard.npcs]\nOgreHp = 2000\n";
        // a value of the pack's changes; a respelt key or a non-engine limit doesn't
        assert_ne!(key(base), key(&base.replace("2000", "3000")));
        assert_eq!(key(base), key(&base.replace("OgreHp", "ogrehp")));
        assert_eq!(
            key(base),
            key(&base.replace("PositionHz = 10", "PositionHz = 20"))
        );
        assert_eq!(
            pack_section(&ConfigFile::from_text(base)),
            BTreeMap::from([("OgreHp".to_owned(), "2000".to_owned())])
        );
        // a pack whose id falls back to `npc` has no section: not `[Npc]`
        for packs in ["packs/Yard", "packs/npc"] {
            let cfg = format!("[Npc]\nPacks = {packs}\nPositionHz = 10\nTrackPx = 50\n");
            assert!(
                pack_section(&ConfigFile::from_text(&cfg)).is_empty(),
                "{packs}"
            );
            assert_eq!(
                key(&cfg),
                key(&cfg.replace("PositionHz = 10", "PositionHz = 20"))
            );
        }
    }

    #[test]
    fn reserved_ships_read_names_and_numbers() {
        let cfg = ConfigFile::from_text("[Npc]\nReservedShips = Warbird, 3 shark, nine\n");
        assert_eq!(
            reserved_ships(&cfg),
            [true, false, true, false, false, false, false, true]
        );
    }

    #[test]
    fn spawn_lines_read_in_order() {
        let cfg = ConfigFile::from_text(
            "[Npc]\nSpawn1 = drone 100 200\nSpawn2 = boss 1 2 tier=3 room=north\nSpawn4 = x 1 1\n",
        );
        let l = spawn_lines(&cfg);
        assert_eq!(l.len(), 2);
        assert_eq!(l[1].id, "boss");
        assert_eq!(l[1].params[1], ("room".to_string(), "north".to_string()));
        let bad = ConfigFile::from_text("[Npc]\nSpawn1 = drone 1\nSpawn2 = d 1 1\n");
        assert_eq!(spawn_lines(&bad).len(), 1);
    }

    fn drone(arena: u32, from: SpawnFrom) -> Queued {
        Queued {
            arena: ArenaId(arena),
            id: "drone".into(),
            prominence: 0,
            from: Asker::Engine(from),
            seen: 0,
            every: None,
        }
    }

    fn tyrant(arena: u32) -> Queued {
        Queued {
            prominence: BOSS_PROMINENCE,
            id: "tyrant".into(),
            ..drone(arena, SpawnFrom::Respawn(9))
        }
    }

    #[test]
    fn the_queue_goes_first_in_order_and_what_cannot_go_is_passed_over() {
        // the zone has 2 places; arena 1 is full
        let mut p = Places::new(5, [(ArenaId(0), 10, 2, 0), (ArenaId(1), 1, 1, 0)]);
        let q = [
            drone(1, SpawnFrom::Spawner(0)),
            drone(0, SpawnFrom::Spawner(0)),
            drone(0, SpawnFrom::Spawner(1)),
            drone(0, SpawnFrom::Spawner(2)),
        ];
        assert_eq!(p.grant(&q), vec![false, true, true, false]);
        // nothing is left for spawns that aren't queued
        assert_eq!(p.room(ArenaId(0), vec![]).open, 0);
    }

    #[test]
    fn the_reserve_is_kept_at_whichever_limit_binds() {
        // the arena binds: 3 places there, 1 kept
        let arena = Places::new(64, [(ArenaId(0), 3, 0, 1)]);
        // the zone binds: 3 places in the zone, 1 kept
        let zone = Places::new(3, [(ArenaId(0), 24, 0, 1)]);
        for p in [arena, zone] {
            let r = p.room(ArenaId(0), vec![]);
            assert_eq!((r.open, r.min_prominence), (2, 0));
            let mut p = p.clone();
            let q = [
                drone(0, SpawnFrom::Spawner(0)),
                drone(0, SpawnFrom::Spawner(1)),
                drone(0, SpawnFrom::Spawner(2)),
                tyrant(0),
            ];
            // two drones, not the third; the tyrant takes the reserve
            assert_eq!(p.grant(&q), vec![true, true, false, true]);
            let r = p.room(ArenaId(0), vec![]);
            assert_eq!((r.open, r.min_prominence), (0, BOSS_PROMINENCE));
        }
        // only the reserve left: open to prominent NPCs only
        let p = Places::new(3, [(ArenaId(0), 24, 2, 1)]);
        let r = p.room(ArenaId(0), vec![]);
        assert_eq!((r.open, r.min_prominence), (1, BOSS_PROMINENCE));
    }

    #[test]
    fn an_arena_s_step_spends_the_zone_s_places_for_the_next() {
        let mut p = Places::new(4, [(ArenaId(0), 10, 0, 0), (ArenaId(1), 10, 0, 0)]);
        assert_eq!(p.room(ArenaId(1), vec![]).open, 4);
        // arena 0 spawned 3, one of them granted
        p.grant(&[drone(0, SpawnFrom::Spawner(0))]);
        p.stepped(ArenaId(0), 0, 3, 1);
        assert_eq!(p.room(ArenaId(1), vec![]).open, 1);
        // a death frees a place
        p.stepped(ArenaId(0), 3, 2, 0);
        assert_eq!(p.room(ArenaId(1), vec![]).open, 2);
    }
}
