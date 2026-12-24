//! Every example module that sends game HUD messages says where they go (oss-server#264).
//!
//! A module's `hud.*` messages reach the pack the arena's `[Lua] HudPack` names, else the `hud` of
//! its manifest, else `foundation.round-hud`. A mode whose feature bundle ships its own HUD pack
//! must name that pack in `hud`, or an arena that installs the bundle draws nothing in it: Capture
//! the flag and Hold the base did that until 0.2.2 and 0.2.1.
//!
//! Each example module that calls `hud.*` is listed below with the `hud` its manifest must have: the
//! pack its bundle ships, the round HUD for one written for it, or `None` for one that ships no HUD
//! pack and leaves the choice to the arena. A new module that calls `hud.*` fails this test until
//! it is listed, so no future mode can miss it.

use std::path::{Path, PathBuf};

/// The example modules that send HUD messages, and the `hud` each one's manifest names.
const HUD_PACKS: &[(&str, Option<&str>)] = &[
    ("base-duel", None),
    ("ctf", Some("foundation.ctf-hud")),
    ("duel", None),
    ("escort", Some("foundation.escort-hud")),
    ("flag-announcer", Some("foundation.round-hud")),
    ("hold-base", Some("foundation.hold-base-hud")),
];

fn examples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/lua")
}

fn manifest(dir: &Path) -> toml::Table {
    let text = std::fs::read_to_string(dir.join("module.toml")).expect("module.toml");
    text.parse().expect("module.toml is TOML")
}

/// Whether any of the module's Lua files calls `hud.<something>(`.
fn calls_hud(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .expect("module dir")
        .flatten()
        .any(|e| {
            let p = e.path();
            p.extension().is_some_and(|x| x == "lua")
                && std::fs::read_to_string(&p).is_ok_and(|s| {
                    s.lines()
                        .filter(|l| !l.trim_start().starts_with("--"))
                        .any(|l| {
                            l.match_indices("hud.").any(|(i, _)| {
                                let before = l[..i].chars().last();
                                let ident: String = l[i + 4..]
                                    .chars()
                                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                                    .collect();
                                !before.is_some_and(|c| {
                                    c.is_ascii_alphanumeric() || c == '_' || c == '.'
                                }) && !ident.is_empty()
                                    && l[i + 4 + ident.len()..].starts_with('(')
                            })
                        })
                })
        })
}

#[test]
fn every_module_that_sends_hud_messages_is_listed() {
    let mut found = Vec::new();
    for e in std::fs::read_dir(examples())
        .expect("examples/lua")
        .flatten()
    {
        let dir = e.path();
        if dir.join("module.toml").is_file() && calls_hud(&dir) {
            found.push(e.file_name().to_string_lossy().into_owned());
        }
    }
    found.sort();
    let listed: Vec<&str> = HUD_PACKS.iter().map(|(m, _)| *m).collect();
    assert_eq!(
        found, listed,
        "each example module that calls hud.* says which HUD pack its bundle ships"
    );
}

#[test]
fn a_mode_whose_bundle_ships_a_hud_pack_names_it_in_its_manifest() {
    for (module, pack) in HUD_PACKS {
        let m = manifest(&examples().join(module));
        let hud = m.get("hud").and_then(|v| v.as_str());
        assert_eq!(
            hud, *pack,
            "{module}: its manifest's `hud` names the HUD pack it is written for"
        );
    }
}

/// Each module's version is its bundle's: 0.2.2 and 0.2.1 for the HUD pack
/// (oss-server#264), 0.2.3 and 0.2.2 for the bundles' README wording
/// (oss-server#551, website#368).
#[test]
fn ctf_and_hold_base_moved_on_a_version_for_it() {
    for (module, version) in [("ctf", "0.2.3"), ("hold-base", "0.2.2")] {
        let m = manifest(&examples().join(module));
        assert_eq!(
            m.get("version").and_then(|v| v.as_str()),
            Some(version),
            "{module}"
        );
    }
}
