//! `nameeffects`: animated effects players wear on their names (spec page
//! `name-effects` 0.1.0, draft).
//!
//! A name effect (flames, sparkles, smoke, electric arcs, frost, stars in
//! orbit) is drawn by a pack round a player's name label, for everyone in
//! the arena who holds the pack. It changes nothing else. This module decides
//! who may wear which effect, remembers what each player wears, and tells
//! every client holding the pack, as `DATA` on that client's own `pack_idx`:
//! `ALL` when the client enters an arena or its pack asks with `HELLO`, and
//! `SET` when a player wearing an effect comes or goes, or an effect is put
//! on, changed or taken off. Classic clients, and clients without the pack,
//! see plain names.
//!
//! **Settings** (`global.conf`, read when the module loads):
//!
//! ```ini
//! [NameEffects]
//! Pack = foundation.name-fx        ; the pack that draws them, offered in [Packs]
//! Effect1 = Flames                 ; Effect<id> = <name>; the ids the pack draws
//! Effect2 = Sparkles
//! Effect6 = Orbit
//! Free = 2                         ; anyone may wear these (effect ids)
//! Staff = 6                        ; players in any group but default
//!
//! [NameEffectSquads]
//! Vanguard = 1                     ; members of squad Vanguard
//! ```
//!
//! **Earned effects** are grants of kind [`KIND`] (`name-effect`), id the
//! effect's id, kept per name by the `grants` module. Staff give them with
//! `?grant name-effect <name>:<effect> [reason]`, take them back with
//! `?revoke name-effect <name>:<effect>` and list a name's with `?grants
//! <name> name-effect`. Other modules call `grants::grant(zone,
//! "name-effect", name, id, by, reason)`.
//!
//! **Players** type `?nameeffect` to see the effects they may wear and the
//! one they wear, `?nameeffect <name or id>` to wear one, and `?nameeffect
//! off` to go plain (capability `cmd_nameeffect`). The choice is kept per
//! name (table `name_effect_worn`). A newly granted effect is worn at once
//! if the player wears none. An effect the player may no longer wear
//! (revoked, or no longer in the settings) is taken off. Staff and squad
//! effects are checked again when a player's group or squad changes while
//! they are on (capman's `GroupChanged`, core's `SquadChanged`), not only at
//! login.
//!
//! Load it after `persist`, `grants` and `extension`.
//!
//! Written from the `name-effects` spec page; no other implementation's code
//! or data was used.

use rusqlite::{Connection, params};

use crate::arena::ArenaId;
use crate::commands::Invocation;
use crate::config::ConfigFile;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::time::{TICKS_PER_SECOND, Ticks};
use crate::zone::Zone;

use super::capman::{DEFAULT_GROUP, GroupChanged, Groups};
use super::chat::message;
use super::core::{Action, PlayerAction, SquadChanged};
use super::extension::{self, ExtensionData};
use super::grants::{self, Kind};
use super::persist;

/// The `grants` kind of name effects.
pub const KIND: &str = "name-effect";

/// The reference pack, served when `[NameEffects]` doesn't set `Pack`.
pub const DEFAULT_PACK_ID: &str = "foundation.name-fx";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS name_effect_worn (
    name TEXT NOT NULL PRIMARY KEY,
    effect INTEGER NOT NULL
);
";

/// Longest effect name, in characters.
const NAME_MAX: usize = 32;

/// The name-effects messages: the bytes of the spec page `name-effects`.
pub mod codec {
    /// `HELLO`'s type byte (client to server).
    pub const HELLO: u8 = 0x01;
    /// `ALL`'s type byte.
    pub const ALL: u8 = 0x11;
    /// `SET`'s type byte.
    pub const SET: u8 = 0x12;
    /// The most entries one message carries.
    pub const MAX_ENTRIES: usize = 150;
    /// A pid no player has.
    const NO_PID: u16 = 0xFFFF;

    /// Why a payload is refused, named as the spec names it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum NameEffectsError {
        /// The payload ended before the message's last field.
        Truncated,
        /// The first byte is not a name-effects message type.
        UnknownMsg,
        /// A field outside its range.
        Malformed,
    }

    impl NameEffectsError {
        /// The spec's error code.
        pub fn code(self) -> &'static str {
            match self {
                NameEffectsError::Truncated => "truncated",
                NameEffectsError::UnknownMsg => "unknown_msg",
                NameEffectsError::Malformed => "malformed",
            }
        }
    }

    /// A name-effects message. Entries are `(pid, effect)`, effect 0 for a
    /// plain name.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum NameEffectsMessage {
        /// `HELLO` (0x01): the pack asks for the table.
        Hello,
        /// `ALL` (0x11): every effect worn in the arena.
        All(Vec<(u16, u8)>),
        /// `SET` (0x12): changes.
        Set(Vec<(u16, u8)>),
    }

    fn check(entries: &[(u16, u8)], all: bool) -> Result<(), NameEffectsError> {
        if entries.len() > MAX_ENTRIES || (!all && entries.is_empty()) {
            return Err(NameEffectsError::Malformed);
        }
        for (i, &(pid, effect)) in entries.iter().enumerate() {
            if pid == NO_PID || (all && effect == 0) || entries[..i].iter().any(|&(p, _)| p == pid)
            {
                return Err(NameEffectsError::Malformed);
            }
        }
        Ok(())
    }

    impl NameEffectsMessage {
        /// Decodes a `DATA` payload.
        pub fn decode(b: &[u8]) -> Result<NameEffectsMessage, NameEffectsError> {
            let all = match b.first() {
                None => return Err(NameEffectsError::Truncated),
                Some(&HELLO) => return Ok(NameEffectsMessage::Hello),
                Some(&ALL) => true,
                Some(&SET) => false,
                Some(_) => return Err(NameEffectsError::UnknownMsg),
            };
            let Some(&count) = b.get(1) else {
                return Err(NameEffectsError::Truncated);
            };
            let count = usize::from(count);
            if count > MAX_ENTRIES || (!all && count == 0) {
                return Err(NameEffectsError::Malformed);
            }
            let body = b.get(2..2 + 3 * count).ok_or(NameEffectsError::Truncated)?;
            let entries: Vec<(u16, u8)> = body
                .as_chunks::<3>()
                .0
                .iter()
                .map(|&[lo, hi, effect]| (u16::from_le_bytes([lo, hi]), effect))
                .collect();
            check(&entries, all)?;
            Ok(if all {
                NameEffectsMessage::All(entries)
            } else {
                NameEffectsMessage::Set(entries)
            })
        }

        /// Encodes the message, refusing what [`decode`](Self::decode)
        /// would call malformed.
        pub fn encode(&self) -> Result<Vec<u8>, NameEffectsError> {
            let (kind, entries, all) = match self {
                NameEffectsMessage::Hello => return Ok(vec![HELLO]),
                NameEffectsMessage::All(e) => (ALL, e, true),
                NameEffectsMessage::Set(e) => (SET, e, false),
            };
            check(entries, all)?;
            let mut out = Vec::with_capacity(2 + 3 * entries.len());
            out.push(kind);
            out.push(entries.len() as u8);
            for &(pid, effect) in entries {
                out.extend_from_slice(&pid.to_le_bytes());
                out.push(effect);
            }
            Ok(out)
        }
    }

    /// The payloads that tell a client the whole table `entries` (effect
    /// 0 entries are left out): one `ALL`, then `SET`s for what doesn't fit.
    pub fn table(entries: &[(u16, u8)]) -> Vec<Vec<u8>> {
        let worn: Vec<(u16, u8)> = entries.iter().copied().filter(|e| e.1 != 0).collect();
        let mut chunks = worn.chunks(MAX_ENTRIES);
        let first = chunks.next().unwrap_or(&[]).to_vec();
        std::iter::once(NameEffectsMessage::All(first))
            .chain(chunks.map(|c| NameEffectsMessage::Set(c.to_vec())))
            .filter_map(|m| m.encode().ok())
            .collect()
    }
}

use codec::NameEffectsMessage;

/// One effect: an id the pack draws, and its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effect {
    pub id: u8,
    pub name: String,
}

/// The zone's effects and who may wear them, from `[NameEffects]` and
/// `[NameEffectSquads]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    /// The pack that draws them.
    pub pack: String,
    /// In ascending id.
    pub effects: Vec<Effect>,
    /// Effects anyone may wear.
    pub free: Vec<u8>,
    /// Effects players in a group other than `default` may wear.
    pub staff: Vec<u8>,
    /// Effects a squad's members may wear, by squad name (compared without
    /// case).
    pub squads: Vec<(String, Vec<u8>)>,
}

impl Catalog {
    /// The effect with id `id`.
    pub fn effect(&self, id: u8) -> Option<&Effect> {
        self.effects.iter().find(|e| e.id == id)
    }

    /// The effect a player means by `text`: its id or its name.
    pub fn find(&self, text: &str) -> Option<&Effect> {
        let text = text.trim();
        text.parse::<u8>()
            .ok()
            .and_then(|id| self.effect(id))
            .or_else(|| {
                self.effects
                    .iter()
                    .find(|e| e.name.eq_ignore_ascii_case(text))
            })
    }

    /// The effects someone may wear whose stored grants are `granted`, who
    /// is staff or not, and in squad `squad`: in ascending id, each once.
    pub fn allowed(&self, granted: &[u8], staff: bool, squad: &str) -> Vec<u8> {
        let mut out: Vec<u8> = granted
            .iter()
            .chain(&self.free)
            .chain(if staff { &self.staff[..] } else { &[] })
            .chain(
                self.squads
                    .iter()
                    .filter(|(s, _)| !squad.is_empty() && s.eq_ignore_ascii_case(squad))
                    .flat_map(|(_, ids)| ids),
            )
            .copied()
            .filter(|id| self.effect(*id).is_some())
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }
}

/// Effect ids 1–255, space or comma separated.
fn parse_ids(s: &str) -> Option<Vec<u8>> {
    s.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| !w.is_empty())
        .map(|w| w.parse::<u8>().ok().filter(|&id| id != 0))
        .collect()
}

/// The catalogue the settings describe, and a warning for each line it
/// can't use.
pub fn catalog_from_config(cfg: &ConfigFile) -> (Catalog, Vec<String>) {
    let mut warnings = Vec::new();
    let mut cat = Catalog {
        pack: cfg
            .get("NameEffects", "Pack")
            .map(str::trim)
            .unwrap_or(DEFAULT_PACK_ID)
            .to_owned(),
        ..Default::default()
    };
    if !extension::valid_pack_id(&cat.pack) {
        warnings.push("NameEffects:Pack: the id of the pack drawing the effects".to_owned());
        cat.pack.clear();
    }
    let mut lists: [(&str, &mut Vec<u8>); 2] = [("Free", &mut cat.free), ("Staff", &mut cat.staff)];
    for (key, list) in &mut lists {
        if let Some(v) = cfg.get("NameEffects", key) {
            match parse_ids(v) {
                Some(ids) => **list = ids,
                None => warnings.push(format!("NameEffects:{key}: effect ids 1-255")),
            }
        }
    }
    for (full, value) in cfg.iter() {
        let Some((section, key)) = full.split_once(':') else {
            continue;
        };
        if section.eq_ignore_ascii_case("NameEffects")
            && let Some(id) = key
                .get(..6)
                .filter(|p| p.eq_ignore_ascii_case("Effect"))
                .and_then(|_| key[6..].parse::<u8>().ok())
                .filter(|id| *id != 0)
        {
            let name = value.trim();
            if (1..=NAME_MAX).contains(&name.chars().count())
                && !cat.effects.iter().any(|e| e.id == id)
            {
                cat.effects.push(Effect {
                    id,
                    name: name.to_owned(),
                });
            } else {
                warnings.push(format!(
                    "NameEffects:{key}: <name of 1-{NAME_MAX} characters>, once"
                ));
            }
        } else if section.eq_ignore_ascii_case("NameEffectSquads") {
            match parse_ids(value) {
                Some(ids) if !key.trim().is_empty() => {
                    cat.squads.push((key.trim().to_owned(), ids))
                }
                _ => warnings.push(format!("NameEffectSquads:{key}: effect ids 1-255")),
            }
        }
    }
    cat.effects.sort_by_key(|e| e.id);
    for (what, ids) in [("Free", &cat.free), ("Staff", &cat.staff)] {
        for id in ids.iter().filter(|id| cat.effect(**id).is_none()) {
            warnings.push(format!("NameEffects:{what}: there is no Effect{id}"));
        }
    }
    (cat, warnings)
}

/// Why a wear was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameEffectError {
    /// The module is not loaded, or the player is not online.
    Unavailable,
    /// No such effect in the settings.
    NoSuchEffect,
    /// The player may not wear that effect.
    NotAllowed,
}

/// The loaded catalogue (a zone resource).
struct NameEffects {
    catalog: Catalog,
    /// The module, for its timers.
    owner: Owner,
    /// Numbers waiting `HELLO`s, so a timer answers only its own.
    next_hello: u64,
}

/// The effect an online player wears (a player extension).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Worn(u8);

/// When the player's pack last had a `HELLO` answered.
#[derive(Debug, Clone, Copy)]
struct HelloAnswered(Ticks);

/// A `HELLO` that came within a second of the last answer, waiting for the
/// second to be up, in this arena (a player extension). One per player. The
/// number is its timer's: a timer left over from before a leave answers
/// nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HelloWaiting(ArenaId, u64);

fn catalog(zone: &Zone) -> Option<&Catalog> {
    zone.res.get::<NameEffects>().map(|s| &s.catalog)
}

fn key(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

fn read_worn(db: &Connection, name: &str) -> rusqlite::Result<Option<u8>> {
    let mut st = db.prepare("SELECT effect FROM name_effect_worn WHERE name = ?1")?;
    let mut rows = st.query_map(params![name], |r| r.get::<_, i64>(0))?;
    Ok(rows
        .next()
        .and_then(Result::ok)
        .and_then(|v| u8::try_from(v).ok())
        .filter(|&v| v != 0))
}

fn write_worn(db: &Connection, name: &str, effect: Option<u8>) -> rusqlite::Result<()> {
    match effect {
        Some(id) => db.execute(
            "INSERT INTO name_effect_worn (name, effect) VALUES (?1, ?2)
             ON CONFLICT (name) DO UPDATE SET effect = excluded.effect",
            params![name, id],
        ),
        None => db.execute(
            "DELETE FROM name_effect_worn WHERE name = ?1",
            params![name],
        ),
    }
    .map(|_| ())
}

fn store(zone: &Zone, player: PlayerId, effect: Option<u8>) {
    let Some(name) = zone.players.get(player).map(|p| key(&p.name)) else {
        return;
    };
    if let Some(Err(e)) = persist::with_db(zone, |db| write_worn(db, &name, effect)) {
        tracing::warn!(target: "nameeffects", %name, error = %e, "storing the worn effect");
    }
}

fn is_staff(zone: &Zone, player: PlayerId) -> bool {
    zone.iface::<dyn Groups>()
        .is_some_and(|g| g.group(zone, player) != DEFAULT_GROUP)
}

/// The effects online `player` may wear now.
fn allowed_for(zone: &Zone, player: PlayerId) -> Vec<u8> {
    let Some(cat) = catalog(zone) else {
        return Vec::new();
    };
    let granted: Vec<u8> = grants::held(zone, player, KIND)
        .into_iter()
        .filter_map(|id| u8::try_from(id).ok())
        .collect();
    let squad = zone
        .players
        .get(player)
        .map(|p| p.squad.clone())
        .unwrap_or_default();
    cat.allowed(&granted, is_staff(zone, player), &squad)
}

/// The effect online `player` wears, if any.
pub fn worn(zone: &Zone, player: PlayerId) -> Option<u8> {
    zone.players
        .get(player)
        .and_then(|p| p.ext.get::<Worn>())
        .map(|w| w.0)
}

/// Sends `payload` to every player in `arena` holding the pack, but
/// `except`.
fn send_arena(zone: &mut Zone, arena: ArenaId, except: Option<PlayerId>, payload: &[u8]) {
    let Some(pack) = catalog(zone).map(|c| c.pack.clone()) else {
        return;
    };
    let to: Vec<PlayerId> = zone
        .players
        .in_arena(arena)
        .map(|p| p.id)
        .filter(|&p| Some(p) != except)
        .collect();
    for p in to {
        if extension::has_pack(zone, p, &pack) {
            extension::send_data(zone, p, &pack, payload);
        }
    }
}

/// Tells every holder in `player`'s arena what `player` wears now.
fn announce(zone: &mut Zone, player: PlayerId, effect: Option<u8>) {
    let Some(arena) = zone.players.get(player).and_then(|p| p.arena) else {
        return;
    };
    if let Ok(payload) = NameEffectsMessage::Set(vec![(player.0, effect.unwrap_or(0))]).encode() {
        send_arena(zone, arena, None, &payload);
    }
}

/// Sets what `player` wears (already checked), and tells the arena if that
/// changed.
fn set_worn(zone: &mut Zone, player: PlayerId, effect: Option<u8>) {
    let before = worn(zone, player);
    let Some(p) = zone.players.get_mut(player) else {
        return;
    };
    match effect {
        Some(id) => {
            p.ext.insert(Worn(id));
        }
        None => {
            p.ext.remove::<Worn>();
        }
    }
    if before != effect {
        announce(zone, player, effect);
    }
}

/// Sends `player` the whole table of `arena`, if it holds the pack.
fn send_table(zone: &mut Zone, player: PlayerId, arena: ArenaId) {
    let Some(pack) = catalog(zone).map(|c| c.pack.clone()) else {
        return;
    };
    if !extension::has_pack(zone, player, &pack) {
        return;
    }
    let entries: Vec<(u16, u8)> = zone
        .players
        .in_arena(arena)
        .filter_map(|p| p.ext.get::<Worn>().map(|w| (p.id.0, w.0)))
        .collect();
    for payload in codec::table(&entries) {
        extension::send_data(zone, player, &pack, &payload);
    }
    let now = zone.now();
    if let Some(p) = zone.players.get_mut(player) {
        p.ext.insert(HelloAnswered(now));
    }
}

fn on_connect(zone: &mut Zone, player: PlayerId) {
    let Some(name) = zone.players.get(player).map(|p| key(&p.name)) else {
        return;
    };
    let stored = match persist::with_db(zone, |db| read_worn(db, &name)) {
        Some(Ok(found)) => found,
        Some(Err(e)) => {
            tracing::warn!(target: "nameeffects", %name, error = %e, "reading the worn effect; none worn");
            None
        }
        None => return,
    };
    let effect = stored.filter(|id| allowed_for(zone, player).contains(id));
    if stored.is_some() && effect.is_none() {
        store(zone, player, None);
    }
    set_worn(zone, player, effect);
}

fn on_enter(zone: &mut Zone, player: PlayerId, arena: ArenaId) {
    if let Some(effect) = worn(zone, player)
        && let Ok(payload) = NameEffectsMessage::Set(vec![(player.0, effect)]).encode()
    {
        send_arena(zone, arena, Some(player), &payload);
    }
    send_table(zone, player, arena);
}

fn on_leave(zone: &mut Zone, player: PlayerId, arena: Option<ArenaId>) {
    if let Some(p) = zone.players.get_mut(player) {
        p.ext.remove::<HelloAnswered>();
        p.ext.remove::<HelloWaiting>();
    }
    let Some(arena) = arena else {
        return;
    };
    if worn(zone, player).is_some()
        && let Ok(payload) = NameEffectsMessage::Set(vec![(player.0, 0)]).encode()
    {
        send_arena(zone, arena, Some(player), &payload);
    }
}

/// `DATA` from a client on the pack: a `HELLO` is answered with the table,
/// at most once a second. One within a second of the last answer waits for
/// the second to be up (one waiting answer per player, dropped if the player
/// leaves the arena first). Anything else is ignored.
fn on_data(zone: &mut Zone, ev: &ExtensionData) {
    if catalog(zone).is_none_or(|c| c.pack != ev.pack_id)
        || NameEffectsMessage::decode(&ev.payload) != Ok(NameEffectsMessage::Hello)
    {
        return;
    }
    let Some(arena) = zone.players.get(ev.player).and_then(|p| p.arena) else {
        return;
    };
    let now = zone.now();
    let Some(p) = zone.players.get_mut(ev.player) else {
        return;
    };
    let since = p.ext.get::<HelloAnswered>().map(|h| now.since(h.0));
    match since {
        Some(since) if since < TICKS_PER_SECOND => {
            if p.ext.get::<HelloWaiting>().is_some() {
                return;
            }
            let Some(state) = zone.res.get_mut::<NameEffects>() else {
                return;
            };
            let (owner, seq) = (state.owner, state.next_hello);
            state.next_hello += 1;
            if let Some(p) = zone.players.get_mut(ev.player) {
                p.ext.insert(HelloWaiting(arena, seq));
            }
            let player = ev.player;
            zone.set_timer(owner, TICKS_PER_SECOND - since, 0, move |z| {
                answer_waiting(z, player, seq);
                false
            });
        }
        _ => send_table(zone, ev.player, arena),
    }
}

/// Answers waiting `HELLO` number `seq`, if it is still waiting (not
/// dropped by a leave, nor replaced by a later one) and the player is still
/// in the arena it came from.
fn answer_waiting(zone: &mut Zone, player: PlayerId, seq: u64) {
    let Some(p) = zone.players.get_mut(player) else {
        return;
    };
    let Some(&HelloWaiting(arena, waiting)) = p.ext.get::<HelloWaiting>() else {
        return;
    };
    if waiting != seq {
        return;
    }
    p.ext.remove::<HelloWaiting>();
    if p.arena == Some(arena) {
        send_table(zone, player, arena);
    }
}

/// The `name-effect` kind's id for what staff typed: an effect id or name.
fn find_kind(zone: &Zone, text: &str) -> Option<u32> {
    catalog(zone)?.find(text).map(|e| u32::from(e.id))
}

/// The `name-effect` kind's name for an effect id.
fn describe_kind(zone: &Zone, id: u32) -> Option<String> {
    let id = u8::try_from(id).ok()?;
    catalog(zone)?.effect(id).map(|e| e.name.clone())
}

/// The `name-effect` kind's items, by the names [`describe_kind`] gives.
fn list_kind(zone: &Zone) -> Vec<grants::Listed> {
    catalog(zone).map_or_else(Vec::new, |c| {
        c.effects
            .iter()
            .map(|e| grants::Listed::named(u32::from(e.id), e.name.clone()))
            .collect()
    })
}

/// An online player was given or lost an effect (the `grants` module): a
/// new one is worn at once if they wear none, and one they may no longer
/// wear comes off.
fn kind_changed(zone: &mut Zone, player: PlayerId, id: u32, given: bool) {
    let now = worn(zone, player);
    if given {
        if now.is_none()
            && let Ok(id) = u8::try_from(id)
            && allowed_for(zone, player).contains(&id)
        {
            store(zone, player, Some(id));
            set_worn(zone, player, Some(id));
        }
    } else {
        recheck(zone, player);
    }
}

/// Takes off online `player`'s effect if they may no longer wear it: on a
/// revoke, and when their group (capman's `GroupChanged`) or squad (core's
/// `SquadChanged`) changes, which can end a staff or squad effect.
fn recheck(zone: &mut Zone, player: PlayerId) {
    if let Some(effect) = worn(zone, player)
        && !allowed_for(zone, player).contains(&effect)
    {
        store(zone, player, None);
        set_worn(zone, player, None);
    }
}

/// Online `player` wears effect `id`, and the choice is stored.
pub fn wear(zone: &mut Zone, player: PlayerId, id: u8) -> Result<(), NameEffectError> {
    let cat = catalog(zone).ok_or(NameEffectError::Unavailable)?;
    cat.effect(id).ok_or(NameEffectError::NoSuchEffect)?;
    if zone.players.get(player).is_none() {
        return Err(NameEffectError::Unavailable);
    }
    if !allowed_for(zone, player).contains(&id) {
        return Err(NameEffectError::NotAllowed);
    }
    store(zone, player, Some(id));
    set_worn(zone, player, Some(id));
    Ok(())
}

/// Online `player` goes back to a plain name, and the choice is stored.
pub fn unwear(zone: &mut Zone, player: PlayerId) {
    if worn(zone, player).is_some() {
        store(zone, player, None);
        set_worn(zone, player, None);
    }
}

fn describe(cat: &Catalog, ids: &[u8]) -> String {
    ids.iter()
        .filter_map(|id| cat.effect(*id))
        .map(|e| format!("{} ({})", e.name, e.id))
        .collect::<Vec<_>>()
        .join(", ")
}

fn c_nameeffect(zone: &mut Zone, inv: &Invocation<'_>) {
    let me = inv.sender;
    let Some(cat) = catalog(zone).cloned() else {
        return;
    };
    let text = inv.params.trim();
    if text.is_empty() {
        let allowed = allowed_for(zone, me);
        if allowed.is_empty() {
            message(zone, me, "You have no name effects to wear.");
            return;
        }
        message(
            zone,
            me,
            &format!("Name effects you may wear: {}", describe(&cat, &allowed)),
        );
        let line = match worn(zone, me).and_then(|id| cat.effect(id)) {
            Some(e) => format!("You wear {}. ?nameeffect off takes it off.", e.name),
            None => "You wear none. ?nameeffect <name> wears one; others see it if they have the effects pack.".to_owned(),
        };
        message(zone, me, &line);
    } else if text.eq_ignore_ascii_case("off") {
        unwear(zone, me);
        message(zone, me, "Back to a plain name.");
    } else {
        let Some(effect) = cat.find(text) else {
            message(zone, me, "No such name effect. ?nameeffect lists yours.");
            return;
        };
        let line = match wear(zone, me, effect.id) {
            Ok(()) => format!("You wear {} on your name.", effect.name),
            Err(NameEffectError::NotAllowed) => format!("{} is not yours to wear.", effect.name),
            Err(_) => "Name effects are not available right now.".to_owned(),
        };
        message(zone, me, &line);
    }
}

/// The `nameeffects` module. Load it after `persist`, `grants` and
/// `extension`.
pub struct NameEffectsModule;

impl Module for NameEffectsModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        let failed = |reason: &str| ModuleError::Failed {
            module: "nameeffects".into(),
            reason: reason.into(),
        };
        let kind = Kind {
            owner: me,
            find: find_kind,
            describe: describe_kind,
            list: list_kind,
            changed: kind_changed,
        };
        if grants::register_kind(zone, KIND, kind).is_err() {
            return Err(failed("load grants first"));
        }
        match persist::with_db(zone, |db| db.execute_batch(SCHEMA)) {
            Some(Ok(())) => {}
            Some(Err(e)) => {
                grants::unregister_kinds(zone, me);
                return Err(failed(&format!("creating the table: {e}")));
            }
            None => {
                grants::unregister_kinds(zone, me);
                return Err(failed("load persist first"));
            }
        }
        let (catalog, warnings) = catalog_from_config(zone.cfg.global());
        for w in &warnings {
            tracing::warn!(target: "nameeffects", "settings: {w}");
        }
        tracing::info!(target: "nameeffects", effects = catalog.effects.len(), pack = %catalog.pack, "name effects loaded");
        zone.res.insert(NameEffects {
            catalog,
            owner: me,
            next_hello: 0,
        });
        zone.on::<PlayerAction>(me, Scope::Global, |z, ev| match (ev.action, ev.arena) {
            (Action::Connect, _) => on_connect(z, ev.player),
            (Action::EnterArena, Some(arena)) => on_enter(z, ev.player, arena),
            (Action::LeaveArena, arena) => on_leave(z, ev.player, arena),
            (Action::Disconnect, _) => {
                if let Some(p) = z.players.get_mut(ev.player) {
                    p.ext.remove::<Worn>();
                    p.ext.remove::<HelloAnswered>();
                    p.ext.remove::<HelloWaiting>();
                }
            }
            _ => {}
        });
        zone.on::<ExtensionData>(me, Scope::Global, on_data);
        zone.on::<GroupChanged>(me, Scope::Global, |z, ev| recheck(z, ev.player));
        zone.on::<SquadChanged>(me, Scope::Global, |z, ev| recheck(z, ev.player));
        zone.add_command(
            me,
            "nameeffect",
            None,
            Some("Module: nameeffects\nTargets: none\nArgs: [<effect name or id> | off]\nLists the name effects you may wear, wears one, or takes it off. Everyone with the effects pack sees it.\n"),
            c_nameeffect,
        );
        // Players already logged in (the module loaded late) get theirs
        // now, and holders in an arena the whole table.
        for id in zone.players.ids() {
            on_connect(zone, id);
        }
        for id in zone.players.ids() {
            if let Some(arena) = zone.players.get(id).and_then(|p| p.arena) {
                send_table(zone, id, arena);
            }
        }
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, me: Owner) {
        grants::unregister_kinds(zone, me);
        for id in zone.players.ids() {
            set_worn(zone, id, None);
            if let Some(p) = zone.players.get_mut(id) {
                p.ext.remove::<HelloAnswered>();
                p.ext.remove::<HelloWaiting>();
            }
        }
        zone.res.remove::<NameEffects>();
    }
}

#[cfg(test)]
mod tests {
    use super::codec::{MAX_ENTRIES, table};
    use super::*;

    fn cfg(text: &str) -> ConfigFile {
        ConfigFile::from_text(text)
    }

    #[test]
    fn settings_make_a_catalogue() {
        let (cat, warnings) = catalog_from_config(&cfg(
            "[NameEffects]\nEffect2 = Sparkles\nEffect1 = Flames\nEffect6 = Orbit\nEffect0 = Zero\nEffect7 =\nEffect300 = Big\nFree = 1\nStaff = 6 9\n[NameEffectSquads]\nVanguard = 2, 6\n",
        ));
        assert_eq!(cat.pack, DEFAULT_PACK_ID, "the reference pack by default");
        assert_eq!(
            cat.effects.iter().map(|e| e.id).collect::<Vec<_>>(),
            [1, 2, 6]
        );
        assert_eq!(cat.free, [1]);
        assert_eq!(cat.squads, [("Vanguard".to_owned(), vec![2, 6])]);
        // Effect7 has no name; Staff names a missing Effect9. Effect0 and
        // Effect300 are not effect keys at all.
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(cat.find("sparkles").map(|e| e.id), Some(2));
        assert_eq!(cat.find(" 6 ").map(|e| e.id), Some(6));
        assert_eq!(cat.find("3"), None);
    }

    #[test]
    fn who_may_wear_what() {
        let (cat, _) = catalog_from_config(&cfg(
            "[NameEffects]\nPack = example.fx\nEffect1 = Flames\nEffect2 = Sparkles\nEffect3 = Smoke\nFree = 1\nStaff = 3\n[NameEffectSquads]\nVanguard = 2\n",
        ));
        assert_eq!(cat.pack, "example.fx");
        assert_eq!(cat.allowed(&[], false, ""), [1]);
        assert_eq!(cat.allowed(&[], true, ""), [1, 3]);
        assert_eq!(cat.allowed(&[], false, "VANGUARD"), [1, 2]);
        assert_eq!(
            cat.allowed(&[2, 9], false, "x"),
            [1, 2],
            "unknown grants drop"
        );
    }

    #[test]
    fn a_bad_pack_is_reported() {
        let (cat, warnings) = catalog_from_config(&cfg("[NameEffects]\nPack = Not A Pack\n"));
        assert!(cat.pack.is_empty());
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn a_big_table_is_one_all_then_sets() {
        let entries: Vec<(u16, u8)> = (0..400).map(|i| (i, (i % 3) as u8)).collect();
        let worn = entries.iter().filter(|e| e.1 != 0).count();
        let payloads = table(&entries);
        assert_eq!(payloads.len(), worn.div_ceil(MAX_ENTRIES));
        assert_eq!(payloads[0][0], codec::ALL);
        assert!(payloads[1..].iter().all(|p| p[0] == codec::SET));
        assert!(payloads.iter().all(|p| p.len() <= 2 + 3 * MAX_ENTRIES));
        assert_eq!(table(&[(4, 0)]), [vec![codec::ALL, 0]], "nobody wears one");
    }
}
