//! Extended positions (`POS_EXT`): a client granted `positions_ext` gets
//! every relayed position as `POS_EXT` records, batched per tick into frames
//! within its frame limit, and never S2C `0x28`, `0x05`, `0x39` or `0x3A`;
//! everyone else keeps the original packets. Every name and value here is
//! invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login, client_features};
use oss_proto::ext::pos::{PosExt, PosRecord};
use oss_proto::ext::{self, Capabilities, Caps, CapsAck, Frame, Message, Via};
use oss_proto::position::{C2SPosition, S2CPosition, S2CWeapon, WeaponInfo, weapon_type};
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

const GLOBAL: &[u8] = b"[Chat]\nMessageReliable = 1\n";
const BATCH: u16 = client_features::BATCH_POSITIONS;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn temp_zone(global: &[u8]) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-posext-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: [(&str, &[u8]); 6] = [
        ("conf/global.conf", global),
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

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    /// the `time` of each player's last position, so the next is newer
    sent: std::collections::HashMap<PlayerId, u32>,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.push("extension");
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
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

    /// Logs in advertising `features`, sends `CAPS` offering `positions_ext`
    /// if `posext`, enters `arena` and takes ship 1.
    fn join(&mut self, name: &str, features: u16, posext: bool, arena: &str) -> PlayerId {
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
        if posext {
            self.caps(p, true);
        }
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
                Some(ext::TYPE) => match Frame::decode(&d, Via::DATAGRAM) {
                    Ok(Frame {
                        message: Message::PosExt(m),
                        pack_idx,
                        ..
                    }) => {
                        assert_eq!(pack_idx, ext::CONTROL, "a control message");
                        assert!(d.len() <= ext::DEFAULT_FRAME_LIMIT, "{} bytes", d.len());
                        g.frames += 1;
                        g.posext.push(m);
                    }
                    Ok(Frame {
                        message: Message::CapsAck(a),
                        ..
                    }) => g.acks.push(a),
                    other => panic!("unexpected extension frame {other:?}"),
                },
                _ => {}
            }
        }
        g
    }

    /// Sends `CAPS`, offering `positions_ext` or not.
    fn caps(&mut self, p: PlayerId, positions_ext: bool) {
        let f = Frame::control(Message::Caps(Caps {
            ext_protocol: 1,
            api_version: 1,
            caps: Capabilities {
                positions_ext,
                ..Capabilities::default()
            },
            packs: vec![],
        }));
        let bytes = f.encode(Via::DATAGRAM).expect("encode CAPS");
        self.zone.handle_packet(p, &bytes);
        self.tick(1);
    }
}

#[derive(Default, Debug)]
struct Got {
    plain: Vec<S2CPosition>,
    weapon: Vec<S2CWeapon>,
    small: Vec<BatchedSmallPositions>,
    large: Vec<BatchedLargePositions>,
    posext: Vec<PosExt>,
    frames: usize,
    acks: Vec<CapsAck>,
}

impl Got {
    /// Any original position packet at all.
    fn originals(&self) -> usize {
        self.plain.len() + self.weapon.len() + self.small.len() + self.large.len()
    }

    fn records(&self) -> Vec<&PosRecord> {
        self.posext.iter().flat_map(|m| &m.records).collect()
    }
}

#[test]
fn a_granted_peer_gets_pos_ext_and_a_classic_peer_gets_0x28() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let sender = h.join("sender-one", 0, false, "posext");
    let classic = h.join("classic-pilot", 0, false, "posext");
    let granted = h.join("ext-pilot", 0, true, "posext");
    h.tick(5);
    for p in [sender, classic, granted] {
        h.got(p);
    }

    h.pos(sender, |c| c.x = 8123);
    let sent_at = h.t as u32;
    h.tick(1);
    let g = h.got(granted);
    assert_eq!(g.originals(), 0, "{g:?}");
    let [r] = &g.records()[..] else {
        panic!("expected one record, got {g:?}");
    };
    assert_eq!(r.pid, sender.0);
    assert_eq!((r.x, r.y), (8123 * 256, 8100 * 256), "pixels x 256");
    assert_eq!((r.vx, r.vy), (-150, 220));
    assert_eq!((r.rotation, r.status, r.bounty), (7, 0, 5));
    assert_eq!(
        r.time(g.posext[0].base_time),
        sent_at,
        "stamped when relayed"
    );
    assert!(r.latency.is_some(), "the latency the original carries");
    assert_eq!(
        (r.energy, r.extra, r.weapon),
        (None, None, None),
        "no tail: SeeEnergy is off"
    );

    let g = h.got(classic);
    assert!(g.posext.is_empty());
    let [p] = &g.plain[..] else {
        panic!("expected one 0x28, got {g:?}");
    };
    assert_eq!((p.x, p.y, p.x_speed, p.y_speed), (8123, 8100, -150, 220));
}

#[test]
fn the_grant_is_in_caps_ack_only_when_offered() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let offered = h.join("ext-pilot", 0, false, "posext");
    h.got(offered);
    h.caps(offered, true);
    let g = h.got(offered);
    assert_eq!(g.acks.len(), 1);
    assert!(g.acks[0].caps.positions_ext);

    let not_offered = h.join("other-pilot", 0, false, "posext");
    h.got(not_offered);
    h.caps(not_offered, false);
    let g = h.got(not_offered);
    assert_eq!(g.acks.len(), 1);
    assert_eq!(g.acks[0].caps, Capabilities::default());

    // and that peer keeps getting the original packets
    h.got(offered);
    h.pos(offered, |_| {});
    h.tick(1);
    let g = h.got(not_offered);
    assert_eq!((g.plain.len(), g.posext.len()), (1, 0), "{g:?}");
}

#[test]
fn the_grant_can_be_switched_off() {
    let dir = temp_zone(b"[Chat]\nMessageReliable = 1\n[Extensions]\nPositionsExt = 0\n");
    let mut h = H::new(&dir);
    let sender = h.join("sender-one", 0, false, "posext");
    let p = h.join("ext-pilot", 0, false, "posext");
    h.got(p);
    h.caps(p, true);
    let g = h.got(p);
    assert_eq!(g.acks.len(), 1);
    assert!(!g.acks[0].caps.positions_ext);
    h.pos(sender, |_| {});
    h.tick(1);
    let g = h.got(p);
    assert_eq!((g.plain.len(), g.posext.len()), (1, 0), "{g:?}");
}

#[test]
fn after_the_grant_no_original_packet_is_sent() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let sender = h.join("sender-one", 0, false, "posext");
    // it also asked for batched positions: POS_EXT wins
    let p = h.join("ext-pilot", BATCH, false, "posext");
    h.pos(sender, |_| {});
    h.tick(1);
    let g = h.got(p);
    assert_eq!(g.plain.len(), 1, "before CAPS, the original packets: {g:?}");

    h.caps(p, true);
    h.got(p);
    // plain updates (batchable before), a weapon, a bounty over 255, a flash
    h.pos(sender, |_| {});
    h.tick(1);
    h.pos(sender, |c| c.x = 8010);
    h.tick(1);
    h.pos(sender, |c| c.weapon.set_kind(weapon_type::BULLET));
    h.tick(1);
    h.pos(sender, |c| c.bounty = 300);
    h.tick(1);
    h.pos(sender, |c| c.status = oss_proto::position::status::FLASH);
    h.tick(1);
    let g = h.got(p);
    assert_eq!(g.originals(), 0, "{g:?}");
    assert_eq!(g.records().len(), 5, "{g:?}");
}

#[test]
fn a_weapon_carries_the_weapon_word_and_a_wide_bounty_needs_none() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let sender = h.join("sender-one", 0, false, "posext");
    let classic = h.join("classic-pilot", 0, false, "posext");
    let p = h.join("ext-pilot", 0, true, "posext");
    h.tick(2);
    h.got(p);
    h.got(classic);

    let mut word = WeaponInfo::default();
    word.set_kind(weapon_type::BOMB);
    word.set_level(2);
    h.pos(sender, |c| c.weapon = word);
    h.tick(1);
    let g = h.got(p);
    let [r] = &g.records()[..] else {
        panic!("expected one record, got {g:?}");
    };
    assert_eq!(r.weapon, Some(word.0));
    assert_eq!(h.got(classic).weapon.len(), 1, "the classic peer gets 0x05");

    h.pos(sender, |c| c.bounty = 1000);
    h.tick(1);
    let g = h.got(p);
    let [r] = &g.records()[..] else {
        panic!("expected one record, got {g:?}");
    };
    assert_eq!((r.bounty, r.weapon), (1000, None));
}

#[test]
fn the_energy_tail_follows_see_energy() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let sender = h.join("sender-one", 0, false, "energy");
    let p = h.join("ext-pilot", 0, true, "energy");
    h.tick(2);
    h.got(p);
    h.pos(sender, |c| c.energy = 777);
    h.tick(1);
    let g = h.got(p);
    let [r] = &g.records()[..] else {
        panic!("expected one record, got {g:?}");
    };
    assert_eq!((r.energy, r.extra), (Some(777), None));
}

#[test]
fn a_crowd_is_split_into_frames_within_the_limit() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let senders: Vec<PlayerId> = (0..60)
        .map(|i| h.join(&format!("sender-{i}"), 0, false, "posext"))
        .collect();
    let p = h.join("ext-pilot", 0, true, "posext");
    h.tick(2);
    h.got(p);
    for &s in &senders {
        h.pos(s, |c| c.y = 8150);
    }
    h.tick(1);
    let g = h.got(p);
    // got() checked each frame against the default 480-byte limit
    assert!(g.frames >= 3, "60 records of 20 bytes need 3 frames: {g:?}");
    assert_eq!(g.originals(), 0);
    let mut pids: Vec<u16> = g.records().iter().map(|r| r.pid).collect();
    pids.sort_unstable();
    let mut want: Vec<u16> = senders.iter().map(|s| s.0).collect();
    want.sort_unstable();
    assert_eq!(pids, want, "every update, once");
    // and in the order they were relayed, across the frame splits
    let sent: Vec<u16> = g.records().iter().map(|r| r.pid).collect();
    let order: Vec<u16> = senders.iter().map(|s| s.0).collect();
    assert_eq!(sent, order, "relay order");
    let base = g.posext[0].base_time;
    assert!(
        g.posext.iter().all(|m| m.base_time == base),
        "one tick, one base time"
    );
}

#[test]
fn a_departed_player_s_queued_records_are_dropped() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let sender = h.join("sender-one", 0, false, "posext");
    let p = h.join("ext-pilot", 0, true, "posext");
    h.tick(2);
    h.got(p);
    // queued, then the sender leaves before the tick ends
    h.pos(sender, |_| {});
    h.zone.handle_packet(sender, &[c2s::kind::LEAVE_ARENA]);
    h.tick(1);
    let g = h.got(p);
    assert!(g.records().iter().all(|r| r.pid != sender.0), "{g:?}");
}

#[test]
fn a_recipient_that_leaves_gets_nothing_queued_for_it() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let sender = h.join("sender-one", 0, false, "posext");
    let p = h.join("ext-pilot", 0, true, "posext");
    let q = h.join("ext-other", 0, true, "posext");
    h.tick(2);
    h.got(p);
    h.got(q);
    // queued for both, then one recipient leaves before the tick ends
    h.pos(sender, |_| {});
    h.zone.handle_packet(p, &[c2s::kind::LEAVE_ARENA]);
    h.tick(1);
    assert!(h.got(p).records().is_empty());
    let g = h.got(q);
    assert_eq!(g.records().len(), 1, "the other still gets it: {g:?}");
    assert_eq!(g.records()[0].pid, sender.0);
}

/// Recipients that see the same tail get the same bytes: each update is
/// encoded once for all of them.
#[test]
fn recipients_with_the_same_tail_get_identical_frames() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let senders: Vec<PlayerId> = (0..5)
        .map(|i| h.join(&format!("sender-{i}"), 0, false, "posext"))
        .collect();
    let p = h.join("ext-pilot", 0, true, "posext");
    let q = h.join("ext-other", 0, true, "posext");
    h.tick(2);
    h.got(p);
    h.got(q);
    for &s in &senders {
        h.pos(s, |c| c.y = 8150);
    }
    h.tick(1);
    let (a, b) = (h.got(p), h.got(q));
    assert_eq!(a.records().len(), 5, "{a:?}");
    assert_eq!(a.posext, b.posext);
}

#[test]
fn caps_mid_tick_drops_batched_entries_queued_before_it() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let sender = h.join("sender-one", 0, false, "posext");
    let p = h.join("batch-pilot", BATCH, false, "posext");
    // the batcher learns the bounty from a full packet first
    h.pos(sender, |_| {});
    h.tick(1);
    assert_eq!(h.got(p).plain.len(), 1);
    // a batched entry is queued, then CAPS arrives in the same tick
    h.pos(sender, |c| c.x = 8050);
    let f = Frame::control(Message::Caps(Caps {
        ext_protocol: 1,
        api_version: 1,
        caps: Capabilities {
            positions_ext: true,
            ..Capabilities::default()
        },
        packs: vec![],
    }));
    h.zone
        .handle_packet(p, &f.encode(Via::DATAGRAM).expect("encode CAPS"));
    h.tick(1);
    let g = h.got(p);
    assert_eq!(g.acks.len(), 1);
    assert!(g.acks[0].caps.positions_ext);
    assert_eq!(g.originals(), 0, "nothing original after the grant: {g:?}");
    // and the next update arrives as POS_EXT
    h.pos(sender, |c| c.x = 8060);
    h.tick(1);
    let g = h.got(p);
    assert_eq!((g.originals(), g.records().len()), (0, 1), "{g:?}");
}

/// What the transport has been handed so far, without running a tick.
fn sent_so_far(h: &mut H, p: PlayerId) -> Got {
    h.lo.collect(&mut h.zone);
    h.got(p)
}

#[test]
fn a_weapon_is_sent_at_once_and_movement_waits_for_the_tick() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let sender = h.join("sender-three", 0, false, "posext");
    let other = h.join("sender-four", 0, false, "posext");
    let classic = h.join("classic-pilot-two", 0, false, "posext");
    let granted = h.join("ext-pilot-four", 0, true, "posext");
    let also = h.join("ext-pilot-five", 0, true, "posext");
    h.tick(5);
    for p in [sender, other, classic, granted, also] {
        h.got(p);
    }

    // movement from one player, then a shot from another, in the same tick
    h.pos(other, |c| c.x = 8070);
    let mut word = WeaponInfo::default();
    word.set_kind(weapon_type::BULLET);
    h.pos(sender, |c| {
        c.x = 8160;
        c.weapon = word;
    });
    let sent_at = h.t as u32;
    let g = sent_so_far(&mut h, granted);
    let [r] = &g.records()[..] else {
        panic!("only the shot leaves before the tick, got {g:?}");
    };
    assert_eq!((r.pid, r.x, r.weapon), (sender.0, 8160 * 256, Some(word.0)));
    assert_eq!(
        r.time(g.posext[0].base_time),
        sent_at,
        "stamped when relayed"
    );
    assert_eq!(g.frames, 1);
    // encoded once: every recipient with the same tail gets the same bytes
    let g2 = sent_so_far(&mut h, also);
    assert_eq!(g2.posext, g.posext);
    assert_eq!(sent_so_far(&mut h, classic).weapon.len(), 1, "0x05 at once");

    // the movement goes out at the tick, and the shot is not sent again
    h.tick(1);
    let g = h.got(granted);
    let [r] = &g.records()[..] else {
        panic!("expected the movement record at the tick, got {g:?}");
    };
    assert_eq!((r.pid, r.x, r.weapon), (other.0, 8070 * 256, None));
}

#[test]
fn movement_from_many_players_still_shares_a_frame_at_the_tick() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let senders: Vec<_> = (0..4)
        .map(|i| h.join(&format!("mover-{i}"), 0, false, "posext"))
        .collect();
    let granted = h.join("ext-pilot-six", 0, true, "posext");
    h.tick(5);
    h.got(granted);

    for &s in &senders {
        h.pos(s, |_| {});
    }
    assert!(
        sent_so_far(&mut h, granted).posext.is_empty(),
        "waits for the tick"
    );
    h.tick(1);
    let g = h.got(granted);
    assert_eq!(g.frames, 1, "{g:?}");
    assert_eq!(g.records().len(), senders.len());
}
