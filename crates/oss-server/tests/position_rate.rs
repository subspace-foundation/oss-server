//! The faster position rate (`position_rate`): the grant in `CAPS_ACK`, and
//! the relay passing a fast sender's extra updates only to recipients that
//! hold the grant and see it up close, while classic and radar-only
//! recipients get one per classic interval. Every name and value here is
//! invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::{self, Capabilities, Caps, CapsAck, Frame, Message, Via};
use oss_proto::position::{C2SPosition, S2CPosition, S2CWeapon, WeaponInfo, weapon_type};
use oss_proto::s2c;
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::extension::{DEFAULT_POSITION_DELAY, PositionRate};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

/// Radar updates reach every distant recipient (the share is
/// `1 - dist / PositionExtraPixels`), so counts don't depend on the draw.
const GLOBAL: &[u8] = b"[Chat]\nMessageReliable = 1\n[Net]\nPositionExtraPixels = 1000000000\n";
const CLASSIC: u32 = 10;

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
    let dir = std::env::temp_dir().join(format!("oss-rate-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: [(&str, &[u8]); 5] = [
        ("conf/global.conf", global),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", b"[default]\ncmd_go = 1\n"),
        ("conf/staff.conf", b""),
        (
            "arenas/(default)/arena.conf",
            b"[Misc]\nSendPositionDelay = 10\nSeeEnergy = 0\nSpecSeeEnergy = 0\n[General]\nMaxPlaying = 200\n",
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

    /// Logs in, sends `CAPS` offering `position_rate` = `offer` (no `CAPS`
    /// for `None`), enters the arena, takes ship 1 and sends a position at
    /// `x`.
    fn join(&mut self, name: &str, offer: Option<u8>, x: i16) -> PlayerId {
        let p = self.enter(name, offer);
        self.zone.handle_packet(p, &[c2s::kind::SET_SHIP, 0]);
        self.tick(10);
        assert!(!self.zone.players.get(p).expect("player").ship.is_spec());
        let t = self.t as u32;
        self.pos(p, t, |c| c.x = x);
        self.tick(1);
        p
    }

    /// Joins as a spectator, as [`H::join`] does, and spectates `target`.
    fn watch(&mut self, name: &str, offer: Option<u8>, target: PlayerId) -> PlayerId {
        let p = self.enter(name, offer);
        let [lo, hi] = target.0.to_le_bytes();
        self.zone
            .handle_packet(p, &[c2s::kind::SPEC_REQUEST, lo, hi]);
        self.tick(2);
        p
    }

    /// Logs in, offers `position_rate` = `offer` and enters the arena, in a
    /// spectator ship.
    fn enter(&mut self, name: &str, offer: Option<u8>) -> PlayerId {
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
        if offer.is_some() {
            self.caps(p, offer);
        }
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -3,
            arena: FixedStr::new(b"rate"),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        p
    }

    fn caps(&mut self, p: PlayerId, position_rate: Option<u8>) {
        let f = Frame::control(Message::Caps(Caps {
            ext_protocol: 1,
            api_version: 1,
            caps: Capabilities {
                position_rate,
                ..Capabilities::default()
            },
            packs: vec![],
        }));
        let bytes = f.encode(Via::DATAGRAM).expect("encode CAPS");
        self.zone.handle_packet(p, &bytes);
        self.tick(1);
    }

    /// Sends a position from `p` stamped `time`, without ticking.
    fn pos(&mut self, p: PlayerId, time: u32, f: impl FnOnce(&mut C2SPosition)) {
        let mut c = C2SPosition {
            rotation: 7,
            time,
            x_speed: -150,
            y: 8100,
            checksum: 0,
            status: 0,
            x: 8000,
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

    /// Updates of `from` that `to` was sent since the last call: plain and
    /// weapon packets.
    fn got(&mut self, to: PlayerId, from: PlayerId) -> (usize, usize) {
        let (mut plain, mut weapon) = (0, 0);
        for (d, _) in self.lo.take(to) {
            match d.first().copied() {
                Some(s2c::kind::POSITION)
                    if S2CPosition::decode(&d).expect("0x28").player_id == from.0 as u8 =>
                {
                    plain += 1;
                }
                Some(s2c::kind::WEAPON)
                    if S2CWeapon::decode(&d).expect("0x05").player_id == from.0 =>
                {
                    weapon += 1;
                }
                _ => {}
            }
        }
        (plain, weapon)
    }

    fn ack(&mut self, p: PlayerId) -> Option<CapsAck> {
        self.lo
            .take(p)
            .into_iter()
            .find_map(|(d, _)| match Frame::decode(&d, Via::DATAGRAM) {
                Ok(Frame {
                    message: Message::CapsAck(a),
                    ..
                }) => Some(a),
                _ => None,
            })
    }

    /// A slot-aligned client time a little ahead of the clock.
    fn base(&self) -> u32 {
        (self.t as u32 / CLASSIC + 2) * CLASSIC
    }

    fn drain(&mut self, ps: &[PlayerId]) {
        for &p in ps {
            self.lo.take(p);
        }
    }
}

fn granted_delay(global: &[u8], offer: Option<u8>) -> Option<u8> {
    let dir = temp_zone(global);
    let mut h = H::new(&dir);
    let p = core_mod::new_connection(&mut h.zone, ClientKind::Vie, None).expect("slot");
    let mut buf = Vec::new();
    Login {
        kind: c2s::kind::LOGIN,
        flags: 0,
        name: FixedStr::new(b"asker"),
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
    h.zone.handle_packet(p, &buf);
    h.tick(10);
    h.lo.take(p);
    h.caps(p, offer);
    let ack = h.ack(p).expect("a CAPS_ACK");
    let marked = h
        .zone
        .players
        .get(p)
        .and_then(|pl| pl.ext.get::<PositionRate>().copied())
        .map(|r| r.delay);
    assert_eq!(marked, ack.caps.position_rate, "the mark matches the grant");
    ack.caps.position_rate
}

#[test]
fn the_grant_is_the_longer_of_the_offer_and_the_zone_s_delay() {
    assert_eq!(granted_delay(GLOBAL, Some(2)), Some(DEFAULT_POSITION_DELAY));
    assert_eq!(granted_delay(GLOBAL, Some(8)), Some(8));
    assert_eq!(granted_delay(GLOBAL, None), None, "not offered");
    let off = b"[Extensions]\nPositionDelay = 0\n";
    assert_eq!(granted_delay(off, Some(2)), None, "switched off");
    let three = b"[Extensions]\nPositionDelay = 3\n";
    assert_eq!(granted_delay(three, Some(2)), Some(3));
}

/// A fast sender every 5 ticks: a fast recipient that sees it gets all four
/// updates; a classic one, and a fast one that has it only on radar, get one
/// per 10-tick classic interval.
#[test]
fn a_fast_sender_s_extra_updates_go_only_to_fast_recipients_that_see_it() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let sender = h.join("quick-one", Some(2), 8000);
    let near_fast = h.join("quick-two", Some(2), 8010);
    let near_classic = h.join("steady-one", None, 8020);
    // 4000 pixels away: off a 1024 x 768 screen, inside the radar range
    let far_fast = h.join("quick-far", Some(2), 12000);
    let all = [sender, near_fast, near_classic, far_fast];
    h.tick(5);
    h.drain(&all);

    let base = h.base();
    for k in 0..4 {
        h.pos(sender, base + 5 * k, |_| {});
        h.tick(5);
    }
    assert_eq!(h.got(near_fast, sender), (4, 0), "every update");
    assert_eq!(h.got(near_classic, sender), (2, 0), "one per interval");
    assert_eq!(
        h.got(far_fast, sender),
        (2, 0),
        "radar at the classic cadence"
    );
}

/// `Extensions:PositionRateRecipients` caps how many fast recipients get a
/// fast sender's not-due updates: the nearest ones. The rest, and classic
/// recipients, get one per classic interval.
#[test]
fn not_due_updates_go_to_the_nearest_fast_recipients_only() {
    let mut global = GLOBAL.to_vec();
    global.extend_from_slice(b"[Extensions]\nPositionRateRecipients = 2\n");
    let dir = temp_zone(&global);
    let mut h = H::new(&dir);
    let sender = h.join("quick-lead", Some(2), 8000);
    let nearest = h.join("quick-near", Some(2), 8010);
    let next = h.join("quick-next", Some(2), 8030);
    let over = h.join("quick-over", Some(2), 8050);
    let classic = h.join("steady-near", None, 8005);
    let all = [sender, nearest, next, over, classic];
    h.tick(5);
    h.drain(&all);

    let base = h.base();
    for k in 0..4 {
        h.pos(sender, base + 5 * k, |_| {});
        h.tick(5);
    }
    assert_eq!(h.got(nearest, sender), (4, 0), "within the cap");
    assert_eq!(h.got(next, sender), (4, 0), "within the cap");
    assert_eq!(
        h.got(over, sender),
        (2, 0),
        "over the cap: the classic cadence"
    );
    assert_eq!(h.got(classic, sender), (2, 0), "not counted, unchanged");
}

/// With the cap off (`0`), and with fewer fast recipients than the cap, every
/// fast recipient that sees the sender gets every update, as before the cap.
#[test]
fn no_cap_or_room_under_it_changes_nothing() {
    for cap in [b"0".as_slice(), b"32"] {
        let mut global = GLOBAL.to_vec();
        global.extend_from_slice(b"[Extensions]\nPositionRateRecipients = ");
        global.extend_from_slice(cap);
        global.push(b'\n');
        let dir = temp_zone(&global);
        let mut h = H::new(&dir);
        let sender = h.join("quick-solo", Some(2), 8000);
        let fast: Vec<PlayerId> = (0..4)
            .map(|k| h.join(&format!("quick-crowd{k}"), Some(2), 8010 + 10 * k))
            .collect();
        let classic = h.join("steady-crowd", None, 8005);
        h.tick(5);
        h.drain(&fast);
        h.drain(&[sender, classic]);

        let base = h.base();
        for k in 0..4 {
            h.pos(sender, base + 5 * k, |_| {});
            h.tick(5);
        }
        for &p in &fast {
            assert_eq!(h.got(p, sender), (4, 0));
        }
        assert_eq!(h.got(classic, sender), (2, 0));
    }
}

/// A spectator of the fast sender gets every update and is not counted
/// against the cap.
#[test]
fn a_spectator_of_the_sender_is_not_capped() {
    let mut global = GLOBAL.to_vec();
    global.extend_from_slice(b"[Extensions]\nPositionRateRecipients = 1\n");
    let dir = temp_zone(&global);
    let mut h = H::new(&dir);
    let sender = h.join("quick-star", Some(2), 8000);
    let nearest = h.join("quick-close", Some(2), 8010);
    let over = h.join("quick-further", Some(2), 8020);
    let fan = h.watch("quick-fan", Some(2), sender);
    let all = [sender, nearest, over, fan];
    h.tick(5);
    h.drain(&all);

    let base = h.base();
    for k in 0..4 {
        h.pos(sender, base + 5 * k, |_| {});
        h.tick(5);
    }
    assert_eq!(h.got(fan, sender), (4, 0), "spectating it");
    assert_eq!(h.got(nearest, sender), (4, 0), "the one under the cap");
    assert_eq!(h.got(over, sender), (2, 0));
}

/// Weapons are never thinned.
#[test]
fn a_weapon_from_a_fast_sender_reaches_everyone() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let sender = h.join("quick-gun", Some(2), 8000);
    let classic = h.join("steady-two", None, 8020);
    h.tick(5);
    h.drain(&[sender, classic]);

    let base = h.base();
    h.pos(sender, base, |_| {});
    h.tick(2);
    h.pos(sender, base + 3, |c| {
        c.weapon = WeaponInfo::default();
        c.weapon.set_kind(weapon_type::BULLET);
    });
    h.tick(2);
    h.pos(sender, base + 6, |_| {});
    h.tick(2);
    assert_eq!(
        h.got(classic, sender),
        (1, 1),
        "the plain update and the weapon; the third shares their slot"
    );
}

/// A sender without the grant is never thinned, whoever receives it.
#[test]
fn a_classic_sender_is_not_thinned() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let sender = h.join("steady-three", None, 8000);
    let classic = h.join("steady-four", None, 8020);
    let fast = h.join("quick-three", Some(2), 8010);
    h.tick(5);
    h.drain(&[sender, classic, fast]);

    let base = h.base();
    for k in 0..4 {
        h.pos(sender, base + 5 * k, |_| {});
        h.tick(5);
    }
    assert_eq!(h.got(classic, sender), (4, 0));
    assert_eq!(h.got(fast, sender), (4, 0));
}

/// The settings packet is the same for a player with the grant as for one
/// without: the rate travels in `CAPS_ACK` only, so `SendPositionDelay`
/// stays the arena's.
#[test]
fn the_settings_packet_is_unchanged_by_the_grant() {
    let dir = temp_zone(GLOBAL);
    let mut h = H::new(&dir);
    let fast = h.join("quick-four", Some(2), 8000);
    let classic = h.join("steady-five", None, 8020);
    assert!(
        h.zone
            .players
            .get(fast)
            .is_some_and(|pl| pl.ext.get::<PositionRate>().is_some())
    );
    let settings = |h: &mut H, p: PlayerId| {
        h.lo.take(p)
            .into_iter()
            .map(|(d, _)| d)
            .find(|d| d.first() == Some(&s2c::kind::SETTINGS))
            .expect("a settings packet")
    };
    let a = settings(&mut h, fast);
    let b = settings(&mut h, classic);
    assert_eq!(a, b);
    assert!(ext::POSITION_RATE_RANGE.contains(&DEFAULT_POSITION_DELAY));
}
