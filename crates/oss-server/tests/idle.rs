//! `idle` (ASSS `core/idle.c`): activity, `?idles`, `?actives`,
//! `?specactives`, `?available` and `?notavailable`.

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::position::{C2SPosition, WeaponInfo, weapon_type};
use oss_proto::s2c;
use oss_proto::wire::FixedStr;

use oss_server::config::MemSource;
use oss_server::modules::chatnet::ChatNetCommand;
use oss_server::modules::core as core_mod;
use oss_server::modules::idle::{Idle, idle_seconds};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId, PlayerStatus};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

const CMDS: &str = "[default]\ncmd_idles = 1\ncmd_actives = 1\ncmd_specactives = 1\n\
cmd_available = 1\ncmd_av = 1\ncmd_notavailable = 1\ncmd_nav = 1\n";

impl H {
    fn new() -> Self {
        let src = MemSource::new([
            ("conf/global.conf", ""),
            (
                "conf/passwd.conf",
                "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
            ),
            ("conf/groupdef.conf", CMDS),
            ("conf/staff.conf", ""),
            ("arenas/(default)/arena.conf", ""),
        ]);
        let mut zone = ServerBuilder::with_source(src).build_zone().expect("zone");
        zone.res.insert(oss_server::prng::Prng::new(1));
        oss_server::module::load(&mut zone, "idle").expect("load");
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

    /// Moves the clock on without running the zone's timers (so nobody is
    /// timed out for being silent).
    fn wait(&mut self, secs: u64) {
        self.t += secs * 100;
        self.zone.set_now(Ticks(self.t));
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

    fn pos(&mut self, p: PlayerId, time: u32, weapon: bool) {
        let mut w = WeaponInfo::default();
        if weapon {
            w.set_kind(weapon_type::BULLET);
        }
        let pos = C2SPosition {
            time,
            x: 8000,
            y: 8000,
            weapon: w,
            ..Default::default()
        };
        let mut buf = Vec::new();
        pos.encode(&mut buf);
        self.send(p, &buf);
    }

    /// Types `text` in public chat and returns the replies.
    fn cmd(&mut self, p: PlayerId, text: &str) -> Vec<String> {
        self.take(p);
        let mut buf = Vec::new();
        c2s::C2SChat(s2c::ChatBody {
            kind: oss_proto::common::chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.take(p)
            .iter()
            .filter(|d| d[0] == s2c::kind::CHAT)
            .map(|c| {
                String::from_utf8_lossy(&s2c::S2CChat::decode(c).expect("chat").0.text).into_owned()
            })
            .collect()
    }

    fn idle(&self, p: PlayerId) -> u64 {
        idle_seconds(&self.zone, p)
    }
}

#[test]
fn what_counts_as_activity() {
    let mut h = H::new();
    let a = h.player("alpha");
    // entering the arena (an arena request) counted
    assert_eq!(h.idle(a), 0);
    h.wait(50);
    assert_eq!(h.idle(a), 50);

    // each of these game packets counts
    let packets: Vec<Vec<u8>> = vec![
        vec![c2s::kind::CHAT, 2, 0, 0, 0, b'h', b'i', 0],
        vec![c2s::kind::SPEC_REQUEST, 0xff, 0xff],
        vec![c2s::kind::SET_FREQ, 1, 0],
        vec![c2s::kind::SET_SHIP, 8],
        vec![c2s::kind::DROP_BRICK, 0, 1, 0, 1],
    ];
    for pkt in packets {
        h.wait(30);
        assert!(h.idle(a) >= 30, "before {:#04x}", pkt[0]);
        h.send(a, &pkt);
        assert_eq!(h.idle(a), 0, "after {:#04x}", pkt[0]);
    }

    // a position counts only with a weapon, on a time stamp that is a
    // multiple of 8
    h.wait(30);
    h.pos(a, 800, false);
    assert_eq!(h.idle(a), 30);
    h.pos(a, 801, true);
    assert_eq!(h.idle(a), 30);
    h.pos(a, 808, true);
    assert_eq!(h.idle(a), 0);

    // chat clients' GO, CHANGEFREQ and SEND count; other lines don't
    for (line, counts) in [
        ("GO", true),
        ("CHANGEFREQ", true),
        ("SEND", true),
        ("LEAVE", false),
    ] {
        h.wait(30);
        h.zone.fire(&ChatNetCommand {
            player: a,
            command: line.into(),
        });
        assert_eq!(h.idle(a), if counts { 0 } else { 30 }, "{line}");
    }

    // a player who has done nothing yet is idle, as ASSS's zeroed time is
    let fresh = core_mod::new_connection(&mut h.zone, ClientKind::Vie, None).expect("slot");
    assert_eq!(h.idle(fresh), u64::MAX);
}

#[test]
fn the_lists() {
    let mut h = H::new();
    let asker = h.player("asker");
    let quiet = h.player("quiet"); // spectating, idle
    let pilot = h.player("pilot"); // in a ship, idle
    let away = h.player("away"); // spectating, active, Not Available
    h.send(pilot, &[c2s::kind::SET_SHIP, 0]);
    // 119 seconds: nobody is idle yet
    h.wait(119);
    assert_eq!(h.idle(quiet), 119);
    assert_eq!(h.cmd(asker, "?idles"), vec!["Arena '0': 0 idle".to_owned()]);
    // the command was a chat packet: the asker is active again
    assert_eq!(h.idle(asker), 0);
    h.wait(1);
    assert_eq!(
        h.cmd(away, "?nav"),
        vec!["Marked as Not Available.".to_owned()]
    );
    // 120 seconds: quiet and pilot are idle; only spectators show in ?idles
    assert_eq!(
        h.cmd(asker, "?idles"),
        vec!["Arena '0': 1 idle".to_owned(), "quiet".to_owned()]
    );
    // ?actives: Available and either active or in a ship
    assert_eq!(
        h.cmd(asker, "?actives"),
        vec!["Arena '0': 2 active".to_owned(), "asker, pilot".to_owned()]
    );
    // ?specactives: Available, active, spectating
    assert_eq!(
        h.cmd(asker, "?specactives"),
        vec!["Arena '0': 1 active in spec".to_owned(), "asker".to_owned()]
    );
    // ?av puts the player back
    assert_eq!(h.cmd(away, "?av"), vec!["Marked as Available.".to_owned()]);
    assert_eq!(
        h.cmd(asker, "?specactives"),
        vec![
            "Arena '0': 2 active in spec".to_owned(),
            "asker, away".to_owned()
        ]
    );
    // the long names work too
    assert_eq!(
        h.cmd(away, "?notavailable"),
        vec!["Marked as Not Available.".to_owned()]
    );
    assert_eq!(
        h.cmd(away, "?available"),
        vec!["Marked as Available.".to_owned()]
    );
}

#[test]
fn the_interface() {
    let mut h = H::new();
    let a = h.player("alpha");
    let idle = h.zone.iface::<dyn Idle>().expect("idle");
    h.wait(200);
    assert_eq!(idle.idle_seconds(&h.zone, a), 200);
    idle.reset(&mut h.zone, a);
    assert_eq!(idle.idle_seconds(&h.zone, a), 0);
    assert!(idle.is_available(&h.zone, a));
    h.cmd(a, "?nav");
    assert!(!idle.is_available(&h.zone, a));
    h.cmd(a, "?av");
    assert!(idle.is_available(&h.zone, a));

    // a fake player is never Available
    let arena = h.zone.players.get(a).and_then(|p| p.arena);
    let f = core_mod::new_connection(&mut h.zone, ClientKind::Fake, None).expect("slot");
    if let Some(p) = h.zone.players.get_mut(f) {
        p.status = PlayerStatus::Playing;
        p.arena = arena;
    }
    assert!(!idle.is_available(&h.zone, f));
    // nor is a player who isn't playing
    let fresh = core_mod::new_connection(&mut h.zone, ClientKind::Vie, None).expect("slot");
    assert!(!idle.is_available(&h.zone, fresh));
}
