//! The RPG layer (module `rpg`): players' lasting experience, levels, flags
//! and standing in NPC packs, kept in the zone's persist database through
//! [`store`], and provided to the NPC module as its
//! [`Progression`].
//!
//! - **Per pack.** An arena with `[Npc] Packs` runs each pack listed there,
//!   each with its own id ([`dialogue::dir_pack`]), and each keeps its
//!   players' flags under its own id, at the scope its `feature.toml` names
//!   with the top-level key `progress`: `"zone"` (the default: one record in
//!   the whole zone) or `"arena"` (one per arena group: its
//!   `General:ScoreGroup`, else its base name). Any other value is warned
//!   about and read as `"zone"`. Standing is always the zone's, kept under
//!   `<pack id>/<faction>`, so two packs with a faction of the same name keep
//!   two standings. The arena's first pack ([`dialogue::pack_id`]) names its
//!   HUD track and holds its entry flag.
//! - **Experience** is one total per player in the zone, whatever pack or
//!   arena gives it: `progress` does not scope it. The NPC engine's `xp`
//!   events (a kill's share, already scaled by `XpScale`, and dialogue's
//!   `give_xp`) add to it, in any arena with a pack. Nothing is given to
//!   fake players or the zone's bots. A zone that kept experience per pack
//!   before adds each player's per-pack experience to their total once,
//!   when the store is first opened ([`store::init`]), so a player who had
//!   some in more than one pack may find their level higher.
//! - **Levels** are the zone's, from `[Rpg]` in the global config: level 1
//!   to 2 takes `XpFirst` experience, and each later level `XpGrowth`
//!   percent of the one before, up to `MaxLevel` ([`Curve`]).
//! - **HUD.** Each gain goes to the player as `HUD_PROGRESS`, showing their
//!   total and level, on the track [`label`] of their arena's first pack:
//!   the pack id, or when that is longer than 16 bytes its last
//!   `.`-separated part cut to 16. An arena running several packs still has
//!   the one track, its first pack's: experience is one total in the zone,
//!   kept by no pack, so another pack's track would show the same numbers
//!   under another name. Its HUD host sees one track; two packs whose
//!   labels match never share a host. On
//!   entering an arena with a pack the player is sent their standing on its
//!   track with no gain. A player without the HUD is told of a level-up in a
//!   chat message to them alone.
//! - **Entry flag.** An arena whose config sets `[Rpg] EntryFlag` admits
//!   only players holding that flag of its first pack's progress (as a
//!   quest's `set_flag` or a dialogue gives it). `<pack>/<flag>` names the
//!   flag of any pack the arena runs, the first included, at that pack's
//!   own scope, as quest conditions name it. A name whose part before the
//!   `/` is no pack the arena runs is read whole as the first pack's flag,
//!   and warned of, since hardly anyone holds such a flag. Anyone else is told "You can't
//!   enter `arena` yet." (the arena's name) and sent back to the last arena
//!   they were let into, or, if none (or it is this one), to a public
//!   arena; they take no part in its quests meanwhile. Let in regardless:
//!   - staff, by the staff levels of the groups that count for them there
//!     (capman's `level_of`): a zone-wide group of `smod` level or above
//!     (`smod`, `sysop`, `god`), or, for this arena, a group of `mod` level
//!     or above from its staff-list line or a session group (`?grplogin`,
//!     `?setgroup -t`); and the owner and co-moderators of the `active`
//!     record covering it (by its base name, so numbered copies too), by
//!     their place in the record whatever group they are in, as capman's
//!     `level_now` counts it, so no one is locked out of an arena they run.
//!     Groups for other arenas don't count, nor does a zone-wide `mod`;
//!   - fake players and bots, and a player whose progress couldn't be read;
//!   - a player sent here by a refusal, whom this arena refuses too (warned:
//!     sending them on could bounce them between the two for ever), as
//!     long as that move is still their latest arena request: one they
//!     make themselves before arriving is checked as usual;
//!   - a player refused in a public arena with only a public arena to go
//!     to, as with `EntryFlag` in the public arenas' config (warned).
//!
//!   The setting does nothing in an arena without an NPC pack.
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
use crate::lua::hud::{self, Loot, LootKind, LootRow, Progress, Reason};
use crate::module::{Module, ModuleError};
use crate::player::{ClientKind, PlayerId};
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

use super::super::arenaman::{self, ArenaAction, ArenaActionKind, ArenaPlace, GlobalConfChanged};
use super::super::capman::{self, Groups};
use super::super::core::{Action, PlayerAction};
use super::super::items;
use super::super::stats::{Stats, stat};
use super::super::zonelink::rights::Level;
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

/// The packs an arena runs, and where the first one's progress is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Track {
    key: Key,
    label: Vec<u8>,
    /// The first pack keeps progress per arena group (`progress = "arena"`).
    per_arena: bool,
    /// Every pack the arena runs, the first included: whether it keeps
    /// progress per arena group.
    packs: BTreeMap<String, bool>,
}

/// A player's records, as read when the layer first needed them.
#[derive(Default)]
struct Held {
    /// Their [`store::player_key`].
    who: String,
    /// Their experience in the zone.
    xp: u64,
    /// Their stored experience didn't read: left as it is, never written
    /// over.
    xp_unreadable: bool,
    recs: BTreeMap<Key, Record>,
    /// Keys whose stored record didn't read: left as they are, never
    /// written over.
    unreadable: BTreeSet<Key>,
    /// Their records couldn't be read: nothing is known of them and nothing
    /// is written for them until they next enter an arena, when they are
    /// read again.
    failed: bool,
}

/// The layer's state.
#[derive(Default)]
struct Rpg {
    arenas: HashMap<ArenaId, Track>,
    curve: Curve,
    /// Each player's records, read on first use and kept until they leave
    /// the zone.
    players: Mutex<HashMap<PlayerId, Held>>,
    /// The layer as provided, to know it from another module's
    /// [`Progression`] provided after it.
    layer: Option<Arc<dyn Progression>>,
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
        let layer: Arc<dyn Progression> = Arc::new(Layer);
        rpg.layer = Some(layer.clone());
        zone.res.insert(rpg);
        zone.reg
            .provide::<dyn Progression>(me, Scope::Global, layer);
        zone.on::<ArenaAction>(me, Scope::Global, on_arena);
        zone.on::<PlayerAction>(me, Scope::Global, on_player);
        zone.on::<GlobalConfChanged>(me, Scope::Global, on_global);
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

/// The track of the packs `arena` runs, if it runs any.
fn track_of(zone: &Zone, arena: ArenaId) -> Option<Track> {
    let a = zone.arenas.get(arena)?;
    let dirs = limits::packs(&a.cfg);
    dirs.first()?;
    let pack = dialogue::pack_id(&dirs);
    let mut packs = BTreeMap::new();
    for dir in &dirs {
        if let std::collections::btree_map::Entry::Vacant(e) = packs.entry(dialogue::dir_pack(dir))
        {
            let per = keeps_per_arena(zone, dir, e.key());
            e.insert(per);
        }
    }
    let per_arena = packs.get(&pack).copied().unwrap_or(false);
    let scope = if per_arena {
        store::arena_scope(zone, arena)?
    } else {
        ZONE.to_owned()
    };
    Some(Track {
        label: label(&pack),
        key: Key { pack, scope },
        per_arena,
        packs,
    })
}

/// Whether the pack in directory `dir` (id `pack`) keeps progress per arena
/// group, as its `feature.toml`'s `progress` says.
fn keeps_per_arena(zone: &Zone, dir: &str, pack: &str) -> bool {
    let manifest = zone
        .dir
        .as_ref()
        .filter(|_| safe_dir(dir))
        .map(|d| d.root().join(dir).join("feature.toml"));
    let progress = manifest
        .and_then(|m| std::fs::read_to_string(m).ok())
        .and_then(|text| match text.parse::<toml::Table>() {
            Ok(t) => t.get("progress").map(|v| v.as_str().map(str::to_owned)),
            Err(e) => {
                tracing::warn!(target: "npc", pack, "feature.toml not read, progress is the zone's: {e}");
                None
            }
        });
    match progress {
        None => false,
        Some(Some(s)) if s == "zone" => false,
        Some(Some(s)) if s == "arena" => true,
        Some(other) => {
            tracing::warn!(target: "npc", pack, value = ?other, "progress is \"zone\" or \"arena\": kept as the zone's");
            false
        }
    }
}

fn on_arena(zone: &mut Zone, ev: &ArenaAction) {
    let track = match ev.action {
        ArenaActionKind::Create | ArenaActionKind::ConfChanged => track_of(zone, ev.arena),
        ArenaActionKind::Destroy => None,
        _ => return,
    };
    let Some(r) = zone.res.get_mut::<Rpg>() else {
        return;
    };
    let was = match track.clone() {
        Some(t) => r.arenas.insert(ev.arena, t),
        None => r.arenas.remove(&ev.arena),
    };
    // a new pack, or the same one kept elsewhere: its players are shown
    // where they stand on it
    if ev.action == ArenaActionKind::ConfChanged && track.is_some() && was != track {
        let players: Vec<PlayerId> = zone
            .players
            .iter()
            .filter(|p| p.arena == Some(ev.arena))
            .map(|p| p.id)
            .collect();
        for p in players {
            refresh(zone, p);
        }
    }
}

/// A new curve: every player in an arena with a pack is shown where it
/// puts them.
fn on_global(zone: &mut Zone, _ev: &GlobalConfChanged) {
    let curve = Curve::read(zone.cfg.global());
    let Some(r) = zone.res.get_mut::<Rpg>() else {
        return;
    };
    if r.curve == curve {
        return;
    }
    r.curve = curve;
    let players: Vec<PlayerId> = zone
        .players
        .iter()
        .filter(|p| p.arena.is_some())
        .map(|p| p.id)
        .collect();
    for p in players {
        refresh(zone, p);
    }
}

/// The arena a player was last let into, where [`check_entry`] sends them
/// back (a player extension).
struct Admitted(String);

/// The arena [`check_entry`] sent a player out of, until they enter
/// another (a player extension): its quests take no part from them
/// meanwhile ([`turned_away`]).
struct Bouncing(ArenaId);

/// [`check_entry`] sent the player away, and the arena they arrive in
/// should let them in even if it refuses them too (a player extension).
/// It counts only while the server's move is their latest arena request
/// ([`arenaman::sent_by_server`]): one of their own since is checked as
/// any other entry.
struct Lenient;

/// Whether `[Rpg] EntryFlag` is sending `p` out of `arena`: they are in it
/// only until the move, and its quests take no part from them.
pub fn turned_away(zone: &Zone, p: PlayerId, arena: ArenaId) -> bool {
    zone.players
        .get(p)
        .and_then(|x| x.ext.get::<Bouncing>())
        .is_some_and(|b| b.0 == arena)
}

fn on_player(zone: &mut Zone, ev: &PlayerAction) {
    match ev.action {
        Action::EnterArena => {
            // a read that failed is tried again
            if let Some(r) = zone.res.get::<Rpg>() {
                let mut held = lock(r);
                if held.get(&ev.player).is_some_and(|h| h.failed) {
                    held.remove(&ev.player);
                }
            }
            refresh(zone, ev.player);
            check_entry(zone, ev.player);
        }
        Action::Disconnect => {
            if let Some(r) = zone.res.get::<Rpg>() {
                lock(r).remove(&ev.player);
            }
        }
        _ => {}
    }
}

/// `[Rpg] EntryFlag`: sends `p` out of the arena they just entered when it
/// sets a flag they don't hold in its pack's progress, as the module doc
/// says, or lets them in and remembers it.
fn check_entry(zone: &mut Zone, p: PlayerId) {
    let Some(a) = zone.players.get(p).and_then(|x| x.arena) else {
        return;
    };
    let lenient = zone.players.get_mut(p).is_some_and(|x| {
        x.ext.remove::<Bouncing>();
        x.ext.remove::<Lenient>().is_some()
    }) && arenaman::sent_by_server(zone, p);
    let Some((name, public)) = zone.arenas.get(a).map(|x| (x.name.clone(), x.is_public())) else {
        return;
    };
    if admits(zone, p, a) {
        admit(zone, p, name);
        return;
    }
    if lenient {
        tracing::warn!(target: "npc", arena = name, pid = p.0, "Rpg:EntryFlag: sent here by a refusal elsewhere and refused here too: let in");
        admit(zone, p, name);
        return;
    }
    let other = |b: &String| !b.eq_ignore_ascii_case(&name);
    let back = zone
        .players
        .get(p)
        .and_then(|x| x.ext.get::<Admitted>())
        .map(|x| x.0.clone())
        .filter(other)
        .or_else(|| {
            zone.iface::<dyn ArenaPlace>()
                .and_then(|pl| pl.place(zone, p))
                .or_else(|| zone.players.get(p).and_then(|x| x.connect_as.clone()))
                .filter(other)
                .or_else(|| Some("0".to_owned()).filter(other))
        })
        .filter(|b| !(public && is_public(b)));
    let Some(back) = back else {
        tracing::warn!(target: "npc", arena = name, pid = p.0, "Rpg:EntryFlag in a public arena with only a public arena to send them to: let in");
        admit(zone, p, name);
        return;
    };
    chat::message(zone, p, &format!("You can't enter {name} yet."));
    if let Some(pl) = zone.players.get_mut(p) {
        pl.ext.insert(Bouncing(a));
    }
    arenaman::send_to_arena(zone, p, &back, (0, 0));
    if let Some(pl) = zone.players.get_mut(p) {
        pl.ext.insert(Lenient);
    }
}

/// Whether `arena` lets `p` in by its `[Rpg] EntryFlag`: none set, no pack,
/// staff (`is_entry_staff`), a fake player or a bot, progress not read, or
/// the flag held.
fn admits(zone: &mut Zone, p: PlayerId, arena: ArenaId) -> bool {
    let Some(flag) = zone.arenas.get(arena).and_then(|x| {
        let f = x.cfg.get(SECTION, "EntryFlag")?.trim();
        (!f.is_empty()).then(|| f.to_owned())
    }) else {
        return true;
    };
    // an arena without a pack has no progress to hold the flag
    let Some(track) = track_in(zone, arena) else {
        return true;
    };
    if is_entry_staff(zone, p) {
        return true;
    }
    let (key, flag) = entry_flag(zone, arena, &track, &flag);
    // `None`: a fake player or a bot
    with_held(zone, p, |h| {
        h.failed || h.recs.get(&key).is_some_and(|r| r.flags.contains(flag))
    })
    .unwrap_or(true)
}

/// The progress record and bare flag `[Rpg] EntryFlag` value `flag` reads
/// in `arena` (its `track`): `<pack>/<flag>` names the flag of any of the
/// arena's packs, the first included, kept at that pack's own scope, as
/// quest conditions name it. A bare name is the first pack's; so is a name
/// whose part before the `/` is no pack the arena runs, read whole and
/// warned of, as it keeps out everyone but staff unless someone holds a
/// flag of that very name.
fn entry_flag<'a>(zone: &Zone, arena: ArenaId, track: &Track, flag: &'a str) -> (Key, &'a str) {
    let Some((pack, bare)) = flag.split_once('/') else {
        return (track.key.clone(), flag);
    };
    if pack == track.key.pack {
        return (track.key.clone(), bare);
    }
    let Some(&per_arena) = track.packs.get(pack) else {
        let name = zone
            .arenas
            .get(arena)
            .map(|a| a.name.clone())
            .unwrap_or_default();
        tracing::warn!(target: "npc", arena = name, flag, pack, "Rpg:EntryFlag names a pack the arena doesn't run: read whole as the first pack's flag, which only staff are likely to get past");
        return (track.key.clone(), flag);
    };
    let scope = per_arena
        .then(|| store::arena_scope(zone, arena))
        .flatten()
        .unwrap_or_else(|| ZONE.to_owned());
    (
        Key {
            pack: pack.to_owned(),
            scope,
        },
        bare,
    )
}

/// Whether `p` is staff `[Rpg] EntryFlag` lets in to the arena they are
/// entering (see the module doc). The groups that count for them there are
/// capman's, set on entering (only `default` until they are logged in with
/// a password): their zone-wide group, and those this arena's staff-list
/// line and record give them; and their place in the `active` record
/// covering the arena ([`capman::record_of`]), which goes with them under a
/// session group or after `?rmgroup`, as in [`capman::level_now`].
fn is_entry_staff(zone: &mut Zone, p: PlayerId) -> bool {
    let Some(name) = zone.players.get(p).map(|x| x.name.clone()) else {
        return false;
    };
    // the record's owner (`smod`) and co-moderators (`mod`), whatever
    // group they are in now
    if capman::record_of(zone, p, None).is_some_and(|r| r.level() >= Level::Mod) {
        return true;
    }
    let Some(mut here) = zone.iface::<dyn Groups>().map(|g| g.groups(zone, p)) else {
        return false;
    };
    // the zone-wide group, if it counts: what is left is this arena's
    let zone_wide = capman::zone_group_of(zone, &name);
    let wide = here
        .iter()
        .position(|g| g.eq_ignore_ascii_case(&zone_wide))
        .map(|i| here.remove(i));
    if wide.is_some_and(|g| capman::level_of(zone, &g) >= Level::Smod) {
        return true;
    }
    here.iter().any(|g| capman::level_of(zone, g) >= Level::Mod)
}

/// Whether `p` is staff for the arena they are in, as the entry flag
/// judges it: the quest host tells them what the arena's quests lack.
pub(super) fn is_arena_staff(zone: &mut Zone, p: PlayerId) -> bool {
    is_entry_staff(zone, p)
}

fn admit(zone: &mut Zone, p: PlayerId, name: String) {
    if let Some(pl) = zone.players.get_mut(p) {
        pl.ext.insert(Admitted(name));
    }
}

/// A public arena's name: `0`, `1`, ...
fn is_public(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit())
}

/// Shows `p` their experience on the track of their arena, with no gain.
fn refresh(zone: &mut Zone, p: PlayerId) {
    let Some(track) = zone
        .players
        .get(p)
        .and_then(|x| x.arena)
        .and_then(|a| track_in(zone, a))
    else {
        return;
    };
    let xp = with_held(zone, p, |h| (!h.failed).then_some(h.xp));
    if let Some(Some(xp)) = xp {
        send(zone, p, &track, xp, 0, Reason::None, false);
    }
}

fn lock(r: &Rpg) -> std::sync::MutexGuard<'_, HashMap<PlayerId, Held>> {
    r.players
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn track_in(zone: &Zone, arena: ArenaId) -> Option<Track> {
    zone.res.get::<Rpg>()?.arenas.get(&arena).cloned()
}

/// Runs `f` on `p`'s records, reading them first if they aren't held.
/// `None` without the layer, or for a fake player or a bot, who keep no
/// progress. A read that fails is warned of once and remembered
/// ([`Held::failed`]).
fn with_held<R>(zone: &Zone, p: PlayerId, f: impl FnOnce(&mut Held) -> R) -> Option<R> {
    let r = zone.res.get::<Rpg>()?;
    let pl = zone.players.get(p)?;
    if pl.kind == ClientKind::Fake || bots::is_bot(zone, p) {
        return None;
    }
    let mut held = lock(r);
    let h = held.entry(p).or_insert_with(|| {
        let who = store::player_key(&pl.name);
        match persist::with_db(zone, |db| {
            store::load(db, &who).map(|recs| (recs, store::load_xp(db, &who)))
        }) {
            Some(Ok(((recs, unreadable), xp))) => {
                let xp_unreadable = xp.is_err();
                if let Err(e) = &xp {
                    tracing::warn!(target: "npc", player = who, "experience not read, and kept as it is: {e}");
                }
                Held {
                    who,
                    xp: xp.unwrap_or(0),
                    xp_unreadable,
                    recs,
                    unreadable,
                    failed: false,
                }
            }
            Some(Err(e)) => {
                tracing::warn!(target: "npc", player = who, "progress not read, none kept until they enter an arena again: {e}");
                Held {
                    who,
                    failed: true,
                    ..Held::default()
                }
            }
            None => Held {
                who,
                failed: true,
                ..Held::default()
            },
        }
    });
    Some(f(h))
}

/// Changes `p`'s record at `key` by `f`, stores it and returns it as it
/// was and is. `None`, changing nothing, when it can't be stored: their
/// records weren't read, the stored record didn't read, it would be longer
/// than [`store::MAX_RECORD`], or the database refused.
fn change(
    zone: &Zone,
    p: PlayerId,
    key: &Key,
    f: impl FnOnce(&mut Record),
) -> Option<(Record, Record)> {
    with_held(zone, p, |h| {
        if h.failed {
            tracing::debug!(target: "npc", player = h.who, pack = key.pack, "progress not kept: their records weren't read");
            return None;
        }
        if h.unreadable.contains(key) {
            // warned of once, when it was read
            tracing::debug!(target: "npc", player = h.who, pack = key.pack, scope = key.scope, "progress not kept: the stored record doesn't read");
            return None;
        }
        let old = h.recs.get(key).cloned().unwrap_or_default();
        let mut new = old.clone();
        f(&mut new);
        if new == old {
            return Some((old, new));
        }
        let Some(data) = new.encode() else {
            tracing::warn!(target: "npc", player = h.who, pack = key.pack, scope = key.scope, "progress not kept: the record would pass {} bytes", store::MAX_RECORD);
            return None;
        };
        match persist::with_db(zone, |db| store::save(db, &h.who, key, &new, &data)) {
            Some(Ok(())) => {}
            Some(Err(e)) => {
                tracing::warn!(target: "npc", player = h.who, pack = key.pack, "progress not stored: {e}");
                return None;
            }
            None => return None,
        }
        h.recs.insert(key.clone(), new.clone());
        Some((old, new))
    })
    .flatten()
}

/// Adds `gain` to `p`'s experience, stores it and returns it as it was and
/// is. `None`, changing nothing, when it can't be stored: their records
/// weren't read, their stored experience didn't read, or the database
/// refused.
fn change_xp(zone: &Zone, p: PlayerId, gain: u64) -> Option<(u64, u64)> {
    with_held(zone, p, |h| {
        if h.failed || h.xp_unreadable {
            tracing::debug!(target: "npc", player = h.who, "experience not kept: it wasn't read");
            return None;
        }
        let old = h.xp;
        let new = old.saturating_add(gain).min(store::MAX_XP);
        if new == old {
            return Some((old, new));
        }
        match persist::with_db(zone, |db| store::save_xp(db, &h.who, new)) {
            Some(Ok(())) => {}
            Some(Err(e)) => {
                tracing::warn!(target: "npc", player = h.who, "experience not stored: {e}");
                return None;
            }
            None => return None,
        }
        h.xp = new;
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

/// A player reached a new level, by any gain (a kill, a quest, a dialogue or
/// a Lua module's `rpg.grant`) in an arena with a pack, before it is shown
/// to them. Lua modules hear it as `rpg.on("level_up")`.
#[derive(Debug, Clone)]
pub struct LevelUp {
    /// The player's arena, if they are in one.
    pub arena: Option<ArenaId>,
    /// Player.
    pub player: PlayerId,
    /// The pack of the arena where it was gained.
    pub pack: String,
    /// The level reached.
    pub level: i64,
    /// Their experience now.
    pub xp: u64,
}

impl crate::registry::Event for LevelUp {
    fn arena(&self) -> Option<ArenaId> {
        self.arena
    }
}

/// Experience stored for a player, to be shown ([`announce`]).
struct Gain {
    track: Track,
    xp: u64,
    gained: u64,
    /// The level reached, when it is a new one.
    up: Option<u8>,
}

/// Adds `amount` experience to `player`'s total, when their arena has a
/// pack, and says what was added (less at the most experience), or `None`
/// when nothing was: no pack, experience not kept, or nothing to add.
fn store_xp(zone: &Zone, player: PlayerId, amount: i64, reason: &str) -> Option<Gain> {
    let gain = u64::try_from(amount).ok().filter(|&g| g > 0)?;
    let track = zone
        .players
        .get(player)
        .and_then(|p| p.arena)
        .and_then(|a| track_in(zone, a))?;
    let (old, new) = change_xp(zone, player, gain)?;
    let gained = new - old;
    if gained == 0 {
        return None;
    }
    let c = curve(zone);
    let (was, now) = (c.level(old), c.level(new));
    tracing::info!(target: "npc", pid = player.0, pack = track.key.pack, gained, reason, xp = new, level = now, "experience");
    Some(Gain {
        track,
        xp: new,
        gained,
        up: (now > was).then_some(now),
    })
}

/// Shows `player` a [`Gain`]: on the HUD, and a new level in a chat
/// message when it couldn't go there.
fn announce(zone: &mut Zone, player: PlayerId, g: &Gain, reason: &str) {
    if let Some(level) = g.up {
        zone.fire(&LevelUp {
            arena: zone.players.get(player).and_then(|p| p.arena),
            player,
            pack: g.track.key.pack.clone(),
            level: i64::from(level),
            xp: g.xp,
        });
    }
    let by_hud = send(
        zone,
        player,
        &g.track,
        g.xp,
        g.gained,
        reason_of(reason),
        g.up.is_some(),
    );
    if let Some(now) = g.up.filter(|_| !by_hud) {
        chat::message(
            zone,
            player,
            &format!("You reached level {now} in {}.", g.track.key.pack),
        );
    }
}

/// The record key of `p`'s progress in `pack`: the scope their arena keeps
/// it at when it runs that pack (first or not). Else the pack's own scope,
/// as an arena running it says: per arena group, that of the player's
/// arena; the zone's when it keeps progress zone-wide, or no arena runs it
/// (warned of).
fn key_for(zone: &Zone, p: PlayerId, pack: &str) -> Key {
    key_with(zone, p, pack, true)
}

/// [`Progression::flags`] without the warning for a pack no arena runs:
/// for the Lua host, which reads every pack a module may use before each
/// call into it, so a pack no arena runs would warn at every call.
pub fn read_flags(zone: &Zone, player: PlayerId, pack: &str) -> BTreeSet<String> {
    let key = key_with(zone, player, pack, false);
    with_held(zone, player, |h| h.recs.get(&key).map(|r| r.flags.clone()))
        .flatten()
        .unwrap_or_default()
}

/// [`key_for`], warning of a pack no arena runs only with `warn`.
fn key_with(zone: &Zone, p: PlayerId, pack: &str, warn: bool) -> Key {
    let arena = zone.players.get(p).and_then(|x| x.arena);
    let here = arena.and_then(|a| track_in(zone, a));
    if let Some(t) = &here
        && t.key.pack == pack
    {
        return t.key.clone();
    }
    // a pack after the first keeps its own scope in this arena; else per
    // arena group if any arena runs it so
    let per_arena = match here.as_ref().and_then(|t| t.packs.get(pack)) {
        Some(&per) => Some(per),
        None => zone.res.get::<Rpg>().and_then(|r| {
            let mut runs = r
                .arenas
                .values()
                .filter_map(|t| t.packs.get(pack))
                .peekable();
            runs.peek()?;
            Some(runs.any(|&per| per))
        }),
    };
    if warn && per_arena.is_none() {
        tracing::warn!(target: "npc", pid = p.0, pack, "progress for a pack no arena runs: kept as the zone's");
    }
    let scope = per_arena
        .filter(|&a| a)
        .and(arena)
        .and_then(|a| store::arena_scope(zone, a))
        .unwrap_or_else(|| ZONE.to_owned());
    Key {
        pack: pack.to_owned(),
        scope,
    }
}

/// The layer, as the NPC module's [`Progression`].
struct Layer;

impl Progression for Layer {
    fn level(&self, zone: &Zone, player: PlayerId) -> i64 {
        // read on every step for every player: once their records are held,
        // a lookup with no allocation
        let Some(r) = zone.res.get::<Rpg>() else {
            return 1;
        };
        // levels count in arenas with a pack, as before; the total is the zone's
        if zone
            .players
            .get(player)
            .and_then(|p| p.arena)
            .and_then(|a| r.arenas.get(&a))
            .is_none()
        {
            return 1;
        }
        with_held(zone, player, |h| h.xp).map_or(1, |xp| i64::from(r.curve.level(xp)))
    }

    fn xp(&self, zone: &Zone, player: PlayerId) -> Option<u64> {
        // read in an arena with a pack, as before; the total is the zone's
        zone.players
            .get(player)
            .and_then(|p| p.arena)
            .and_then(|a| track_in(zone, a))?;
        with_held(zone, player, |h| h.xp)
    }

    fn give_xp(&self, zone: &mut Zone, player: PlayerId, amount: i64, reason: &str) {
        self.give_xp_kept(zone, player, amount, reason);
    }

    fn give_xp_kept(&self, zone: &mut Zone, player: PlayerId, amount: i64, reason: &str) -> i64 {
        let Some(g) = store_xp(zone, player, amount, reason) else {
            return 0;
        };
        announce(zone, player, &g, reason);
        i64::try_from(g.gained).unwrap_or(i64::MAX)
    }

    fn flags(&self, zone: &Zone, player: PlayerId, pack: &str) -> BTreeSet<String> {
        let key = key_for(zone, player, pack);
        with_held(zone, player, |h| h.recs.get(&key).map(|r| r.flags.clone()))
            .flatten()
            .unwrap_or_default()
    }

    fn set_flag(&self, zone: &mut Zone, player: PlayerId, pack: &str, flag: &str, on: bool) {
        let key = key_for(zone, player, pack);
        change(zone, player, &key, |r| {
            if on {
                r.flags.insert(flag.to_owned());
            } else {
                r.flags.remove(flag);
            }
        });
    }

    fn standing(&self, zone: &Zone, player: PlayerId) -> Option<BTreeMap<String, i64>> {
        let all = with_held(zone, player, |h| {
            h.recs
                .iter()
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
        let key = Key {
            pack: pack.to_owned(),
            scope: ZONE.to_owned(),
        };
        change(zone, player, &key, |r| {
            let s = r.standing.entry(faction.to_owned()).or_insert(0);
            *s = s.saturating_add(amount).clamp(-1000, 1000);
        })
        .is_some()
    }
}

// ---- resetting a pack's progress

/// Which progress `?npc resetprogress` clears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetScope {
    /// The pack's zone-wide records, with its standing.
    Zone,
    /// The pack's records for the arena group of the given arena.
    Arena,
}

/// Why `?npc resetprogress` can't name the records to clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The `rpg` module isn't loaded.
    NotLoaded,
    /// No arena runs the pack and it has no records.
    NoSuchPack,
    /// No scope was named, and the arena doesn't run the pack.
    NameScope,
    /// An arena scope, for an arena with no name for its group.
    NoGroup,
    /// The records can't be read now.
    Unreadable,
}

/// The records `?npc resetprogress` clears for `pack` from `arena`: the
/// zone's, or `arena`'s group's. With no scope named, the one the pack
/// keeps in `arena`, which must run it. A pack no arena runs is known only
/// by its records, so a removed pack stays clearable.
pub fn reset_key(
    zone: &Zone,
    arena: ArenaId,
    pack: &str,
    which: Option<ResetScope>,
) -> Result<Key, Refusal> {
    let r = zone.res.get::<Rpg>().ok_or(Refusal::NotLoaded)?;
    if !r.arenas.values().any(|t| t.packs.contains_key(pack)) {
        match persist::with_db(zone, |db| store::count_pack(db, pack)) {
            Some(Ok(0)) => return Err(Refusal::NoSuchPack),
            Some(Ok(_)) => {}
            Some(Err(e)) => {
                tracing::warn!(target: "npc", pack, "progress not counted: {e}");
                return Err(Refusal::Unreadable);
            }
            None => return Err(Refusal::Unreadable),
        }
    }
    let which = match which {
        Some(w) => w,
        None => match r.arenas.get(&arena) {
            Some(t) => match t.packs.get(pack) {
                Some(true) => ResetScope::Arena,
                Some(false) => ResetScope::Zone,
                None => return Err(Refusal::NameScope),
            },
            _ => return Err(Refusal::NameScope),
        },
    };
    let scope = match which {
        ResetScope::Zone => ZONE.to_owned(),
        ResetScope::Arena => store::arena_scope(zone, arena).ok_or(Refusal::NoGroup)?,
    };
    Ok(Key {
        pack: pack.to_owned(),
        scope,
    })
}

/// How many players have progress at `key`. `None` without the layer or
/// its database, or when it can't be read.
pub fn progress_count(zone: &Zone, key: &Key) -> Option<i64> {
    zone.res.get::<Rpg>()?;
    match persist::with_db(zone, |db| store::count(db, key))? {
        Ok(n) => Some(n),
        Err(e) => {
            tracing::warn!(target: "npc", pack = key.pack, scope = key.scope, "progress not counted: {e}");
            None
        }
    }
}

/// Clears every player's progress at `key`, and returns how many records
/// went. Players held in memory lose the record too, and those in an arena
/// whose track it is are shown where they now stand; for the zone's
/// records, the standing and quests the session held for the pack go as
/// well.
/// `None`, clearing nothing, without the layer or its database, or when
/// the database refuses.
pub fn reset_progress(zone: &mut Zone, key: &Key) -> Option<usize> {
    let r = zone.res.get::<Rpg>()?;
    let cleared = {
        let mut held = lock(r);
        let n = match persist::with_db(zone, |db| store::clear(db, key))? {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(target: "npc", pack = key.pack, scope = key.scope, "progress not reset: {e}");
                return None;
            }
        };
        for h in held.values_mut() {
            h.recs.remove(key);
            h.unreadable.remove(key);
        }
        n
    };
    if key.scope == ZONE {
        dialogue::forget_session(zone, &key.pack);
    }
    let players: Vec<PlayerId> = zone
        .players
        .iter()
        .filter(|p| {
            p.arena
                .and_then(|a| track_in(zone, a))
                .is_some_and(|t| t.key == *key)
        })
        .map(|p| p.id)
        .collect();
    for p in players {
        refresh(zone, p);
    }
    Some(cleared)
}

// ---- a kill's spoils

/// The most `HUD_LOOT` rows.
const MAX_LOOT_ROWS: usize = 8;

/// The longest name `HUD_LOOT` carries, in bytes.
const MAX_LOOT_NAME: usize = 32;

/// The longest item id `HUD_LOOT` carries, in bytes.
const MAX_LOOT_ITEM: usize = 32;

/// One loot row as the engine emitted it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Drop {
    kind: LootKind,
    amount: i64,
    item: Option<String>,
    roll: i64,
    need: i64,
    won: bool,
}

/// What one player earned from one kill.
#[derive(Debug, Default)]
struct Earned {
    xp: i64,
    drops: Vec<Drop>,
}

/// One NPC's death in a step.
#[derive(Debug, Default)]
struct Kill {
    name: String,
    /// Damage by pid, for each player's share.
    tally: BTreeMap<i64, i64>,
    by: BTreeMap<i64, Earned>,
}

/// The kills of one world step, gathered from the engine's `death`, `xp`
/// (reason `kill`) and `loot` events and settled together at its end
/// ([`settle`]).
#[derive(Debug, Default)]
pub struct Spoils {
    kills: BTreeMap<usize, Kill>,
}

impl Spoils {
    /// NPC `n`, named `name`, died with the damage `tally`.
    pub fn death(&mut self, n: usize, name: &str, tally: Option<&BTreeMap<i64, i64>>) {
        let k = self.kills.entry(n).or_default();
        k.name = name.to_owned();
        if let Some(t) = tally {
            k.tally = t.clone();
        }
    }

    /// An `xp` event of reason `kill` from NPC `n`.
    pub fn xp(&mut self, n: usize, ev: &oss_npc::engine::Event) {
        let (Some(pid), Some(amount)) = (ev.get("pid").as_int(), ev.get("amount").as_int()) else {
            return;
        };
        if amount > 0 {
            let e = self.kills.entry(n).or_default().by.entry(pid).or_default();
            e.xp = e.xp.saturating_add(amount);
        }
    }

    /// A `loot` event from NPC `n`.
    pub fn loot(&mut self, n: usize, ev: &oss_npc::engine::Event) {
        let Some(pid) = ev.get("pid").as_int() else {
            return;
        };
        let kind = match ev.get("kind").as_str() {
            Some("points") => LootKind::Points,
            Some("credits") => LootKind::Credits,
            Some("item") => LootKind::Item,
            _ => return,
        };
        let drop = Drop {
            kind,
            amount: ev.get("amount").as_int().unwrap_or(1),
            item: ev.get("item").as_str().map(str::to_owned),
            roll: ev.get("roll").as_int().unwrap_or(0),
            need: ev.get("need").as_int().unwrap_or(0),
            won: matches!(ev.get("won"), oss_npc::Value::Bool(true)),
        };
        self.kills
            .entry(n)
            .or_default()
            .by
            .entry(pid)
            .or_default()
            .drops
            .push(drop);
    }
}

/// A real player in `arena` with pid `pid` who may be paid: not a fake
/// player or a bot.
fn payee(zone: &Zone, arena: ArenaId, pid: i64) -> Option<PlayerId> {
    let id = PlayerId(u16::try_from(pid).ok()?);
    zone.players
        .get(id)
        .filter(|p| p.kind != ClientKind::Fake && p.arena == Some(arena))
        .filter(|_| !bots::is_bot(zone, id))
        .map(|p| p.id)
}

/// Cuts `s` to at most `max` bytes, on a character boundary.
fn cut(s: &str, max: usize) -> Vec<u8> {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.as_bytes()[..end].to_vec()
}

/// Settles a step's kills in `arena`: each contributor's experience, through
/// the [`Progression`] (all of a step's in one database transaction), then
/// each won drop through the zone's ledger (points as `FlagPoints`, credits
/// into the wallet, items into the current hull), and then what they got
/// as one `HUD_LOOT` per kill (at most 8 rows, the experience last), or to a
/// player without the HUD, when they won a drop, a chat line of what they
/// got. A won drop shows what was paid: an item the player can't hold more
/// of is cut to what fits, and left out when nothing does, as is one that
/// couldn't be paid at all. Nothing goes to fake players or bots.
pub fn settle(zone: &mut Zone, arena: ArenaId, spoils: Spoils) {
    if spoils.kills.is_empty() {
        return;
    }
    let prog = zone.iface::<dyn Progression>();
    // experience first, in one transaction; what was kept, by kill and
    // player, is what their loot shows
    let xps: Vec<(usize, i64, PlayerId, i64)> = spoils
        .kills
        .iter()
        .flat_map(|(&n, k)| k.by.iter().map(move |(&pid, e)| (n, pid, e.xp)))
        .filter(|&(_, _, xp)| xp > 0)
        .filter_map(|(n, pid, xp)| payee(zone, arena, pid).map(|p| (n, pid, p, xp)))
        .collect();
    let mut kept: HashMap<(usize, i64), i64> = HashMap::new();
    if let Some(prog) = prog.as_ref().filter(|_| !xps.is_empty()) {
        let tx = matches!(
            persist::with_db(zone, |db| db.execute_batch("BEGIN")),
            Some(Ok(()))
        );
        // with the layer, a gain is shown once it is stored, so that a
        // level the commit rolls back is never announced
        // the layer is the provider only if no other module took its place
        let ours = zone
            .res
            .get::<Rpg>()
            .and_then(|r| r.layer.as_ref())
            .is_some_and(|l| std::ptr::addr_eq(Arc::as_ptr(l), Arc::as_ptr(prog)));
        let mut gains = Vec::new();
        for &(n, pid, p, xp) in &xps {
            let got = if ours {
                store_xp(zone, p, xp, "kill").map_or(0, |g| {
                    let got = i64::try_from(g.gained).unwrap_or(i64::MAX);
                    gains.push((p, g));
                    got
                })
            } else {
                prog.give_xp_kept(zone, p, xp, "kill")
            };
            if got > 0 {
                kept.insert((n, pid), got);
            }
        }
        let mut stored = true;
        if tx {
            match persist::with_db(zone, |db| db.execute_batch("COMMIT")) {
                Some(Ok(())) => {}
                failed => {
                    stored = false;
                    tracing::warn!(target: "npc", ?failed, "kill experience not stored: read again");
                    let _ = persist::with_db(zone, |db| db.execute_batch("ROLLBACK"));
                    kept.clear();
                    let mut players: Vec<PlayerId> = xps.iter().map(|&(_, _, p, _)| p).collect();
                    players.sort_unstable();
                    players.dedup();
                    forget(zone, players.iter().copied());
                    for p in players {
                        refresh(zone, p);
                    }
                }
            }
        }
        if stored {
            for (p, g) in &gains {
                announce(zone, *p, g, "kill");
            }
        }
    }
    let mut points = false;
    for (n, kill) in spoils.kills {
        let total: i64 = kill.tally.values().fold(0, |t, &d| t.saturating_add(d));
        let name = if kill.name.is_empty() {
            "NPC".to_owned()
        } else {
            kill.name.clone()
        };
        for (pid, earned) in kill.by {
            let Some(p) = payee(zone, arena, pid) else {
                continue;
            };
            let share = kill
                .tally
                .get(&pid)
                .filter(|_| total > 0)
                .map_or(0, |d| (d.saturating_mul(10_000) / total).clamp(0, 10_000));
            let from = Source {
                name: &name,
                unit: dialogue::unit_of(n),
                share: u16::try_from(share).unwrap_or(0),
            };
            let xp = kept.get(&(n, pid)).copied();
            pay_out(zone, p, &from, earned.drops, xp, &mut points);
        }
    }
    if points && let Some(st) = zone.iface::<dyn Stats>() {
        st.send_updates(zone, None);
    }
}

/// What loot came from, as its `HUD_LOOT` shows it.
struct Source<'a> {
    /// An NPC's name, or a loot table's id.
    name: &'a str,
    /// The NPC's unit; `None` for a table.
    unit: Option<u16>,
    /// The player's share, in hundredths of a percent.
    share: u16,
}

/// Pays `p` the `drops` they won from one source, through the zone's ledger,
/// and shows what they got as one `HUD_LOOT` (at most 8 rows, the
/// experience `xp` kept last), or to a player without the HUD, when they won
/// a drop, a chat line. The first half of [`settle`]'s work for a kill, and
/// all of a Lua loot roll's ([`pay_roll`]).
fn pay_out(
    zone: &mut Zone,
    p: PlayerId,
    from: &Source,
    drops: Vec<Drop>,
    xp: Option<i64>,
    points: &mut bool,
) {
    let mut rows = Vec::new();
    let mut won = Vec::new();
    for d in drops {
        let Some(row) = pay(zone, p, from.name, &d, points) else {
            continue;
        };
        if row.won {
            won.push((false, describe(&row)));
        }
        rows.push(row);
    }
    let xp_row = xp.map(|xp| LootRow {
        kind: LootKind::Xp,
        amount: u32::try_from(xp).unwrap_or(u32::MAX),
        item: None,
        roll: None,
        won: true,
    });
    rows.truncate(MAX_LOOT_ROWS - usize::from(xp_row.is_some()));
    if let Some(x) = xp_row {
        won.push((true, describe(&x)));
        rows.push(x);
    }
    if rows.is_empty() {
        return;
    }
    let loot = Loot {
        unit: from.unit,
        share: from.share,
        name: cut(from.name, MAX_LOOT_NAME),
        rows,
    };
    let by_hud = match hud::loot(zone, p, &loot) {
        Ok(sent) => sent,
        Err(e) => {
            tracing::warn!(target: "npc", pid = p.0, "loot not shown: {e:?}");
            false
        }
    };
    // experience alone is not news: a level-up says so itself
    if !by_hud && won.iter().any(|(xp, _)| !xp) {
        let won: Vec<&str> = won.iter().map(|(_, s)| s.as_str()).collect();
        chat::message(zone, p, &format!("{}: {}.", from.name, won.join(", ")));
    }
}

/// Pays `p` what a Lua `npc.roll_loot` of `table` (`<pack_id>/<id>`) won
/// them in `arena` (lua-server-api 0.18.0), as a kill's loot is paid
/// ([`settle`]): the whole share, shown under the table's id. Nothing goes
/// to a fake player, a bot or a player not in `arena`.
pub fn pay_roll(
    zone: &mut Zone,
    arena: ArenaId,
    p: PlayerId,
    table: &str,
    rows: &[crate::lua::npc::LootRoll],
) {
    let Some(p) = payee(zone, arena, i64::from(p.0)) else {
        return;
    };
    let drops = rows
        .iter()
        .filter_map(|r| {
            let kind = match r.kind.as_str() {
                "points" => LootKind::Points,
                "credits" => LootKind::Credits,
                "item" => LootKind::Item,
                _ => return None,
            };
            Some(Drop {
                kind,
                amount: r.amount,
                item: r.item.clone(),
                roll: r.roll,
                need: r.need,
                won: r.won,
            })
        })
        .collect();
    let from = Source {
        name: table.rsplit_once('/').map_or(table, |(_, id)| id),
        unit: None,
        share: 10_000,
    };
    let mut points = false;
    pay_out(zone, p, &from, drops, None, &mut points);
    if points && let Some(st) = zone.iface::<dyn Stats>() {
        st.send_updates(zone, None);
    }
}

/// Pays `p` drop `d` if they won it, and returns its row as paid (a won
/// row with what was given), or `None` when it can't be shown or paid.
fn pay(zone: &mut Zone, p: PlayerId, name: &str, d: &Drop, points: &mut bool) -> Option<LootRow> {
    if d.amount < 1 {
        return None;
    }
    let item = match d.kind {
        LootKind::Item => {
            let id = d
                .item
                .as_deref()
                .filter(|i| (1..=MAX_LOOT_ITEM).contains(&i.len()))?;
            Some(id.as_bytes().to_vec())
        }
        _ => None,
    };
    // a drop sure to be won was not really rolled for
    let roll = (d.need < 100).then(|| {
        (
            u8::try_from(d.roll.clamp(0, 100)).unwrap_or(0),
            u8::try_from(d.need.clamp(0, 100)).unwrap_or(0),
        )
    });
    let won = d.won;
    if roll.is_some_and(|(r, n)| (r <= n) != won) {
        tracing::warn!(target: "npc", pid = p.0, roll = d.roll, need = d.need, won, "loot whose roll doesn't say whether it was won: left out");
        return None;
    }
    let mut amount = d.amount;
    if won {
        amount = match d.kind {
            LootKind::Points => {
                let st = zone.iface::<dyn Stats>()?;
                let n = i32::try_from(d.amount).unwrap_or(i32::MAX);
                st.increment(zone, p, stat::FLAG_POINTS, n);
                *points = true;
                i64::from(n)
            }
            LootKind::Credits => {
                let notice = items::Notice::new(oss_proto::ext::shop::reason::KILL, name);
                let done = items::reward_wallets(zone, &[(p, d.amount, 0)], "npc loot", &notice);
                done.first()?.as_ref()?.money_delta
            }
            LootKind::Item => {
                let key = d.item.as_deref()?;
                dialogue::move_items(zone, p, key, d.amount, "npc loot")
            }
            LootKind::Xp => return None,
        };
        if amount < 1 {
            tracing::warn!(target: "npc", pid = p.0, kind = ?d.kind, "loot not paid");
            return None;
        }
    }
    Some(LootRow {
        kind: d.kind,
        amount: u32::try_from(amount).unwrap_or(u32::MAX),
        item,
        roll,
        won,
    })
}

/// A row as a classic client reads it.
fn describe(r: &LootRow) -> String {
    match r.kind {
        LootKind::Points => format!("{} points", r.amount),
        LootKind::Credits => format!("{} credits", r.amount),
        LootKind::Xp => format!("{} experience", r.amount),
        LootKind::Item => format!(
            "{} {}",
            r.amount,
            String::from_utf8_lossy(r.item.as_deref().unwrap_or_default())
        ),
    }
}

/// Drops what the layer holds of `players`, to be read again.
fn forget(zone: &Zone, players: impl Iterator<Item = PlayerId>) {
    if let Some(r) = zone.res.get::<Rpg>() {
        let mut held = lock(r);
        for p in players {
            held.remove(&p);
        }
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
