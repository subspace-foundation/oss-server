//! `zonelink`: links the zone to a creator site (spec `zone-link` 0.2.1).
//!
//! The zone dials out to `[ZoneLink] Site` over a WebSocket and answers the
//! site's requests for players who bound themselves in game with `?link
//! <code>`. Every request is checked against the zone's own groups
//! (`zonelink_zone` globally, `zonelink_arena` in an arena) and the scopes in
//! `[ZoneLink] Scopes`. Scope `read` answers read-only operations: the zone's
//! arenas, an arena's settings, its map and its level files. Scope `features`
//! lets a player with `zonelink_features` in their global group list,
//! check, install, configure, update and remove feature bundles, and read a
//! feature's log ([`features`], [`serve`]); bundles are fetched only from
//! `[Features] Sources`. Scope `arenas` lets players ask for arenas of their
//! own and staff decide on them ([`arenas`], the `arenaown` module).
//!
//! `global.conf`:
//!
//! ```text
//! [ZoneLink]
//! Site = wss://site.example/link/v1   ; required
//! Scopes = read, features, arenas     ; default: read
//! ChatTokens = 0                      ; 1: chat logins with a site's chat token (chat_token)
//!
//! [Features]
//! Sources = https://subspacefoundation.com   ; default; comma-separated origins
//! OwnerMay = none                     ; or listed: owners may use the features on OwnerList in their arena
//! OwnerList =                         ; feature ids, comma-separated
//! Claim = 7KQ2-M9XD                   ; optional, links without a sysop in game
//! StateFile = data/zonelink.json      ; default
//! ```
//!
//! Commands: `?link` (status), `?link <code>` (link the zone, with
//! `zonelink_link`, or bind yourself), `?unlink` (forget the link) and
//! `?unlink <name>` (remove that player's bindings), both with
//! `zonelink_link`.

pub mod arenas;
pub mod botops;
pub mod chat_token;
pub mod conn;
pub mod controls;
pub mod features;
pub mod fetch;
pub mod graphics;
pub mod live;
pub mod ops;
pub mod proto;
pub mod rights;
pub mod scripts;
pub mod serve;
pub mod store;
pub mod timers;
pub mod writes;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use crate::commands::Invocation;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::runtime::ZoneHandle;
use crate::zone::{Zone, ZoneStarted, ZoneStopping};

use self::store::{StateFile, Stored};

/// The link's settings from `[ZoneLink]`.
#[derive(Debug, Clone)]
pub struct LinkConfig {
    /// The site's WebSocket URL.
    pub site: String,
    /// Scopes the zone allows.
    pub scopes: Vec<String>,
    /// A claim code from configuration, in normal form.
    pub claim: Option<String>,
    /// Where the zone id, secret and bindings are kept.
    pub state: StateFile,
}

/// How the link stands, for `?link`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Not linked, waiting for a code.
    Unlinked,
    /// Dialling the site.
    Connecting,
    /// Connected and answering requests.
    Ready,
    /// Waiting before dialling again; the last problem.
    Retrying(String),
    /// The site revoked the link.
    Revoked,
}

/// State shared by the game thread and the connection.
#[derive(Debug)]
pub struct Shared {
    /// The lasting state, when linked.
    pub stored: Option<Stored>,
    /// How the link stands.
    pub status: Status,
    /// Whether an op that changes features is in progress.
    pub changing: Arc<std::sync::atomic::AtomicBool>,
}

/// What the game thread asks the connection to do.
#[derive(Debug)]
pub enum Ctl {
    /// Link with this code; `who` typed it (`None`: from configuration).
    Claim {
        /// The code, in normal form.
        code: String,
        /// The player who typed it, with their name.
        who: Option<(PlayerId, String)>,
    },
    /// Bind this player with this code.
    Bind {
        /// The code, in normal form.
        code: String,
        /// The player and their name.
        who: (PlayerId, String),
    },
    /// Tell the site these bindings are gone.
    Unbind(Vec<String>),
    /// Unlink the zone.
    Unlink,
    /// Stop.
    Shutdown,
}

/// The module's resource.
pub struct ZoneLink {
    /// Settings.
    pub cfg: LinkConfig,
    /// Shared state.
    pub shared: Arc<Mutex<Shared>>,
    tx: mpsc::UnboundedSender<Ctl>,
    rx: Mutex<Option<mpsc::UnboundedReceiver<Ctl>>>,
}

impl ZoneLink {
    /// Sends a request to the connection.
    pub fn send(&self, c: Ctl) {
        let _ = self.tx.send(c);
    }
}

/// `[ZoneLink] PlayUrl` as the zone reads it (zone-link 0.7.0): `None` when
/// unset or empty, or why it is left out.
pub fn play_url(v: Option<&str>) -> Result<Option<String>, String> {
    match v.map(str::trim) {
        None | Some("") => Ok(None),
        Some(u) if proto::is_play_url(u) => Ok(Some(u.to_owned())),
        Some(_) => Err(
            "[ZoneLink] PlayUrl is not a valid play URL (https://host[:port][/path][?query], printable ASCII, no space, no #, at most 512 bytes): left out of zone_info".into(),
        ),
    }
}

fn config(zone: &Zone) -> Result<LinkConfig, String> {
    let g = zone.cfg.global();
    let site = g
        .get("ZoneLink", "Site")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("[ZoneLink] Site is not set")?
        .to_owned();
    conn::check_url(&site)?;
    let scopes = g
        .get("ZoneLink", "Scopes")
        .unwrap_or(ops::SCOPE_READ)
        .split([',', ' '])
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| s == ops::SCOPE_READ || s == features::SCOPE || s == arenas::SCOPE)
        .collect();
    let (_, bad) = features::sources(g.get("Features", "Sources"));
    for e in bad {
        tracing::warn!(target: "zonelink", entry = %e, "[Features] Sources: not an https origin (https://host[:port], a DNS name); ignored");
    }
    if let (_, Some(w)) = arenas::owner_may(g.get("Features", "OwnerMay")) {
        tracing::warn!(target: "zonelink", "{w}");
    }
    for w in arenas::owner_list(g.get("Features", "OwnerList")).1 {
        tracing::warn!(target: "zonelink", "{w}");
    }
    if let Err(w) = play_url(g.get("ZoneLink", "PlayUrl")) {
        tracing::warn!(target: "zonelink", "{w}");
    }
    let claim = match g.get("ZoneLink", "Claim").map(str::trim) {
        None | Some("") => None,
        Some(c) => Some(proto::normalize_code(c).ok_or("[ZoneLink] Claim is not a link code")?),
    };
    let file = g
        .get("ZoneLink", "StateFile")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("data/zonelink.json");
    if !crate::config::search::is_valid_path(file) {
        return Err("[ZoneLink] StateFile must be a path inside the zone".into());
    }
    let state = StateFile(zone.dir.as_ref().map(|d| d.root().join(file)));
    Ok(LinkConfig {
        site,
        scopes,
        claim,
        state,
    })
}

fn tell(zone: &mut Zone, p: PlayerId, text: &str) {
    if let Some(chat) = zone.iface::<dyn crate::modules::chat::Chat>() {
        chat.send_message(zone, p, text);
    }
}

/// Tells `who` something from another thread, if they are still on.
pub(crate) fn tell_later(handle: &ZoneHandle, who: (PlayerId, String), text: String) {
    handle.run(move |z| {
        if z.players.get(who.0).is_some_and(|p| p.name == who.1) {
            tell(z, who.0, &text);
        }
    });
}

fn has_cap(zone: &mut Zone, p: PlayerId, cap: &str) -> bool {
    zone.iface::<dyn crate::modules::capman::Capabilities>()
        .is_some_and(|cm| cm.has_capability(zone, p, cap))
}

fn c_link(zone: &mut Zone, inv: &Invocation<'_>) {
    let Some(link) = zone
        .res
        .get::<ZoneLink>()
        .map(|l| (l.shared.clone(), l.tx.clone()))
    else {
        return;
    };
    let (shared, tx) = link;
    let p = inv.sender;
    let arg = inv.params.trim();
    let (linked, status, bound) = {
        let s = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            s.stored.as_ref().map(|st| st.zone_id.clone()),
            s.status.clone(),
            s.stored.as_ref().map_or(0, |st| st.bindings.len()),
        )
    };
    if arg.is_empty() {
        // the zone id, the bound count and the last error are for operators
        let details = has_cap(zone, p, ops::CAP_LINK);
        let state = match &status {
            Status::Unlinked => "not linked".to_owned(),
            Status::Connecting => "connecting".to_owned(),
            Status::Ready => "connected".to_owned(),
            Status::Retrying(why) if details => format!("reconnecting ({why})"),
            Status::Retrying(_) => "reconnecting".to_owned(),
            Status::Revoked => "revoked by the site".to_owned(),
        };
        let text = match linked {
            Some(id) if details => {
                format!("Zone link: zone {id}, {state}, {bound} player(s) bound.")
            }
            Some(_) => format!(
                "Zone link: {state}. Get a code on the site, then type ?link <code> to link yourself."
            ),
            None => format!("Zone link: {state}. Get a code on the site, then type ?link <code>."),
        };
        tell(zone, p, &text);
        return;
    }
    let Some(player) = zone.players.get(p) else {
        return;
    };
    if !player.authenticated {
        tell(zone, p, "Log in with a verified password first.");
        return;
    }
    let name = player.name.clone();
    let Some(code) = proto::normalize_code(arg) else {
        tell(
            zone,
            p,
            "That isn't a link code (8 letters and digits, like 7KQ2-M9XD).",
        );
        return;
    };
    if linked.is_none() {
        if !has_cap(zone, p, ops::CAP_LINK) {
            tell(
                zone,
                p,
                "This zone isn't linked yet; only its operators can link it.",
            );
            return;
        }
        let _ = tx.send(Ctl::Claim {
            code,
            who: Some((p, name)),
        });
        tell(zone, p, "Linking the zone...");
    } else {
        let _ = tx.send(Ctl::Bind {
            code,
            who: (p, name),
        });
        tell(zone, p, "Checking your code with the site...");
    }
}

fn c_unlink(zone: &mut Zone, inv: &Invocation<'_>) {
    let p = inv.sender;
    if !has_cap(zone, p, ops::CAP_LINK) {
        tell(zone, p, "Only the zone's operators can unlink it.");
        return;
    }
    let Some((shared, tx, state)) = zone
        .res
        .get::<ZoneLink>()
        .map(|l| (l.shared.clone(), l.tx.clone(), l.cfg.state.clone()))
    else {
        return;
    };
    let arg = inv.params.trim();
    let mut s = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(stored) = s.stored.as_mut() else {
        drop(s);
        tell(zone, p, "The zone isn't linked.");
        return;
    };
    if arg.is_empty() {
        let _ = tx.send(Ctl::Unlink);
        drop(s);
        tracing::info!(target: "zonelink", by = %zone.players.get(p).map(|x| x.name.as_str()).unwrap_or(""), "unlink requested");
        tell(zone, p, "Unlinking the zone.");
        return;
    }
    let gone: Vec<String> = stored
        .bindings
        .iter()
        .filter(|(_, n)| n.eq_ignore_ascii_case(arg))
        .map(|(id, _)| id.clone())
        .collect();
    for id in &gone {
        stored.bindings.remove(id);
    }
    let saved = state.save(stored);
    drop(s);
    if gone.is_empty() {
        tell(zone, p, "Nobody by that name is bound.");
        return;
    }
    if let Err(e) = saved {
        tracing::error!(target: "zonelink", "can't save the link's state: {e}");
    }
    tracing::info!(target: "zonelink", name = arg, count = gone.len(), "bindings removed");
    let _ = tx.send(Ctl::Unbind(gone));
    tell(zone, p, "Removed.");
}

/// The `zonelink` module.
pub struct ZoneLinkModule;

impl Module for ZoneLinkModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        let cfg = config(zone).map_err(|reason| ModuleError::Failed {
            module: "zonelink".into(),
            reason,
        })?;
        let mut stored = cfg.state.load();
        if stored.as_ref().is_some_and(|s| s.site != cfg.site) {
            tracing::warn!(target: "zonelink", "the zone was linked to another site; it is not linked to this one");
            stored = None;
        }
        let status = if stored.is_some() {
            Status::Connecting
        } else {
            Status::Unlinked
        };
        let (tx, rx) = mpsc::unbounded_channel();
        if stored.is_none()
            && let Some(code) = cfg.claim.clone()
        {
            let _ = tx.send(Ctl::Claim { code, who: None });
        }
        zone.res.insert(ZoneLink {
            cfg,
            shared: Arc::new(Mutex::new(Shared {
                stored,
                status,
                changing: Default::default(),
            })),
            tx,
            rx: Mutex::new(Some(rx)),
        });
        zone.res
            .insert(chat_token::ChatTokens::new(chat_token::now_secs()));
        zone.on::<ZoneStarted>(me, Scope::Global, |z, _| start(z));
        zone.on::<ZoneStopping>(me, Scope::Global, |z, _| {
            if let Some(l) = z.res.get::<ZoneLink>() {
                l.send(Ctl::Shutdown);
            }
        });
        zone.add_command(
            me,
            "link",
            None,
            Some(
                "Targets: none\nArgs: [code]\n\
                 Links this zone to its creator site, or links you in it, with a code from the site.\n\
                 With no code, shows how the link stands.\n",
            ),
            c_link,
        );
        zone.add_command(
            me,
            "unlink",
            None,
            Some(
                "Targets: none\nArgs: [name]\n\
                 Unlinks this zone from its creator site, or removes a player's links.\n",
            ),
            c_unlink,
        );
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        if let Some(l) = zone.res.remove::<ZoneLink>() {
            l.send(Ctl::Shutdown);
        }
        zone.res.remove::<chat_token::ChatTokens>();
    }
}

/// The warning for a link whose `Scopes` has `features` in a zone that
/// doesn't load the `features` module, whose store every feature op needs.
fn features_warning(scopes: &[String], loaded: bool) -> Option<&'static str> {
    (!loaded && scopes.iter().any(|s| s == features::SCOPE)).then_some(
        "[ZoneLink] Scopes has features, but the features module is not loaded: every feature install will fail. List features before lua in modules.conf.",
    )
}

/// Starts the connection's thread once the zone runs (the game loop's handle
/// exists only then).
fn start(zone: &mut Zone) {
    if let Some(l) = zone.res.get::<ZoneLink>() {
        let loaded = zone.res.get::<crate::modules::features::Store>().is_some();
        if let Some(w) = features_warning(&l.cfg.scopes, loaded) {
            tracing::warn!(target: "zonelink", "{w}");
        }
    }
    let Some(handle) = zone.res.get::<ZoneHandle>().cloned() else {
        tracing::warn!(target: "zonelink", "no zone handle; the link stays off");
        return;
    };
    let Some(link) = zone.res.get::<ZoneLink>() else {
        return;
    };
    let Some(rx) = link
        .rx
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    else {
        return;
    };
    let cfg = link.cfg.clone();
    let shared = link.shared.clone();
    let spawned = std::thread::Builder::new()
        .name("zonelink".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    tracing::error!(target: "zonelink", "can't start: {e}");
                    return;
                }
            };
            rt.block_on(conn::run(cfg, shared, handle, rx));
        });
    if let Err(e) = spawned {
        tracing::error!(target: "zonelink", "can't start its thread: {e}");
    }
}

/// Binding id → name, copied for one request.
pub(crate) fn bindings(shared: &Mutex<Shared>) -> BTreeMap<String, String> {
    shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .stored
        .as_ref()
        .map(|s| s.bindings.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_when_features_is_a_scope_but_the_module_is_not_loaded() {
        let scopes = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let w = features_warning(&scopes(&["read", "features"]), false).expect("warns");
        assert!(w.contains("features before lua"), "{w}");
        assert_eq!(features_warning(&scopes(&["read", "features"]), true), None);
        assert_eq!(features_warning(&scopes(&["read", "arenas"]), false), None);
    }
}
