//! The arena view cap (`Misc:MaxViewWidth`/`MaxViewHeight`): clients with
//! different window sizes are relayed the same nearby ships under the same
//! cap, and the cap reaches them in the settings packet. Every name and
//! value here is invented for the test.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::position::{C2SPosition, S2CPosition, WeaponInfo};
use oss_proto::s2c;
use oss_proto::wire::FixedStr;

use oss_server::clientset::{S2C_SETTINGS, SETTINGS_LEN, override_key};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

const CAP: (i16, i16) = (1024, 768);

fn temp_zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-view-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: [(&str, &[u8]); 6] = [
        // no random radar share: only the screen decides who is relayed
        (
            "conf/global.conf",
            b"[Chat]\nMessageReliable = 1\n[Net]\nPositionExtraPixels = 0\n",
        ),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", b"[default]\ncmd_go = 1\n"),
        ("conf/staff.conf", b""),
        (
            "arenas/(default)/arena.conf",
            b"[General]\nMaxPlaying = 200\n",
        ),
        (
            "arenas/capped/arena.conf",
            b"[General]\nMaxPlaying = 200\n[Misc]\nMaxViewWidth = 1024\nMaxViewHeight = 768\n",
        ),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    time: u32,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let zone = ServerBuilder::new(&dir.0)
            .modules(DEFAULT_MODULES.to_vec())
            .build_zone()
            .expect("zone");
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            time: 0,
        }
    }

    fn tick(&mut self, n: u64) {
        for _ in 0..n {
            self.t += 1;
            self.zone.set_now(Ticks(self.t));
            oss_server::timers::run_due(&mut self.zone);
            self.lo.collect(&mut self.zone);
        }
    }

    /// Logs in with a `res` window, enters `arena`, takes a ship and sends
    /// one position at `at`. Returns the player and what it was sent while
    /// entering.
    fn join(&mut self, name: &str, res: (i16, i16), arena: &str, at: (i16, i16)) -> PlayerId {
        let p = core_mod::new_connection(&mut self.zone, ClientKind::Vie, None).expect("slot");
        let mut buf = Vec::new();
        Login {
            kind: c2s::kind::LOGIN,
            flags: 0,
            name: FixedStr::new(name.as_bytes()),
            password: FixedStr::new(b"x"),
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
        self.zone.handle_packet(p, &buf);
        self.tick(10);
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: res.0,
            y_res: res.1,
            arena_type: -3,
            arena: FixedStr::new(arena.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        self.zone.handle_packet(p, &[c2s::kind::SET_SHIP, 0]);
        self.tick(10);
        assert!(
            !self.zone.players.get(p).expect("player").ship.is_spec(),
            "{name} should be in a ship"
        );
        self.pos(p, at);
        self.tick(1);
        p
    }

    fn pos(&mut self, p: PlayerId, (x, y): (i16, i16)) {
        self.time += 1;
        let mut buf = Vec::new();
        C2SPosition {
            rotation: 0,
            time: self.t as u32 + self.time,
            x_speed: 0,
            y,
            checksum: 0,
            status: 0,
            x,
            y_speed: 0,
            bounty: 3,
            energy: 900,
            weapon: WeaponInfo::default(),
            extra: None,
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
    }

    /// The players whose positions `p` was sent since the last call.
    fn relayed_to(&mut self, p: PlayerId) -> BTreeSet<u16> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::POSITION))
            .map(|(d, _)| u16::from(S2CPosition::decode(&d).expect("0x28").player_id))
            .collect()
    }
}

/// Recipients sit at `HOME`; senders at these distances to the east.
const HOME: (i16, i16) = (4000, 8000);
/// 1024+768 = 1792 is the capped "screen"; 2560+1440 = 4000 the wide one's.
const DISTANCES: [i16; 4] = [500, 1700, 2500, 3800];

/// Two clients at `HOME` with a small and a large window, and a sender at
/// each distance. Returns what each of the two is relayed.
fn relay_sets(arena: &str) -> (BTreeSet<u16>, BTreeSet<u16>, Vec<u16>) {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let small = h.join("small-window", CAP, arena, HOME);
    let wide = h.join("wide-window", (2560, 1440), arena, HOME);
    let senders: Vec<PlayerId> = DISTANCES
        .iter()
        .enumerate()
        .map(|(i, d)| h.join(&format!("sender-{i}"), CAP, arena, (HOME.0 + d, HOME.1)))
        .collect();
    h.tick(5);
    h.relayed_to(small);
    h.relayed_to(wide);
    for (&s, d) in senders.iter().zip(DISTANCES) {
        h.pos(s, (HOME.0 + d, HOME.1));
    }
    h.tick(1);
    (
        h.relayed_to(small),
        h.relayed_to(wide),
        senders.iter().map(|s| s.0).collect(),
    )
}

#[test]
fn different_windows_under_the_same_cap_get_the_same_nearby_ships() {
    let (small, wide, senders) = relay_sets("capped");
    // within 1792: the first two senders, for both
    let near: BTreeSet<u16> = senders[..2].iter().copied().collect();
    assert_eq!(small, near);
    assert_eq!(wide, near, "a wider window sees no further under a cap");
}

#[test]
fn without_a_cap_the_wider_window_is_relayed_further() {
    let (small, wide, senders) = relay_sets("open");
    let near: BTreeSet<u16> = senders[..2].iter().copied().collect();
    let all: BTreeSet<u16> = senders.iter().copied().collect();
    assert_eq!(small, near);
    assert_eq!(wide, all, "ASSS behaviour when no cap is set");
}

/// The cap's two settings-packet slots, as a client receives them.
fn cap_in_settings(arena: &str) -> (u16, u16) {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    // join() leaves what was sent while entering in the mailbox
    let p = h.join("settings-reader", CAP, arena, HOME);
    let settings =
        h.lo.take(p)
            .into_iter()
            .map(|(d, _)| d)
            .find(|d| d.first() == Some(&S2C_SETTINGS) && d.len() == SETTINGS_LEN)
            .expect("a settings packet");
    let read = |section: &str, key: &str| {
        let k = override_key(section, key).expect("key");
        let at = (k.offset() / 8) as usize;
        u16::from_le_bytes([settings[at], settings[at + 1]])
    };
    (read("Misc", "MaxViewWidth"), read("Misc", "MaxViewHeight"))
}

#[test]
fn the_cap_reaches_clients_in_the_settings_packet() {
    assert_eq!(cap_in_settings("capped"), (CAP.0 as u16, CAP.1 as u16));
    assert_eq!(cap_in_settings("open"), (0, 0));
}
