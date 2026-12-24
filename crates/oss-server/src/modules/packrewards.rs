//! Register each installed rewards.toml at startup. Each `[[titles]]`, `[[looks]]`,
//! `[[banners]]` or `[[items]]` row has a local string id and a name. Looks need
//! a sheet number. Ships and props use the spelling from global.conf.
//! Numeric ids stay reserved even when the owning pack is absent.

use super::grants::Listed;
use super::{extension, items, persist, skins, titles};
use crate::zone::Zone;
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct File {
    titles: Vec<Row>,
    banners: Vec<Row>,
    looks: Vec<Row>,
    items: Vec<Row>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Row {
    pub id: String,
    pub name: String,
    sheet: Option<u16>,
    pub ships: Option<String>,
    #[serde(default)]
    pub props: String,
    #[serde(default)]
    pub description: String,
    pub max: Option<u16>,
}

struct Reward {
    kind: &'static str,
    key: String,
    name: String,
    id: u16,
}

#[derive(Default)]
struct Packs(BTreeMap<String, Vec<Reward>>);

fn rewards<'a>(zone: &'a Zone, kind: &'a str) -> impl Iterator<Item = &'a Reward> {
    zone.res
        .get::<Packs>()
        .into_iter()
        .flat_map(|p| p.0.values().flatten())
        .filter(move |r| r.kind == kind)
}

/// The grant or inventory number while installed.
pub fn id(zone: &Zone, pack: &str, kind: &str, local: &str) -> Option<u16> {
    let key = format!("{pack}:{local}");
    rewards(zone, kind).find(|r| r.key == key).map(|r| r.id)
}

/// The `<pack>:<local id>` of grant or inventory number `id` of `kind`, while
/// its pack is installed: the reverse of [`id`].
pub fn key<'a>(zone: &'a Zone, kind: &'a str, id: u32) -> Option<&'a str> {
    rewards(zone, kind)
        .find(|r| u32::from(r.id) == id)
        .map(|r| r.key.as_str())
}

pub(super) fn find(zone: &Zone, kind: &str, text: &str) -> Option<u32> {
    let text = text.trim();
    rewards(zone, kind)
        .find(|r| {
            r.key == text || text.parse().ok() == Some(r.id) || r.name.eq_ignore_ascii_case(text)
        })
        .map(|r| r.id.into())
}

/// Every reward of `kind` while its pack is installed, each with the name a
/// Lua module's `grants` calls give it: `<pack>/<local id>`.
pub(super) fn list(zone: &Zone, kind: &str) -> Vec<Listed> {
    rewards(zone, kind)
        .map(|r| Listed::named(u32::from(r.id), lua_name(&r.key)))
        .collect()
}

/// The name a Lua module's `grants` calls give reward `id` of `kind`, while
/// its pack is installed: `<pack>/<local id>`.
pub(super) fn lua_name_of(zone: &Zone, kind: &str, id: u32) -> Option<String> {
    key(zone, kind, id).map(lua_name)
}

/// `<pack>:<local id>` as `<pack>/<local id>`.
fn lua_name(key: &str) -> String {
    key.replacen(':', "/", 1)
}

pub(super) fn describe(zone: &Zone, kind: &str, id: u32) -> Option<String> {
    rewards(zone, kind)
        .find(|r| u32::from(r.id) == id)
        .map(|r| r.name.clone())
}

/// Validate the whole file before publishing any entries.
pub fn register_pack_rewards(zone: &mut Zone, pack: &str, toml: &str) -> Result<(), String> {
    if !extension::valid_pack_id(pack)
        || zone
            .res
            .get::<Packs>()
            .is_some_and(|p| p.0.contains_key(pack))
    {
        return Err("invalid or already registered pack".into());
    }
    if toml.len() > 256 * 1024 {
        return Err("rewards.toml exceeds 256 KiB".into());
    }
    let file: File = toml::from_str(toml).map_err(|e| e.to_string())?;
    if file.titles.len() + file.banners.len() + file.looks.len() + file.items.len() > 1024 {
        return Err("rewards.toml exceeds 1024 rows".into());
    }
    let mut rows = Vec::new();
    let mut looks = Vec::new();
    let mut goods = Vec::new();
    let mut seen = HashSet::new();
    persist::with_db(zone, |db| -> Result<(), String> {
        let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS pack_reward_ids(
             kind TEXT NOT NULL, key TEXT NOT NULL, id INTEGER NOT NULL,
             PRIMARY KEY(kind,key), UNIQUE(kind,id))",
        )
        .map_err(|e| e.to_string())?;
        for (kind, entries) in [
            ("title", file.titles),
            ("banner", file.banners),
            ("skin", file.looks),
            ("item", file.items),
        ] {
            for row in entries {
                let key = format!("{pack}:{}", row.id);
                if !extension::valid_pack_id(&row.id)
                    || row.name.trim().is_empty()
                    || row.name.len() > 32
                    || row.name.chars().any(char::is_control)
                    || !seen.insert((kind, key.clone()))
                {
                    return Err(format!("invalid or repeated {kind} {key}"));
                }
                let allocate = || {
                    number(&tx, zone, kind, &key)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("{kind} catalogue unavailable or id in use"))
                };
                let id = match kind {
                    "skin" => {
                        let id = allocate()?;
                        let sheet = row.sheet.filter(|s| *s != 0).ok_or("missing sheet")?;
                        if looks.iter().any(|(_, s)| *s == sheet)
                            || skins::catalog(zone)
                                .is_some_and(|c| c.pack == pack && c.skin(sheet).is_some())
                        {
                            return Err("repeated sheet".into());
                        }
                        let ships = skins::parse_ships(row.ships.as_deref().unwrap_or("all"))
                            .ok_or("invalid ships")?;
                        looks.push((
                            skins::Skin {
                                id,
                                ships,
                                name: row.name.clone(),
                            },
                            sheet,
                        ));
                        id
                    }
                    "item" => {
                        let Some(mut item) = items::pack_item(zone, &key, &row, &goods)? else {
                            continue;
                        };
                        let id = allocate()?;
                        item.item_id = id;
                        goods.push(item);
                        id
                    }
                    _ => allocate()?,
                };
                rows.push(Reward {
                    kind,
                    key,
                    id,
                    name: row.name,
                });
            }
        }
        tx.commit().map_err(|e| e.to_string())
    })
    .ok_or("load persist first")??;
    items::update_pack(zone, goods, &[])?;
    skins::update_pack(zone, pack, looks);
    zone.res
        .get_or_default::<Packs>()
        .0
        .insert(pack.into(), rows);
    Ok(())
}

pub fn unregister_pack_rewards(zone: &mut Zone, pack: &str) -> Result<(), String> {
    let Some(rows) = zone.res.get::<Packs>().and_then(|p| p.0.get(pack)) else {
        return Ok(());
    };
    let ids: Vec<_> = rows
        .iter()
        .filter(|r| r.kind == "item")
        .map(|r| r.id)
        .collect();
    items::update_pack(zone, vec![], &ids)?;
    skins::update_pack(zone, pack, vec![]);
    zone.res.get_mut::<Packs>().unwrap().0.remove(pack);
    titles::refresh(zone);
    Ok(())
}

fn number(
    db: &rusqlite::Connection,
    zone: &Zone,
    kind: &str,
    key: &str,
) -> rusqlite::Result<Option<u16>> {
    let busy = |id| match kind {
        "skin" => skins::catalog(zone).is_none_or(|c| {
            c.skin(id).is_some()
                || c.free.contains(&id)
                || c.staff.contains(&id)
                || c.squads.iter().any(|(_, ids)| ids.contains(&id))
        }),
        "item" => items::catalog(zone).is_none_or(|c| c.items.iter().any(|i| i.item_id == id)),
        _ => false,
    };
    if let Some(id) = db
        .query_row(
            "SELECT id FROM pack_reward_ids WHERE kind=? AND key=?",
            params![kind, key],
            |r| r.get(0),
        )
        .optional()?
    {
        return Ok((!busy(id)).then_some(id));
    }
    let next: u16 = db.query_row(
        "SELECT COALESCE(MIN(id)-1,65535) FROM pack_reward_ids WHERE kind=?",
        [kind],
        |r| r.get(0),
    )?;
    let Some(id) = (1..=next).rev().find(|&id| !busy(id)) else {
        return Ok(None);
    };
    db.execute(
        "INSERT INTO pack_reward_ids VALUES(?,?,?)",
        params![kind, key, id],
    )?;
    Ok(Some(id))
}

// Configuration must never inherit a pack's grants or inventory.
pub(super) fn reserved_ids(zone: &Zone, kind: &str) -> Result<HashSet<u16>, String> {
    persist::with_db(zone, |db| -> rusqlite::Result<_> {
        if !db.table_exists(None, "pack_reward_ids")? {
            return Ok(HashSet::new());
        }
        db.prepare("SELECT id FROM pack_reward_ids WHERE kind=?")?
            .query_map([kind], |r| r.get(0))?
            .collect()
    })
    .ok_or("load persist first")?
    .map_err(|e| format!("reading reserved {kind} ids: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names_an_installed_number_and_id_finds_it_again() {
        let cfg = crate::config::ConfigManager::new(crate::config::MemSource::new([(
            "conf/global.conf",
            "",
        )]))
        .expect("cfg");
        let mut zone = Zone::new(cfg, crate::module::ModuleCatalog::default());
        let reward = |kind, key: &str, id| Reward {
            kind,
            key: key.into(),
            name: key.into(),
            id,
        };
        zone.res.get_or_default::<Packs>().0.insert(
            "example.quest".into(),
            vec![
                reward("title", "example.quest:win", 9),
                reward("banner", "example.quest:win", 4),
            ],
        );
        assert_eq!(key(&zone, "title", 9), Some("example.quest:win"));
        assert_eq!(key(&zone, "banner", 4), Some("example.quest:win"));
        // another kind's number, or one no pack has
        assert_eq!(key(&zone, "title", 4), None);
        assert_eq!(key(&zone, "skin", 9), None);
        assert_eq!(id(&zone, "example.quest", "title", "win"), Some(9));
        zone.res.get_mut::<Packs>().expect("packs").0.clear();
        assert_eq!(key(&zone, "title", 9), None, "its pack gone");
    }
}
