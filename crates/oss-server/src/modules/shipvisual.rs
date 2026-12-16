//! `shipvisual`: ship visuals from arena config (spec page `ship-visual`
//! 0.1.0).
//!
//! An arena can give a ship a collision radius and a sprite from a pack, for
//! everyone who flies it there, in its `[ShipVisual]` section:
//!
//! ```ini
//! [ShipVisual]
//! ; Ship name, then Radius: 0-1024 pixels, 0 (the default) for the stock radius
//! JavelinRadius = 28
//! ; Ship name, then Sheet: <pack id>:<ship sheet id> in a pack the zone offers
//! JavelinSheet = example.big-ship:1
//! ```
//!
//! Clients granted `ship_visual` are sent a `SHIP_VISUAL` for each such
//! player, as the page's server rules say: to every granted client in the
//! arena, the player included, after it enters the arena or changes into that
//! ship; to a granted client entering the arena, one for every other player
//! whose visual is not stock; and when the arena's config changes, the new
//! visual (or a return to stock). A spectator has no visual. The sprite is
//! written only for a recipient holding the sheet's pack, with that
//! recipient's own `pack_idx`.
//!
//! Classic clients are not told, and draw and collide with the stock ship.
//! When a radius is 255 or less, give the ship the same `Radius` in its own
//! section too (`[Javelin] Radius = 28`), so that every client, the settings
//! checksum and the player's own client agree; the module warns when they
//! differ. A larger radius only reaches granted clients, so an arena using one
//! should admit only them.
//!
//! A player can also wear a skin (spec page `ship-visual` 0.3.0, "Skins"):
//! another module (`skins`) puts the sheet each ship of theirs wears in the
//! player's [`WornSkins`] and calls [`refresh`]. A skin is sent as the stock
//! radius with that sheet, by the same rules, and only when the arena gives
//! the player's ship a stock visual: an arena's own visual wins.
//!
//! A module can also give one player a visual of its own, radius included
//! ([`OwnVisual`]): the npc module does, for the fake players its NPCs fly.
//! It wins over the arena's visual and any skin, by the same rules.
//!
//! While this module is loaded the `extension` module grants `ship_visual`;
//! load it after `extension`.

use std::collections::BTreeMap;

use oss_proto::ext::{MAX_SHIP_RADIUS_PX, Message, ShipSprite, ShipVisual};

use crate::arena::ArenaId;
use crate::clientset::names::SHIP_NAMES;
use crate::config::ConfigFile;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

use super::arenaman::{ArenaAction, ArenaActionKind};
use super::core::{Action, PlayerAction};
use super::extension::{self, ShipVisualGranted, ShipVisuals};
use super::game::ShipFreqChange;

/// The ship number of spectators.
const SPECTATOR: u8 = 8;

/// One ship's visual in an arena: stock when the radius is 0 and there is no
/// sheet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Visual {
    /// Collision radius in pixels, 0 for the stock radius.
    pub radius_px: u16,
    /// The ship sheet: a pack id and a sheet id (1–65535) in it.
    pub sheet: Option<(String, u16)>,
}

impl Visual {
    /// True for the stock visual.
    pub fn is_stock(&self) -> bool {
        self.radius_px == 0 && self.sheet.is_none()
    }
}

/// The player a `SHIP_VISUAL` describes (the page's `fanout` subject).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subject {
    /// Player id.
    pub pid: u16,
    /// Ship 0–7, or 8 for spectator.
    pub ship: u8,
    /// The visual for that ship.
    pub visual: Visual,
}

/// A player in the arena who may be sent the `SHIP_VISUAL`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recipient {
    /// Player id.
    pub pid: u16,
    /// Whether its client was granted `ship_visual`.
    pub granted: bool,
    /// The packs it holds, each with its `pack_idx`.
    pub packs: BTreeMap<String, u16>,
}

/// A `fanout` input the page calls `malformed`: a ship above 8, a radius
/// above [`MAX_SHIP_RADIUS_PX`] or a sheet id of 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Malformed;

/// What a server sends when `subject`'s visual is set (the page's `fanout`):
/// one `SHIP_VISUAL` for each granted player in `players`, in ascending
/// player id, with the sprite only for those holding the sheet's pack. A
/// spectator subject gives none.
pub fn fanout(
    subject: &Subject,
    players: &[Recipient],
) -> Result<Vec<(u16, ShipVisual)>, Malformed> {
    if subject.ship > SPECTATOR
        || subject.visual.radius_px > MAX_SHIP_RADIUS_PX
        || subject
            .visual
            .sheet
            .as_ref()
            .is_some_and(|(_, id)| *id == 0)
    {
        return Err(Malformed);
    }
    if subject.ship == SPECTATOR {
        return Ok(Vec::new());
    }
    let mut out: Vec<(u16, ShipVisual)> = players
        .iter()
        .filter(|r| r.granted)
        .map(|r| {
            let sprite = subject.visual.sheet.as_ref().and_then(|(pack, id)| {
                r.packs
                    .get(pack)
                    .filter(|&&idx| idx != oss_proto::ext::CONTROL)
                    .map(|&idx| ShipSprite {
                        sprite_id: *id,
                        sheet_pack_idx: idx,
                    })
            });
            let visual = ShipVisual {
                pid: subject.pid,
                radius_px: subject.visual.radius_px,
                ship_kind: subject.ship,
                sprite,
            };
            (r.pid, visual)
        })
        .collect();
    out.sort_by_key(|(to, _)| *to);
    Ok(out)
}

/// Reads `<pack id>:<sheet id>`.
fn parse_sheet(text: &str) -> Option<(String, u16)> {
    let (pack, id) = text.trim().rsplit_once(':')?;
    let pack = pack.trim();
    let id: u16 = id.trim().parse().ok()?;
    (id != 0 && extension::valid_pack_id(pack)).then(|| (pack.to_owned(), id))
}

/// The visuals an arena's config gives ships 0–7, warning about what it
/// can't use.
pub fn read_visuals(cfg: &ConfigFile) -> [Visual; 8] {
    let mut out: [Visual; 8] = Default::default();
    for (ship, name) in SHIP_NAMES.iter().enumerate() {
        let radius = cfg.get_int("ShipVisual", &format!("{name}Radius"), 0);
        let radius_px = match u16::try_from(radius) {
            Ok(r) if r <= MAX_SHIP_RADIUS_PX => r,
            _ => {
                tracing::warn!(target: "shipvisual", ship = name, radius, "ShipVisual:{name}Radius: 0 to {MAX_SHIP_RADIUS_PX}; stock radius used");
                0
            }
        };
        let sheet = cfg
            .get("ShipVisual", &format!("{name}Sheet"))
            .filter(|t| !t.trim().is_empty())
            .and_then(|t| {
                let s = parse_sheet(t);
                if s.is_none() {
                    tracing::warn!(target: "shipvisual", ship = name, value = t, "ShipVisual:{name}Sheet: expected <pack id>:<sheet id 1-65535>; no sprite");
                }
                s
            });
        if radius_px != 0 && radius_px <= 255 {
            let settings = cfg.get_int(name, "Radius", 0);
            if settings != i32::from(radius_px) {
                tracing::warn!(target: "shipvisual", ship = name, radius_px, settings, "ShipVisual:{name}Radius differs from {name}:Radius; classic clients and the player's own settings use the latter");
            }
        }
        out[ship] = Visual { radius_px, sheet };
    }
    out
}

/// The skin each of a player's ships wears: a pack id and a sheet id, by
/// ship 0–7. Set by the module that manages skins; this module sends it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WornSkins(pub [Option<(String, u16)>; 8]);

/// A visual a module gives one player of its own, such as a fake player
/// standing for an NPC (the npc module): it wins over the arena's visual and
/// any skin while it is not stock. Set it, then call [`refresh`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnVisual(pub Visual);

/// An arena's visuals, read when it is created and when its config changes.
#[derive(Debug, Default)]
struct ArenaVisuals([Visual; 8]);

/// The non-stock visual last sent for a player, with its ship.
#[derive(Debug, Default)]
struct Sent(Option<(u8, Visual)>);

/// The visual `player` has now: its arena's for its ship or, when that is
/// stock, the skin that ship wears; `None` for a spectator or a player in no
/// arena.
fn current(zone: &Zone, player: PlayerId) -> Option<(ArenaId, u8, Visual)> {
    let p = zone.players.get(player)?;
    let arena = p.arena?;
    if p.ship.is_spec() {
        return None;
    }
    if let Some(own) = p.ext.get::<OwnVisual>().filter(|v| !v.0.is_stock()) {
        return Some((arena, p.ship.0, own.0.clone()));
    }
    let ship = usize::from(p.ship.0);
    let arena_visual = zone
        .arenas
        .get(arena)?
        .ext
        .get::<ArenaVisuals>()
        .and_then(|v| v.0.get(ship).cloned())
        .unwrap_or_default();
    let visual = match p
        .ext
        .get::<WornSkins>()
        .and_then(|w| w.0.get(ship)?.clone())
    {
        Some(sheet) if arena_visual.is_stock() => Visual {
            radius_px: 0,
            sheet: Some(sheet),
        },
        _ => arena_visual,
    };
    Some((arena, p.ship.0, visual))
}

fn recipient(zone: &Zone, player: PlayerId, pack: Option<&str>) -> Recipient {
    let granted = zone
        .players
        .get(player)
        .is_some_and(|p| p.ext.get::<ShipVisualGranted>().is_some());
    let mut packs = BTreeMap::new();
    if let Some(pack) = pack
        && let Some(idx) = extension::held_pack_idx(zone, player, pack)
    {
        packs.insert(pack.to_owned(), idx);
    }
    Recipient {
        pid: player.0,
        granted,
        packs,
    }
}

/// Sends `subject`'s `visual` for `ship` to `to`.
fn send(zone: &mut Zone, subject: PlayerId, ship: u8, visual: &Visual, to: &[PlayerId]) {
    let pack = visual.sheet.as_ref().map(|(p, _)| p.as_str());
    let players: Vec<Recipient> = to.iter().map(|&r| recipient(zone, r, pack)).collect();
    let s = Subject {
        pid: subject.0,
        ship,
        visual: visual.clone(),
    };
    let Ok(frames) = fanout(&s, &players) else {
        return;
    };
    for (to, v) in frames {
        extension::send_control(zone, PlayerId(to), Message::ShipVisual(v));
    }
    tracing::debug!(target: "shipvisual", pid = subject.0, ship, radius_px = visual.radius_px, sheet = ?visual.sheet, "SHIP_VISUAL");
}

fn set_sent(zone: &mut Zone, player: PlayerId, sent: Option<(u8, Visual)>) {
    if let Some(p) = zone.players.get_mut(player) {
        p.ext.insert(Sent(sent));
    }
}

fn sent(zone: &Zone, player: PlayerId) -> Option<(u8, Visual)> {
    zone.players
        .get(player)
        .and_then(|p| p.ext.get::<Sent>())
        .and_then(|s| s.0.clone())
}

fn arena_players(zone: &Zone, arena: ArenaId) -> Vec<PlayerId> {
    zone.players.in_arena(arena).map(|p| p.id).collect()
}

/// A player's ship changed: every client cleared its visual, so a non-stock
/// one is sent again.
fn on_ship_change(zone: &mut Zone, ev: &ShipFreqChange) {
    if !ev.ship_change {
        return;
    }
    match current(zone, ev.player) {
        Some((arena, ship, visual)) if !visual.is_stock() => {
            let to = arena_players(zone, arena);
            send(zone, ev.player, ship, &visual, &to);
            set_sent(zone, ev.player, Some((ship, visual)));
        }
        _ => set_sent(zone, ev.player, None),
    }
}

/// A player entered an arena: everyone there hears its visual, and it hears
/// everyone else's.
fn on_enter(zone: &mut Zone, player: PlayerId, arena: ArenaId) {
    let everyone = arena_players(zone, arena);
    match current(zone, player) {
        Some((_, ship, visual)) if !visual.is_stock() => {
            send(zone, player, ship, &visual, &everyone);
            set_sent(zone, player, Some((ship, visual)));
        }
        _ => set_sent(zone, player, None),
    }
    for other in everyone {
        if other == player {
            continue;
        }
        if let Some((ship, visual)) = sent(zone, other) {
            send(zone, other, ship, &visual, &[player]);
        }
    }
}

/// Sends `player`'s visual to everyone in its arena if it differs from the
/// one last sent: the new one, or a return to stock.
fn announce_if_changed(zone: &mut Zone, player: PlayerId, everyone: &[PlayerId]) {
    let now = current(zone, player)
        .filter(|(_, _, v)| !v.is_stock())
        .map(|(_, ship, v)| (ship, v));
    let before = sent(zone, player);
    if now == before {
        return;
    }
    match (&now, &before) {
        (Some((ship, v)), _) => send(zone, player, *ship, v, everyone),
        (None, Some((ship, _))) => send(zone, player, *ship, &Visual::default(), everyone),
        (None, None) => {}
    }
    set_sent(zone, player, now);
}

/// Announces `player`'s visual again after its [`WornSkins`] changed, if
/// what it looks like changed. Does nothing for a player in no arena, or
/// while this module is not loaded.
pub fn refresh(zone: &mut Zone, player: PlayerId) {
    if zone.res.get::<ShipVisuals>().is_none() {
        return;
    }
    let Some(arena) = zone.players.get(player).and_then(|p| p.arena) else {
        return;
    };
    let everyone = arena_players(zone, arena);
    announce_if_changed(zone, player, &everyone);
}

/// An arena was created or its config changed: its visuals are read again,
/// and every player whose visual changed is announced (or reset to stock).
fn on_arena(zone: &mut Zone, ev: &ArenaAction) {
    match ev.action {
        ArenaActionKind::Create | ArenaActionKind::ConfChanged => {
            let Some(cfg) = zone.arenas.get(ev.arena).map(|a| a.cfg.clone()) else {
                return;
            };
            let visuals = read_visuals(&cfg);
            if let Some(a) = zone.arenas.get_mut(ev.arena) {
                a.ext.insert(ArenaVisuals(visuals));
            }
            let everyone = arena_players(zone, ev.arena);
            for &player in &everyone {
                announce_if_changed(zone, player, &everyone);
            }
        }
        ArenaActionKind::Destroy => {
            if let Some(a) = zone.arenas.get_mut(ev.arena) {
                a.ext.remove::<ArenaVisuals>();
            }
        }
        _ => {}
    }
}

/// The `shipvisual` module.
pub struct ShipVisualModule;

impl Module for ShipVisualModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.res.insert(ShipVisuals);
        for id in zone.arenas.ids() {
            on_arena(
                zone,
                &ArenaAction {
                    arena: id,
                    action: ArenaActionKind::Create,
                },
            );
        }
        zone.on::<ArenaAction>(me, Scope::Global, on_arena);
        zone.on::<ShipFreqChange>(me, Scope::Global, on_ship_change);
        zone.on::<PlayerAction>(me, Scope::Global, |z, ev| match (ev.action, ev.arena) {
            (Action::EnterArena, Some(arena)) => on_enter(z, ev.player, arena),
            (Action::LeaveArena, _) => {
                if let Some(p) = z.players.get_mut(ev.player) {
                    p.ext.remove::<Sent>();
                }
            }
            _ => {}
        });
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        zone.res.remove::<ShipVisuals>();
        for id in zone.arenas.ids() {
            if let Some(a) = zone.arenas.get_mut(id) {
                a.ext.remove::<ArenaVisuals>();
            }
        }
        for id in zone.players.ids() {
            if let Some(p) = zone.players.get_mut(id) {
                p.ext.remove::<Sent>();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sheets_parse() {
        assert_eq!(
            parse_sheet("example.big-ship:1"),
            Some(("example.big-ship".into(), 1))
        );
        assert_eq!(parse_sheet(" a.b : 65535 "), Some(("a.b".into(), 65535)));
        assert_eq!(parse_sheet("a.b:0"), None);
        assert_eq!(parse_sheet("a.b:65536"), None);
        assert_eq!(parse_sheet("a.b"), None);
        assert_eq!(parse_sheet("Bad Pack:1"), None);
    }

    #[test]
    fn visuals_read_from_config() {
        let cfg = ConfigFile::from_text(
            "[ShipVisual]\nJavelinRadius = 28\nJavelinSheet = example.big-ship:1\nSharkRadius = 2000\nSpiderSheet = nope\n[Javelin]\nRadius = 28\n",
        );
        let v = read_visuals(&cfg);
        assert_eq!(
            v[1],
            Visual {
                radius_px: 28,
                sheet: Some(("example.big-ship".into(), 1))
            }
        );
        assert!(v[0].is_stock());
        assert!(v[2].is_stock());
        assert!(v[7].is_stock());
    }
}
