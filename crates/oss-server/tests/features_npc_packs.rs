//! NPC packs in feature bundles (feature-bundle 0.9.0), beyond the vendored
//! `feature-bundle/npc.json` vectors: an installed pack's unpacked files
//! check again as its archive did, a bundle's module may be written for a
//! newer server API than the zone's, and the module manifest's NPC fields.

use std::path::PathBuf;

use oss_server::lua::settings;
use oss_server::modules::features::bundle;

fn fixture(name: &str) -> Vec<u8> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/vectors/extensions/fixtures/feature-bundle")
        .join(name);
    std::fs::read(p).expect("fixture")
}

#[test]
fn an_unpacked_npc_pack_checks_again_as_its_archive_did() {
    for name in ["npc-data-only.feature.zip", "npc-npc-pack.feature.zip"] {
        let bytes = fixture(name);
        let from_zip = bundle::check_feature(&bytes).expect(name);
        // an installed bundle's unpacked folder holds the archive's files
        let again =
            bundle::check_files(from_zip.files.clone(), from_zip.archive_sha256).expect(name);
        assert!(from_zip.npc_pack.is_some(), "{name}");
        assert_eq!(again.npc_pack, from_zip.npc_pack, "{name}");
        assert_eq!(again.feature, from_zip.feature, "{name}");
    }
}

#[test]
fn a_data_only_pack_has_no_module_and_lists_its_npcs() {
    let b = bundle::check_feature(&fixture("npc-data-only.feature.zip")).expect("valid");
    assert!(b.module.is_none());
    assert!(b.feature.is_npc_pack());
    let n = b.npc_pack.expect("npc pack");
    assert!(!n.hooks);
    assert_eq!(n.npcs, ["drone"]);
}

#[test]
fn an_unpacked_pack_with_a_broken_npc_file_is_refused_again() {
    let mut files = bundle::check_feature(&fixture("npc-data-only.feature.zip"))
        .expect("valid")
        .files;
    let npc = files
        .keys()
        .find(|p| p.starts_with("server/npcs/"))
        .cloned()
        .expect("an NPC file");
    files.insert(npc.clone(), b"id = \"drone\"\n[stats]\nhp = 0\n".to_vec());
    let e = bundle::check_files(files, [0; 32]).expect_err("broken");
    assert_eq!(e.code, "npc_pack_invalid");
    assert_eq!(e.at.as_deref(), Some(npc.as_str()));
    assert!(e.inner.is_some());
}

const NEWER: &str = "id = \"rift\"\nname = \"Rift\"\nversion = \"1.0.0\"\napi = \"0.99.0\"\n";

#[test]
fn a_bundle_module_may_name_a_newer_api_than_this_server() {
    assert!(settings::parse_manifest(NEWER).is_err());
    let m = settings::parse_manifest_any_api(NEWER).expect("any api");
    assert_eq!(m.api, "0.99.0");
}

#[test]
fn the_module_manifest_npc_fields() {
    let f = settings::npc_fields(NEWER).expect("defaults");
    assert_eq!(
        f,
        settings::NpcFields {
            npc: false,
            npcs: Vec::new(),
            npc_access: vec!["spawn".into()],
        }
    );
    let f = settings::npc_fields(&format!(
        "{NEWER}npc = true\nnpcs = [\"example.npc-rift\"]\nnpc_access = [\"quests\", \"rewards\"]\n"
    ))
    .expect("set");
    assert!(f.npc);
    assert_eq!(f.npcs, ["example.npc-rift"]);
    assert_eq!(f.npc_access, ["quests", "rewards"]);
    for bad in [
        "npc = 1\n",
        "npcs = \"example.npc-rift\"\n",
        "npcs = [\"Not An Id\"]\n",
        "npcs = [\"a.b\", \"a.b\"]\n",
        "npc_access = [\"everything\"]\n",
        "npc_access = [\"spawn\", \"spawn\"]\n",
    ] {
        assert!(
            settings::npc_fields(&format!("{NEWER}{bad}")).is_err(),
            "{bad}"
        );
    }
    let many: Vec<String> = (0..17).map(|i| format!("\"p{i}\"")).collect();
    assert!(settings::npc_fields(&format!("{NEWER}npcs = [{}]\n", many.join(", "))).is_err());
}

/// The data-only pack's files with `path`'s text replaced by `bytes`.
fn data_only_with(path: &str, bytes: &[u8]) -> bundle::Problem {
    let mut files = bundle::check_feature(&fixture("npc-data-only.feature.zip"))
        .expect("valid")
        .files;
    files.insert(path.to_string(), bytes.to_vec());
    bundle::check_files(files, [0; 32]).expect_err("refused")
}

#[test]
fn an_npc_file_that_is_not_utf8_is_refused() {
    let e = data_only_with("server/npcs/drone.npc.toml", b"id = \"dr\xffone\"\n");
    assert_eq!(e.code, "npc_pack_invalid");
    assert_eq!(e.at.as_deref(), Some("server/npcs/drone.npc.toml"));
    assert_eq!(e.inner, Some("toml_syntax"));
    assert_eq!(
        e.message,
        "server/npcs/drone.npc.toml is not a valid NPC pack file: server/npcs/drone.npc.toml is not valid TOML."
    );
}

#[test]
fn a_rewards_file_that_is_not_utf8_is_refused_not_skipped() {
    // its banner is unlisted, so a skipped file would hide banners_not_used
    let e = data_only_with(
        "server/rewards.toml",
        b"# \xff\nuses_banners = [\"example.banners-rift\"]\n",
    );
    assert_eq!(e.code, "npc_pack_invalid");
    assert_eq!(e.at.as_deref(), Some("server/rewards.toml"));
}

#[test]
fn an_owner_mismatch_comes_before_npc_kind_mismatch() {
    // two faults in a pack with hooks: its module loses npc = true (11.8),
    // and [owner] names a setting the module lacks (11.6), checked first
    let mut files = bundle::check_feature(&fixture("npc-npc-pack.feature.zip"))
        .expect("valid")
        .files;
    let text = |files: &std::collections::BTreeMap<String, Vec<u8>>, p: &str| {
        String::from_utf8(files[p].clone()).expect("utf-8")
    };
    let module = text(&files, "server/module.toml");
    assert!(module.contains("npc = true"), "{module}");
    files.insert(
        "server/module.toml".into(),
        module.replace("npc = true", "npc = false").into_bytes(),
    );
    let only_npc = bundle::check_files(files.clone(), [0; 32]).expect_err("refused");
    assert_eq!(only_npc.code, "npc_kind_mismatch");
    let feature = text(&files, "feature.toml");
    files.insert(
        "feature.toml".into(),
        format!("{feature}\n[owner.settings]\nNoSuchSetting = {{}}\n").into_bytes(),
    );
    let e = bundle::check_files(files, [0; 32]).expect_err("refused");
    assert_eq!(e.code, "owner_mismatch", "{e:?}");
}
