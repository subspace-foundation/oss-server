//! The position relay allocates nothing once an arena is warm.
//!
//! `game::relay` runs for every position and weapon packet, so anything it
//! allocates is multiplied by the whole arena's packet rate. It used to build
//! three recipient lists and a packet buffer from nothing each time, and to
//! read four `Net:` settings through a `ConfigFile::get` that built its lookup
//! key on the heap: about 15 allocations per inbound packet, 75,000 a second
//! at 500 players (`docs/performance.md`).
//!
//! This test pushes positions through a warm arena and asserts **zero**
//! allocations. It fails on the parent of the commit that added it, with one
//! allocation for roughly every fifteenth counted byte of work; the older
//! `tests/` flow tests could not have caught it, because none of them sends
//! enough positions for the cost to show.

// The counter is a global allocator wrapper: `unsafe` only to forward to
// `System`.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena};
use oss_proto::ext::{Capabilities, Caps, Frame, Message, Via, msg};
use oss_proto::position::{C2SPosition, WeaponInfo};
use oss_proto::wire::FixedStr;

use oss_server::modules::core as core_mod;
use oss_server::player::{ClientKind, PlayerId, PlayerStatus};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

// Both are per thread: the tests in this file run in parallel.
thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

fn count_alloc() {
    if COUNTING.try_with(Cell::get).unwrap_or(false) {
        let _ = ALLOCS.try_with(|a| a.set(a.get() + 1));
    }
}

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_alloc();
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_alloc();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn counted<T>(f: impl FnOnce() -> T) -> T {
    COUNTING.with(|c| c.set(true));
    let r = f();
    COUNTING.with(|c| c.set(false));
    r
}

/// Players in the arena. Under ASSS's default `General:MaxPlaying` of 100, so
/// every one of them is in a ship and every position is relayed to the rest.
const PLAYERS: usize = 40;
/// Rounds (one position from every player) pushed through before counting
/// starts, to grow every buffer the steady state needs.
const WARM_ROUNDS: usize = 100;
/// Rounds counted.
const COUNTED_ROUNDS: usize = 100;

fn login(zone: &mut Zone, n: u32, features: u16) -> PlayerId {
    let name = format!("alloc{n:04}");
    let p = core_mod::new_connection(zone, ClientKind::Vie, None).expect("slot");
    let mut buf = Vec::new();
    c2s::Login {
        kind: c2s::kind::LOGIN,
        flags: 0,
        name: FixedStr::new(name.as_bytes()),
        password: FixedStr::new(b"x"),
        machine_id: n,
        connect_type: 4,
        timezone_bias: 0,
        unknown1: 0,
        client_version: 134,
        field444: (i32::from(features) << 16) | 444,
        bound_ip: 0,
        permission_id: n,
        server_ip: 0,
        bound_port: 0,
        redirect_id: 0,
        using_proxy: 0,
        unused: 0,
        cont_id: None,
    }
    .encode(&mut buf);
    zone.handle_packet(p, &buf);
    p
}

fn go(zone: &mut Zone, p: PlayerId) {
    let mut buf = Vec::new();
    GoArena {
        ship: 8,
        allow_audio: 0,
        obscenity_filter: 0,
        x_res: 1024,
        y_res: 768,
        arena_type: -3,
        arena: FixedStr::new(b"alloc"),
        optional_graphics: None,
    }
    .encode(&mut buf);
    zone.handle_packet(p, &buf);
}

fn position(x: i16, y: i16, time: u32) -> Vec<u8> {
    let mut buf = Vec::new();
    C2SPosition {
        rotation: 10,
        time,
        x_speed: 100,
        y,
        checksum: 0,
        status: 0,
        x,
        y_speed: 100,
        bounty: 7,
        energy: 1000,
        weapon: WeaponInfo::default(),
        extra: None,
    }
    .encode(&mut buf);
    buf
}

#[test]
fn the_position_relay_allocates_nothing_when_warm() {
    relay_allocates_nothing(|_| 0, |_| false, false);
}

/// Half the arena takes batched positions (S2C `0x39`/`0x3A`), and the
/// flush that sends them is counted as well.
#[test]
fn the_batched_relay_allocates_nothing_when_warm() {
    relay_allocates_nothing(
        |n| {
            if n % 2 == 0 {
                c2s::client_features::BATCH_POSITIONS
            } else {
                0
            }
        },
        |_| false,
        true,
    );
}

/// Half the arena is granted `positions_ext` and gets every position as
/// `POS_EXT` frames from the per-tick flush, which is counted as well.
#[test]
fn the_posext_relay_allocates_nothing_when_warm() {
    relay_allocates_nothing(|_| 0, |n| n % 2 == 0, true);
}

/// Sends `CAPS` offering `positions_ext`, as a client that wants it does.
fn offer_posext(zone: &mut Zone, p: PlayerId) {
    let caps = Frame::control(Message::Caps(Caps {
        ext_protocol: 1,
        api_version: 1,
        caps: Capabilities {
            positions_ext: true,
            ..Capabilities::default()
        },
        packs: vec![],
    }));
    zone.handle_packet(p, &caps.encode(Via::DATAGRAM).expect("encode CAPS"));
}

fn relay_allocates_nothing(
    features: impl Fn(u32) -> u16,
    posext: impl Fn(u32) -> bool,
    flush: bool,
) {
    // Logs real players in to the BUNDLED zone, which since D29 needs a zone
    // password it generates at start. The subject here is allocation, not
    // authentication, so it asks for the open login explicitly.
    let mut zone = ServerBuilder::default_zone()
        .allow_any_login(true)
        .build_zone()
        .expect("zone");
    let mut t = 0u64;
    // drains the outbox the way a transport would, and says how much it
    // took, and how many of those were POS_EXT frames
    let tick = |z: &mut Zone, t: &mut u64, n: u64| -> (usize, usize) {
        let (mut drained, mut frames) = (0, 0);
        for _ in 0..n {
            *t += 1;
            z.set_now(Ticks(*t));
            oss_server::timers::run_due(z);
            let out = z.take_outbox();
            drained += out.items().len();
            frames += out
                .items()
                .iter()
                .filter(|i| out.bytes(i).starts_with(&[0x40, 1, msg::POS_EXT]))
                .count();
            z.return_outbox(out);
        }
        (drained, frames)
    };

    // everyone logs in, enters the arena and takes a ship
    let mut players = Vec::new();
    for n in 0..PLAYERS as u32 {
        players.push(login(&mut zone, n, features(n)));
    }
    tick(&mut zone, &mut t, 20);
    for &p in &players {
        go(&mut zone, p);
    }
    tick(&mut zone, &mut t, 60);
    for &p in &players {
        zone.handle_packet(p, &[c2s::kind::SET_SHIP, 1]);
    }
    tick(&mut zone, &mut t, 20);
    for (n, &p) in players.iter().enumerate() {
        if posext(n as u32) {
            offer_posext(&mut zone, p);
        }
    }
    tick(&mut zone, &mut t, 1);
    let playing = zone
        .players
        .iter()
        .filter(|p| p.status == PlayerStatus::Playing && !p.ship.is_spec())
        .count();
    assert_eq!(playing, PLAYERS, "every player should be in a ship");

    // Spread them over a small area so each position is relayed to the rest.
    // Every packet carries a later `time` than the last from that player:
    // the zone drops a position that is not newer than the one before it, so
    // reusing one packet would measure nothing. They are all built up front,
    // because building one allocates and only the zone's work is counted.
    let rounds = WARM_ROUNDS + COUNTED_ROUNDS;
    let packets: Vec<Vec<Vec<u8>>> = (0..rounds)
        .map(|r| {
            (0..PLAYERS)
                .map(|i| {
                    position(
                        8000 + (i as i16) * 13,
                        8000 + (i as i16) * 7,
                        r as u32 * 10 + 1,
                    )
                })
                .collect()
        })
        .collect();
    let (mut relayed, mut frames) = (0, 0);
    for round in &packets[..WARM_ROUNDS] {
        for (i, pkt) in round.iter().enumerate() {
            zone.handle_packet(players[i], pkt);
        }
        let (r, f) = tick(&mut zone, &mut t, 1);
        relayed += r;
        frames += f;
    }
    // the warm-up has to have relayed to everyone, or this test proves nothing
    // all but the first couple of rounds, where not everyone has a position yet
    // (with batching, only the players that don't batch get one packet per
    // update)
    let legacy = (0..PLAYERS as u32)
        .filter(|&n| features(n) == 0 && !posext(n))
        .count();
    let want = (WARM_ROUNDS - 3) * legacy * (PLAYERS - 1);
    assert!(
        relayed >= want,
        "the warm-up relayed {relayed} packets, expected at least {want}"
    );
    // and every granted player got POS_EXT frames, about one a round each
    let granted = (0..PLAYERS as u32).filter(|&n| posext(n)).count();
    assert!(
        frames >= (WARM_ROUNDS - 3) * granted,
        "the warm-up sent {frames} POS_EXT frames to {granted} granted players"
    );

    let before = ALLOCS.with(Cell::get);
    counted(|| {
        for round in &packets[WARM_ROUNDS..] {
            for (i, pkt) in round.iter().enumerate() {
                zone.handle_packet(players[i], pkt);
            }
            if flush {
                // what the game module's per-tick timer does (the other
                // timers aren't part of the relay, so they aren't counted)
                oss_server::modules::game::flush_batches(&mut zone);
            }
            // drain as a transport would; left to pile up, the outbox's own
            // arena would double a few times and that is not what is measured
            let out = zone.take_outbox();
            zone.return_outbox(out);
        }
    });
    let allocs = ALLOCS.with(Cell::get) - before;
    assert_eq!(
        allocs,
        0,
        "{} relayed positions allocated {allocs} times",
        COUNTED_ROUNDS * PLAYERS
    );
}
