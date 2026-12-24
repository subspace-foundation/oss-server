//! Pack titles and storage-only banner grants.
use super::{
    banners,
    chat::message,
    core::{Action, PlayerAction},
    grants::{self, Kind},
    packrewards,
};
use crate::commands::Invocation;
use crate::lua::hud;
use crate::module::{Module, ModuleError};
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

pub const KIND: &str = "title";
pub const BANNER: &str = "banner";

struct Selected(u32);

/// The title selected for this session, if any.
pub fn selected(zone: &Zone, p: PlayerId) -> Option<u32> {
    Some(zone.players.get(p)?.ext.get::<Selected>()?.0)
}

fn display(zone: &mut Zone, p: PlayerId, id: Option<u32>) {
    let text = id.and_then(|i| packrewards::describe(zone, KIND, i));
    let Some(player) = zone.players.get_mut(p) else {
        return;
    };
    if let Some(i) = id {
        player.ext.insert(Selected(i));
    } else {
        player.ext.remove::<Selected>();
    }
    if let Some(a) = player.arena {
        let _ = hud::title(zone, a, p, text.as_deref().map(str::as_bytes));
    }
}

pub(super) fn refresh(zone: &mut Zone) {
    for p in zone.players.ids() {
        if let Some(id) = selected(zone, p)
            && packrewards::describe(zone, KIND, id).is_none()
        {
            display(zone, p, None)
        }
    }
}

/// Installed titles held by this player.
pub fn owned(zone: &Zone, p: PlayerId) -> Vec<(u32, String)> {
    grants::held(zone, p, KIND)
        .into_iter()
        .filter_map(|i| Some((i, packrewards::describe(zone, KIND, i)?)))
        .collect()
}

fn list(zone: &mut Zone, inv: &Invocation<'_>) {
    let names: Vec<_> = owned(zone, inv.sender)
        .into_iter()
        .map(|(id, name)| format!("{name} ({id})"))
        .collect();
    if names.is_empty() {
        message(zone, inv.sender, "You have no titles.")
    } else {
        message(zone, inv.sender, &names.join(", "))
    }
}

fn clear(zone: &mut Zone, inv: &Invocation<'_>) {
    display(zone, inv.sender, None);
    message(zone, inv.sender, "Title cleared.");
}

fn choose(zone: &mut Zone, inv: &Invocation<'_>) {
    let p = inv.sender;
    let text = inv.params.trim();
    if text.is_empty() {
        list(zone, inv);
        return;
    }
    let held = grants::held(zone, p, KIND);
    let id = held
        .iter()
        .copied()
        .find(|&id| {
            packrewards::describe(zone, KIND, id)
                .is_some_and(|name| name.eq_ignore_ascii_case(text))
        })
        .or_else(|| packrewards::find(zone, KIND, text).filter(|i| held.contains(i)));
    let Some(id) = id else {
        if text.eq_ignore_ascii_case("off") {
            clear(zone, inv);
        } else {
            message(zone, p, "No such title. ?titles lists yours.");
        }
        return;
    };
    display(zone, p, Some(id));
    message(zone, p, "Title selected.");
}

pub struct TitlesModule;
impl Module for TitlesModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        for kind in [KIND, BANNER] {
            let k = Kind {
                owner: me,
                find: if kind == KIND {
                    |z, s| packrewards::find(z, KIND, s)
                } else {
                    // as the banners module's own, so the kind is one
                    // whichever loads last
                    banners::kind_find
                },
                describe: if kind == KIND {
                    |z, i| packrewards::describe(z, KIND, i)
                } else {
                    banners::kind_describe
                },
                list: if kind == KIND {
                    |z| packrewards::list(z, KIND)
                } else {
                    banners::kind_list
                },
                changed: if kind == KIND {
                    |z, p, i, given| {
                        if !given && selected(z, p) == Some(i) {
                            display(z, p, None)
                        }
                    }
                } else {
                    banners::kind_changed
                },
            };
            grants::register_kind(zone, kind, k).map_err(|_| ModuleError::Failed {
                module: "titles".into(),
                reason: "load grants first".into(),
            })?;
        }
        zone.on::<PlayerAction>(me, Scope::Global, |z, e| {
            if let Some(id) = selected(z, e.player) {
                match e.action {
                    Action::EnterArena => display(z, e.player, Some(id)),
                    Action::LeaveArena => {
                        if let Some(a) = e.arena {
                            let _ = hud::title(z, a, e.player, None);
                        }
                    }
                    Action::Disconnect => display(z, e.player, None),
                    _ => {}
                }
            }
        });
        zone.add_command(me, "titles", None, Some("Lists your titles."), list);
        zone.add_command(me, "title", None, Some("Args: <name or id | off>. Use ?cleartitle to clear even if you own a title named off."), choose);
        zone.add_command(
            me,
            "cleartitle",
            None,
            Some("Clears your displayed title."),
            clear,
        );
        Ok(())
    }
    fn unload(&self, zone: &mut Zone, me: Owner) {
        for p in zone.players.ids() {
            if selected(zone, p).is_some() {
                display(zone, p, None)
            }
        }
        grants::unregister_kinds(zone, me);
    }
}
