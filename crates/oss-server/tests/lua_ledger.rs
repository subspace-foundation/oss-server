//! `lua-server-api` 0.5.0 in a zone: a Lua module pays, charges and gives
//! items through the native ledger (`items`), within its access, the
//! per-call cap and the hourly limits, which hold across a restart; every
//! change is a ledger row naming the module; refusals change nothing; staff
//! hear when a change can't be stored or an economy module stops; and
//! per-player data follows the player.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::shop::{self, ShopMessage};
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

/// An invented stand-in for the shop pack's archive: an empty zip's end
/// record.
/// The pack archive the zone offers: one the zone's pack checks take.
static ARCHIVE: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
    oss_server::modules::pack_archive::build_archive(
        "example.shop",
        "1.0.0",
        "",
        &[("assets/readme.txt", b"test shop pack")],
    )
});
const PACK: &str = "example.shop";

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
Key = cell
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
Ships = all
Max = 1
";

const ARENA: &str = "\
[Modules]
AttachModules = items
[Lua]
Modules = bank:example.shop
[Ledger]
MoneyPerCall = 500
[Ledger.bank]
EarnPerPlayerHour = 600
SpendPerPlayerHour = 300
Items = cell
ItemsPerPlayerHour = 4
";

/// Answers chat lines such as `credit 100` with what the call returned.
const BANK: &str = r#"
local function say(pid, ...)
  local out = {}
  for i = 1, select('#', ...) do out[#out + 1] = tostring((select(i, ...))) end
  server.message(pid, table.concat(out, ' '))
end
on('chat.message', function(p, kind, text)
  local op, arg = text:match('^(%a+) ?(%S*)$')
  local n = tonumber(arg)
  local id = p.pid
  if op == 'credit' then
    say(id, wallet.credit(id, { money = n }, 'test pay', { kind = 'kill', text = 'well flown' }))
  elseif op == 'debit' then say(id, wallet.debit(id, { money = n }, 'test fee'))
  elseif op == 'get' then say(id, wallet.get(id))
  elseif op == 'give' then say(id, items.give(id, 'cell', n, 'test gift'))
  elseif op == 'take' then say(id, items.take(id, 'cell', n, 'test toll'))
  elseif op == 'plating' then say(id, items.give(id, 'plating', 1, 'test gift'))
  elseif op == 'note' then pstore.set(id, 'note', arg) say(id, 'noted')
  elseif op == 'read' then say(id, pstore.get(id, 'note'))
  elseif op == 'spin' then while true do end
  elseif op == 'buy' then
    say(id, ledger.transact({ { op = 'debit', pid = id, amounts = { money = 300 } },
      { op = 'give', pid = id, key = 'cell', count = 1 } }, 'test buy'))
  elseif op == 'many' then
    -- several changes in one run, then an error: still one INVENTORY
    wallet.credit(id, { money = 10 }, 'test a')
    wallet.credit(id, { money = 20 }, 'test b')
    ledger.transact({ { op = 'credit', pid = id, amounts = { money = 5 } },
      { op = 'give', pid = id, key = 'cell', count = 1 } }, 'test c')
    error('after the changes')
  elseif op == 'paysend' then
    -- a credit with a notice, then a send: the REWARD comes at the run's end
    wallet.credit(id, { money = 10 }, 'test pay', { kind = 'kill', text = 'late' })
    server.send(id, 'after')
  elseif op == 'large' then
    say(id, server.send_large(id, string.rep('z', n)))
  elseif op == 'nest' then
    nesting = true
    say(id, 'outer', wallet.debit(id, { money = 200 }, 'outer'))
    player.set_ship(id, 1)
  end
end)
-- a ship change the module made itself runs this inside its own dispatch
on('player.ship', function(p)
  if nesting then
    nesting = false
    say(p.pid, 'inner', wallet.debit(p.pid, { money = 200 }, 'inner'))
  end
end)
"#;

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
    let dir =
        std::env::temp_dir().join(format!("oss-lua-ledger-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: [(&str, &[u8]); 7] = [
        ("conf/global.conf", GLOBAL.as_bytes()),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", b"[default]\nseemodchat = 1\n"),
        ("conf/staff.conf", b""),
        ("arenas/(default)/arena.conf", ARENA.as_bytes()),
        ("packs/example.shop-1.0.0.zip", &ARCHIVE[..]),
        ("lua/bank/main.lua", BANK.as_bytes()),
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

/// What a player was sent: chat lines and shop messages, in order.
#[derive(Debug, PartialEq)]
enum Got {
    Chat(String),
    Shop(ShopMessage),
    /// `DATA` on the pack that isn't a shop message.
    Data(Vec<u8>),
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

    /// Logs in (holding the shop pack if `packed`), enters the arena and
    /// takes a Warbird.
    fn join(&mut self, name: &str, packed: bool) -> PlayerId {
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
        self.send(p, &[c2s::kind::SET_SHIP, 0]);
        self.tick(2);
        self.take(p);
        p
    }

    /// `p` says `text` in public chat; what `p` was sent back.
    fn say(&mut self, p: PlayerId, text: &str) -> Vec<Got> {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: -1,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(2);
        self.take(p)
    }

    /// The chat lines `p`'s line was answered with.
    fn ask(&mut self, p: PlayerId, text: &str) -> Vec<String> {
        self.say(p, text)
            .into_iter()
            .filter_map(|g| match g {
                Got::Chat(t) => Some(t),
                Got::Shop(_) | Got::Data(_) => None,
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
                {
                    out.push(match ShopMessage::decode(&payload) {
                        Ok(m) => Got::Shop(m),
                        Err(_) => Got::Data(payload),
                    });
                }
            } else if d.first() == Some(&s2c::kind::CHAT) {
                let c = S2CChat::decode(&d).expect("chat").0;
                out.push(Got::Chat(String::from_utf8_lossy(&c.text).into_owned()));
            }
        }
        out
    }

    fn money(&self, p: PlayerId) -> u32 {
        items::money(&self.zone, p).expect("wallet")
    }

    fn sql<T: rusqlite::types::FromSql>(&self, q: &str) -> T {
        persist::with_db(&self.zone, |db| db.query_row(q, [], |r| r.get(0)))
            .expect("persist loaded")
            .expect("query")
    }

    fn rows(&self) -> i64 {
        self.sql("SELECT COUNT(*) FROM items_ledger")
    }
}

#[test]
fn a_credit_pays_records_the_module_and_tells_the_holder() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true);
    let got = h.say(p, "credit 100");
    assert!(got.contains(&Got::Chat("100 0".into())), "{got:?}");
    assert_eq!(h.money(p), 1100);
    // REWARD, then INVENTORY with the new totals
    let shop: Vec<&ShopMessage> = got
        .iter()
        .filter_map(|g| match g {
            Got::Shop(m) => Some(m),
            Got::Chat(_) | Got::Data(_) => None,
        })
        .collect();
    assert!(
        matches!(shop[0], ShopMessage::Reward(r) if r.money_delta == 100 && r.reason == shop::reason::KILL && r.text == "well flown"),
        "{shop:?}"
    );
    assert!(
        matches!(shop[1], ShopMessage::Inventory(i) if i.money == 1100),
        "{shop:?}"
    );
    let (module, reason, delta): (String, String, i64) = persist::with_db(&h.zone, |db| {
        db.query_row(
            "SELECT module, reason, delta FROM items_ledger ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    })
    .expect("persist")
    .expect("row");
    assert_eq!(
        (module.as_str(), reason.as_str(), delta),
        ("bank", "test pay", 100)
    );
    assert_eq!(h.ask(p, "get"), ["1100 0"]);
}

#[test]
fn refusals_change_nothing_and_write_no_row() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", false);
    let rows = h.rows();
    assert_eq!(h.ask(p, "debit 1001"), ["nil cap"], "over the per-call cap");
    assert_eq!(h.ask(p, "credit 501"), ["nil cap"]);
    assert_eq!(h.ask(p, "debit 300"), ["300 0"]);
    assert_eq!(h.ask(p, "debit 1"), ["nil rate"], "spent 300 this hour");
    assert_eq!(h.ask(p, "plating"), ["nil not_allowed"], "not in its items");
    assert_eq!(h.money(p), 700);
    assert_eq!(h.rows(), rows + 1, "one row: the debit that passed");
}

#[test]
fn a_debit_of_more_than_the_player_has_is_short() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    // a stored wallet with 100, read when the player logs in
    persist::with_db(&h.zone, |db| {
        db.execute_batch(
            "INSERT INTO items_wallet (name, money, exp) VALUES ('gamma-pilot', 100, 0)",
        )
    })
    .expect("persist")
    .expect("insert");
    let p = h.join("gamma-pilot", false);
    assert_eq!(h.money(p), 100);
    let rows = h.rows();
    assert_eq!(h.ask(p, "debit 101"), ["nil short"]);
    assert_eq!(h.money(p), 100);
    assert_eq!(h.rows(), rows);
    assert_eq!(h.ask(p, "debit 100"), ["100 0"]);
    assert_eq!(h.money(p), 0);
}

#[test]
fn the_hourly_limit_holds_across_a_restart() {
    let dir = temp_zone();
    {
        let mut h = H::new(&dir);
        let p = h.join("alpha-pilot", false);
        assert_eq!(h.ask(p, "credit 500"), ["500 0"]);
        h.tick(200);
    }
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", false);
    assert_eq!(h.money(p), 1500);
    assert_eq!(h.ask(p, "credit 101"), ["nil rate"], "500 of 600 this hour");
    assert_eq!(h.ask(p, "credit 100"), ["100 0"]);
    // another player has their own hour
    let q = h.join("beta-pilot", false);
    assert_eq!(h.ask(q, "credit 500"), ["500 0"]);
}

#[test]
fn items_are_given_and_taken_by_key() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", false);
    assert_eq!(h.ask(p, "give 2"), ["2"]);
    let hull = items::hull(&h.zone, p, 0);
    assert_eq!(hull.len(), 1);
    assert_eq!((hull[0].item_id, hull[0].count), (1, 2));
    assert_eq!(h.ask(p, "give 2"), ["nil full"], "Max = 3");
    assert_eq!(h.ask(p, "take 3"), ["nil short"]);
    assert_eq!(h.ask(p, "take 2"), ["0"]);
    assert!(items::hull(&h.zone, p, 0).is_empty());
    assert_eq!(h.ask(p, "give 2"), ["2"]);
    assert_eq!(h.ask(p, "give 1"), ["nil rate"], "4 given this hour");
    let (module, delta): (String, i64) = persist::with_db(&h.zone, |db| {
        db.query_row(
            "SELECT module, item_delta FROM items_ledger WHERE reason = 'test toll'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    })
    .expect("persist")
    .expect("row");
    assert_eq!((module.as_str(), delta), ("bank", -2));
}

#[test]
fn per_player_data_follows_the_player_across_a_restart() {
    let dir = temp_zone();
    {
        let mut h = H::new(&dir);
        let p = h.join("alpha-pilot", false);
        let q = h.join("beta-pilot", false);
        assert_eq!(h.ask(p, "note blue"), ["noted"]);
        h.take(q);
        assert_eq!(h.ask(q, "read"), ["nil"], "each player has their own");
        h.tick(50);
    }
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", false);
    assert_eq!(h.ask(p, "read"), ["blue"]);
}

#[test]
fn a_nested_dispatch_sees_the_outer_change_and_holds_the_limit() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", false);
    let got = h.ask(p, "nest");
    assert!(got.contains(&"outer 200 0".to_owned()), "{got:?}");
    assert!(
        got.contains(&"inner nil rate".to_owned()),
        "the inner debit sees the outer one: {got:?}"
    );
    assert_eq!(h.money(p), 800);
}

#[test]
fn a_change_that_cannot_be_stored_answers_failed_and_changes_nothing() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", false);
    persist::with_db(&h.zone, |db| {
        db.execute_batch("ALTER TABLE items_ledger RENAME TO items_ledger_away")
    })
    .expect("persist")
    .expect("rename");
    let got = h.ask(p, "credit 100");
    assert!(got.contains(&"nil failed".to_owned()), "{got:?}");
    assert!(
        got.iter()
            .any(|t| t.contains("Lua module bank") && t.contains("\"test pay\"")),
        "staff are told, the reason quoted: {got:?}"
    );
    assert_eq!(h.money(p), 1000, "nothing changed");
    assert_eq!(h.ask(p, "get"), ["1000 0"]);
    // a second failure within the minute is held back, then counted
    let got = h.ask(p, "credit 100");
    assert_eq!(got, ["nil failed"], "no second alert: {got:?}");
    h.tick(6100);
    let got = h.ask(p, "credit 100");
    assert!(
        got.iter().any(|t| t.contains("and 1 more")),
        "the next alert counts the held one: {got:?}"
    );
    // once the store works again, so does the module
    persist::with_db(&h.zone, |db| {
        db.execute_batch("ALTER TABLE items_ledger_away RENAME TO items_ledger")
    })
    .expect("persist")
    .expect("rename");
    assert_eq!(h.ask(p, "credit 100"), ["100 0"]);
    assert_eq!(h.money(p), 1100);
}

/// `p` makes the module run away until it is stopped; what `p` was told.
fn spin_until_stopped(h: &mut H, p: PlayerId) -> Vec<String> {
    let mut all = Vec::new();
    for _ in 0..8 {
        all.extend(h.ask(p, "spin"));
    }
    h.say(p, "?luastatus");
    all
}

#[test]
fn staff_are_told_when_an_economy_module_stops() {
    // a module that never changed a balance stops quietly
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", false);
    let got = spin_until_stopped(&mut h, p);
    assert!(!got.iter().any(|t| t.contains("Lua module")), "{got:?}");

    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", false);
    assert_eq!(h.ask(p, "credit 10"), ["10 0"]);
    let got = spin_until_stopped(&mut h, p);
    let alerts: Vec<&String> = got
        .iter()
        .filter(|t| t.contains("Lua module bank") && t.contains("stopped (budget)"))
        .collect();
    assert_eq!(alerts.len(), 1, "told once: {got:?}");
}

#[test]
fn a_stop_alert_gets_past_the_alert_limit() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", false);
    assert_eq!(h.ask(p, "credit 10"), ["10 0"]);
    persist::with_db(&h.zone, |db| {
        db.execute_batch("ALTER TABLE items_ledger RENAME TO items_ledger_away")
    })
    .expect("persist")
    .expect("rename");
    let got = h.ask(p, "credit 100");
    assert!(
        got.iter().any(|t| t.contains("could not be stored")),
        "the failure alert: {got:?}"
    );
    // within the minute, the module is stopped: staff still hear of it
    let got = spin_until_stopped(&mut h, p);
    assert!(
        got.iter()
            .any(|t| t.contains("Lua module bank") && t.contains("stopped (budget)")),
        "the stop alert: {got:?}"
    );
}

fn shop_of(got: &[Got]) -> Vec<&ShopMessage> {
    got.iter()
        .filter_map(|g| match g {
            Got::Shop(m) => Some(m),
            _ => None,
        })
        .collect()
}

#[test]
fn a_purchase_is_one_transaction_its_rows_sharing_a_txn() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true);
    let got = h.say(p, "buy");
    assert!(got.contains(&Got::Chat("true".into())), "{got:?}");
    assert_eq!(h.money(p), 700);
    assert_eq!(items::hull(&h.zone, p, 0).len(), 1);
    // the answer, then one INVENTORY with both changes, and no REWARD
    let shop = shop_of(&got);
    assert!(
        matches!(shop.as_slice(), [ShopMessage::Inventory(i)] if i.money == 700 && i.items.len() == 1),
        "{shop:?}"
    );
    let distinct: i64 = h.sql("SELECT COUNT(DISTINCT txn) FROM items_ledger WHERE module = 'bank'");
    let rows: i64 = h.sql("SELECT COUNT(*) FROM items_ledger WHERE txn IS NOT NULL");
    assert_eq!((distinct, rows), (1, 2));
    // over the hourly spend (300): refused whole at the debit
    let before = h.rows();
    assert_eq!(h.ask(p, "buy"), ["nil rate 1"]);
    assert_eq!(h.rows(), before);
    assert_eq!(h.money(p), 700);
    assert_eq!(items::hull(&h.zone, p, 0)[0].count, 1);
}

#[test]
fn a_run_tells_each_player_once_even_when_the_handler_fails() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true);
    let got = h.say(p, "many");
    assert_eq!(h.money(p), 1035);
    let shop = shop_of(&got);
    assert!(
        matches!(shop.as_slice(), [ShopMessage::Inventory(i)] if i.money == 1035 && i.items.len() == 1),
        "one INVENTORY for the run: {shop:?}"
    );
    let rows: i64 = h.sql("SELECT COUNT(*) FROM items_ledger WHERE module = 'bank'");
    assert_eq!(rows, 4);
}

#[test]
fn a_large_send_reaches_the_pack_holder_whole_within_the_budget() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true);
    let got = h.say(p, "large 200000");
    assert!(got.contains(&Got::Chat("true".into())), "{got:?}");
    let data: Vec<&Vec<u8>> = got
        .iter()
        .filter_map(|g| match g {
            Got::Data(d) => Some(d),
            _ => None,
        })
        .collect();
    assert_eq!(data.len(), 1);
    assert_eq!(data[0].len(), 200_000);
    assert!(data[0].iter().all(|&b| b == b'z'));
    // 400000 bytes in the window: the next 200000 would pass 512 KiB
    assert_eq!(h.ask(p, "large 200000"), ["true"]);
    assert_eq!(h.ask(p, "large 200000"), ["false busy"]);
    // a second later the window has rolled
    h.tick(110);
    assert_eq!(h.ask(p, "large 200000"), ["true"]);
}

#[test]
fn rewards_come_at_the_end_of_the_run_before_the_inventory() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot", true);
    let got = h.say(p, "paysend");
    let order: Vec<&str> = got
        .iter()
        .filter_map(|g| match g {
            Got::Data(d) if d.as_slice() == b"after" => Some("data"),
            Got::Shop(ShopMessage::Reward(_)) => Some("reward"),
            Got::Shop(ShopMessage::Inventory(_)) => Some("inventory"),
            _ => None,
        })
        .collect();
    assert_eq!(order, ["data", "reward", "inventory"], "{got:?}");
}
