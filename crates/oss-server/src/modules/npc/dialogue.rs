//! NPC dialogue and chat: conversations in the game HUD's dialogue window,
//! the same conversations over private messages for classic clients, and
//! the arena's limit on barks (the npc page's "Dialogue at run time").
//!
//! **Starting a talk.** A player opens a conversation with an NPC in three
//! ways:
//!
//! - a game HUD pack's `DIALOG_PICK` `open` for the NPC's unit (the HUD
//!   shows NPC `n` as unit `n`, [`unit_of`]);
//! - a private message to the NPC's body;
//! - `?talk`, which picks the nearest NPC within its `talk_range` that is
//!   alive, not hostile and has nodes.
//!
//! The engine decides whether the NPC answers: it must be alive, not
//! hostile, have nodes, have the player within `talk_range` and not have
//! them in its threat table (the two are not in combat). A refused open is
//! answered with nothing; `?talk` says when no NPC is near enough.
//!
//! **Delivery.** Each node the engine sends goes to a player whose client
//! reads `game_hud` 0.3.0 as a `HUD_DIALOG`, and the HUD host acts only on a
//! pick of an enabled option of the node it last sent (or a close of it).
//! Anyone else gets it as private messages from the NPC: the text, then
//! each option numbered from 1 (a disabled one followed by its
//! `else_text`), then how to answer, each message at most
//! [`MAX_CLASSIC_MESSAGE`] bytes ([`split_message`]). A number in a private
//! message to the NPC answers; `0` or `bye` closes; anything else starts the
//! conversation again. The engine drops a pick of a node it doesn't hold or
//! of a disabled option, so a stale or forged answer does nothing.
//!
//! **Conditions and actions.** Before each open and pick the world is given
//! the player's state for the option conditions ([`PlayerData`]): their
//! items (the zone's ledger, summed over their hulls; an item reference is
//! the item's `Key` in the catalogue), their flags, and the standings and
//! quest states dialogue set while they have been in the zone. Their `level` is
//! passed with their position every tick ([`level`]). The engine runs the
//! option's action and logs it, and the module carries it out:
//!
//! - `set_flag` and `clear_flag`: the player's flags ([`Progression`]);
//! - `give_item` and `take_item`: one ledger transaction, giving into the
//!   current hull (the first for a spectator) up to what a hull holds, and
//!   taking at most what the player has, from the current hull first;
//! - `give_credits`: their money, with a `REWARD` notice;
//! - `give_xp`: [`Progression::give_xp`], scaled by the world's `XpScale`;
//! - `shop`: the zone's shop, as if they typed `?shop`, where the `items`
//!   module runs and the arena's shop is on;
//! - `signal` and `end`: the engine's own;
//! - `start_quest`: a quest of the arena's quest host ([`super::quest`])
//!   is started there, which decides whether it starts and keeps its
//!   state; any other quest's state, or any quest's when the arena's quest
//!   engine didn't build, is kept here, by player name and pack,
//!   so that it holds across talks while the player is in the zone;
//! - `standing`: the engine updates its copy, and [`Progression`] keeps it;
//!   a change it can't keep (or with no layer) is kept here for the
//!   session, as `start_quest` is, and goes into the layer with the next
//!   change it can keep.
//!
//! **Quests.** The quest host is told when a player reaches a node
//! (`talk`, with the node's id) and when the engine takes a pick
//! (`choice`), and the quest states it keeps are among the player's state
//! for the option conditions.
//!
//! **Progression.** Levels, experience and the lasting flags belong to the
//! RPG layer, which provides [`Progression`]. Without one every player is
//! level 1, `give_xp` gives nothing, and flags are kept in memory while the
//! player is in the zone.
//!
//! **Pack ids.** Each of the arena's `[Npc] Packs` directories has a pack
//! id ([`dir_pack`]): its name when it is a pack id, else
//! [`FALLBACK_PACK_ID`]. Each pack keeps its players' standings, flags and
//! quest state under its own id, as npc.md's "Lasting results" says: the
//! world knows which pack each file came from, and a dialogue's action is
//! kept under the pack of the NPC that spoke it. The world's own pack id
//! ([`pack_id`], the first directory's) is the one whose flags the engine
//! reads bare; another pack's it reads as `<pack_id>/<flag>`.
//!
//! **Ends.** A conversation ends, and its window closes, when the player
//! closes it, when the NPC dies or is removed, and when the arena's world is
//! dropped or rebuilt or the module unloaded. It also ends when the player
//! leaves the arena, with nothing sent: the client drops the window itself.
//! Only an NPC with a body talks: a node for one without is closed in the
//! engine and sent to no one.
//!
//! **Barks.** The engine sends at most one bark per NPC every 20 s (and per
//! bark its `every_s`); the module sends at most [`BARKS_PER_SECOND`] per
//! arena in each whole second and drops the rest ([`bark_allowed`]).
//!
//! [`PlayerData`]: oss_npc::engine::PlayerData

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use oss_npc::engine::{Event, PlayerData};
use oss_npc::{Value, World};
use oss_proto::common::chat_type;

use crate::arena::ArenaId;
use crate::commands::{Invocation, Target};
use crate::lua::hud::{self, Choice, Dialog, DialogOption, DialogPicked};
use crate::lua::ledger::{Change, Commit, Store};
use crate::player::{ClientKind, PlayerId};
use crate::registry::{Owner, Scope};
use crate::time::TICKS_PER_SECOND;
use crate::zone::Zone;

use super::super::arenaman::{ArenaAction, ArenaActionKind};
use super::super::chat::{Chat, ChatMessage};
use super::super::core::{Action, PlayerAction};
use super::super::items;
use super::world::ArenaNpcs;

/// The longest private message a classic client is sent, in bytes.
pub const MAX_CLASSIC_MESSAGE: usize = 200;

/// The most barks an arena sends in one whole second.
pub const BARKS_PER_SECOND: u32 = 3;

/// The most private messages to NPCs a classic client has answered in one
/// whole second; the rest are dropped. The HUD takes as many picks.
pub const CLASSIC_PER_SECOND: u32 = 5;

/// The last line of a node sent as private messages.
pub const CLASSIC_HINT: &str = "Answer with a number; 0 or bye leaves.";

/// The `talk_range` of an NPC that doesn't set one.
pub const DEFAULT_TALK_RANGE: i64 = 180;

/// The pack id of a world whose first pack directory's name is not one.
pub const FALLBACK_PACK_ID: &str = "npc";

/// The ledger reason of the module's changes.
const LEDGER_MODULE: &str = "npc";

const TALK_HELP: &str = "Module: npc\nTargets: none\nArgs: none\nTalks to the nearest NPC that will talk, within its talk range.\n";

/// A player's level, experience and lasting flags, kept by the RPG layer.
///
/// A module provides it with
/// `zone.reg.provide::<dyn Progression>(owner, Scope::Global, ...)`; the
/// dialogue reads it at each call, so it may be loaded before or after the
/// `npc` module. `pack` names the NPC pack a flag belongs to
/// ([`pack_id`]), so two packs' flags of the same name don't meet.
pub trait Progression: Send + Sync {
    /// `player`'s level in their arena, 1 or more. It is read for every
    /// player in an arena with NPCs on every tick, so it should be a lookup,
    /// not a calculation.
    fn level(&self, zone: &Zone, player: PlayerId) -> i64;
    /// `player`'s experience, one total in the zone whatever pack gave it,
    /// if this keeps it; the default keeps none.
    fn xp(&self, _zone: &Zone, _player: PlayerId) -> Option<u64> {
        None
    }
    /// Gives `player` `amount` experience (already scaled) for `reason`
    /// (`kill` or `dialogue`).
    fn give_xp(&self, zone: &mut Zone, player: PlayerId, amount: i64, reason: &str);
    /// [`Progression::give_xp`], returning how much was kept: 0 when
    /// nothing was. The default gives it and says all of it was. A kill's
    /// experience is given inside a transaction on the zone's database
    /// (`persist`), which a failed commit rolls back. A provider that keeps
    /// it on that connection must not begin a transaction of its own there
    /// (SQLite doesn't nest them), and should show it only once it lasts:
    /// it isn't told whether the commit succeeded.
    fn give_xp_kept(&self, zone: &mut Zone, player: PlayerId, amount: i64, reason: &str) -> i64 {
        self.give_xp(zone, player, amount, reason);
        amount.max(0)
    }
    /// The flags `player` has from `pack`.
    fn flags(&self, zone: &Zone, player: PlayerId, pack: &str) -> BTreeSet<String>;
    /// Sets (`on`) or clears `player`'s flag `flag` from `pack`.
    fn set_flag(&self, zone: &mut Zone, player: PlayerId, pack: &str, flag: &str, on: bool);
    /// `player`'s standings in every pack, keyed `<pack>/<faction>`, if
    /// this keeps them; `None` (the default) leaves them to the dialogue.
    fn standing(&self, _zone: &Zone, _player: PlayerId) -> Option<BTreeMap<String, i64>> {
        None
    }
    /// Adds `amount` to `player`'s standing with `pack`'s `faction`, kept
    /// within −1000 to 1000. False (the default) if this doesn't keep
    /// standings, which leaves them to the dialogue.
    fn add_standing(
        &self,
        _zone: &mut Zone,
        _player: PlayerId,
        _pack: &str,
        _faction: &str,
        _amount: i64,
    ) -> bool {
        false
    }
}

/// What the module needs to know of an NPC to talk to it, from its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Talker {
    /// `[dialogue] talk_range`, in pixels.
    pub talk_range: i64,
    /// `attitude = "hostile"`: it talks only through barks.
    pub hostile: bool,
    /// It has dialogue nodes.
    pub has_nodes: bool,
    /// Its nodes' ids, in order: the engine names a node by its place here.
    pub nodes: Vec<String>,
}

/// The talkers of a pack's NPC files, by NPC id.
pub fn talkers(files: &BTreeMap<String, String>) -> BTreeMap<String, Talker> {
    files
        .iter()
        .filter(|(path, _)| path.starts_with("server/npcs/") && path.ends_with(".npc.toml"))
        .filter_map(|(_, text)| {
            let t: toml::Table = text.parse().ok()?;
            let id = t.get("id")?.as_str()?.to_owned();
            let d = t.get("dialogue").and_then(toml::Value::as_table);
            let nodes: Vec<String> = d
                .and_then(|d| d.get("node"))
                .and_then(toml::Value::as_array)
                .map(|n| {
                    n.iter()
                        .map(|x| {
                            let id = x.get("id").and_then(toml::Value::as_str);
                            id.unwrap_or_default().to_owned()
                        })
                        .collect()
                })
                .unwrap_or_default();
            let talker = Talker {
                talk_range: d
                    .and_then(|d| d.get("talk_range"))
                    .and_then(toml::Value::as_integer)
                    .unwrap_or(DEFAULT_TALK_RANGE)
                    .clamp(0, 4096),
                hostile: t.get("attitude").and_then(toml::Value::as_str) == Some("hostile"),
                has_nodes: !nodes.is_empty(),
                nodes,
            };
            Some((id, talker))
        })
        .collect()
}

/// The HUD unit of NPC `n`: its index, while it fits.
pub fn unit_of(n: usize) -> Option<u16> {
    u16::try_from(n).ok().filter(|&u| u != u16::MAX)
}

/// The pack id of a world built from the pack directories `packs`: that
/// of the first directory, when it is a pack id, else
/// [`FALLBACK_PACK_ID`]. The engine reads its flags bare, and it names the
/// arena's HUD track; each pack keeps its own players' flags, standings and
/// quest state under its own id ([`dir_pack`]), and experience is one total
/// in the zone, kept by no pack. A feature bundle's folder,
/// `features/<id>/<version>`, gives its feature id, so the id stays the same
/// across the feature's updates; any other directory gives its last part.
pub fn pack_id(packs: &[String]) -> String {
    packs
        .first()
        .map_or_else(|| FALLBACK_PACK_ID.to_owned(), |p| dir_pack(p))
}

/// The pack id of one pack directory, by [`pack_id`]'s rule: its feature id
/// or last part when that is a pack id, else [`FALLBACK_PACK_ID`].
pub fn dir_pack(dir: &str) -> String {
    dir_pack_id(dir)
        .filter(|id| super::super::extension::valid_pack_id(id))
        .unwrap_or(FALLBACK_PACK_ID)
        .to_owned()
}

/// The pack ids of the directories `packs`, each once, in their order: the
/// first is the world's own ([`pack_id`]).
pub fn pack_ids(packs: &[String]) -> Vec<String> {
    let mut out = vec![pack_id(packs)];
    for p in packs.iter().skip(1) {
        let id = dir_pack(p);
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

/// The pack id one pack directory names, before it is checked.
fn dir_pack_id(dir: &str) -> Option<&str> {
    let parts: Vec<&str> = dir.trim_end_matches('/').split('/').collect();
    match parts.as_slice() {
        ["features", id, _version] => Some(id),
        _ => parts.last().copied(),
    }
}

#[cfg(test)]
mod pack_id_tests {
    use super::{FALLBACK_PACK_ID, pack_id};

    fn of(dirs: &[&str]) -> String {
        pack_id(&dirs.iter().map(|d| (*d).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn a_feature_folder_gives_its_feature_id_at_every_version() {
        assert_eq!(of(&["features/example.npc-rift/1.0.0"]), "example.npc-rift");
        assert_eq!(
            of(&["features/example.npc-rift/1.1.0/"]),
            "example.npc-rift"
        );
        assert_eq!(of(&["features/example.npc-reef/1.0.0"]), "example.npc-reef");
    }

    #[test]
    fn any_other_folder_gives_its_last_part() {
        assert_eq!(of(&["packs/harbour.npcs"]), "harbour.npcs");
        assert_eq!(
            of(&["packs/own.npcs", "features/example.npc-rift/1.0.0"]),
            "own.npcs"
        );
        assert_eq!(of(&["deep/features/a.b/1.0.0"]), "1.0.0");
        assert_eq!(of(&[]), FALLBACK_PACK_ID);
    }
}

/// The pack id of NPC `n`'s file, which keeps what its dialogue gives:
/// the world's own for an NPC no longer known.
pub(super) fn npc_pack(st: &ArenaNpcs, n: usize) -> String {
    st.at
        .get(&n)
        .and_then(|(id, _)| st.file_packs.get(&format!("server/npcs/{id}.npc.toml")))
        .cloned()
        .unwrap_or_else(|| pack_id(&st.packs))
}

/// The zone's [`Progression`], if a module provides one: read once for
/// many [`level_with`] calls.
pub fn progression(zone: &Zone) -> Option<Arc<dyn Progression>> {
    zone.iface::<dyn Progression>()
}

/// `player`'s level, for the world: `prog`'s, else 1.
pub fn level_with(prog: Option<&dyn Progression>, zone: &Zone, player: PlayerId) -> i64 {
    prog.map_or(1, |p| p.level(zone, player)).max(1)
}

/// `player`'s level, for the world: the [`Progression`]'s, else 1.
pub fn level(zone: &Zone, player: PlayerId) -> i64 {
    level_with(progression(zone).as_deref(), zone, player)
}

/// One player's conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Talk {
    arena: ArenaId,
    npc: usize,
    /// The NPC's body. A talk exists only with an NPC that has one, so
    /// [`npc_gone`], called wherever a body ends, ends every talk.
    body: PlayerId,
    /// The node the engine last sent, until it closes.
    node: Option<i64>,
    /// Sent as `HUD_DIALOG`s.
    window: bool,
}

/// What dialogue gave a player this session that the world reads back.
#[derive(Debug, Clone, Default)]
struct Given {
    standing: BTreeMap<String, i64>,
    quests: BTreeMap<String, String>,
}

/// The module's state.
#[derive(Default)]
struct Talks {
    by: HashMap<PlayerId, Talk>,
    /// Flags without a [`Progression`], by player name and pack, until
    /// the player leaves the zone.
    flags: HashMap<(String, String), BTreeSet<String>>,
    /// By player name and pack, until the player leaves the zone.
    given: HashMap<(String, String), Given>,
    /// Each arena's barks in its current second.
    barks: HashMap<ArenaId, (u64, u32)>,
    /// Each player's classic messages to NPCs in their current second.
    classic: HashMap<PlayerId, (u64, u32)>,
    /// Each player's last pick: arena, NPC, node and option, until the
    /// engine's answer shows it was taken.
    picked: HashMap<PlayerId, (ArenaId, usize, i64, i64)>,
}

fn talks(zone: &mut Zone) -> &mut Talks {
    zone.res.get_or_default::<Talks>()
}

/// Drops what the session held for `pack` (standing and quests), for
/// every player: its progress was reset.
pub(super) fn forget_session(zone: &mut Zone, pack: &str) {
    if let Some(t) = zone.res.get_mut::<Talks>() {
        t.given.retain(|(_, p), _| p != pack);
    }
}

/// Registers the module's handlers and `?talk`.
pub fn register(zone: &mut Zone, me: Owner) {
    zone.res.insert(Talks::default());
    hud::on_dialog_pick(zone, on_pick);
    zone.on::<ChatMessage>(me, Scope::Global, on_chat);
    zone.on::<PlayerAction>(me, Scope::Global, on_player);
    zone.on::<ArenaAction>(me, Scope::Global, on_arena);
    zone.add_command(me, "talk", None, Some(TALK_HELP), c_talk);
}

/// Closes every open window and drops the module's state, at unload.
pub fn unregister(zone: &mut Zone) {
    let who: Vec<PlayerId> = zone
        .res
        .get::<Talks>()
        .map(|t| t.by.keys().copied().collect())
        .unwrap_or_default();
    for p in who {
        end_talk(zone, p, None);
    }
    zone.res.remove::<Talks>();
}

fn loaded(zone: &Zone) -> bool {
    zone.res.get::<Talks>().is_some()
}

/// True if `arena` may send another bark now: at most
/// [`BARKS_PER_SECOND`] in each whole second. Counts the bark.
pub fn bark_allowed(zone: &mut Zone, arena: ArenaId) -> bool {
    let second = zone.now().0 / TICKS_PER_SECOND;
    let w = talks(zone).barks.entry(arena).or_insert((second, 0));
    if w.0 != second {
        *w = (second, 0);
    }
    if w.1 >= BARKS_PER_SECOND {
        return false;
    }
    w.1 += 1;
    true
}

/// Whether `player` may send one more classic message to an NPC this
/// second: at most [`CLASSIC_PER_SECOND`], as many as the HUD takes picks.
fn classic_allowed(zone: &mut Zone, player: PlayerId) -> bool {
    let second = zone.now().0 / TICKS_PER_SECOND;
    let w = talks(zone).classic.entry(player).or_insert((second, 0));
    if w.0 != second {
        *w = (second, 0);
    }
    if w.1 >= CLASSIC_PER_SECOND {
        return false;
    }
    w.1 += 1;
    true
}

/// Cuts `text` into messages of at most `max` bytes, at the last space
/// before the limit where there is one, else at a character boundary.
/// Spaces at the cuts are dropped; empty text gives no message.
pub fn split_message(text: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        if rest.len() <= max {
            out.push(rest.to_owned());
            break;
        }
        let mut end = max;
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let cut = rest[..end]
            .rfind(' ')
            .filter(|&i| i > 0)
            .unwrap_or(end)
            .max(rest.chars().next().map_or(1, char::len_utf8));
        out.push(rest[..cut].trim_end().to_owned());
        rest = rest[cut..].trim_start();
    }
    out
}

/// `text` cut to at most `max` bytes, at a character boundary.
fn cut(text: &str, max: usize) -> Vec<u8> {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.as_bytes()[..end].to_vec()
}

/// One option of a `dialog` event.
struct Opt {
    text: String,
    enabled: bool,
    reason: String,
}

fn options(v: &Value) -> Vec<Opt> {
    v.as_list()
        .unwrap_or(&[])
        .iter()
        .map(|o| Opt {
            text: o.get("text").as_str().unwrap_or("").to_owned(),
            enabled: matches!(o.get("enabled"), Value::Bool(true)),
            reason: o.get("reason").as_str().unwrap_or("").to_owned(),
        })
        .collect()
}

/// The node as the HUD sends it.
fn window_node(node: u16, text: &str, opts: &[Opt]) -> Dialog {
    let text = if text.is_empty() { "..." } else { text };
    Dialog {
        node,
        text: cut(text, hud::MAX_DIALOG_TEXT),
        options: opts
            .iter()
            .take(hud::MAX_OPTIONS)
            .map(|o| DialogOption {
                text: if o.text.is_empty() {
                    b"...".to_vec()
                } else {
                    cut(&o.text, hud::MAX_LINE)
                },
                enabled: o.enabled,
                reason: (!o.enabled && !o.reason.is_empty()).then(|| cut(&o.reason, hud::MAX_NAME)),
            })
            .collect(),
    }
}

/// The node as private messages: its text, the options numbered from 1
/// (a disabled one followed by its reason), and [`CLASSIC_HINT`].
pub fn classic_lines(text: &str, opts: &[(String, bool, String)]) -> Vec<String> {
    let mut lines = split_message(text, MAX_CLASSIC_MESSAGE);
    for (i, (t, enabled, reason)) in opts.iter().enumerate() {
        let line = if !enabled && !reason.is_empty() {
            format!("{}. {t} {reason}", i + 1)
        } else {
            format!("{}. {t}", i + 1)
        };
        lines.extend(split_message(&line, MAX_CLASSIC_MESSAGE));
    }
    lines.push(CLASSIC_HINT.to_owned());
    lines
}

/// Sends `lines` to `to` as private messages from `from`.
fn private(zone: &mut Zone, to: PlayerId, from: PlayerId, lines: &[String]) {
    let Some(c) = zone.iface::<dyn Chat>() else {
        return;
    };
    let Ok(from) = i16::try_from(from.0) else {
        return;
    };
    for l in lines {
        c.send_any_message(zone, &[to], chat_type::PRIVATE, 0, from, l);
    }
}

/// A real player in `arena` with pid `pid`.
fn player_in(zone: &Zone, arena: ArenaId, pid: i64) -> Option<PlayerId> {
    let id = PlayerId(u16::try_from(pid).ok()?);
    zone.players
        .get(id)
        .filter(|p| p.kind != ClientKind::Fake && p.arena == Some(arena))
        .map(|p| p.id)
}

/// Acts on a `dialog`, `dialog_close`, `action` or `xp` event of NPC `n`,
/// as the world steps.
pub fn on_event(zone: &mut Zone, arena: ArenaId, st: &mut ArenaNpcs, n: usize, ev: &Event) {
    let Some(p) = ev
        .get("pid")
        .as_int()
        .and_then(|pid| player_in(zone, arena, pid))
    else {
        return;
    };
    match ev.ev {
        "dialog" => {
            picked(zone, arena, st, n, p);
            send_node(zone, arena, st, n, p, ev);
        }
        "dialog_close" => {
            picked(zone, arena, st, n, p);
            end_talk(zone, p, Some(n));
        }
        "action" => {
            action(zone, st, n, p, ev);
            super::quest::refresh(zone, p);
        }
        // a kill's experience is settled with its loot (`rpg::Spoils`)
        "xp" => {
            let reason = match ev.get("reason").as_str() {
                Some(r @ "dialogue") => r,
                _ => return,
            };
            let amount = ev.get("amount").as_int().unwrap_or(0);
            if amount <= 0 {
                return;
            }
            match zone.iface::<dyn Progression>() {
                Some(prog) => prog.give_xp(zone, p, amount, reason),
                None => {
                    tracing::debug!(target: "npc", pid = p.0, amount, reason, "XP with no progression module");
                }
            }
        }
        _ => {}
    }
}

/// The id of NPC `n`'s node at place `node`, with the NPC's id.
fn node_of(st: &ArenaNpcs, n: usize, node: i64) -> Option<(String, String)> {
    let id = &st.at.get(&n)?.0;
    let k = usize::try_from(node).ok()?;
    Some((id.clone(), st.talk.get(id)?.nodes.get(k)?.clone()))
}

/// The engine answered `p`'s pick with NPC `n`, so it was taken: the quest
/// host is told of the choice.
fn picked(zone: &mut Zone, arena: ArenaId, st: &ArenaNpcs, n: usize, p: PlayerId) {
    let Some(&(a, npc, node, option)) = zone.res.get::<Talks>().and_then(|t| t.picked.get(&p))
    else {
        return;
    };
    if (a, npc) != (arena, n) {
        return;
    }
    talks(zone).picked.remove(&p);
    if let (Some((id, node)), Ok(option)) = (node_of(st, n, node), usize::try_from(option)) {
        let pid = i64::from(p.0);
        let t = oss_npc::quest::Trigger::Choice {
            pid,
            npc: id,
            node,
            option,
        };
        super::quest::fire(zone, arena, t);
    }
}

fn send_node(
    zone: &mut Zone,
    arena: ArenaId,
    st: &mut ArenaNpcs,
    n: usize,
    p: PlayerId,
    ev: &Event,
) {
    let Some(node) = ev.get("node").as_int() else {
        return;
    };
    // an NPC whose fakes couldn't be made has no body: nothing would end the
    // talk when it goes, so none starts, and the engine lets go of the node
    let Some(body) = st.fakes.get(&n).map(|f| f.body) else {
        st.world
            .run(|eng| eng.close_dialog(n, i64::from(p.0), Some(node)));
        return;
    };
    if let Some((id, node)) = node_of(st, n, node) {
        let pid = i64::from(p.0);
        let t = oss_npc::quest::Trigger::Talk { pid, npc: id, node };
        super::quest::fire(zone, arena, t);
    }
    let text = ev.get("text").as_str().unwrap_or("").to_owned();
    let opts = options(ev.get("options"));
    let window = match (
        unit_of(n),
        u16::try_from(node).ok().filter(|&k| k != u16::MAX),
    ) {
        (Some(unit), Some(k)) => hud::dialog(zone, p, unit, &window_node(k, &text, &opts))
            .unwrap_or_else(|e| {
                tracing::warn!(target: "npc", npc = n, "dialogue node not sent to the HUD: {e:?}");
                false
            }),
        _ => false,
    };
    if !window {
        let o: Vec<(String, bool, String)> = opts
            .into_iter()
            .map(|o| (o.text, o.enabled, o.reason))
            .collect();
        private(zone, p, body, &classic_lines(&text, &o));
    }
    talks(zone).by.insert(
        p,
        Talk {
            arena,
            npc: n,
            body,
            node: Some(node),
            window,
        },
    );
}

/// Ends `p`'s conversation (with NPC `npc`, or any), closing the window.
fn end_talk(zone: &mut Zone, p: PlayerId, npc: Option<usize>) {
    let Some(t) = zone.res.get::<Talks>().and_then(|t| t.by.get(&p)).copied() else {
        return;
    };
    if npc.is_some_and(|n| n != t.npc) {
        return;
    }
    talks(zone).by.remove(&p);
    if t.window
        && let Some(unit) = unit_of(t.npc)
    {
        hud::dialog_close(zone, p, unit);
    }
}

/// The NPC whose body is `body` is gone (dead, removed, or its world
/// dropped): its conversations end and their windows close.
pub fn npc_gone(zone: &mut Zone, body: PlayerId) {
    let who: Vec<(PlayerId, usize)> = zone
        .res
        .get::<Talks>()
        .map(|t| {
            t.by.iter()
                .filter(|(_, t)| t.body == body)
                .map(|(p, t)| (*p, t.npc))
                .collect()
        })
        .unwrap_or_default();
    for (p, n) in who {
        end_talk(zone, p, Some(n));
    }
}

fn name_of(zone: &Zone, p: PlayerId) -> String {
    zone.players
        .get(p)
        .map(|x| x.name.clone())
        .unwrap_or_default()
}

fn action(zone: &mut Zone, st: &ArenaNpcs, n: usize, p: PlayerId, ev: &Event) {
    let arg = ev.get("arg").as_str().unwrap_or("").to_owned();
    // the engine keeps an action's `arg` bare and names the NPC: what it
    // gives is kept under the pack of that NPC's file
    let pack = npc_pack(st, n);
    let packs = pack_ids(&st.packs);
    match ev.get("do").as_str().unwrap_or("") {
        "set_flag" => set_flag(zone, p, &pack, &arg, true),
        "clear_flag" => set_flag(zone, p, &pack, &arg, false),
        "give_item" | "take_item" => {
            let count = ev.get("count").as_int().unwrap_or(1);
            let delta = if ev.get("do").as_str() == Some("take_item") {
                -count
            } else {
                count
            };
            move_items(zone, p, &arg, delta, "dialogue");
        }
        "give_credits" => {
            let amount = ev.get("amount").as_int().unwrap_or(0);
            let name = st
                .at
                .get(&n)
                .and_then(|(id, _)| st.defs.get(id))
                .map(|d| d.name.clone())
                .unwrap_or_default();
            let notice = items::Notice::new(oss_proto::ext::shop::reason::OTHER, name);
            let done = items::reward_wallets(zone, &[(p, amount, 0)], "npc dialogue", &notice);
            if done.first().is_none_or(Option::is_none) {
                tracing::warn!(target: "npc", pid = p.0, amount, "dialogue credits not given: no wallet");
            }
        }
        "shop" => {
            if let Some(arena) = zone.players.get(p).and_then(|x| x.arena)
                && items::runs_in(zone, arena)
                && items::shop_on(zone, arena)
            {
                super::super::cmdman::command(zone, p, "shop", Target::Arena(arena));
            }
        }
        "standing" => {
            let amount = ev.get("amount").as_int().unwrap_or(0);
            // where the player stands now, the session's value over the
            // layer's, and where this puts them
            let id = format!("{pack}/{arg}");
            let now = player_data(zone, p, &packs)
                .standing
                .get(&id)
                .copied()
                .unwrap_or(0);
            let target = now.saturating_add(amount).clamp(-1000, 1000);
            let key = (name_of(zone, p), pack);
            if let Some(prog) = zone.iface::<dyn Progression>() {
                // the layer is moved from what it keeps to the target, so a
                // value held for the session goes into it once it has room
                let kept = prog
                    .standing(zone, p)
                    .and_then(|s| s.get(&id).copied())
                    .unwrap_or(0);
                if prog.add_standing(zone, p, &key.1, &arg, target.saturating_sub(kept)) {
                    if let Some(g) = talks(zone).given.get_mut(&key) {
                        g.standing.remove(&id);
                    }
                    return;
                }
            }
            // not kept by the layer (or no layer): kept for the session
            talks(zone)
                .given
                .entry(key)
                .or_default()
                .standing
                .insert(id, target);
        }
        "start_quest"
            if st.quest_ids.contains(&arg)
                && zone
                    .players
                    .get(p)
                    .and_then(|x| x.arena)
                    .is_some_and(|a| super::quest::takes_start(zone, a)) =>
        {
            let Some(arena) = zone.players.get(p).and_then(|x| x.arena) else {
                return;
            };
            let pid = i64::from(p.0);
            let t = oss_npc::quest::Trigger::StartQuest { pid, quest: arg };
            super::quest::fire(zone, arena, t);
        }
        "start_quest" => {
            let key = (name_of(zone, p), pack);
            talks(zone)
                .given
                .entry(key)
                .or_default()
                .quests
                .insert(arg, "active".into());
        }
        _ => {}
    }
}

fn set_flag(zone: &mut Zone, p: PlayerId, pack: &str, flag: &str, on: bool) {
    if flag.is_empty() {
        return;
    }
    if let Some(prog) = zone.iface::<dyn Progression>() {
        prog.set_flag(zone, p, pack, flag, on);
        return;
    }
    let key = (name_of(zone, p), pack.to_owned());
    let set = talks(zone).flags.entry(key).or_default();
    if on {
        set.insert(flag.to_owned());
    } else {
        set.remove(flag);
    }
}

fn flags(zone: &Zone, p: PlayerId, pack: &str) -> BTreeSet<String> {
    if let Some(prog) = zone.iface::<dyn Progression>() {
        return prog.flags(zone, p, pack);
    }
    zone.res
        .get::<Talks>()
        .and_then(|t| t.flags.get(&(name_of(zone, p), pack.to_owned())))
        .cloned()
        .unwrap_or_default()
}

/// The player's items in the ledger, by key, summed over their hulls.
fn item_counts(zone: &Zone, p: PlayerId) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    let Some(purse) = items::accounts(zone).and_then(|a| a.borrow().purse(p.0)) else {
        return out;
    };
    for hull in &purse.hulls {
        for (k, c) in hull {
            *out.entry(k.clone()).or_insert(0) += i64::from(*c);
        }
    }
    out
}

/// Gives `p` `delta` of item `key` (takes, when negative) in one ledger
/// transaction with `reason`: a gift goes into their current hull, at most
/// up to the catalogue's limit (the first hull for a spectator); a take comes from their current hull first,
/// then the others. Returns how many moved, 0 when nothing could.
pub(super) fn move_items(zone: &mut Zone, p: PlayerId, key: &str, delta: i64, reason: &str) -> i64 {
    let Some(acc) = items::accounts(zone) else {
        tracing::warn!(target: "npc", pid = p.0, key, reason, "NPC items need the items module");
        return 0;
    };
    let current = zone
        .players
        .get(p)
        .map(|x| if x.ship.is_spec() { 0 } else { x.ship.0.min(7) })
        .unwrap_or(0);
    let moved = {
        let mut a = acc.borrow_mut();
        let (Some(purse), Some(most)) = (a.purse(p.0), a.most(key)) else {
            tracing::warn!(target: "npc", pid = p.0, key, reason, "NPC items: no wallet, or no such item in the catalogue");
            return 0;
        };
        let at = a.now(0);
        let commit = |ship: u8, held: u16, count: u16| Commit {
            pid: p.0,
            module: LEDGER_MODULE.into(),
            reason: reason.into(),
            at,
            change: Change::Item {
                key: key.to_owned(),
                ship,
                delta: i32::from(count) - i32::from(held),
                count,
            },
        };
        let held = |ship: u8| *purse.hulls[usize::from(ship)].get(key).unwrap_or(&0);
        let mut cs = Vec::new();
        if delta > 0 {
            let h = held(current);
            let count = i64::from(h).saturating_add(delta).min(i64::from(most));
            let count = u16::try_from(count).unwrap_or(most);
            if count > h {
                cs.push(commit(current, h, count));
            }
        } else {
            let mut left = delta.saturating_neg();
            let order = std::iter::once(current).chain((0..8).filter(|&s| s != current));
            for ship in order {
                if left == 0 {
                    break;
                }
                let h = held(ship);
                let take = left.min(i64::from(h));
                if take > 0 {
                    let count = u16::try_from(i64::from(h) - take).unwrap_or(0);
                    cs.push(commit(ship, h, count));
                    left -= take;
                }
            }
        }
        if cs.is_empty() {
            return 0;
        }
        if let Err(e) = a.commit_all(&cs) {
            tracing::warn!(target: "npc", pid = p.0, key, reason, "NPC items not stored: {e}");
            return 0;
        }
        cs.iter()
            .map(|c| match c.change {
                Change::Item { delta, .. } => i64::from(delta),
                _ => 0,
            })
            .sum::<i64>()
    };
    items::ledger_settle(zone, p, true);
    moved
}

/// The player's state for the world's dialogue conditions, in a world
/// of the packs `packs` (their ids, the world's own first).
fn player_data(zone: &Zone, p: PlayerId, packs: &[String]) -> PlayerData {
    let name = name_of(zone, p);
    let mut quests = BTreeMap::new();
    if let Some(t) = zone.res.get::<Talks>() {
        for pack in packs {
            if let Some(g) = t.given.get(&(name.clone(), pack.clone())) {
                quests.extend(g.quests.clone());
            }
        }
    }
    // the quest host's states, over the session's
    quests.extend(super::quest::states(zone, p));
    let (flags, standing) = ledger(zone, p, packs);
    PlayerData {
        flags,
        items: item_counts(zone, p),
        standing,
        titles: BTreeSet::new(),
        quests,
    }
}

/// The player's flags in the packs `packs` (their ids, the world's own
/// first: its flags bare, another's as `<pack id>/<flag>`, as the engine
/// reads them), and their standings in every pack, keyed
/// `<pack id>/<faction>`.
pub(super) fn ledger(
    zone: &Zone,
    p: PlayerId,
    packs: &[String],
) -> (BTreeSet<String>, BTreeMap<String, i64>) {
    let name = name_of(zone, p);
    let talks = zone.res.get::<Talks>();
    // standings are keyed `<pack id>/<faction>`: every pack's, so that a
    // condition may read another pack's
    // what the layer keeps, under what this session holds for the changes
    // it couldn't
    let mut standing = zone
        .iface::<dyn Progression>()
        .and_then(|prog| prog.standing(zone, p))
        .unwrap_or_default();
    if let Some(t) = talks {
        standing.extend(
            t.given
                .iter()
                .filter(|((n, _), _)| *n == name)
                .flat_map(|(_, g)| g.standing.iter().map(|(k, v)| (k.clone(), *v))),
        );
    }
    let mut all = packs
        .first()
        .map(|own| flags(zone, p, own))
        .unwrap_or_default();
    for pack in packs.iter().skip(1) {
        all.extend(
            flags(zone, p, pack)
                .into_iter()
                .map(|f| format!("{pack}/{f}")),
        );
    }
    (all, standing)
}

/// Runs `f` on `arena`'s world after giving it `p`'s state. False if the
/// arena has no world.
fn with_world(zone: &mut Zone, arena: ArenaId, p: PlayerId, f: impl FnOnce(&mut World)) -> bool {
    let Some(packs) =
        super::with(zone, |w| w.arenas.get(&arena).map(|st| pack_ids(&st.packs))).flatten()
    else {
        return false;
    };
    let data = player_data(zone, p, &packs);
    super::with(zone, |w| {
        w.arenas.get_mut(&arena).map(|st| {
            st.world.run(|eng| {
                eng.set_player_data(i64::from(p.0), data);
                f(eng);
            });
        })
    })
    .flatten()
    .is_some()
}

/// `p` asks NPC `n` of `arena` to talk. A conversation with another NPC
/// ends first.
fn open(zone: &mut Zone, arena: ArenaId, p: PlayerId, n: usize) {
    talks(zone).picked.remove(&p);
    if let Some(t) = talks(zone).by.get(&p).copied()
        && (t.npc != n || t.arena != arena)
    {
        super::with(zone, |w| {
            if let Some(st) = w.arenas.get_mut(&t.arena) {
                st.world
                    .run(|eng| eng.close_dialog(t.npc, i64::from(p.0), None));
            }
        });
        end_talk(zone, p, None);
    }
    with_world(zone, arena, p, |w| w.open_dialog(n, i64::from(p.0)));
}

/// `p` answers `option` (0 first) of the node they hold with NPC `n`.
fn pick(zone: &mut Zone, arena: ArenaId, p: PlayerId, n: usize, node: i64, option: i64) {
    talks(zone).picked.insert(p, (arena, n, node, option));
    with_world(zone, arena, p, |w| w.pick(n, i64::from(p.0), node, option));
}

/// `p` leaves their conversation with NPC `n`. A close is not answered:
/// the HUD host has already cleared the node it held.
fn close(zone: &mut Zone, arena: ArenaId, p: PlayerId, n: usize, node: Option<i64>) {
    super::with(zone, |w| {
        if let Some(st) = w.arenas.get_mut(&arena) {
            st.world
                .run(|eng| eng.close_dialog(n, i64::from(p.0), node));
        }
    });
    let t = talks(zone);
    t.picked.remove(&p);
    if t.by.get(&p).is_some_and(|t| t.npc == n && t.arena == arena) {
        t.by.remove(&p);
    }
}

/// True if NPC `n` of `arena` is alive.
fn alive(zone: &Zone, arena: ArenaId, n: usize) -> bool {
    super::with(zone, |w| {
        w.arenas
            .get(&arena)
            .is_some_and(|st| st.fakes.contains_key(&n))
    })
    .unwrap_or(false)
}

fn on_pick(zone: &mut Zone, ev: &DialogPicked) {
    if !loaded(zone) {
        return;
    }
    let n = usize::from(ev.pick.unit);
    if !alive(zone, ev.arena, n) {
        // a window left open on an NPC that is gone closes
        end_talk(zone, ev.player, Some(n));
        return;
    }
    let node = ev.pick.node.map(i64::from);
    match ev.pick.choice {
        Choice::Open => open(zone, ev.arena, ev.player, n),
        Choice::Option(o) => {
            if let Some(node) = node {
                pick(zone, ev.arena, ev.player, n, node, i64::from(o));
            }
        }
        Choice::Close => close(zone, ev.arena, ev.player, n, node),
    }
}

/// The NPC whose body is `body` in `arena`.
fn npc_by_body(zone: &Zone, arena: ArenaId, body: PlayerId) -> Option<usize> {
    super::with(zone, |w| {
        w.arenas.get(&arena).and_then(|st| {
            st.fakes
                .iter()
                .find(|(_, f)| f.body == body)
                .map(|(n, _)| *n)
        })
    })
    .flatten()
}

fn on_chat(zone: &mut Zone, ev: &ChatMessage) {
    let (chat_type::PRIVATE, Some(to), Some(arena)) = (ev.kind, ev.to, ev.arena) else {
        return;
    };
    if !loaded(zone) {
        return;
    }
    let Some(n) = npc_by_body(zone, arena, to) else {
        return;
    };
    let p = ev.from;
    // only a real player in this arena talks; a fake's message would leave
    // player data in the engine for a pid it has no player for
    if player_in(zone, arena, i64::from(p.0)).is_none() {
        return;
    }
    let text = ev.text.trim().to_ascii_lowercase();
    let held = talks(zone)
        .by
        .get(&p)
        .filter(|t| t.arena == arena && t.npc == n)
        .and_then(|t| t.node);
    let leaving = matches!(text.as_str(), "0" | "bye");
    if !leaving && !classic_allowed(zone, p) {
        return;
    }
    match (held, text.as_str()) {
        (_, "0" | "bye") => {
            if talks(zone).by.get(&p).is_some_and(|t| t.npc == n) {
                super::with(zone, |w| {
                    if let Some(st) = w.arenas.get_mut(&arena) {
                        st.world
                            .run(|eng| eng.close_dialog(n, i64::from(p.0), held));
                    }
                });
                // a window this player has open closes too
                end_talk(zone, p, Some(n));
            }
        }
        (Some(node), t) if t.parse::<i64>().is_ok() => {
            if let Ok(k) = t.parse::<i64>()
                && (1..=hud::MAX_OPTIONS as i64).contains(&k)
            {
                pick(zone, arena, p, n, node, k - 1);
            }
        }
        _ => open(zone, arena, p, n),
    }
}

fn on_arena(zone: &mut Zone, ev: &ArenaAction) {
    if ev.action == ArenaActionKind::Destroy && loaded(zone) {
        talks(zone).barks.remove(&ev.arena);
    }
}

fn on_player(zone: &mut Zone, ev: &PlayerAction) {
    if !loaded(zone) {
        return;
    }
    match ev.action {
        Action::LeaveArena => {
            // Nothing is sent: the client drops the dialogue itself when the
            // player leaves the arena (game_hud, client behaviour), and by now
            // they are no longer playing there. The HUD host forgets the held
            // node, and the npc module's removal of the player from the world
            // closes the engine's.
            let t = talks(zone);
            t.by.remove(&ev.player);
            t.classic.remove(&ev.player);
            t.picked.remove(&ev.player);
        }
        Action::Disconnect => {
            let name = name_of(zone, ev.player);
            let t = talks(zone);
            t.by.remove(&ev.player);
            t.classic.remove(&ev.player);
            t.picked.remove(&ev.player);
            t.flags.retain(|(n, _), _| *n != name);
            t.given.retain(|(n, _), _| *n != name);
        }
        _ => {}
    }
}

/// The nearest living NPC in `arena` that talks, with `at` within its
/// `talk_range`.
fn nearest_talker(zone: &Zone, arena: ArenaId, (x, y): (i64, i64)) -> Option<usize> {
    super::with(zone, |w| {
        let st = w.arenas.get(&arena)?;
        st.at
            .iter()
            .filter(|(n, _)| st.fakes.contains_key(n))
            .filter_map(|(&n, (id, (nx, ny)))| {
                let t = st.talk.get(id)?;
                let d2 = (nx - x) * (nx - x) + (ny - y) * (ny - y);
                (t.has_nodes && !t.hostile && d2 <= t.talk_range * t.talk_range).then_some((d2, n))
            })
            .min()
            .map(|(_, n)| n)
    })
    .flatten()
}

fn c_talk(zone: &mut Zone, inv: &Invocation<'_>) {
    let p = inv.sender;
    let Some(arena) = inv.arena else {
        return;
    };
    let Some(at) = zone
        .players
        .get(p)
        .filter(|x| !x.ship.is_spec())
        .map(|x| (i64::from(x.pos.x), i64::from(x.pos.y)))
    else {
        super::super::chat::message(zone, p, "You need to be in a ship to talk.");
        return;
    };
    if super::is_dead(zone, p) {
        super::super::chat::message(zone, p, "You can't talk until you're back.");
        return;
    }
    match nearest_talker(zone, arena, at) {
        Some(n) => open(zone, arena, p, n),
        None => super::super::chat::message(zone, p, "No one near enough to talk to."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_splits_at_spaces_within_the_limit() {
        let word = "abcdefghi ";
        let text = word.repeat(50);
        let parts = split_message(&text, MAX_CLASSIC_MESSAGE);
        assert!(parts.iter().all(|p| p.len() <= MAX_CLASSIC_MESSAGE));
        assert!(
            parts
                .iter()
                .all(|p| !p.starts_with(' ') && !p.ends_with(' '))
        );
        assert_eq!(parts.join(" "), text.trim());
        assert_eq!(parts[0].len(), 199);
    }

    #[test]
    fn a_word_longer_than_the_limit_is_cut_at_a_character() {
        let text = "é".repeat(150);
        let parts = split_message(&text, MAX_CLASSIC_MESSAGE);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].len(), 200);
        assert_eq!(parts.concat(), text);
        assert!(split_message("   ", 200).is_empty());
        assert_eq!(split_message("short", 200), vec!["short"]);
    }

    #[test]
    fn a_disabled_option_shows_its_reason_to_classic_clients() {
        let lines = classic_lines(
            "Hello.",
            &[
                ("Ask.".into(), true, String::new()),
                ("Run it.".into(), false, "[Lv 5+]".into()),
            ],
        );
        assert_eq!(
            lines,
            vec!["Hello.", "1. Ask.", "2. Run it. [Lv 5+]", CLASSIC_HINT]
        );
    }

    #[test]
    fn talkers_read_range_attitude_and_nodes() {
        let files = BTreeMap::from([
            (
                "server/npcs/a.npc.toml".to_owned(),
                "id = \"a\"\nattitude = \"friendly\"\n[dialogue]\ntalk_range = 90\nstart = \"r\"\n[[dialogue.node]]\nid = \"r\"\ntext = \"x\"\n".to_owned(),
            ),
            (
                "server/npcs/b.npc.toml".to_owned(),
                "id = \"b\"\nattitude = \"hostile\"\n".to_owned(),
            ),
        ]);
        let t = talkers(&files);
        assert_eq!(
            t["a"],
            Talker {
                talk_range: 90,
                hostile: false,
                has_nodes: true,
                nodes: vec!["r".to_owned()],
            }
        );
        assert_eq!(
            t["b"],
            Talker {
                talk_range: DEFAULT_TALK_RANGE,
                hostile: true,
                has_nodes: false,
                nodes: Vec::new(),
            }
        );
    }

    #[test]
    fn units_are_npc_indexes_below_ffff() {
        assert_eq!(unit_of(12), Some(12));
        assert_eq!(unit_of(0xFFFF), None);
    }
}
