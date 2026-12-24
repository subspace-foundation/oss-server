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

/// A signed bundle shaped like the Foundation's `foundation.ctf` (0.2.0 and
/// later): its `server/` is `examples/lua/ctf`, module id `ctf`, and the
/// bundle carries the module's version. Returns the bundle, the version and
/// the signing key.
fn ctf_bundle() -> (oss_server::modules::features::ops::Bundle, String, String) {
    use oss_server::modules::pack_archive::{hex, sha256, stored_zip};
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let key = Ed25519KeyPair::from_seed_unchecked(&[9; 32]).expect("seed");
    let ex = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/lua/ctf");
    let read = |f: &str| std::fs::read(ex.join(f)).expect(f);
    let (module, main) = (read("module.toml"), read("main.lua"));
    let version = String::from_utf8_lossy(&module)
        .lines()
        .find_map(|l| {
            l.strip_prefix("version = \"")?
                .strip_suffix('"')
                .map(str::to_owned)
        })
        .expect("module version");
    let feature = format!(
        "id = \"foundation.ctf\"\nversion = \"{version}\"\nname = \"Capture the flag\"\n\
summary = \"Two teams, a flag each.\"\nlicense = \"GPL-2.0-or-later\"\nmodule = \"server/\"\n\
[requires]\nserver_api = \">=0.8, <1\"\n[uses]\nstore = \"none\"\nscope = [\"arena\"]\n"
    );
    let zip = stored_zip(&[
        ("feature.toml", feature.as_bytes()),
        ("server/module.toml", &module),
        ("server/main.lua", &main),
    ]);
    let h = hex(&sha256(&zip));
    let sig = key.sign(format!("feature-bundle/1 sign\n{h}\n").as_bytes());
    let public = hex(key.public_key().as_ref());
    let bundle = oss_server::modules::features::ops::Bundle {
        signature: format!(
            "feature-bundle-signature 1\nkey {public}\nsig {}\n",
            hex(sig.as_ref())
        ),
        sha256: h,
        bytes: zip,
    };
    (bundle, version, public)
}

/// A zone written by `--init-zone` can install the official game modes
/// (oss-server#261): the example modules they ship as (`ctf`, `hold-base`,
/// `duel`, `base-duel`, `escort`) are written to `examples/lua/`, outside
/// `[Lua] Directory`, so the zone doesn't already run a module of that id
/// and resolving `foundation.ctf` finds no `module_taken`.
#[test]
fn an_init_zone_resolves_the_official_ctf_with_no_module_taken() {
    use oss_server::default_zone::OFFICIAL_MODULES;
    use oss_server::modules::features::ops::{self, Install, Scope};
    let dir = std::env::temp_dir().join(format!("oss-init-zone-261-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    oss_server::default_zone::write_to(&dir).expect("write");
    for id in OFFICIAL_MODULES {
        assert!(
            !dir.join("lua").join(id).exists(),
            "lua/{id} would be module_taken"
        );
        assert!(
            dir.join("examples/lua").join(id).join("main.lua").is_file(),
            "{id} kept as an example"
        );
        // the list is the examples' own ids, which the bundles ship under
        let toml = std::fs::read_to_string(dir.join("examples/lua").join(id).join("module.toml"))
            .expect("module.toml");
        assert!(
            toml.lines().any(|l| l == format!("id = \"{id}\"")),
            "{id}'s module.toml"
        );
    }
    assert!(dir.join("examples/lua/README.md").is_file());
    // the other examples stay where the bundled arenas' comments expect them
    for id in ["flag-announcer", "shop", "streaks"] {
        assert!(
            dir.join("lua").join(id).join("main.lua").is_file(),
            "lua/{id}"
        );
    }

    let (bundle, version, public) = ctf_bundle();
    let global = dir.join("conf/global.conf");
    let mut g = std::fs::read_to_string(&global).expect("global.conf");
    g.push_str(&format!("\n[Features]\nKeys = {public}\n"));
    std::fs::write(&global, g).expect("write");
    let zone = ServerBuilder::new(&dir)
        .build_zone()
        .expect("zone from disk");
    let facts = ops::facts(&zone);
    for id in OFFICIAL_MODULES {
        assert!(
            !facts.modules.contains_key(*id),
            "the zone runs no {id}: {:?}",
            facts.modules
        );
    }
    let req = Install {
        id: "foundation.ctf".into(),
        version: version.clone(),
        bundle,
        scope: Scope::Arenas(vec!["ctf".into()]),
        settings: Default::default(),
        pack_required: false,
    };
    // resolving passes; what's left is the bases, which the bundled ctf map
    // has no regions for (an owner draws them, or the operator names them)
    if let Err(e) = ops::check(&zone, &req) {
        assert!(
            e.detail.unmet.is_empty(),
            "foundation.ctf {version} is unmet: {e:?}"
        );
        let keys: Vec<&str> = e.detail.settings.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(
            (e.code, keys),
            ("bad_settings", vec!["BaseA", "BaseB"]),
            "{e:?}"
        );
    }

    // a zone written before #261 has lua/ctf, and the same check finds it taken
    let old = dir.join("examples/lua/ctf");
    std::fs::create_dir_all(dir.join("lua")).expect("mkdir");
    std::fs::rename(&old, dir.join("lua/ctf")).expect("move");
    let zone = ServerBuilder::new(&dir)
        .build_zone()
        .expect("zone from disk");
    let e = ops::check(&zone, &req).expect_err("taken");
    assert!(
        e.detail
            .unmet
            .iter()
            .any(|u| u.kind == "module_taken" && u.name.as_deref() == Some("ctf")),
        "{e:?}"
    );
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

/// A zone written by `--init-zone` loads `fg_wz`, which its ctf arena
/// attaches: a player who enters `ctf` finds the arena's two flags on its
/// map (oss-server#478). Without the module loaded the attach finds
/// nothing and the arena has no flags.
#[test]
fn an_init_zone_has_flags_in_its_ctf_arena() {
    use oss_proto::Packet;
    use oss_proto::c2s::{self, GoArena, Login};
    use oss_proto::wire::FixedStr;
    use oss_server::modules::core as core_mod;
    use oss_server::modules::flagcore::{self, FlagState};
    use oss_server::net::Loopback;
    use oss_server::player::ClientKind;
    use oss_server::time::Ticks;

    let dir = std::env::temp_dir().join(format!("oss-init-zone-478-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    oss_server::default_zone::write_to(&dir).expect("write");
    let mut zone = ServerBuilder::new(&dir)
        .build_zone()
        .expect("zone from disk");
    assert!(
        zone.modules.loaded().any(|m| m == "fg_wz"),
        "the zone loads fg_wz"
    );
    assert!(
        zone.modules.loaded().any(|m| m == "fg_turf"),
        "the zone loads fg_turf"
    );
    // the zone password the zone made on its first start
    let passwd = std::fs::read_to_string(dir.join("conf/passwd.conf")).expect("passwd");
    let password = passwd
        .lines()
        .filter(|l| l.contains("ZonePassword") && !l.trim_start().starts_with(';'))
        .find_map(|l| l.split_once('=').map(|(_, v)| v.trim().to_owned()))
        .expect("a zone password was made");

    let mut lo = Loopback::default();
    let mut t = 0u64;
    let mut tick = |zone: &mut oss_server::zone::Zone, lo: &mut Loopback, n: u64| {
        for _ in 0..n {
            t += 1;
            zone.set_now(Ticks(t));
            oss_server::timers::run_due(zone);
            lo.collect(zone);
        }
    };
    let p = core_mod::new_connection(&mut zone, ClientKind::Vie, None).expect("slot");
    let mut buf = Vec::new();
    Login {
        kind: c2s::kind::LOGIN,
        flags: 0,
        name: FixedStr::new(b"Invented Pilot"),
        password: FixedStr::new(password.as_bytes()),
        machine_id: 1,
        connect_type: 4,
        timezone_bias: 0,
        unknown1: 0,
        client_version: 134,
        field444: 444,
        bound_ip: 0,
        permission_id: 1,
        server_ip: 0,
        bound_port: 0,
        redirect_id: 0,
        using_proxy: 0,
        unused: 0,
        cont_id: None,
    }
    .encode(&mut buf);
    zone.handle_packet(p, &buf);
    tick(&mut zone, &mut lo, 10);
    buf.clear();
    GoArena {
        ship: 0,
        x_res: 1024,
        y_res: 768,
        arena_type: -3,
        arena: FixedStr::new(b"ctf"),
        ..Default::default()
    }
    .encode(&mut buf);
    zone.handle_packet(p, &buf);
    // fg_wz's spawn timer runs every 5 seconds
    tick(&mut zone, &mut lo, 700);

    let arena = zone.players.get(p).and_then(|x| x.arena).expect("in ctf");
    assert_eq!(zone.arenas.get(arena).map(|a| a.name.as_str()), Some("ctf"));
    let on_map = (0..flagcore::flag_count(&zone, arena))
        .filter_map(|f| flagcore::get_flag(&zone, arena, f))
        .filter(|f| f.state == FlagState::OnMap)
        .count();
    assert_eq!(on_map, 2, "the ctf arena's two flags are on its map");

    // Loading both games starts neither in the public arena (oss-server#534).
    oss_server::modules::arenaman::send_to_arena(&mut zone, p, "0", (0, 0));
    tick(&mut zone, &mut lo, 700);
    let public = zone.arenas.find("0").expect("public arena");
    assert_eq!(zone.players.get(p).and_then(|x| x.arena), Some(public));
    assert!(zone.iface_in::<dyn flagcore::FlagGame>(public).is_none());
    assert_eq!(flagcore::flag_count(&zone, public), 0);
    let _ = std::fs::remove_dir_all(&dir);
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
