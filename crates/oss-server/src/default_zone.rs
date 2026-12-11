//! The bundled default zone (`zone/` in the repository), compiled into the
//! binary so `oss-server` runs with no external files. See `zone/README.md`.

use std::path::Path;

use crate::config::MemSource;

/// Every file of the default zone: `(zone-relative path, contents)`.
pub const FILES: &[(&str, &[u8])] = &[
    (
        "arena-templates/default/arena.conf",
        include_bytes!("../../../zone/arena-templates/default/arena.conf"),
    ),
    (
        "arenas/(default)/arena.conf",
        include_bytes!("../../../zone/arenas/(default)/arena.conf"),
    ),
    (
        "arenas/(default)/balls.conf",
        include_bytes!("../../../zone/arenas/(default)/balls.conf"),
    ),
    (
        "arenas/(default)/flags.conf",
        include_bytes!("../../../zone/arenas/(default)/flags.conf"),
    ),
    (
        "arenas/(public)/README.public",
        include_bytes!("../../../zone/arenas/(public)/README.public"),
    ),
    (
        "arenas/ctf/arena.conf",
        include_bytes!("../../../zone/arenas/ctf/arena.conf"),
    ),
    (
        "arenas/ctf/ctf.lvl",
        include_bytes!("../../../zone/arenas/ctf/ctf.lvl"),
    ),
    (
        "arenas/escort/arena.conf",
        include_bytes!("../../../zone/arenas/escort/arena.conf"),
    ),
    (
        "arenas/escort/escort.lvl",
        include_bytes!("../../../zone/arenas/escort/escort.lvl"),
    ),
    // the LVZ's source and licence travel with it, so a zone written out
    // with --init-zone carries the attribution too
    (
        "arenas/scf/README.lvz",
        include_bytes!("../../../zone/arenas/scf/README.lvz"),
    ),
    (
        "arenas/scf/arena.conf",
        include_bytes!("../../../zone/arenas/scf/arena.conf"),
    ),
    (
        "arenas/scf/scf-demo.lvz",
        include_bytes!("../../../zone/arenas/scf/scf-demo.lvz"),
    ),
    (
        "arenas/scf/scf.lvl",
        include_bytes!("../../../zone/arenas/scf/scf.lvl"),
    ),
    (
        "conf/global.conf",
        include_bytes!("../../../zone/conf/global.conf"),
    ),
    (
        "conf/groupdef.conf",
        include_bytes!("../../../zone/conf/groupdef.conf"),
    ),
    (
        "conf/groupdef.dir/alias",
        include_bytes!("../../../zone/conf/groupdef.dir/alias"),
    ),
    (
        "conf/groupdef.dir/arenacomod",
        include_bytes!("../../../zone/conf/groupdef.dir/arenacomod"),
    ),
    (
        "conf/groupdef.dir/arenaowner",
        include_bytes!("../../../zone/conf/groupdef.dir/arenaowner"),
    ),
    (
        "conf/groupdef.dir/default",
        include_bytes!("../../../zone/conf/groupdef.dir/default"),
    ),
    (
        "conf/groupdef.dir/mod",
        include_bytes!("../../../zone/conf/groupdef.dir/mod"),
    ),
    (
        "conf/groupdef.dir/objects",
        include_bytes!("../../../zone/conf/groupdef.dir/objects"),
    ),
    (
        "conf/groupdef.dir/smod",
        include_bytes!("../../../zone/conf/groupdef.dir/smod"),
    ),
    (
        "conf/groupdef.dir/sysop",
        include_bytes!("../../../zone/conf/groupdef.dir/sysop"),
    ),
    (
        "conf/items.conf",
        include_bytes!("../../../zone/conf/items.conf"),
    ),
    (
        "conf/modules.conf",
        include_bytes!("../../../zone/conf/modules.conf"),
    ),
    (
        "conf/passwd.conf",
        include_bytes!("../../../zone/conf/passwd.conf"),
    ),
    (
        "conf/staff.conf",
        include_bytes!("../../../zone/conf/staff.conf"),
    ),
    (
        "conf/svs/cost",
        include_bytes!("../../../zone/conf/svs/cost"),
    ),
    (
        "conf/svs/misc",
        include_bytes!("../../../zone/conf/svs/misc"),
    ),
    (
        "conf/svs/prizeweights",
        include_bytes!("../../../zone/conf/svs/prizeweights"),
    ),
    (
        "conf/svs/ship-javelin",
        include_bytes!("../../../zone/conf/svs/ship-javelin"),
    ),
    (
        "conf/svs/ship-lancaster",
        include_bytes!("../../../zone/conf/svs/ship-lancaster"),
    ),
    (
        "conf/svs/ship-leviathan",
        include_bytes!("../../../zone/conf/svs/ship-leviathan"),
    ),
    (
        "conf/svs/ship-shark",
        include_bytes!("../../../zone/conf/svs/ship-shark"),
    ),
    (
        "conf/svs/ship-spider",
        include_bytes!("../../../zone/conf/svs/ship-spider"),
    ),
    (
        "conf/svs/ship-terrier",
        include_bytes!("../../../zone/conf/svs/ship-terrier"),
    ),
    (
        "conf/svs/ship-warbird",
        include_bytes!("../../../zone/conf/svs/ship-warbird"),
    ),
    (
        "conf/svs/ship-weasel",
        include_bytes!("../../../zone/conf/svs/ship-weasel"),
    ),
    (
        "conf/svs/svs.conf",
        include_bytes!("../../../zone/conf/svs/svs.conf"),
    ),
    // the base duel example module; no arena runs it by default
    (
        "lua/base-duel/README.md",
        include_bytes!("../../../examples/lua/base-duel/README.md"),
    ),
    (
        "lua/base-duel/main.lua",
        include_bytes!("../../../examples/lua/base-duel/main.lua"),
    ),
    (
        "lua/base-duel/module.toml",
        include_bytes!("../../../examples/lua/base-duel/module.toml"),
    ),
    // the capture the flag example module; no arena runs it by default
    (
        "lua/ctf/README.md",
        include_bytes!("../../../examples/lua/ctf/README.md"),
    ),
    (
        "lua/ctf/main.lua",
        include_bytes!("../../../examples/lua/ctf/main.lua"),
    ),
    (
        "lua/ctf/module.toml",
        include_bytes!("../../../examples/lua/ctf/module.toml"),
    ),
    // the Duel example module, a matchmaking mode; no arena runs it by default
    (
        "lua/duel/README.md",
        include_bytes!("../../../examples/lua/duel/README.md"),
    ),
    (
        "lua/duel/main.lua",
        include_bytes!("../../../examples/lua/duel/main.lua"),
    ),
    (
        "lua/duel/module.toml",
        include_bytes!("../../../examples/lua/duel/module.toml"),
    ),
    // the Escort example module, for the escort arena
    (
        "lua/escort/README.md",
        include_bytes!("../../../examples/lua/escort/README.md"),
    ),
    (
        "lua/escort/main.lua",
        include_bytes!("../../../examples/lua/escort/main.lua"),
    ),
    (
        "lua/escort/module.toml",
        include_bytes!("../../../examples/lua/escort/module.toml"),
    ),
    // an example Lua module for the ctf arena; it runs once the zone is
    // written out with --init-zone (Lua modules are read from disk)
    (
        "lua/flag-announcer/README.md",
        include_bytes!("../../../examples/lua/flag-announcer/README.md"),
    ),
    (
        "lua/flag-announcer/main.lua",
        include_bytes!("../../../examples/lua/flag-announcer/main.lua"),
    ),
    (
        "lua/flag-announcer/module.toml",
        include_bytes!("../../../examples/lua/flag-announcer/module.toml"),
    ),
    // the hold the base example module; no arena runs it by default
    (
        "lua/hold-base/README.md",
        include_bytes!("../../../examples/lua/hold-base/README.md"),
    ),
    (
        "lua/hold-base/main.lua",
        include_bytes!("../../../examples/lua/hold-base/main.lua"),
    ),
    (
        "lua/hold-base/module.toml",
        include_bytes!("../../../examples/lua/hold-base/module.toml"),
    ),
    // the shop example module, switched off: see its README
    (
        "lua/shop/README.md",
        include_bytes!("../../../examples/lua/shop/README.md"),
    ),
    (
        "lua/shop/main.lua",
        include_bytes!("../../../examples/lua/shop/main.lua"),
    ),
    (
        "lua/shop/module.toml",
        include_bytes!("../../../examples/lua/shop/module.toml"),
    ),
    (
        "lua/shop/scripts/bytes.lua",
        include_bytes!("../../../examples/lua/shop/scripts/bytes.lua"),
    ),
    (
        "lua/shop/scripts/catalog.lua",
        include_bytes!("../../../examples/lua/shop/scripts/catalog.lua"),
    ),
    (
        "lua/streaks/README.md",
        include_bytes!("../../../examples/lua/streaks/README.md"),
    ),
    (
        "lua/streaks/main.lua",
        include_bytes!("../../../examples/lua/streaks/main.lua"),
    ),
    (
        "lua/streaks/module.toml",
        include_bytes!("../../../examples/lua/streaks/module.toml"),
    ),
    (
        "maps/smallmap.lvl",
        include_bytes!("../../../zone/maps/smallmap.lvl"),
    ),
    ("news.txt", include_bytes!("../../../zone/news.txt")),
];

/// The default zone as an in-memory source (changes made while running,
/// e.g. `?passwd`, are not saved).
pub fn source() -> MemSource {
    MemSource::new(FILES.iter().map(|(p, d)| (*p, *d)))
}

/// The example Lua modules that the Foundation's official feature bundles
/// ship under the same module id (`foundation.ctf` runs module `ctf`, and so
/// on). A zone written by [`write_to`] gets these under `examples/lua/`, not
/// in `lua/`: a folder `lua/<id>/` is a module the zone already runs, and
/// installing the bundle would then be refused with `module_taken`.
pub const OFFICIAL_MODULES: &[&str] = &["base-duel", "ctf", "duel", "escort", "hold-base"];

/// `examples/lua/README.md` in a zone written by [`write_to`].
const EXAMPLES_README: &str = "\
# Example Lua modules

These are the example modules that the Foundation's official game modes
(Capture the flag, Hold the base, Duel, Base duel and Escort) are built
from. They are kept here, outside `lua/`, so that the zone can install
those features from the site: a folder in `lua/` with the same name is a
module the zone already runs, and the install is refused with
`module_taken`.

To run one by hand instead, without installing the feature, copy its
folder into `lua/` (for example `cp -r examples/lua/escort lua/`) and name
it in an arena's `[Lua] Modules`. Delete it from `lua/` again before
installing the feature.
";

/// Where [`write_to`] puts a file of [`FILES`]: the [`OFFICIAL_MODULES`]
/// go under `examples/lua/`, everything else where it is.
pub fn written_path(rel: &str) -> String {
    match rel.strip_prefix("lua/") {
        Some(rest) if OFFICIAL_MODULES.contains(&rest.split('/').next().unwrap_or("")) => {
            format!("examples/lua/{rest}")
        }
        _ => rel.to_owned(),
    }
}

/// Writes the default zone into `dir` (creating it). Refuses to touch a
/// directory that already has a `conf/global.conf`. The
/// [`OFFICIAL_MODULES`] go under `examples/lua/`, with a README.
pub fn write_to(dir: &Path) -> std::io::Result<()> {
    if dir.join("conf/global.conf").exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} already contains a zone", dir.display()),
        ));
    }
    let readme = [("examples/lua/README.md", EXAMPLES_README.as_bytes())];
    for (rel, data) in FILES
        .iter()
        .map(|(r, d)| (written_path(r), *d))
        .chain(readme.map(|(r, d)| (r.to_owned(), d)))
    {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, data)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every file under `dir`, relative to it, sorted.
    fn files_under(dir: &Path, skip: &[&str]) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).expect("read_dir") {
                let p = e.expect("entry").path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    let rel = p
                        .strip_prefix(dir)
                        .expect("prefix")
                        .to_string_lossy()
                        .replace('\\', "/");
                    if !skip.contains(&rel.as_str()) {
                        out.push(rel);
                    }
                }
            }
        }
        out.sort();
        out
    }

    /// The `lua/` files are the example modules in `examples/lua`.
    #[test]
    fn embedded_lua_modules_are_the_examples() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/lua");
        let embedded: Vec<String> = FILES
            .iter()
            .filter_map(|(p, _)| p.strip_prefix("lua/").map(str::to_owned))
            .collect();
        assert_eq!(
            embedded,
            files_under(&root, &[]),
            "regenerate src/default_zone.rs"
        );
    }

    /// The embedded list is exactly the `zone/` directory (minus its README),
    /// besides the `lua/` examples.
    #[test]
    fn embedded_files_match_the_zone_directory() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../zone");
        let on_disk = files_under(&root, &["README.md"]);
        let embedded: Vec<String> = FILES
            .iter()
            .filter(|(p, _)| !p.starts_with("lua/"))
            .map(|(p, _)| (*p).to_owned())
            .collect();
        assert_eq!(embedded, on_disk, "regenerate src/default_zone.rs");
    }
}
