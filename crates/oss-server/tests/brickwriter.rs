//! `brickwriter` (ASSS `funky:brickwriter`): `?brickwrite <text>` writes the
//! text in bricks for the sender's team, centred on their ship.

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::position::C2SPosition;
use oss_proto::s2c;
use oss_proto::wire::FixedStr;

use oss_server::config::MemSource;
use oss_server::modules::brickwriter::{BrickWriter, layout};
use oss_server::modules::core as core_mod;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new(groupdef: &str) -> Self {
        let src = MemSource::new([
            ("conf/global.conf", ""),
            (
                "conf/passwd.conf",
                "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
            ),
            ("conf/groupdef.conf", groupdef),
            ("conf/staff.conf", ""),
            ("arenas/(default)/arena.conf", ""),
        ]);
        let mut zone = ServerBuilder::with_source(src).build_zone().expect("zone");
        zone.res.insert(oss_server::prng::Prng::new(1));
        oss_server::module::load(&mut zone, "funky:brickwriter").expect("load");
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

    fn send(&mut self, p: PlayerId, data: &[u8]) {
        self.zone.handle_packet(p, data);
        self.lo.collect(&mut self.zone);
    }

    fn take(&mut self, p: PlayerId) -> Vec<Vec<u8>> {
        self.lo.take(p).into_iter().map(|(d, _)| d).collect()
    }

    fn player(&mut self, name: &str) -> PlayerId {
        let p = core_mod::new_connection(&mut self.zone, ClientKind::Vie, None).expect("slot");
        let login = Login {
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
        };
        let mut buf = Vec::new();
        login.encode(&mut buf);
        self.send(p, &buf);
        self.tick(10);
        buf.clear();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(10);
        self.send(p, &[c2s::kind::SET_SHIP, 0]);
        self.tick(10);
        p
    }

    /// Puts `p`'s ship at pixel (`x`, `y`).
    fn at(&mut self, p: PlayerId, x: i16, y: i16) {
        let pos = C2SPosition {
            time: self.t as u32 + 1,
            x,
            y,
            ..Default::default()
        };
        let mut buf = Vec::new();
        pos.encode(&mut buf);
        self.send(p, &buf);
        self.tick(5);
    }

    fn say(&mut self, p: PlayerId, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(s2c::ChatBody {
            kind: oss_proto::common::chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
    }
}

/// The bricks a player was sent, as (x1, y1, x2, y2, freq).
fn bricks(pkts: &[Vec<u8>]) -> Vec<(i32, i32, i32, i32, i16)> {
    pkts.iter()
        .filter(|d| d[0] == s2c::kind::BRICK && d.len() > 1)
        .flat_map(|d| s2c::Bricks::decode(d).expect("bricks").bricks)
        .map(|b| (b.x1.into(), b.y1.into(), b.x2.into(), b.y2.into(), b.freq))
        .collect()
}

fn with_freq(segs: Vec<(i32, i32, i32, i32)>, freq: i16) -> Vec<(i32, i32, i32, i32, i16)> {
    segs.into_iter()
        .map(|(a, b, c, d)| (a, b, c, d, freq))
        .collect()
}

#[test]
fn brickwrite_writes_on_the_ship_for_its_team() {
    let mut h = H::new("[default]\ncmd_brickwrite = 1\n");
    let a = h.player("alpha");
    let b = h.player("bravo");
    let freq = h.zone.players.get(a).expect("a").freq as i16;
    // pixel (1610, 3205) is tile (100, 200): ASSS's position >> 4
    h.at(a, 1610, 3205);
    h.take(a);
    h.take(b);
    h.say(a, "?brickwrite L-!");
    h.tick(2);
    let want = with_freq(layout(b"L-!", 100, 200), freq);
    // 2 for L, 1 for -, 6 for !
    assert_eq!(want.len(), 9);
    // everyone in the arena sees them
    assert_eq!(bricks(&h.take(b)), want);
    assert_eq!(bricks(&h.take(a)), want);
    // centred: "L-!" is 8 + 6 + 4 = 18 wide, so L starts 9 tiles left,
    // and half the 8-row letter height up
    assert_eq!(want[0], (91, 202, 97, 202, freq));
    assert_eq!(want[1], (91, 196, 91, 202, freq));

    // nothing to write: nothing dropped
    h.say(a, "?brickwrite");
    h.tick(2);
    assert_eq!(bricks(&h.take(b)), vec![]);
}

#[test]
fn brickwrite_needs_its_capability() {
    let mut h = H::new("[default]\n");
    let a = h.player("alpha");
    let b = h.player("bravo");
    h.at(a, 1600, 3200);
    h.take(b);
    h.say(a, "?brickwrite L");
    h.tick(2);
    assert_eq!(bricks(&h.take(b)), vec![]);
}

#[test]
fn other_modules_write_through_the_interface() {
    let mut h = H::new("[default]\n");
    let a = h.player("alpha");
    let arena = h.zone.players.get(a).and_then(|p| p.arena).expect("arena");
    h.take(a);
    let w = h.zone.iface::<dyn BrickWriter>().expect("brickwriter");
    w.brick_write(&mut h.zone, arena, 7, 512, 512, b"-");
    h.lo.collect(&mut h.zone);
    assert_eq!(bricks(&h.take(a)), vec![(509, 511, 513, 511, 7)]);
}

#[test]
fn it_needs_bricks() {
    let src = MemSource::new([
        ("conf/global.conf", ""),
        ("conf/modules.conf", "core\narenaman\ncmdman\nchat\n"),
    ]);
    let mut zone = ServerBuilder::with_source(src).build_zone().expect("zone");
    let err = oss_server::module::load(&mut zone, "funky:brickwriter").expect_err("needs bricks");
    assert!(err.to_string().contains("bricks"), "{err}");
}
