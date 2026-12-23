//! Where a dropped flag lands: on the carrier's side of any wall, and out of
//! reach of the carrier's ship (the touch box from the arena's largest ship
//! radius), for a flag with no game and for the warzone game's drops. Tiles
//! ships fly through (fly-under ones here) are no wall; with no free tile in
//! reach the flag stays under its carrier; a drop at the map's edge stays on
//! the map.

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::position::C2SPosition;
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::config::MemSource;
use oss_server::modules::core as core_mod;
use oss_server::modules::flagcore::{self, FlagInfo, FlagState};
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

/// A map's tile records: `(x, y, tile)`.
fn tile_list(tiles: &[(u32, u32, u32)]) -> Vec<u8> {
    let mut b = Vec::new();
    for &(x, y, t) in tiles {
        b.extend_from_slice(&(x | (y << 12) | (t << 24)).to_le_bytes());
    }
    b
}

/// A wall one tile thick along row `y`, from column 100 to column 300.
fn wall_row(y: u32) -> Vec<u8> {
    let tiles: Vec<(u32, u32, u32)> = (100..=300).map(|x| (x, y, 1)).collect();
    tile_list(&tiles)
}

impl H {
    fn new(arena_conf: &str, map: Option<Vec<u8>>) -> Self {
        let mut src = MemSource::new([
            ("conf/global.conf", ""),
            (
                "conf/passwd.conf",
                "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
            ),
            ("conf/groupdef.conf", "[default]\n"),
            ("conf/staff.conf", ""),
            ("arenas/(default)/arena.conf", arena_conf),
        ]);
        if let Some(m) = map {
            src.insert("maps/test.lvl", m);
        }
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

    /// Puts `p`'s ship at the centre of tile `(x, y)`.
    fn at(&mut self, p: PlayerId, x: i16, y: i16) {
        let mut buf = Vec::new();
        C2SPosition {
            time: self.t as u32 + 1,
            x: x * 16 + 8,
            y: y * 16 + 8,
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
}

/// The clients' touch test: whether a ship of `radius` at the centre of tile
/// `(px, py)` touches a flag on tile `(x, y)`.
fn touches(radius: i32, px: i16, py: i16, x: i16, y: i16) -> bool {
    let (sx, sy, r) = (i32::from(px) * 16 + 8, i32::from(py) * 16 + 8, radius + 1);
    let (fx, fy) = (i32::from(x) * 16, i32::from(y) * 16);
    sx + r > fx && sx - r < fx + 16 && sy + r > fy && sy - r < fy + 16
}

/// An arena with no flag game, `extra` added to its settings.
fn no_game(extra: &str, map: Option<Vec<u8>>) -> (H, PlayerId, ArenaId) {
    let conf = format!("[General]\nMap = test.lvl\n[Flag]\nCarryFlags = 1\n{extra}");
    let mut h = H::new(&conf, map);
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    (h, a, arena)
}

#[test]
fn a_flag_dropped_against_a_thin_wall_lands_on_the_carriers_side() {
    // the wall is just above the carrier: a search that scans rows from the
    // top would find the tiles past the wall first
    let (mut h, a, arena) = no_game("", Some(wall_row(199)));
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 220, 200, -1));
    h.at(a, 200, 200);
    h.touch(a, 0);
    assert_eq!(h.flag(arena, 0).carrier, Some(a));
    h.send(a, &[c2s::kind::DROP_FLAGS]);
    let f = h.flag(arena, 0);
    assert_eq!(f.state, FlagState::OnMap);
    assert!(f.y >= 200, "on the carrier's side of the wall: {f:?}");
    assert!(!touches(14, 200, 200, f.x, f.y), "out of reach: {f:?}");
    assert!((f.x - 200).abs() <= 3 && (f.y - 200).abs() <= 3, "{f:?}");
}

#[test]
fn a_large_ship_radius_drops_outside_its_touch_box() {
    let (mut h, a, arena) = no_game("[Spider]\nRadius = 40\n", None);
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 300, 300, -1));
    h.at(a, 200, 200);
    h.touch(a, 0);
    h.send(a, &[c2s::kind::DROP_FLAGS]);
    let f = h.flag(arena, 0);
    assert_eq!(f.state, FlagState::OnMap);
    // the largest radius in the arena, whatever the carrier flies
    assert!(!touches(40, 200, 200, f.x, f.y), "out of reach: {f:?}");
    assert!(
        (f.x - 200).abs() <= 5 && (f.y - 200).abs() <= 5,
        "near: {f:?}"
    );
}

#[test]
fn a_warzone_drop_never_lands_beyond_a_thin_wall() {
    let conf = "[General]\nMap = test.lvl\n[Modules]\nAttachModules = fg_wz\n\
        [Flag]\nFlagCount = 1\nSpawnX = 200\nSpawnY = 220\nSpawnRadius = 1\nDropRadius = 4\n\
        WinDelay = 100000\n";
    let mut h = H::new(conf, Some(wall_row(199)));
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    h.tick(500);
    assert_eq!(h.flag(arena, 0).state, FlagState::OnMap);
    // drop it twenty times against the wall: half the drop circle is beyond it
    for i in 0..20 {
        h.at(a, 200, 200);
        h.touch(a, 0);
        assert_eq!(h.flag(arena, 0).carrier, Some(a), "pickup {i}");
        h.send(a, &[c2s::kind::DROP_FLAGS]);
        let f = h.flag(arena, 0);
        assert_eq!(f.state, FlagState::OnMap, "drop {i}");
        assert!(f.y >= 200, "drop {i} on the carrier's side: {f:?}");
        h.tick(1);
    }
}

/// A square of fly-under tiles (176) from `lo` to `hi` on both axes.
fn fly_under(lo: u32, hi: u32) -> Vec<u8> {
    let tiles: Vec<(u32, u32, u32)> = (lo..=hi)
        .flat_map(|x| (lo..=hi).map(move |y| (x, y, 176)))
        .collect();
    tile_list(&tiles)
}

#[test]
fn a_carrier_among_fly_under_tiles_drops_the_flag_out_of_reach() {
    // ships fly through fly-under tiles, so they are no wall to the search:
    // the flag lands on the first empty tile past them, not under the carrier
    let (mut h, a, arena) = no_game("", Some(fly_under(197, 203)));
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 220, 200, -1));
    h.at(a, 200, 200);
    h.touch(a, 0);
    assert_eq!(h.flag(arena, 0).carrier, Some(a));
    h.send(a, &[c2s::kind::DROP_FLAGS]);
    let f = h.flag(arena, 0);
    assert_eq!(f.state, FlagState::OnMap);
    assert!(!touches(14, 200, 200, f.x, f.y), "out of reach: {f:?}");
    assert!(
        !(197..=203).contains(&f.x) || !(197..=203).contains(&f.y),
        "on an empty tile: {f:?}"
    );
    assert!((f.x - 200).abs() <= 5 && (f.y - 200).abs() <= 5, "{f:?}");
}

#[test]
fn a_warzone_carrier_among_fly_under_tiles_drops_near_them() {
    // the spawn centre is far away, so a drop that found no reachable tile
    // and fell back to it shows
    let conf = "[General]\nMap = test.lvl\n[Modules]\nAttachModules = fg_wz\n\
        [Flag]\nFlagCount = 1\nSpawnX = 500\nSpawnY = 500\nSpawnRadius = 1\nDropRadius = 2\n\
        WinDelay = 100000\n";
    let mut h = H::new(conf, Some(fly_under(196, 204)));
    let a = h.player("alpha", 0);
    let arena = h.arena(a);
    h.tick(500);
    assert_eq!(h.flag(arena, 0).state, FlagState::OnMap);
    for i in 0..20 {
        h.at(a, 200, 200);
        h.touch(a, 0);
        assert_eq!(h.flag(arena, 0).carrier, Some(a), "pickup {i}");
        h.send(a, &[c2s::kind::DROP_FLAGS]);
        let f = h.flag(arena, 0);
        assert_eq!(f.state, FlagState::OnMap, "drop {i}");
        assert!(
            (f.x - 200).abs() <= 12 && (f.y - 200).abs() <= 12,
            "drop {i} near the carrier: {f:?}"
        );
        assert!((f.x, f.y) != (200, 200), "drop {i} not under them: {f:?}");
        h.tick(1);
    }
}

#[test]
fn with_no_free_tile_in_reach_the_flag_stays_under_the_carrier() {
    // a one-tile pocket: walls on all four sides, so nothing the ship can
    // reach is out of its touch box
    let walls = tile_list(&[(200, 199, 1), (199, 200, 1), (201, 200, 1), (200, 201, 1)]);
    let (mut h, a, arena) = no_game("", Some(walls));
    assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 220, 200, -1));
    h.at(a, 200, 200);
    h.touch(a, 0);
    h.send(a, &[c2s::kind::DROP_FLAGS]);
    let f = h.flag(arena, 0);
    assert_eq!(f.state, FlagState::OnMap);
    assert_eq!((f.x, f.y), (200, 200), "{f:?}");
}

#[test]
fn a_drop_at_the_map_edge_stays_on_the_map() {
    for (cx, cy) in [(0, 0), (1023, 1023), (0, 512), (1023, 0)] {
        let (mut h, a, arena) = no_game("", None);
        assert!(flagcore::spawn_flag(&mut h.zone, arena, 0, 512, 512, -1));
        h.at(a, cx, cy);
        h.touch(a, 0);
        assert_eq!(h.flag(arena, 0).carrier, Some(a), "pickup at {cx},{cy}");
        h.send(a, &[c2s::kind::DROP_FLAGS]);
        let f = h.flag(arena, 0);
        assert_eq!(f.state, FlagState::OnMap);
        assert!(
            (0..1024).contains(&f.x) && (0..1024).contains(&f.y),
            "on the map: {f:?}"
        );
        assert!(!touches(14, cx, cy, f.x, f.y), "out of reach: {f:?}");
        assert!(
            (f.x - cx).abs() <= 3 && (f.y - cy).abs() <= 3,
            "near {cx},{cy}: {f:?}"
        );
    }
}
