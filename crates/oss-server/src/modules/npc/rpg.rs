//! The RPG layer (module `rpg`): players' lasting experience, levels, flags
//! and standing in NPC packs, kept in the zone's persist database through
//! [`store`], and provided to the NPC module as its
//! [`Progression`].
//!
//! - **Per pack.** Each arena with `[Npc] Packs` runs one pack, whose id is
//!   [`dialogue::pack_id`]. A player's experience and flags belong to that
//!   pack, at the scope its `feature.toml` names with the top-level key
//!   `progress`: `"zone"` (the default: one record in the whole zone) or
//!   `"arena"` (one per arena group, as persist groups arenas). Any other
//!   value is warned about and read as `"zone"`. Standing is always the
//!   zone's, kept under `<pack id>/<faction>`.
//! - **Experience.** The NPC engine's `xp` events (a kill's share, already
//!   scaled by `XpScale`, and dialogue's `give_xp`) add to the record.
//!   Nothing is given to fake players or the zone's bots.
//! - **Levels** are the zone's, from `[Rpg]` in the global config: level 1
//!   to 2 takes `XpFirst` experience, and each later level `XpGrowth`
//!   percent of the one before, up to `MaxLevel` ([`Curve`]).
//! - **HUD.** Each gain goes to the player as `HUD_PROGRESS`, on the track
//!   [`label`]: the pack id, or when that is longer than 16 bytes its last
//!   `.`-separated part cut to 16. An arena runs one pack, so its HUD host
//!   sees one track; two packs whose labels match never share a host. On
//!   entering an arena with a pack the player is sent their standing on its
//!   track with no gain. A player without the HUD is told of a level-up in a
//!   chat message to them alone.
//! - **Nothing resets on its own.**
//!
//! **Enabling it.** The module is not loaded by default: a zone lists `rpg`
//! in `conf/modules.conf`, after `persist` and `npc`. It refuses to load
//! without `persist`. Without it, the NPC module's dialogue keeps flags and
//! standing only while a player is in the zone, every level is 1, and
//! experience is dropped.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path};
use std::sync::{Arc, Mutex};

use crate::arena::ArenaId;
use crate::config::ConfigFile;
use crate::lua::hud::{self, Progress, Reason};
use crate::module::{Module, ModuleError};
use crate::player::{ClientKind, PlayerId};
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

use super::super::arenaman::{ArenaAction, ArenaActionKind, GlobalConfChanged};
use super::super::core::{Action, PlayerAction};
use super::super::{bots, chat, persist};
use super::dialogue::{self, Progression};
use super::limits;
use super::store::{self, Key, Record, ZONE};

/// The config section of the level curve.
const SECTION: &str = "Rpg";

/// The longest HUD track id, in bytes.
pub const MAX_LABEL: usize = 16;

/// The zone's level curve, from `[Rpg]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Curve {
    /// The experience each level starts at: level 1 at 0, and one entry a
    /// level up to the top.
    starts: Vec<u64>,
}

impl Default for Curve {
    fn default() -> Self {
        Self::new(100, 120, 50)
    }
}

impl Curve {
    /// Level 1 to 2 takes `first` experience, each later level `growth`
    /// percent of the one before, at most `u32::MAX`, up to level `max`.
    pub fn new(first: u64, growth: u64, max: u8) -> Self {
        let max = max.clamp(1, 99);
        let mut starts = vec![0u64];
        let mut need = first.clamp(1, u64::from(u32::MAX));
        while starts.len() < usize::from(max) {
            let last = starts.last().copied().unwrap_or(0);
            starts.push(last.saturating_add(need));
            need = (need.saturating_mul(growth) / 100).clamp(1, u64::from(u32::MAX));
        }
        Self { starts }
    }

    /// The curve the global config sets: `XpFirst` (1–1000000, default
    /// 100), `XpGrowth` (100–1000, default 120) and `MaxLevel` (1–99,
    /// default 50).
    pub fn read(global: &ConfigFile) -> Self {
        let first = global.get_int(SECTION, "XpFirst", 100).clamp(1, 1_000_000);
        let growth = global.get_int(SECTION, "XpGrowth", 120).clamp(100, 1000);
        let max = global.get_int(SECTION, "MaxLevel", 50).clamp(1, 99);
        Self::new(
            u64::try_from(first).unwrap_or(100),
            u64::try_from(growth).unwrap_or(120),
            u8::try_from(max).unwrap_or(50),
        )
    }

    /// The top level.
    pub fn max(&self) -> u8 {
        u8::try_from(self.starts.len()).unwrap_or(99)
    }

    /// The level `xp` reaches.
    pub fn level(&self, xp: u64) -> u8 {
        u8::try_from(self.starts.partition_point(|&s| s <= xp)).unwrap_or(99)
    }

    /// `(level, experience into it, experience it needs)`; at the top
    /// `(max, 0, 0)`.
    pub fn progress(&self, xp: u64) -> (u8, u32, u32) {
        let level = self.level(xp);
        let i = usize::from(level);
        match (self.starts.get(i - 1), self.starts.get(i)) {
            (Some(&from), Some(&to)) => (
                level,
                u32::try_from(xp - from).unwrap_or(u32::MAX),
                u32::try_from(to - from).unwrap_or(u32::MAX),
            ),
            _ => (level, 0, 0),
        }
    }
}

/// The HUD track id of pack `pack`: its id, or when that is longer than
/// [`MAX_LABEL`] bytes its last `.`-separated part, cut to that.
pub fn label(pack: &str) -> Vec<u8> {
    let short = if pack.len() <= MAX_LABEL {
        pack
    } else {
        pack.rsplit('.').next().unwrap_or(pack)
    };
    let mut b = short.as_bytes().to_vec();
    b.truncate(MAX_LABEL);
    if b.is_empty() {
        b = dialogue::FALLBACK_PACK_ID.as_bytes().to_vec();
    }
    b
}

/// The pack an arena runs, and where its progress is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Track {
    key: Key,
    label: Vec<u8>,
}

/// The layer's state.
#[derive(Default)]
struct Rpg {
    arenas: HashMap<ArenaId, Track>,
    curve: Curve,
    /// Each player's records, by [`store::player_key`], read on first use
    /// and kept until they leave the zone.
    players: Mutex<HashMap<String, BTreeMap<Key, Record>>>,
}

/// The `rpg` module. It needs `persist`.
pub struct RpgModule;

impl Module for RpgModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        let made = persist::with_db(zone, store::init).ok_or_else(|| ModuleError::Missing {
            module: "rpg".into(),
            needs: "persist".into(),
        })?;
        made.map_err(|e| ModuleError::Failed {
            module: "rpg".into(),
            reason: format!("the progress table: {e}"),
        })?;
        let mut rpg = Rpg {
            curve: Curve::read(zone.cfg.global()),
            ..Rpg::default()
        };
        for a in zone.arenas.ids() {
            if let Some(t) = track_of(zone, a) {
                rpg.arenas.insert(a, t);
            }
        }
        zone.res.insert(rpg);
        zone.reg
            .provide::<dyn Progression>(me, Scope::Global, Arc::new(Layer));
        zone.on::<ArenaAction>(me, Scope::Global, on_arena);
        zone.on::<PlayerAction>(me, Scope::Global, on_player);
        zone.on::<GlobalConfChanged>(me, Scope::Global, |zone, _| {
            let curve = Curve::read(zone.cfg.global());
            if let Some(r) = zone.res.get_mut::<Rpg>() {
                r.curve = curve;
            }
        });
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        // the zone takes back the interface and handlers with the owner
        zone.res.remove::<Rpg>();
    }
}

/// A safe pack directory: relative, without `..`.
fn safe_dir(p: &str) -> bool {
    let path = Path::new(p);
    path.is_relative()
        && path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// The track of the pack `arena` runs, if it runs one.
fn track_of(zone: &Zone, arena: ArenaId) -> Option<Track> {
    let a = zone.arenas.get(arena)?;
    let packs = limits::packs(&a.cfg);
    let first = packs.first()?;
    let pack = dialogue::pack_id(&packs);
    let manifest = zone
        .dir
        .as_ref()
        .filter(|_| safe_dir(first))
        .map(|d| d.root().join(first).join("feature.toml"));
    let progress = manifest
        .and_then(|m| std::fs::read_to_string(m).ok())
        .and_then(|text| match text.parse::<toml::Table>() {
            Ok(t) => t.get("progress").map(|v| v.as_str().map(str::to_owned)),
            Err(e) => {
                tracing::warn!(target: "npc", pack, "feature.toml not read, progress is the zone's: {e}");
                None
            }
        });
    let scope = match progress {
        None => ZONE.to_owned(),
        Some(Some(s)) if s == "zone" => ZONE.to_owned(),
        Some(Some(s)) if s == "arena" => store::arena_scope(zone, arena)?,
        Some(other) => {
            tracing::warn!(target: "npc", pack, value = ?other, "progress is \"zone\" or \"arena\": kept as the zone's");
            ZONE.to_owned()
        }
    };
    Some(Track {
        label: label(&pack),
        key: Key { pack, scope },
    })
}

fn on_arena(zone: &mut Zone, ev: &ArenaAction) {
    let track = match ev.action {
        ArenaActionKind::Create | ArenaActionKind::ConfChanged => track_of(zone, ev.arena),
        ArenaActionKind::Destroy => None,
        _ => return,
    };
    if let Some(r) = zone.res.get_mut::<Rpg>() {
        match track {
            Some(t) => r.arenas.insert(ev.arena, t),
            None => r.arenas.remove(&ev.arena),
        };
    }
}

fn on_player(zone: &mut Zone, ev: &PlayerAction) {
    match ev.action {
        Action::EnterArena => {
            let Some((who, Some(arena))) = person(zone, ev.player) else {
                return;
            };
            let Some(track) = track_in(zone, arena) else {
                return;
            };
            let Some(xp) = with_records(zone, &who, |r| r.get(&track.key).map_or(0, |r| r.xp))
            else {
                return;
            };
            send(zone, ev.player, &track, xp, 0, Reason::None, false);
        }
        Action::Disconnect => {
            if let (Some(p), Some(r)) = (zone.players.get(ev.player), zone.res.get::<Rpg>()) {
                let who = store::player_key(&p.name);
                lock(r).remove(&who);
            }
        }
        _ => {}
    }
}

fn lock(r: &Rpg) -> std::sync::MutexGuard<'_, HashMap<String, BTreeMap<Key, Record>>> {
    r.players
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A player who keeps progress: their [`store::player_key`] and arena. Not
/// a fake player or a bot.
fn person(zone: &Zone, p: PlayerId) -> Option<(String, Option<ArenaId>)> {
    let pl = zone.players.get(p)?;
    if pl.kind == ClientKind::Fake || bots::is_bot(zone, p) {
        return None;
    }
    Some((store::player_key(&pl.name), pl.arena))
}

fn track_in(zone: &Zone, arena: ArenaId) -> Option<Track> {
    zone.res.get::<Rpg>()?.arenas.get(&arena).cloned()
}

/// Runs `f` on `who`'s records, reading them first if they aren't held.
/// `None` without the layer, or if they could not be read.
fn with_records<R>(
    zone: &Zone,
    who: &str,
    f: impl FnOnce(&mut BTreeMap<Key, Record>) -> R,
) -> Option<R> {
    let r = zone.res.get::<Rpg>()?;
    let mut held = lock(r);
    if !held.contains_key(who) {
        match persist::with_db(zone, |db| store::load(db, who)) {
            Some(Ok(recs)) => {
                held.insert(who.to_owned(), recs);
            }
            Some(Err(e)) => {
                tracing::warn!(target: "npc", player = who, "progress not read: {e}");
                return None;
            }
            None => return None,
        }
    }
    held.get_mut(who).map(f)
}

/// Changes `who`'s record at `key` by `f`, stores it and returns it as it
/// was and is. `None`, changing nothing, when it can't be stored: the
/// record would be longer than [`store::MAX_RECORD`], or the database
/// refused.
fn change(
    zone: &Zone,
    who: &str,
    key: &Key,
    f: impl FnOnce(&mut Record),
) -> Option<(Record, Record)> {
    with_records(zone, who, |recs| {
        let old = recs.get(key).cloned().unwrap_or_default();
        let mut new = old.clone();
        f(&mut new);
        if new == old {
            return Some((old, new));
        }
        let Some(data) = new.encode() else {
            tracing::warn!(target: "npc", player = who, pack = key.pack, scope = key.scope, "progress not kept: the record would pass {} bytes", store::MAX_RECORD);
            return None;
        };
        match persist::with_db(zone, |db| store::save(db, who, key, &new, &data)) {
            Some(Ok(())) => {}
            Some(Err(e)) => {
                tracing::warn!(target: "npc", player = who, pack = key.pack, "progress not stored: {e}");
                return None;
            }
            None => return None,
        }
        recs.insert(key.clone(), new.clone());
        Some((old, new))
    })
    .flatten()
}

fn curve(zone: &Zone) -> Curve {
    zone.res
        .get::<Rpg>()
        .map(|r| r.curve.clone())
        .unwrap_or_default()
}

/// Sends `p` their experience `xp` on `track`. True if it went by the HUD.
fn send(
    zone: &mut Zone,
    p: PlayerId,
    track: &Track,
    xp: u64,
    gain: u64,
    reason: Reason,
    level_up: bool,
) -> bool {
    let (level, into, next) = curve(zone).progress(xp);
    let prog = Progress {
        track: track.label.clone(),
        level,
        xp: into,
        xp_next: next,
        gain: u32::try_from(gain).unwrap_or(u32::MAX),
        reason,
        level_up,
    };
    match hud::progress(zone, p, &prog) {
        Ok(sent) => sent,
        Err(e) => {
            tracing::warn!(target: "npc", pid = p.0, "progress not sent: {e:?}");
            false
        }
    }
}

fn reason_of(reason: &str) -> Reason {
    match reason {
        "kill" => Reason::Kill,
        "dialogue" => Reason::Dialogue,
        "quest" => Reason::Quest,
        _ => Reason::Other,
    }
}

/// The record key of `p`'s progress in `pack`: at the scope of the pack
/// their arena runs, when it is that pack, else the zone's.
fn key_for(zone: &Zone, arena: Option<ArenaId>, pack: &str) -> Key {
    match arena.and_then(|a| track_in(zone, a)) {
        Some(t) if t.key.pack == pack => t.key,
        _ => Key {
            pack: pack.to_owned(),
            scope: ZONE.to_owned(),
        },
    }
}

/// The layer, as the NPC module's [`Progression`].
struct Layer;

impl Progression for Layer {
    fn level(&self, zone: &Zone, player: PlayerId) -> i64 {
        let Some((who, Some(arena))) = person(zone, player) else {
            return 1;
        };
        let Some(track) = track_in(zone, arena) else {
            return 1;
        };
        let xp = with_records(zone, &who, |r| r.get(&track.key).map_or(0, |r| r.xp)).unwrap_or(0);
        zone.res
            .get::<Rpg>()
            .map_or(1, |r| i64::from(r.curve.level(xp)))
    }

    fn give_xp(&self, zone: &mut Zone, player: PlayerId, amount: i64, reason: &str) {
        let Ok(gain) = u64::try_from(amount) else {
            return;
        };
        if gain == 0 {
            return;
        }
        let Some((who, Some(arena))) = person(zone, player) else {
            return;
        };
        let Some(track) = track_in(zone, arena) else {
            return;
        };
        let Some((old, new)) = change(zone, &who, &track.key, |r| {
            r.xp = r.xp.saturating_add(gain).min(store::MAX_XP);
        }) else {
            return;
        };
        let c = curve(zone);
        let (was, now) = (c.level(old.xp), c.level(new.xp));
        tracing::info!(target: "npc", pid = player.0, pack = track.key.pack, gain, reason, xp = new.xp, level = now, "experience");
        let up = now > was;
        let by_hud = send(zone, player, &track, new.xp, gain, reason_of(reason), up);
        if up && !by_hud {
            chat::message(
                zone,
                player,
                &format!("You reached level {now} in {}.", track.key.pack),
            );
        }
    }

    fn flags(&self, zone: &Zone, player: PlayerId, pack: &str) -> BTreeSet<String> {
        let Some((who, arena)) = person(zone, player) else {
            return BTreeSet::new();
        };
        let key = key_for(zone, arena, pack);
        with_records(zone, &who, |r| r.get(&key).map(|r| r.flags.clone()))
            .flatten()
            .unwrap_or_default()
    }

    fn set_flag(&self, zone: &mut Zone, player: PlayerId, pack: &str, flag: &str, on: bool) {
        let Some((who, arena)) = person(zone, player) else {
            return;
        };
        let key = key_for(zone, arena, pack);
        change(zone, &who, &key, |r| {
            if on {
                r.flags.insert(flag.to_owned());
            } else {
                r.flags.remove(flag);
            }
        });
    }

    fn standing(&self, zone: &Zone, player: PlayerId) -> Option<BTreeMap<String, i64>> {
        let Some((who, _)) = person(zone, player) else {
            return Some(BTreeMap::new());
        };
        let all = with_records(zone, &who, |recs| {
            recs.iter()
                .filter(|(k, _)| k.scope == ZONE)
                .flat_map(|(k, r)| {
                    r.standing
                        .iter()
                        .map(|(f, v)| (format!("{}/{f}", k.pack), *v))
                })
                .collect()
        });
        Some(all.unwrap_or_default())
    }

    fn add_standing(
        &self,
        zone: &mut Zone,
        player: PlayerId,
        pack: &str,
        faction: &str,
        amount: i64,
    ) -> bool {
        let Some((who, _)) = person(zone, player) else {
            return true;
        };
        let key = Key {
            pack: pack.to_owned(),
            scope: ZONE.to_owned(),
        };
        change(zone, &who, &key, |r| {
            let s = r.standing.entry(faction.to_owned()).or_insert(0);
            *s = s.saturating_add(amount).clamp(-1000, 1000);
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_curve_starts_each_level_at_the_sum_of_the_ones_before() {
        let c = Curve::new(100, 150, 5);
        // 100, 150, 225, 337
        assert_eq!(c.starts, vec![0, 100, 250, 475, 812]);
        assert_eq!(c.max(), 5);
        assert_eq!(c.level(0), 1);
        assert_eq!(c.level(99), 1);
        assert_eq!(c.level(100), 2);
        assert_eq!(c.level(474), 3);
        assert_eq!(c.level(475), 4);
        assert_eq!(c.level(812), 5);
        assert_eq!(c.level(u64::MAX), 5);
        assert_eq!(c.progress(99), (1, 99, 100));
        assert_eq!(c.progress(260), (3, 10, 225));
        assert_eq!(c.progress(5000), (5, 0, 0));
    }

    #[test]
    fn a_curve_of_one_level_has_no_next() {
        let c = Curve::new(100, 120, 1);
        assert_eq!(c.progress(0), (1, 0, 0));
        assert_eq!(c.progress(1_000_000), (1, 0, 0));
    }

    #[test]
    fn steps_stay_within_the_hud_field() {
        let c = Curve::new(1_000_000, 1000, 99);
        assert_eq!(c.max(), 99);
        let (_, _, next) = c.progress(c.starts[97]);
        assert_eq!(next, u32::MAX);
    }

    #[test]
    fn the_curve_reads_the_global_config() {
        let global = ConfigFile::from_text("[Rpg]\nXpFirst = 50\nXpGrowth = 200\nMaxLevel = 3\n");
        assert_eq!(Curve::read(&global).starts, vec![0, 50, 150]);
        let wild = ConfigFile::from_text("[Rpg]\nXpFirst = 0\nXpGrowth = 5\nMaxLevel = 400\n");
        let c = Curve::read(&wild);
        assert_eq!(c.max(), 99);
        assert_eq!(&c.starts[..3], &[0, 1, 2]);
        assert_eq!(Curve::read(&ConfigFile::from_text("")), Curve::default());
    }

    #[test]
    fn a_label_is_the_pack_id_or_its_last_part_within_sixteen_bytes() {
        assert_eq!(label("lantern-run"), b"lantern-run".to_vec());
        assert_eq!(label("exactly-sixteen!"), b"exactly-sixteen!".to_vec());
        assert_eq!(label("guild.npc-dockside"), b"npc-dockside".to_vec());
        assert_eq!(
            label("guild.a-very-long-pack-name"),
            b"a-very-long-pack".to_vec()
        );
        assert_eq!(label("x".repeat(30).as_str()), vec![b'x'; 16]);
    }
}
