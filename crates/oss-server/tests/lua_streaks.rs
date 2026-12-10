//! The `examples/lua/streaks` module in a zone: kills in a row announced at
//! set counts, with a bonus paid through the ledger (`wallet.credit`), a
//! `REWARD` for a shop pack holder, repeats, every way a streak ends, kills
//! that don't count, `MinPlayers`, nothing without counts, an announcement
//! without a bonus where the arena has no shop, and a bonus refused at the
//! per-call cap.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::shop::{self, ShopMessage};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::lua::host::module_state;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::{items, pack_archive};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const MAIN: &str = include_str!("../../../examples/lua/streaks/main.lua");
const MANIFEST: &str = include_str!("../../../examples/lua/streaks/module.toml");

const PACK: &str = "example.shop";
/// The shop pack's archive: an invented one the zone's pack checks take.
static ARCHIVE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    pack_archive::build_archive(PACK, "1.0.0", "", &[("assets/readme.txt", b"test shop")])
});

const GLOBAL: &str = "\
[Chat]
MessageReliable = 1
[Packs]
Optional = example.shop 1.0.0
[Items]
StartMoney = 1000
Category1 = Hull
[Item1]
Name = Test Cell
Category = 1
Buy = 300
Ships = all
Max = 3
";

/// An arena with the shop, the module and its ledger access; `streaks` is
/// its `[streaks]` section.
fn arena(shop: bool, streaks: &str, ledger: &str) -> String {
    let shop = if shop {
        "[Modules]\nAttachModules = items\n"
    } else {
        ""
    };
    format!(
        "{shop}[Lua]\nModules = streaks\n\
         [Security]\nMaxDeathWithoutFiring = 1000\n\
         [Ledger.streaks]\nEarnPerPlayerHour = 100000\n{ledger}\
         [streaks]\n{streaks}"
    )
}

const STREAKS: &str = "\
Thresholds = 5, 3 junk 3
Money = 50 30 99
Exp = 5 3
Repeat = 2
EndAnnounce = 3
MinPlayers = 2
";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn temp_zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "oss-lua-streaks-{}-{nanos}-{n}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("conf/global.conf", GLOBAL.into()),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        ("conf/groupdef.conf", b"[default]\ncmd_go = 1\n".to_vec()),
        ("conf/staff.conf", Vec::new()),
        (
            "arenas/(default)/arena.conf",
            arena(true, STREAKS, "").into(),
        ),
        ("arenas/noshop/arena.conf", arena(false, STREAKS, "").into()),
        (
            "arenas/off/arena.conf",
            arena(true, "Money = 50\n", "").into(),
        ),
        (
            "arenas/crowded/arena.conf",
            arena(true, "Thresholds = 1\nMoney = 10\nMinPlayers = 3\n", "").into(),
        ),
        (
            "arenas/capped/arena.conf",
            arena(
                true,
                "Thresholds = 1\nMoney = 500\n",
                "[Ledger]\nMoneyPerCall = 100\n",
            )
            .into(),
        ),
        (
            "arenas/negative/arena.conf",
            arena(true, "Thresholds = 1 2\nMoney = 10 10\nExp = 1 -5\n", "").into(),
        ),
        ("packs/example.shop-1.0.0.zip", ARCHIVE.clone()),
        ("lua/streaks/main.lua", MAIN.into()),
        ("lua/streaks/module.toml", MANIFEST.into()),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(data).into()
}

/// What a client was sent: shop messages and chat lines.
#[derive(Default, Debug)]
struct Got {
    shop: Vec<ShopMessage>,
    chat: Vec<String>,
}

impl Got {
    fn streak_lines(&self) -> Vec<&str> {
        self.chat
            .iter()
            .map(String::as_str)
            .filter(|l| l.contains("streak"))
            .collect()
    }
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "items", "lua"]);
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
            arena_type: if arena.is_some() {
                c2s::arena_type::NAMED
            } else {
                -1
            },
            arena: FixedStr::new(arena.unwrap_or("").as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
    }

    /// Logs in (holding the shop pack if `packed`), enters `arena` (the
    /// default one if `None`), takes a Warbird and is put on `freq`.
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
                    sha256: sha256(&ARCHIVE[..]),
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
        self.tick(2);
    }

    /// `killer` kills `killed` `n` times; what `watch` was sent meanwhile.
    fn kills(&mut self, killer: PlayerId, killed: PlayerId, n: u32, watch: PlayerId) -> Got {
        let mut all = Got::default();
        for _ in 0..n {
            self.kill(killer, killed);
            let g = self.take(watch);
            all.shop.extend(g.shop);
            all.chat.extend(g.chat);
        }
        self.drain();
        all
    }

    /// Drops what every player was sent so far.
    fn drain(&mut self) {
        let all: Vec<PlayerId> = self.zone.players.iter().map(|p| p.id).collect();
        for p in all {
            self.take(p);
        }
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

    /// The `streak` rows of the player stored as `name`: (money, exp).
    fn rows(&self, name: &str) -> Vec<(i64, i64)> {
        items::ledger(&self.zone, name, 100)
            .into_iter()
            .filter(|r| r.reason == "streak")
            .map(|r| (r.delta, r.exp_delta))
            .collect()
    }
}

#[test]
fn counts_and_repeats_announce_and_pay_through_the_wallet() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha", true, None, 0);
    let b = h.join("bravo", false, None, 1);
    // counts 3 and 5 (sorted, "junk" skipped, the second 3 dropped), then
    // every 2 past 5: 7, 9
    let got = h.kills(a, b, 9, a);
    assert_eq!(
        got.streak_lines(),
        [
            "alpha is on a 3-kill streak!",
            "alpha is on a 5-kill streak!",
            "alpha is on a 7-kill streak!",
            "alpha is on a 9-kill streak!",
        ]
    );
    // by position: 5 -> (50, 5), 3 -> (30, 3); a repeat pays the last
    // count's (rows newest first)
    assert_eq!(h.rows("alpha"), [(50, 5), (50, 5), (50, 5), (30, 3)]);
    assert_eq!(h.wallet(a), (1000 + 30 + 150, 3 + 15));
    // the pack holder sees each bonus as a REWARD, then the new INVENTORY
    let rewards: Vec<(i32, u8, &str)> = got
        .shop
        .iter()
        .filter_map(|m| match m {
            ShopMessage::Reward(r) => Some((r.money_delta, r.reason, r.text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(rewards[0], (30, shop::reason::KILL, "3-kill streak"));
    assert_eq!(rewards.len(), 4);
    assert!(matches!(
        got.shop.last(),
        Some(ShopMessage::Inventory(i)) if i.money == 1180
    ));
}

#[test]
fn death_ends_a_streak_and_a_long_one_is_announced() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha", false, None, 0);
    let b = h.join("bravo", false, None, 1);
    h.kills(a, b, 2, a);
    // too short to announce its end
    let got = h.kills(b, a, 1, b);
    assert!(got.streak_lines().is_empty(), "{got:?}");
    let got = h.kills(a, b, 3, a);
    assert_eq!(got.streak_lines(), ["alpha is on a 3-kill streak!"]);
    let got = h.kills(b, a, 1, b);
    assert_eq!(got.streak_lines(), ["bravo ended alpha's 3-kill streak."]);
    // alpha starts again from 0
    let got = h.kills(a, b, 2, a);
    assert!(got.streak_lines().is_empty(), "{got:?}");
    assert_eq!(h.rows("alpha"), [(30, 3)]);
}

#[test]
fn leaving_the_arena_and_spectating_end_a_streak() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha", false, None, 0);
    let b = h.join("bravo", false, None, 1);
    h.kills(a, b, 2, a);
    h.ship(a, 8);
    h.ship(a, 0);
    h.zone.players.get_mut(a).expect("player").freq = 0;
    let got = h.kills(a, b, 2, a);
    assert!(
        got.streak_lines().is_empty(),
        "spectating ended it: {got:?}"
    );
    h.go(a, Some("noshop"));
    h.go(a, None);
    h.ship(a, 0);
    h.zone.players.get_mut(a).expect("player").freq = 0;
    h.take(a);
    let got = h.kills(a, b, 2, a);
    assert!(got.streak_lines().is_empty(), "leaving ended it: {got:?}");
    let got = h.kills(a, b, 1, a);
    assert_eq!(got.streak_lines(), ["alpha is on a 3-kill streak!"]);
}

#[test]
fn teammate_and_self_kills_do_not_count() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha", false, None, 0);
    let mate = h.join("mate", false, None, 0);
    h.join("bravo", false, None, 1);
    let got = h.kills(a, mate, 3, a);
    assert!(got.streak_lines().is_empty(), "{got:?}");
    let got = h.kills(a, a, 3, a);
    assert!(got.streak_lines().is_empty(), "{got:?}");
    assert!(h.rows("alpha").is_empty());
}

#[test]
fn kills_need_min_players_in_ships() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha", false, Some("crowded"), 0);
    let b = h.join("bravo", false, Some("crowded"), 1);
    let got = h.kills(a, b, 1, a);
    assert!(got.streak_lines().is_empty(), "two of three: {got:?}");
    h.join("charlie", false, Some("crowded"), 2);
    let got = h.kills(a, b, 1, a);
    assert_eq!(got.streak_lines(), ["alpha is on a 1-kill streak!"]);
    assert_eq!(h.rows("alpha"), [(10, 0)]);
}

/// Kills of or by a bot don't count, and bots don't count toward
/// MinPlayers; a bot's kill still ends its victim's streak.
#[test]
fn bots_do_not_count() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha", false, Some("crowded"), 0);
    let b = h.join("bravo", false, Some("crowded"), 1);
    let bot = h.join("botty", false, Some("crowded"), 2);
    h.zone.players.get_mut(bot).expect("bot").kind = ClientKind::Fake;
    // three in ships, but one is a bot: MinPlayers 3 isn't met
    let got = h.kills(a, b, 1, a);
    assert!(
        got.streak_lines().is_empty(),
        "a bot made the third: {got:?}"
    );
    h.join("charlie", false, Some("crowded"), 3);
    let got = h.kills(a, bot, 2, a);
    assert!(
        got.streak_lines().is_empty(),
        "a bot's death counted: {got:?}"
    );
    let got = h.kills(bot, b, 2, a);
    assert!(
        got.streak_lines().is_empty(),
        "a bot's kill counted: {got:?}"
    );
    assert!(h.rows("alpha").is_empty() && h.rows("botty").is_empty());
    // a real kill still counts, and a bot's kill ends the streak
    let got = h.kills(a, b, 1, a);
    assert_eq!(got.streak_lines(), ["alpha is on a 1-kill streak!"]);
    h.kills(bot, a, 1, a);
    let got = h.kills(a, b, 1, a);
    assert_eq!(
        got.streak_lines(),
        ["alpha is on a 1-kill streak!"],
        "the streak restarted"
    );
    assert_eq!(h.rows("alpha"), [(10, 0), (10, 0)]);
}

#[test]
fn without_a_shop_a_streak_is_announced_and_not_paid() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha", false, Some("noshop"), 0);
    let b = h.join("bravo", false, Some("noshop"), 1);
    let before = h.wallet(a);
    let got = h.kills(a, b, 3, a);
    assert_eq!(got.streak_lines(), ["alpha is on a 3-kill streak!"]);
    assert_eq!(h.wallet(a), before);
    assert!(h.rows("alpha").is_empty());
}

#[test]
fn with_no_counts_nothing_happens() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha", false, Some("off"), 0);
    let b = h.join("bravo", false, Some("off"), 1);
    let got = h.kills(a, b, 6, a);
    assert!(got.streak_lines().is_empty(), "{got:?}");
    assert!(h.rows("alpha").is_empty());
}

#[test]
fn a_bonus_over_the_cap_is_refused_and_the_streak_still_announced() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha", true, Some("capped"), 0);
    let b = h.join("bravo", false, Some("capped"), 1);
    let before = h.wallet(a);
    let got = h.kills(a, b, 1, a);
    assert_eq!(got.streak_lines(), ["alpha is on a 1-kill streak!"]);
    assert_eq!(h.wallet(a), before, "500 is over MoneyPerCall 100");
    assert!(h.rows("alpha").is_empty());
    assert!(
        !got.shop.iter().any(|m| matches!(m, ShopMessage::Reward(_))),
        "{got:?}"
    );
}

#[test]
fn a_negative_bonus_stops_the_module_with_a_clear_error() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha", false, Some("negative"), 0);
    let arena = h.zone.players.get(a).and_then(|p| p.arena).expect("arena");
    let state = module_state(&h.zone, arena, "streaks").expect("started");
    assert!(!state.running, "{state:?}");
    let e = state.last_error.expect("an error");
    assert!(
        e.contains("Exp entry 2 is -5") && e.contains("taking experience away isn't supported"),
        "{e}"
    );
}

/// The init zone (`--init-zone`) writes the module's files but turns it on
/// nowhere: no `[Lua] Modules` line in any of its configuration names it.
#[test]
fn the_init_zone_ships_streaks_switched_off() {
    use oss_server::default_zone::FILES;
    use oss_server::lua::host::parse_modules;
    let names: Vec<&str> = FILES.iter().map(|(p, _)| *p).collect();
    for f in [
        "lua/streaks/main.lua",
        "lua/streaks/module.toml",
        "lua/streaks/README.md",
    ] {
        assert!(names.contains(&f), "{f} is written");
    }
    for (path, data) in FILES.iter().filter(|(p, _)| p.ends_with(".conf")) {
        let text = String::from_utf8_lossy(data);
        let mut section = String::new();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with(';') || line.starts_with('#') {
                continue;
            }
            if let Some(s) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                section = s.trim().to_ascii_lowercase();
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if section == "lua" && key.trim().eq_ignore_ascii_case("modules") {
                let value = value.split(';').next().unwrap_or("");
                assert!(
                    !parse_modules(value).contains_key("streaks"),
                    "{path} turns streaks on: {line}"
                );
            }
        }
    }
}
