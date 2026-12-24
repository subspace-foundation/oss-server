//! Owner settings over several keys in a real zone's `global.conf`
//! (zone-link 0.31.0, "Several keys"): `[Arenas] OwnerSettings`, then
//! `OwnerSettings2` to `OwnerSettings16`, read through the zone's own
//! configuration into one list, with a warning for each key or entry the
//! zone skips.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaown;
use oss_server::runtime::ServerBuilder;
use oss_server::zone::Zone;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct T {
    zone: Zone,
    dir: PathBuf,
}

impl Drop for T {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A zone whose `[Arenas]` section is `arenas`.
fn zone(arenas: &str) -> T {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("owner-settings-keys-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let w = |p: &str, data: &str| {
        let p = dir.join(p);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    };
    w(
        "conf/global.conf",
        &format!("[Directory]\nName = Invented Zone\n[Arenas]\nOwnerWrites = settings\n{arenas}\n"),
    );
    w(
        "conf/passwd.conf",
        "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
    );
    w("arenas/(default)/arena.conf", "[Lua]\nModules =\n");
    let zone = ServerBuilder::new(&dir)
        .modules(DEFAULT_MODULES.iter().copied().chain(["arenaown"]))
        .build_zone()
        .expect("zone");
    T { zone, dir }
}

/// The owner settings as `section:key`, in order, and the warnings.
fn read(t: &T) -> (Vec<String>, Vec<String>) {
    let (p, warn) = arenaown::owner_policy(&t.zone);
    let names = p
        .settings
        .iter()
        .map(|s| format!("{}:{}", s.section, s.key))
        .collect();
    (names, warn)
}

#[test]
fn the_keys_are_joined_in_order_through_the_zones_configuration() {
    let t = zone(
        "OwnerSettings = Misc:GreetMessage text 40\n\
         OwnerSettings2 =\n\
         OwnerSettings3 = Ship1:InitialSpeed int 0 5000, ship1:initialspeed int 0 9, all\n\
         OwnerSettings4 = Flag:FlagDropOnDeath bool\n\
         OwnerSettings6 = Soccer:Mode choice 0|1|2\n\
         OwnerSettings1 = Misc:BannerPoints int 0 9\n\
         OwnerSettings17 = Misc:BannerPoints int 0 9\n\
         OwnerSettings100 = Misc:BannerPoints int 0 9\n\
         OwnerSettings02 = Misc:BannerPoints int 0 9",
    );
    let (names, warn) = read(&t);
    assert_eq!(
        names,
        [
            "Misc:GreetMessage",
            "Ship1:InitialSpeed",
            "Flag:FlagDropOnDeath"
        ],
        "{warn:?}"
    );
    let has = |s: &str| warn.iter().any(|w| w.contains(s));
    assert_eq!(warn.len(), 7, "{warn:?}");
    // any key above 16 is named, whatever its number, and one not written
    // plainly is never read either
    assert!(has("OwnerSettings100 is never read"), "{warn:?}");
    assert!(has("OwnerSettings02 is never read"), "{warn:?}");
    assert!(
        has("OwnerSettings6 is not read: OwnerSettings5 is absent"),
        "{warn:?}"
    );
    assert!(has("OwnerSettings1 is never read"), "{warn:?}");
    assert!(has("OwnerSettings17 is never read"), "{warn:?}");
    assert!(
        has("OwnerSettings3 entry \"ship1:initialspeed int 0 9\" repeats"),
        "{warn:?}"
    );
    assert!(
        has("OwnerSettings3 entry \"all\": all is read only"),
        "{warn:?}"
    );
}

#[test]
fn with_owner_settings_absent_no_later_key_is_read() {
    let t = zone("OwnerSettings2 = Misc:GreetMessage text 40");
    let (names, warn) = read(&t);
    assert!(names.is_empty(), "{names:?}");
    assert_eq!(warn.len(), 1, "{warn:?}");
    assert!(
        warn[0].contains("OwnerSettings2 is not read: OwnerSettings is absent"),
        "{warn:?}"
    );
}

#[test]
fn every_key_up_to_sixteen_is_read() {
    let mut arenas = "OwnerSettings = Misc:GreetMessage text 40\n".to_owned();
    for n in 2..=15 {
        arenas.push_str(&format!("OwnerSettings{n} =\n"));
    }
    arenas.push_str("OwnerSettings16 = Ship1:InitialSpeed int 0 5000");
    let t = zone(&arenas);
    let (names, warn) = read(&t);
    assert_eq!(
        names,
        ["Misc:GreetMessage", "Ship1:InitialSpeed"],
        "{warn:?}"
    );
    assert!(warn.is_empty(), "{warn:?}");
}
