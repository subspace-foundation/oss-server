//! `autowarp` (ASSS `funky:autowarp`): entering a region with an `rAWP`
//! chunk warps the player in the arena, or sends them to another arena and
//! warps them there once they are in.

use oss_formats::{AutoWarp, Chunk, Level, Metadata, Region, RegionBitmap, RegionChunk};
use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::position::C2SPosition;
use oss_proto::s2c::{self, WarpTo};
use oss_proto::wire::FixedStr;

use oss_server::config::MemSource;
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

fn name16(s: &str) -> [u8; 16] {
    let mut a = [0u8; 16];
    a[..s.len()].copy_from_slice(s.as_bytes());
    a
}

/// A map with a 10x10 region at (`10 * i + 100`, 100) for each chunk list.
fn map(regions: Vec<Vec<RegionChunk>>) -> Vec<u8> {
    let chunks = regions
        .into_iter()
        .enumerate()
        .map(|(i, extra)| {
            let mut tiles = RegionBitmap::new();
            let x0 = 100 + 20 * i as u32;
            for x in x0..x0 + 10 {
                for y in 100..110 {
                    tiles.set(x, y, true);
                }
            }
            let mut r = Region::new(format!("r{i}"), &tiles);
            r.chunks.extend(extra);
            Chunk::Region(r)
        })
        .collect();
    Level {
        metadata: Some(Metadata {
            reserved: 0,
            chunks,
        }),
        ..Level::default()
    }
    .to_bytes()
}

fn warp(x: i16, y: i16, arena: Option<&str>) -> Vec<RegionChunk> {
    vec![RegionChunk::AutoWarp(AutoWarp {
        x,
        y,
        arena: arena.map(name16),
    })]
}

impl H {
    fn new(map: Vec<u8>) -> Self {
        let mut src = MemSource::new([
            ("conf/global.conf", ""),
            (
                "conf/passwd.conf",
                "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
            ),
            ("conf/groupdef.conf", ""),
            ("conf/staff.conf", ""),
            (
                "arenas/(default)/arena.conf",
                "[General]\nMap = test.lvl\n[Misc]\nRegionCheckInterval = 50\n",
            ),
        ]);
        src.insert("maps/test.lvl", map);
        let mut zone = ServerBuilder::with_source(src).build_zone().expect("zone");
        zone.res.insert(oss_server::prng::Prng::new(1));
        // loaded under its ASSS name, as modules.conf lists it
        oss_server::module::load(&mut zone, "funky:autowarp").expect("load");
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

    /// Flies `p` to the tile, waiting out the region check interval first,
    /// and returns what the player was sent.
    fn fly(&mut self, p: PlayerId, x: i16, y: i16) -> Vec<Vec<u8>> {
        self.tick(60);
        self.take(p);
        let pos = C2SPosition {
            time: self.t as u32 + 1,
            x: x * 16,
            y: y * 16,
            ..Default::default()
        };
        let mut buf = Vec::new();
        pos.encode(&mut buf);
        self.send(p, &buf);
        self.take(p)
    }

    fn arena_name(&self, p: PlayerId) -> String {
        let a = self
            .zone
            .players
            .get(p)
            .and_then(|p| p.arena)
            .expect("arena");
        self.zone.arenas.get(a).expect("arena").name.clone()
    }
}

fn warps(pkts: &[Vec<u8>]) -> Vec<(i16, i16)> {
    pkts.iter()
        .filter(|d| d[0] == s2c::kind::WARP_TO)
        .map(|d| {
            let w = WarpTo::decode(d).expect("warp");
            (w.x, w.y)
        })
        .collect()
}

#[test]
fn in_arena_warps() {
    let mut h = H::new(map(vec![
        warp(500, 600, None),
        warp(-1, 300, None),
        warp(400, -1, None),
        // the 20-byte form with an empty arena name warps in the arena
        warp(10, 20, Some("")),
        // no rAWP: nothing
        vec![RegionChunk::NoWeapons],
    ]));
    let a = h.player("alpha");
    assert_eq!(warps(&h.fly(a, 50, 50)), vec![]);
    assert_eq!(warps(&h.fly(a, 105, 105)), vec![(500, 600)]);
    // leaving a warp region does nothing
    assert_eq!(warps(&h.fly(a, 50, 50)), vec![]);
    // x = -1 keeps the player's x, y = -1 their y
    assert_eq!(warps(&h.fly(a, 123, 104)), vec![(123, 300)]);
    assert_eq!(warps(&h.fly(a, 50, 50)), vec![]);
    assert_eq!(warps(&h.fly(a, 145, 107)), vec![(400, 107)]);
    assert_eq!(warps(&h.fly(a, 50, 50)), vec![]);
    assert_eq!(warps(&h.fly(a, 165, 105)), vec![(10, 20)]);
    assert_eq!(warps(&h.fly(a, 50, 50)), vec![]);
    assert_eq!(warps(&h.fly(a, 185, 105)), vec![]);
    assert_eq!(h.arena_name(a), "0");
}

#[test]
fn cross_arena_warp() {
    let mut h = H::new(map(vec![
        warp(700, 800, Some("other")),
        warp(-1, 900, Some("keepx")),
        // a tile of 0 leaves the player where the arena puts them
        warp(0, 0, Some("plain")),
    ]));
    let a = h.player("alpha");
    let got = h.fly(a, 105, 105);
    // not warped where they are: sent to the other arena first
    assert_eq!(warps(&got), vec![]);
    h.tick(30);
    assert_eq!(h.arena_name(a), "other");
    let got = h.take(a);
    let entering = got
        .iter()
        .position(|d| d[0] == s2c::kind::ENTERING_ARENA)
        .expect("entered");
    // ASSS sends the warp right after "entering arena", in the new arena
    assert_eq!(got[entering + 1][0], s2c::kind::WARP_TO);
    assert_eq!(warps(&got), vec![(700, 800)]);
    // still in their ship
    assert_eq!(h.zone.players.get(a).expect("p").ship.0, 0);

    h.send(a, &[c2s::kind::SET_SHIP, 0]);
    h.fly(a, 50, 50);
    h.fly(a, 124, 103);
    h.tick(30);
    assert_eq!(h.arena_name(a), "keepx");
    assert_eq!(warps(&h.take(a)), vec![(124, 900)]);

    h.send(a, &[c2s::kind::SET_SHIP, 0]);
    h.fly(a, 50, 50);
    h.fly(a, 145, 105);
    h.tick(30);
    assert_eq!(h.arena_name(a), "plain");
    assert_eq!(warps(&h.take(a)), vec![]);

    // A go made before the player is in (a ?go, an arena request) replaces
    // the warp's: they arrive where that arena puts them, not at its tile.
    h.send(a, &[c2s::kind::SET_SHIP, 0]);
    h.fly(a, 50, 50);
    h.fly(a, 105, 105); // on its way to "other", at (700, 800)
    let req = oss_server::modules::arenaman::GoRequest {
        name: "keepx".into(),
        ship: oss_server::player::Ship(0),
        resolution: (1024, 768),
        want_all_lvz: false,
        accept_audio: false,
        obscenity_filter: false,
    };
    oss_server::modules::arenaman::go(&mut h.zone, a, req);
    h.tick(30);
    assert_eq!(h.arena_name(a), "keepx");
    assert_eq!(warps(&h.take(a)), vec![]);
}
