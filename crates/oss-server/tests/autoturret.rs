//! `autoturret` (ASSS `funky/autoturret.c`): `?dropturret`,
//! `?resetturrets`, and turrets firing at the nearest ship.

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::position::{C2SPosition, S2CPosition, S2CWeapon, weapon_type};
use oss_proto::s2c;
use oss_proto::wire::FixedStr;

use oss_server::config::MemSource;
use oss_server::modules::autoturret::{MAX_TURRETS, count};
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
    fn new() -> Self {
        let src = MemSource::new([
            ("conf/global.conf", ""),
            (
                "conf/passwd.conf",
                "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
            ),
            (
                "conf/groupdef.conf",
                "[default]\ncmd_dropturret = 1\ncmd_resetturrets = 1\ncmd_killfake = 1\nprivcmd_killfake = 1\n",
            ),
            ("conf/staff.conf", ""),
            ("arenas/(default)/arena.conf", ""),
        ]);
        let mut zone = ServerBuilder::with_source(src).build_zone().expect("zone");
        zone.res.insert(oss_server::prng::Prng::new(1));
        for m in ["fake", "autoturret"] {
            oss_server::module::load(&mut zone, m).expect("load");
        }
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
        p
    }

    fn chat(&mut self, p: PlayerId, kind: u8, to: i16, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(s2c::ChatBody {
            kind,
            sound: 0,
            pid: to,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(1);
    }

    /// Puts `p` in `ship` and reports a position at (x, y).
    fn fly(&mut self, p: PlayerId, ship: u8, x: i16, y: i16) {
        self.send(p, &[c2s::kind::SET_SHIP, ship]);
        self.tick(2);
        let pos = C2SPosition {
            time: self.t as u32,
            x,
            y,
            energy: 1000,
            ..Default::default()
        };
        let mut buf = Vec::new();
        pos.encode(&mut buf);
        self.send(p, &buf);
    }

    fn turrets(&self) -> Vec<PlayerId> {
        self.zone
            .players
            .iter()
            .filter(|p| p.name == "<autoturret>")
            .map(|p| p.id)
            .collect()
    }
}

/// What player `t` sent: (fired a prox bomb, rotation, bounty) per packet.
fn from(pkts: &[Vec<u8>], t: PlayerId) -> Vec<(bool, i8, u16)> {
    pkts.iter()
        .filter_map(|d| match d[0] {
            s2c::kind::WEAPON => {
                let w = S2CWeapon::decode(d).expect("weapon");
                (w.player_id == t.0).then(|| {
                    (
                        w.weapon.kind() == weapon_type::PROX_BOMB,
                        w.rotation,
                        w.bounty,
                    )
                })
            }
            s2c::kind::POSITION => {
                let p = S2CPosition::decode(d).expect("position");
                (u16::from(p.player_id) == t.0).then(|| (false, p.rotation, u16::from(p.bounty)))
            }
            _ => None,
        })
        .collect()
}

fn entering(pkts: &[Vec<u8>]) -> Vec<(i16, String, i8, i16)> {
    pkts.iter()
        .filter(|d| d[0] == s2c::kind::PLAYER_ENTERING)
        .flat_map(|d| s2c::PlayerEntering::decode(d).expect("entering").players)
        .map(|p| {
            (
                p.pid,
                String::from_utf8_lossy(p.name.as_bytes()).into_owned(),
                p.ship,
                p.freq,
            )
        })
        .collect()
}

fn leaving(pkts: &[Vec<u8>]) -> Vec<i16> {
    pkts.iter()
        .filter(|d| d[0] == s2c::kind::PLAYER_LEAVING)
        .map(|d| s2c::PlayerLeaving::decode(d).expect("leaving").pid)
        .collect()
}

fn say(h: &mut H, p: PlayerId, kind: u8, to: i16, text: &str) {
    h.chat(p, kind, to, text);
}

#[test]
fn a_turret_fires_ten_bombs_at_the_nearest_ship_then_goes() {
    let mut h = H::new();
    let a = h.player("alpha");
    let b = h.player("bravo");
    h.fly(a, 0, 5000, 5000);
    // bravo is straight to the right of where the turret will be
    h.fly(b, 1, 5400, 5000);
    let freq = h.zone.players.get(a).expect("alpha").freq as i16;
    h.take(b);
    say(
        &mut h,
        a,
        oss_proto::common::chat_type::PUBLIC,
        0,
        "?dropturret",
    );
    let t = h.turrets();
    assert_eq!(t.len(), 1);
    let t = t[0];
    // a Warbird on alpha's team, where alpha is
    let first = h.take(b);
    assert_eq!(
        entering(&first),
        vec![(t.0 as i16, "<autoturret>".into(), 0, freq)]
    );
    let tp = h.zone.players.get(t).expect("turret");
    assert_eq!(tp.kind, ClientKind::Fake);
    // turrets aim at the nearest ship whatever its team, as in ASSS: alpha
    // moves off so the nearest is bravo
    h.fly(a, 0, 5000, 8000);
    let moved = h.take(b);

    // 15 seconds: ten bombs and positions in between. The first bomb is
    // aimed from (0, 0), as in ASSS: the turret hasn't sent a position yet,
    // and ASSS's fireControl starts from the fake player's own (zeroed)
    // position. The rest are aimed right, at bravo (rotation 10)
    // (the turret was dropped at t0; it has seen 3 ticks, and lives while
    // the time is at most t0 + 1500)
    let mut seen = from(&first, t);
    seen.extend(from(&moved, t));
    for _ in 0..1497 {
        h.tick(1);
        let got = h.take(b);
        seen.extend(from(&got, t));
        assert!(leaving(&got).is_empty());
    }
    let bombs: Vec<_> = seen.iter().filter(|s| s.0).collect();
    assert_eq!(bombs.len(), 10, "{seen:?}");
    assert_eq!(bombs[0].1, 14, "{bombs:?}");
    assert!(bombs[1..].iter().all(|s| s.1 == 10), "{bombs:?}");
    // the bounty counts the seconds left: 14 at the first bomb
    assert_eq!(bombs[0].2, 14);
    assert!(seen.iter().filter(|s| !s.0).count() > 50);
    assert_eq!(count(&h.zone), 1);

    // then it ends, and the arena sees it leave
    h.tick(2);
    assert_eq!(leaving(&h.take(b)), vec![t.0 as i16]);
    assert!(h.zone.players.get(t).is_none());
    assert_eq!(count(&h.zone), 0);
}

#[test]
fn freq_argument_limit_and_reset() {
    let mut h = H::new();
    let a = h.player("alpha");
    let b = h.player("bravo");
    h.fly(a, 0, 5000, 5000);
    let own = h.zone.players.get(a).expect("alpha").freq as i16;
    let public = oss_proto::common::chat_type::PUBLIC;
    for (arg, freq) in [
        ("3", 3),
        ("0x10", 16),
        ("010", 8),
        ("10000", own),
        ("-1", own),
        ("abc", own),
    ] {
        h.take(b);
        say(&mut h, a, public, 0, &format!("?dropturret {arg}"));
        let e = entering(&h.take(b));
        assert_eq!(e.len(), 1, "{arg}");
        assert_eq!(e[0].3, freq, "{arg}");
    }
    // at most 15 at once
    while h.turrets().len() < MAX_TURRETS {
        say(&mut h, a, public, 0, "?dropturret");
    }
    say(&mut h, a, public, 0, "?dropturret");
    assert_eq!(h.turrets().len(), MAX_TURRETS);
    assert_eq!(count(&h.zone), MAX_TURRETS);

    // ?resetturrets ends them all on the next tick
    h.take(b);
    say(&mut h, a, public, 0, "?resetturrets");
    h.tick(2);
    assert_eq!(leaving(&h.take(b)).len(), MAX_TURRETS);
    assert!(h.turrets().is_empty());
    assert_eq!(count(&h.zone), 0);
}

#[test]
fn own_arena_only_killfake_and_unload() {
    let mut h = H::new();
    let a = h.player("alpha");
    let b = h.player("bravo");
    let c = h.player("charlie");
    // charlie goes to another arena, very close to the right of the turret;
    // bravo stays, further away to its left
    h.send(c, &[c2s::kind::LEAVE_ARENA]);
    h.tick(2);
    let mut buf = Vec::new();
    GoArena {
        ship: 8,
        x_res: 1024,
        y_res: 768,
        arena_type: -3,
        arena: FixedStr::new(b"other"),
        ..Default::default()
    }
    .encode(&mut buf);
    h.send(c, &buf);
    h.tick(10);
    h.fly(a, 0, 5000, 5000);
    h.fly(b, 1, 4600, 5000);
    h.fly(c, 1, 5100, 5000);
    assert_ne!(
        h.zone.players.get(c).and_then(|p| p.arena),
        h.zone.players.get(a).and_then(|p| p.arena)
    );
    let public = oss_proto::common::chat_type::PUBLIC;
    h.take(b);
    say(&mut h, a, public, 0, "?dropturret");
    let t = h.turrets()[0];
    h.fly(a, 0, 5000, 8000);
    // the second bomb (the first is aimed from (0, 0), as in ASSS) goes
    // left at bravo: 29, as ASSS's angle rounds, not right at charlie
    h.tick(160);
    let shots: Vec<_> = from(&h.take(b), t).into_iter().filter(|s| s.0).collect();
    assert_eq!(shots.len(), 2);
    assert_eq!(shots[1].1, 29);

    // ?killfake on the turret: it goes, and the turret list forgets it
    say(
        &mut h,
        a,
        oss_proto::common::chat_type::PRIVATE,
        t.0 as i16,
        "?killfake",
    );
    assert!(h.zone.players.get(t).is_none());
    h.tick(2);
    assert_eq!(count(&h.zone), 0);

    // unloading the module ends its turrets
    say(&mut h, a, public, 0, "?dropturret");
    say(&mut h, a, public, 0, "?dropturret");
    let ts = h.turrets();
    assert_eq!(ts.len(), 2);
    h.take(b);
    oss_server::module::unload(&mut h.zone, "autoturret").expect("unload");
    h.lo.collect(&mut h.zone);
    assert_eq!(leaving(&h.take(b)).len(), 2);
    assert!(h.turrets().is_empty());
}
