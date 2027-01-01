//! Source ported from other projects keeps its licence notice where it is
//! distributed: `THIRD-PARTY-NOTICES.md` at the repository root lists every
//! source file that carries such a notice, with the notice itself, and the
//! release workflow appends that file to every download's
//! `THIRD-PARTY-NOTICES.txt` and fails if one lacks it.

use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Every `.rs` file under `dir`, as paths relative to the root with `/`.
fn rust_files(dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "target") {
                continue;
            }
            rust_files(&path, out);
        } else if path.extension().is_some_and(|x| x == "rs") {
            let rel = path
                .strip_prefix(root())
                .unwrap_or(&path)
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push((rel, path));
        }
    }
}

/// The copyright lines of the notices file.
fn copyrights(notices: &str) -> Vec<&str> {
    notices
        .lines()
        .filter(|l| l.starts_with("Copyright"))
        .collect()
}

#[test]
fn the_notices_file_holds_match_engines_mit_notice() {
    let notices = read(&root().join("THIRD-PARTY-NOTICES.md"));
    assert!(copyrights(&notices).contains(&"Copyright (c) 2026 Reclamation Labs LLC"));
    assert!(notices.contains(
        "The above copyright notice and this permission notice shall be included in all\n\
         copies or substantial portions of the Software."
    ));
    assert!(notices.contains("`crates/oss-server/src/modules/matchmaking/matcher.rs`"));
}

#[test]
fn every_source_file_with_a_ported_notice_is_listed() {
    let notices = read(&root().join("THIRD-PARTY-NOTICES.md"));
    let mut files = Vec::new();
    rust_files(&root().join("crates"), &mut files);
    let mut found = 0;
    for (rel, path) in files {
        let text = read(&path);
        for c in copyrights(&notices) {
            if text.contains(&format!("// {c}")) {
                found += 1;
                assert!(
                    notices.contains(&format!("`{rel}`")),
                    "{rel} carries \"{c}\" but THIRD-PARTY-NOTICES.md doesn't list it"
                );
            }
        }
    }
    assert!(found > 0, "matcher.rs carries the notice in its header");
    let matcher = read(&root().join("crates/oss-server/src/modules/matchmaking/matcher.rs"));
    // (built here, so this file doesn't hold the line it looks for)
    let header = ["// Copyright (c) 2026", "Reclamation Labs LLC"].join(" ");
    assert!(matcher.contains(&header));
    assert!(matcher.contains("// The above copyright notice and this permission notice"));
}

#[test]
fn every_download_gets_the_notices_file() {
    let release = read(&root().join(".github/workflows/release.yml"));
    assert!(
        release.contains("cat oss-server/THIRD-PARTY-NOTICES.md"),
        "the notices job appends the notices file to each list"
    );
    assert!(
        release.contains("name: Check every list holds the ported-source notices"),
        "and checks every list holds it"
    );
    assert!(
        release.contains("grep '^Copyright' THIRD-PARTY-NOTICES.md"),
        "and each archive is checked again as it is staged"
    );
}

#[test]
fn the_container_image_gets_the_licence_and_the_notices_file() {
    let dockerfile = read(&root().join("Dockerfile"));
    let runtime = dockerfile.split("\nFROM ").last().expect("a runtime stage");
    assert!(
        runtime.starts_with("${RUNTIME_IMAGE} AS runtime"),
        "the last stage is the runtime image"
    );
    let copied = runtime.lines().any(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        words.first() == Some(&"COPY")
            && !words.iter().any(|w| w.starts_with("--from"))
            && words.contains(&"LICENSE")
            && words.contains(&"THIRD-PARTY-NOTICES.md")
    });
    assert!(
        copied,
        "the runtime stage copies LICENSE and THIRD-PARTY-NOTICES.md from the build context"
    );
    let ignored = read(&root().join(".dockerignore"));
    for name in [
        "LICENSE",
        "THIRD-PARTY-NOTICES.md",
        "THIRD-PARTY-NOTICES*",
        "*.md",
    ] {
        assert!(
            !ignored.lines().any(|l| l.trim() == name),
            ".dockerignore leaves {name} out of the build context"
        );
    }
}
