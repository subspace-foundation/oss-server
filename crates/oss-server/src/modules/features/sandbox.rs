//! The `checking` stage's last two steps: the settings against the module's
//! schema (zone-link Settings), and the main chunk in a throwaway host.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;

use crate::config::{ConfigFile, search};
use crate::lua::api::Shared;
use crate::lua::engine::Engine;
use crate::lua::map::{Region, Regions};
use crate::lua::settings::{self, Manifest, SettingsError};
use crate::modules::mapdata::{self, ArenaMap};
use crate::zone::Zone;

use super::bundle::ModuleHalf;

/// One settings problem: `unknown`, `invalid` or `unbound`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingProblem {
    pub arena: Option<String>,
    pub key: String,
    pub problem: &'static str,
}

/// The regions of a map, as the Lua host builds them for an arena.
///
/// A copy of the Lua host's `host::regions` (without its per-zone cache),
/// which is private to the host; the two should be shared once the host
/// offers it.
fn regions_of(map: &ArenaMap) -> Regions {
    let mut out = Regions::new();
    // a region needs a name to be found by
    for r in map.regions.iter().filter(|r| !r.name.is_empty()) {
        out.entry(r.name.clone())
            .or_insert_with(|| Region::new(r.tiles.clone()));
    }
    out
}

/// The named regions of `arena`'s map: the running arena's, or else the
/// map its `arena.conf` names, read from disk.
pub fn arena_regions(zone: &Zone, arena: &str) -> Regions {
    if let Some(id) = zone.arenas.find(arena)
        && let Some(m) = mapdata::arena_map(zone, id)
    {
        return regions_of(m);
    }
    let src = zone.cfg.source();
    let map = ConfigFile::load(src, Some(arena), "arena.conf")
        .and_then(|c| c.get("General", "Map").map(str::to_owned))
        .filter(|m| m.ends_with(".lvl") && search::is_valid_path(m))
        .and_then(|m| src.find(search::LVL_SEARCH_PATH, &[('b', arena), ('m', &m)]))
        .and_then(|p| src.read(Path::new(&p)));
    regions_of(&ArenaMap::from_bytes(map.as_deref().unwrap_or_default()))
}

/// The settings problems for `requested` (every key the request names,
/// across targets) and for each arena's values, in the spec's order.
pub fn check_settings(
    manifest: Option<&Manifest>,
    requested: &BTreeSet<String>,
    arenas: &BTreeMap<String, (BTreeMap<String, String>, BTreeSet<String>)>,
) -> Vec<SettingProblem> {
    let declared: BTreeSet<String> = manifest
        .map(|m| {
            m.settings
                .iter()
                .map(|s| s.key.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let mut out: Vec<SettingProblem> = requested
        .iter()
        .filter(|k| !declared.contains(&k.to_ascii_lowercase()))
        .map(|k| SettingProblem {
            arena: None,
            key: k.clone(),
            problem: "unknown",
        })
        .collect();
    let Some(m) = manifest else {
        return out;
    };
    for (arena, (values, regions)) in arenas {
        let mut unbound = BTreeSet::new();
        let mut trial = m.clone();
        let invalid: BTreeSet<String> = loop {
            match settings::read(&trial, values, regions) {
                Ok(r) => {
                    break r
                        .warnings
                        .into_iter()
                        .filter(|(_, p)| *p == "invalid")
                        .map(|(k, _)| k)
                        .collect();
                }
                Err(SettingsError::Unbound(k)) => {
                    trial.settings.retain(|s| s.key != k);
                    unbound.insert(k);
                }
                Err(SettingsError::BadManifest(_)) => break BTreeSet::new(),
            }
        };
        let given = |k: &str| values.keys().any(|v| v.eq_ignore_ascii_case(k));
        for s in &m.settings {
            let problem = if unbound.contains(&s.key) {
                // a value that is there but names no region is invalid;
                // unbound is a map-bound setting left with no valid value
                if given(&s.key) { "invalid" } else { "unbound" }
            } else if invalid.contains(&s.key) {
                "invalid"
            } else {
                continue;
            };
            out.push(SettingProblem {
                arena: Some(arena.clone()),
                key: s.key.clone(),
                problem,
            });
        }
    }
    out
}

/// Compiles and runs the module's main chunk in a host that has the
/// arena's name, map regions and settings, delivers no events and sends
/// nothing (the effects are dropped). Returns the failure's message. The
/// main chunk runs under the zone's own load limits
/// ([`zone_limits`](crate::lua::engine::zone_limits)), so a module the
/// zone would load is not refused here on a slower backstop
/// (oss-server#600).
pub fn throwaway(
    module: &ModuleHalf,
    arena: &str,
    values: &BTreeMap<String, String>,
    regions: Regions,
) -> Result<(), String> {
    let mut shared = Shared::default();
    shared.arena = arena.to_string();
    shared.config = values.clone();
    shared.regions = Rc::new(regions);
    let (mut engine, step) = Engine::load_with(
        &module.main,
        module.scripts.clone(),
        Rc::new(RefCell::new(shared)),
        crate::lua::engine::zone_limits(),
        0,
        Some(Ok(module.manifest.clone())),
    );
    let _ = engine.unload(0);
    step.result
        .map(|_| ())
        .map_err(|f| bundle_paths(&f.message))
}

/// A Lua message with the host's chunk names (`main`, `scripts/...`)
/// spelled as the bundle's paths, so it names the file to fix.
fn bundle_paths(message: &str) -> String {
    let mut out = String::with_capacity(message.len() + 16);
    let mut rest = message;
    while let Some(i) = rest.find(['m', 's']) {
        let (head, tail) = rest.split_at(i);
        out.push_str(head);
        let starts_word = out
            .chars()
            .last()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '/' && c != '.');
        let chunk = if tail.starts_with("main:") {
            Some(("main", "server/main.lua"))
        } else if tail.starts_with("scripts/") {
            Some(("scripts/", "server/scripts/"))
        } else {
            None
        };
        match chunk {
            Some((from, to)) if starts_word => {
                out.push_str(to);
                rest = &tail[from.len()..];
            }
            _ => {
                out.push_str(&tail[..1]);
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn messages_name_the_bundle_files() {
        let f = super::bundle_paths;
        assert_eq!(
            f("syntax error: main:4: Expected ')'"),
            "syntax error: server/main.lua:4: Expected ')'"
        );
        assert_eq!(
            f("scripts/util.lua:2: boom"),
            "server/scripts/util.lua:2: boom"
        );
        assert_eq!(f("domain: mainly fine"), "domain: mainly fine");
    }

    /// Puts back the held call backstop when the test ends, passed or not.
    struct Release(Option<std::time::Duration>);

    impl Drop for Release {
        fn drop(&mut self) {
            crate::lua::engine::hold_calls_to(self.0);
        }
    }

    /// oss-server#600: the throwaway load is held to the zone's load
    /// backstop, not the call's. With calls held to no time at all, a main
    /// chunk past the sandbox's first wall-clock check only loads under the
    /// zone's limits, however fast the machine is.
    #[test]
    fn the_throwaway_load_has_the_zone_load_backstop() {
        use std::collections::BTreeMap;

        let manifest = crate::lua::settings::parse_manifest_any_api(
            "id = \"heavy\"\nname = \"Heavy\"\nversion = \"1.0.0\"\napi = \"0.4.0\"\n",
        )
        .expect("manifest");
        let module = super::ModuleHalf {
            manifest,
            main: b"local s = 0 for i = 1, 5000 do s = s + i end".to_vec(),
            scripts: BTreeMap::new(),
            manifest_bytes: Vec::new(),
            npc: crate::lua::settings::NpcFields::default(),
        };
        let _release = Release(crate::lua::engine::hold_calls_to(Some(
            std::time::Duration::ZERO,
        )));
        let out = super::throwaway(&module, "duel", &BTreeMap::new(), BTreeMap::new());
        assert_eq!(out, Ok(()));
    }
}
