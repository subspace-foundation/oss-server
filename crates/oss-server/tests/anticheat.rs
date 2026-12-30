//! The anti-cheat module: off by default, log-only unless told otherwise,
//! no findings for a client playing at the limits of its ship, and the
//! physics checks against oss-sim's validation.

use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::position::{C2SPosition, WeaponInfo, weapon_type};
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::config::MemSource;
use oss_server::modules::anticheat::{CheatSuspected, Check, trust};
use oss_server::modules::core as core_mod;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::registry::{Owner, Scope};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

/// A Warbird roughly as in the ASSS sample zone.
const SHIP: &str = "[Warbird]\nBulletFireDelay = 50\nMultiFireDelay = 50\nMaxGuns = 2\nMaxBombs = 1\n\
InitialEnergy = 1500\nMaximumEnergy = 1700\nInitialRecharge = 400\nMaximumRecharge = 1150\n\
InitialSpeed = 2010\nMaximumSpeed = 3250\nInitialRotation = 200\nMaximumRotation = 300\n\
InitialThrust = 16\nMaximumThrust = 20\nBulletFireEnergy = 20\n[Misc]\nBounceFactor = 22\n";

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    seen: Arc<Mutex<Vec<Check>>>,
}

impl H {
    fn new(ac: &str) -> Self {
        Self::with(ac, "")
    }

    fn with(ac: &str, extra: &str) -> Self {
        Self::with_map(ac, extra, None)
    }

    /// `map` is a raw (uncompressed) `.lvl` tile list.
    fn with_map(ac: &str, extra: &str, map: Option<Vec<u8>>) -> Self {
        let arena = format!("{SHIP}{extra}[AntiCheat]\n{ac}");
        let mut src = MemSource::new([
            ("conf/global.conf", String::new()),
            (
                "conf/passwd.conf",
                "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_owned(),
            ),
            (
                "conf/groupdef.conf",
                "[default]\ncmd_trust = 1\nprivcmd_trust = 1\ncmd_go = 1\n".to_owned(),
            ),
            ("conf/staff.conf", String::new()),
            ("arenas/(default)/arena.conf", arena),
        ]);
        if let Some(m) = map {
            src.insert("maps/test.lvl", m);
        }
        let mut zone = ServerBuilder::with_source(src).build_zone().expect("zone");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        zone.on::<CheatSuspected>(Owner(999), Scope::Global, move |_, ev| {
            s.lock().expect("lock").push(ev.check);
        });
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            seen,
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

    fn player(&mut self, name: &str) -> PlayerId {
        self.player_in(name, None)
    }

    /// A player in the arena named `arena`, or in any public arena.
    fn player_in(&mut self, name: &str, arena: Option<&str>) -> PlayerId {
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
        self.zone.handle_packet(p, &buf);
        self.tick(10);
        buf.clear();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: if arena.is_some() { -3 } else { -1 },
            arena: FixedStr::new(arena.unwrap_or("").as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(10);
        self.zone.handle_packet(p, &[c2s::kind::SET_SHIP, 0]);
        self.tick(1);
        p
    }

    /// A full position packet.
    #[allow(clippy::too_many_arguments)]
    fn send_pos(
        &mut self,
        p: PlayerId,
        time: u32,
        x: i16,
        y: i16,
        xs: i16,
        energy: i16,
        kind: u8,
        level: u8,
    ) {
        let mut w = WeaponInfo::default();
        w.set_kind(kind);
        w.set_level(level);
        let mut buf = Vec::new();
        C2SPosition {
            time,
            x,
            y,
            x_speed: xs,
            energy,
            weapon: w,
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.lo.collect(&mut self.zone);
    }

    /// Standing still at (8000, 8000) with ordinary energy, firing `kind`.
    fn pos(&mut self, p: PlayerId, time: u32, kind: u8, level: u8) {
        self.send_pos(p, time, 8000, 8000, 0, 1000, kind, level);
    }

    /// A position packet with the client's flash bit set: a warp, a portal
    /// or an uncloak, as the client tells it.
    fn flash_pos(&mut self, p: PlayerId, time: u32, x: i16, y: i16, energy: i16) {
        let mut buf = Vec::new();
        C2SPosition {
            time,
            x,
            y,
            energy,
            status: oss_proto::position::status::FLASH,
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.lo.collect(&mut self.zone);
    }

    fn seen(&self) -> Vec<Check> {
        self.seen.lock().expect("lock").clone()
    }

    fn ship(&self, p: PlayerId) -> u8 {
        self.zone.players.get(p).map_or(99, |x| x.ship.0)
    }

    fn texts(&mut self, p: PlayerId) -> Vec<String> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d[0] == s2c::kind::CHAT)
            .map(|(d, _)| {
                String::from_utf8_lossy(&S2CChat::decode(&d).expect("chat").0.text).into_owned()
            })
            .collect()
    }
}

#[test]
fn off_by_default() {
    let mut h = H::new("");
    let p = h.player("alice");
    for i in 0..10 {
        h.pos(p, 1000 + i * 5, weapon_type::BULLET, 3);
    }
    h.send_pos(p, 1100, 16000, 16000, 30000, 30000, 0, 0);
    assert!(h.seen().is_empty());
    assert_eq!(trust(&h.zone, p), 100);
}

#[test]
fn honest_play_at_the_limits() {
    let mut h = H::new("Enabled = 1\nAction = 2\n");
    let p = h.player("alice");
    // a minute of flying flat out and firing at the ship's limits: top speed
    // (3250 px/10 s), highest gun level, shots exactly BulletFireDelay apart
    let start = h.t as u32;
    let mut x = 2000i32;
    for i in 0..120u32 {
        h.tick(50);
        x += 3250 * 50 / 1000;
        if x > 15000 {
            // wrap round: a ?warpto, which the server excuses
            x = 2000;
            oss_server::modules::anticheat::excuse(
                &mut h.zone,
                p,
                oss_server::modules::anticheat::Excuse::Jump,
            );
        }
        let t = start + i * 50;
        h.send_pos(p, t, x as i16, 8000, 3250, 1000, weapon_type::BULLET, 1);
    }
    assert!(h.seen().is_empty(), "{:?}", h.seen());
    assert_eq!(h.ship(p), 0);
}

#[test]
fn log_only_by_default_when_enabled() {
    let mut h = H::new("Enabled = 1\n");
    let p = h.player("alice");
    h.pos(p, 1000, weapon_type::BULLET, 0);
    h.pos(p, 1010, weapon_type::BULLET, 0);
    assert_eq!(h.seen(), vec![Check::FireRate]);
    assert_eq!(trust(&h.zone, p), 90);
    assert_eq!(h.ship(p), 0, "Action = 0 only logs");
    // a check counts once per cooldown
    h.pos(p, 1020, weapon_type::BULLET, 0);
    assert_eq!(h.seen().len(), 1);
    // over-level guns
    h.pos(p, 1200, weapon_type::BULLET, 2);
    assert_eq!(h.seen(), vec![Check::FireRate, Check::WeaponLevel]);
}

#[test]
fn duplicate_packets_are_not_shots() {
    let mut h = H::new("Enabled = 1\n");
    let p = h.player("alice");
    h.pos(p, 1000, weapon_type::BULLET, 0);
    h.pos(p, 1000, weapon_type::BULLET, 0);
    assert!(h.seen().is_empty(), "{:?}", h.seen());
}

#[test]
fn ball_carrier_gets_the_flagger_upgrade() {
    let soccer = "[Soccer]\nBallCount = 1\nSpawnX = 512\nSpawnY = 512\nSpawnRadius = 1\nUseFlagger = 1\n\
                  [Flag]\nFlaggerGunUpgrade = 1\n";
    let mut h = H::with("Enabled = 1\n", soccer);
    let p = h.player("alice");
    let arena = h.zone.players.get(p).and_then(|x| x.arena).expect("arena");
    let ball = oss_server::modules::balls::balls(&h.zone, arena)[0];
    let mut buf = Vec::new();
    c2s::PickupBall {
        ball_id: 0,
        time: ball.time,
    }
    .encode(&mut buf);
    h.zone.handle_packet(p, &buf);
    assert_eq!(
        oss_server::modules::balls::balls(&h.zone, arena)[0].carrier,
        Some(p)
    );
    // level 3 guns on a MaxGuns = 2 ship: legitimate while carrying the ball
    h.pos(p, 1000, weapon_type::BULLET, 2);
    assert!(h.seen().is_empty(), "{:?}", h.seen());
    // without UseFlagger the same shot is a finding
    let mut h2 = H::with(
        "Enabled = 1\n",
        "[Soccer]\nBallCount = 1\nSpawnX = 512\nSpawnY = 512\nSpawnRadius = 1\nUseFlagger = 0\n",
    );
    let q = h2.player("bob");
    let a2 = h2.zone.players.get(q).and_then(|x| x.arena).expect("arena");
    let ball = oss_server::modules::balls::balls(&h2.zone, a2)[0];
    let mut buf = Vec::new();
    c2s::PickupBall {
        ball_id: 0,
        time: ball.time,
    }
    .encode(&mut buf);
    h2.zone.handle_packet(q, &buf);
    h2.pos(q, 1000, weapon_type::BULLET, 2);
    assert_eq!(h2.seen(), vec![Check::WeaponLevel]);
}

#[test]
fn spec_until_trust_recovers() {
    let mut h = H::new(
        "Enabled = 1\nAction = 1\nSpecTrust = 80\nWeaponLevelWeight = 30\nRecoverPerMinute = 60\n",
    );
    let p = h.player("alice");
    h.lo.take(p);
    h.pos(p, 1000, weapon_type::BULLET, 3);
    assert_eq!(trust(&h.zone, p), 70);
    assert_eq!(h.ship(p), 8);
    assert!(
        h.texts(p).iter().any(|t| t
            == "You have been moved to spectator mode by the anti-cheat checks (weapon level).")
    );
    // kept out of ships meanwhile
    h.zone.handle_packet(p, &[c2s::kind::SET_SHIP, 1]);
    h.lo.collect(&mut h.zone);
    assert_eq!(h.ship(p), 8);
    // ?trust shows the finding
    let mut buf = Vec::new();
    c2s::C2SChat(ChatBody {
        kind: chat_type::PUBLIC,
        sound: 0,
        pid: 0,
        text: b"?trust".to_vec(),
    })
    .encode(&mut buf);
    h.texts(p);
    h.zone.handle_packet(p, &buf);
    h.lo.collect(&mut h.zone);
    let out = h.texts(p);
    assert!(
        out.iter().any(|t| t == "alice: trust 70 (kept in spec)"),
        "{out:?}"
    );
    assert!(out.iter().any(|t| t.contains("weapon level")), "{out:?}");
    // 1 point a second: back above 80 after about 10 s
    h.tick(1200);
    assert!(trust(&h.zone, p) >= 80);
    h.zone.handle_packet(p, &[c2s::kind::SET_SHIP, 1]);
    h.lo.collect(&mut h.zone);
    assert_eq!(h.ship(p), 1);
}

#[test]
fn fast_client_clock() {
    let mut h = H::new(
        "Enabled = 1\nAction = 1\nClockWindow = 10\nClockDrift = 5\nClockWeight = 70\nMotionChecks = 0\n",
    );
    let p = h.player("alice");
    let fast = h.player("bob");
    h.lo.take(fast);
    let start = h.t as u32;
    // 25 s of positions; bob's clock runs 20% fast: two windows in a row
    for i in 0..251u32 {
        h.tick(10);
        h.pos(p, start + i * 10, weapon_type::NONE, 0);
        h.pos(fast, start + i * 12, weapon_type::NONE, 0);
    }
    assert_eq!(h.seen(), vec![Check::Clock]);
    assert_eq!(trust(&h.zone, p), 100);
    assert_eq!(trust(&h.zone, fast), 30);
    // the player is told it's their clock
    assert!(
        h.texts(fast)
            .iter()
            .any(|t| t.starts_with("Your computer's clock is running fast (20.0% ahead")),
    );
}

#[test]
fn teleports_speeds_and_energy() {
    let mut h = H::new("Enabled = 1\nCooldown = 0\n");
    let p = h.player("alice");
    let t0 = h.t as u32;
    h.tick(10);
    h.send_pos(p, t0, 4000, 4000, 0, 1000, 0, 0);
    // 5000 pixels in a tenth of a second
    h.tick(10);
    h.send_pos(p, t0 + 10, 9000, 4000, 0, 1000, 0, 0);
    assert_eq!(h.seen(), vec![Check::Teleport]);
    // a reported speed ten times the ship's top speed
    h.tick(10);
    h.send_pos(p, t0 + 20, 9000, 4000, 30000, 1000, 0, 0);
    assert_eq!(h.seen().last(), Some(&Check::Speed));
    // more energy than the ship can hold
    h.tick(10);
    h.send_pos(p, t0 + 30, 9000, 4000, 0, 5000, 0, 0);
    assert_eq!(h.seen().last(), Some(&Check::Energy));
    let n = h.seen().len();
    // a jump the server caused is fine: ?warpto, a death
    oss_server::modules::anticheat::excuse(
        &mut h.zone,
        p,
        oss_server::modules::anticheat::Excuse::Jump,
    );
    h.tick(10);
    h.send_pos(p, t0 + 40, 2000, 12000, 0, 1000, 0, 0);
    assert_eq!(h.seen().len(), n, "{:?}", h.seen());
    // so is a client claiming lots of time passed while the server saw little
    // (the elapsed time is capped by the server's clock): that's a teleport
    h.tick(10);
    h.send_pos(p, t0 + 10_040, 12000, 12000, 0, 1000, 0, 0);
    assert_eq!(h.seen().last(), Some(&Check::Teleport));
}

#[test]
fn a_short_burst_of_fast_clock_is_caught() {
    // The clock check averages over 20 s, so a burst this short is invisible
    // to it; the motion bounds have to be what sees it.
    let mut h = H::new("Enabled = 1\nCooldown = 0\n");
    let p = h.player("alice");
    let (mut t, mut x) = (h.t as u32, 2000i32);
    // a second of honest flight at the ship's top speed
    for _ in 0..10 {
        h.tick(10);
        t += 10;
        x += 32;
        h.send_pos(p, t, x as i16, 8000, 3250, 1000, 0, 0);
    }
    assert!(h.seen().is_empty(), "{:?}", h.seen());
    // the clock jumps to four times speed: each packet claims 40 ticks where
    // the server saw 10, and the ship covers what 40 ticks would allow. The
    // first second or so is paid for out of the budget (a lag spike looks
    // like this); after that the bounds go by the server's clock.
    for i in 0..25 {
        h.tick(10);
        t += 40;
        x += 130;
        h.send_pos(p, t, x as i16, 8000, 3250, 1000, 0, 0);
        if i == 5 {
            assert!(h.seen().is_empty(), "{:?}", h.seen());
        }
    }
    assert!(
        h.seen().contains(&Check::Teleport),
        "a 4x clock burst went unnoticed: {:?}",
        h.seen()
    );
}

#[test]
fn packets_bunched_after_a_lag_spike_are_not_findings() {
    // The same mechanism must not punish a backlog: three seconds of
    // positions delivered at once, each claiming its honest 10 ticks.
    let mut h = H::new("Enabled = 1\nCooldown = 0\n");
    let p = h.player("alice");
    let (mut t, mut x) = (h.t as u32, 2000i32);
    h.tick(10);
    h.send_pos(p, t, x as i16, 8000, 0, 1000, 0, 0);
    for _ in 0..30 {
        t += 10;
        x += 20;
        h.send_pos(p, t, x as i16, 8000, 0, 1000, 0, 0);
    }
    assert!(h.seen().is_empty(), "{:?}", h.seen());
}

#[test]
fn item_counts() {
    let items = "[Warbird]\nInitialRepel = 2\nRepelMax = 3\nThorMax = 0\n";
    let mut h = H::with("Enabled = 1\nCooldown = 0\n", items);
    let p = h.player("alice");
    // a thor on a ship that can never hold one
    h.pos(p, 1000, weapon_type::THOR, 0);
    assert_eq!(h.seen(), vec![Check::Item]);
    // two repels to start with: the third has nothing behind it
    h.pos(p, 1100, weapon_type::REPEL, 0);
    h.pos(p, 1200, weapon_type::REPEL, 0);
    assert_eq!(h.seen().len(), 1);
    h.pos(p, 1300, weapon_type::REPEL, 0);
    assert_eq!(h.seen(), vec![Check::Item, Check::Item]);
    // a repel prize (21) gives one more
    oss_server::modules::anticheat::prize_taken(&mut h.zone, p, 21);
    h.pos(p, 1400, weapon_type::REPEL, 0);
    assert_eq!(h.seen().len(), 2);
}

#[test]
fn random_spawn_prizes_make_items_unknown() {
    // InitialBounty hands out random prizes the server can't replay, so any
    // item up to its maximum may be held
    let items =
        "[Warbird]\nInitialRepel = 0\nRepelMax = 3\nInitialBounty = 10\n[PrizeWeight]\nRepel = 1\n";
    let mut h = H::with("Enabled = 1\nCooldown = 0\n", items);
    let p = h.player("alice");
    for i in 0..3 {
        h.pos(p, 1000 + i * 100, weapon_type::REPEL, 0);
    }
    assert!(h.seen().is_empty(), "{:?}", h.seen());
    h.pos(p, 1400, weapon_type::REPEL, 0);
    assert_eq!(h.seen(), vec![Check::Item]);
}

#[test]
fn flash_bit_alone_explains_nothing() {
    // the spawn area is tile (300, 300), radius 20: pixel (4800, 4800)
    let spawn = "[Warbird]\nPortalMax = 0\nInitialPortal = 0\n\
                 [Spawn]\nTeam0-X = 300\nTeam0-Y = 300\nTeam0-Radius = 20\n";
    let mut h = H::with("Enabled = 1\nCooldown = 0\n", spawn);
    let p = h.player("alice");
    let t0 = h.t as u32;
    let flash_jump = |h: &mut H, t: u32, x: i16, y: i16, e_before: i16, e_after: i16| {
        // the ship starts each jump where the server put it, charged up
        oss_server::modules::anticheat::excuse(
            &mut h.zone,
            p,
            oss_server::modules::anticheat::Excuse::Both,
        );
        h.tick(10);
        h.send_pos(p, t, 4000, 4000, 0, e_before, 0, 0);
        h.tick(10);
        h.flash_pos(p, t + 10, x, y, e_after);
    };
    // pinning the flash bit doesn't excuse a jump
    flash_jump(&mut h, t0, 9000, 4000, 1000, 1000);
    assert_eq!(h.seen(), vec![Check::Teleport]);
    // nor does the energy signature of a warp on its own: the client picks
    // both numbers, and this one came out nowhere near a spawn
    flash_jump(&mut h, t0 + 100, 9000, 4000, 1700, 1);
    assert_eq!(h.seen(), vec![Check::Teleport, Check::Teleport]);
    // a real warp to spawn: full energy before, drained after, and the ship
    // comes out in the arena's spawn area
    flash_jump(&mut h, t0 + 200, 4800, 4800, 1700, 1);
    assert_eq!(h.seen().len(), 2, "{:?}", h.seen());
}

/// One flash-bit hop across the wall at tile 300: the server puts the ship
/// back on the left of it (a jump the server knows about and excuses), then
/// the client claims the crossing with the flash bit alone.
fn flash_hop(h: &mut H, p: PlayerId, t: u32) {
    oss_server::modules::anticheat::excuse(
        &mut h.zone,
        p,
        oss_server::modules::anticheat::Excuse::Jump,
    );
    h.tick(10);
    h.send_pos(p, t, 4796, 4800, 0, 1000, 0, 0);
    h.tick(10);
    h.flash_pos(p, t + 10, 4820, 4800, 1000);
}

#[test]
fn flash_jumps_through_a_wall_cost_a_portal() {
    // a wall column the ship can't get round in the distance it may travel
    let mut map = Vec::new();
    for y in 295..=305u32 {
        map.extend_from_slice(&(300u32 | (y << 12) | (1u32 << 24)).to_le_bytes());
    }
    let mut h = H::with_map(
        "Enabled = 1\nCooldown = 0\n",
        "[General]\nMap = test.lvl\n[Warbird]\nPortalMax = 2\nInitialPortal = 2\n",
        Some(map),
    );
    let p = h.player("alice");
    let t0 = h.t as u32;
    // two portals, two hops the server can't disprove
    flash_hop(&mut h, p, t0);
    assert!(h.seen().is_empty(), "{:?}", h.seen());
    flash_hop(&mut h, p, t0 + 100);
    assert!(h.seen().is_empty(), "{:?}", h.seen());
    // the third has nothing behind it: this is the wall hack
    flash_hop(&mut h, p, t0 + 200);
    assert_eq!(h.seen(), vec![Check::Wall]);
    flash_hop(&mut h, p, t0 + 300);
    assert_eq!(h.seen(), vec![Check::Wall, Check::Wall]);
    // a portal prize (28) buys one more hop, and only one
    oss_server::modules::anticheat::prize_taken(&mut h.zone, p, 28);
    flash_hop(&mut h, p, t0 + 400);
    assert_eq!(h.seen().len(), 2, "{:?}", h.seen());
    flash_hop(&mut h, p, t0 + 500);
    assert_eq!(h.seen().len(), 3, "{:?}", h.seen());
}

#[test]
fn a_ship_with_no_portals_never_gets_a_free_wall_crossing() {
    let mut map = Vec::new();
    for y in 295..=305u32 {
        map.extend_from_slice(&(300u32 | (y << 12) | (1u32 << 24)).to_le_bytes());
    }
    let mut h = H::with_map(
        "Enabled = 1\nCooldown = 0\n",
        "[General]\nMap = test.lvl\n[Warbird]\nPortalMax = 0\nInitialPortal = 0\n",
        Some(map),
    );
    let p = h.player("alice");
    let t0 = h.t as u32;
    flash_hop(&mut h, p, t0);
    assert_eq!(h.seen(), vec![Check::Wall]);
}

#[test]
fn endless_energy_while_firing() {
    // shots dear enough that recharge can't keep up: 300 energy each, two a
    // second, against 115 a second of recharge
    let pricey = "[Warbird]\nBulletFireEnergy = 300\n";
    for (honest, want) in [(true, 0), (false, 1)] {
        let mut h = H::with("Enabled = 1\nCooldown = 0\n", pricey);
        let p = h.player("alice");
        let t0 = h.t as u32;
        let mut energy = 1700i32;
        for i in 0..8u32 {
            h.tick(50);
            if honest {
                energy = (energy - 300 + 57).max(0);
            }
            h.send_pos(
                p,
                t0 + i * 50,
                8000,
                8000,
                0,
                energy as i16,
                weapon_type::BULLET,
                0,
            );
        }
        let n = h.seen().iter().filter(|c| **c == Check::Energy).count();
        assert_eq!(n.min(1), want, "honest: {honest}, {:?}", h.seen());
    }
}

#[test]
fn one_impossible_finding_is_forgiven_and_two_are_not() {
    // The impossible checks are weighted 50, so the first finding leaves
    // trust at 50 -- above SpecTrust 40 -- and the second leaves 0, below
    // KickTrust 10. Under Action = 2 that second one is a kick, not a spec.
    let mut map = Vec::new();
    for y in 295..=305u32 {
        map.extend_from_slice(&(300u32 | (y << 12) | (1u32 << 24)).to_le_bytes());
    }
    let mut h = H::with_map(
        "Enabled = 1\nAction = 2\nCooldown = 0\n",
        "[General]\nMap = test.lvl\n[Warbird]\nPortalMax = 0\nInitialPortal = 0\n",
        Some(map),
    );
    let p = h.player("alice");
    let t0 = h.t as u32;

    flash_hop(&mut h, p, t0);
    assert_eq!(h.seen(), vec![Check::Wall]);
    assert_eq!(trust(&h.zone, p), 50);
    assert_eq!(h.ship(p), 0, "one finding does not cost the ship");
    assert!(h.lo.take_disconnects().is_empty());

    flash_hop(&mut h, p, t0 + 100);
    assert_eq!(h.seen(), vec![Check::Wall, Check::Wall]);
    assert_eq!(trust(&h.zone, p), 0);
    assert_eq!(h.ship(p), 8, "specced");
    // the kick runs through the lifecycle rather than dropping the socket
    // there and then, so let it play out
    h.tick(50);
    assert_eq!(h.lo.take_disconnects().len(), 1, "and kicked");
}

/// Being specced by the server is not a teleport.
///
/// The question came from the client thread's lag write-up: a false spec
/// moves the player's ship, and if that move were judged as motion an
/// honest client would earn a Teleport finding at the exact moment it
/// happened -- and Teleport is one of the checks weighted 50, so two would
/// be a kick. The exemption is stronger than an excuse: a ship or freq
/// change clears the player's previous position sample, so there is no
/// pair to compare and the first packet afterwards just becomes the new
/// baseline. A spectator is not motion-checked at all on the way through.
#[test]
fn a_server_spec_and_the_ship_after_it_are_not_a_teleport() {
    let mut h = H::with(
        "Enabled = 1\nAction = 2\nCooldown = 0\n",
        "[General]\nMap = test.lvl\n",
    );
    let p = h.player("alice");
    let t0 = h.t as u32;
    h.send_pos(p, t0, 2000, 8000, 0, 1000, 0, 0);
    h.tick(10);
    assert!(h.seen().is_empty(), "{:?}", h.seen());

    // lagaction and anticheat both spec through set_ship_and_freq
    let sf = 8025;
    oss_server::modules::game::set_ship_and_freq(
        &mut h.zone,
        p,
        oss_server::player::Ship::SPEC,
        sf,
    );
    h.tick(10);

    // back into a ship, spawning right across the map from where they were
    oss_server::modules::game::set_ship_and_freq(&mut h.zone, p, oss_server::player::Ship(0), 0);
    h.tick(10);
    h.send_pos(p, h.t as u32, 15000, 1000, 0, 1000, 0, 0);
    h.tick(10);
    assert!(
        h.seen().is_empty(),
        "a server-initiated spec should leave no finding: {:?}",
        h.seen()
    );
}

/// Puts `p` on frequency `freq`.
fn set_freq(h: &mut H, p: PlayerId, freq: i16) {
    let mut buf = vec![c2s::kind::SET_FREQ];
    buf.extend_from_slice(&freq.to_le_bytes());
    h.zone.handle_packet(p, &buf);
    h.tick(1);
}

/// `p` reports standing still with `bounty`.
fn pos_with_bounty(h: &mut H, p: PlayerId, time: u32, bounty: u16) {
    let mut buf = Vec::new();
    C2SPosition {
        time,
        x: 8000,
        y: 8000,
        energy: 1000,
        bounty,
        ..Default::default()
    }
    .encode(&mut buf);
    h.zone.handle_packet(p, &buf);
    h.lo.collect(&mut h.zone);
}

/// `p` tells the server it took the green at (8000, 8000).
fn take_green(h: &mut H, p: PlayerId, time: u32, prize: i16) {
    let mut buf = Vec::new();
    c2s::TakeGreen {
        time,
        x: 8000,
        y: 8000,
        prize,
    }
    .encode(&mut buf);
    h.zone.handle_packet(p, &buf);
    h.tick(1);
}

/// Two players on one frequency, both flying, ready to share a green.
fn two_on_a_freq(items: &str) -> (H, PlayerId, PlayerId) {
    let mut h = H::with("Enabled = 1\nCooldown = 0\n", items);
    let taker = h.player("alice");
    let mate = h.player("bob");
    set_freq(&mut h, taker, 1);
    set_freq(&mut h, mate, 1);
    (h, taker, mate)
}

#[test]
fn a_teammates_share_of_a_green_is_not_a_finding() {
    // `Ship:PrizeShareLimit` is 100 on every ship in the bundled zone. The
    // taker's client broadcasts the green, and every teammate's own client
    // then hands the same prize to their ship if its bounty is under the
    // limit -- so a teammate legitimately holds a repel the server never
    // saw them pick up. The bound has to move for them too, or honest play
    // is a finding, and under the weights an impossible check carries that
    // is two findings from a kick.
    let items = "[Warbird]\nInitialRepel = 0\nRepelMax = 3\nPrizeShareLimit = 100\n";
    let (mut h, taker, mate) = two_on_a_freq(items);
    pos_with_bounty(&mut h, mate, 1000, 10);
    take_green(&mut h, taker, 1100, 21);
    h.pos(mate, 1200, weapon_type::REPEL, 0);
    assert!(
        h.seen().is_empty(),
        "a shared repel was treated as impossible: {:?}",
        h.seen()
    );
}

#[test]
fn a_green_is_not_shared_across_frequencies() {
    let items = "[Warbird]\nInitialRepel = 0\nRepelMax = 3\nPrizeShareLimit = 100\n";
    let (mut h, taker, other) = two_on_a_freq(items);
    set_freq(&mut h, other, 2);
    pos_with_bounty(&mut h, other, 1000, 10);
    take_green(&mut h, taker, 1100, 21);
    h.pos(other, 1200, weapon_type::REPEL, 0);
    assert_eq!(
        h.seen(),
        vec![Check::Item],
        "only the taker's frequency shares a green"
    );
}

#[test]
fn a_teammate_at_the_share_limit_gets_nothing() {
    // the limit is a strict one: `bounty >= PrizeShareLimit` is no share
    let items = "[Warbird]\nInitialRepel = 0\nRepelMax = 3\nPrizeShareLimit = 100\n";
    let (mut h, taker, mate) = two_on_a_freq(items);
    pos_with_bounty(&mut h, mate, 1000, 100);
    take_green(&mut h, taker, 1100, 21);
    h.pos(mate, 1200, weapon_type::REPEL, 0);
    assert_eq!(h.seen(), vec![Check::Item]);
}

#[test]
fn a_green_the_server_kept_private_is_not_shared() {
    // Prize:DontShareThor and friends stop the server relaying the green at
    // all, so no other client ever hears of it and nobody shares it
    let items = "[Warbird]\nInitialThor = 0\nThorMax = 3\nPrizeShareLimit = 100\n\
                 [Prize]\nDontShareThor = 1\n";
    let (mut h, taker, mate) = two_on_a_freq(items);
    pos_with_bounty(&mut h, mate, 1000, 10);
    take_green(&mut h, taker, 1100, 13);
    h.pos(mate, 1200, weapon_type::THOR, 0);
    assert_eq!(h.seen(), vec![Check::Item]);
}

#[test]
fn a_teammates_share_of_a_portal_green_pays_for_a_wall_hop() {
    // the same defect on the other side of the module: a shared portal the
    // server never recorded leaves a legitimate flash jump with nothing
    // behind it, and the motion checks call it a wall hack or a teleport
    let mut map = Vec::new();
    for y in 295..=305u32 {
        map.extend_from_slice(&(300u32 | (y << 12) | (1u32 << 24)).to_le_bytes());
    }
    let mut h = H::with_map(
        "Enabled = 1\nCooldown = 0\n",
        "[General]\nMap = test.lvl\n\
         [Warbird]\nPortalMax = 2\nInitialPortal = 0\nPrizeShareLimit = 100\n",
        Some(map),
    );
    let taker = h.player("alice");
    let mate = h.player("bob");
    set_freq(&mut h, taker, 1);
    set_freq(&mut h, mate, 1);
    // bob's reported bounty is 0, which is under the share limit
    // with no portal, the hop is a finding
    let t0 = h.t as u32;
    flash_hop(&mut h, mate, t0);
    assert_eq!(h.seen(), vec![Check::Wall]);
    // a teammate takes a portal green (28), which bob's client gives him too
    take_green(&mut h, taker, t0 + 50, 28);
    flash_hop(&mut h, mate, t0 + 100);
    assert_eq!(
        h.seen().len(),
        1,
        "the shared portal paid for it: {:?}",
        h.seen()
    );
    // and only one
    flash_hop(&mut h, mate, t0 + 200);
    assert_eq!(h.seen().len(), 2, "{:?}", h.seen());
}

// ---- the acceptance cases of the anti-cheat helpers ----

/// The stateless helper on its own: two `0x03` packets, judged with oss-sim.
#[test]
fn validate_position_judges_a_pair_of_packets() {
    use oss_server::modules::anticheat::{fired, sample, validate_position};
    use oss_sim::{ArenaSettings, Context, Finding, Limits, MotionMap, TileMap};

    let arena = ArenaSettings::sandbox();
    let limits = Limits::new(&arena.ships[0], &arena);
    let tiles = TileMap::empty();
    let map = MotionMap::new(&tiles);
    let at = |time: u32, x: i16, x_speed: i16| C2SPosition {
        time,
        x,
        y: 8000,
        x_speed,
        energy: 1000,
        ..Default::default()
    };
    let top = i16::try_from(arena.ships[0].maximum_speed).expect("speed");

    // a tenth of a second at top speed: nothing to find
    let prev = sample(&at(1000, 4000, top));
    let next = sample(&at(1010, 4000 + top / 100, top));
    let v = validate_position(&limits, &map, &prev, &next, &Context::new(10));
    assert_eq!(v.findings().count(), 0);

    // a speed hack: ten times as far, at a reported speed ten times the top
    let hacked = sample(&at(1010, 4000 + top / 10, top.saturating_mul(10)));
    let v = validate_position(&limits, &map, &prev, &hacked, &Context::new(10));
    let found: Vec<Finding> = v.findings().collect();
    assert!(
        found.iter().any(|f| matches!(f, Finding::Teleport { .. })),
        "{found:?}"
    );
    assert!(
        found.iter().any(|f| matches!(f, Finding::Speed { .. })),
        "{found:?}"
    );

    // the flash bit the client sets itself excuses nothing here
    let mut flashed = hacked;
    flashed.status |= oss_proto::position::status::FLASH;
    let v = validate_position(&limits, &map, &prev, &flashed, &Context::new(10));
    assert!(v.findings().any(|f| matches!(f, Finding::Teleport { .. })));

    // what a packet fired
    let mut shot = at(1020, 4000, 0);
    shot.weapon.set_kind(weapon_type::BOMB);
    shot.weapon.set_level(1);
    assert_eq!(fired(&shot), Some(oss_sim::Fired::Bomb { level: 1 }));
    assert_eq!(fired(&at(1020, 4000, 0)), None);
}

/// Acceptance: with the module enabled, a speed-hacked `0x03` is logged (a
/// finding and lower trust) and, at the default `Action = 0`, nothing more.
#[test]
fn a_speed_hacked_position_is_logged_when_enabled() {
    let mut h = H::new("Enabled = 1\n");
    let p = h.player("alice");
    let (mut t, mut x) = (h.t as u32, 2000i32);
    for _ in 0..5 {
        h.tick(10);
        t += 10;
        x += 32; // top speed: 3250 px per 10 s
        h.send_pos(p, t, x as i16, 8000, 3250, 1000, 0, 0);
    }
    assert!(h.seen().is_empty(), "{:?}", h.seen());
    // the hacked client covers three times the distance, honest timestamps
    for _ in 0..5 {
        h.tick(10);
        t += 10;
        x += 100;
        h.send_pos(p, t, x as i16, 8000, 9750, 1000, 0, 0);
    }
    let seen = h.seen();
    assert!(
        seen.contains(&Check::Teleport) || seen.contains(&Check::Speed),
        "a 3x speed hack went unnoticed: {seen:?}"
    );
    assert!(trust(&h.zone, p) < 100);
    assert_eq!(h.ship(p), 0, "Action = 0 only logs");

    // and with the module off, the same packets find nothing
    let mut off = H::new("");
    let q = off.player("bob");
    let (mut t, mut x) = (off.t as u32, 2000i32);
    for _ in 0..10 {
        off.tick(10);
        t += 10;
        x += 100;
        off.send_pos(q, t, x as i16, 8000, 9750, 1000, 0, 0);
    }
    assert!(off.seen().is_empty());
}

/// Acceptance: a genuine lag spike at the default slack settings does not
/// auto-spec, even with `Action = 1`. The player flies at top speed; three
/// times the connection stalls for three seconds and the backlog then
/// arrives at once, each packet with its honest timestamp.
#[test]
fn a_lag_spike_at_default_slacks_is_not_auto_specced() {
    let mut h = H::new("Enabled = 1\nAction = 1\n");
    let p = h.player("alice");
    let (mut t, mut x) = (h.t as u32, 2000i32);
    let mut fly = |h: &mut H, server_ticks: u64| {
        h.tick(server_ticks);
        t += 10;
        x += 32;
        h.send_pos(p, t, x as i16, 8000, 3250, 1000, 0, 0);
    };
    for _ in 0..3 {
        for _ in 0..50 {
            fly(&mut h, 10);
        }
        // the stall: three seconds where nothing arrives
        h.tick(300);
        // the backlog, all in the same server tick
        for _ in 0..30 {
            fly(&mut h, 0);
        }
    }
    for _ in 0..50 {
        fly(&mut h, 10);
    }
    assert!(h.seen().is_empty(), "{:?}", h.seen());
    assert_eq!(trust(&h.zone, p), 100);
    assert_eq!(h.ship(p), 0, "still in a ship");
}

/// Ticks after a drop by which every client has the brick: longer than
/// the grace the server allows a ship with no ping measured.
const SEEN: u64 = 200;

/// A brick across tile column 300 (pixels 4800..4816), rows 200..=400: too
/// long to fly round in the time [`cross`] takes.
const BRICK: (i32, i32, i32, i32) = (300, 200, 300, 400);

/// An arena with bricks drawn into its map (`Brick:CountBricksAsWalls`) and
/// no walls of its own.
fn bricks_arena() -> H {
    bricks_arena_lasting(100_000)
}

/// [`bricks_arena`] with bricks lasting `ticks` (`Brick:BrickTime`).
fn bricks_arena_lasting(ticks: u32) -> H {
    bricks_arena_on(ticks, Vec::new())
}

/// [`bricks_arena_lasting`] on `map`, a raw `.lvl` tile list.
fn bricks_arena_on(ticks: u32, map: Vec<u8>) -> H {
    H::with_map(
        "Enabled = 1\nCooldown = 0\n",
        &format!(
            "[General]\nMap = test.lvl\n[Brick]\nCountBricksAsWalls = 1\nBrickTime = {ticks}\n"
        ),
        Some(map),
    )
}

/// `p` flies up to where [`cross`] starts, so the checks have a sample to go
/// on (a ship's first packets after it enters or changes team are not
/// judged).
fn settle(h: &mut H, p: PlayerId) {
    let t = h.t as u32;
    h.send_pos(p, t, 4758, 4800, 1600, 1000, 0, 0);
    h.tick(20);
    h.send_pos(p, t + 20, 4790, 4800, 1600, 1000, 0, 0);
    h.tick(10);
}

/// `p` flies right across column 300 at an ordinary speed: from x 4790 to
/// 4822 in 20 ticks (160 pixels a second). The server first puts the ship
/// back on the left (a jump it knows of and excuses), so a later crossing
/// isn't preceded by an unexcused jump back through the brick.
fn cross(h: &mut H, p: PlayerId) {
    cross_at(h, p, 4800);
}

/// [`cross`] at pixel row `y`.
fn cross_at(h: &mut H, p: PlayerId, y: i16) {
    oss_server::modules::anticheat::excuse(
        &mut h.zone,
        p,
        oss_server::modules::anticheat::Excuse::Jump,
    );
    h.tick(10);
    let t = h.t as u32;
    h.send_pos(p, t, 4790, y, 1600, 1000, 0, 0);
    h.tick(20);
    h.send_pos(p, t + 20, 4822, y, 1600, 1000, 0, 0);
    h.tick(10);
}

fn arena_of(h: &H, p: PlayerId) -> oss_server::arena::ArenaId {
    h.zone
        .players
        .get(p)
        .and_then(|x| x.arena)
        .expect("in an arena")
}

/// The motion checks see the arena's bricks as they are: a brick dropped
/// after the first check is a wall to other teams, and once it is lifted the
/// same flight is allowed again.
#[test]
fn an_enemy_brick_is_a_wall_until_it_is_lifted() {
    let mut h = bricks_arena();
    let p = h.player("alice");
    set_freq(&mut h, p, 1);
    let a = arena_of(&h, p);
    // the first check builds the arena's map, with no brick yet
    cross(&mut h, p);
    assert!(h.seen().is_empty(), "{:?}", h.seen());
    oss_server::modules::bricks::drop_brick(&mut h.zone, a, 0, BRICK);
    h.tick(SEEN);
    cross(&mut h, p);
    assert_eq!(h.seen(), vec![Check::Wall]);
    let live: Vec<_> = oss_server::modules::bricks::live_bricks(&h.zone, a).to_vec();
    oss_server::modules::bricks::lift_bricks(&mut h.zone, a, &live);
    h.tick(1);
    cross(&mut h, p);
    assert_eq!(h.seen(), vec![Check::Wall], "allowed once lifted");
}

/// A ship flies through its own team's brick, as clients let it, while the
/// other team is stopped by it.
#[test]
fn a_teams_own_brick_lets_its_ships_through() {
    let mut h = bricks_arena();
    let (own, enemy) = (h.player("alice"), h.player("bob"));
    set_freq(&mut h, own, 0);
    set_freq(&mut h, enemy, 1);
    settle(&mut h, own);
    settle(&mut h, enemy);
    let a = arena_of(&h, own);
    oss_server::modules::bricks::drop_brick(&mut h.zone, a, 0, BRICK);
    h.tick(SEEN);
    cross(&mut h, own);
    assert!(h.seen().is_empty(), "own team: {:?}", h.seen());
    cross(&mut h, enemy);
    assert_eq!(h.seen(), vec![Check::Wall], "the other team");
    // and the order of checks doesn't matter
    cross(&mut h, own);
    assert_eq!(h.seen(), vec![Check::Wall]);
}

/// Where another team's live brick covers the same tiles, a team's own
/// brick being there doesn't let its ships through.
#[test]
fn an_own_brick_over_an_enemy_brick_still_stops_the_ship() {
    let mut h = bricks_arena();
    let p = h.player("alice");
    set_freq(&mut h, p, 0);
    settle(&mut h, p);
    let a = arena_of(&h, p);
    oss_server::modules::bricks::drop_brick(&mut h.zone, a, 1, BRICK);
    oss_server::modules::bricks::drop_brick(&mut h.zone, a, 0, BRICK);
    h.tick(SEEN);
    cross(&mut h, p);
    assert_eq!(h.seen(), vec![Check::Wall]);
}

/// A tile 250 the map itself holds is a wall to everyone: a team's own brick
/// laid over it doesn't open it for that team's ships, even where the brick
/// does open the tiles it drew.
#[test]
fn an_own_brick_over_the_maps_own_tile_250_still_stops_the_ship() {
    // tile 250 in column 300 from row 300 down; the brick covers rows
    // 200..=400, so it draws rows 200..300 itself. Each crossing is 50 rows
    // from either end of what it meets, too far to fly round.
    let mut map = Vec::new();
    for y in 300u32..=400 {
        map.extend_from_slice(&(300u32 | (y << 12) | (250u32 << 24)).to_le_bytes());
    }
    let mut h = bricks_arena_on(100_000, map);
    let p = h.player("alice");
    set_freq(&mut h, p, 0);
    settle(&mut h, p);
    let a = arena_of(&h, p);
    oss_server::modules::bricks::drop_brick(&mut h.zone, a, 0, BRICK);
    h.tick(SEEN);
    // row 350 (pixel 5600): the map's own tile
    cross_at(&mut h, p, 5600);
    assert_eq!(h.seen(), vec![Check::Wall], "the map's tile");
    // row 250 (pixel 4000): only the brick, which is the ship's own team's
    cross_at(&mut h, p, 4000);
    assert_eq!(h.seen(), vec![Check::Wall], "the brick's own tile");
}

/// A brick is judged over the whole of a stretch between two position
/// packets: one dropped after the first of them doesn't count against the
/// stretch, even once it is older than the ship's grace when the next
/// arrives, since the ship may have crossed its line before it was there.
#[test]
fn a_brick_dropped_between_two_packets_is_not_a_wall_for_that_stretch() {
    // a 10 ms round trip: the grace is 51 ticks
    const GAP: u64 = 60;
    let mut h = bricks_arena();
    let p = h.player("alice");
    set_freq(&mut h, p, 1);
    settle(&mut h, p);
    oss_server::modules::lagdata::transport(&mut h.zone, p, 10, 0, 0, None);
    let a = arena_of(&h, p);
    oss_server::modules::anticheat::excuse(
        &mut h.zone,
        p,
        oss_server::modules::anticheat::Excuse::Jump,
    );
    h.tick(10);
    let t = h.t as u32;
    h.send_pos(p, t, 4790, 4800, 1600, 1000, 0, 0);
    h.tick(1);
    oss_server::modules::bricks::drop_brick(&mut h.zone, a, 0, BRICK);
    h.tick(GAP);
    h.send_pos(p, t + 1 + GAP as u32, 4822, 4800, 1600, 1000, 0, 0);
    h.tick(10);
    assert!(h.seen().is_empty(), "{:?}", h.seen());
    // a stretch that starts once the brick is old enough is judged by it
    cross(&mut h, p);
    assert_eq!(h.seen(), vec![Check::Wall]);
}

/// Another arena on the same map doesn't see the first arena's bricks.
#[test]
fn a_brick_is_only_in_its_own_arena() {
    let mut h = bricks_arena();
    let (p, q) = (
        h.player_in("alice", Some("one")),
        h.player_in("bob", Some("two")),
    );
    set_freq(&mut h, p, 1);
    set_freq(&mut h, q, 1);
    let (a, b) = (arena_of(&h, p), arena_of(&h, q));
    assert_ne!(a, b);
    // both build their maps first, then a brick goes into the first
    cross(&mut h, p);
    cross(&mut h, q);
    oss_server::modules::bricks::drop_brick(&mut h.zone, a, 0, BRICK);
    h.tick(SEEN);
    cross(&mut h, q);
    assert!(h.seen().is_empty(), "the other arena: {:?}", h.seen());
    cross(&mut h, p);
    assert_eq!(h.seen(), vec![Check::Wall]);
}

/// Times the motion checks: run with
/// `cargo test --release -p oss-server --test anticheat -- --ignored --nocapture motion_check_timing`.
/// A position packet on an unchanged grid uses the arena's copy as it is; one
/// after a brick change makes the team's copy again (a 1 MB copy).
#[test]
#[ignore = "a timing, not a check"]
fn motion_check_timing() {
    use std::time::{Duration, Instant};
    let mut h = bricks_arena();
    let p = h.player("alice");
    set_freq(&mut h, p, 1);
    settle(&mut h, p);
    let a = arena_of(&h, p);
    // a brick that stays, so the arena has a live brick throughout
    oss_server::modules::bricks::drop_brick(&mut h.zone, a, 0, (600, 200, 600, 400));
    h.tick(SEEN);
    let (rounds, mut steady) = (20_000u32, Duration::ZERO);
    for i in 0..rounds {
        let t = h.t as u32;
        let x = 4700 + (i % 2) as i16;
        let start = Instant::now();
        h.send_pos(p, t, x, 4800, 0, 1000, 0, 0);
        steady += start.elapsed();
        h.tick(10);
    }
    let (changes, mut rebuilt) = (500u32, Duration::ZERO);
    for i in 0..changes {
        // a brick of the player's own team, dropped and lifted in turn
        if i % 2 == 0 {
            oss_server::modules::bricks::drop_brick(&mut h.zone, a, 1, (700, 200, 700, 210));
        } else {
            let own: Vec<_> = oss_server::modules::bricks::live_bricks(&h.zone, a)
                .iter()
                .filter(|b| b.freq == 1)
                .copied()
                .collect();
            oss_server::modules::bricks::lift_bricks(&mut h.zone, a, &own);
        }
        h.tick(1);
        let t = h.t as u32;
        let start = Instant::now();
        h.send_pos(p, t, 4700, 4800, 0, 1000, 0, 0);
        rebuilt += start.elapsed();
        h.tick(10);
    }
    assert!(h.seen().is_empty(), "{:?}", h.seen());
    println!(
        "position packet, grid unchanged: {:?} each over {rounds}",
        steady / rounds
    );
    println!(
        "position packet after a brick change (the copy made again): {:?} each over {changes}",
        rebuilt / changes
    );
}

/// A brick counts against another team's ship only once that ship's client
/// can have it: crossing the moment it drops is not a finding, crossing
/// once every client has it is.
#[test]
fn a_brick_just_dropped_is_not_a_wall_yet() {
    let mut h = bricks_arena();
    let p = h.player("alice");
    set_freq(&mut h, p, 1);
    settle(&mut h, p);
    let a = arena_of(&h, p);
    oss_server::modules::bricks::drop_brick(&mut h.zone, a, 0, BRICK);
    cross(&mut h, p);
    assert!(h.seen().is_empty(), "just dropped: {:?}", h.seen());
    h.tick(SEEN);
    cross(&mut h, p);
    assert_eq!(h.seen(), vec![Check::Wall]);
}

/// Once `Brick:BrickTime` has run out clients drop the brick, so the motion
/// checks stop counting it then, with nothing else happening in the arena
/// and while the server still has it (it keeps bricks a little longer, and
/// expires them only when something happens to bricks).
#[test]
fn a_brick_past_its_time_is_not_a_wall() {
    const LIFE: u32 = 400;
    let mut h = bricks_arena_lasting(LIFE);
    let p = h.player("alice");
    set_freq(&mut h, p, 1);
    settle(&mut h, p);
    let a = arena_of(&h, p);
    oss_server::modules::bricks::drop_brick(&mut h.zone, a, 0, BRICK);
    let start = oss_server::modules::bricks::live_bricks(&h.zone, a)[0].start_time;
    h.tick(SEEN);
    cross(&mut h, p);
    assert_eq!(h.seen(), vec![Check::Wall], "while it lasts");
    // the next crossing is judged 30 ticks after it starts: start it so it
    // is judged in the first tick clients no longer have the brick
    let judged_at = u64::from(start + LIFE);
    h.tick(judged_at - 30 - h.t);
    cross(&mut h, p);
    assert_eq!(
        oss_server::modules::bricks::live_bricks(&h.zone, a).len(),
        1,
        "the server still has it"
    );
    assert_eq!(h.seen(), vec![Check::Wall], "past its time");
}

/// Where a brick warp lands: the arena's spawn area, tile (300, 300) with
/// radius 20, pixel (4800, 4800).
const SPAWN: (i16, i16) = (4800, 4800);

/// A ship on team 1 sits at pixel (4000, 4000), tile (250, 250); a brick for
/// team `brick_freq` drops across column `column`, rows 200..=300; the
/// client then reports the ship at `to` with the flash bit and its energy
/// as it was, the brick warp clients do. The findings.
fn brick_warp(brick_freq: i16, column: i32, to: (i16, i16)) -> Vec<Check> {
    brick_warp_after(brick_freq, column, to, None)
}

/// [`brick_warp`], with the brick dropped `old` ticks before the ship's
/// first packet instead of just before the jump, if given.
fn brick_warp_after(brick_freq: i16, column: i32, to: (i16, i16), old: Option<u64>) -> Vec<Check> {
    brick_warp_with(Warp {
        brick_freq,
        column,
        to,
        old,
        ..Warp::default()
    })
}

/// A brick warp as [`brick_warp`] makes it, with more to vary.
struct Warp {
    brick_freq: i16,
    column: i32,
    to: (i16, i16),
    /// The brick drops this many ticks before the ship's first packet,
    /// instead of between its last two.
    old: Option<u64>,
    /// Where the ship is, and its velocity (pixels per 10 s), in its last
    /// packet before the jump.
    x: i16,
    x_speed: i16,
    y_speed: i16,
    /// Ticks the ship's packets stop for after its last one, before the
    /// brick drops.
    late: u64,
    /// Ticks from the ship's last packet before the jump to the jump.
    jump_after: u32,
    /// The brick's tiles, `(x1, y1, x2, y2)`, if not the column's.
    tiles: Option<(i32, i32, i32, i32)>,
    /// Server ticks from the brick to the jump, if not `jump_after`.
    server_ticks: Option<u64>,
    /// More of the arena's `[AntiCheat]` section.
    ac: &'static str,
}

impl Default for Warp {
    fn default() -> Self {
        Warp {
            brick_freq: 0,
            column: 250,
            to: SPAWN,
            old: None,
            x: 4000,
            x_speed: 0,
            y_speed: 0,
            late: 0,
            jump_after: 10,
            tiles: None,
            server_ticks: None,
            ac: "",
        }
    }
}

fn brick_warp_with(w: Warp) -> Vec<Check> {
    let mut h = H::with_map(
        &format!("Enabled = 1\nCooldown = 0\n{}", w.ac),
        "[General]\nMap = test.lvl\n[Brick]\nCountBricksAsWalls = 1\nBrickTime = 100000\n\
         [Warbird]\nPortalMax = 0\nInitialPortal = 0\n\
         [Spawn]\nTeam0-X = 300\nTeam0-Y = 300\nTeam0-Radius = 20\n\
         Team1-X = 300\nTeam1-Y = 300\nTeam1-Radius = 20\n",
        Some(Vec::new()),
    );
    let p = h.player("alice");
    set_freq(&mut h, p, 1);
    let a = arena_of(&h, p);
    let seg = w.tiles.unwrap_or((w.column, 200, w.column, 300));
    if let Some(old) = w.old {
        oss_server::modules::bricks::drop_brick(&mut h.zone, a, w.brick_freq, seg);
        h.tick(old);
    }
    // a ship's first packets on a team are not judged
    let t = h.t as u32;
    h.send_pos(p, t, w.x, 4000, 0, 1000, 0, 0);
    h.tick(10);
    h.send_pos(p, t + 10, w.x, 4000, 0, 1000, 0, 0);
    h.tick(10);
    let mut buf = Vec::new();
    C2SPosition {
        time: t + 20,
        x: w.x,
        y: 4000,
        x_speed: w.x_speed,
        y_speed: w.y_speed,
        energy: 1000,
        ..Default::default()
    }
    .encode(&mut buf);
    h.zone.handle_packet(p, &buf);
    h.lo.collect(&mut h.zone);
    h.tick(w.late);
    if w.old.is_none() {
        oss_server::modules::bricks::drop_brick(&mut h.zone, a, w.brick_freq, seg);
    }
    h.tick(w.server_ticks.unwrap_or(w.jump_after.into()));
    h.flash_pos(p, t + 20 + w.jump_after, w.to.0, w.to.1, 1000);
    h.seen()
}

/// Clients warp a ship of another team that a new brick lands on to a spawn
/// point, with the flash bit and no change to its energy: that jump is not
/// a finding and costs no portal. The same jump is a teleport when the
/// brick is the ship's own team's, when it misses the ship, or when the
/// ship doesn't come out in a spawn area. A brick older than any client's
/// round trip warps nobody: a ship found in one got there some other way.
#[test]
fn a_brick_dropped_on_an_enemy_ship_warps_it_to_spawn() {
    assert!(brick_warp(0, 250, SPAWN).is_empty(), "a brick warp");
    // the ship's radius (14 pixels) reaches into the next column, pixels
    // 3984..4000, and not the one past it
    assert!(brick_warp(0, 249, SPAWN).is_empty(), "overlapping its edge");
    assert_eq!(
        brick_warp(0, 248, SPAWN),
        vec![Check::Teleport],
        "beside it"
    );
    assert!(
        brick_warp_after(0, 250, SPAWN, Some(600)).contains(&Check::Teleport),
        "an old brick"
    );
    // older than this ship's grace (150 ticks with no ping measured) at its
    // last packet, though younger than the longest grace any ship gets
    assert!(
        brick_warp_after(0, 250, SPAWN, Some(180)).contains(&Check::Teleport),
        "older than the ship's grace"
    );
    // a brick dropped long after the ship's last packet is not judged from
    // where that packet put it
    assert!(
        brick_warp_with(Warp {
            late: 60,
            ..Warp::default()
        })
        .contains(&Check::Teleport),
        "a brick long after the last packet"
    );
    assert_eq!(
        brick_warp(1, 250, SPAWN),
        vec![Check::Teleport],
        "own team's"
    );
    assert_eq!(brick_warp(0, 240, SPAWN), vec![Check::Teleport], "missed");
    assert_eq!(
        brick_warp(0, 250, (9000, 4000)),
        vec![Check::Teleport],
        "not to a spawn"
    );
}

/// Clients test the overlap where the ship is when the brick reaches them,
/// after its last packet: a ship short of the brick at its last packet,
/// flying into it, is warped and excused; the same ship flying away from it
/// is not.
#[test]
fn a_brick_warp_counts_where_the_ship_flew_after_its_last_packet() {
    // at x 3970 the ship's box ends at 3984, short of column 250 (pixel
    // 4000); 2 pixels a tick for the 10 ticks to the jump takes it to 4004
    let flying = |x_speed| {
        brick_warp_with(Warp {
            x: 3970,
            x_speed,
            ..Warp::default()
        })
    };
    assert!(flying(2000).is_empty(), "flying into it");
    assert_eq!(flying(-2000), vec![Check::Teleport], "flying away");
    assert_eq!(flying(0), vec![Check::Teleport], "sitting short of it");
}

/// The ship is flown on from its last packet only as fast as an honest
/// ship can report, only along its path, and for at most 30 ticks.
#[test]
fn a_brick_warp_flies_the_ship_on_only_as_far_as_it_honestly_could() {
    // a claimed 32000 (320 pixels in the 10 ticks) toward a brick at column
    // 260, 176 pixels past the ship's box: a warbird reports at most about
    // 5 pixels a tick
    let claimed = brick_warp_with(Warp {
        x: 3970,
        x_speed: 32000,
        column: 260,
        ..Warp::default()
    });
    assert!(claimed.contains(&Check::Teleport), "{claimed:?}");
    // diagonally up and right, 2 pixels a tick each way, past a one-tile
    // brick at (250, 250): its box reaches x 4000 only from the 8th tick,
    // by which time it has risen above y 4000, so only the corner of the
    // path's bounding box touches the tile
    let diagonal = |tiles| {
        brick_warp_with(Warp {
            x: 3970,
            x_speed: 2000,
            y_speed: -2000,
            tiles: Some(tiles),
            ..Warp::default()
        })
    };
    assert_eq!(
        diagonal((250, 250, 250, 250)),
        vec![Check::Teleport],
        "a corner off the path"
    );
    assert!(
        diagonal((250, 249, 250, 249)).is_empty(),
        "a tile on the path"
    );
    // half a pixel a tick: 16 pixels to the brick takes 32 ticks, and the
    // jump comes 40 after the last packet
    let slow = brick_warp_with(Warp {
        x: 3970,
        x_speed: 500,
        jump_after: 40,
        ..Warp::default()
    });
    assert!(slow.contains(&Check::Teleport), "{slow:?}");
}

/// The ship is flown on for no longer than the motion checks allow the
/// time between its packets, their 10 ticks of jitter tolerance included,
/// not for whatever its clock claims: with no clock budget, a packet
/// claiming 30 ticks that the server saw 5 apart is flown on for 15. An
/// honest packet that arrives early is still flown on for all its ticks,
/// inside the clock budget or, with none left, inside the tolerance.
#[test]
fn a_brick_warp_flies_the_ship_on_no_longer_than_the_clock_allows() {
    // a pixel a tick from x 3970: the box reaches column 250 (pixel 4000)
    // on the 16th tick
    let warp = |jump_after, server_ticks, ac| {
        brick_warp_with(Warp {
            x: 3970,
            x_speed: 1000,
            jump_after,
            server_ticks: Some(server_ticks),
            ac,
            ..Warp::default()
        })
    };
    let ahead = warp(30, 5, "MotionClockBudget = 0\n");
    assert!(ahead.contains(&Check::Teleport), "{ahead:?}");
    // the same claim, 30 ticks apart on the server too
    let honest = warp(30, 30, "MotionClockBudget = 0\n");
    assert!(honest.is_empty(), "{honest:?}");
    // 20 ticks claimed, arriving 14 after the last: jitter the default
    // budget covers
    let early = warp(20, 14, "");
    assert!(early.is_empty(), "{early:?}");
    // the same with the budget drained: the motion check's tolerance
    // covers the 6 ticks, and so does the sweep
    let drained = warp(20, 14, "MotionClockBudget = 0\n");
    assert!(drained.is_empty(), "{drained:?}");
}

/// The speed the ship is flown on at is capped where oss-sim's speed check
/// would count a reading, its 10% tolerance included: 3250 (the warbird's
/// top speed) times 1.1 times the 25% margin, about 4468. A reading of 4400,
/// which the check doesn't count, is flown on at in full.
#[test]
fn a_brick_warp_caps_the_speed_where_the_speed_check_counts() {
    // from x 3858 the box (to 3872) needs 128 pixels in the 30 ticks to
    // reach column 250: 4400 makes 132, while a cap without the tolerance
    // (about 4062) would make 121
    let r = brick_warp_with(Warp {
        x: 3858,
        x_speed: 4400,
        jump_after: 30,
        ..Warp::default()
    });
    assert!(r.is_empty(), "{r:?}");
}

/// Sets `[Brick] CountBricksAsWalls` in `p`'s arena and tells the arena.
fn set_bricks_as_walls(h: &mut H, p: PlayerId, on: bool) {
    let arena = arena_of(h, p);
    let a = h.zone.arenas.get_mut(arena).expect("arena");
    let mut cfg = (*a.cfg).clone();
    cfg.set("Brick", "CountBricksAsWalls", if on { "1" } else { "0" });
    a.cfg = Arc::new(cfg);
    h.zone.fire(&oss_server::modules::arenaman::ArenaAction {
        arena,
        action: oss_server::modules::arenaman::ArenaActionKind::ConfChanged,
    });
    h.tick(2);
}

/// Turning `Brick:CountBricksAsWalls` off takes the live bricks out of the
/// map the motion checks use, and turning it back on puts them back.
#[test]
fn count_bricks_as_walls_follows_a_config_change() {
    let mut h = bricks_arena();
    let p = h.player("alice");
    set_freq(&mut h, p, 1);
    settle(&mut h, p);
    let a = arena_of(&h, p);
    oss_server::modules::bricks::drop_brick(&mut h.zone, a, 0, BRICK);
    h.tick(SEEN);
    cross(&mut h, p);
    assert_eq!(h.seen(), vec![Check::Wall]);
    set_bricks_as_walls(&mut h, p, false);
    cross(&mut h, p);
    assert_eq!(h.seen(), vec![Check::Wall], "off");
    set_bricks_as_walls(&mut h, p, true);
    cross(&mut h, p);
    assert_eq!(h.seen(), vec![Check::Wall, Check::Wall], "on again");
}

/// How long a new brick waits before it counts grows with the ship's round
/// trip: 80 ticks after a drop, a ship with a 100 ms round trip has had
/// time to see it, and one with 1200 ms hasn't.
#[test]
fn a_new_brick_waits_for_the_ships_round_trip() {
    let mut h = bricks_arena();
    let (near, far) = (h.player("alice"), h.player("bob"));
    for p in [near, far] {
        set_freq(&mut h, p, 1);
        settle(&mut h, p);
    }
    oss_server::modules::lagdata::transport(&mut h.zone, near, 100, 0, 0, None);
    oss_server::modules::lagdata::transport(&mut h.zone, far, 1200, 0, 0, None);
    let a = arena_of(&h, near);
    oss_server::modules::bricks::drop_brick(&mut h.zone, a, 0, BRICK);
    // judged 80 ticks after the drop
    h.tick(50);
    cross(&mut h, near);
    assert_eq!(h.seen(), vec![Check::Wall], "100 ms");
    // judged 120 ticks after the drop
    cross(&mut h, far);
    assert_eq!(h.seen(), vec![Check::Wall], "1200 ms");
    h.tick(SEEN);
    cross(&mut h, far);
    assert_eq!(h.seen(), vec![Check::Wall, Check::Wall], "1200 ms, later");
}
