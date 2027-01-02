//! Answering a zone-link request: authorization in the spec's order and the
//! read-only operations, over a [`ZoneView`] so the conformance vectors can
//! drive it with a model zone.

use base64::Engine;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::proto::{ErrorObj, Frame, hex};

/// The operations of zone-link 0.1.0 and since 0.28.0 `my_rights`, all in
/// scope `read`.
pub const OPS: &[&str] = &[
    "zone_info",
    "list_arenas",
    "get_settings",
    "get_map",
    "list_files",
    "my_rights",
];
/// Every op this version offers: the read ops, the feature ops, the arena
/// ops, the owner writes, the owner feature ops, since 0.32.0 the timer
/// ops, then the control ops.
pub fn all_ops() -> Vec<&'static str> {
    let timers = super::timers::OPS;
    OPS.iter()
        .chain(super::features::OPS.iter())
        .chain(super::arenas::OPS.iter())
        .chain(
            super::writes::OPS
                .iter()
                .filter(|o| !timers.contains(o) && **o != super::writes::ZONE_PACKS_READ),
        )
        // zone-link 0.41.0: arena_zone_packs before set_arena_zone_pack
        .chain(super::writes::FEATURE_OPS.iter().flat_map(|o| {
            let read = (*o == "set_arena_zone_pack").then_some(&super::writes::ZONE_PACKS_READ);
            read.into_iter().chain(std::iter::once(o))
        }))
        .chain(timers.iter())
        .chain(super::controls::OPS.iter())
        .copied()
        .collect()
}

/// The scope this version defines.
pub const SCOPE_READ: &str = "read";
/// Most requests in progress per connection.
pub const MAX_IN_FLIGHT: usize = 8;
/// Largest map `get_map` sends.
pub const MAX_MAP: u64 = 2 * 1024 * 1024;
/// Gives a binding's player every arena.
pub const CAP_ZONE: &str = "zonelink_zone";
/// Gives a binding's player one arena (granted by their group there).
pub const CAP_ARENA: &str = "zonelink_arena";
/// Links and unlinks the zone.
pub const CAP_LINK: &str = "zonelink_link";

/// A file the zone holds: its name and bytes.
pub struct FileData {
    /// File name without folders.
    pub name: String,
    /// Contents.
    pub data: Vec<u8>,
}

/// An arena's map file as [`ZoneView::map`] finds it.
pub enum MapFile {
    /// The arena has none.
    None,
    /// Larger than the limit; not read.
    TooLarge,
    /// The file.
    File(FileData),
}

/// One arena as `list_arenas` shows it.
pub struct ArenaSummary {
    /// Lower-case name.
    pub name: String,
    /// Running now.
    pub live: bool,
    /// Players in it.
    pub players: usize,
    /// Its map file, if any.
    pub map: Option<FileData>,
}

/// What [`answer`] needs to know about a zone.
pub trait ZoneView {
    /// The zone's advertised name.
    fn zone_name(&mut self) -> String;
    /// Players connected.
    fn players(&mut self) -> usize;
    /// Whether the zone serves the Bots pack, so has the bot ops
    /// (zone-link 0.6.0).
    fn serves_bots(&mut self) -> bool {
        false
    }
    /// `[ZoneLink] PlayUrl` (zone-link 0.7.0), only when it is valid.
    fn play_url(&mut self) -> Option<String> {
        None
    }
    /// The player name of a binding.
    fn binding(&mut self, id: &str) -> Option<String>;
    /// Every arena that exists, any order.
    fn arenas(&mut self) -> Vec<ArenaSummary>;
    /// Whether `arena` (lower case, valid) exists.
    fn arena_exists(&mut self, arena: &str) -> bool;
    /// Whether `player`'s zone-wide group has `cap` when `arena` is
    /// `None`; else, since zone-link 0.28.0, whether any of their groups
    /// that count in `arena` has it (the zone-wide group, the staff list's
    /// group for the arena, an `active` record's group there), the
    /// zone-wide-only capabilities from the zone-wide group alone.
    fn has_cap(&mut self, player: &str, arena: Option<&str>, cap: &str) -> bool;
    /// Since 0.28.0, what `my_rights` answers for `player` (lower case).
    fn rights(&mut self, player: &str) -> Value {
        let _ = player;
        json!({
            "zone": { "group": "default", "level": "default", "capabilities": [] },
            "arenas": [],
        })
    }
    /// The arena's settings as `(section, key, value)`.
    fn settings(&mut self, arena: &str) -> Vec<(String, String, String)>;
    /// The arena's map file, read only when it is at most `max` bytes.
    fn map(&mut self, arena: &str, max: u64) -> MapFile;
    /// The arena's level files in order, `None` data when missing.
    fn level_files(&mut self, arena: &str) -> Vec<(String, Option<Vec<u8>>)>;
    /// What `zone_info` reports under the `features` scope, if the zone has
    /// a features store.
    fn facts(&mut self) -> Option<crate::modules::features::ops::Facts> {
        None
    }
    /// What `zone_info` reports under the `arenas` scope: the arena policy
    /// and what owners may do with features.
    fn arena_policy(&mut self) -> Option<serde_json::Value> {
        None
    }
    /// `[Features] OwnerMay` is `listed`, and `OwnerList`'s ids.
    fn owner_may(&mut self) -> (bool, Vec<String>) {
        (false, Vec::new())
    }
    /// Whether `player` owns `arena` and its record is active.
    fn owns_active(&mut self, player: &str, arena: &str) -> bool {
        let _ = (player, arena);
        false
    }
    /// Whether `player` is a co-moderator of `arena` and its record is
    /// active (zone-link 0.10.0).
    fn helps_active(&mut self, player: &str, arena: &str) -> bool {
        let _ = (player, arena);
        false
    }
    /// Whether `arena` has a record that is not declined (zone-link
    /// 0.25.0, `list_arenas`' `record`).
    fn has_record(&mut self, arena: &str) -> bool {
        let _ = arena;
        false
    }
    /// Whether `player` owns an arena whose record is active.
    fn owns_any_active(&mut self, player: &str) -> bool {
        let _ = player;
        false
    }
    /// Whether `player` (lower case) sees `arena` in `list_arenas` as its
    /// privacy says (zone-link 0.16.0), leaving those who may edit it and
    /// staff aside: an open arena, or one without a record, always.
    fn listed_for(&mut self, player: &str, arena: &str) -> bool {
        let _ = (player, arena);
        true
    }
    /// An installed feature's scope (`zone` or `arena`) and arenas.
    fn installed(&mut self, id: &str) -> Option<(String, Vec<String>)> {
        let _ = id;
        None
    }
}

/// Whether `player` passes the arena check for `arena` by their groups:
/// `zonelink_zone` zone-wide, or in the arena's scope `zonelink_arena` or
/// since 0.28.0 `arena_settings`, or since 0.43.0 `zonelink_arenas`
/// zone-wide (staff who may write an arena may read it). The record grants
/// (an active record's owner and co-mods) are the caller's.
pub fn may_edit(view: &mut dyn ZoneView, player: &str, arena: &str) -> bool {
    view.has_cap(player, None, CAP_ZONE)
        || view.has_cap(player, None, super::arenas::CAP_ARENAS)
        || view.has_cap(player, Some(arena), CAP_ARENA)
        || view.has_cap(player, Some(arena), "arena_settings")
}

/// An arena name argument, lower-cased (see [`arena_name`]).
pub fn arena_arg(args: &Map<String, Value>) -> Option<String> {
    arena_name(args.get("arena")?.as_str()?)
}

/// An arena name: 1–15 ASCII letters, digits and (since 0.3.0) `-`,
/// lower-cased.
pub fn arena_name(s: &str) -> Option<String> {
    super::arenas::arena_name(s)
}

/// Settings never sent (nor, later, written). Keys named for a password,
/// a secret or a token are denied too, in any section, though this
/// function doesn't check them: see [`secret_key`].
pub fn denied(section: &str, key: &str) -> bool {
    section.eq_ignore_ascii_case("modules")
        || (section.eq_ignore_ascii_case("general")
            && ["map", "levelfiles", "scoregroup", "needcap"]
                .iter()
                .any(|k| key.eq_ignore_ascii_case(k)))
        || (section.eq_ignore_ascii_case("misc") && key.eq_ignore_ascii_case("levelfiles"))
}

/// Whether `key` holds `password`, `passwd`, `secret` or `token`, in any
/// case: a denied setting in any section (zone-link 0.27.0, "Locked
/// settings"), so never sent by `get_settings` and never an owner setting.
/// Only the key counts: a section named for one of the words is sent.
pub fn secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    ["password", "passwd", "secret", "token"]
        .iter()
        .any(|w| key.contains(w))
}

fn file_info(name: &str, data: &[u8]) -> Value {
    json!({"name": name, "size": data.len(), "sha256": hex(&Sha256::digest(data))})
}

#[allow(clippy::too_many_arguments)]
/// The `res` frame for `req`. `software` is what `hello` sent; `in_flight`
/// counts the requests already in progress.
pub fn answer(
    view: &mut dyn ZoneView,
    software: &super::proto::Software,
    scopes: &[String],
    in_flight: usize,
    id: &str,
    op: &str,
    binding: &str,
    args: &Map<String, Value>,
) -> Frame {
    let fail = |code: &str, msg: &str| Frame::Res {
        id: id.to_owned(),
        ok: None,
        error: Some(ErrorObj::new(code, msg)),
    };
    if !OPS.contains(&op) {
        return fail("unknown_op", "This zone does not offer that operation.");
    }
    if !scopes.iter().any(|s| s == SCOPE_READ) {
        return fail("scope_denied", "This zone does not allow reading.");
    }
    let Some(player) = view.binding(binding) else {
        return fail("unknown_binding", "This zone has no such binding.");
    };
    let arena = if matches!(op, "get_settings" | "get_map" | "list_files") {
        let Some(a) = arena_arg(args) else {
            return fail("bad_request", "Give an arena name: letters, digits and -.");
        };
        if !view.arena_exists(&a) {
            return fail("not_found", "No such arena.");
        }
        // since 0.4.0 an owner reads their own active arena too, and since
        // 0.10.0 its co-moderators
        if !may_edit(view, &player, &a)
            && !view.owns_active(&player, &a)
            && !view.helps_active(&player, &a)
        {
            return fail("forbidden", "You may not open this arena.");
        }
        a
    } else {
        String::new()
    };
    if in_flight >= MAX_IN_FLIGHT {
        return fail("busy", "Too many requests at once; try again.");
    }
    let ok = match op {
        "my_rights" => view.rights(&player.to_ascii_lowercase()),
        "zone_info" => {
            let mut ops = all_ops();
            if view.serves_bots() {
                ops.extend(super::botops::OPS);
            }
            let mut info = json!({
                "name": view.zone_name(),
                "software": software,
                "protocol": super::proto::PROTOCOL,
                "ops": ops,
                "scopes": scopes,
                "players": view.players(),
            });
            // since 0.7.0, in any scope
            if let Some(u) = view.play_url() {
                info["play_url"] = u.into();
            }
            // since 0.2.1: what a site resolves feature bundles against
            if scopes.iter().any(|s| s == super::features::SCOPE)
                && let Some(f) = view.facts()
            {
                // only what a site can read: one bad name would make it
                // discard all three (zone-link, zone_info)
                let name = |s: &str, max: usize, dot: bool| {
                    (1..=max).contains(&s.len())
                        && s.bytes().all(|b| {
                            b.is_ascii_lowercase()
                                || b.is_ascii_digit()
                                || b == b'_'
                                || b == b'-'
                                || (dot && b == b'.')
                        })
                };
                let caps: Map<String, Value> = f
                    .capabilities
                    .into_iter()
                    .filter(|(k, v)| name(k, 32, false) && (1..=65535).contains(v))
                    .map(|(k, v)| (k, v.into()))
                    .collect();
                let modules: Map<String, Value> = f
                    .modules
                    .into_iter()
                    .filter(|(k, _)| name(k, 32, false))
                    .map(|(k, v)| (k, v.filter(|f| name(f, 64, true)).into()))
                    .collect();
                info["server_api"] = f.server_api.into();
                info["capabilities"] = caps.into();
                info["modules"] = modules.into();
            }
            // since 0.3.0: the arena policy, as a site shows it to players
            if scopes.iter().any(|s| s == super::arenas::SCOPE)
                && let Some(p) = view.arena_policy()
            {
                info["arenas"] = p;
            }
            info
        }
        "list_arenas" => {
            let mut arenas = view.arenas();
            arenas.sort_by(|a, b| a.name.cmp(&b.name));
            let lower = player.to_ascii_lowercase();
            let owners = scopes.iter().any(|s| s == super::arenas::SCOPE);
            let staff = view.has_cap(&player, None, super::arenas::CAP_ARENAS);
            let mut list: Vec<Value> = Vec::new();
            for a in &arenas {
                // since 0.4.0 an owner may read their active arena, and since
                // 0.10.0 its co-moderators
                let edit = may_edit(view, &player, &a.name)
                    || (owners
                        && (view.owns_active(&lower, &a.name)
                            || view.helps_active(&lower, &a.name)));
                // since 0.16.0 hidden and invite-only arenas are left out
                if !edit && !staff && !view.listed_for(&lower, &a.name) {
                    continue;
                }
                list.push(json!({
                    "name": a.name,
                    "live": a.live,
                    "players": if a.live { a.players } else { 0 },
                    "may_edit": edit,
                    "map": a.map.as_ref().map(|m| file_info(&m.name, &m.data)),
                    // since 0.25.0
                    "record": view.has_record(&a.name),
                }));
            }
            json!({ "arenas": list })
        }
        "get_settings" => {
            let mut s: Vec<_> = view
                .settings(&arena)
                .into_iter()
                .filter(|(sec, key, _)| !denied(sec, key) && !secret_key(key))
                .collect();
            s.sort_by_cached_key(|(sec, key, _)| {
                (sec.to_ascii_lowercase(), key.to_ascii_lowercase())
            });
            let s: Vec<Value> = s
                .into_iter()
                .map(
                    |(section, key, value)| json!({"section": section, "key": key, "value": value}),
                )
                .collect();
            json!({"arena": arena, "settings": s})
        }
        "get_map" => match view.map(&arena, MAX_MAP) {
            MapFile::None => json!({"arena": arena, "map": null}),
            MapFile::TooLarge => {
                return fail("too_large", "The map is over 2 MiB.");
            }
            MapFile::File(f) => {
                let mut m = file_info(&f.name, &f.data);
                m["data"] = base64::engine::general_purpose::STANDARD
                    .encode(&f.data)
                    .into();
                json!({"arena": arena, "map": m})
            }
        },
        _ => {
            let files: Vec<Value> = view
                .level_files(&arena)
                .into_iter()
                .map(|(name, data)| match data {
                    Some(d) => file_info(&name, &d),
                    None => json!({"name": name, "size": null, "sha256": null}),
                })
                .collect();
            json!({"arena": arena, "files": files})
        }
    };
    Frame::Res {
        id: id.to_owned(),
        ok: match ok {
            Value::Object(m) => Some(m),
            _ => Some(Map::new()),
        },
        error: None,
    }
}
