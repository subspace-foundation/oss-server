//! Flags another module holds apart from the arena's flag game
//! (`flagcore::hold_flag`, as the quest host's flags): left out of the team
//! counts, the carry limit and the warzone win, and put back on the clients
//! after a win. Also where a flag with no game lands when dropped.

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::position::C2SPosition;
use oss_proto::s2c;
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::config::MemSource;
use oss_server::modules::core as core_mod;
use oss_server::modules::fake::Fake;
use oss_server::modules::flagcore::{self, FlagInfo, FlagState};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId, Ship};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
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
        // with fake players, as a quest NPC is one
        let mut modules = oss_server::modules::DEFAULT_MODULES.to_vec();
        modules.push("fake");
        let mut zone = ServerBuilder::with_source(src)
            .modules(modules)
            .build_zone()
            .expect("zone");
        // fm_normal picks at random between equally populated teams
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

    fn take(&mut self, p: PlayerId) -> Vec<Vec<u8>> {
        self.lo.take(p).into_iter().map(|(d, _)| d).collect()
    }

    fn player(&mut self, name: &str, ship: u8) -> PlayerId {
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

    fn at(&mut self, p: PlayerId, x_tile: i16, y_tile: i16) {
        let mut buf = Vec::new();
        C2SPosition {
            time: self.t as u32 + 1,
            x: x_tile * 16 + 8,
            y: y_tile * 16 + 8,
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
    }

    fn touch(&mut self, p: PlayerId, fid: i16) {
        let mut buf = Vec::new();
        c2s::PickupFlag { flag_id: fid }.encode(&mut buf);
        self.send(p, &buf);
    }

    fn drop_flags(&mut self, p: PlayerId) {
        self.send(p, &[c2s::kind::DROP_FLAGS]);
    }

    fn kill(&mut self, killed: PlayerId, killer: PlayerId) {
        let mut buf = Vec::new();
        c2s::Death {
            killer: killer.0 as i16,
            bounty: 0,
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

    fn flag(&self, a: ArenaId, fid: usize) -> FlagInfo {
        flagcore::get_flag(&self.zone, a, fid).expect("flag")
    }

    /// Holds slot `fid` and puts its flag on the map, as the quest host does.
    fn place_held(&mut self, a: ArenaId, fid: usize, x: i16, y: i16, freq: i16) {
        assert!(flagcore::hold_flag(&mut self.zone, a, fid));
        flagcore::set_flag(&mut self.zone, a, fid, FlagInfo::on_map(x, y, freq));
        self.lo.collect(&mut self.zone);
    }
}

/// Whether a flag at tile `(x, y)` is out of reach of a ship (radius 14)
/// at the centre of tile `(px, py)`, by the clients' own test (the ship's box
/// is its radius plus a pixel each way), and still close by: at most three
/// tiles off on either axis.
fn dropped_near(x: i16, y: i16, px: i16, py: i16) -> bool {
    let (sx, sy, r) = (i32::from(px) * 16 + 8, i32::from(py) * 16 + 8, 15);
    let (fx, fy) = (i32::from(x) * 16, i32::from(y) * 16);
    let touched = sx + r > fx && sx - r < fx + 16 && sy + r > fy && sy - r < fy + 16;
    !touched && (x - px).abs() <= 3 && (y - py).abs() <= 3
}

fn of(pkts: &[Vec<u8>], kind: u8) -> Vec<Vec<u8>> {
    pkts.iter().filter(|d| d[0] == kind).cloned().collect()
}

/// Two warzone flags, at most one carried at a time.
const WARZONE: &str = "[Modules]\nAttachModules = fg_wz\n\
    [Flag]\nFlagCount = 2\nCarryFlags = 2\nSpawnX = 512\nSpawnY = 512\nSpawnRadius = 5\n\
    DropRadius = 1\nWinDelay = 50\n[Team]\nDesiredTeams = 2\n";

/// The held quest flag's slot: past the game's two.
const HELD: usize = 2;

#[test]
fn a_warzone_arena_with_a_held_flag_is_still_won_and_keeps_it() {
    let mut h = H::new(WARZONE);
    let a = h.player("alpha", 0);
    let b = h.player("bravo", 1);
    assert_eq!(h.zone.players.get(b).map(|p| p.freq), Some(1));
    let arena = h.arena(a);
    h.tick(500);
    assert_eq!(flagcore::flag_count(&h.zone, arena), 2, "the game's two");

    // a quest flag on the map, owned by bravo's team
    h.place_held(arena, HELD, 700, 700, 1);
    assert!(flagcore::is_held(&h.zone, arena, HELD));
    assert_eq!(h.flag(arena, HELD).state, FlagState::OnMap);
    assert_eq!(
        flagcore::count_freq_flags(&h.zone, arena, 1),
        0,
        "a held flag is no team's flag"
    );

    // bravo takes and drops both of the game's flags: they own them all
    h.at(b, 600, 600);
    h.touch(b, 0);
    h.drop_flags(b);
    h.touch(b, 1);
    h.drop_flags(b);
    assert_eq!(flagcore::count_freq_flags(&h.zone, arena, 1), 2);

    // the quest moves its flag before the countdown runs out: no restart
    h.tick(30);
    flagcore::set_flag(&mut h.zone, arena, HELD, FlagInfo::on_map(710, 710, 1));
    h.take(a);
    h.tick(30);
    let got = h.take(a);
    let win = of(&got, s2c::kind::FLAG_VICTORY);
    assert_eq!(win.len(), 1, "the game's countdown wasn't restarted");
    assert_eq!(s2c::FlagVictory::decode(&win[0]).expect("0x14").freq, 1);

    // the game's flags are off; the held one stays and is shown again after
    // the victory packet, which clears every flag on a client
    assert_eq!(h.flag(arena, 0).state, FlagState::None);
    let held = h.flag(arena, HELD);
    assert_eq!((held.state, held.x, held.y), (FlagState::OnMap, 710, 710));
    let v = got
        .iter()
        .position(|d| d[0] == s2c::kind::FLAG_VICTORY)
        .expect("victory");
    let again: Vec<s2c::FlagLocation> = got[v..]
        .iter()
        .filter(|d| d[0] == s2c::kind::FLAG_LOCATION)
        .map(|d| s2c::FlagLocation::decode(d).expect("0x12"))
        .collect();
    assert!(
        again
            .iter()
            .any(|l| (l.flag_id, l.x, l.y) == (HELD as u16, 710, 710)),
        "{again:?}"
    );

    // the next game spawns its own two flags and leaves the held one alone
    h.tick(500);
    assert_eq!(h.flag(arena, 0).state, FlagState::OnMap);
    assert_eq!(h.flag(arena, HELD).x, 710);
}

#[test]
fn a_held_flag_is_outside_the_carry_limit_and_lands_near_its_carrier() {
    let mut h = H::new(WARZONE);
    let a = h.player("alpha", 0);
    let b = h.player("bravo", 1);
    let arena = h.arena(a);
    h.tick(500);
    h.place_held(arena, HELD, 300, 300, -1);

    // alpha carries the held flag and may still take one of the game's
    h.at(a, 300, 300);
    h.touch(a, HELD as i16);
    assert_eq!(h.flag(arena, HELD).carrier, Some(a));
    assert_eq!(flagcore::count_player_flags(&h.zone, arena, a), 0);
    h.touch(a, 0);
    assert_eq!(h.flag(arena, 0).carrier, Some(a), "the game's carry limit");
    // a second game flag is past the limit
    h.touch(a, 1);
    assert_eq!(h.flag(arena, 1).state, FlagState::OnMap);

    // bravo, also carrying a game flag, kills alpha: the held flag passes
    // whatever the limit, and the game flag over the limit does not
    h.at(b, 400, 400);
    h.touch(b, 1);
    assert_eq!(h.flag(arena, 1).carrier, Some(b));
    h.kill(a, b);
    assert_eq!(h.flag(arena, HELD).carrier, Some(b), "held: passed on");
    assert_ne!(
        h.flag(arena, 0).carrier,
        Some(b),
        "game flag: over the limit"
    );

    // bravo drops: the held flag lands neutral near them, out of reach of
    // their ship
    h.drop_flags(b);
    let f = h.flag(arena, HELD);
    assert_eq!((f.state, f.freq), (FlagState::OnMap, -1));
    assert!(dropped_near(f.x, f.y, 400, 400), "{f:?}");
    assert!(flagcore::is_held(&h.zone, arena, HELD));
}

#[test]
fn holding_and_releasing_repeat_safely_and_a_turf_arena_holds_none() {
    let mut h = H::new(WARZONE);
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    assert!(flagcore::hold_flag(&mut h.zone, arena, HELD));
    assert!(flagcore::hold_flag(&mut h.zone, arena, HELD));
    assert!(!flagcore::hold_flag(
        &mut h.zone,
        arena,
        flagcore::MAX_FLAGS
    ));
    flagcore::release_flag(&mut h.zone, arena, HELD);
    flagcore::release_flag(&mut h.zone, arena, HELD);
    assert!(!flagcore::is_held(&h.zone, arena, HELD));

    let mut t = H::new("[Modules]\nAttachModules = fg_turf\n");
    let p = t.player("turf-pilot", 0);
    let turf = t.arena(p);
    assert!(!flagcore::hold_flag(&mut t.zone, turf, 0));
    assert!(!flagcore::is_held(&t.zone, turf, 0));
}

#[test]
fn another_game_put_in_charge_takes_held_flags_back() {
    let mut h = H::new(WARZONE);
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    h.tick(500);
    h.place_held(arena, HELD, 300, 300, -1);
    h.at(a, 300, 300);
    h.touch(a, HELD as i16);
    flagcore::replace_game(&mut h.zone, arena, None);
    assert!(!flagcore::is_held(&h.zone, arena, HELD));
    assert!(flagcore::get_flag(&h.zone, arena, HELD).is_none_or(|f| f.state == FlagState::None));
    assert_eq!(h.zone.players.get(a).map(|p| p.flags_carried), Some(0));
}

#[test]
fn a_flag_with_no_game_is_not_dropped_on_its_carriers_own_tile() {
    let mut h = H::new("[Flag]\nCarryFlags = 1\n");
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 200, 200, -1));
    h.at(a, 200, 200);
    h.touch(a, 0);
    assert_eq!(h.flag(arena, 0).carrier, Some(a));
    h.drop_flags(a);
    let f = h.flag(arena, 0);
    assert_eq!(f.state, FlagState::OnMap);
    assert!(dropped_near(f.x, f.y, 200, 200), "{f:?}");
    // standing still, the player doesn't touch it: it stays on the map
    h.at(a, 200, 200);
    assert_eq!(h.flag(arena, 0).state, FlagState::OnMap);
}

#[test]
fn a_fake_killer_does_not_carry_off_a_held_flag() {
    let mut h = H::new(WARZONE);
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    h.tick(500);
    h.place_held(arena, HELD, 300, 300, -1);
    h.at(a, 300, 300);
    h.touch(a, HELD as i16);
    h.touch(a, 0);
    assert_eq!(h.flag(arena, HELD).carrier, Some(a));
    let fake = h.zone.iface::<dyn Fake>().expect("fake module");
    let npc = fake
        .create(&mut h.zone, "quest-npc", arena, Ship(0), 1)
        .expect("a fake player");
    h.tick(2);

    h.at(a, 320, 330);
    h.kill(a, npc);
    // the held flag lands near the victim; the game's flag goes the game's way
    let f = h.flag(arena, HELD);
    assert_eq!((f.state, f.carrier), (FlagState::OnMap, None), "{f:?}");
    assert!(dropped_near(f.x, f.y, 320, 330), "{f:?}");
    assert_ne!(h.flag(arena, 0).carrier, Some(npc));
    assert_eq!(h.zone.players.get(npc).map(|p| p.flags_carried), Some(0));
}

#[test]
fn kill_points_for_flags_leave_held_flags_out() {
    let conf = format!(
        "{}[Kill]\nFixedKillReward = 0\nPointsPerKilledFlag = 100\nPointsPerCarriedFlag = 10\n",
        WARZONE.replace("fg_wz", "fg_wz points_kill")
    );
    let mut h = H::new(&conf);
    let a = h.player("alpha", 0);
    let b = h.player("bravo", 1);
    let arena = h.arena(a);
    h.tick(500);
    h.place_held(arena, HELD, 300, 300, -1);
    assert!(flagcore::hold_flag(&mut h.zone, arena, HELD + 1));
    flagcore::set_flag(&mut h.zone, arena, HELD + 1, FlagInfo::on_map(310, 310, -1));
    // alpha carries one held flag and one of the game's; bravo one held flag
    h.touch(a, HELD as i16);
    h.touch(a, 0);
    h.touch(b, (HELD + 1) as i16);
    let before = h.zone.players.get(b).map_or(0, |p| p.score.kill_points);
    h.kill(a, b);
    let after = h.zone.players.get(b).map_or(0, |p| p.score.kill_points);
    // one killed flag of the game's (100); bravo carries none of the game's
    assert_eq!(after - before, 100);
}

#[test]
fn the_warzone_game_leaves_a_held_slot_in_its_range_alone() {
    // a held slot the game would use itself: it is not spawned, and the game
    // is won with the rest
    let mut h = H::new(WARZONE);
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    assert!(flagcore::hold_flag(&mut h.zone, arena, 1));
    h.tick(500);
    assert_eq!(h.flag(arena, 0).state, FlagState::OnMap);
    assert_eq!(h.flag(arena, 1).state, FlagState::None, "not spawned");
    // alpha's team takes the game's one flag: that is a win
    h.at(a, 600, 600);
    h.touch(a, 0);
    h.drop_flags(a);
    h.take(a);
    h.tick(60);
    let win = of(&h.take(a), s2c::kind::FLAG_VICTORY);
    assert_eq!(win.len(), 1, "won with the game's own flags");
    assert_eq!(s2c::FlagVictory::decode(&win[0]).expect("0x14").freq, 0);
}
