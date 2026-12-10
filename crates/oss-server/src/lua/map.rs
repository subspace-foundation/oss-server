//! `lua-server-api` 0.4.0's `map` (the map's named regions) and `settings`
//! (the module's typed settings, read-only).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use oss_formats::region::RegionBitmap;
use oss_sandbox::mlua::{self, Lua, Table, Value as LuaValue};

use super::api::{Shared, integer, runtime, string};
use super::game::MAX_COORD;

/// One named region of the arena's map.
#[derive(Clone, Debug)]
pub struct Region {
    /// Its tiles, shared with the map.
    pub tiles: Arc<RegionBitmap>,
    /// Tile bounding box: left, top, right, bottom, inclusive; `None` for a
    /// region with no tiles.
    pub bounds: Option<(u32, u32, u32, u32)>,
    /// How many tiles.
    pub count: usize,
}

impl Region {
    /// A region of `tiles` (tile coordinates, 0–1023).
    pub fn new(tiles: impl Into<Arc<RegionBitmap>>) -> Self {
        let tiles = tiles.into();
        let mut bounds: Option<(u32, u32, u32, u32)> = None;
        let mut count = 0;
        for (x, y) in tiles.iter() {
            bounds = Some(match bounds {
                None => (x, y, x, y),
                Some(b) => (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y)),
            });
            count += 1;
        }
        Self {
            tiles,
            bounds,
            count,
        }
    }

    /// `{ left, top, right, bottom }` in world pixels: the corner of the
    /// top-left tile and one past the bottom-right pixel; all 0 for a region
    /// with no tiles (the spec doesn't say).
    pub fn pixel_box(&self) -> (u32, u32, u32, u32) {
        self.bounds.map_or((0, 0, 0, 0), |(l, t, r, b)| {
            (l * 16, t * 16, (r + 1) * 16, (b + 1) * 16)
        })
    }

    /// The `n`th tile (from 0) in the bitmap's order.
    fn nth(&self, n: usize) -> Option<(u32, u32)> {
        self.tiles.iter().nth(n)
    }
}

/// The map's regions by name; the first region of a name wins.
pub type Regions = BTreeMap<String, Region>;

/// An owner's rectangle of tiles (zone-link 0.5.0): `rect:tx1,ty1,tx2,ty2`,
/// four whole numbers 0–1023 with no spaces or leading zeros, `tx1` at most
/// `tx2` and `ty1` at most `ty2`. Gives the corners, both included.
pub fn parse_rect(s: &str) -> Option<(u32, u32, u32, u32)> {
    let rest = s.strip_prefix("rect:")?;
    let n: Vec<u32> = rest
        .split(',')
        .map(|p| {
            let ok = !p.is_empty()
                && p.len() <= 4
                && p.bytes().all(|b| b.is_ascii_digit())
                && !(p.len() > 1 && p.starts_with('0'));
            ok.then(|| p.parse::<u32>().ok()).flatten().filter(|&v| v <= 1023)
        })
        .collect::<Option<_>>()?;
    let [x1, y1, x2, y2] = n[..] else {
        return None;
    };
    (x1 <= x2 && y1 <= y2).then_some((x1, y1, x2, y2))
}

/// The region of a rectangle's tiles.
pub fn rect_region((x1, y1, x2, y2): (u32, u32, u32, u32)) -> Region {
    let mut bits = RegionBitmap::new();
    for y in y1..=y2 {
        for x in x1..=x2 {
            bits.set(x, y, true);
        }
    }
    Region::new(bits)
}

/// A module's view of its arena's regions with its owners' rectangles
/// (zone-link 0.5.0): each `region` setting of `manifest` whose value in
/// `config` (keys in any case) is a rectangle becomes a region named
/// `<module id>:<key>`, the key as the manifest spells it, in place of a map
/// region of that name, and the setting's value becomes that name. Gives the
/// config to read the settings from.
pub fn with_rects(
    manifest: &super::settings::Manifest,
    config: &BTreeMap<String, String>,
    regions: &mut Regions,
) -> BTreeMap<String, String> {
    let mut out = config.clone();
    for s in &manifest.settings {
        if s.kind != super::settings::Kind::Region {
            continue;
        }
        // read by its first spelling, as settings are
        let Some((k, v)) = config
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&s.key))
        else {
            continue;
        };
        if let Some(r) = parse_rect(v) {
            let name = format!("{}:{}", manifest.id, s.key);
            regions.insert(name.clone(), rect_region(r));
            out.insert(k.clone(), name);
        }
    }
    out
}

type Sh = Rc<RefCell<Shared>>;

fn name_arg(v: &LuaValue) -> mlua::Result<String> {
    Ok(String::from_utf8_lossy(&string(v, "the region name")?).into_owned())
}

fn coord(v: &LuaValue, what: &str) -> mlua::Result<u32> {
    let n = integer(v, what)?;
    if !(0..=MAX_COORD).contains(&n) {
        return Err(runtime(format!("{what} must be 0 to {MAX_COORD}")));
    }
    Ok(n as u32)
}

pub(crate) fn install(sh: &Sh, lua: &Lua, env: &Table) -> mlua::Result<()> {
    let map = lua.create_table()?;
    let s = sh.clone();
    map.raw_set(
        "regions",
        lua.create_function(move |lua, ()| {
            let t = lua.create_table()?;
            // BTreeMap<String> order is bytewise
            for name in s.borrow().regions.keys() {
                t.raw_push(name.as_str())?;
            }
            Ok(t)
        })?,
    )?;
    let s = sh.clone();
    map.raw_set(
        "region",
        lua.create_function(move |lua, name: LuaValue| {
            let name = name_arg(&name)?;
            let s = s.borrow();
            let Some(r) = s.regions.get(&name) else {
                return Ok(LuaValue::Nil);
            };
            let (l, t, rt, b) = r.pixel_box();
            let out = lua.create_table()?;
            out.raw_set("left", l)?;
            out.raw_set("top", t)?;
            out.raw_set("right", rt)?;
            out.raw_set("bottom", b)?;
            out.raw_set("tiles", r.count)?;
            Ok(LuaValue::Table(out))
        })?,
    )?;
    let s = sh.clone();
    map.raw_set(
        "pick",
        lua.create_function(move |_, name: LuaValue| {
            let name = name_arg(&name)?;
            let mut s = s.borrow_mut();
            let count = s.regions.get(&name).map_or(0, |r| r.count);
            if count == 0 {
                return Ok(mlua::MultiValue::from_vec(vec![LuaValue::Nil]));
            }
            let n = s.prng.below(count as u32) as usize;
            let (x, y) = s.regions[&name].nth(n).expect("n is below the count");
            Ok(mlua::MultiValue::from_vec(vec![
                LuaValue::Integer((x * 16 + 8).into()),
                LuaValue::Integer((y * 16 + 8).into()),
            ]))
        })?,
    )?;
    let s = sh.clone();
    map.raw_set(
        "contains",
        lua.create_function(move |_, (name, x, y): (LuaValue, LuaValue, LuaValue)| {
            let name = name_arg(&name)?;
            let (x, y) = (coord(&x, "x")?, coord(&y, "y")?);
            Ok(s.borrow()
                .regions
                .get(&name)
                .is_some_and(|r| r.tiles.contains(x / 16, y / 16)))
        })?,
    )?;
    env.raw_set("map", map)?;

    // settings: a proxy whose reads copy and whose writes fail
    let settings = lua.create_table()?;
    let meta = lua.create_table()?;
    let s = sh.clone();
    meta.raw_set(
        "__index",
        lua.create_function(move |lua, (_, key): (LuaValue, LuaValue)| match key {
            LuaValue::String(k) => match s.borrow().settings.get(&*k.to_str()?) {
                Some(v) => v.to_lua(lua),
                None => Ok(LuaValue::Nil),
            },
            _ => Ok(LuaValue::Nil),
        })?,
    )?;
    meta.raw_set(
        "__newindex",
        lua.create_function(|_, _: mlua::MultiValue| -> mlua::Result<()> {
            Err(runtime("settings are read-only"))
        })?,
    )?;
    meta.raw_set("__metatable", false)?;
    settings.set_metatable(Some(meta))?;
    // frozen too: table.insert and rawset write past __newindex
    settings.set_readonly(true);
    env.raw_set("settings", settings)
}
