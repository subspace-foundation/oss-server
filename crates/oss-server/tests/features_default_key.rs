//! The zone's default `[Features] Keys`: the Foundation's feature-signing
//! key (zone-link, Signatures and keys). The official voice menu bundle,
//! signed with that key, installs on a zone that sets no keys; the same
//! bundle signed with another key does not, and an operator's own list
//! replaces the default.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::features::NativeCapabilities;
use oss_server::modules::features::ops::{
    self, Bundle, FOUNDATION_KEY, Install, OpError, Scope, Who,
};
use oss_server::modules::pack_archive;
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use ring::signature::{Ed25519KeyPair, KeyPair};

const ZIP: &[u8] = include_bytes!("fixtures/features/foundation.voice-menu-1.0.0.feature.zip");
const SIG: &str = include_str!("fixtures/features/foundation.voice-menu-1.0.0.feature.sig");

struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A zone whose global.conf has `features` (a `[Features]` section, or
/// nothing), with the native `voice` capability the voice menu requires.
fn zone(features: &str) -> (TempDir, Zone) {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-default-key-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (p, data) in [
        (
            "conf/global.conf",
            format!("[Chat]\nMessageReliable = 1\n{features}"),
        ),
        (
            "conf/passwd.conf",
            "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".into(),
        ),
        ("arenas/(default)/arena.conf", String::new()),
        (
            "arenas/turf/arena.conf",
            "[General]\nMap = turf.lvl\n".into(),
        ),
    ] {
        let p = dir.join(p);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("dir");
        std::fs::write(p, data).expect("write");
    }
    let mut zone = ServerBuilder::new(&dir)
        .modules(
            DEFAULT_MODULES
                .iter()
                .copied()
                .chain(["extension", "features", "lua"]),
        )
        .build_zone()
        .expect("zone");
    zone.res
        .insert(NativeCapabilities(BTreeMap::from([("voice".into(), 1)])));
    (TempDir(dir), zone)
}

/// Installs the voice menu into `turf` with `signature`.
fn install(zone: &mut Zone, signature: &str) -> Result<(), OpError> {
    let got: Arc<Mutex<Option<Result<(), OpError>>>> = Arc::default();
    let g = got.clone();
    ops::install(
        zone,
        Who::default(),
        Install {
            id: "foundation.voice-menu".into(),
            version: "1.0.0".into(),
            bundle: Bundle {
                bytes: ZIP.to_vec(),
                sha256: pack_archive::hex(&pack_archive::sha256(ZIP)),
                signature: signature.into(),
            },
            scope: Scope::Arenas(vec!["turf".into()]),
            settings: BTreeMap::new(),
            pack_required: false,
        },
        Box::new(move |_z, r| *g.lock().expect("lock") = Some(r.map(|_| ()))),
    );
    for t in 1..=1500 {
        if let Some(r) = got.lock().expect("lock").take() {
            return r;
        }
        zone.set_now(Ticks(t));
        oss_server::timers::run_due(zone);
    }
    panic!("the install never answered");
}

/// The voice menu bundle signed with a key that is not the Foundation's.
fn signed_by_another_key() -> (String, String) {
    let key = Ed25519KeyPair::from_seed_unchecked(&[7u8; 32]).expect("seed");
    let h = pack_archive::hex(&pack_archive::sha256(ZIP));
    let sig = key.sign(format!("feature-bundle/1 sign\n{h}\n").as_bytes());
    let public = pack_archive::hex(key.public_key().as_ref());
    (
        format!(
            "feature-bundle-signature 1\nkey {public}\nsig {}\n",
            pack_archive::hex(sig.as_ref())
        ),
        public,
    )
}

#[test]
fn the_fixture_is_signed_with_the_foundation_key() {
    assert!(SIG.contains(&format!("\nkey {FOUNDATION_KEY}\n")), "{SIG}");
}

#[test]
fn a_zone_that_sets_no_keys_trusts_the_foundation_key() {
    let (_d, zone) = zone("");
    let want = ops::trusted_keys(&zone);
    assert_eq!(want.len(), 1);
    assert_eq!(pack_archive::hex(&want[0]), FOUNDATION_KEY);
}

#[test]
fn a_foundation_signed_bundle_installs_with_the_default_keys() {
    let (dir, mut zone) = zone("");
    install(&mut zone, SIG).expect("installed");
    let arena = std::fs::read_to_string(dir.0.join("arenas/turf/arena.conf")).expect("arena");
    assert!(
        arena.contains("Packs:Optional = foundation.voice-menu 1.0.0"),
        "{arena}"
    );
}

#[test]
fn a_bundle_signed_with_another_key_is_refused_with_the_default_keys() {
    let (dir, mut zone) = zone("");
    let (sig, _) = signed_by_another_key();
    let e = install(&mut zone, &sig).expect_err("refused");
    assert_eq!(e.code, "signature_rejected", "{e:?}");
    assert!(
        !dir.0.join("features/foundation.voice-menu").exists(),
        "nothing installed"
    );
}

#[test]
fn an_operators_list_replaces_the_default() {
    let (sig, other) = signed_by_another_key();
    // only their own key: the Foundation's bundle is refused, theirs installs
    let (_d, mut zone) = self::zone(&format!("[Features]\nKeys = {}\n", other.to_uppercase()));
    assert_eq!(
        install(&mut zone, SIG).expect_err("refused").code,
        "signature_rejected"
    );
    install(&mut zone, &sig).expect("their own key");
    // both, comma-separated
    let (_d, mut zone) = self::zone(&format!("[Features]\nKeys = {other}, {FOUNDATION_KEY}\n"));
    install(&mut zone, SIG).expect("the Foundation's key, listed");
    // an empty list trusts no one
    let (_d, mut zone) = self::zone("[Features]\nKeys =\n");
    assert!(ops::trusted_keys(&zone).is_empty());
    assert_eq!(
        install(&mut zone, SIG).expect_err("refused").code,
        "signature_rejected"
    );
}

#[test]
fn the_example_zone_lists_the_foundation_key() {
    let conf = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../zone/conf/global.conf"
    ))
    .expect("zone/conf/global.conf");
    let line = conf
        .lines()
        .find(|l| l.trim_start().starts_with("Keys"))
        .expect("a Keys line");
    assert_eq!(line.split('=').nth(1).map(str::trim), Some(FOUNDATION_KEY));
}
