//! The `streaks` module: kills in a row announced at thresholds and repeats,
//! the bonus paid through the items wallet (ledger row and the shop pack's
//! `REWARD`), the resets on death, leaving and spectating, kills that don't
//! count, `MinPlayers`, an arena without `items`, and an arena with no
//! thresholds. Kills are real death packets. Every name and amount here is
//! invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::shop::{Inventory, Reward, ShopMessage, reason};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::game::KillAnnounced;
use oss_server::modules::items;
use oss_server::modules::streaks;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const PACK: &str = "example.shop";

const GLOBAL: &str = "\
[Chat]
MessageReliable = 1
[Packs]
Optional = example.shop 1.0.0
[Items]
StartMoney = 1000
[Item1]
Name = Test Cell
Buy = 300
Sell = 150
Ships = all
Max = 3
Props = energy:200
";

/// Thresholds 2 and 4, a repeat every 3 past 4, and ends of 2 or more
/// announced.
const ARENA: &str = "\
[Modules]
AttachModules = items streaks
[Streaks]
Thresholds = 4 2
Money = 40 20
Exp = 4 2
Repeat = 3
EndAnnounce = 2
MinPlayers = 2
[Misc]
A = 1
";

/// Streaks without items: announced, not paid.
const NO_ITEMS: &str = "\
[Modules]
AttachModules = streaks
[Streaks]
Thresholds = 2
Money = 20
MinPlayers = 2
";

/// Attached with no thresholds: off.
const OFF: &str = "\
[Modules]
AttachModules = items streaks
[Streaks]
Money = 20
";

/// Three players in ships needed.
const CROWDED: &str = "\
[Modules]
AttachModules = items streaks
[Streaks]
Thresholds = 1
Money = 5
MinPlayers = 3
";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A stored zip with one file: the pack archive the zone offers.
fn pack_zip() -> Vec<u8> {
    let name = b"README.txt";
    let data = b"test shop pack";
    let n = (name.len() as u16).to_le_bytes();
    let len = (data.len() as u32).to_le_bytes();
    let mut z = Vec::new();
    z.extend_from_slice(b"PK\x03\x04\x14\0\0\0\0\0\0\0\0\0\0\0\0\0");
    z.extend_from_slice(&len);
    z.extend_from_slice(&len);
    z.extend_from_slice(&n);
    z.extend_from_slice(&[0, 0]);
    z.extend_from_slice(name);
    z.extend_from_slice(data);
    let cd = z.len() as u32;
    z.extend_from_slice(b"PK\x01\x02\x14\0\x14\0\0\0\0\0\0\0\0\0\0\0\0\0");
    z.extend_from_slice(&len);
    z.extend_from_slice(&len);
    z.extend_from_slice(&n);
    z.extend_from_slice(&[0; 12]);
    z.extend_from_slice(&0u32.to_le_bytes());
    z.extend_from_slice(name);
    let cd_len = z.len() as u32 - cd;
    z.extend_from_slice(b"PK\x05\x06\0\0\0\0\x01\0\x01\0");
    z.extend_from_slice(&cd_len.to_le_bytes());
    z.extend_from_slice(&cd.to_le_bytes());
    z.extend_from_slice(&[0, 0]);
    z
}

fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(data).into()
}

fn temp_zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-streaks-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let zip = pack_zip();
    let files: [(&str, &[u8]); 9] = [
        ("conf/global.conf", GLOBAL.as_bytes()),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", b"[default]\ncmd_go = 1\n"),
        ("conf/staff.conf", b""),
        ("arenas/(default)/arena.conf", ARENA.as_bytes()),
        ("arenas/noitems/arena.conf", NO_ITEMS.as_bytes()),
        ("arenas/off/arena.conf", OFF.as_bytes()),
        ("arenas/crowded/arena.conf", CROWDED.as_bytes()),
        ("packs/example.shop-1.0.0.zip", &zip),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

/// What a client was sent: shop messages and chat lines.
#[derive(Default, Debug)]
struct Got {
    shop: Vec<ShopMessage>,
    chat: Vec<String>,
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "items", "streaks"]);
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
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

    fn go(&mut self, p: PlayerId, arena: Option<&str>) {
        let mut buf = Vec::new();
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
        self.tick(20);
    }

    /// Logs in (offering the shop pack if `packed`), enters `arena` (the
    /// default arena if `None`), takes a Warbird and is put on `freq`.
    fn join(&mut self, name: &str, packed: bool, arena: Option<&str>, freq: u16) -> PlayerId {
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
        if packed {
            let caps = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities::default(),
                packs: vec![PackEntry {
                    id: PACK.into(),
                    version: [1, 0, 0],
                    sha256: sha256(&pack_zip()),
                }],
            }));
            self.send(p, &caps.encode(Via::DATAGRAM).expect("encode"));
            self.tick(2);
        }
        self.go(p, arena);
        self.ship(p, 0);
        self.zone.players.get_mut(p).expect("player").freq = freq;
        self.take(p);
        p
    }

    fn ship(&mut self, p: PlayerId, ship: u8) {
        self.send(p, &[c2s::kind::SET_SHIP, ship]);
        self.tick(2);
    }

    /// `killed` reports being killed by `killer` (a real death packet).
    fn kill(&mut self, killer: PlayerId, killed: PlayerId) {
        let mut buf = Vec::new();
        c2s::Death {
            killer: killer.0 as i16,
            bounty: 0,
        }
        .encode(&mut buf);
        self.send(killed, &buf);
        self.tick(1);
    }

    fn take(&mut self, p: PlayerId) -> Got {
        let mut got = Got::default();
        for (d, _) in self.lo.take(p) {
            match d.first() {
                Some(&k) if k == s2c::kind::CHAT => {
                    let c = S2CChat::decode(&d).expect("chat").0;
                    got.chat.push(String::from_utf8_lossy(&c.text).into_owned());
                }
                Some(&ext::TYPE) => {
                    let f = Frame::decode(&d, Via::DATAGRAM)
                        .or_else(|_| Frame::decode(&d, Via::Sized))
                        .expect("valid frame");
                    if let Message::Data(b) = f.message
                        && let Ok(m) = ShopMessage::decode(&b)
                    {
                        got.shop.push(m);
                    }
                }
                _ => {}
            }
        }
        got
    }

    fn wallet(&self, p: PlayerId) -> (u32, u32) {
        (
            items::money(&self.zone, p).expect("wallet"),
            items::exp(&self.zone, p).expect("wallet"),
        )
    }

    fn streak(&self, p: PlayerId) -> u32 {
        streaks::streak(&self.zone, p)
    }
}

fn streak_lines(got: &Got) -> Vec<&str> {
    got.chat
        .iter()
        .map(String::as_str)
        .filter(|l| l.contains("streak"))
        .collect()
}

fn streak_rows(h: &H, name: &str) -> Vec<(i64, i64)> {
    items::ledger(&h.zone, name, 100)
        .into_iter()
        .filter(|r| r.reason == "streak")
        .map(|r| (r.delta, r.exp_delta))
        .collect()
}

#[test]
fn thresholds_and_repeats_announce_and_pay_through_the_wallet() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", true, None, 0);
    let b = h.join("beta-pilot", false, None, 1);
    let c = h.join("gamma-pilot", false, None, 1);

    h.kill(a, b);
    assert_eq!(h.streak(a), 1);
    assert!(streak_lines(&h.take(c)).is_empty(), "1 is no threshold");
    assert!(h.take(a).shop.is_empty());

    h.kill(a, c);
    // Everyone in the arena hears it; the killer's pack is told why.
    assert_eq!(
        streak_lines(&h.take(b)),
        vec!["alpha-pilot is on a 2-kill streak!"]
    );
    assert_eq!(
        h.take(a).shop,
        vec![
            ShopMessage::Reward(Reward {
                money_delta: 20,
                exp_delta: 2,
                reason: reason::KILL,
                text: "2-kill streak".into(),
            }),
            ShopMessage::Inventory(Inventory {
                money: 1020,
                ship: 0,
                items: vec![],
                exp: Some(2),
            }),
        ]
    );
    assert_eq!(h.wallet(a), (1020, 2));

    // 3: nothing; 4: the second threshold; 5, 6: nothing; 7: a repeat of 4's
    // bonus; 10: another.
    for n in 3..=10u32 {
        let victim = if n % 2 == 0 { b } else { c };
        h.kill(a, victim);
        assert_eq!(h.streak(a), n);
    }
    assert_eq!(
        streak_lines(&h.take(b)),
        vec![
            "alpha-pilot is on a 4-kill streak!",
            "alpha-pilot is on a 7-kill streak!",
            "alpha-pilot is on a 10-kill streak!",
        ]
    );
    assert_eq!(h.wallet(a), (1020 + 3 * 40, 2 + 3 * 4));
    assert_eq!(
        streak_rows(&h, "alpha-pilot"),
        vec![(40, 4), (40, 4), (40, 4), (20, 2)],
        "one ledger row per bonus, newest first"
    );
}

#[test]
fn death_ends_a_streak_and_a_long_one_is_announced() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", false, None, 0);
    let b = h.join("beta-pilot", false, None, 1);
    h.kill(a, b);
    h.kill(a, b);
    h.kill(a, b);
    assert_eq!(h.streak(a), 3);
    h.take(a);
    h.kill(b, a);
    assert_eq!(h.streak(a), 0);
    assert_eq!(h.streak(b), 1);
    assert_eq!(
        streak_lines(&h.take(a)),
        vec!["beta-pilot ended alpha-pilot's 3-kill streak."]
    );
    // A streak shorter than EndAnnounce ends quietly.
    h.kill(a, b);
    assert!(streak_lines(&h.take(a)).is_empty());
}

#[test]
fn leaving_the_arena_and_spectating_end_a_streak() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", false, None, 0);
    let b = h.join("beta-pilot", false, None, 1);
    let c = h.join("gamma-pilot", false, None, 1);
    h.kill(a, b);
    assert_eq!(h.streak(a), 1);
    h.ship(a, 8);
    assert_eq!(h.streak(a), 0, "spectating");
    h.ship(a, 0);
    h.zone.players.get_mut(a).expect("player").freq = 0;
    h.kill(a, b);
    assert_eq!(h.streak(a), 1);
    h.go(a, Some("off"));
    assert_eq!(h.streak(a), 0, "left the arena");
    // A ship change that isn't to spectator keeps it.
    h.zone.players.get_mut(c).expect("player").freq = 0;
    h.kill(c, b);
    assert_eq!(h.streak(c), 1);
    h.ship(c, 1);
    assert_eq!(h.streak(c), 1);
}

#[test]
fn teammate_self_and_fake_kills_do_not_count() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", false, None, 0);
    let b = h.join("beta-pilot", false, None, 0);
    let _c = h.join("gamma-pilot", false, None, 1);
    h.kill(a, b);
    assert_eq!(h.streak(a), 0, "a teammate");
    let arena = h.zone.players.get(a).and_then(|p| p.arena).expect("arena");
    h.zone.fire(&KillAnnounced {
        arena,
        killer: a,
        killed: a,
        points: 0,
        flags: 0,
        green: 0,
    });
    assert_eq!(h.streak(a), 0, "themself");
    let fake = core_mod::new_connection(&mut h.zone, ClientKind::Fake, None).expect("slot");
    h.zone.players.get_mut(fake).expect("player").freq = 1;
    h.zone.fire(&KillAnnounced {
        arena,
        killer: a,
        killed: fake,
        points: 0,
        flags: 0,
        green: 0,
    });
    assert_eq!(h.streak(a), 0, "a fake player");
}

#[test]
fn kills_need_min_players_in_ships() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", false, Some("crowded"), 0);
    let b = h.join("beta-pilot", false, Some("crowded"), 1);
    h.kill(a, b);
    assert_eq!(h.streak(a), 0, "two in ships, three needed");
    let _c = h.join("gamma-pilot", false, Some("crowded"), 1);
    h.kill(a, b);
    assert_eq!(h.streak(a), 1);
    assert_eq!(h.wallet(a), (1005, 0));
}

#[test]
fn without_items_a_streak_is_announced_and_not_paid() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", true, Some("noitems"), 0);
    let b = h.join("beta-pilot", false, Some("noitems"), 1);
    h.kill(a, b);
    h.kill(a, b);
    let got = h.take(a);
    assert_eq!(
        streak_lines(&got),
        vec!["alpha-pilot is on a 2-kill streak!"]
    );
    assert!(got.shop.is_empty());
    assert_eq!(h.wallet(a), (1000, 0));
    assert!(streak_rows(&h, "alpha-pilot").is_empty());
}

#[test]
fn with_no_thresholds_nothing_happens() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", true, Some("off"), 0);
    let b = h.join("beta-pilot", false, Some("off"), 1);
    for _ in 0..5 {
        h.kill(a, b);
    }
    assert_eq!(h.streak(a), 0);
    let got = h.take(a);
    assert!(streak_lines(&got).is_empty());
    assert!(got.shop.is_empty());
}
