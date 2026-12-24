//! `flagcore::spawn_flag`: a flag owned by another module (a quest's
//! `spawn_flag`) in an arena with no flag game: refused where a flag game
//! runs, picked up, dropped on a free tile, passed on a kill, dropped on a
//! ship change or on leaving, and taken back by a reset that ends no game.

use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::position::C2SPosition;
use oss_proto::s2c;
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::config::MemSource;
use oss_server::modules::core as core_mod;
use oss_server::modules::flagcore::{
    self, Cleanup, FlagGain, FlagInfo, FlagLost, FlagOnMap, FlagReset, FlagResetDone, FlagState,
    GainHow, MAX_FLAGS,
};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::registry::{Owner, Scope};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

/// What the flag events said, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ev {
    Gain(PlayerId, usize, GainHow),
    Lost(PlayerId, usize, Cleanup),
    OnMap(usize, i16, i16, i16),
    Reset,
    ResetDone,
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    evs: Arc<Mutex<Vec<Ev>>>,
}

impl H {
    fn new(arena_conf: &str) -> Self {
        let src = MemSource::new([
            ("conf/global.conf", ""),
            (
                "conf/passwd.conf",
                "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
            ),
            ("conf/groupdef.conf", "[default]\n"),
            ("conf/staff.conf", ""),
            ("arenas/(default)/arena.conf", arena_conf),
        ]);
        let mut zone = ServerBuilder::with_source(src).build_zone().expect("zone");
        zone.res.insert(oss_server::prng::Prng::new(1));
        let evs = Arc::new(Mutex::new(Vec::new()));
        let e = evs.clone();
        zone.on::<FlagGain>(Owner(994), Scope::Global, move |_, ev| {
            e.lock()
                .expect("lock")
                .push(Ev::Gain(ev.player, ev.fid, ev.how));
        });
        let e = evs.clone();
        zone.on::<FlagLost>(Owner(994), Scope::Global, move |_, ev| {
            e.lock()
                .expect("lock")
                .push(Ev::Lost(ev.player, ev.fid, ev.reason));
        });
        let e = evs.clone();
        zone.on::<FlagOnMap>(Owner(994), Scope::Global, move |_, ev| {
            e.lock()
                .expect("lock")
                .push(Ev::OnMap(ev.fid, ev.x, ev.y, ev.freq));
        });
        let e = evs.clone();
        zone.on::<FlagReset>(Owner(994), Scope::Global, move |_, _| {
            e.lock().expect("lock").push(Ev::Reset);
        });
        let e = evs.clone();
        zone.on::<FlagResetDone>(Owner(994), Scope::Global, move |_, _| {
            e.lock().expect("lock").push(Ev::ResetDone);
        });
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            evs,
        }
    }

    /// An arena with no flag game, two teams.
    fn plain() -> Self {
        Self::new("[Team]\nDesiredTeams = 2\n")
    }

    /// The events so far, cleared.
    fn evs(&self) -> Vec<Ev> {
        std::mem::take(&mut *self.evs.lock().expect("lock"))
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

    /// Puts `p`'s ship at the centre of tile `(x_tile, y_tile)`.
    fn at(&mut self, p: PlayerId, x_tile: i16, y_tile: i16) {
        let pos = C2SPosition {
            time: self.t as u32 + 1,
            x: x_tile * 16 + 8,
            y: y_tile * 16 + 8,
            ..Default::default()
        };
        let mut buf = Vec::new();
        pos.encode(&mut buf);
        self.send(p, &buf);
    }

    fn touch(&mut self, p: PlayerId, fid: i16) {
        let mut buf = Vec::new();
        c2s::PickupFlag { flag_id: fid }.encode(&mut buf);
        self.send(p, &buf);
    }

    fn kill(&mut self, killed: PlayerId, killer: PlayerId) {
        let mut buf = Vec::new();
        c2s::Death {
            killer: killer.0 as i16,
            bounty: 10,
        }
        .encode(&mut buf);
        self.send(killed, &buf);
    }

    fn arena(&self, p: PlayerId) -> ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|p| p.arena)
            .expect("arena")
    }

    fn carried(&self, p: PlayerId) -> i16 {
        self.zone.players.get(p).map_or(-1, |p| p.flags_carried)
    }

    fn flag(&self, a: ArenaId, fid: usize) -> FlagInfo {
        flagcore::get_flag(&self.zone, a, fid).expect("flag")
    }

    /// Every flag slot of `a`.
    fn flags(&self, a: ArenaId) -> Vec<Option<FlagInfo>> {
        (0..flagcore::flag_count(&self.zone, a))
            .map(|i| flagcore::get_flag(&self.zone, a, i))
            .collect()
    }
}

fn of(pkts: &[Vec<u8>], kind: u8) -> Vec<Vec<u8>> {
    pkts.iter().filter(|d| d[0] == kind).cloned().collect()
}

/// Whether `f` is on the map within `r` tiles of `(x, y)`.
fn near(f: FlagInfo, x: i16, y: i16, r: i16) -> bool {
    f.state == FlagState::OnMap && (f.x - x).abs() <= r && (f.y - y).abs() <= r
}

#[test]
fn spawn_flag_without_a_flag_game() {
    let mut h = H::plain();
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    h.evs();

    // the arena has no flag game: no carry mode, nothing placed
    assert_eq!(flagcore::carry_mode(&h.zone, arena), None);

    // a quest spawns a flag; the arena's own flag settings stay untouched
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 300, 300, -1));
    assert_eq!(flagcore::carry_mode(&h.zone, arena), None);
    assert_eq!(h.flag(arena, 0), FlagInfo::on_map(300, 300, -1));
    assert_eq!(h.evs(), vec![Ev::OnMap(0, 300, 300, -1)]);

    // the player picks it up: flag_pickup fires
    h.touch(a, 0);
    let f = h.flag(arena, 0);
    assert_eq!((f.state, f.carrier), (FlagState::Carried, Some(a)));
    assert_eq!(h.carried(a), 1);
    assert_eq!(h.evs(), vec![Ev::Gain(a, 0, GainHow::Pickup)]);

    // and drops it where it stands: flag_drop fires, the flag lands near the
    // carrier, neutral, on the nearest tile out of reach of the ship's box
    // (radius 14 plus a pixel, so the eight tiles around its own are in
    // reach), searched outward up, left, right and down
    h.at(a, 400, 410);
    h.send(a, &[c2s::kind::DROP_FLAGS]);
    assert_eq!(h.flag(arena, 0), FlagInfo::on_map(400, 408, -1));
    assert_eq!(h.carried(a), 0);
    assert_eq!(
        h.evs(),
        vec![Ev::Lost(a, 0, Cleanup::Dropped), Ev::OnMap(0, 400, 408, -1)]
    );
}

#[test]
fn dropped_flags_take_separate_free_tiles() {
    let mut h = H::plain();
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    // one flag already lies where the carrier will drop two more
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 200, 200, -1));
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 1, 100, 100, -1));
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 2, 101, 100, -1));
    h.touch(a, 1);
    h.touch(a, 2);
    assert_eq!(h.carried(a), 2);
    h.at(a, 200, 200);
    h.send(a, &[c2s::kind::DROP_FLAGS]);
    let (f0, f1, f2) = (h.flag(arena, 0), h.flag(arena, 1), h.flag(arena, 2));
    assert_eq!(f0, FlagInfo::on_map(200, 200, -1), "untouched");
    // out of reach of the carrier's ship, two tiles off
    assert!(near(f1, 200, 200, 2), "{f1:?}");
    assert!(near(f2, 200, 200, 2), "{f2:?}");
    let tiles = [(f0.x, f0.y), (f1.x, f1.y), (f2.x, f2.y)];
    assert!(
        tiles[0] != tiles[1] && tiles[0] != tiles[2] && tiles[1] != tiles[2],
        "{tiles:?}"
    );
}

#[test]
fn refused_where_a_flag_game_runs() {
    let conf = "[Modules]\nAttachModules = fg_wz\n\
        [Flag]\nFlagCount = 2\nSpawnX = 512\nSpawnY = 512\nSpawnRadius = 5\nWinDelay = 5000\n\
        [Team]\nDesiredTeams = 2\n";
    let mut h = H::new(conf);
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    h.tick(500);
    assert_eq!(flagcore::carry_mode(&h.zone, arena), Some(1));
    // a carries one of the game's flags; the other lies on the map
    h.touch(a, 0);
    assert_eq!(h.flag(arena, 0).carrier, Some(a));
    assert_eq!(h.flag(arena, 1).state, FlagState::OnMap);
    let before = h.flags(arena);
    let count = flagcore::flag_count(&h.zone, arena);
    h.take(a);
    h.evs();

    // neither the carried flag, the one on the map, nor a new id is touched
    for fid in [0, 1, 7] {
        assert!(!flagcore::spawn_flag(&mut h.zone, arena, fid, 100, 100, -1));
    }
    assert_eq!(h.flags(arena), before);
    assert_eq!(flagcore::flag_count(&h.zone, arena), count);
    assert_eq!(h.carried(a), 1);
    assert_eq!(h.evs(), vec![]);
    assert_eq!(h.take(a), Vec::<Vec<u8>>::new());
}

#[test]
fn refused_out_of_range() {
    let mut h = H::plain();
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    assert!(!flagcore::spawn_flag(
        &mut h.zone,
        arena,
        MAX_FLAGS,
        100,
        100,
        -1
    ));
    assert!(!flagcore::spawn_flag(&mut h.zone, arena, 0, -1, 100, -1));
    assert!(!flagcore::spawn_flag(&mut h.zone, arena, 0, 100, 1024, -1));
    assert_eq!(flagcore::flag_count(&h.zone, arena), 0);
    assert_eq!(h.evs(), vec![]);
    // the highest id is fine
    assert!(flagcore::spawn_flag(
        &mut h.zone,
        arena,
        MAX_FLAGS - 1,
        100,
        100,
        -1
    ));
    assert_eq!(flagcore::flag_count(&h.zone, arena), MAX_FLAGS);
}

#[test]
fn a_kill_passes_the_flag_on() {
    let mut h = H::plain();
    let a = h.player("alpha", 0);
    let b = h.player("bravo", 1);
    assert_ne!(
        h.zone.players.get(a).map(|p| p.freq),
        h.zone.players.get(b).map(|p| p.freq)
    );
    let arena = h.arena(a);
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 300, 300, -1));
    h.touch(a, 0);
    h.evs();

    h.kill(a, b);
    let kill = s2c::Kill::decode(&of(&h.take(b), s2c::kind::KILL)[0]).expect("0x06");
    assert_eq!(kill.flags, 1);
    let f = h.flag(arena, 0);
    let b_freq = h.zone.players.get(b).map(|p| p.freq as i16);
    assert_eq!(
        (f.state, f.carrier, Some(f.freq)),
        (FlagState::Carried, Some(b), b_freq)
    );
    assert_eq!((h.carried(a), h.carried(b)), (0, 1));
    assert_eq!(
        h.evs(),
        vec![
            Ev::Lost(a, 0, Cleanup::KillNormal),
            Ev::Gain(b, 0, GainHow::Kill)
        ]
    );
}

#[test]
fn a_ship_change_drops_the_flag() {
    let mut h = H::plain();
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 300, 300, -1));
    h.touch(a, 0);
    h.at(a, 250, 260);
    h.evs();

    h.send(a, &[c2s::kind::SET_SHIP, 2]);
    // near the carrier, out of reach of the ship's box
    assert_eq!(h.flag(arena, 0), FlagInfo::on_map(250, 258, -1));
    assert_eq!(h.carried(a), 0);
    assert_eq!(
        h.evs(),
        vec![
            Ev::Lost(a, 0, Cleanup::ShipChange),
            Ev::OnMap(0, 250, 258, -1)
        ]
    );
}

#[test]
fn leaving_the_arena_drops_the_flag() {
    let mut h = H::plain();
    let a = h.player("alpha", 0);
    let b = h.player("bravo", 1);
    let arena = h.arena(a);
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 300, 300, -1));
    h.touch(a, 0);
    h.at(a, 700, 710);
    h.evs();

    h.send(a, &[c2s::kind::LEAVE_ARENA]);
    h.tick(10);
    assert_eq!(h.zone.players.get(a).and_then(|p| p.arena), None);
    assert_eq!(h.flag(arena, 0), FlagInfo::on_map(700, 708, -1));
    assert_eq!(
        h.evs(),
        vec![
            Ev::Lost(a, 0, Cleanup::LeftArena),
            Ev::OnMap(0, 700, 708, -1)
        ]
    );
    // whoever is still there can take it
    h.touch(b, 0);
    assert_eq!(h.flag(arena, 0).carrier, Some(b));
}

#[test]
fn a_reset_takes_the_flags_back_and_ends_no_game() {
    let mut h = H::plain();
    let a = h.player("alpha", 0);
    let b = h.player("bravo", 1);
    let arena = h.arena(a);
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 300, 300, -1));
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 1, 310, 300, -1));
    h.touch(a, 0);
    h.take(b);
    h.evs();

    flagcore::flag_reset(&mut h.zone, arena, -1, 0);
    h.tick(1);
    // the carrier loses it; nothing else fires: no game ended
    assert_eq!(h.evs(), vec![Ev::Lost(a, 0, Cleanup::Other)]);
    assert_eq!(h.carried(a), 0);
    for fid in 0..2 {
        assert_eq!(h.flag(arena, fid).state, FlagState::None, "flag {fid}");
    }
    let got = h.take(b);
    assert!(of(&got, s2c::kind::FLAG_VICTORY).is_empty());
    let drop = s2c::FlagDrop::decode(&of(&got, s2c::kind::FLAG_DROP)[0]).expect("0x16");
    assert_eq!(drop.pid, a.0 as i16);
    // the flag on the map is moved off it
    let gone = s2c::FlagLocation::decode(&of(&got, s2c::kind::FLAG_LOCATION)[0]).expect("0x12");
    assert_eq!((gone.flag_id, gone.x, gone.y), (1, 0xFFFF, 0xFFFF));

    // the module can place them again
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 300, 300, -1));
    assert_eq!(h.flag(arena, 0).state, FlagState::OnMap);
}

#[test]
fn a_freq_change_drops_the_flag() {
    let mut h = H::plain();
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 300, 300, -1));
    h.touch(a, 0);
    h.at(a, 150, 160);
    h.evs();

    h.send(a, &[c2s::kind::SET_FREQ, 5, 0]);
    assert_eq!(h.zone.players.get(a).map(|p| p.freq), Some(5));
    assert_eq!(h.flag(arena, 0), FlagInfo::on_map(150, 158, -1));
    assert_eq!(h.carried(a), 0);
    assert_eq!(
        h.evs(),
        vec![
            Ev::Lost(a, 0, Cleanup::FreqChange),
            Ev::OnMap(0, 150, 158, -1)
        ]
    );
}

#[test]
fn placing_a_carried_flag_again_moves_it() {
    let mut h = H::plain();
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 300, 300, -1));
    h.touch(a, 0);
    h.evs();

    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 500, 500, 1));
    assert_eq!(h.flag(arena, 0), FlagInfo::on_map(500, 500, 1));
    assert_eq!(h.carried(a), 0);
    assert_eq!(
        h.evs(),
        vec![Ev::Lost(a, 0, Cleanup::Other), Ev::OnMap(0, 500, 500, 1)]
    );
}

/// A flag game a module puts in charge: carried flags, places nothing.
struct Plain;

impl flagcore::FlagGame for Plain {
    fn init(&self, zone: &mut Zone, arena: ArenaId) {
        flagcore::set_carry_mode(zone, arena, flagcore::CARRY_ALL);
    }
    fn flag_touch(&self, _: &mut Zone, _: ArenaId, _: PlayerId, _: usize) {}
    fn cleanup(&self, _: &mut Zone, _: ArenaId, _: usize, _: Cleanup, _: PlayerId, _: i16) {}
}

#[test]
fn a_game_put_in_charge_takes_the_flags_back() {
    let mut h = H::plain();
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 300, 300, -1));
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 1, 310, 300, -1));
    h.touch(a, 0);
    h.evs();

    let game: Arc<dyn flagcore::FlagGame> = Arc::new(Plain);
    flagcore::replace_game(&mut h.zone, arena, Some(game.clone()));
    assert!(flagcore::is_game(&h.zone, arena, &game));
    // the standalone flags went back as in a reset that ends no game
    assert_eq!(h.evs(), vec![Ev::Lost(a, 0, Cleanup::Other)]);
    assert_eq!(h.carried(a), 0);
    assert_eq!(flagcore::flag_count(&h.zone, arena), 0);

    // the game owns the arena's flags now
    assert!(!flagcore::spawn_flag(&mut h.zone, arena, 0, 300, 300, -1));
    assert_eq!(flagcore::flag_count(&h.zone, arena), 0);
    assert_eq!(h.evs(), vec![]);
}
