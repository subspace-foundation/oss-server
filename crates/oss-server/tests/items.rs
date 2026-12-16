//! The `items` module: buying and selling through the shop pack (`shop`
//! 0.1.0 `DATA` messages) and through chat commands, the money ledger,
//! storage across a restart, the items' effects on the owner's settings, and
//! hostile requests (unknown items, too little money, replays, floods,
//! messages only a server may send). Every name, item and price here is
//! invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::shop::{self, Inventory, Reward, ShopMessage, Stack, reason, status};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::clientset::{OverrideKey, S2C_SETTINGS, SETTINGS_LEN, SettingsBlock};
use oss_server::config::ConfigFile;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::balls::Goal;
use oss_server::modules::core as core_mod;
use oss_server::modules::flagcore::{FlagGain, FlagReset, GainHow};
use oss_server::modules::items::{self, LedgerEntry};
use oss_server::modules::pack_archive;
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
Burst = 8
Window = 100
Category1 = Hull
Category2 = Kit
[Item1]
Name = Test Cell
Key = test-cell
Description = More energy.
Category = 1
Buy = 300
Sell = 150
Ships = all
Max = 3
Props = energy:200
[Item2]
Name = Test Plating
Category = 1
Buy = 5000
Sell = 0
Ships = javelin
Max = 1
Props = speed:-500
[Item3]
Name = Test Beacon
Category = 2
Buy = 0
Sell = 10
Ships = 1 2
Max = 5
Props = decoy:1
";

/// An arena that pays rewards, for the `REWARD` notices (shop 0.2.0).
const REWARDS: &str = "\
[Modules]
AttachModules = items rewards
[Rewards]
KillMoney = 25
KillExp = 3
FlagPickupMoney = 7
FlagWinMoney = 400
FlagWinExp = 40
GoalMoney = 60
GoalExp = 6
GoalTeamMoney = 15
OnlineMoney = 5
OnlineExp = 1
OnlineInterval = 3
MinPlayers = 2
[Misc]
A = 1
";

const ARENA: &str = "\
[Modules]
AttachModules = items
[Warbird]
InitialEnergy = 1000
MaximumEnergy = 1500
[Javelin]
InitialEnergy = 900
MaximumEnergy = 1200
[Misc]
A = 1
";

/// An arena with the ledger but not the native shop (`Items:Shop = 0`).
const LEDGER_ONLY: &str = "\
[Modules]
AttachModules = items
[Items]
Shop = 0
[Warbird]
InitialEnergy = 1000
MaximumEnergy = 1500
";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// The pack archive the zone offers: one the zone's pack checks take.
fn pack_zip() -> Vec<u8> {
    pack_archive::build_archive(
        "example.shop",
        "1.0.0",
        "",
        &[("assets/readme.txt", b"test shop pack")],
    )
}

fn temp_zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-items-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let zip = pack_zip();
    let files: [(&str, &[u8]); 9] = [
        ("conf/global.conf", GLOBAL.as_bytes()),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        (
            "conf/groupdef.conf",
            b"[default]\ncmd_go = 1\ncmd_buy = 1\ncmd_sell = 1\ncmd_shop = 1\ncmd_money = 1\ncmd_iteminfo = 1\ncmd_shipitems = 1\ncmd_give = 1\ncmd_giveexp = 1\ncmd_setmoney = 1\n",
        ),
        ("conf/staff.conf", b""),
        ("arenas/(default)/arena.conf", ARENA.as_bytes()),
        ("arenas/noshop/arena.conf", b"[Misc]\nA = 1\n"),
        ("arenas/rewards/arena.conf", REWARDS.as_bytes()),
        ("arenas/ledger/arena.conf", LEDGER_ONLY.as_bytes()),
        ("packs/example.shop-1.0.0.zip", &zip),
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

/// What a client was sent: shop messages, chat lines and settings packets.
#[derive(Default, Debug)]
struct Got {
    shop: Vec<ShopMessage>,
    chat: Vec<String>,
    settings: Vec<SettingsBlock>,
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    req: u16,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "items", "rewards"]);
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            req: 0,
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

    /// Logs in (offering the shop pack if `packed`), enters `arena` (the
    /// default arena if `None`) and takes a Warbird.
    fn join(&mut self, name: &str, packed: bool, arena: Option<&str>) -> PlayerId {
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
        self.ship(p, 0);
        p
    }

    fn ship(&mut self, p: PlayerId, ship: u8) {
        self.send(p, &[c2s::kind::SET_SHIP, ship]);
        self.tick(2);
    }

    fn data(&mut self, p: PlayerId, m: &ShopMessage) {
        let f = Frame::data(0, m.encode().expect("encode"));
        self.send(p, &f.encode(Via::DATAGRAM).expect("encode"));
    }

    fn next_req(&mut self) -> u16 {
        self.req += 1;
        self.req
    }

    fn buy(&mut self, p: PlayerId, item_id: u16, count: u16) -> u16 {
        let req = self.next_req();
        self.data(
            p,
            &ShopMessage::Buy {
                req,
                item_id,
                count,
            },
        );
        req
    }

    fn sell(&mut self, p: PlayerId, item_id: u16, count: u16) -> u16 {
        let req = self.next_req();
        self.data(
            p,
            &ShopMessage::Sell {
                req,
                item_id,
                count,
            },
        );
        req
    }

    fn command(&mut self, p: PlayerId, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
    }

    fn take(&mut self, p: PlayerId) -> Got {
        let mut got = Got::default();
        for (d, _) in self.lo.take(p) {
            match d.first() {
                Some(&k) if k == s2c::kind::CHAT => {
                    let c = S2CChat::decode(&d).expect("chat").0;
                    got.chat.push(String::from_utf8_lossy(&c.text).into_owned());
                }
                Some(&S2C_SETTINGS) if d.len() == SETTINGS_LEN => {
                    got.settings
                        .push(SettingsBlock::from_bytes(d.try_into().expect("length")));
                }
                Some(&ext::TYPE) => {
                    let f = Frame::decode(&d, Via::DATAGRAM)
                        .or_else(|_| Frame::decode(&d, Via::Sized))
                        .expect("valid frame");
                    if let Message::Data(b) = f.message {
                        got.shop
                            .push(ShopMessage::decode(&b).expect("shop message"));
                    }
                }
                _ => {}
            }
        }
        got
    }

    fn money(&self, p: PlayerId) -> u32 {
        items::money(&self.zone, p).expect("wallet")
    }
}

fn status_of(m: &ShopMessage) -> u8 {
    match m {
        ShopMessage::Result(r) => r.status,
        other => panic!("not a RESULT: {other:?}"),
    }
}

fn setting(b: &SettingsBlock, ship: &str, key: &str) -> u32 {
    b.get(OverrideKey::lookup(ship, key).expect("a setting"))
}

#[test]
fn a_pack_holder_gets_the_catalogue_and_inventory_on_entering() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    // join() also took a Warbird, which sends INVENTORY for the new hull.
    let got = h.take(p);
    let ShopMessage::Catalog(cat) = &got.shop[0] else {
        panic!("CATALOG first, got {:?}", got.shop);
    };
    assert_eq!(cat.items.len(), 3);
    assert_eq!(cat.categories.len(), 2);
    assert_eq!(cat.item(2).expect("item 2").ships, 0b10);
    // shop 0.3.0: the configured key travels with the item; none for the rest.
    assert_eq!(
        cat.item(1).expect("item 1").key.as_deref(),
        Some("test-cell")
    );
    assert_eq!(cat.item(2).expect("item 2").key, None);
    assert_eq!(cat.item(3).expect("item 3").key, None);
    assert_eq!(
        got.shop[1],
        ShopMessage::Inventory(Inventory {
            money: 1000,
            ship: 8,
            exp: Some(0),
            items: vec![]
        })
    );
    assert_eq!(
        got.shop.last(),
        Some(&ShopMessage::Inventory(Inventory {
            money: 1000,
            ship: 0,
            exp: Some(0),
            items: vec![]
        }))
    );
}

#[test]
fn buying_takes_money_fills_the_hull_and_changes_only_the_owners_settings() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    let other = h.join("beta-pilot", true, None);
    h.take(p);
    h.take(other);

    let req = h.buy(p, 1, 2);
    let got = h.take(p);
    let ShopMessage::Result(r) = &got.shop[0] else {
        panic!("RESULT first: {got:?}");
    };
    assert_eq!((r.req, r.status, r.item_id), (req, status::OK, 1));
    assert!(
        r.message.contains("Bought 2 x Test Cell for 600"),
        "{}",
        r.message
    );
    assert_eq!(
        got.shop[1],
        ShopMessage::Inventory(Inventory {
            money: 400,
            ship: 0,
            exp: Some(0),
            items: vec![Stack {
                item_id: 1,
                count: 2
            }]
        })
    );
    assert_eq!(got.settings.len(), 1, "one settings packet for the change");
    let s = &got.settings[0];
    assert_eq!(setting(s, "Warbird", "InitialEnergy"), 1400);
    assert_eq!(setting(s, "Warbird", "MaximumEnergy"), 1900);
    assert_eq!(
        setting(s, "Javelin", "InitialEnergy"),
        900,
        "other hulls unchanged"
    );
    assert!(h.take(other).settings.is_empty(), "nobody else's settings");
    assert_eq!(h.money(p), 400);
}

#[test]
fn effects_survive_ship_changes_death_and_re_entering() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    let killer = h.join("beta-pilot", false, None);
    items::add_money(&mut h.zone, p, 10_000, "test grant");
    h.buy(p, 1, 1);
    h.ship(p, 1);
    h.buy(p, 2, 1);
    h.take(p);
    let cs = h
        .zone
        .iface::<dyn oss_server::modules::clientset::ClientSettings>()
        .expect("clientset");
    let eff = cs.effective(&h.zone, p).expect("settings");
    assert_eq!(setting(&eff, "Warbird", "InitialEnergy"), 1200);
    assert_eq!(setting(&eff, "Javelin", "InitialEnergy"), 900);

    // Back to the Warbird: its hull and settings are as they were, and the
    // pack shows the Warbird's hull.
    h.ship(p, 0);
    let got = h.take(p);
    assert!(got.settings.is_empty(), "no settings resend on ship change");
    assert_eq!(
        got.shop,
        vec![ShopMessage::Inventory(Inventory {
            money: 11_000 - 300 - 5000,
            ship: 0,
            exp: Some(0),
            items: vec![Stack {
                item_id: 1,
                count: 1
            }]
        })]
    );
    let eff = cs.effective(&h.zone, p).expect("settings");
    assert_eq!(setting(&eff, "Warbird", "InitialEnergy"), 1200);

    // A death sends no settings and leaves the overrides in place.
    let mut buf = Vec::new();
    c2s::Death {
        killer: killer.0 as i16,
        bounty: 0,
    }
    .encode(&mut buf);
    h.send(p, &buf);
    h.tick(600);
    assert!(h.take(p).settings.is_empty());
    let eff = cs.effective(&h.zone, p).expect("settings");
    assert_eq!(setting(&eff, "Warbird", "InitialEnergy"), 1200);
    assert_eq!(h.zone.players.get(p).map(|x| x.ship.0), Some(0));

    // Leaving and coming back applies them again.
    let mut buf = Vec::new();
    GoArena {
        ship: 8,
        x_res: 1024,
        y_res: 768,
        arena_type: -3,
        arena: FixedStr::new(b"noshop"),
        ..Default::default()
    }
    .encode(&mut buf);
    h.send(p, &buf);
    h.tick(20);
    let eff = cs.effective(&h.zone, p).expect("settings");
    assert_eq!(
        setting(&eff, "Warbird", "InitialEnergy"),
        0,
        "no shop, no effect (noshop sets no energy)"
    );
    let mut buf = Vec::new();
    GoArena {
        ship: 8,
        x_res: 1024,
        y_res: 768,
        arena_type: -1,
        ..Default::default()
    }
    .encode(&mut buf);
    h.send(p, &buf);
    h.tick(20);
    let got = h.take(p);
    let last = got.settings.last().expect("settings on entering");
    assert_eq!(setting(last, "Warbird", "InitialEnergy"), 1200);
}

#[test]
fn selling_pays_back_and_every_money_change_is_in_the_ledger() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    h.buy(p, 1, 3);
    h.sell(p, 1, 2);
    let got = h.take(p);
    let results: Vec<u8> = got
        .shop
        .iter()
        .filter(|m| matches!(m, ShopMessage::Result(_)))
        .map(status_of)
        .collect();
    assert_eq!(results, vec![status::OK, status::OK]);
    assert_eq!(h.money(p), 1000 - 900 + 300);
    assert_eq!(
        items::hull(&h.zone, p, 0),
        vec![Stack {
            item_id: 1,
            count: 1
        }]
    );
    let led: Vec<(i64, u32, String, u16, u16)> = items::ledger(&h.zone, "Alpha-Pilot", 10)
        .into_iter()
        .map(
            |LedgerEntry {
                 delta,
                 balance,
                 reason,
                 item_id,
                 count,
                 ..
             }| (delta, balance, reason, item_id, count),
        )
        .collect();
    assert_eq!(
        led,
        vec![
            (300, 400, "sell".into(), 1, 2),
            (-900, 100, "buy".into(), 1, 3),
            (1000, 1000, "start".into(), 0, 0),
        ]
    );
    // a sum check: the ledger explains the balance
    let sum: i64 = items::ledger(&h.zone, "alpha-pilot", 100)
        .iter()
        .map(|e| e.delta)
        .sum();
    assert_eq!(sum, i64::from(h.money(p)));
}

#[test]
fn add_money_saturates_and_is_recorded() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", false, None);
    assert_eq!(
        items::add_money(&mut h.zone, p, i64::from(u32::MAX), "test grant"),
        Some(u32::MAX)
    );
    assert_eq!(
        items::add_money(&mut h.zone, p, -i64::from(u32::MAX) * 3, "test fine"),
        Some(0)
    );
    let led = items::ledger(&h.zone, "alpha-pilot", 2);
    assert_eq!(led[0].delta, -i64::from(u32::MAX));
    assert_eq!(led[0].balance, 0);
    assert_eq!(led[1].delta, i64::from(u32::MAX) - 1000);
    assert_eq!(led[1].reason, "test grant");
}

#[test]
fn money_and_hulls_survive_logout_and_a_restart() {
    let dir = temp_zone();
    {
        let mut h = H::new(&dir);
        let p = h.join("alpha-pilot", true, None);
        h.buy(p, 1, 2);
        h.ship(p, 1);
        h.buy(p, 1, 1);
        assert_eq!(h.money(p), 100);
        // the zone is dropped here, without any orderly save
    }
    let mut h = H::new(&dir);
    let p = h.join("ALPHA-PILOT", true, None);
    assert_eq!(h.money(p), 100, "the name is matched without case");
    assert_eq!(
        items::hull(&h.zone, p, 0),
        vec![Stack {
            item_id: 1,
            count: 2
        }]
    );
    assert_eq!(
        items::hull(&h.zone, p, 1),
        vec![Stack {
            item_id: 1,
            count: 1
        }]
    );
    let got = h.take(p);
    assert_eq!(
        got.settings
            .last()
            .map(|s| setting(s, "Warbird", "InitialEnergy")),
        Some(1400),
        "the effects come back with the hull"
    );
    // a new player still starts with the configured money
    let q = h.join("gamma-pilot", false, None);
    assert_eq!(h.money(q), 1000);
}

#[test]
fn refusals_follow_the_spec_order_and_change_nothing() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    h.take(p);
    let cases: [(ShopMessage, u8); 7] = [
        (
            ShopMessage::Buy {
                req: 101,
                item_id: 77,
                count: 1,
            },
            status::UNKNOWN_ITEM,
        ),
        (
            ShopMessage::Buy {
                req: 102,
                item_id: 3,
                count: 1,
            },
            status::NOT_FOR_SALE,
        ),
        (
            ShopMessage::Buy {
                req: 103,
                item_id: 2,
                count: 1,
            },
            status::WRONG_SHIP,
        ),
        (
            ShopMessage::Buy {
                req: 104,
                item_id: 1,
                count: 4,
            },
            status::MAX_COUNT,
        ),
        (
            ShopMessage::Sell {
                req: 105,
                item_id: 2,
                count: 1,
            },
            status::NOT_FOR_SALE,
        ),
        (
            ShopMessage::Sell {
                req: 106,
                item_id: 1,
                count: 1,
            },
            status::NOT_OWNED,
        ),
        (
            ShopMessage::Use {
                req: 107,
                item_id: 1,
            },
            status::NOT_USABLE,
        ),
    ];
    for (m, want) in cases {
        h.data(p, &m);
        h.tick(20);
        let got = h.take(p);
        assert_eq!(got.shop.len(), 1, "RESULT alone for {m:?}");
        assert_eq!(status_of(&got.shop[0]), want, "{m:?}");
        let ShopMessage::Result(r) = &got.shop[0] else {
            unreachable!()
        };
        assert!(!r.message.is_empty(), "a refusal says why");
        assert!(got.settings.is_empty());
    }
    assert_eq!(h.money(p), 1000);
    assert!(items::hull(&h.zone, p, 0).is_empty());
}

#[test]
fn too_little_money_is_refused_without_overflow() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    h.ship(p, 1);
    h.take(p);
    h.buy(p, 2, 1);
    let got = h.take(p);
    assert_eq!(status_of(&got.shop[0]), status::NO_MONEY);
    let ShopMessage::Result(r) = &got.shop[0] else {
        unreachable!()
    };
    assert_eq!(r.message, "That costs 5000; you have 1000.");
    // Even with every coin there is, a count that would wrap 32 bits fails.
    items::add_money(&mut h.zone, p, i64::from(u32::MAX), "test grant");
    h.ship(p, 0);
    h.take(p);
    h.buy(p, 1, u16::MAX);
    assert_eq!(status_of(&h.take(p).shop[0]), status::MAX_COUNT);
    assert_eq!(h.money(p), u32::MAX);
}

#[test]
fn a_replayed_request_is_answered_again_but_applied_once() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    h.take(p);
    let buy = ShopMessage::Buy {
        req: 9,
        item_id: 1,
        count: 1,
    };
    h.data(p, &buy);
    let first = h.take(p);
    assert_eq!(status_of(&first.shop[0]), status::OK);
    for _ in 0..3 {
        h.data(p, &buy);
        let again = h.take(p);
        assert_eq!(again.shop, vec![first.shop[0].clone()], "the same answer");
        assert!(again.settings.is_empty());
    }
    assert_eq!(h.money(p), 700, "charged once");
    assert_eq!(items::ledger(&h.zone, "alpha-pilot", 10).len(), 2);
    // after the replay window the same req is a new request
    h.tick(items::REPLAY_TICKS);
    h.data(p, &buy);
    assert_eq!(status_of(&h.take(p).shop[0]), status::OK);
    assert_eq!(h.money(p), 400);
}

#[test]
fn a_flood_is_answered_busy_then_dropped() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    h.take(p);
    for _ in 0..30 {
        h.buy(p, 77, 1);
    }
    let statuses: Vec<u8> = h.take(p).shop.iter().map(status_of).collect();
    assert_eq!(statuses.len(), 16, "8 answered, 8 busy, the rest dropped");
    assert!(statuses[..8].iter().all(|s| *s == status::UNKNOWN_ITEM));
    assert!(statuses[8..].iter().all(|s| *s == status::BUSY));
    // a flood of buys of a real item spends no more than the limit allows
    h.tick(100);
    for _ in 0..30 {
        h.buy(p, 1, 1);
    }
    assert_eq!(
        h.money(p),
        100,
        "only 3 fit the hull; the rest were refused"
    );
    // the next window is open again
    h.tick(100);
    h.take(p);
    h.sell(p, 1, 1);
    assert_eq!(status_of(&h.take(p).shop[0]), status::OK);
}

#[test]
fn server_messages_and_garbage_from_a_client_are_dropped() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    h.take(p);
    h.data(
        p,
        &ShopMessage::Inventory(Inventory {
            money: u32::MAX,
            ship: 0,
            exp: Some(0),
            items: vec![Stack {
                item_id: 1,
                count: 3,
            }],
        }),
    );
    for raw in [&[0x02u8, 1, 0, 0, 0, 1, 0][..], &[0x02, 1], &[0x7F], &[]] {
        let f = Frame::data(0, raw.to_vec());
        h.send(p, &f.encode(Via::DATAGRAM).expect("encode"));
    }
    let got = h.take(p);
    assert!(got.shop.is_empty(), "no answer: {got:?}");
    assert_eq!(h.money(p), 1000);
    assert!(items::hull(&h.zone, p, 0).is_empty());
}

#[test]
fn chat_commands_give_the_same_answers_as_the_pack() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let classic = h.join("classic-pilot", false, None);
    let packed = h.join("packed-pilot", true, None);
    h.ship(classic, 1);
    h.ship(packed, 1);
    h.take(classic);
    h.take(packed);

    h.command(classic, "?buy test plating");
    h.buy(packed, 2, 1);
    let chat = h.take(classic).chat;
    let ShopMessage::Result(r) = h.take(packed).shop[0].clone() else {
        panic!("RESULT")
    };
    assert_eq!(r.status, status::NO_MONEY);
    assert_eq!(chat, vec![r.message.clone()]);

    h.command(classic, "?buy cell 2");
    let got = h.take(classic);
    assert_eq!(
        got.chat,
        vec!["Bought 2 x Test Cell for 600. You have 400.".to_string()]
    );
    assert_eq!(
        got.settings
            .last()
            .map(|s| setting(s, "Javelin", "InitialEnergy")),
        Some(1300)
    );
    assert!(got.shop.is_empty(), "no DATA without the pack");

    h.command(classic, "?money");
    assert_eq!(h.take(classic).chat, vec!["You have 400.".to_string()]);
    h.command(classic, "?buy no such thing");
    assert_eq!(
        h.take(classic).chat,
        vec!["There is no such item (or more than one matches).".to_string()]
    );
    h.command(classic, "?sell 1 5");
    assert_eq!(
        h.take(classic).chat,
        vec!["Your hull holds 2 x Test Cell.".to_string()]
    );
    h.command(classic, "?shipitems");
    let lines = h.take(classic).chat;
    assert_eq!(lines[0], "Your Javelin carries:");
    assert!(lines[1].contains("Test Cell x 2"), "{lines:?}");
    h.command(classic, "?shop");
    let lines = h.take(classic).chat;
    assert!(lines.iter().any(|l| l == "Hull:"), "{lines:?}");
    assert!(
        lines.iter().any(|l| l.contains("Test Plating")),
        "{lines:?}"
    );
    h.command(classic, "?iteminfo beacon");
    let lines = h.take(classic).chat;
    assert_eq!(lines[0], "Test Beacon (item 3)");
    assert!(lines[1].contains("for Warbird, Javelin"), "{lines:?}");

    // a pack holder who buys by command sees the inventory change too
    h.command(packed, "?buy 1");
    let got = h.take(packed);
    assert_eq!(got.chat.len(), 1);
    assert!(matches!(got.shop.as_slice(), [ShopMessage::Inventory(_)]));
}

#[test]
fn spectators_and_arenas_without_the_shop_are_refused() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    h.ship(p, 8);
    h.take(p);
    h.buy(p, 1, 1);
    let got = h.take(p);
    assert_eq!(status_of(&got.shop[0]), status::WRONG_SHIP);
    let q = h.join("beta-pilot", true, Some("noshop"));
    h.take(q);
    h.buy(q, 1, 1);
    h.command(q, "?buy 1");
    let got = h.take(q);
    assert!(got.shop.is_empty(), "no shop in this arena");
    assert!(got.chat.iter().all(|l| !l.contains("Bought")), "{got:?}");
    assert_eq!(h.money(q), 1000);
}

#[test]
fn the_default_zone_sample_catalogue_loads_whole() {
    let zone = ServerBuilder::default_zone().build_zone().expect("zone");
    assert!(zone.modules.is_loaded("items"));
    let (cat, warnings) = items::catalog_from_config(zone.cfg.global());
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(cat.items.len(), 14);
    assert_eq!(cat.categories.len(), 5);
    let usable: Vec<u16> = cat
        .items
        .iter()
        .filter(|i| i.usable)
        .map(|i| i.item_id)
        .collect();
    assert_eq!(usable, vec![13, 14], "the sample repair and blink items");
    assert!(cat.check().is_ok());
    // Every sample item has the key the shop pack keeps its picture under.
    let keys: Vec<(u16, &str)> = cat
        .items
        .iter()
        .map(|i| (i.item_id, i.key.as_deref().expect("a key")))
        .collect();
    assert_eq!(
        keys,
        vec![
            (1, "cell"),
            (2, "charger"),
            (3, "reactor"),
            (4, "nozzle"),
            (5, "frame"),
            (6, "gyro"),
            (7, "barrel"),
            (8, "payload"),
            (9, "repel"),
            (10, "rocket"),
            (11, "decoy"),
            (12, "wall-kit"),
            (13, "patch-kit"),
            (14, "jump-coil"),
        ]
    );
    assert!(
        ShopMessage::Catalog(cat).encode().expect("encodes").len() > 480,
        "bigger than a datagram frame: it goes in a sized transfer"
    );
}

/// A catalogue of three items whose `[ItemN] Key` lines are `keys`.
fn keyed_catalogue(keys: [&str; 3]) -> (shop::Catalog, Vec<String>) {
    let mut text = String::from("[Items]\nCategory1 = Hull\n");
    for (n, k) in keys.iter().enumerate() {
        text += &format!(
            "[Item{}]\nName = Item {n}\nCategory = 1\nBuy = 1\nShips = all\nMax = 1\n",
            n + 1
        );
        if !k.is_empty() {
            text += &format!("Key = {k}\n");
        }
    }
    items::catalog_from_config(&ConfigFile::from_text(&text))
}

#[test]
fn keys_of_allowed_characters_are_sent() {
    let max = "a".repeat(32);
    let (cat, warnings) = keyed_catalogue(["0-9_a-z", &max, ""]);
    assert!(warnings.is_empty(), "{warnings:?}");
    let keys: Vec<Option<&str>> = cat.items.iter().map(|i| i.key.as_deref()).collect();
    assert_eq!(keys, vec![Some("0-9_a-z"), Some(max.as_str()), None]);
    let bytes = ShopMessage::Catalog(cat.clone()).encode().expect("encodes");
    assert_eq!(ShopMessage::decode(&bytes), Ok(ShopMessage::Catalog(cat)));
}

#[test]
fn bad_and_repeated_keys_are_left_out_with_a_warning() {
    for bad in ["Cell", "cell kit", "cell.kit", "kit!", &"a".repeat(33)] {
        let (cat, warnings) = keyed_catalogue(["cell", bad, "frame"]);
        assert_eq!(cat.item(1).expect("item 1").key.as_deref(), Some("cell"));
        assert_eq!(cat.item(2).expect("item 2").key, None, "{bad:?} refused");
        assert_eq!(cat.item(3).expect("item 3").key.as_deref(), Some("frame"));
        assert_eq!(
            warnings,
            vec![format!("[Item2] Key = {bad}: 1-32 of a-z, 0-9, _ and -")]
        );
        assert!(ShopMessage::Catalog(cat).encode().is_ok());
    }
    // A key two items share names neither of them, and one warning names both.
    let (cat, warnings) = keyed_catalogue(["cell", "cell", "frame"]);
    let keys: Vec<Option<&str>> = cat.items.iter().map(|i| i.key.as_deref()).collect();
    assert_eq!(keys, vec![None, None, Some("frame")]);
    assert_eq!(
        warnings,
        vec!["Key = cell: used by [Item1], [Item2]; left off all of them"]
    );
    assert!(ShopMessage::Catalog(cat).encode().is_ok());
    // A key three items share is named for all three, and left off all three.
    let (cat, warnings) = keyed_catalogue(["cell", "cell", "cell"]);
    let keys: Vec<Option<&str>> = cat.items.iter().map(|i| i.key.as_deref()).collect();
    assert_eq!(keys, vec![None, None, None]);
    assert_eq!(
        warnings,
        vec!["Key = cell: used by [Item1], [Item2], [Item3]; left off all of them"]
    );
    assert!(ShopMessage::Catalog(cat).encode().is_ok());
}

#[test]
fn keys_change_the_catalog_id() {
    let (a, _) = keyed_catalogue(["cell", "", ""]);
    let (b, _) = keyed_catalogue(["cells", "", ""]);
    let (c, _) = keyed_catalogue(["", "", ""]);
    assert_ne!(a.catalog_id, b.catalog_id);
    assert_ne!(a.catalog_id, c.catalog_id);
}

#[test]
fn an_older_pack_reads_the_same_catalogue() {
    // A shop 0.2 pack stops after the items and ignores what follows, so the
    // keyed CATALOG must begin with exactly the bytes of the unkeyed one.
    let (cat, _) = keyed_catalogue(["cell", "", "frame"]);
    let keyed = ShopMessage::Catalog(cat.clone()).encode().expect("encodes");
    let mut plain = cat;
    for i in &mut plain.items {
        i.key = None;
    }
    let plain = ShopMessage::Catalog(plain).encode().expect("encodes");
    assert!(
        keyed.len() > plain.len(),
        "the keys block follows the items"
    );
    assert_eq!(&keyed[..plain.len()], &plain[..]);
    // The keys block is one str8 per item: "cell", "", "frame".
    assert_eq!(&keyed[plain.len()..], b"\x04cell\x00\x05frame");
}

/// Runs SQL on the zone's persist database (to make saves fail and recover).
fn sql(h: &H, stmt: &str) {
    oss_server::modules::persist::with_db(&h.zone, |db| db.execute_batch(stmt))
        .expect("persist loaded")
        .expect("statement");
}

#[test]
fn a_failed_save_is_refused_and_a_retry_is_judged_again() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    h.take(p);
    // Saves fail while the ledger table is away.
    sql(&h, "ALTER TABLE items_ledger RENAME TO items_ledger_away");
    let buy = ShopMessage::Buy {
        req: 5,
        item_id: 1,
        count: 1,
    };
    h.data(p, &buy);
    let got = h.take(p);
    assert_eq!(got.shop.len(), 1);
    assert_eq!(status_of(&got.shop[0]), status::REFUSED);
    assert!(got.settings.is_empty());
    assert_eq!(h.money(p), 1000, "nothing changed");
    assert!(items::hull(&h.zone, p, 0).is_empty());
    // The same request, retried once the database works, is applied: the
    // refusal was not cached as its answer.
    sql(&h, "ALTER TABLE items_ledger_away RENAME TO items_ledger");
    h.data(p, &buy);
    let got = h.take(p);
    assert_eq!(status_of(&got.shop[0]), status::OK);
    assert_eq!(h.money(p), 700);
    // and now it is cached: a further replay is answered, not applied
    h.data(p, &buy);
    assert_eq!(status_of(&h.take(p).shop[0]), status::OK);
    assert_eq!(h.money(p), 700);
}

#[test]
fn no_start_money_without_its_ledger_row() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    sql(&h, "ALTER TABLE items_ledger RENAME TO items_ledger_away");
    let p = h.join("alpha-pilot", false, None);
    assert_eq!(
        items::money(&h.zone, p),
        None,
        "no wallet when it can't be stored"
    );
    h.command(p, "?money");
    assert_eq!(
        h.take(p).chat,
        vec!["The shop is not available to you right now.".to_string()]
    );
    sql(&h, "ALTER TABLE items_ledger_away RENAME TO items_ledger");
    assert!(items::ledger(&h.zone, "alpha-pilot", 10).is_empty());
    // The next player, with the database working, gets money and its row.
    let q = h.join("beta-pilot", false, None);
    assert_eq!(h.money(q), 1000);
    let led = items::ledger(&h.zone, "beta-pilot", 10);
    assert_eq!(led.len(), 1);
    assert_eq!(
        (led[0].delta, led[0].balance, led[0].reason.as_str()),
        (1000, 1000, "start")
    );
}

#[test]
fn items_taken_out_of_the_catalogue_are_reported() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    h.buy(p, 1, 1);
    let (mut cat, _) = items::catalog_from_config(h.zone.cfg.global());
    assert!(items::withdrawn_items(&h.zone, &cat).is_empty());
    cat.items.retain(|i| i.item_id != 1);
    assert_eq!(items::withdrawn_items(&h.zone, &cat), vec![(1, 1)]);
}

// ---- shop 0.2.0: exp in INVENTORY, and REWARD -------------------------------

impl H {
    fn set_freq(&mut self, p: PlayerId, freq: u16) {
        self.zone.players.get_mut(p).expect("player").freq = freq;
    }

    fn arena_of(&self, p: PlayerId) -> oss_server::arena::ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("in an arena")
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
}

impl H {
    /// A public command with raw (Latin-1) text bytes.
    fn command_bytes(&mut self, p: PlayerId, text: &[u8]) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
    }
}

fn reward(money_delta: i32, exp_delta: i32, reason: u8, text: &str) -> ShopMessage {
    ShopMessage::Reward(Reward {
        money_delta,
        exp_delta,
        reason,
        text: text.into(),
    })
}

fn inv(money: u32, exp: u32) -> ShopMessage {
    ShopMessage::Inventory(Inventory {
        money,
        ship: 0,
        items: vec![],
        exp: Some(exp),
    })
}

/// Two pack holders on different teams and a classic client, in the
/// rewards arena, with nothing sent to them yet.
fn reward_arena(h: &mut H) -> (PlayerId, PlayerId, PlayerId) {
    let a = h.join("alpha-pilot", true, Some("rewards"));
    let b = h.join("beta-pilot", true, Some("rewards"));
    let c = h.join("gamma-pilot", false, Some("rewards"));
    h.set_freq(a, 0);
    h.set_freq(b, 1);
    h.set_freq(c, 0);
    for p in [a, b, c] {
        h.take(p);
    }
    (a, b, c)
}

#[test]
fn every_inventory_carries_exp() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    items::change_wallet(&mut h.zone, p, 0, 9, "test exp");
    h.ship(p, 1);
    let r = h.buy(p, 1, 1);
    h.tick(1);
    let s = h.sell(p, 1, 1);
    h.tick(1);
    let got = h.take(p);
    let invs: Vec<&Inventory> = got
        .shop
        .iter()
        .filter_map(|m| match m {
            ShopMessage::Inventory(i) => Some(i),
            _ => None,
        })
        .collect();
    // Entering, the first ship, the exp change, the ship change, buy, sell.
    assert!(invs.len() >= 6, "{got:?}");
    assert_eq!(invs[0].exp, Some(0), "on entering");
    assert!(invs[2..].iter().all(|i| i.exp == Some(9)), "{invs:?}");
    assert!(
        !got.shop.iter().any(|m| matches!(m, ShopMessage::Reward(_))),
        "buy and sell never send REWARD: {r} {s}"
    );
}

#[test]
fn a_kill_sends_reward_then_inventory_to_the_killer_only() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let (a, b, c) = reward_arena(&mut h);
    h.kill(a, b);
    assert_eq!(
        h.take(a).shop,
        vec![reward(25, 3, reason::KILL, "beta-pilot"), inv(1025, 3)]
    );
    assert!(h.take(b).shop.is_empty(), "the victim is not paid");
    // A classic client is paid as before, and sent no shop message.
    h.kill(c, b);
    assert_eq!(items::money(&h.zone, c), Some(1025));
    assert!(h.take(c).shop.is_empty());
}

#[test]
fn objectives_send_objective_rewards() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let (a, b, c) = reward_arena(&mut h);
    let arena = h.arena_of(a);
    h.zone.fire(&FlagGain {
        arena,
        player: a,
        fid: 0,
        how: GainHow::Pickup,
    });
    h.tick(1);
    assert_eq!(
        h.take(a).shop,
        vec![reward(7, 0, reason::OBJECTIVE, "flag pickup"), inv(1007, 0)]
    );
    h.zone.fire(&FlagReset {
        arena,
        freq: 1,
        points: 1000,
    });
    h.tick(1);
    assert_eq!(
        h.take(b).shop,
        vec![
            reward(400, 40, reason::OBJECTIVE, "flag win"),
            inv(1400, 40)
        ]
    );
    assert!(h.take(a).shop.is_empty(), "the losing team");
    h.zone.fire(&Goal {
        arena,
        player: c,
        ball: 0,
        x: 10,
        y: 10,
    });
    h.tick(1);
    assert!(h.take(c).shop.is_empty(), "a classic scorer");
    assert_eq!(
        h.take(a).shop,
        vec![reward(15, 0, reason::OBJECTIVE, "team goal"), inv(1022, 0)]
    );
}

#[test]
fn time_online_sends_play_time_rewards() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let (a, _, _) = reward_arena(&mut h);
    h.tick(700);
    let got = h.take(a).shop;
    let first = got
        .iter()
        .position(|m| matches!(m, ShopMessage::Reward(_)))
        .expect("a play-time reward");
    assert_eq!(got[first], reward(5, 1, reason::PLAY_TIME, ""));
    assert!(matches!(&got[first + 1], ShopMessage::Inventory(i) if i.exp.is_some()));
}

#[test]
fn staff_changes_send_clamped_staff_rewards_and_nothing_for_no_change() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let (a, b, _) = reward_arena(&mut h);
    h.command(a, "?give beta-pilot:250 event prize");
    assert_eq!(
        h.take(b).shop,
        vec![reward(250, 0, reason::STAFF, "event prize"), inv(1250, 0)]
    );
    // Taking more than they have takes what there is: the notice says so.
    h.command(a, "?give beta-pilot:-5000");
    assert_eq!(
        h.take(b).shop,
        vec![reward(-1250, 0, reason::STAFF, ""), inv(0, 0)]
    );
    // A fine to an empty wallet changes nothing and sends nothing.
    h.command(a, "?give beta-pilot:-10");
    assert!(h.take(b).shop.is_empty());
    h.command(a, "?giveexp beta-pilot:-4");
    assert!(h.take(b).shop.is_empty());
    h.command(a, "?giveexp beta-pilot:12");
    h.command(a, "?setmoney beta-pilot:70");
    assert_eq!(
        h.take(b).shop,
        vec![
            reward(0, 12, reason::STAFF, ""),
            inv(0, 12),
            reward(70, 0, reason::STAFF, ""),
            inv(70, 12),
        ]
    );
    let long = "x".repeat(100);
    h.command(a, &format!("?give beta-pilot:1 {long}"));
    let got = h.take(b).shop;
    assert!(
        matches!(&got[0], ShopMessage::Reward(r) if r.text.len() == 64),
        "{got:?}"
    );
}

#[test]
fn reward_text_drops_controls_and_is_cut_on_a_character() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let (a, b, _) = reward_arena(&mut h);
    // "x" then 40 Latin-1 e-acutes (2 bytes each in UTF-8): 81 bytes, cut to
    // 63 so no character is split.
    let mut cmd = b"?give beta-pilot:1 x".to_vec();
    cmd.extend([0xE9; 40]);
    h.command_bytes(a, &cmd);
    let text = match &h.take(b).shop[0] {
        ShopMessage::Reward(r) => r.text.clone(),
        m => panic!("{m:?}"),
    };
    assert_eq!(text.len(), 63);
    assert_eq!(text, format!("x{}", "\u{e9}".repeat(31)));
    // C1 controls (Latin-1 0x80-0x9F) are taken out; chat itself already
    // turns C0 ones into '_'.
    h.command_bytes(a, b"?give beta-pilot:1 a\x85b\x9bc\x07d");
    assert_eq!(h.take(b).shop[0], reward(1, 0, reason::STAFF, "abc_d"));
}

#[test]
fn a_player_listed_twice_gets_one_summed_reward() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let (a, _, _) = reward_arena(&mut h);
    let n = items::Notice::new(reason::OTHER, "test");
    let out = items::reward_wallets(&mut h.zone, &[(a, 10, 1), (a, 5, 2)], "test", &n);
    assert_eq!(out[0].map(|x| (x.money, x.money_delta)), Some((1010, 10)));
    assert_eq!(out[1].map(|x| (x.money, x.money_delta)), Some((1015, 5)));
    h.tick(1);
    assert_eq!(
        h.take(a).shop,
        vec![reward(15, 3, reason::OTHER, "test"), inv(1015, 3)]
    );
}

#[test]
fn reward_deltas_beyond_i32_saturate() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let (a, _, _) = reward_arena(&mut h);
    let n = items::Notice::new(reason::OTHER, "");
    let max = i64::from(u32::MAX);
    items::reward_wallets(&mut h.zone, &[(a, max, max)], "test", &n);
    h.tick(1);
    assert_eq!(
        h.take(a).shop,
        vec![
            reward(i32::MAX, i32::MAX, reason::OTHER, ""),
            inv(u32::MAX, u32::MAX)
        ]
    );
    let out = items::reward_wallets(&mut h.zone, &[(a, -max, 0)], "test", &n);
    assert_eq!(out[0].map(|x| x.money_delta), Some(-max));
    h.tick(1);
    assert_eq!(
        h.take(a).shop,
        vec![reward(i32::MIN, 0, reason::OTHER, ""), inv(0, u32::MAX)]
    );
}

#[test]
fn an_arena_with_the_shop_off_keeps_the_ledger_but_answers_no_shop_request() {
    use oss_server::lua::ledger::{Change, Commit, Store};
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, Some("ledger"));
    // entering: INVENTORY, but no CATALOG
    let got = h.take(p);
    assert!(!got.shop.is_empty(), "INVENTORY on entering");
    assert!(
        got.shop
            .iter()
            .all(|m| matches!(m, ShopMessage::Inventory(_))),
        "{:?}",
        got.shop
    );
    // no native answer to a shop request
    h.data(p, &ShopMessage::CatalogReq);
    h.buy(p, 1, 1);
    h.sell(p, 1, 1);
    h.data(
        p,
        &ShopMessage::Use {
            req: 99,
            item_id: 1,
        },
    );
    for c in [
        "?buy 1",
        "?sell 1",
        "?use 1",
        "?shop",
        "?iteminfo 1",
        "?shipitems",
    ] {
        h.command(p, c);
    }
    let got = h.take(p);
    assert!(got.shop.is_empty(), "{:?}", got.shop);
    assert!(
        got.chat
            .iter()
            .all(|l| !l.contains("Bought") && !l.contains("Test Cell")),
        "{:?}",
        got.chat
    );
    assert_eq!(h.money(p), 1000);
    // ?money and the ledger still work
    h.command(p, "?money");
    assert_eq!(h.take(p).chat, vec!["You have 1000.".to_string()]);
    assert_eq!(
        items::add_money(&mut h.zone, p, 50, "test grant"),
        Some(1050)
    );
    h.tick(1);
    let got = h.take(p).shop;
    assert!(
        matches!(
            got.as_slice(),
            [ShopMessage::Inventory(Inventory { money: 1050, .. })]
        ),
        "{got:?}"
    );
    // a change through the ledger's Store, as a Lua module makes it: the
    // item's effects reach the owner's settings
    let change = Change::Item {
        key: "test-cell".into(),
        ship: 0,
        delta: 1,
        count: 1,
    };
    let accounts = items::accounts(&h.zone).expect("ledger");
    {
        let mut a = accounts.borrow_mut();
        let t = a.now(0);
        a.commit_all(&[Commit {
            pid: p.0,
            module: "shop".into(),
            reason: "buy".into(),
            at: t,
            change: change.clone(),
        }])
        .expect("stored");
    }
    items::ledger_notify(&mut h.zone, p, &change, None);
    h.tick(1);
    let got = h.take(p);
    assert!(matches!(got.shop.as_slice(), [ShopMessage::Inventory(_)]));
    assert_eq!(
        got.settings
            .last()
            .map(|s| setting(s, "Warbird", "InitialEnergy")),
        Some(1200)
    );
}

#[test]
fn an_arena_with_the_shop_on_still_lists_its_commands() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", false, None);
    h.take(p);
    h.command(p, "?shop");
    assert!(h.take(p).chat.iter().any(|l| l == "Hull:"));
}

fn rewrite(dir: &TempDir, path: &str, data: &str) {
    // the timestamp must move even on coarse file systems
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(dir.0.join(path), data).expect("write");
}

#[test]
fn a_reload_turns_the_native_shop_off_and_on_again() {
    use oss_server::modules::arenaman;
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", false, None);
    h.take(p);
    h.command(p, "?buy cell");
    assert!(h.take(p).chat.iter().any(|l| l.contains("Bought")));
    assert_eq!(h.money(p), 700);

    // 1 -> 0: no native trade, by command or by the pack
    rewrite(
        &dir,
        "arenas/(default)/arena.conf",
        &format!("{ARENA}[Items]\nShop = 0\n"),
    );
    assert!(arenaman::reload_config(&mut h.zone) > 0);
    h.tick(1);
    h.take(p);
    for c in [
        "?buy cell",
        "?sell cell",
        "?use cell",
        "?shop",
        "?iteminfo cell",
        "?shipitems",
    ] {
        h.command(p, c);
    }
    let got = h.take(p);
    assert!(
        got.chat
            .iter()
            .all(|l| !l.contains("Bought") && !l.contains("Sold") && !l.contains("Test Cell")),
        "{:?}",
        got.chat
    );
    assert_eq!(h.money(p), 700);
    assert_eq!(items::hull(&h.zone, p, 0).len(), 1);
    h.command(p, "?money");
    assert_eq!(h.take(p).chat, vec!["You have 700.".to_string()]);

    // 0 -> 1: the shop answers again
    rewrite(&dir, "arenas/(default)/arena.conf", ARENA);
    assert!(arenaman::reload_config(&mut h.zone) > 0);
    h.tick(1);
    h.take(p);
    h.command(p, "?sell cell");
    assert!(
        h.take(p).chat.iter().any(|l| l.contains("Sold")),
        "selling again"
    );
    assert_eq!(h.money(p), 850);
}

#[test]
fn a_ship_change_sends_no_cooldowns_where_the_shop_is_off() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, Some("ledger"));
    h.take(p);
    h.ship(p, 1);
    let got = h.take(p);
    assert!(
        got.shop
            .iter()
            .all(|m| matches!(m, ShopMessage::Inventory(_))),
        "{:?}",
        got.shop
    );
}
