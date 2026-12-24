//! `grants` (lua-server-api 0.11.0): `grants.give`, `grants.take` and
//! `grants.has`, a module's way into the zone's grant store, limited to the
//! kinds the zone lists in `[Grants] ScriptKinds`.
//!
//! A module's calls answer from a [`GrantView`]: the kinds the zone lists,
//! their items, and what the arena's players hold of them, as the host read
//! them before the call. The view is shared by every module of the arena for
//! the call, so what one gives the next sees. A change is written to the
//! grant store's table during the call ([`grants::store`] and
//! [`grants::unstore`]), so its answer says whether it was stored, then kept
//! in the view and recorded as an [`Out::GrantGive`] or [`Out::GrantTake`]:
//! when the host applies the call it brings the player's cached grants up
//! to date and tells the kind's module ([`grants::stored`]), as for a grant
//! made any other way.
//!
//! A view without a database (the conformance tests' host) keeps the
//! changes in the view alone.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use oss_sandbox::Host;
use oss_sandbox::mlua::{self, IntoLuaMulti, Lua, MultiValue, Table};

use super::api::{Out, ServerApi, Shared, integer, record, runtime, string};
use super::game::quota;
use crate::modules::grants;
use crate::modules::persist::DbHandle;

/// Longest `reason`, in bytes.
pub const MAX_REASON: usize = 64;

/// One item of a kind, as the zone has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantItem {
    /// Its id in the grant store.
    pub id: u32,
    /// Its name in calls, in full: for a banner `<pack_id>/<key>`.
    pub name: String,
    /// The bare `<key>` of `name` may stand for it where no other item of
    /// the kind that may be named so has that key: a banner pack's banners.
    pub by_key: bool,
}

/// The zone's grant store as a module's `grants` calls see it.
#[derive(Clone, Debug, Default)]
pub struct GrantView {
    /// The kinds `[Grants] ScriptKinds` lists.
    pub script_kinds: BTreeSet<String>,
    /// The items of each listed kind.
    pub items: BTreeMap<String, Vec<GrantItem>>,
    /// What each player holds of the listed kinds, `(kind, id)`, by
    /// [`name_key`](grants::name_key) of their name.
    pub held: BTreeMap<String, BTreeSet<(String, u32)>>,
    /// The database the grant store keeps its table in; `None`: the changes
    /// are kept in the view alone.
    pub db: Option<DbHandle>,
}

impl GrantView {
    /// Item `text` of `kind`: the one item with that full name, or the one
    /// that may be named by its bare key with that key. Case is ignored, as
    /// `?grant` ignores it. A name or key two items have names none.
    pub fn find(&self, kind: &str, text: &str) -> Option<&GrantItem> {
        let items = self.items.get(kind)?;
        if items.iter().any(|i| i.name.eq_ignore_ascii_case(text)) {
            return only(items.iter().filter(|i| i.name.eq_ignore_ascii_case(text)));
        }
        if text.contains('/') {
            return None;
        }
        only(items.iter().filter(|i| {
            i.by_key
                && i.name
                    .rsplit_once('/')
                    .is_some_and(|(_, key)| key.eq_ignore_ascii_case(text))
        }))
    }
}

/// The one item `it` yields, if it yields exactly one.
fn only<'a>(mut it: impl Iterator<Item = &'a GrantItem>) -> Option<&'a GrantItem> {
    let one = it.next()?;
    it.next().is_none().then_some(one)
}

/// Which call.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Call {
    Give,
    Take,
    Has,
}

type Sh = Rc<RefCell<Shared>>;

/// A refused call: `nil` and the code.
fn refused(lua: &Lua, code: &str) -> mlua::Result<MultiValue> {
    (mlua::Value::Nil, code).into_lua_multi(lua)
}

/// Writes a give (`given`) or take to the grant store's table: `Some` with
/// whether it changed anything, `None` if it couldn't be written (logged).
fn write(
    db: &DbHandle,
    module: &str,
    given: bool,
    kind: &str,
    name: &str,
    id: u32,
    reason: Option<&str>,
) -> Option<bool> {
    // a panic elsewhere while holding the lock leaves the connection usable,
    // as persist::with_db treats it
    let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let done = if given {
        let by = format!("lua:{module}");
        grants::store(&db, kind, name, id, &by, reason.unwrap_or(""))
    } else {
        grants::unstore(&db, kind, name, id)
    };
    match done {
        Ok(changed) => Some(changed),
        Err(e) => {
            tracing::warn!(target: "lua", module, kind, id, error = %e, "grant change could not be written");
            None
        }
    }
}

fn run(
    lua: &Lua,
    call: Call,
    sh: &Sh,
    host: &Host,
    version: &Rc<RefCell<super::api::Version>>,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let mut args = args.into_iter();
    let mut next = || args.next().unwrap_or(mlua::Value::Nil);
    let (pid, kind, item, reason) = (next(), next(), next(), next());
    // the arguments first
    let pid = integer(&pid, "the player id")?;
    let kind = String::from_utf8_lossy(&string(&kind, "the kind")?).into_owned();
    let item = String::from_utf8_lossy(&string(&item, "the item")?).into_owned();
    let reason = match (call, reason) {
        (Call::Has, _) | (_, mlua::Value::Nil) => None,
        (_, r) => {
            let b = string(&r, "the reason")?;
            if b.len() > MAX_REASON {
                return Err(runtime(format!("the reason is over {MAX_REASON} bytes")));
            }
            Some(String::from_utf8_lossy(&b).into_owned())
        }
    };
    // then the kind against ScriptKinds, then the quota
    let view = sh.borrow().grants.clone();
    if !view.borrow().script_kinds.contains(&kind) {
        return refused(lua, "not_allowed");
    }
    if call != Call::Has && !quota(sh, host) {
        return refused(lua, "quota");
    }
    // then the rest
    let player = u16::try_from(pid).ok().and_then(|pid| {
        sh.borrow()
            .players
            .iter()
            .find(|p| p.pid == pid)
            .map(|p| (pid, p.name.clone(), p.bot))
    });
    let Some((pid, name, bot)) = player else {
        return refused(lua, "unknown");
    };
    let key = grants::name_key(&name);
    let mut view = view.borrow_mut();
    let Some(found) = view.find(&kind, &item).cloned() else {
        return refused(lua, "unknown");
    };
    let entry = (kind.clone(), found.id);
    let holds = view.held.get(&key).is_some_and(|h| h.contains(&entry));
    let given = match call {
        Call::Has => return (!bot && holds).into_lua_multi(lua),
        Call::Give if bot => return refused(lua, "bot"),
        Call::Give if holds => return false.into_lua_multi(lua),
        Call::Take if !holds => return false.into_lua_multi(lua),
        Call::Give => true,
        Call::Take => false,
    };
    if let Some(db) = &view.db {
        let module = sh.borrow().module.clone();
        match write(
            db,
            &module,
            given,
            &kind,
            &name,
            found.id,
            reason.as_deref(),
        ) {
            None => return refused(lua, "failed"),
            // the table already said so: the view was behind it
            Some(false) => {
                set(&mut view, key, entry, given);
                return false.into_lua_multi(lua);
            }
            Some(true) => {}
        }
    }
    set(&mut view, key, entry, given);
    drop(view);
    let (item, id) = (found.name, found.id);
    let out = if given {
        Out::GrantGive {
            pid,
            kind,
            item,
            id,
            reason,
        }
    } else {
        Out::GrantTake {
            pid,
            kind,
            item,
            id,
            reason,
        }
    };
    record(version, host, out);
    true.into_lua_multi(lua)
}

/// Keeps a give (`given`) or take in the view.
fn set(view: &mut GrantView, key: String, entry: (String, u32), given: bool) {
    let held = view.held.entry(key).or_default();
    if given {
        held.insert(entry);
    } else {
        held.remove(&entry);
    }
}

/// Installs `grants` for every module.
pub(crate) fn install(api: &ServerApi, lua: &Lua, env: &Table, host: &Host) -> mlua::Result<()> {
    let grants = lua.create_table()?;
    for (name, call) in [
        ("give", Call::Give),
        ("take", Call::Take),
        ("has", Call::Has),
    ] {
        let (v, h, s) = (api.version.clone(), host.clone(), api.shared.clone());
        grants.raw_set(
            name,
            lua.create_function(move |lua, args: MultiValue| run(lua, call, &s, &h, &v, args))?,
        )?;
    }
    env.raw_set("grants", grants)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u32, name: &str, by_key: bool) -> GrantItem {
        GrantItem {
            id,
            name: name.to_owned(),
            by_key,
        }
    }

    fn view() -> GrantView {
        let mut v = GrantView::default();
        v.items.insert(
            "banner".into(),
            vec![
                item(1, "example.flags/sun", true),
                item(2, "example.other/sun", true),
                item(3, "example.flags/moon", true),
                item(4, "example.rewards/star", false),
                item(5, "example.rewards/moon", false),
            ],
        );
        v.items.insert(
            "skin".into(),
            vec![
                item(6, "Twin", false),
                item(7, "twin", false),
                item(8, "Solo", false),
            ],
        );
        v
    }

    #[test]
    fn a_full_name_finds_its_item_whatever_the_case() {
        let v = view();
        assert_eq!(v.find("banner", "EXAMPLE.flags/Sun").map(|i| i.id), Some(1));
        assert_eq!(
            v.find("banner", "example.rewards/star").map(|i| i.id),
            Some(4)
        );
        assert_eq!(v.find("skin", "solo").map(|i| i.id), Some(8));
        assert_eq!(v.find("banner", "example.flags/nope").map(|i| i.id), None);
        assert_eq!(v.find("title", "Solo").map(|i| i.id), None);
    }

    #[test]
    fn a_bare_key_names_only_a_banner_pack_banner_no_other_pack_shares() {
        let v = view();
        // one banner pack has `moon`; the reward's `moon` can't be named so
        assert_eq!(v.find("banner", "moon").map(|i| i.id), Some(3));
        // two banner packs have `sun`
        assert_eq!(v.find("banner", "sun").map(|i| i.id), None);
        // only a reward has `star`
        assert_eq!(v.find("banner", "star").map(|i| i.id), None);
    }

    #[test]
    fn a_name_two_items_share_names_neither() {
        assert_eq!(view().find("skin", "Twin").map(|i| i.id), None);
    }
}
