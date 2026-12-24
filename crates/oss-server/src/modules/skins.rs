//! `skins`: ship skins players wear (spec page `ship-visual` 0.3.0, "Skins").
//!
//! A skin changes how one player's ship looks to everyone in the arena and
//! nothing else: the ship keeps its radius, physics and settings. Skins are
//! ship sheets in a pack that declare `skin_ships`; this module decides who
//! may wear which, remembers what each player wears on each ship, and hands
//! that to the `shipvisual` module, which sends it to every client granted
//! `ship_visual` as the stock radius with the skin's sheet. Clients check the
//! sheet themselves and draw it only if it is a valid skin for that ship, so
//! a skin can't hide a ship or make it look like another. Classic clients,
//! and clients without the pack, see the stock ship. An arena whose
//! `[ShipVisual]` gives a ship a visual of its own (a larger hull) shows that
//! instead of a skin.
//!
//! **Settings** (`global.conf`, read when the module loads):
//!
//! ```ini
//! [Skins]
//! Pack = example.skins             ; the pack with the sheets, offered in [Packs]
//! Skin1 = Warbird, Ember           ; Skin<sheet id> = <ships>, <name>
//! Skin2 = Warbird, Glacier
//! Skin3 = Warbird Javelin, Gold    ; ships by name, 1-8 or all
//! Free = 1                         ; anyone may wear these (skin ids)
//! Staff = 3                        ; players in any group but default
//!
//! [SkinSquads]
//! Vanguard = 2                     ; members of squad Vanguard
//! ```
//!
//! **Earned skins** are grants of kind [`KIND`] (`skin`), id the skin's
//! sheet id, kept per name by the `grants` module. Staff give them with
//! `?grant skin <name>:<skin> [reason]`, take them back with `?revoke skin
//! <name>:<skin>` and list a name's with `?grants <name> skin`. Other modules
//! call `grants::grant(zone, "skin", name, id, by, reason)`: an event, a
//! score or a site account can give a skin the same way.
//!
//! **Players** type `?skin` to see the skins they may wear and what each ship
//! wears, `?skin <name or id>` to wear one, and `?skin off [ship]` to go back
//! to stock (capability `cmd_skin`). The choice is kept per name and ship
//! (table `skin_worn`). A newly granted skin is worn at once on any of its
//! ships that wears none. A skin the player may no longer wear (revoked, or
//! no longer in the settings) is taken off. Squad and staff skins are
//! checked again when a player's squad or group changes while they are on
//! (capman's `GroupChanged`, core's `SquadChanged`), not only at login.
//!
//! A skin taken out of the settings stays in the `grants` table for the
//! names that earned it, and is worn again if it comes back. `?revoke skin
//! <name>:<id>` takes such a grant back by its id. Grants are kept by player
//! name: see the `grants` module on why a zone that lets anyone log in under
//! any name can't protect them.
//!
//! Load it after `persist`, `grants`, `extension` and `shipvisual`.
//!
//! Written from the `ship-visual` spec page; no other implementation's code
//! or data was used.

use rusqlite::{Connection, params};

use crate::clientset::names::SHIP_NAMES;
use crate::commands::Invocation;
use crate::config::ConfigFile;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

use super::capman::{DEFAULT_GROUP, GroupChanged, Groups};
use super::chat::message;
use super::core::{Action, PlayerAction, SquadChanged};
use super::extension::{self, ShipVisuals};
use super::grants::{self, Kind};
use super::persist;
use super::shipvisual::{self, WornSkins};

/// The `grants` kind of skins.
pub const KIND: &str = "skin";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS skin_worn (
    name TEXT NOT NULL,
    ship INTEGER NOT NULL,
    skin INTEGER NOT NULL,
    PRIMARY KEY (name, ship)
);
";

/// Longest skin name, in characters (the spec's `name`).
const NAME_MAX: usize = 32;

/// One skin: a sheet in the pack, the ships that may wear it (bit `n` for
/// ship `n`, 0–7) and its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skin {
    pub id: u16,
    pub ships: u8,
    pub name: String,
}

/// The zone's skins and who may wear them, from `[Skins]` and
/// `[SkinSquads]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    /// The pack holding the sheets.
    pub pack: String,
    /// In ascending id.
    pub skins: Vec<Skin>,
    /// Skins anyone may wear.
    pub free: Vec<u16>,
    /// Skins players in a group other than `default` may wear.
    pub staff: Vec<u16>,
    /// Skins a squad's members may wear, by squad name (compared without
    /// case).
    pub squads: Vec<(String, Vec<u16>)>,
}

impl Catalog {
    /// The skin with id `id`.
    pub fn skin(&self, id: u16) -> Option<&Skin> {
        self.skins.iter().find(|s| s.id == id)
    }

    /// The skin a player means by `text`: its id or its name.
    pub fn find(&self, text: &str) -> Option<&Skin> {
        let text = text.trim();
        text.parse::<u16>()
            .ok()
            .and_then(|id| self.skin(id))
            .or_else(|| {
                self.skins
                    .iter()
                    .find(|s| s.name.eq_ignore_ascii_case(text))
            })
    }

    /// The skins someone may wear whose stored grants are `granted`, who is
    /// staff or not, and in squad `squad`: in ascending id, each once.
    pub fn allowed(&self, granted: &[u16], staff: bool, squad: &str) -> Vec<u16> {
        let mut out: Vec<u16> = granted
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
            .filter(|id| self.skin(*id).is_some())
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }
}

/// Ships by name, number 1–8 or `all`, space separated, as a mask with bit
/// `n` for ship `n` (0–7).
pub(super) fn parse_ships(s: &str) -> Option<u8> {
    let mut mask = 0u8;
    for w in s.split_whitespace() {
        if w.eq_ignore_ascii_case("all") {
            mask = 0xFF;
        } else if let Some(i) = SHIP_NAMES.iter().position(|n| n.eq_ignore_ascii_case(w)) {
            mask |= 1 << i;
        } else {
            match w.parse::<u8>() {
                Ok(n @ 1..=8) => mask |= 1 << (n - 1),
                _ => return None,
            }
        }
    }
    (mask != 0).then_some(mask)
}

/// Skin ids, space or comma separated.
fn parse_ids(s: &str) -> Option<Vec<u16>> {
    s.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| !w.is_empty())
        .map(|w| w.parse::<u16>().ok().filter(|&id| id != 0))
        .collect()
}

/// The catalogue the settings describe, and a warning for each line it
/// can't use.
pub fn catalog_from_config(cfg: &ConfigFile) -> (Catalog, Vec<String>) {
    let mut warnings = Vec::new();
    let mut cat = Catalog {
        pack: cfg.get("Skins", "Pack").unwrap_or("").trim().to_owned(),
        ..Default::default()
    };
    if !extension::valid_pack_id(&cat.pack) {
        warnings.push("Skins:Pack: the id of the pack holding the skins".to_owned());
        cat.pack.clear();
    }
    let mut lists: [(&str, &mut Vec<u16>); 2] =
        [("Free", &mut cat.free), ("Staff", &mut cat.staff)];
    for (key, list) in &mut lists {
        if let Some(v) = cfg.get("Skins", key) {
            match parse_ids(v) {
                Some(ids) => **list = ids,
                None => warnings.push(format!("Skins:{key}: skin ids 1-65535")),
            }
        }
    }
    for (full, value) in cfg.iter() {
        let Some((section, key)) = full.split_once(':') else {
            continue;
        };
        if section.eq_ignore_ascii_case("Skins")
            && let Some(id) = key
                .get(..4)
                .filter(|p| p.eq_ignore_ascii_case("Skin"))
                .and_then(|_| key[4..].parse::<u16>().ok())
                .filter(|id| *id != 0)
        {
            let skin = value.split_once(',').and_then(|(ships, name)| {
                let name = name.trim();
                let ships = parse_ships(ships)?;
                (1..=NAME_MAX)
                    .contains(&name.chars().count())
                    .then(|| Skin {
                        id,
                        ships,
                        name: name.to_owned(),
                    })
            });
            match skin {
                Some(s) if !cat.skins.iter().any(|o| o.id == id) => cat.skins.push(s),
                _ => warnings.push(format!(
                    "Skins:{key}: <ships>, <name of 1-{NAME_MAX} characters>, once"
                )),
            }
        } else if section.eq_ignore_ascii_case("SkinSquads") {
            match parse_ids(value) {
                Some(ids) if !key.trim().is_empty() => {
                    cat.squads.push((key.trim().to_owned(), ids))
                }
                _ => warnings.push(format!("SkinSquads:{key}: skin ids 1-65535")),
            }
        }
    }
    cat.skins.sort_by_key(|s| s.id);
    for (what, ids) in [("Free", &cat.free), ("Staff", &cat.staff)] {
        for id in ids.iter().filter(|id| cat.skin(**id).is_none()) {
            warnings.push(format!("Skins:{what}: there is no Skin{id}"));
        }
    }
    (cat, warnings)
}

/// Why a wear was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkinError {
    /// The module is not loaded, or the database is unavailable.
    Unavailable,
    /// No such skin in the settings.
    NoSuchSkin,
    /// The player may not wear that skin.
    NotAllowed,
    /// The skin is not for that ship.
    WrongShip,
}

/// The loaded catalogue (a zone resource).
struct Skins {
    reserved: std::collections::HashSet<u16>,
    sheets: std::collections::BTreeMap<u16, (String, u16)>,
    catalog: Catalog,
}

pub(super) fn update_pack(zone: &mut Zone, pack: &str, looks: Vec<(Skin, u16)>) {
    let Some(state) = zone.res.get_mut::<Skins>() else {
        return;
    };
    let old = state.sheets.len();
    state
        .catalog
        .skins
        .retain(|s| !state.sheets.get(&s.id).is_some_and(|(p, _)| p == pack));
    state.sheets.retain(|_, (p, _)| p != pack);
    for (skin, sheet) in looks {
        state.reserved.insert(skin.id);
        state.sheets.insert(skin.id, (pack.into(), sheet));
        state.catalog.skins.push(skin);
    }
    state.catalog.skins.sort_by_key(|s| s.id);
    if old != state.sheets.len() {
        for p in zone.players.ids() {
            if zone
                .players
                .get(p)
                .is_some_and(|p| p.ext.get::<WornSkins>().is_some())
            {
                on_connect(zone, p);
            }
        }
    }
}

pub fn catalog(zone: &Zone) -> Option<&Catalog> {
    zone.res.get::<Skins>().map(|s| &s.catalog)
}

fn key(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

fn read_worn(db: &Connection, name: &str) -> rusqlite::Result<[Option<u16>; 8]> {
    let mut out = [None; 8];
    let mut st = db.prepare("SELECT ship, skin FROM skin_worn WHERE name = ?1")?;
    let rows = st.query_map(params![name], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
    })?;
    for (ship, skin) in rows.filter_map(Result::ok) {
        if let (Ok(ship @ 0..=7), Ok(skin)) = (usize::try_from(ship), u16::try_from(skin)) {
            out[ship] = Some(skin);
        }
    }
    Ok(out)
}

fn write_worn(db: &Connection, name: &str, ship: u8, skin: Option<u16>) -> rusqlite::Result<()> {
    match skin {
        Some(id) => db.execute(
            "INSERT INTO skin_worn (name, ship, skin) VALUES (?1, ?2, ?3)
             ON CONFLICT (name, ship) DO UPDATE SET skin = excluded.skin",
            params![name, ship, id],
        ),
        None => db.execute(
            "DELETE FROM skin_worn WHERE name = ?1 AND ship = ?2",
            params![name, ship],
        ),
    }
    .map(|_| ())
}

fn is_staff(zone: &Zone, player: PlayerId) -> bool {
    zone.iface::<dyn Groups>()
        .is_some_and(|g| g.group(zone, player) != DEFAULT_GROUP)
}

/// The skins online `player` may wear now.
fn allowed_for(zone: &Zone, player: PlayerId) -> Vec<u16> {
    let Some(cat) = catalog(zone) else {
        return Vec::new();
    };
    let granted: Vec<u16> = grants::held(zone, player, KIND)
        .into_iter()
        .filter_map(|id| u16::try_from(id).ok())
        .collect();
    let squad = zone
        .players
        .get(player)
        .map(|p| p.squad.clone())
        .unwrap_or_default();
    cat.allowed(&granted, is_staff(zone, player), &squad)
}

/// The skin ids `player`'s ships wear, by ship.
fn worn_ids(zone: &Zone, player: PlayerId) -> [Option<u16>; 8] {
    let Some(state) = zone.res.get::<Skins>() else {
        return [None; 8];
    };
    let Some(w) = zone
        .players
        .get(player)
        .and_then(|p| p.ext.get::<WornSkins>())
    else {
        return [None; 8];
    };
    std::array::from_fn(|ship| {
        w.0[ship].as_ref().and_then(|pair| {
            state
                .sheets
                .iter()
                .find_map(|(&id, v)| (v == pair).then_some(id))
                .or_else(|| (pair.0 == state.catalog.pack).then_some(pair.1))
        })
    })
}

/// Sets what `player`'s ships wear (ids, already checked) and has it sent.
fn set_worn(zone: &mut Zone, player: PlayerId, worn: [Option<u16>; 8]) {
    let Some(state) = zone.res.get::<Skins>() else {
        return;
    };
    let skins = WornSkins(std::array::from_fn(|ship| {
        worn[ship].map(|id| {
            state
                .sheets
                .get(&id)
                .cloned()
                .unwrap_or_else(|| (state.catalog.pack.clone(), id))
        })
    }));
    if let Some(p) = zone.players.get_mut(player) {
        if p.ext.get::<WornSkins>() == Some(&skins) {
            return;
        }
        p.ext.insert(skins);
    }
    shipvisual::refresh(zone, player);
}

/// Keeps only the skins `player` may still wear, on ships they are for, and
/// stores any that came off.
fn prune(zone: &mut Zone, player: PlayerId, mut worn: [Option<u16>; 8]) -> [Option<u16>; 8] {
    let allowed = allowed_for(zone, player);
    let name = zone
        .players
        .get(player)
        .map(|p| key(&p.name))
        .unwrap_or_default();
    for (ship, slot) in worn.iter_mut().enumerate() {
        let ok = slot.is_some_and(|id| {
            allowed.contains(&id)
                && catalog(zone)
                    .and_then(|c| c.skin(id))
                    .is_some_and(|s| s.ships & (1 << ship) != 0)
        });
        if let Some(id) = *slot
            && !ok
        {
            *slot = None;
            if zone
                .res
                .get::<Skins>()
                .is_some_and(|s| s.reserved.contains(&id) && !s.sheets.contains_key(&id))
            {
                continue;
            }
            let _ = persist::with_db(zone, |db| write_worn(db, &name, ship as u8, None));
        }
    }
    worn
}

fn on_connect(zone: &mut Zone, player: PlayerId) {
    let Some(name) = zone.players.get(player).map(|p| key(&p.name)) else {
        return;
    };
    let worn = match persist::with_db(zone, |db| read_worn(db, &name)) {
        Some(Ok(found)) => found,
        Some(Err(e)) => {
            tracing::warn!(target: "skins", %name, error = %e, "reading skins; none worn");
            [None; 8]
        }
        None => return,
    };
    let worn = prune(zone, player, worn);
    set_worn(zone, player, worn);
}

/// Online `player`'s squad or group changed: skins they may no longer wear
/// come off (and the arena sees stock). A player not yet set up at login is
/// left to [`on_connect`].
fn recheck(zone: &mut Zone, player: PlayerId) {
    let set_up = zone
        .players
        .get(player)
        .is_some_and(|p| p.ext.get::<WornSkins>().is_some());
    if !set_up {
        return;
    }
    let worn = worn_ids(zone, player);
    let worn = prune(zone, player, worn);
    set_worn(zone, player, worn);
}

/// The `skin` kind's id for what staff typed: a skin id or name.
fn find_kind(zone: &Zone, text: &str) -> Option<u32> {
    catalog(zone)?
        .find(text)
        .map(|s| u32::from(s.id))
        .or_else(|| super::packrewards::find(zone, KIND, text))
}

/// The `skin` kind's name for a skin id.
fn describe_kind(zone: &Zone, id: u32) -> Option<String> {
    let id = u16::try_from(id).ok()?;
    catalog(zone)?.skin(id).map(|s| s.name.clone())
}

/// The `skin` kind's items, each skin [`describe_kind`] names: a pack's
/// look (`rewards.toml`) as `<pack>/<local id>`, a skin of the zone's
/// settings by its name.
fn list_kind(zone: &Zone) -> Vec<grants::Listed> {
    catalog(zone).map_or_else(Vec::new, |c| {
        c.skins
            .iter()
            .map(|s| {
                let id = u32::from(s.id);
                let name = super::packrewards::lua_name_of(zone, KIND, id)
                    .unwrap_or_else(|| s.name.clone());
                grants::Listed::named(id, name)
            })
            .collect()
    })
}

/// An online player was given or lost a skin (the `grants` module): a new
/// one is worn at once on any of its ships that wears none, and one they may
/// no longer wear comes off.
fn kind_changed(zone: &mut Zone, player: PlayerId, id: u32, given: bool) {
    let mut worn = worn_ids(zone, player);
    if !given {
        let worn = prune(zone, player, worn);
        set_worn(zone, player, worn);
        return;
    }
    let Some(skin) = u16::try_from(id)
        .ok()
        .and_then(|id| catalog(zone)?.skin(id).cloned())
    else {
        return;
    };
    let name = zone
        .players
        .get(player)
        .map(|p| key(&p.name))
        .unwrap_or_default();
    for (ship, slot) in worn.iter_mut().enumerate() {
        if slot.is_none() && skin.ships & (1 << ship) != 0 {
            *slot = Some(skin.id);
            let _ = persist::with_db(zone, |db| write_worn(db, &name, ship as u8, Some(skin.id)));
        }
    }
    set_worn(zone, player, worn);
}

/// Online `player` wears skin `skin` on `ship` (or, with `None`, on every
/// ship it is for), and the choice is stored.
pub fn wear(
    zone: &mut Zone,
    player: PlayerId,
    skin: u16,
    ship: Option<u8>,
) -> Result<(), SkinError> {
    let cat = catalog(zone).ok_or(SkinError::Unavailable)?;
    let ships = cat.skin(skin).ok_or(SkinError::NoSuchSkin)?.ships;
    if !allowed_for(zone, player).contains(&skin) {
        return Err(SkinError::NotAllowed);
    }
    let targets: Vec<u8> = match ship {
        Some(s) if ships & (1 << s) == 0 => return Err(SkinError::WrongShip),
        Some(s) => vec![s],
        None => (0..8).filter(|s| ships & (1 << s) != 0).collect(),
    };
    let name = zone
        .players
        .get(player)
        .map(|p| key(&p.name))
        .ok_or(SkinError::Unavailable)?;
    let mut worn = worn_ids(zone, player);
    for s in targets {
        worn[usize::from(s)] = Some(skin);
        let _ = persist::with_db(zone, |db| write_worn(db, &name, s, Some(skin)));
    }
    set_worn(zone, player, worn);
    Ok(())
}

/// Online `player`'s `ship` (or every ship, with `None`) goes back to stock,
/// and the choice is stored.
pub fn unwear(zone: &mut Zone, player: PlayerId, ship: Option<u8>) {
    let Some(name) = zone.players.get(player).map(|p| key(&p.name)) else {
        return;
    };
    let mut worn = worn_ids(zone, player);
    for s in 0..8u8 {
        if ship.is_none_or(|x| x == s) && worn[usize::from(s)].take().is_some() {
            let _ = persist::with_db(zone, |db| write_worn(db, &name, s, None));
        }
    }
    set_worn(zone, player, worn);
}

fn ship_list(ships: u8) -> String {
    (0..8)
        .filter(|s| ships & (1 << s) != 0)
        .map(|s| SHIP_NAMES[s])
        .collect::<Vec<_>>()
        .join(", ")
}

fn describe(zone: &Zone, ids: &[u16]) -> String {
    let Some(cat) = catalog(zone) else {
        return String::new();
    };
    ids.iter()
        .filter_map(|id| cat.skin(*id))
        .map(|s| format!("{} ({}, {})", s.name, s.id, ship_list(s.ships)))
        .collect::<Vec<_>>()
        .join("; ")
}

fn c_skin(zone: &mut Zone, inv: &Invocation<'_>) {
    let me = inv.sender;
    let Some(cat) = catalog(zone).cloned() else {
        return;
    };
    let words: Vec<&str> = inv.params.split_whitespace().collect();
    match words.as_slice() {
        [] => {
            let allowed = allowed_for(zone, me);
            if allowed.is_empty() {
                message(zone, me, "You have no ship skins to wear.");
                return;
            }
            message(
                zone,
                me,
                &format!("Skins you may wear: {}", describe(zone, &allowed)),
            );
            let worn = worn_ids(zone, me);
            let lines: Vec<String> = (0..8)
                .filter_map(|s| {
                    let id = worn[s]?;
                    Some(format!("{}: {}", SHIP_NAMES[s], cat.skin(id)?.name))
                })
                .collect();
            message(
                zone,
                me,
                &if lines.is_empty() {
                    "You wear none. ?skin <name> wears one; others see it if they have the skins pack.".to_owned()
                } else {
                    format!(
                        "You wear {}. ?skin off [ship] takes one off.",
                        lines.join(", ")
                    )
                },
            );
        }
        [off, rest @ ..] if off.eq_ignore_ascii_case("off") => {
            let ship = match rest {
                [] => None,
                [s] => match parse_ships(s) {
                    Some(m) if m.count_ones() == 1 => Some(m.trailing_zeros() as u8),
                    _ => {
                        message(zone, me, "Usage: ?skin off [ship]");
                        return;
                    }
                },
                _ => {
                    message(zone, me, "Usage: ?skin off [ship]");
                    return;
                }
            };
            unwear(zone, me, ship);
            message(zone, me, "Back to the stock ship.");
        }
        _ => {
            let Some(skin) = find_kind(zone, inv.params).and_then(|i| cat.skin(i as u16)) else {
                message(zone, me, "No such skin. ?skin lists yours.");
                return;
            };
            let text = match wear(zone, me, skin.id, None) {
                Ok(()) => format!("You wear {} on your {}.", skin.name, ship_list(skin.ships)),
                Err(SkinError::NotAllowed) => format!("{} is not yours to wear.", skin.name),
                Err(_) => "Skins are not available right now.".to_owned(),
            };
            message(zone, me, &text);
        }
    }
}

/// The `skins` module. Load it after `persist`, `extension` and
/// `shipvisual`.
pub struct SkinsModule;

impl Module for SkinsModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        let failed = |reason: &str| ModuleError::Failed {
            module: "skins".into(),
            reason: reason.into(),
        };
        if zone.res.get::<ShipVisuals>().is_none() {
            return Err(failed("load shipvisual first"));
        }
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
            Some(Err(e)) => return Err(failed(&format!("creating the tables: {e}"))),
            None => return Err(failed("load persist first")),
        }
        let (mut catalog, warnings) = catalog_from_config(zone.cfg.global());
        let reserved = super::packrewards::reserved_ids(zone, KIND).map_err(|e| failed(&e))?;
        catalog.skins.retain(|skin| {
            if reserved.contains(&skin.id) {
                tracing::warn!(target: "skins", "Skin{} ignored: id reserved for a pack skin", skin.id);
                return false;
            }
            true
        });
        for w in &warnings {
            tracing::warn!(target: "skins", "settings: {w}");
        }
        tracing::info!(target: "skins", skins = catalog.skins.len(), pack = %catalog.pack, "skins loaded");
        zone.res.insert(Skins {
            reserved,
            catalog,
            sheets: Default::default(),
        });
        zone.on::<PlayerAction>(me, Scope::Global, |z, ev| match ev.action {
            Action::Connect => on_connect(z, ev.player),
            Action::Disconnect => {
                if let Some(p) = z.players.get_mut(ev.player) {
                    p.ext.remove::<WornSkins>();
                }
            }
            _ => {}
        });
        zone.on::<GroupChanged>(me, Scope::Global, |z, ev| recheck(z, ev.player));
        zone.on::<SquadChanged>(me, Scope::Global, |z, ev| recheck(z, ev.player));
        zone.add_command(
            me,
            "skin",
            None,
            Some("Module: skins\nTargets: none\nArgs: [<skin name or id> | off [ship]]\nLists the ship skins you may wear, wears one, or takes one off. Everyone with the skins pack sees it.\n"),
            c_skin,
        );
        // Players already logged in (the module loaded late) get theirs now.
        for id in zone.players.ids() {
            on_connect(zone, id);
        }
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, me: Owner) {
        grants::unregister_kinds(zone, me);
        for id in zone.players.ids() {
            if let Some(p) = zone.players.get_mut(id) {
                p.ext.remove::<WornSkins>();
            }
            shipvisual::refresh(zone, id);
        }
        zone.res.remove::<Skins>();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(text: &str) -> ConfigFile {
        ConfigFile::from_text(text)
    }

    #[test]
    fn settings_make_a_catalogue() {
        let (cat, warnings) = catalog_from_config(&cfg(
            "[Skins]\nPack = example.skins\nSkin2 = Warbird, Glacier\nSkin1 = warbird 2, Ember\nSkin3 = all, Gold\nSkin4 = frigate, Bad\nSkin5 = Warbird\nFree = 1\nStaff = 3 9\n[SkinSquads]\nVanguard = 2, 3\n",
        ));
        assert_eq!(cat.pack, "example.skins");
        assert_eq!(
            cat.skins,
            [
                Skin {
                    id: 1,
                    ships: 0b11,
                    name: "Ember".into()
                },
                Skin {
                    id: 2,
                    ships: 1,
                    name: "Glacier".into()
                },
                Skin {
                    id: 3,
                    ships: 0xFF,
                    name: "Gold".into()
                },
            ]
        );
        assert_eq!(cat.free, [1]);
        assert_eq!(cat.squads, [("Vanguard".to_owned(), vec![2, 3])]);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert_eq!(cat.find("glacier").map(|s| s.id), Some(2));
        assert_eq!(cat.find(" 3 ").map(|s| s.id), Some(3));
        assert_eq!(cat.find("4"), None);
    }

    #[test]
    fn who_may_wear_what() {
        let (cat, _) = catalog_from_config(&cfg(
            "[Skins]\nPack = example.skins\nSkin1 = Warbird, Ember\nSkin2 = Warbird, Glacier\nSkin3 = Warbird, Gold\nFree = 1\nStaff = 3\n[SkinSquads]\nVanguard = 2\n",
        ));
        assert_eq!(cat.allowed(&[], false, ""), [1]);
        assert_eq!(cat.allowed(&[], true, ""), [1, 3]);
        assert_eq!(cat.allowed(&[], false, "vanguard"), [1, 2]);
        assert_eq!(
            cat.allowed(&[2, 9], false, "Other"),
            [1, 2],
            "grants of unknown skins drop"
        );
        assert_eq!(cat.allowed(&[3, 1], true, "Vanguard"), [1, 2, 3]);
    }

    #[test]
    fn a_bad_pack_is_reported() {
        let (cat, warnings) = catalog_from_config(&cfg("[Skins]\nSkin1 = Warbird, Ember\n"));
        assert!(cat.pack.is_empty());
        assert_eq!(warnings.len(), 1);
    }
}
