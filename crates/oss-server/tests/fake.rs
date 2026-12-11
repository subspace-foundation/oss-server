//! `fake` (ASSS `core/fake.c`): players the zone drives itself, `?makefake`
//! and `?killfake`.

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::s2c;
use oss_proto::wire::FixedStr;

use oss_server::config::MemSource;
use oss_server::modules::core as core_mod;
use oss_server::modules::fake::Fake;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId, PlayerStatus, Ship};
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
                "[default]\ncmd_makefake = 1\ncmd_killfake = 1\nprivcmd_killfake = 1\n",
            ),
            ("conf/staff.conf", ""),
            ("arenas/(default)/arena.conf", ""),
        ]);
        let mut zone = ServerBuilder::with_source(src).build_zone().expect("zone");
        zone.res.insert(oss_server::prng::Prng::new(1));
        oss_server::module::load(&mut zone, "fake").expect("load");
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

    fn find(&self, name: &str) -> Option<PlayerId> {
        self.zone.players.find_by_name(name).map(|p| p.id)
    }

    fn arena(&self, p: PlayerId) -> oss_server::arena::ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|p| p.arena)
            .expect("arena")
    }
}

/// (pid, name, ship, freq) of every player-entering record sent.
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

#[test]
fn makefake_and_killfake() {
    let mut h = H::new();
    let a = h.player("alpha");
    let b = h.player("bravo");
    h.take(b);
    h.chat(
        a,
        oss_proto::common::chat_type::PUBLIC,
        0,
        "?makefake Turret One",
    );
    let f = h.find("Turret One").expect("made");
    let fp = h.zone.players.get(f).expect("fake");
    assert_eq!(fp.kind, ClientKind::Fake);
    assert_eq!(fp.status, PlayerStatus::Playing);
    assert_eq!(fp.client_name, "<internal fake player>");
    assert_eq!(fp.squad, "");
    assert_eq!(fp.arena, Some(h.arena(a)));
    // in spec on 9999, announced to the arena
    let fid = f.0 as i16;
    assert_eq!(
        entering(&h.take(b)),
        vec![(fid, "Turret One".into(), 8, 9999)]
    );

    // a player entering later is told about it with everyone else
    let c = h.player("charlie");
    assert!(
        entering(&h.take(c))
            .iter()
            .any(|e| e.0 == fid && e.1 == "Turret One")
    );

    // it stays: nothing times it out
    h.tick(3000);
    assert_eq!(h.find("Turret One"), Some(f));

    // ?killfake to a real player does nothing
    h.take(b);
    h.chat(
        a,
        oss_proto::common::chat_type::PRIVATE,
        b.0 as i16,
        "?killfake",
    );
    assert!(h.zone.players.get(b).is_some());
    assert!(leaving(&h.take(c)).is_empty());

    // ?killfake to the fake ends it: the arena sees it leave, its slot goes
    h.chat(a, oss_proto::common::chat_type::PRIVATE, fid, "?killfake");
    assert_eq!(leaving(&h.take(b)), vec![fid]);
    assert_eq!(leaving(&h.take(c)), vec![fid]);
    assert!(h.zone.players.get(f).is_none());
    assert_eq!(h.find("Turret One"), None);
}

#[test]
fn the_interface_and_unloading() {
    let mut h = H::new();
    let a = h.player("alpha");
    let arena = h.arena(a);
    h.take(a);
    let fake = h.zone.iface::<dyn Fake>().expect("fake");
    // names are cut to 20 characters, as ASSS's strncpy does
    let f = fake
        .create(&mut h.zone, "a name longer than twenty", arena, Ship(1), 3)
        .expect("made");
    h.lo.collect(&mut h.zone);
    let fp = h.zone.players.get(f).expect("fake");
    assert_eq!(fp.name, "a name longer than t");
    assert_eq!((fp.ship, fp.freq), (Ship(1), 3));
    assert_eq!(
        entering(&h.take(a)),
        vec![(f.0 as i16, "a name longer than t".into(), 1, 3)]
    );
    // an arena holding a fake player isn't recycled: it has nowhere to go
    assert!(!oss_server::modules::arenaman::recycle_arena(
        &mut h.zone,
        arena
    ));
    // end refuses a real player
    assert!(!fake.end(&mut h.zone, a));
    assert!(h.zone.players.get(a).is_some());

    // unloading the module ends the fakes it made
    let g = fake
        .create(&mut h.zone, "second", arena, Ship::SPEC, 9999)
        .expect("made");
    h.lo.collect(&mut h.zone);
    h.take(a);
    oss_server::module::unload(&mut h.zone, "fake").expect("unload");
    h.lo.collect(&mut h.zone);
    let mut gone = leaving(&h.take(a));
    gone.sort_unstable();
    assert_eq!(gone, vec![f.0 as i16, g.0 as i16]);
    assert!(h.zone.players.get(f).is_none() && h.zone.players.get(g).is_none());
    assert!(h.zone.iface::<dyn Fake>().is_none());
}
