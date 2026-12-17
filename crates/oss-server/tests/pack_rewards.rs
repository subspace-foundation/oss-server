//! Installed rewards survive a restart and a period without their pack.
use oss_server::{
    commands::{Invocation, Target},
    lua::ledger::{Change, Commit, Store},
    modules::{
        DEFAULT_MODULES,
        core::{Action, PlayerAction},
        grants, items,
        packrewards::*,
        shipvisual::WornSkins,
        skins, titles,
    },
    player::{ClientKind, PlayerId},
    runtime::ServerBuilder,
    time::Ticks,
    zone::Zone,
};
use std::{fs, path::Path};

const PACK: &str = "example.quest";
const FILE: &str = r#"
[[titles]]
id="win"
name="Champion"
[[looks]]
id="win"
name="Golden"
sheet=1
[[banners]]
id="win"
name="Laurel"
[[items]]
id="win"
name="Medal"
"#;

fn start(path: &Path) -> (Zone, PlayerId) {
    let mut modules = DEFAULT_MODULES.to_vec();
    modules.extend([
        "grants",
        "extension",
        "shipvisual",
        "skins",
        "titles",
        "items",
    ]);
    let mut z = ServerBuilder::new(path)
        .modules(modules)
        .build_zone()
        .unwrap();
    register_pack_rewards(&mut z, PACK, FILE).unwrap();
    let p = z.players.alloc(ClientKind::Vie, Ticks(0)).unwrap();
    z.players.get_mut(p).unwrap().name = "Pilot".into();
    z.fire(&PlayerAction {
        player: p,
        action: Action::Connect,
        arena: None,
    });
    (z, p)
}

#[test]
fn pack_rewards() {
    let path = std::env::temp_dir().join(format!(
        "oss-pack-rewards-{}-{}",
        std::process::id(),
        items::unix_now_ms()
    ));
    fs::create_dir_all(path.join("conf")).unwrap();
    fs::write(path.join("conf/passwd.conf"), "[General]").unwrap();
    fs::write(
        path.join("conf/global.conf"),
        "[Skins]\nPack=example.zone\nSkin1=all, Local\n",
    )
    .unwrap();
    let (mut z, p) = start(&path);
    let stat = FILE.to_owned() + "props='energy:10'";
    assert!(
        register_pack_rewards(&mut z, "example.stat", &stat)
            .unwrap_err()
            .contains("PackStatItems")
    );
    assert_eq!(id(&z, "example.stat", "title", "win"), None);
    let kinds = ["title", "skin", "banner"];
    for kind in kinds {
        let n = id(&z, PACK, kind, "win").unwrap();
        assert!(grants::grant(&mut z, kind, "Pilot", n.into(), "test", "won").unwrap());
    }
    let item = id(&z, PACK, "item", "win").unwrap();
    items::accounts(&z)
        .unwrap()
        .borrow_mut()
        .commit(&Commit {
            pid: p.0,
            module: PACK.into(),
            reason: "won".into(),
            at: items::unix_now_ms(),
            change: Change::Item {
                key: "example_quest_win".into(),
                ship: 0,
                delta: 1,
                count: 1,
            },
        })
        .unwrap();
    drop(z);
    let (mut z, p) = start(&path);
    for round in 0..2 {
        for kind in kinds {
            let n = id(&z, PACK, kind, "win").unwrap();
            assert_eq!(grants::held(&z, p, kind), vec![u32::from(n)]);
        }
        assert_eq!(titles::owned(&z, p)[0].1, "Champion");
        for (name, params) in [("titles", ""), ("title", "example.quest:win")] {
            let command = z.commands.lookup(name, None).pop().unwrap();
            (command.handler)(
                &mut z,
                &Invocation {
                    name,
                    params,
                    sender: p,
                    arena: None,
                    target: Target::None,
                },
            );
        }
        assert_eq!(titles::selected(&z, p), Some(titles::owned(&z, p)[0].0));
        let skin = id(&z, PACK, "skin", "win").unwrap();
        skins::wear(&mut z, p, skin, None).unwrap();
        assert_eq!(
            z.players.get(p).unwrap().ext.get::<WornSkins>().unwrap().0[0],
            Some((PACK.into(), 1))
        );
        assert_eq!(items::hull(&z, p, 0)[0].item_id, item);
        assert_eq!(
            items::accounts(&z)
                .unwrap()
                .borrow()
                .id("example_quest_win"),
            Some(item)
        );
        if round == 0 {
            unregister_pack_rewards(&mut z, PACK).unwrap();
            assert!(items::hull(&z, p, 0).is_empty());
            assert_eq!(titles::selected(&z, p), None);
            assert!(titles::owned(&z, p).is_empty());
            assert_eq!(id(&z, PACK, "banner", "win"), None);
            assert!(skins::wear(&mut z, p, skin, None).is_err());
            assert!(skins::catalog(&z).unwrap().skin(1).is_some());
            assert_eq!(
                items::accounts(&z)
                    .unwrap()
                    .borrow()
                    .id("example_quest_win"),
                None
            );
            register_pack_rewards(&mut z, PACK, FILE).unwrap();
        }
    }
    drop(z);
    fs::write(
        path.join("conf/global.conf"),
        "[Items]\nPackStatItems=yes\n",
    )
    .unwrap();
    let (mut z, _) = start(&path);
    register_pack_rewards(&mut z, "example.stat", &stat).unwrap();
    let n = id(&z, "example.stat", "item", "win").unwrap();
    assert_ne!(item, n);
    assert_eq!(
        items::catalog(&z).unwrap().item(n).unwrap().props[0].delta,
        10
    );
    drop(z);
    // best-effort cleanup, as the other suites do: Windows can still hold a
    // file of the dropped zone open for a moment
    let _ = fs::remove_dir_all(path);
}

fn setup(label: &str, config: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "oss-rewards-{label}-{}-{}",
        std::process::id(),
        items::unix_now_ms()
    ));
    fs::create_dir_all(path.join("conf")).unwrap();
    fs::write(path.join("conf/passwd.conf"), "[General]").unwrap();
    fs::write(path.join("conf/global.conf"), config).unwrap();
    path
}

fn run_command(z: &mut Zone, sender: PlayerId, name: &str, params: &str) {
    let command = z.commands.lookup(name, None).pop().unwrap();
    (command.handler)(
        z,
        &Invocation {
            name,
            params,
            sender,
            arena: None,
            target: Target::None,
        },
    );
}

#[test]
fn champion_selects_only_held_pack_title() {
    let path = setup("champions", "");
    let (mut z, p) = start(&path);
    // start installs example.quest first, which also sorts first in the catalog.
    register_pack_rewards(&mut z, "later", "[[titles]]\nid='win'\nname='Champion'").unwrap();
    let first = id(&z, PACK, "title", "win").unwrap();
    let later = id(&z, "later", "title", "win").unwrap();
    assert_ne!(first, later);
    grants::grant(&mut z, "title", "Pilot", later.into(), "test", "won").unwrap();
    run_command(&mut z, p, "title", "Champion");
    assert_eq!(titles::selected(&z, p), Some(later.into()));
    drop(z);
    let _ = fs::remove_dir_all(path);
}

#[test]
fn clear_title_named_off() {
    let path = setup("clear-title", "");
    let (mut z, p) = start(&path);
    register_pack_rewards(&mut z, "later", "[[titles]]\nid='clear'\nname='off'").unwrap();
    let off = id(&z, "later", "title", "clear").unwrap().into();
    grants::grant(&mut z, "title", "Pilot", off, "test", "won").unwrap();
    run_command(&mut z, p, "title", "off");
    assert_eq!(titles::selected(&z, p), Some(off));
    run_command(&mut z, p, "cleartitle", "");
    assert_eq!(titles::selected(&z, p), None);
    drop(z);
    let _ = fs::remove_dir_all(path);
}

#[test]
fn held_title_names() {
    let path = setup("titles", "");
    let (mut z, p) = start(&path);
    register_pack_rewards(
        &mut z,
        "later",
        "[[titles]]\nid='win'\nname='Champion'\n[[titles]]\nid='clear'\nname='off'",
    )
    .unwrap();
    for (local, params) in [("win", "Champion"), ("clear", "off")] {
        let n = id(&z, "later", "title", local).unwrap().into();
        grants::grant(&mut z, "title", "Pilot", n, "test", "won").unwrap();
        let command = z.commands.lookup("title", None).pop().unwrap();
        (command.handler)(
            &mut z,
            &Invocation {
                name: "title",
                params,
                sender: p,
                arena: None,
                target: Target::None,
            },
        );
        assert_eq!(titles::selected(&z, p), Some(n));
    }
    drop(z);
    let _ = fs::remove_dir_all(path);
}

#[test]
fn missing_skin_and_reserved_ids() {
    let path = setup("skins", "");
    let (mut z, p) = start(&path);
    register_pack_rewards(&mut z, "extra", FILE).unwrap();
    let skin = id(&z, "extra", "skin", "win").unwrap();
    let item = id(&z, "extra", "item", "win").unwrap();
    grants::grant(&mut z, "skin", "Pilot", skin.into(), "test", "won").unwrap();
    skins::wear(&mut z, p, skin, None).unwrap();
    unregister_pack_rewards(&mut z, "extra").unwrap();
    let worn = |z: &Zone, p| z.players.get(p).unwrap().ext.get::<WornSkins>().unwrap().0[0].clone();
    assert_eq!(worn(&z, p), None);
    register_pack_rewards(&mut z, "extra", FILE).unwrap();
    assert_eq!(worn(&z, p), Some(("extra".into(), 1)));
    drop(z);
    fs::write(path.join("conf/global.conf"),format!("[Skins]\nPack=local\nSkin{skin}=all, Local\n[Items]\nCategory1=Local\n[Item{item}]\nCategory=1\nName=Local\n")).unwrap();
    let (mut z, p) = start(&path);
    assert!(skins::catalog(&z).unwrap().skin(skin).is_none());
    assert!(skins::wear(&mut z, p, skin, None).is_err());
    assert!(items::catalog(&z).unwrap().item(item).is_none());
    assert_eq!(worn(&z, p), None);
    register_pack_rewards(&mut z, "extra", FILE).unwrap();
    assert_eq!(worn(&z, p), Some(("extra".into(), 1)));
    drop(z);
    let _ = fs::remove_dir_all(path);
}

#[test]
fn stable_item_keys_and_local_refusals() {
    let path = setup(
        "keys",
        "[Items]\nCategory1=Local\n[Item1]\nCategory=1\nName=Local\nKey=a_b_taken\n",
    );
    let (mut z, _) = start(&path);
    let file = format!(
        "{FILE}[[items]]\nid='taken'\nname='Taken'\n[[items]]\nid='{}'\nname='Long'\n",
        "x".repeat(40)
    );
    let mut previous = None;
    for order in [["a.b", "a_b"], ["a_b", "a.b"]] {
        for pack in order {
            register_pack_rewards(&mut z, pack, &file).unwrap();
        }
        assert_eq!(id(&z, "a.b", "item", "taken"), None);
        assert!(id(&z, "a.b", "title", "win").is_some());
        let key = |pack, local| {
            let n = id(&z, pack, "item", local).unwrap();
            items::catalog(&z)
                .unwrap()
                .item(n)
                .unwrap()
                .key
                .clone()
                .unwrap()
        };
        let keys = [
            key("a.b", "win"),
            key("a_b", "win"),
            key("a.b", &"x".repeat(40)),
        ];
        assert_ne!(keys[0], keys[1]);
        assert!(keys.iter().all(|k| k.len() <= 32));
        if let Some(old) = previous {
            assert_eq!(keys, old);
        }
        previous = Some(keys);
        for pack in order {
            unregister_pack_rewards(&mut z, pack).unwrap();
        }
    }
    drop(z);
    let _ = fs::remove_dir_all(path);
}

#[test]
fn reward_limits() {
    use oss_proto::ext::shop::{MAX_ITEMS, MAX_PROPS};
    let path = setup("limits", "[Items]\nPackStatItems=yes\n");
    let (mut z, _) = start(&path);
    assert!(register_pack_rewards(&mut z, "big", &" ".repeat(256 * 1024 + 1)).is_err());
    let rows = |count| {
        (0..count)
            .map(|i| format!("[[items]]\nid='i{i}'\nname='Item'\n"))
            .collect::<String>()
    };
    assert!(register_pack_rewards(&mut z, "many", &rows(1025)).is_err());
    for field in [
        format!("description='{}'", "x".repeat(256)),
        format!("props='{}'", "energy:1 ".repeat(usize::from(MAX_PROPS) + 1)),
    ] {
        assert!(
            register_pack_rewards(&mut z, "bad", &format!("{FILE}{field}"))
                .unwrap_err()
                .contains("invalid pack item")
        );
    }
    for i in 0..usize::from(MAX_ITEMS).div_ceil(1024) {
        register_pack_rewards(&mut z, &format!("batch{i}"), &rows(1024)).unwrap();
    }
    assert_eq!(
        items::catalog(&z).unwrap().items.len(),
        usize::from(MAX_ITEMS)
    );
    register_pack_rewards(&mut z, "full", FILE).unwrap();
    assert!(id(&z, "full", "title", "win").is_some());
    assert_eq!(id(&z, "full", "item", "win"), None);
    drop(z);
    let _ = fs::remove_dir_all(path);
}
