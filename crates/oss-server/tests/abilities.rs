//! Abilities: usable items through `USE` (spec page `shop`) and `?use`, the
//! ability check before anything is stored, the two proof abilities
//! (`repair`, `blink`) on a fixture map, cooldowns across ship changes and
//! re-entering, and the per-arena switch. Every name here is invented for
//! the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::{chat_type, prize};
use oss_proto::ext::shop::{Action, ShopMessage, ShopResult, status};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, ChatBody, PrizeReceive, S2CChat, WarpTo};
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::abilities;
use oss_server::modules::core as core_mod;
use oss_server::modules::items;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const PACK: &str = "example.shop";

const GLOBAL: &str = "\
[Chat]
MessageReliable = 1
FloodLimit = 1000
CommandLimit = 1000
[Packs]
Optional = example.shop 1.0.0
[Items]
StartMoney = 100000
Burst = 100
Window = 100
Category1 = Kit
[Item1]
Name = Test Patch
Category = 1
Buy = 100
Sell = 50
Ships = all
Max = 5
Ability = repair
Consumed = 1
Cooldown = 500
[Item2]
Name = Test Hop
Category = 1
Buy = 1000
Sell = 500
Ships = all
Max = 1
Ability = blink
BlinkTiles = 5
Cooldown = 300
[Item3]
Name = Test Plate
Category = 1
Buy = 10
Sell = 5
Ships = all
Max = 1
[Item4]
Name = Test Mystery
Category = 1
Buy = 10
Sell = 5
Ships = all
Max = 1
Ability = teleport
";

const ARENA: &str = "\
[General]
Map = test.lvl
[Modules]
AttachModules = items
[Items]
Abilities = 1
[Kill]
EnterDelay = 200
[Misc]
A = 1
";

/// Abilities on, but no map loaded.
const NO_MAP: &str = "\
[Modules]
AttachModules = items
[Items]
Abilities = 1
[Misc]
A = 1
";

/// Items attached, abilities left off.
const OFF: &str = "\
[General]
Map = test.lvl
[Modules]
AttachModules = items
[Misc]
A = 1
";

/// Open space at (500, 500) facing up to a wall at (500, 490); a wall
/// right above (300, 300); a safe-zone tile at (700, 700).
fn map() -> Vec<u8> {
    let mut out = Vec::new();
    for (x, y, t) in [(500u32, 490u32, 1u32), (300, 299, 1), (700, 700, 171)] {
        out.extend_from_slice(&(x | (y << 12) | (t << 24)).to_le_bytes());
    }
    out
}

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

fn temp_zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("oss-abilities-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let zip = pack_zip();
    let map = map();
    let files: [(&str, &[u8]); 9] = [
        ("conf/global.conf", GLOBAL.as_bytes()),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        (
            "conf/groupdef.conf",
            b"[default]\ncmd_go = 1\ncmd_buy = 1\ncmd_sell = 1\ncmd_use = 1\ncmd_shop = 1\ncmd_money = 1\n",
        ),
        ("conf/staff.conf", b""),
        ("arenas/(default)/arena.conf", ARENA.as_bytes()),
        ("arenas/off/arena.conf", OFF.as_bytes()),
        ("arenas/nomap/arena.conf", NO_MAP.as_bytes()),
        ("maps/test.lvl", &map),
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

/// What a client was sent: shop messages, chat lines, prizes and warps.
#[derive(Default, Debug)]
struct Got {
    shop: Vec<ShopMessage>,
    chat: Vec<String>,
    /// `(prize, count)` from prize packets.
    prizes: Vec<(i16, i16)>,
    /// Tiles from warp packets.
    warps: Vec<(i16, i16)>,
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
        modules.extend(["extension", "items"]);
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
                Some(&k) if k == s2c::kind::PRIZE_RECEIVE => {
                    let p = PrizeReceive::decode(&d).expect("prize");
                    got.prizes.push((p.prize, p.count));
                }
                Some(&k) if k == s2c::kind::WARP_TO => {
                    let w = WarpTo::decode(&d).expect("warp");
                    got.warps.push((w.x, w.y));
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
}

impl H {
    fn use_item(&mut self, p: PlayerId, item_id: u16) -> u16 {
        let req = self.next_req();
        self.data(p, &ShopMessage::Use { req, item_id });
        req
    }

    /// Puts the ship at tile `(x, y)`, facing `rotation`, with the safe-zone
    /// bit as given (as its position packets would).
    fn place(&mut self, p: PlayerId, x: i16, y: i16, rotation: u8, safe: bool) {
        let pl = self.zone.players.get_mut(p).expect("player");
        pl.pos.x = x * 16 + 8;
        pl.pos.y = y * 16 + 8;
        pl.pos.rotation = rotation;
        pl.pos.status = if safe { 0x20 } else { 0 };
    }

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

    fn count(&self, p: PlayerId, ship: u8, item_id: u16) -> u16 {
        items::hull(&self.zone, p, ship)
            .iter()
            .find(|s| s.item_id == item_id)
            .map_or(0, |s| s.count)
    }

    fn enter(&mut self, p: PlayerId, arena: Option<&str>) {
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: if arena.is_some() { -3 } else { -1 },
            arena: FixedStr::new(arena.unwrap_or("").as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(20);
    }
}

fn result(m: &ShopMessage) -> &ShopResult {
    match m {
        ShopMessage::Result(r) => r,
        other => panic!("not a RESULT: {other:?}"),
    }
}

#[test]
fn the_catalogue_marks_abilities_usable_and_warns_about_unknown_ones() {
    let dir = temp_zone();
    let h = H::new(&dir);
    let (cat, warnings) = items::catalog_from_config(h.zone.cfg.global());
    let i1 = cat.item(1).expect("item 1");
    assert!(i1.usable && i1.consumed);
    assert_eq!(i1.cooldown, 500);
    let i2 = cat.item(2).expect("item 2");
    assert!(i2.usable && !i2.consumed);
    assert_eq!(i2.cooldown, 300);
    assert!(!cat.item(3).expect("item 3").usable);
    assert!(!cat.item(4).expect("item 4").usable);
    assert_eq!(
        warnings,
        vec!["[Item4] Ability = teleport: no such ability; the item can't be used".to_string()]
    );
}

#[test]
fn repair_answers_ok_inventory_cooldown_in_order_and_refills_once() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    let other = h.join("beta-pilot", true, None);
    h.buy(p, 1, 2);
    h.take(p);
    h.take(other);
    let req = h.use_item(p, 1);
    let got = h.take(p);
    let r = result(&got.shop[0]);
    assert_eq!(
        (r.req, r.action, r.status, r.item_id),
        (req, Action::Use, status::OK, 1)
    );
    assert_eq!(r.message, "Used Test Patch.");
    let ShopMessage::Inventory(inv) = &got.shop[1] else {
        panic!("INVENTORY second: {got:?}");
    };
    assert_eq!(inv.items[0].count, 1, "one consumed");
    assert_eq!(
        got.shop[2],
        ShopMessage::Cooldown {
            item_id: 1,
            remaining: 500
        }
    );
    assert_eq!(got.shop.len(), 3);
    assert_eq!(got.prizes, vec![(prize::FULL_CHARGE, 1)]);
    assert!(h.take(other).prizes.is_empty(), "its owner alone");

    h.use_item(p, 1);
    let got = h.take(p);
    assert_eq!(result(&got.shop[0]).status, status::COOLDOWN);
    assert!(got.prizes.is_empty());
    assert_eq!(h.count(p, 0, 1), 1);
    h.tick(500);
    h.use_item(p, 1);
    let got = h.take(p);
    assert_eq!(result(&got.shop[0]).status, status::OK);
    assert_eq!(h.count(p, 0, 1), 0);
}

#[test]
fn checks_run_in_the_specs_order() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    h.take(p);
    h.use_item(p, 99);
    assert_eq!(result(&h.take(p).shop[0]).status, status::UNKNOWN_ITEM);
    // A spectator who holds none: wrong_ship comes before not_owned.
    h.ship(p, 8);
    h.take(p);
    h.use_item(p, 1);
    assert_eq!(result(&h.take(p).shop[0]).status, status::WRONG_SHIP);
    h.ship(p, 0);
    h.take(p);
    h.use_item(p, 3);
    assert_eq!(result(&h.take(p).shop[0]).status, status::NOT_USABLE);
    h.use_item(p, 1);
    assert_eq!(result(&h.take(p).shop[0]).status, status::NOT_OWNED);
    h.buy(p, 1, 1);
    h.ship(p, 8);
    h.take(p);
    h.use_item(p, 1);
    assert_eq!(result(&h.take(p).shop[0]).status, status::WRONG_SHIP);
    // A blink while spectating: wrong_ship too, no warp.
    h.ship(p, 0);
    h.buy(p, 2, 1);
    h.ship(p, 8);
    h.take(p);
    h.use_item(p, 2);
    let got = h.take(p);
    assert_eq!(result(&got.shop[0]).status, status::WRONG_SHIP);
    assert!(got.warps.is_empty());
}

#[test]
fn a_running_cooldown_answers_before_the_abilitys_own_refusal() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    let k = h.join("beta-pilot", false, None);
    h.buy(p, 1, 2);
    h.use_item(p, 1);
    h.kill(k, p);
    h.take(p);
    h.use_item(p, 1);
    let r = result(&h.take(p).shop[0]).clone();
    assert_eq!(r.status, status::COOLDOWN, "not {:?}", r.message);
}

#[test]
fn abilities_are_off_unless_the_arena_turns_them_on() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, Some("off"));
    h.buy(p, 1, 1);
    h.take(p);
    h.use_item(p, 1);
    let got = h.take(p);
    let r = result(&got.shop[0]);
    assert_eq!(r.status, status::NOT_USABLE);
    assert_eq!(r.message, abilities::ABILITIES_OFF);
    assert!(got.prizes.is_empty());
    h.command(p, "?use test patch");
    assert_eq!(h.take(p).chat, vec![abilities::ABILITIES_OFF.to_string()]);
    assert_eq!(h.count(p, 0, 1), 1, "nothing consumed");
}

#[test]
fn a_refused_ability_costs_nothing_and_starts_no_cooldown() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    let k = h.join("beta-pilot", false, None);
    h.buy(p, 1, 1);
    h.kill(k, p);
    h.take(p);
    h.use_item(p, 1);
    let got = h.take(p);
    let r = result(&got.shop[0]);
    assert_eq!(r.status, status::REFUSED);
    assert_eq!(r.message, abilities::REPAIR_DEAD);
    assert_eq!(got.shop.len(), 1, "no INVENTORY, no COOLDOWN");
    assert!(got.prizes.is_empty());
    assert_eq!(h.count(p, 0, 1), 1);
    // Back after Kill:EnterDelay; no cooldown was started by the refusal.
    h.tick(200);
    h.use_item(p, 1);
    let got = h.take(p);
    assert_eq!(result(&got.shop[0]).status, status::OK);
    assert_eq!(got.prizes, vec![(prize::FULL_CHARGE, 1)]);
}

#[test]
fn blink_warps_ahead_short_of_walls_and_refuses_where_it_cant() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    let k = h.join("beta-pilot", false, None);
    h.buy(p, 2, 1);
    h.take(p);

    // A wall ahead at (500, 490) is beyond BlinkTiles = 5: the full jump.
    h.place(p, 500, 500, 0, false);
    h.use_item(p, 2);
    let got = h.take(p);
    assert_eq!(result(&got.shop[0]).status, status::OK);
    assert_eq!(got.warps, vec![(500, 495)]);
    assert_eq!(h.count(p, 0, 2), 1, "not consumed");
    h.tick(300);

    // Closer: stops where the ship's radius (14 px) keeps clear of the
    // wall, two tiles short of it.
    h.place(p, 500, 493, 0, false);
    h.use_item(p, 2);
    assert_eq!(h.take(p).warps, vec![(500, 492)]);
    h.tick(300);

    let refusals = [
        ((300, 300, 0, false), abilities::BLINK_NO_ROOM),
        ((500, 500, 0, true), abilities::BLINK_SAFE),
        // The client says it isn't safe, the server's map says it is.
        ((700, 700, 0, false), abilities::BLINK_SAFE),
    ];
    for ((x, y, rot, safe), msg) in refusals {
        h.place(p, x, y, rot, safe);
        h.use_item(p, 2);
        let got = h.take(p);
        let r = result(&got.shop[0]);
        assert_eq!((r.status, r.message.as_str()), (status::REFUSED, msg));
        assert!(got.warps.is_empty());
    }
    h.place(p, 500, 500, 0, false);
    h.kill(k, p);
    h.take(p);
    h.use_item(p, 2);
    let got = h.take(p);
    assert_eq!(result(&got.shop[0]).message, abilities::BLINK_DEAD);
    assert!(got.warps.is_empty());
    // None of the refusals started a cooldown.
    h.tick(200);
    h.place(p, 500, 500, 10, false);
    h.use_item(p, 2);
    assert_eq!(h.take(p).warps, vec![(505, 500)]);
}

#[test]
fn a_cooldown_follows_the_item_across_ship_changes_and_re_entering() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    h.buy(p, 1, 2);
    h.ship(p, 1);
    h.buy(p, 1, 2);
    h.ship(p, 0);
    h.take(p);
    h.use_item(p, 1);
    h.take(p);
    // Javelin's hull holds the same item: the cooldown is the item's.
    h.ship(p, 1);
    let got = h.take(p);
    assert!(
        got.shop.iter().any(|m| matches!(m,
            ShopMessage::Cooldown { item_id: 1, remaining } if *remaining > 0 && *remaining <= 500)),
        "COOLDOWN sent on the ship change: {got:?}"
    );
    h.use_item(p, 1);
    assert_eq!(result(&h.take(p).shop[0]).status, status::COOLDOWN);
    // Re-entering the arena sends it again, with no ship change after.
    h.ship(p, 0);
    h.enter(p, Some("off"));
    h.take(p);
    h.enter(p, None);
    assert_eq!(h.zone.players.get(p).map(|x| x.ship.0), Some(0));
    let got = h.take(p);
    assert!(
        got.shop.iter().any(
            |m| matches!(m, ShopMessage::Cooldown { item_id: 1, remaining } if *remaining > 0)
        ),
        "COOLDOWN on entering: {got:?}"
    );
    h.tick(500);
    h.use_item(p, 1);
    assert_eq!(result(&h.take(p).shop[0]).status, status::OK);
}

#[test]
fn a_classic_player_uses_abilities_with_the_chat_command() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", false, None);
    h.command(p, "?buy test patch");
    h.take(p);
    h.command(p, "?use test patch");
    let got = h.take(p);
    assert_eq!(got.chat, vec!["Used Test Patch.".to_string()]);
    assert_eq!(got.prizes, vec![(prize::FULL_CHARGE, 1)]);
    h.command(p, "?use 1");
    assert_eq!(
        h.take(p).chat,
        vec!["Your hull holds no Test Patch.".to_string()]
    );
    h.command(p, "?use");
    assert_eq!(
        h.take(p).chat,
        vec!["Usage: ?use <item name or id>.".to_string()]
    );
}

#[test]
fn without_a_map_file_blink_sees_the_empty_map_clients_get_and_with_no_map_it_refuses() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, Some("nomap"));
    h.buy(p, 2, 1);
    h.place(p, 500, 500, 0, false);
    h.take(p);
    // No map file: clients are sent the empty fallback map, and the server
    // loads the same, so the jump is clear.
    h.use_item(p, 2);
    assert_eq!(h.take(p).warps, vec![(500, 495)]);
    h.tick(300);
    // No map loaded at all: refused.
    let arena = h.zone.players.get(p).and_then(|x| x.arena).expect("arena");
    h.zone
        .arenas
        .get_mut(arena)
        .expect("arena")
        .ext
        .remove::<oss_server::modules::mapdata::ArenaMap>();
    h.use_item(p, 2);
    let got = h.take(p);
    let r = result(&got.shop[0]);
    assert_eq!(
        (r.status, r.message.as_str()),
        (status::REFUSED, abilities::BLINK_NO_MAP)
    );
    assert!(got.warps.is_empty());
}

#[test]
fn a_cooldown_survives_logging_out_and_back_in() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    h.buy(p, 2, 1);
    h.place(p, 500, 500, 10, false);
    h.take(p);
    h.use_item(p, 2);
    assert_eq!(result(&h.take(p).shop[0]).status, status::OK);
    core_mod::kick(&mut h.zone, p);
    h.tick(20);
    let p = h.join("Alpha-Pilot", true, None);
    let got = h.take(p);
    assert!(
        got.shop.iter().any(
            |m| matches!(m, ShopMessage::Cooldown { item_id: 2, remaining } if *remaining > 0)
        ),
        "COOLDOWN on entering again: {got:?}"
    );
    h.place(p, 500, 500, 10, false);
    h.use_item(p, 2);
    assert_eq!(result(&h.take(p).shop[0]).status, status::COOLDOWN);
    h.tick(300);
    h.use_item(p, 2);
    assert_eq!(result(&h.take(p).shop[0]).status, status::OK);
}

#[test]
fn a_use_that_consumes_nothing_writes_no_row() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    h.buy(p, 2, 1);
    let rows = items::ledger(&h.zone, "alpha-pilot", 100).len();
    h.place(p, 500, 500, 10, false);
    h.take(p);
    h.use_item(p, 2);
    assert_eq!(result(&h.take(p).shop[0]).status, status::OK);
    assert_eq!(items::ledger(&h.zone, "alpha-pilot", 100).len(), rows);
}

#[test]
fn repeated_refusals_are_answered_busy_without_asking_the_ability() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true, None);
    h.buy(p, 2, 1);
    h.take(p);
    // A wall right ahead: every blink is refused.
    h.place(p, 300, 300, 0, false);
    for _ in 0..abilities::REFUSAL_BURST {
        h.use_item(p, 2);
        let got = h.take(p);
        let r = result(&got.shop[0]);
        assert_eq!(
            (r.status, r.message.as_str()),
            (status::REFUSED, abilities::BLINK_NO_ROOM)
        );
    }
    // Over the limit: busy, without the ability's check, so even a use that
    // would now pass is not tried.
    h.place(p, 500, 500, 10, false);
    h.use_item(p, 2);
    let got = h.take(p);
    assert_eq!(result(&got.shop[0]).status, status::BUSY);
    assert!(got.warps.is_empty());
    assert_eq!(h.count(p, 0, 2), 1, "nothing consumed");
    // Once the refusals have left the window, uses are checked again.
    h.tick(abilities::REFUSAL_WINDOW);
    h.use_item(p, 2);
    let got = h.take(p);
    assert_eq!(result(&got.shop[0]).status, status::OK);
    assert_eq!(got.warps, vec![(505, 500)]);
}
