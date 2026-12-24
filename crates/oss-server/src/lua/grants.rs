//! `grants` (lua-server-api 0.11.0): `grants.give`, `grants.take` and
//! `grants.has`, a module's way into the zone's grant store, limited to the
//! kinds the zone lists in `[Grants] ScriptKinds`.
//!
//! A module's calls answer from a [`GrantView`]: the kinds the zone lists,
//! their items, and what the arena's players hold of them, as the host read
//! them before the call. The view is shared by every module of the arena for
//! the call, so what one gives the next sees. A change is answered at once,
//! kept in the view, and recorded as an [`Out::GrantGive`] or
//! [`Out::GrantTake`]; the host stores it in the grant store (the `grants`
//! zone module) when it applies the call, which tells the kind's module, as
//! for a grant made any other way.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use oss_sandbox::Host;
use oss_sandbox::mlua::{self, IntoLuaMulti, Lua, MultiValue, Table};

use super::api::{Out, ServerApi, Shared, integer, record, runtime, string};
use super::game::quota;

/// Longest `reason`, in bytes.
pub const MAX_REASON: usize = 64;

/// The grant kind whose items a bare key may name.
const BANNER: &str = "banner";

/// One item of a kind, as the zone has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantItem {
    /// Its id in the grant store.
    pub id: u32,
    /// Its name in calls, in full: for a banner `<pack_id>/<key>`.
    pub name: String,
}

/// The zone's grant store as a module's `grants` calls see it.
#[derive(Clone, Debug, Default)]
pub struct GrantView {
    /// The kinds `[Grants] ScriptKinds` lists.
    pub script_kinds: BTreeSet<String>,
    /// The items of each listed kind.
    pub items: BTreeMap<String, Vec<GrantItem>>,
    /// What each player holds of the listed kinds, `(kind, id)`, by
    /// [`name_key`](crate::modules::grants::name_key) of their name.
    pub held: BTreeMap<String, BTreeSet<(String, u32)>>,
}

impl GrantView {
    /// Item `text` of `kind`: an item's full name, or for `banner` a bare
    /// key only one of its items has. Case is ignored, as `?grant` ignores
    /// it.
    pub fn find(&self, kind: &str, text: &str) -> Option<&GrantItem> {
        let items = self.items.get(kind)?;
        if let Some(i) = items.iter().find(|i| i.name.eq_ignore_ascii_case(text)) {
            return Some(i);
        }
        if kind != BANNER || text.contains('/') {
            return None;
        }
        let mut keyed = items.iter().filter(|i| {
            i.name
                .rsplit_once('/')
                .is_some_and(|(_, key)| key.eq_ignore_ascii_case(text))
        });
        let one = keyed.next()?;
        keyed.next().is_none().then_some(one)
    }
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
            .map(|p| (pid, crate::modules::grants::name_key(&p.name), p.bot))
    });
    let Some((pid, name, bot)) = player else {
        return refused(lua, "unknown");
    };
    let mut view = view.borrow_mut();
    let Some(found) = view.find(&kind, &item).cloned() else {
        return refused(lua, "unknown");
    };
    let entry = (kind.clone(), found.id);
    match call {
        Call::Has => {
            (!bot && view.held.get(&name).is_some_and(|h| h.contains(&entry))).into_lua_multi(lua)
        }
        Call::Give if bot => refused(lua, "bot"),
        Call::Give => {
            if !view.held.entry(name).or_default().insert(entry) {
                return false.into_lua_multi(lua);
            }
            drop(view);
            record(
                version,
                host,
                Out::GrantGive {
                    pid,
                    kind,
                    item: found.name,
                    id: found.id,
                    reason,
                },
            );
            true.into_lua_multi(lua)
        }
        Call::Take => {
            if !view.held.get_mut(&name).is_some_and(|h| h.remove(&entry)) {
                return false.into_lua_multi(lua);
            }
            drop(view);
            record(
                version,
                host,
                Out::GrantTake {
                    pid,
                    kind,
                    item: found.name,
                    id: found.id,
                    reason,
                },
            );
            true.into_lua_multi(lua)
        }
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
