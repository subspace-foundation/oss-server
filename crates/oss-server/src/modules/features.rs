//! The features store (zone-link spec, Feature operations): installs,
//! updates, configures and removes feature bundles, keeping the zone's
//! config, the unpacked bundles and the live module copies in step, with a
//! journal so a crash or a failed start leaves the zone as it was.
//!
//! The store works without the zone link: [`ops`] takes a bundle already
//! fetched, from the link, a test, or the zone itself. In game, `?features`
//! lists what is installed and where it runs, for players whose global
//! group has `zonelink_features`. After a failed rollback the zone is
//! blocked, the feature's module is held stopped, and the journal is kept;
//! `?features unblock` (`features_unblock`) rolls it back again and, if
//! that works, clears the block and starts the module again.
//!
//! - `features/<id>/<version>/` is each feature's source of truth; the live
//!   copy of its module in `<[Lua] Directory>/<module id>/` is derived from
//!   it, and the journal covers that copy too.
//! - Config lines go in one block at the end of each file ([`conf`]), built
//!   afresh from the installed records on every change.
//! - List the module before `lua` in `modules.conf`, so an interrupted op
//!   is rolled back before any Lua module loads.
//!
//! `starting` asks a [`ModuleStatus`] whether the module runs in each
//! target arena: [`HostStatus`], the Lua host's
//! [`module_state`](crate::lua::host::module_state), unless a test put
//! another in. A zone without one refuses, at `starting`, an op that would
//! start a module in a running arena, and rolls it back.

pub mod bundle;
pub mod conf;
pub mod graphics;
pub mod ops;
pub mod sandbox;
pub mod store;

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::arena::ArenaId;
use crate::commands::Invocation;
use crate::module::{Module, ModuleError};
use crate::modules::arenaman::{ArenaAction, ArenaActionKind};
use crate::registry::Owner;
use crate::zone::Zone;

/// Who may use `?features`: the capability, in the player's global group.
pub const CAP_FEATURES: &str = "zonelink_features";
/// The global-group capability `?features unblock` needs, apart from
/// listing: it changes the zone.
pub const CAP_UNBLOCK: &str = "features_unblock";

/// Whether a Lua module runs in an arena, as `?luastatus` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleState {
    pub running: bool,
    pub last_error: Option<String>,
}

/// Tells `starting` and `?features` whether a module runs in an arena.
/// `None`: the arena has no such module (yet).
pub trait ModuleStatus: Send + Sync {
    fn state(&self, zone: &Zone, arena: ArenaId, module: &str) -> Option<ModuleState>;
}

/// The zone's [`ModuleStatus`], as a zone resource.
pub struct StatusSource(pub Arc<dyn ModuleStatus>);

/// The Lua host's module state, as `?luastatus` shows it. It borrows the
/// host's per-zone table, so it is asked from timers and commands, never
/// from inside a Lua dispatch.
pub struct HostStatus;

impl ModuleStatus for HostStatus {
    fn state(&self, zone: &Zone, arena: ArenaId, module: &str) -> Option<ModuleState> {
        crate::lua::host::module_state(zone, arena, module).map(|s| ModuleState {
            running: s.running,
            last_error: s.last_error,
        })
    }
}

/// The zone's native capabilities (name → version), for resolving
/// `[requires] server`. Modules that implement one add it here at load
/// and take it out at unload; the Lua host adds `ledger` 1.
#[derive(Debug, Clone, Default)]
pub struct NativeCapabilities(pub BTreeMap<String, u32>);

/// The Lua server module API the zone reports and checks bundles against,
/// as a zone resource; absent means the Lua host's
/// (`lua::settings::API`). For a test zone that models another server.
#[derive(Debug, Clone, Copy)]
pub struct ServerApi(pub [u32; 3]);

/// A check run on a module before its throwaway load in `checking`, as a
/// zone resource: `Some(error)` fails the load for that arena. For a test
/// zone that models a module failing to load.
pub trait LoadCheck: Send + Sync {
    /// Whether the module of the bundle `sha256` loads in `arena`.
    fn check(&self, zone: &Zone, sha256: &str, arena: &str) -> Option<String>;
}

/// The zone's [`LoadCheck`], if any.
pub struct LoadCheckSource(pub Arc<dyn LoadCheck>);

/// A check run on the config and store files `apply` writes, as a zone
/// resource: an error fails that write as the disk would, and the op rolls
/// back. It is not run on the journal, the unpacked bundle, the archive, the
/// live markers, `write_keys` or the rollback. For a test zone that models a
/// failed write.
pub trait WriteCheck: Send + Sync {
    /// Whether `path` may be written now.
    fn check(&self, path: &std::path::Path) -> std::io::Result<()>;
}

/// The zone's [`WriteCheck`], if any.
pub struct WriteCheckSource(pub Arc<dyn WriteCheck>);

/// The store's own state in the zone.
pub(crate) struct Store {
    owner: Owner,
    /// The op in `starting`, if any: one op applies at a time.
    pending: Option<ops::Pending>,
    /// Modules given ledger access by their installed feature, as the Lua
    /// host was last told.
    granted: std::collections::BTreeSet<String>,
    /// Modules held stopped after a failed rollback.
    held: std::collections::BTreeSet<String>,
    /// Told each stage the op applying now begins (zone-link's `progress`).
    stage: Option<ops::StageHook>,
    /// The lines the zone wrote for each feature itself (zone-link 0.9.0,
    /// `feature_log`): feature id → `(arena, level, text)`, oldest first.
    notes: BTreeMap<String, Vec<(String, &'static str, String)>>,
    /// Arenas created while an op applied: their pack choice keys are
    /// written once it finishes ([`ops::arena_keys`]).
    late: std::collections::BTreeSet<String>,
}

/// Most lines the zone keeps of its own for one feature.
pub const MAX_NOTES: usize = 200;

/// Adds a line the zone writes for feature `id` itself, such as an update's
/// layout fallback, to its `feature_log`.
pub fn note(zone: &mut Zone, id: &str, arena: &str, level: &'static str, text: String) {
    tracing::warn!(target: "features", feature = id, arena, "{text}");
    if let Some(s) = zone.res.get_mut::<Store>() {
        let lines = s.notes.entry(id.to_string()).or_default();
        lines.push((arena.to_string(), level, text));
        let over = lines.len().saturating_sub(MAX_NOTES);
        lines.drain(..over);
    }
}

/// The zone's own lines for feature `id` in `arenas`, oldest first, as
/// `(arena, level, text)`.
pub fn notes(zone: &Zone, id: &str, arenas: &[String]) -> Vec<(String, &'static str, String)> {
    zone.res
        .get::<Store>()
        .and_then(|s| s.notes.get(id))
        .into_iter()
        .flatten()
        .filter(|(a, _, _)| arenas.contains(a))
        .cloned()
        .collect()
}

/// The `features` module.
pub struct FeaturesModule;

impl Module for FeaturesModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.res.insert(Store {
            owner: me,
            pending: None,
            granted: Default::default(),
            held: Default::default(),
            stage: None,
            notes: BTreeMap::new(),
            late: Default::default(),
        });
        if zone.res.get::<StatusSource>().is_none() {
            zone.res.insert(StatusSource(Arc::new(HostStatus)));
        }
        ops::recover(zone);
        // zone-link 0.29.0: the graphics files, at the first start of this
        // version among them
        ops::start_graphics(zone);
        // the host keeps grants in memory only: tell it each one at start
        match store::read_records(&ops::paths(zone)) {
            Ok(records) => ops::sync_grants(zone, &records),
            Err(e) => tracing::error!(target: "features", "can't read the installed features: {e}"),
        }
        let p = ops::paths(zone);
        if store::is_blocked(&p) {
            tracing::error!(target: "features", file = %p.blocked().display(), "the zone is blocked after a failed rollback: repair it, then ?features unblock");
        }
        // an arena created after the feature ops gets its pack choice keys
        zone.on::<ArenaAction>(me, crate::registry::Scope::Global, |z, ev| {
            if ev.action != ArenaActionKind::Create {
                return;
            }
            if let Some(name) = z.arenas.get(ev.arena).map(|a| a.name.clone()) {
                ops::arena_keys(z, &name);
            }
        });
        zone.add_command(
            me,
            "features",
            None,
            Some("Lists the installed features and where they run: ?features; after repairing a failed rollback: ?features unblock"),
            cmd_features,
        );
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        zone.res.remove::<Store>();
        super::mapnewsdl::forget_graphics(zone);
    }
}

/// Whether a feature op could still be rolled back: one is applying (waiting
/// in `starting`), or a journal is on disk (a rollback that has not
/// finished, or a crash that the next start rolls back). A zone without the
/// features module has none.
pub fn may_roll_back(zone: &Zone) -> bool {
    match zone.res.get::<Store>() {
        None => false,
        Some(s) => s.pending.is_some() || ops::paths(zone).journal().exists(),
    }
}

/// The operator's reload (the `CheckModifiedFilesInterval` timer,
/// `POST /api/reload`, `?reloadconf`): re-reads changed config files, then
/// tells `pack_list` clients of packs the zone's list gained, unless a
/// feature op could still roll back, in which case its own success
/// announces them. Returns the number of files re-read.
pub fn operator_reload(zone: &mut Zone) -> usize {
    let n = super::arenaman::reload_config(zone);
    if !may_roll_back(zone) {
        super::extension::announce_catalogue(zone);
    }
    n
}

fn tell(zone: &mut Zone, to: crate::player::PlayerId, text: &str) {
    super::chat::message(zone, to, text);
}

fn cmd_features(zone: &mut Zone, inv: &Invocation<'_>) {
    let Some(name) = zone.players.get(inv.sender).map(|p| p.name.clone()) else {
        return;
    };
    let allowed = zone
        .iface::<dyn super::capman::Capabilities>()
        .is_some_and(|cm| cm.has_capability_by_name(zone, &name, CAP_FEATURES));
    if !allowed {
        tell(
            zone,
            inv.sender,
            "?features needs zonelink_features in your global group.",
        );
        return;
    }
    match inv.params.trim() {
        "unblock" => {
            let may = zone
                .iface::<dyn super::capman::Capabilities>()
                .is_some_and(|cm| cm.has_capability_by_name(zone, &name, CAP_UNBLOCK));
            if !may {
                tell(
                    zone,
                    inv.sender,
                    "?features unblock needs features_unblock in your global group.",
                );
                return;
            }
            let who = ops::Who {
                player: Some(name.clone()),
                ..ops::Who::default()
            };
            let text = match ops::unblock(zone, &who) {
                Ok(t) => {
                    tracing::warn!(target: "features", by = %name, "{t}");
                    t
                }
                Err(e) => {
                    tracing::error!(target: "features", by = %name, "{}", e.message);
                    e.message
                }
            };
            tell(zone, inv.sender, &text);
        }
        "" => {
            let lines = match ops::list(zone) {
                Ok(l) => listing_lines(&l),
                Err(e) => vec![format!(
                    "Could not read the installed features: {}",
                    e.message
                )],
            };
            for l in lines {
                tell(zone, inv.sender, &l);
            }
        }
        _ => tell(zone, inv.sender, "Usage: ?features, or ?features unblock"),
    }
}

/// `?features`' lines.
pub fn listing_lines(l: &ops::Listing) -> Vec<String> {
    let mut out = Vec::new();
    if l.blocked {
        out.push(
            "BLOCKED after a failed rollback: repair the zone, then ?features unblock.".into(),
        );
    }
    if l.features.is_empty() {
        out.push("No features installed.".into());
    }
    for (r, states) in &l.features {
        let place = if r.scope == "zone" {
            "zone-wide".to_string()
        } else {
            r.arenas.join(", ")
        };
        out.push(format!("{} {} ({}): {place}", r.id, r.version, r.name));
        for s in states {
            let mut line = format!("  {}: {}", s.arena, s.state);
            if let Some(e) = &s.error {
                line.push_str(&format!(" ({e})"));
            }
            out.push(line);
        }
    }
    out
}
