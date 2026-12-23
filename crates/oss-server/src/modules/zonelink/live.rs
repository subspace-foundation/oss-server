//! [`ZoneView`] over the running zone: runs on the game thread.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use super::ops::{ArenaSummary, FileData, MapFile, ZoneView};
use crate::config::ConfigFile;
use crate::config::search::{LVL_SEARCH_PATH, LVZ_SEARCH_PATH, is_valid_path};
use crate::modules::capman::Capabilities;
use crate::zone::Zone;

/// The running zone, with the link's bindings.
pub struct LiveZone<'a> {
    /// The zone.
    pub zone: &'a mut Zone,
    /// Binding id → player name.
    pub bindings: &'a BTreeMap<String, String>,
}

/// Where an arena's files are: its base name and configuration.
struct ArenaFiles {
    basename: String,
    cfg: Arc<ConfigFile>,
}

fn file_name(p: &std::path::Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl LiveZone<'_> {
    fn live(&self, name: &str) -> Option<crate::arena::ArenaId> {
        self.zone
            .arenas
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(name))
            .map(|a| a.id)
    }

    /// An arena with its own configuration folder (not a template folder).
    fn has_folder(&self, name: &str) -> bool {
        is_valid_path(name)
            && !name.starts_with('(')
            && self
                .zone
                .cfg
                .source()
                .find("arenas/%b/arena.conf", &[('b', name)])
                .is_some()
    }

    fn folders(&self) -> Vec<String> {
        let Some(dir) = &self.zone.dir else {
            return Vec::new();
        };
        let Ok(rd) = std::fs::read_dir(dir.root().join("arenas")) else {
            return Vec::new();
        };
        rd.filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| (1..=15).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_alphanumeric()))
            .map(|n| n.to_ascii_lowercase())
            .filter(|n| self.has_folder(n))
            .collect()
    }

    fn files(&mut self, name: &str) -> Option<ArenaFiles> {
        if let Some(id) = self.live(name) {
            let a = self.zone.arenas.get(id)?;
            return Some(ArenaFiles {
                basename: a.basename.clone(),
                cfg: a.cfg.clone(),
            });
        }
        if !self.has_folder(name) {
            return None;
        }
        let cfg = self.zone.cfg.open_arena(name).ok()?;
        Some(ArenaFiles {
            basename: name.to_owned(),
            cfg,
        })
    }

    /// `mapnewsdl::map_path` for an arena that may not be running.
    fn find(&self, f: &ArenaFiles, name: Option<&str>) -> Option<PathBuf> {
        let name = name
            .map(str::to_owned)
            .or_else(|| f.cfg.get("General", "Map").map(str::to_owned));
        let is_lvl = name.as_deref().is_some_and(|n| n.ends_with(".lvl"));
        let mut repls = vec![('b', f.basename.as_str())];
        if let Some(n) = name.as_deref() {
            if !is_valid_path(n) {
                return None;
            }
            repls.push(('m', n));
        }
        let path = if is_lvl {
            LVL_SEARCH_PATH
        } else {
            LVZ_SEARCH_PATH
        };
        self.zone.cfg.source().find(path, &repls)
    }

    fn size(&self, p: &std::path::Path) -> Option<u64> {
        std::fs::metadata(p)
            .map(|m| m.len())
            .ok()
            .or_else(|| self.zone.cfg.source().read(p).map(|d| d.len() as u64))
    }

    fn read_map(&mut self, name: &str, max: u64) -> MapFile {
        let Some(f) = self.files(name) else {
            return MapFile::None;
        };
        let Some(p) = self.find(&f, None) else {
            return MapFile::None;
        };
        if self.size(&p).is_none_or(|s| s > max) {
            return if self.size(&p).is_some() {
                MapFile::TooLarge
            } else {
                MapFile::None
            };
        }
        match self.zone.cfg.source().read(&p) {
            Some(data) => MapFile::File(FileData {
                name: file_name(&p),
                data,
            }),
            None => MapFile::None,
        }
    }
}

/// The live zone's groups by name, for `my_rights`.
struct LiveRights<'a> {
    zone: &'a mut Zone,
}

impl super::rights::Rights for LiveRights<'_> {
    fn zone_group(&mut self, player: &str) -> String {
        crate::modules::capman::zone_group_of(self.zone, player)
    }
    fn staff_group(&mut self, player: &str, arena: &str) -> Option<String> {
        let base = crate::arena::basename(arena);
        crate::modules::capman::staff_group_of(self.zone, player, &base)
    }
    fn staff_arenas(&mut self, player: &str) -> Vec<String> {
        crate::modules::capman::staff_arenas_of(self.zone, player)
    }
    fn group_has(&mut self, group: &str, cap: &str) -> bool {
        crate::modules::capman::group_has_cap(self.zone, group, cap)
    }
    fn level(&mut self, group: &str) -> super::rights::Level {
        crate::modules::capman::level_of(self.zone, group)
    }
}

impl ZoneView for LiveZone<'_> {
    fn rights(&mut self, player: &str) -> serde_json::Value {
        let book = crate::modules::arenaown::book(self.zone)
            .cloned()
            .unwrap_or_default();
        super::rights::rights(&mut LiveRights { zone: self.zone }, &book, player)
    }

    fn serves_bots(&mut self) -> bool {
        crate::modules::bots::serves_link(self.zone)
    }

    fn play_url(&mut self) -> Option<String> {
        super::play_url(self.zone.cfg.global().get("ZoneLink", "PlayUrl")).ok()?
    }

    fn zone_name(&mut self) -> String {
        self.zone
            .cfg
            .global()
            .get("Directory", "Name")
            .unwrap_or_default()
            .to_owned()
    }

    fn players(&mut self) -> usize {
        // people only: fake players (bots, NPCs) are no population
        self.zone
            .players
            .iter()
            .filter(|p| p.kind != crate::player::ClientKind::Fake)
            .count()
    }

    fn binding(&mut self, id: &str) -> Option<String> {
        self.bindings.get(id).cloned()
    }

    fn arenas(&mut self) -> Vec<ArenaSummary> {
        let mut names: BTreeMap<String, (bool, usize)> = BTreeMap::new();
        for n in self.folders() {
            names.insert(n, (false, 0));
        }
        let live: Vec<(String, crate::arena::ArenaId)> = self
            .zone
            .arenas
            .iter()
            .filter(|a| (1..=15).contains(&a.name.len()))
            .filter(|a| super::arenas::arena_name(&a.name).is_some())
            .map(|a| (a.name.to_ascii_lowercase(), a.id))
            .collect();
        for (n, id) in live {
            let people = self
                .zone
                .players
                .in_arena(id)
                .filter(|p| p.kind != crate::player::ClientKind::Fake)
                .count();
            names.insert(n, (true, people));
        }
        names
            .into_iter()
            .map(|(name, (live, players))| {
                let map = match self.read_map(&name, super::ops::MAX_MAP) {
                    MapFile::File(f) => Some(f),
                    _ => None,
                };
                ArenaSummary {
                    name,
                    live,
                    players,
                    map,
                }
            })
            .collect()
    }

    fn arena_exists(&mut self, arena: &str) -> bool {
        self.live(arena).is_some() || self.has_folder(arena)
    }

    fn has_cap(&mut self, player: &str, arena: Option<&str>, cap: &str) -> bool {
        let Some(cm) = self.zone.iface::<dyn Capabilities>() else {
            // without a capability manager nothing is granted over the link
            return false;
        };
        // zone-link 0.28.0: the zonelink_* capabilities but
        // zonelink_arena count only in the zone-wide group
        match arena {
            None => cm.has_capability_by_name(self.zone, player, cap),
            Some(_) if super::rights::ZONE_ONLY.contains(&cap) => {
                cm.has_capability_by_name(self.zone, player, cap)
            }
            Some(a) => {
                // zone-link 0.28.1: the staff list's entry for the arena's
                // base name (`duel` for `duel2`, `(public)` for `0`),
                // whether or not it runs or has a folder of its own; the
                // record's group only in its own arena, not in numbered
                // copies of it
                let base = crate::arena::basename(a);
                cm.has_link_capability(self.zone, player, &base, a, cap)
            }
        }
    }

    fn settings(&mut self, arena: &str) -> Vec<(String, String, String)> {
        let Some(f) = self.files(arena) else {
            return Vec::new();
        };
        f.cfg
            .iter()
            .filter_map(|(k, v)| {
                let (s, k) = k.split_once(':')?;
                Some((s.to_owned(), k.to_owned(), v.to_owned()))
            })
            .collect()
    }

    fn map(&mut self, arena: &str, max: u64) -> MapFile {
        self.read_map(arena, max)
    }

    fn facts(&mut self) -> Option<crate::modules::features::ops::Facts> {
        Some(crate::modules::features::ops::facts(self.zone))
    }

    fn arena_policy(&mut self) -> Option<serde_json::Value> {
        self.zone.res.get::<crate::modules::arenaown::ArenaOwn>()?;
        let (policy, _) = crate::modules::arenaown::policy(self.zone);
        let (listed, list) = self.owner_may();
        let mut v = policy.report(listed, &list);
        crate::modules::arenaown::owner_policy(self.zone)
            .0
            .report(&mut v);
        Some(v)
    }

    fn owner_may(&mut self) -> (bool, Vec<String>) {
        let g = self.zone.cfg.global();
        let (listed, _) = super::arenas::owner_may(g.get("Features", "OwnerMay"));
        let (list, _) = super::arenas::owner_list(g.get("Features", "OwnerList"));
        (listed, list)
    }

    fn owns_active(&mut self, player: &str, arena: &str) -> bool {
        crate::modules::arenaown::owns_active(self.zone, player, arena)
    }

    fn helps_active(&mut self, player: &str, arena: &str) -> bool {
        crate::modules::arenaown::helps_active(self.zone, player, arena)
    }

    fn listed_for(&mut self, player: &str, arena: &str) -> bool {
        crate::modules::arenaown::controls::listed_by_name(self.zone, player, arena)
    }

    fn has_record(&mut self, arena: &str) -> bool {
        crate::modules::arenaown::has_standing_record(self.zone, arena)
    }

    fn owns_any_active(&mut self, player: &str) -> bool {
        crate::modules::arenaown::owns_any_active(self.zone, player)
    }

    fn installed(&mut self, id: &str) -> Option<(String, Vec<String>)> {
        let listing = crate::modules::features::ops::list(self.zone).ok()?;
        listing
            .features
            .into_iter()
            .find(|(r, _)| r.id == id)
            .map(|(r, _)| (r.scope, r.arenas))
    }

    fn level_files(&mut self, arena: &str) -> Vec<(String, Option<Vec<u8>>)> {
        let Some(f) = self.files(arena) else {
            return Vec::new();
        };
        let list = f
            .cfg
            .get("General", "LevelFiles")
            .or_else(|| f.cfg.get("Misc", "LevelFiles"))
            .map(str::to_owned)
            .unwrap_or_default();
        list.split([',', ':', ' '])
            .filter(|s| !s.is_empty())
            .take(crate::modules::mapnewsdl::MAX_LVZ_FILES)
            .map(|item| {
                let name = item.strip_prefix('+').unwrap_or(item);
                let shown = std::path::Path::new(name)
                    .file_name()
                    .map_or_else(|| name.to_owned(), |n| n.to_string_lossy().into_owned());
                let data = self
                    .find(&f, Some(name))
                    .filter(|p| self.size(p).is_some_and(|s| s <= super::ops::MAX_MAP * 8))
                    .and_then(|p| self.zone.cfg.source().read(&p));
                (shown, data)
            })
            .collect()
    }
}
