//! The `shop` example module (`examples/lua/shop`) in a zone: the shop pack's
//! shop run on the ledger in an arena with `Items:Shop = 0`. A pack holder
//! is sent the catalogue, buys and sells with `BUY` and `SELL` (each one
//! ledger transaction, answered with `RESULT` then one `INVENTORY`), and is
//! refused in the shop page's order; the hourly limits refuse a trade whole;
//! players without the pack use `?shop`, `?buy` and `?sell`; bots are
//! refused. Every name and price in the zone is invented for the test.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::shop::{Action, Catalog, ShopMessage, status};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::{items, persist};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

static ARCHIVE: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
    oss_server::modules::pack_archive::build_archive(
        "example.shop",
        "1.0.0",
        "",
        &[("assets/readme.txt", b"test shop pack")],
    )
});

const MAP: &[u8] = include_bytes!("../../../zone/arenas/escort/escort.lvl");
/// A region of the map above, used as the store.
const STORE: &str = "AttackStart";

// The zone's catalogue numbers the items in another order than the module's
// list: frame is 1, cell is 2.
const GLOBAL: &str = "\
[Chat]
MessageReliable = 1
[Packs]
Optional = example.shop 1.0.0
[Items]
StartMoney = 1000
Category1 = Hull
[Item1]
Name = Frame
Key = frame
Category = 1
Buy = 1
Ships = all
Max = 1
[Item2]
Name = Cell
Key = cell
Category = 1
Buy = 1
Ships = all
Max = 3
";

fn arena(extra: &str) -> String {
    format!(
        "\
[General]
Map = escort.lvl
[Modules]
AttachModules = items
[Items]
Shop = 0
[Lua]
Modules = shop:example.shop
[Ledger.shop]
Items = cell frame
SpendPerPlayerHour = 1000
ItemsPerPlayerHour = 10
EarnPerPlayerHour = 1000
[shop]
StoreRegion = {STORE}
Categories = Hull, Spare
{extra}"
    )
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn example() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/lua/shop")
}

fn temp_zone(arena_conf: &str) -> TempDir {
    temp_zone_with(arena_conf, None)
}

/// A zone running the example, with `catalog` in place of its
/// `scripts/catalog.lua` if given.
fn temp_zone_with(arena_conf: &str, catalog: Option<&str>) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-lua-shop-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("conf/global.conf".into(), GLOBAL.into()),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_shop = 1\ncmd_buy = 1\ncmd_sell = 1\ncmd_money = 1\n".to_vec(),
        ),
        ("conf/staff.conf".into(), Vec::new()),
        ("arenas/(default)/arena.conf".into(), arena_conf.into()),
        ("maps/escort.lvl".into(), MAP.to_vec()),
        ("packs/example.shop-1.0.0.zip".into(), ARCHIVE.clone()),
    ];
    for f in [
        "main.lua",
        "module.toml",
        "scripts/bytes.lua",
        "scripts/catalog.lua",
    ] {
        let data = match (f, catalog) {
            ("scripts/catalog.lua", Some(c)) => c.as_bytes().to_vec(),
            _ => std::fs::read(example().join(f)).expect("example file"),
        };
        files.push((format!("lua/shop/{f}"), data));
    }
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

/// A pixel inside the store region and one outside it.
fn store_points() -> ((u16, u16), (u16, u16)) {
    let level = oss_formats::Level::parse(MAP).expect("map");
    let tiles = level
        .metadata
        .expect("eLVL")
        .regions()
        .find(|r| r.name() == Some(STORE))
        .expect("region")
        .tiles()
        .expect("tiles");
    let (x, y) = tiles.iter().next().expect("a tile");
    let inside = (x as u16 * 16 + 8, y as u16 * 16 + 8);
    let (ox, oy) = (0..1024u32)
        .flat_map(|y| (0..1024u32).map(move |x| (x, y)))
        .find(|&(x, y)| !tiles.contains(x, y))
        .expect("a tile outside");
    (inside, (ox as u16 * 16 + 8, oy as u16 * 16 + 8))
}

/// What a player was sent: chat lines and shop messages, in order.
#[derive(Debug, PartialEq)]
enum Got {
    Chat(String),
    Shop(ShopMessage),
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
        modules.extend(["extension", "items", "lua"]);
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

    /// Logs in (holding the shop pack if `packed`) and enters the arena as
    /// a spectator; what the player was sent on entering.
    fn enter(&mut self, name: &str, packed: bool) -> (PlayerId, Vec<Got>) {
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
                    id: "example.shop".into(),
                    version: [1, 0, 0],
                    sha256: sha256(&ARCHIVE[..]),
                }],
            }));
            self.send(p, &caps.encode(Via::DATAGRAM).expect("encode"));
            self.tick(2);
        }
        self.take(p);
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        let got = self.take(p);
        (p, got)
    }

    /// Enters, takes ship `ship` (0 Warbird) and flies into the store.
    fn join(&mut self, name: &str, packed: bool, ship: u8) -> PlayerId {
        let (p, _) = self.enter(name, packed);
        self.ship(p, ship);
        self.at(p, store_points().0);
        self.take(p);
        p
    }

    fn ship(&mut self, p: PlayerId, ship: u8) {
        self.send(p, &[c2s::kind::SET_SHIP, ship]);
        self.tick(2);
    }

    /// `p` reports its position at world pixel `x`, `y`.
    fn at(&mut self, p: PlayerId, (x, y): (u16, u16)) {
        let pos = oss_proto::position::C2SPosition {
            time: self.t as u32 + 1,
            x: x as i16,
            y: y as i16,
            ..Default::default()
        };
        let mut buf = Vec::new();
        pos.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    /// Sends a shop message as `DATA` on the pack; what came back.
    fn shop(&mut self, p: PlayerId, m: &ShopMessage) -> Vec<Got> {
        let frame = Frame::data(0, m.encode().expect("encode"));
        self.send(p, &frame.encode(Via::DATAGRAM).expect("frame"));
        self.tick(2);
        self.take(p)
    }

    fn next_req(&mut self) -> u16 {
        self.req += 1;
        self.req
    }

    fn buy(&mut self, p: PlayerId, item_id: u16, count: u16) -> Vec<Got> {
        let req = self.next_req();
        self.shop(
            p,
            &ShopMessage::Buy {
                req,
                item_id,
                count,
            },
        )
    }

    fn sell(&mut self, p: PlayerId, item_id: u16, count: u16) -> Vec<Got> {
        let req = self.next_req();
        self.shop(
            p,
            &ShopMessage::Sell {
                req,
                item_id,
                count,
            },
        )
    }

    /// `p` types `text`; the chat lines it was answered with.
    fn command(&mut self, p: PlayerId, text: &str) -> Vec<String> {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: -1,
            // the classic single-byte charset, as a client sends it
            text: text
                .chars()
                .map(|c| u8::try_from(c).expect("Latin-1"))
                .collect(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(2);
        self.take(p)
            .into_iter()
            .filter_map(|g| match g {
                Got::Chat(t) => Some(t),
                Got::Shop(_) => None,
            })
            .collect()
    }

    fn take(&mut self, p: PlayerId) -> Vec<Got> {
        let mut out = Vec::new();
        for (d, _) in self.lo.take(p) {
            if d.first() == Some(&ext::TYPE) {
                let frame =
                    Frame::decode(&d, Via::DATAGRAM).or_else(|_| Frame::decode(&d, Via::Sized));
                if let Ok(f) = frame
                    && let Message::Data(payload) = f.message
                    && let Ok(m) = ShopMessage::decode(&payload)
                {
                    out.push(Got::Shop(m));
                }
            } else if d.first() == Some(&s2c::kind::CHAT) {
                let c = S2CChat::decode(&d).expect("chat").0;
                // the classic single-byte charset: é is one byte, 0xE9
                out.push(Got::Chat(c.text.iter().map(|&b| char::from(b)).collect()));
            }
        }
        out
    }

    /// Leaves the arena and enters it again.
    fn reenter(&mut self, p: PlayerId) {
        let mut buf = Vec::new();
        c2s::LeaveArena {}.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(10);
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        self.take(p);
    }

    /// The shop module's state in `p`'s arena.
    fn state(&self, p: PlayerId) -> oss_server::lua::host::ModuleState {
        let arena = self
            .zone
            .players
            .get(p)
            .and_then(|q| q.arena)
            .expect("in an arena");
        oss_server::lua::host::module_state(&self.zone, arena, "shop").expect("the module")
    }

    fn money(&self, p: PlayerId) -> u32 {
        items::money(&self.zone, p).expect("wallet")
    }

    fn held(&self, p: PlayerId, ship: u8) -> u16 {
        items::hull(&self.zone, p, ship)
            .iter()
            .find(|s| s.item_id == CELL)
            .map_or(0, |s| s.count)
    }

    fn sql<T: rusqlite::types::FromSql>(&self, q: &str) -> T {
        persist::with_db(&self.zone, |db| db.query_row(q, [], |r| r.get(0)))
            .expect("persist loaded")
            .expect("query")
    }
}

const FRAME: u16 = 1;
const CELL: u16 = 2;

/// The shop messages in what a player was sent.
fn shop_of(got: &[Got]) -> Vec<&ShopMessage> {
    got.iter()
        .filter_map(|g| match g {
            Got::Shop(m) => Some(m),
            Got::Chat(_) => None,
        })
        .collect()
}

/// The one `RESULT` in what a player was sent: its action, status and
/// message.
fn result_of(got: &[Got]) -> (Action, u8, String) {
    let r: Vec<_> = shop_of(got)
        .into_iter()
        .filter_map(|m| match m {
            ShopMessage::Result(r) => Some((r.action, r.status, r.message.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(r.len(), 1, "one RESULT: {got:?}");
    r.into_iter().next().expect("result")
}

fn catalog_of(got: &[Got]) -> Option<Catalog> {
    shop_of(got).into_iter().find_map(|m| match m {
        ShopMessage::Catalog(c) => Some(c.clone()),
        _ => None,
    })
}

#[test]
fn a_pack_holder_is_sent_the_catalogue_its_ids_matching_inventory() {
    let dir = temp_zone(&arena(""));
    let mut h = H::new(&dir);
    let (p, got) = h.enter("alpha-pilot", true);
    let c = catalog_of(&got).expect("CATALOG on entry");
    let names: Vec<_> = c.categories.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["Hull", "Spare"]);
    // the module's order, the zone's numbers and limits
    let items: Vec<_> = c
        .items
        .iter()
        .map(|i| {
            (
                i.item_id,
                i.name.as_str(),
                i.buy_price,
                i.sell_price,
                i.max_count,
                i.ships,
            )
        })
        .collect();
    assert_eq!(
        items,
        [
            (CELL, "Capacitor Bank", 300, 150, 3, 0xff),
            (FRAME, "Stripped Frame", 800, 0, 1, 0b10_0111),
        ]
    );
    assert_eq!(c.items[0].props[0].key, "energy");
    assert_eq!(c.items[0].props[0].delta, 150);
    assert_eq!(c.items[1].props[1].delta, -120);
    assert!(!c.items[0].usable);
    // the ledger's INVENTORY uses the same numbers
    h.ship(p, 0);
    h.at(p, store_points().0);
    h.take(p);
    let got = h.buy(p, CELL, 1);
    let inv = shop_of(&got)
        .into_iter()
        .find_map(|m| match m {
            ShopMessage::Inventory(i) => Some(i.clone()),
            _ => None,
        })
        .expect("INVENTORY");
    let ids: Vec<u16> = inv.items.iter().map(|s| s.item_id).collect();
    assert_eq!(ids, [CELL]);
    assert!(c.items.iter().any(|i| i.item_id == ids[0]));
    // a player without the pack is sent nothing on the pack
    let (_, got) = h.enter("bravo-pilot", false);
    assert!(catalog_of(&got).is_none());
}

#[test]
fn the_catalogue_is_sent_again_on_request_at_most_once_in_ten_seconds() {
    let dir = temp_zone(&arena(""));
    let mut h = H::new(&dir);
    let (p, _) = h.enter("alpha-pilot", true);
    assert!(catalog_of(&h.shop(p, &ShopMessage::CatalogReq)).is_some());
    assert!(catalog_of(&h.shop(p, &ShopMessage::CatalogReq)).is_none());
    h.tick(1000);
    h.take(p);
    assert!(catalog_of(&h.shop(p, &ShopMessage::CatalogReq)).is_some());
}

#[test]
fn a_buy_and_a_sell_are_each_one_transaction_answered_with_result_then_inventory() {
    let dir = temp_zone(&arena(""));
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, 0);

    let got = h.buy(p, CELL, 2);
    let kinds: Vec<&str> = shop_of(&got)
        .iter()
        .map(|m| match m {
            ShopMessage::Result(r) => {
                assert_eq!(
                    (r.action, r.status, r.item_id),
                    (Action::Buy, status::OK, CELL)
                );
                assert_eq!(r.message, "Bought 2 Capacitor Bank for 600.");
                "result"
            }
            ShopMessage::Inventory(i) => {
                assert_eq!(i.money, 400);
                "inventory"
            }
            ShopMessage::Reward(_) => "reward",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["result", "inventory"], "{got:?}");
    assert_eq!((h.money(p), h.held(p, 0)), (400, 2));

    let got = h.sell(p, CELL, 1);
    assert_eq!(result_of(&got).1, status::OK);
    let inv: Vec<_> = shop_of(&got)
        .into_iter()
        .filter(|m| matches!(m, ShopMessage::Inventory(_)))
        .collect();
    assert_eq!(inv.len(), 1, "{got:?}");
    assert_eq!((h.money(p), h.held(p, 0)), (550, 1));

    // two rows each, in steps' order, sharing a txn per trade
    let rows: String = h.sql(
        "SELECT group_concat(txn || ':' || reason || ':' || delta || ':' || item_delta, ' ') \
         FROM (SELECT * FROM items_ledger WHERE module = 'shop' ORDER BY id)",
    );
    let parts: Vec<&str> = rows.split(' ').collect();
    assert_eq!(parts.len(), 4, "{rows}");
    let txn = |s: &str| s.split(':').next().map(str::to_owned);
    assert_eq!(txn(parts[0]), txn(parts[1]));
    assert_eq!(txn(parts[2]), txn(parts[3]));
    assert_ne!(txn(parts[0]), txn(parts[2]));
    assert!(
        parts[0].ends_with(":buy:-600:0") && parts[1].ends_with(":buy:0:2"),
        "{rows}"
    );
    assert!(
        parts[2].ends_with(":sell:0:-1") && parts[3].ends_with(":sell:150:0"),
        "{rows}"
    );
}

#[test]
fn each_refusal_comes_in_the_pages_order() {
    let dir = temp_zone(&arena("Burst = 100\n"));
    let mut h = H::new(&dir);
    let (inside, outside) = store_points();
    let (p, _) = h.enter("alpha-pilot", true);
    // a spectator, outside the store, with nothing: each check stops at the
    // first that fails
    let st = |_: &mut H, got: Vec<Got>| {
        let r = result_of(&got);
        assert!(!r.2.is_empty(), "a refusal says why: {got:?}");
        r.1
    };
    let got = h.buy(p, 99, 1);
    assert_eq!(st(&mut h, got), status::UNKNOWN_ITEM);
    let got = h.sell(p, FRAME, 1);
    assert_eq!(st(&mut h, got), status::NOT_FOR_SALE);
    let got = h.buy(p, CELL, 9);
    assert_eq!(st(&mut h, got), status::WRONG_SHIP, "spectating");
    let got = h.sell(p, CELL, 9);
    assert_eq!(st(&mut h, got), status::WRONG_SHIP, "spectating");
    // a Leviathan can't own the frame
    h.ship(p, 3);
    h.at(p, outside);
    h.take(p);
    let got = h.buy(p, FRAME, 5);
    assert_eq!(st(&mut h, got), status::WRONG_SHIP);
    // outside the store
    let got = h.buy(p, CELL, 9);
    assert_eq!(st(&mut h, got), status::NOT_HERE);
    let got = h.sell(p, CELL, 9);
    assert_eq!(st(&mut h, got), status::NOT_HERE);
    // in the store: more than a hull holds comes before money
    h.at(p, inside);
    h.take(p);
    let got = h.buy(p, CELL, 9);
    assert_eq!(st(&mut h, got), status::MAX_COUNT);
    let got = h.sell(p, CELL, 1);
    assert_eq!(st(&mut h, got), status::NOT_OWNED);
    assert_eq!((h.money(p), h.held(p, 3)), (1000, 0));
}

#[test]
fn no_money_and_busy() {
    let dir = temp_zone(&arena("Burst = 3\nWindowSecs = 5\n"));
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, 0);
    // 1000 money, cells at 300: three would cost 900, the frame 800
    assert_eq!(result_of(&h.buy(p, FRAME, 1)).1, status::OK);
    assert_eq!(result_of(&h.buy(p, CELL, 1)).1, status::NO_MONEY);
    assert_eq!(result_of(&h.buy(p, 99, 1)).1, status::UNKNOWN_ITEM);
    // the fourth request in 5 seconds is busy, before any other check
    assert_eq!(result_of(&h.buy(p, 99, 1)).1, status::BUSY);
    assert_eq!(h.money(p), 200);
    h.tick(600);
    h.take(p);
    assert_eq!(result_of(&h.buy(p, 99, 1)).1, status::UNKNOWN_ITEM);
}

/// Over Burst, a player is told the shop is busy at most once a second;
/// USE counts; and leaving and coming back doesn't reset the count.
#[test]
fn busy_answers_are_limited_and_the_count_survives_reentry() {
    let dir = temp_zone(&arena("Burst = 2\nWindowSecs = 30\n"));
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, 0);
    let got = h.shop(
        p,
        &ShopMessage::Use {
            req: 1,
            item_id: CELL,
        },
    );
    assert_eq!(result_of(&got).1, status::NOT_USABLE);
    h.reenter(p);
    assert_eq!(result_of(&h.buy(p, 99, 1)).1, status::UNKNOWN_ITEM);
    // the third request in the window, after re-entering: busy
    assert_eq!(result_of(&h.buy(p, 99, 1)).1, status::BUSY);
    // more within the second get no answer at all
    for _ in 0..5 {
        let got = h.buy(p, 99, 1);
        assert!(shop_of(&got).is_empty(), "{got:?}");
        let got = h.shop(
            p,
            &ShopMessage::Use {
                req: 2,
                item_id: CELL,
            },
        );
        assert!(shop_of(&got).is_empty(), "{got:?}");
    }
    assert!(h.command(p, "?buy cell").is_empty());
    h.tick(100);
    h.take(p);
    assert_eq!(result_of(&h.buy(p, 99, 1)).1, status::BUSY);
}

#[test]
fn a_buy_over_the_hourly_limit_is_refused_whole() {
    let dir =
        temp_zone(&arena("").replace("SpendPerPlayerHour = 1000", "SpendPerPlayerHour = 700"));
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, 0);
    assert_eq!(result_of(&h.buy(p, CELL, 1)).1, status::OK);
    // 600 more would spend 900 this hour: neither the money nor the cells move
    let got = h.buy(p, CELL, 2);
    let (_, s, msg) = result_of(&got);
    assert_eq!(s, status::REFUSED);
    assert!(msg.contains("this hour"), "{msg}");
    assert!(
        shop_of(&got)
            .iter()
            .all(|m| !matches!(m, ShopMessage::Inventory(_))),
        "nothing changed: {got:?}"
    );
    assert_eq!((h.money(p), h.held(p, 0)), (700, 1));
    let rows: i64 = h.sql("SELECT COUNT(*) FROM items_ledger WHERE module = 'shop'");
    assert_eq!(rows, 2);
    // within the limit it still works
    assert_eq!(result_of(&h.buy(p, CELL, 1)).1, status::OK);
}

#[test]
fn use_is_not_usable() {
    let dir = temp_zone(&arena(""));
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, 0);
    let got = h.shop(
        p,
        &ShopMessage::Use {
            req: 7,
            item_id: CELL,
        },
    );
    assert_eq!(result_of(&got).0, Action::Use);
    assert_eq!(result_of(&got).1, status::NOT_USABLE);
    let got = h.shop(
        p,
        &ShopMessage::Use {
            req: 8,
            item_id: 99,
        },
    );
    assert_eq!(result_of(&got).1, status::UNKNOWN_ITEM);
}

#[test]
fn players_without_the_pack_trade_by_command() {
    let dir = temp_zone(&arena(""));
    let mut h = H::new(&dir);
    let p = h.join("bravo-pilot", false, 0);
    let list = h.command(p, "?shop");
    assert_eq!(list.len(), 2, "{list:?}");
    assert!(
        list[0].starts_with("Capacitor Bank (cell): buy 300, sell 150."),
        "{list:?}"
    );
    assert!(
        list[1].contains("not for sale") || list[1].contains("buy 800"),
        "{list:?}"
    );
    assert_eq!(
        h.command(p, "?buy capacitor 2"),
        ["Bought 2 Capacitor Bank for 600."]
    );
    assert_eq!(
        h.command(p, "?sell cell"),
        ["Sold 1 Capacitor Bank for 150."]
    );
    assert_eq!((h.money(p), h.held(p, 0)), (550, 1));
    let no = h.command(p, "?buy cell 3");
    assert_eq!(no.len(), 1);
    assert!(no[0].contains("at most 3"), "{no:?}");
    assert!(h.command(p, "?buy nothing")[0].contains("no item called"));
}

/// Chat answers fit server.message's 200 bytes, cut on a UTF-8 boundary,
/// however long the line typed or the description.
#[test]
fn long_lines_are_cut_to_fit_a_chat_message() {
    let long = "\u{e9}".repeat(127) + "x"; // 255 bytes
    let catalog = format!(
        "return {{ {{ key = 'cell', category = 1, name = 'Capacitor Bank', description = '{long}', \
         buy = 300, sell = 150, ships = 'all' }} }}"
    );
    let dir = temp_zone_with(&arena(""), Some(&catalog));
    let mut h = H::new(&dir);
    let p = h.join("bravo-pilot", false, 0);
    let fits = |lines: &[String]| {
        assert_eq!(lines.len(), 1, "one line: {lines:?}");
        // one byte a character on the wire; a cut inside a UTF-8 sequence
        // would arrive as a replacement character, sent as '?'
        let n = lines[0].chars().count();
        assert!(n <= 200, "{n} bytes");
        assert!(
            !lines[0].replace("?shop", "").contains('?'),
            "cut inside a character: {lines:?}"
        );
    };
    let shop = h.command(p, "?shop");
    fits(&shop);
    assert!(shop[0].starts_with("Capacitor Bank (cell): buy 300, sell 150. \u{e9}"));
    let typed = format!("?buy {}", "\u{e9}".repeat(150));
    let no = h.command(p, &typed);
    fits(&no);
    assert!(no[0].contains("no item called"), "{no:?}");
    // a long ASCII name, under the old 200-byte overflow
    let no = h.command(p, &format!("?sell {}", "z".repeat(200)));
    fits(&no);
    assert!(no[0].contains("no item called"), "{no:?}");
    assert!(h.state(p).running);
}

/// A catalogue entry the CATALOG can't carry as written stops the module
/// with an error naming the item and the problem.
#[test]
fn a_bad_catalogue_entry_stops_the_module() {
    let entry = |field: &str| {
        let mut e = std::collections::BTreeMap::from([
            ("key", "'cell'"),
            ("category", "1"),
            ("name", "'Capacitor Bank'"),
            ("buy", "300"),
            ("sell", "150"),
            ("ships", "'all'"),
        ]);
        let (k, v) = field.split_once('=').expect("k=v");
        e.insert(k, v);
        let body: Vec<String> = e.iter().map(|(k, v)| format!("{k} = {v}")).collect();
        format!("return {{ {{ {} }} }}", body.join(", "))
    };
    for (field, why) in [
        ("buy=-1", "buy price"),
        ("buy=1.5", "buy price"),
        ("sell=4294967296", "sell price"),
        ("ships={ 0 }", "ships"),
        ("ships={ 9 }", "ships"),
        ("ships={ 1, 1 }", "ships"),
        ("ships={ }", "ships"),
        ("name=''", "name"),
        ("name=string.rep('n', 33)", "name"),
        ("description=string.rep('d', 256)", "description"),
        ("props={ { 'energy', 2^31 } }", "prop"),
        ("props={ { 'two words', 1 } }", "prop key"),
    ] {
        let dir = temp_zone_with(&arena(""), Some(&entry(field)));
        let mut h = H::new(&dir);
        let p = h.join("alpha-pilot", false, 0);
        let st = h.state(p);
        assert!(!st.running, "{field} loads");
        let err = st.last_error.unwrap_or_default();
        assert!(
            err.contains("catalogue item 1 ('cell')") && err.contains(why),
            "{field}: {err}"
        );
    }
    // the same entry, valid, runs
    let dir = temp_zone_with(&arena(""), Some(&entry("buy=4294967295")));
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", false, 0);
    assert!(h.state(p).running, "{:?}", h.state(p).last_error);
}

#[test]
fn a_bot_is_refused() {
    let dir = temp_zone(&arena(""));
    let mut h = H::new(&dir);
    let bot = h.join("botty", false, 0);
    h.zone.players.get_mut(bot).expect("bot").kind = ClientKind::Fake;
    let _ = h.command(bot, "?buy cell");
    assert_eq!((h.money(bot), h.held(bot, 0)), (1000, 0));
    let rows: i64 = h.sql("SELECT COUNT(*) FROM items_ledger WHERE module = 'shop'");
    assert_eq!(rows, 0);
}

/// The init zone (`--init-zone`) writes the module's files but turns it on
/// nowhere.
#[test]
fn the_init_zone_ships_the_shop_switched_off() {
    use oss_server::default_zone::FILES;
    use oss_server::lua::host::parse_modules;
    let names: Vec<&str> = FILES.iter().map(|(p, _)| *p).collect();
    for f in [
        "lua/shop/main.lua",
        "lua/shop/module.toml",
        "lua/shop/README.md",
        "lua/shop/scripts/bytes.lua",
        "lua/shop/scripts/catalog.lua",
    ] {
        assert!(names.contains(&f), "{f} is written");
    }
    // the catalogue's keys are in the init zone's sample items, so the
    // example runs once it is switched on
    let file = |name: &str| {
        let (_, d) = FILES.iter().find(|(p, _)| *p == name).expect(name);
        String::from_utf8_lossy(d).into_owned()
    };
    let items = file("conf/items.conf");
    let keys: Vec<String> = items
        .lines()
        .filter_map(|l| l.trim().strip_prefix("Key = ").map(str::to_owned))
        .collect();
    let catalog = file("lua/shop/scripts/catalog.lua");
    let mut sold = 0;
    for l in catalog.lines() {
        if let Some(rest) = l.trim().strip_prefix("key = '") {
            let key = rest.split('\'').next().expect("key");
            assert!(
                keys.iter().any(|k| k == key),
                "conf/items.conf has no Key = {key}"
            );
            sold += 1;
        }
    }
    assert_eq!(sold, 2);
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
                    !parse_modules(value).contains_key("shop"),
                    "{path} turns the shop on: {line}"
                );
            }
        }
    }
}
