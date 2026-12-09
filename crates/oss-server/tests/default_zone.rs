//! The bundled default zone runs out of the box: its modules all load, and
//! what it sends matches ASSS 1.4.4 running the same sample zone (the
//! ASSS-compiled vectors in `fixtures/asss-vectors/`).

use std::path::Path;

use oss_server::modules::mapnewsdl::load_download;
use oss_server::runtime::ServerBuilder;

const PUBLIC: &str = include_str!("fixtures/asss-vectors/clientset-asss-public.txt");
const MAPS: &str = include_str!("fixtures/asss-vectors/map-checksum.txt");

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .filter_map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok())
        .collect()
}

#[test]
fn default_zone_loads_every_listed_module() {
    let zone = ServerBuilder::default_zone().build_zone().expect("zone");
    let loaded: Vec<&str> = zone.modules.loaded().collect();
    // every module modules.conf lists is either loaded or done by the core
    let src = oss_server::default_zone::source();
    let listed = oss_server::module::read_modules_conf(&src).expect("modules.conf");
    for name in &listed {
        let canon = zone.modules.catalog().canonical(name);
        let ok = canon.as_deref().is_some_and(|c| loaded.contains(&c))
            || oss_server::module::BUILT_INTO_CORE.contains(&name.as_str());
        assert!(ok, "{name} listed but not loaded");
    }
    for core in ["core", "arenaman", "game", "chat", "security", "flagcore"] {
        assert!(loaded.contains(&core), "{core} missing: {loaded:?}");
    }
    assert_eq!(zone.cfg.global().get_int("Listen", "Port", 0), 5000);
}

#[test]
fn default_zone_matches_asss() {
    let mut zone = ServerBuilder::default_zone().build_zone().expect("zone");
    let scf = zone.cfg.open_arena("scf").expect("scf");
    let public = zone.cfg.open_arena("(public)").expect("public arena");
    assert!(public.warnings().is_empty(), "{:?}", public.warnings());
    let ours = oss_server::clientset::load(&public).block;
    let want = PUBLIC
        .lines()
        .find_map(|l| l.strip_prefix("packet "))
        .map(unhex)
        .expect("packet");
    assert_eq!(
        ours.as_bytes().as_slice(),
        want.as_slice(),
        "settings packet identical to ASSS"
    );

    let src = zone.cfg.source();
    for line in MAPS.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if let ["map", "asss", rel, _, size, crc] = f.as_slice() {
            let d = load_download(src, Path::new(rel), true, false).expect("map in default zone");
            assert_eq!(d.raw_len, size.parse::<usize>().expect("size"));
            assert_eq!(
                d.checksum,
                u32::from_str_radix(crc, 16).expect("crc"),
                "{rel}"
            );
            let inflated = {
                use std::io::Read;
                let mut out = Vec::new();
                flate2::read::ZlibDecoder::new(&d.packet[17..])
                    .read_to_end(&mut out)
                    .expect("zlib");
                out
            };
            assert_eq!(Some(inflated), src.read(Path::new(rel)));
        }
    }
    // the scf arena uses its own map
    assert_eq!(scf.get("General", "Map"), Some("scf.lvl"));
    let m = src.find(
        oss_server::config::search::LVL_SEARCH_PATH,
        &[('b', "scf"), ('m', "scf.lvl")],
    );
    assert_eq!(m.as_deref(), Some(Path::new("arenas/scf/scf.lvl")));
}

#[test]
fn init_zone_writes_a_runnable_copy() {
    let dir = std::env::temp_dir().join(format!("oss-init-zone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    oss_server::default_zone::write_to(&dir).expect("write");
    assert!(
        oss_server::default_zone::write_to(&dir).is_err(),
        "won't overwrite"
    );
    let zone = ServerBuilder::new(&dir)
        .build_zone()
        .expect("zone from disk");
    assert!(zone.modules.loaded().count() >= 15);
    // the ctf arena's Lua module is written out with it
    assert!(dir.join("lua/flag-announcer/main.lua").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The ctf arena runs the warzone flag game on its own map, and its Lua
/// setup is there to uncomment.
#[test]
fn the_ctf_arena_runs_the_warzone_game_on_its_own_map() {
    let mut zone = ServerBuilder::default_zone().build_zone().expect("zone");
    let ctf = zone.cfg.open_arena("ctf").expect("ctf");
    assert!(ctf.warnings().is_empty(), "{:?}", ctf.warnings());
    assert_eq!(ctf.get("General", "Map"), Some("ctf.lvl"));
    assert!(
        ctf.get("Modules", "AttachModules")
            .is_some_and(|m| m.split_whitespace().any(|n| n == "fg_wz"))
    );
    assert_eq!(ctf.get_int("Flag", "FlagCount", 0), 2);
    assert_eq!(ctf.get("Lua", "Modules"), None, "commented out");
    let src = zone.cfg.source();
    let m = src.find(
        oss_server::config::search::LVL_SEARCH_PATH,
        &[('b', "ctf"), ('m', "ctf.lvl")],
    );
    assert_eq!(m.as_deref(), Some(Path::new("arenas/ctf/ctf.lvl")));
    let lvl = src.read(Path::new("arenas/ctf/ctf.lvl")).expect("map");
    assert!(oss_formats::Level::parse(&lvl).is_ok_and(|l| !l.tiles.is_empty()));
}

/// The security map checksum and Continuum map CRC computed from the bundled
/// maps match the Continuum client for every key in the vectors.
///
/// Not ASSS: on keys with the top bit set ASSS takes its two modulos on a
/// signed copy of the key and its sparse array then wraps coordinates mod
/// 1024, which the client's own loop does not do. Those rows carry
/// both sums and we assert the client's -- a server that matched ASSS here
/// would kick real clients on about half of all challenge rounds.
#[test]
fn map_checksums_match_the_client() {
    let zone = ServerBuilder::default_zone().build_zone().expect("zone");
    let src = zone.cfg.source();
    let mut map = None;
    let mut n = 0;
    for line in MAPS.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        match f.as_slice() {
            ["map", "asss", rel, ..] => {
                let data = src.read(Path::new(rel)).expect("bundled map");
                map = Some(oss_server::modules::mapdata::ArenaMap::from_bytes(&data));
            }
            ["map", ..] => map = None,
            // `checksum <key> <sum>`, or `checksum <key> <asss sum> <client
            // sum>` where the two disagree. The client's value is always last.
            ["checksum", key, sum] | ["checksum", key, _, sum] => {
                if let Some(m) = &map {
                    let key = u32::from_str_radix(key, 16).expect("key");
                    let sum = u32::from_str_radix(sum, 16).expect("sum");
                    assert_eq!(m.checksum(key), sum, "key {key:08x}");
                    n += 1;
                }
            }
            _ => {}
        }
    }
    assert!(n >= 60, "{n} checksums checked");
}

#[test]
fn the_default_zone_can_turn_objects_on() {
    // `objects` is commented out in the bundled modules.conf because ASSS
    // 1.4.4's own modules.conf does not list it either, so check that the
    // line works when a zone with LVZ objects uncomments it.
    let src = oss_server::default_zone::source();
    let mut listed = oss_server::module::read_modules_conf(&src).expect("modules.conf");
    listed.push("objects".to_owned());
    let zone = ServerBuilder::default_zone()
        .modules(listed)
        .build_zone()
        .expect("zone");
    let loaded: Vec<&str> = zone.modules.loaded().collect();
    assert!(loaded.contains(&"objects"), "{loaded:?}");
    assert!(
        zone.iface::<dyn oss_server::modules::objects::Objects>()
            .is_some()
    );
}
