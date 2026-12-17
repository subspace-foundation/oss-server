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
