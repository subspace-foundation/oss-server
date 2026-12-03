//! Batched positions (S2C `0x39`/`0x3A`): a client that advertises
//! `BATCH_POSITIONS` at login gets plain updates batched once per tick, and
//! a client that doesn't (Continuum, SubSpace) keeps getting `0x28`/`0x05`.
//! Every name and value here is invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login, client_features};
use oss_proto::position::{C2SPosition, S2CPosition, S2CWeapon, WeaponInfo, status, weapon_type};
use oss_proto::s2c::{self, BatchedLargePositions, BatchedSmallPositions};
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::game::BATCH_MAX_BYTES;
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

fn temp_zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-batch-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: [(&str, &[u8]); 6] = [
        ("conf/global.conf", b"[Chat]\nMessageReliable = 1\n"),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", b"[default]\ncmd_go = 1\n"),
        ("conf/staff.conf", b""),
        (
            "arenas/(default)/arena.conf",
            b"[Misc]\nSeeEnergy = 0\nSpecSeeEnergy = 0\n[General]\nMaxPlaying = 200\n",
        ),
        // everyone sees everyone's energy here: an energy tail can't be batched
        (
            "arenas/energy/arena.conf",
            b"[Misc]\nSeeEnergy = 1\n[General]\nMaxPlaying = 200\n",
        ),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

const BATCH: u16 = client_features::BATCH_POSITIONS;

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    /// the `time` of each player's last position, so the next is newer
    sent: std::collections::HashMap<PlayerId, u32>,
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
            sent: Default::default(),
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

    /// Logs in advertising `features`, enters `arena` and takes ship 1.
    fn join(&mut self, name: &str, features: u16, arena: &str) -> PlayerId {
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
            field444: (i32::from(features) << 16) | 444,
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
        assert_eq!(
            self.zone.players.get(p).expect("player").client_features,
            features
        );
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -3,
            arena: FixedStr::new(arena.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        self.zone.handle_packet(p, &[c2s::kind::SET_SHIP, 0]);
        self.tick(10);
        let pl = self.zone.players.get(p).expect("player");
        assert!(!pl.ship.is_spec(), "{name} should be in a ship");
        // a player is shown what is near its own position: send one
        self.pos(p, |_| {});
        self.tick(1);
        p
    }

    /// Sends a position from `p` without ticking.
    fn pos(&mut self, p: PlayerId, f: impl FnOnce(&mut C2SPosition)) {
        let time = self
            .sent
            .get(&p)
            .map_or(self.t as u32, |t| t + 1)
            .max(self.t as u32);
        self.sent.insert(p, time);
        let mut c = C2SPosition {
            rotation: 7,
            time,
            x_speed: -150,
            y: 8100,
            checksum: 0,
            status: 0,
            x: 8000 + p.0 as i16,
            y_speed: 220,
            bounty: 5,
            energy: 900,
            weapon: WeaponInfo::default(),
            extra: None,
        };
        f(&mut c);
        let mut buf = Vec::new();
        c.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
    }

    /// Position packets `p` was sent since the last call, by type.
    fn got(&mut self, p: PlayerId) -> Got {
        let mut g = Got::default();
        for (d, _) in self.lo.take(p) {
            match d.first().copied() {
                Some(s2c::kind::POSITION) => {
                    g.plain.push(S2CPosition::decode(&d).expect("0x28"));
                }
                Some(s2c::kind::WEAPON) => {
                    g.weapon.push(S2CWeapon::decode(&d).expect("0x05"));
                }
                Some(s2c::kind::BATCHED_SMALL_POSITION) => {
                    assert!(d.len() <= BATCH_MAX_BYTES);
                    g.small
                        .push(BatchedSmallPositions::decode(&d).expect("0x39"));
                }
                Some(s2c::kind::BATCHED_LARGE_POSITION) => {
                    assert!(d.len() <= BATCH_MAX_BYTES);
                    g.large
                        .push(BatchedLargePositions::decode(&d).expect("0x3A"));
                }
                _ => {}
            }
        }
        g
    }
}

#[derive(Default, Debug)]
struct Got {
    plain: Vec<S2CPosition>,
    weapon: Vec<S2CWeapon>,
    small: Vec<BatchedSmallPositions>,
    large: Vec<BatchedLargePositions>,
}

impl Got {
    fn batched(&self) -> usize {
        self.small.iter().map(|b| b.entries.len()).sum::<usize>()
            + self.large.iter().map(|b| b.entries.len()).sum::<usize>()
    }
}

#[test]
fn a_batching_client_gets_batches_and_a_legacy_client_gets_0x28() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let sender = h.join("sender-one", 0, "batch");
    let batcher = h.join("batch-pilot", BATCH, "batch");
    let legacy = h.join("legacy-pilot", 0, "batch");
    h.tick(5);
    for p in [sender, batcher, legacy] {
        h.got(p);
    }

    // the batcher hasn't seen this bounty yet: a full packet first
    h.pos(sender, |_| {});
    h.tick(1);
    let g = h.got(batcher);
    assert_eq!(g.plain.len(), 1, "{g:?}");
    assert_eq!(g.batched(), 0);
    assert_eq!(h.got(legacy).plain.len(), 1);

    // then a batch, sent with the next tick
    h.pos(sender, |c| c.x = 8123);
    h.tick(1);
    let g = h.got(batcher);
    assert!(g.plain.is_empty() && g.weapon.is_empty(), "{g:?}");
    let [b] = &g.small[..] else {
        panic!("expected one 0x39, got {g:?}");
    };
    let [e] = &b.entries[..] else {
        panic!("expected one entry, got {b:?}");
    };
    assert_eq!(u16::from(e.pid), sender.0);
    assert_eq!((e.motion.x, e.motion.y), (8123, 8100));
    assert_eq!((e.motion.x_speed, e.motion.y_speed), (-150, 220));
    assert_eq!(e.motion.rotation, 7);
    assert_eq!(
        e.motion.time,
        (h.t - 1) as u16 & 0x3FF,
        "stamped when relayed"
    );

    // the legacy client got the same update as 0x28 and nothing batched
    let g = h.got(legacy);
    assert_eq!(g.batched(), 0);
    let [p] = &g.plain[..] else {
        panic!("expected one 0x28, got {g:?}");
    };
    assert_eq!((p.x, p.y, p.x_speed, p.y_speed), (8123, 8100, -150, 220));
}

#[test]
fn updates_from_several_players_share_a_packet_and_only_the_newest_is_kept() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let senders: Vec<PlayerId> = (0..3)
        .map(|i| h.join(&format!("sender-{i}"), 0, "batch"))
        .collect();
    let batcher = h.join("batch-pilot", BATCH, "batch");
    for &s in &senders {
        h.pos(s, |_| {});
    }
    h.tick(1);
    h.got(batcher);

    for &s in &senders {
        h.pos(s, |c| c.y = 8200);
    }
    // a second update from the first sender in the same tick replaces its first
    h.pos(senders[0], |c| c.y = 8300);
    h.tick(1);
    let g = h.got(batcher);
    let [b] = &g.small[..] else {
        panic!("expected one 0x39, got {g:?}");
    };
    assert_eq!(b.entries.len(), 3, "{b:?}");
    let first = b
        .entries
        .iter()
        .find(|e| u16::from(e.pid) == senders[0].0)
        .expect("entry");
    assert_eq!(first.motion.y, 8300);
}

#[test]
fn weapons_bounty_changes_and_wide_fields_go_out_in_full() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let sender = h.join("sender-one", 0, "batch");
    let batcher = h.join("batch-pilot", BATCH, "batch");
    h.pos(sender, |_| {});
    h.tick(1);
    h.got(batcher);

    // a weapon: 0x05
    h.pos(sender, |c| c.weapon.set_kind(weapon_type::BULLET));
    h.tick(1);
    let g = h.got(batcher);
    assert_eq!((g.weapon.len(), g.batched()), (1, 0), "{g:?}");

    // a new bounty: 0x28 carries it, then batches resume
    h.pos(sender, |c| c.bounty = 6);
    h.tick(1);
    let g = h.got(batcher);
    assert_eq!((g.plain.len(), g.batched()), (1, 0), "{g:?}");
    assert_eq!(g.plain[0].bounty, 6);
    h.pos(sender, |c| c.bounty = 6);
    h.tick(1);
    assert_eq!(h.got(batcher).batched(), 1);

    // a velocity the entry can't hold
    h.pos(sender, |c| {
        c.bounty = 6;
        c.x_speed = 9000;
    });
    h.tick(1);
    let g = h.got(batcher);
    assert_eq!((g.plain.len(), g.batched()), (1, 0), "{g:?}");

    // a flash is sent reliably: never batched
    h.pos(sender, |c| {
        c.bounty = 6;
        c.status = status::FLASH;
    });
    h.tick(1);
    let g = h.got(batcher);
    assert_eq!((g.plain.len(), g.batched()), (1, 0), "{g:?}");
}

#[test]
fn status_bits_use_the_large_form() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let sender = h.join("sender-one", 0, "batch");
    let batcher = h.join("batch-pilot", BATCH, "batch");
    h.pos(sender, |_| {});
    h.tick(1);
    h.got(batcher);

    h.pos(sender, |c| c.status = status::STEALTH | status::CLOAK);
    h.tick(1);
    let g = h.got(batcher);
    assert!(g.small.is_empty(), "{g:?}");
    let [b] = &g.large[..] else {
        panic!("expected one 0x3A, got {g:?}");
    };
    assert_eq!(b.entries[0].pid, sender.0);
    assert_eq!(b.entries[0].status, status::STEALTH | status::CLOAK);
}

#[test]
fn a_ship_change_makes_the_next_update_full_again() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let sender = h.join("sender-one", 0, "batch");
    let batcher = h.join("batch-pilot", BATCH, "batch");
    h.pos(sender, |_| {});
    h.tick(1);
    h.pos(sender, |_| {});
    h.tick(1);
    assert_eq!(h.got(batcher).batched(), 1);

    // queued, then the sender changes ship before the flush: the client
    // drops the position, so the queued entry is dropped as well
    h.pos(sender, |_| {});
    h.zone.handle_packet(sender, &[c2s::kind::SET_SHIP, 2]);
    h.tick(1);
    assert_eq!(h.got(batcher).batched(), 0);
    h.pos(sender, |_| {});
    h.tick(1);
    let g = h.got(batcher);
    assert_eq!((g.plain.len(), g.batched()), (1, 0), "{g:?}");
}

#[test]
fn an_energy_tail_is_never_batched() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let sender = h.join("sender-one", 0, "energy");
    let batcher = h.join("batch-pilot", BATCH, "energy");
    for _ in 0..3 {
        h.pos(sender, |_| {});
        h.tick(1);
    }
    let g = h.got(batcher);
    assert_eq!((g.plain.len(), g.batched()), (3, 0), "{g:?}");
    assert!(
        g.plain
            .iter()
            .all(|p| p.tail != oss_proto::position::PositionTail::None)
    );
}

#[test]
fn a_crowd_is_split_into_packets_that_fit() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let senders: Vec<PlayerId> = (0..60)
        .map(|i| h.join(&format!("crowd-{i:02}"), 0, "batch"))
        .collect();
    let batcher = h.join("batch-pilot", BATCH, "batch");
    for &s in &senders {
        h.pos(s, |_| {});
    }
    h.tick(1);
    h.got(batcher);
    for &s in &senders {
        h.pos(s, |_| {});
    }
    h.tick(1);
    let g = h.got(batcher);
    assert_eq!(g.batched(), senders.len(), "{g:?}");
    assert!(g.small.len() >= 2, "60 entries don't fit one packet");
}

#[test]
fn a_known_bounty_is_refreshed_by_a_full_packet_now_and_then() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let sender = h.join("sender-one", 0, "batch");
    let batcher = h.join("batch-pilot", BATCH, "batch");
    h.pos(sender, |_| {});
    h.tick(1);
    h.got(batcher);
    // batched until the refresh interval is up...
    let refresh = u64::from(oss_server::modules::game::BOUNTY_REFRESH_TICKS);
    let mut full = 0;
    let mut batched = 0;
    for _ in 0..refresh / 10 - 1 {
        h.tick(9);
        h.pos(sender, |_| {});
        h.tick(1);
        let g = h.got(batcher);
        full += g.plain.len();
        batched += g.batched();
    }
    assert_eq!((full, batched), (0, (refresh / 10 - 1) as usize));
    // ...then a full packet, in case the one that taught it was lost
    h.tick(10);
    h.pos(sender, |_| {});
    h.tick(1);
    let g = h.got(batcher);
    assert_eq!((g.plain.len(), g.batched()), (1, 0), "{g:?}");
}
