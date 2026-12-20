//! `flagcore::spawn_flag`: a flag owned by another module (a quest's
//! `spawn_flag`) in an arena with no flag game, picked up and dropped, with
//! the `flag_pickup` and `flag_drop` triggers fired and the arena's own
//! flag settings left alone.

use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::wire::FixedStr;

use oss_server::config::MemSource;
use oss_server::modules::core as core_mod;
use oss_server::modules::flagcore::{self, FlagGain, FlagLost, FlagOnMap, FlagState};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::registry::{Owner, Scope};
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
            ("conf/groupdef.conf", "[default]\n"),
            ("conf/staff.conf", ""),
            ("arenas/(default)/arena.conf", "[Team]\nDesiredTeams = 2\n"),
        ]);
        let mut zone = ServerBuilder::with_source(src).build_zone().expect("zone");
        zone.res.insert(oss_server::prng::Prng::new(1));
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

    fn player(&mut self, name: &str, ship: u8) -> PlayerId {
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
        if ship < 8 {
            self.send(p, &[c2s::kind::SET_SHIP, ship]);
        }
        p
    }

    fn touch(&mut self, p: PlayerId, fid: i16) {
        let mut buf = Vec::new();
        c2s::PickupFlag { flag_id: fid }.encode(&mut buf);
        self.send(p, &buf);
    }
}

#[test]
fn spawn_flag_without_a_flag_game() {
    let mut h = H::new();
    let gains = Arc::new(Mutex::new(Vec::new()));
    let lost = Arc::new(Mutex::new(Vec::new()));
    let on_map = Arc::new(Mutex::new(Vec::new()));
    let g = gains.clone();
    h.zone
        .on::<FlagGain>(Owner(994), Scope::Global, move |_, ev| {
            g.lock().expect("lock").push(ev.fid);
        });
    let l = lost.clone();
    h.zone
        .on::<FlagLost>(Owner(994), Scope::Global, move |_, ev| {
            l.lock().expect("lock").push(ev.fid);
        });
    let m = on_map.clone();
    h.zone
        .on::<FlagOnMap>(Owner(994), Scope::Global, move |_, ev| {
            m.lock().expect("lock").push(ev.fid);
        });

    let a = h.player("alpha", 0);
    let arena = h.zone.players.get(a).and_then(|p| p.arena).expect("arena");

    // the arena has no flag game: no carry mode, nothing placed
    assert_eq!(flagcore::carry_mode(&h.zone, arena), None);

    // a quest spawns a flag; the arena's own flag settings stay untouched
    flagcore::spawn_flag(&mut h.zone, arena, 0, 300, 300, -1);
    assert_eq!(flagcore::carry_mode(&h.zone, arena), None);
    assert_eq!(
        flagcore::get_flag(&h.zone, arena, 0).map(|f| f.state),
        Some(FlagState::OnMap)
    );
    assert_eq!(*on_map.lock().expect("lock"), vec![0]);

    // the player picks it up: flag_pickup fires
    h.touch(a, 0);
    assert_eq!(
        flagcore::get_flag(&h.zone, arena, 0).map(|f| (f.state, f.carrier)),
        Some((FlagState::Carried, Some(a)))
    );
    assert_eq!(*gains.lock().expect("lock"), vec![0]);

    // and drops it: flag_drop fires and the flag is back on the map
    h.send(a, &[c2s::kind::DROP_FLAGS]);
    assert_eq!(*lost.lock().expect("lock"), vec![0]);
    assert_eq!(
        flagcore::get_flag(&h.zone, arena, 0).map(|f| f.state),
        Some(FlagState::OnMap)
    );
    assert_eq!(*on_map.lock().expect("lock"), vec![0, 0]);
}
