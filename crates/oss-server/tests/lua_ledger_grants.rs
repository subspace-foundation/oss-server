//! A Lua module's ledger access set by its installed feature
//! (`lua::host::set_ledger_grant`, from a bundle's `[uses] ledger`): it
//! takes the place of the arena's `[Ledger.<module>]`, so the zone's
//! configuration can't widen it; a bundle without `[uses] ledger` leaves the
//! module no access; each limit holds; a refused call changes nothing and is
//! logged; and clearing the grant goes back to the configuration.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::shop::ShopMessage;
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

use std::collections::BTreeSet;

use oss_server::lua::host::{clear_ledger_grant, set_ledger_grant};
use oss_server::lua::ledger::Access;
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;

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

/// The arena gives `bank` wide access in its own configuration: a grant
/// must replace it, not add to it.
const ARENA: &str = "\
[Modules]
AttachModules = items
[Lua]
Modules = bank
[Ledger.bank]
EarnPerPlayerHour = 100000
SpendPerPlayerHour = 100000
Items = cell
ItemsPerPlayerHour = 100
";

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
  if op == 'credit' then say(id, wallet.credit(id, { money = n }, 'test pay'))
  elseif op == 'debit' then say(id, wallet.debit(id, { money = n }, 'test fee'))
  elseif op == 'give' then say(id, items.give(id, 'cell', n, 'test gift'))
  elseif op == 'take' then say(id, items.take(id, 'cell', n, 'test toll'))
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
                Got::Shop(_) => None,
            })
            .collect()
    }

    fn take(&mut self, p: PlayerId) -> Vec<Got> {
        let mut out = Vec::new();
        for (d, _) in self.lo.take(p) {
            if d.first() == Some(&ext::TYPE) {
                if let Ok(f) = Frame::decode(&d, Via::DATAGRAM)
                    && let Message::Data(payload) = f.message
                    && let Ok(m) = ShopMessage::decode(&payload)
                {
                    out.push(Got::Shop(m));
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

fn uses(earn: u32, spend: u32, items: &[&str], items_hour: u32) -> Access {
    Access {
        earn_per_player_hour: earn,
        spend_per_player_hour: spend,
        items: items
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<BTreeSet<_>>(),
        items_per_player_hour: items_hour,
    }
}

#[test]
fn a_grant_replaces_the_arenas_access_and_each_limit_holds() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha", false);
    set_ledger_grant(&mut h.zone, "bank", Some(uses(100, 50, &["cell"], 2)));
    // earn: 100 an hour, not the arena's 100000
    assert_eq!(h.ask(p, "credit 60"), ["60 0"]);
    let rows = h.rows();
    assert_eq!(h.ask(p, "credit 60"), ["nil rate"]);
    // spend: 50 an hour
    assert_eq!(h.ask(p, "debit 30"), ["30 0"]);
    assert_eq!(h.ask(p, "debit 30"), ["nil rate"]);
    // items: 2 an hour
    assert_eq!(h.ask(p, "give 2"), ["2"]);
    assert_eq!(h.ask(p, "give 1"), ["nil rate"]);
    assert_eq!(h.ask(p, "take 1"), ["1"]);
    // refusals changed nothing: a row each for the debit, the gift and the take
    assert_eq!(h.rows(), rows + 3);
    assert_eq!(h.money(p), 1000 + 60 - 30);
}

#[test]
fn a_grant_without_spending_or_an_item_refuses_them() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha", false);
    set_ledger_grant(&mut h.zone, "bank", Some(uses(100, 0, &[], 0)));
    let rows = h.rows();
    assert_eq!(h.ask(p, "debit 1"), ["nil not_allowed"]);
    assert_eq!(h.ask(p, "give 1"), ["nil not_allowed"]);
    assert_eq!(h.ask(p, "take 1"), ["nil not_allowed"]);
    assert_eq!(h.rows(), rows);
    assert_eq!(h.money(p), 1000);
}

#[test]
fn a_bundle_without_ledger_uses_leaves_no_access() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha", false);
    // the arena's [Ledger.bank] would allow it
    assert_eq!(h.ask(p, "credit 10"), ["10 0"]);
    set_ledger_grant(&mut h.zone, "bank", None);
    let rows = h.rows();
    assert_eq!(h.ask(p, "credit 10"), ["nil not_allowed"]);
    assert_eq!(h.ask(p, "debit 10"), ["nil not_allowed"]);
    assert_eq!(h.ask(p, "give 1"), ["nil not_allowed"]);
    assert_eq!(h.rows(), rows);
    // the feature removed: the arena's configuration again
    clear_ledger_grant(&mut h.zone, "bank");
    assert_eq!(h.ask(p, "credit 10"), ["10 0"]);
}

#[test]
fn a_grant_over_the_format_limits_is_cut_and_the_zone_cap_still_applies() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha", false);
    set_ledger_grant(&mut h.zone, "bank", Some(uses(u32::MAX, 0, &[], 0)));
    // the zone's per-call cap (1000000 by default) holds on top
    assert_eq!(h.ask(p, "credit 1000001"), ["nil cap"]);
    assert_eq!(h.ask(p, "credit 1000000"), ["1000000 0"]);
    // and the earn limit was cut to 1000000 an hour
    assert_eq!(h.ask(p, "credit 1"), ["nil rate"]);
}

#[test]
fn a_refused_call_is_logged() {
    let dir = temp_zone();
    let (lines, log) = with_logs(|| {
        let mut h = H::new(&dir);
        let p = h.join("alpha", false);
        set_ledger_grant(&mut h.zone, "bank", Some(uses(10, 0, &[], 0)));
        h.ask(p, "credit 20")
    });
    assert_eq!(lines, ["nil rate"]);
    let refused: Vec<&Line> = log
        .iter()
        .filter(|l| l.target == "lua" && l.message == "ledger call refused")
        .collect();
    assert_eq!(refused.len(), 1, "{log:?}");
    assert_eq!(refused[0].field("code"), Some("\"rate\""));
    assert_eq!(refused[0].field("module"), Some("bank"));
}

/// One captured `tracing` event.
#[derive(Clone, Debug)]
struct Line {
    target: String,
    message: String,
    fields: Vec<(String, String)>,
}

impl Line {
    fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Default)]
struct Rec {
    message: String,
    fields: Vec<(String, String)>,
}

impl Visit for Rec {
    fn record_debug(&mut self, f: &Field, v: &dyn std::fmt::Debug) {
        if f.name() == "message" {
            self.message = format!("{v:?}");
        } else {
            self.fields.push((f.name().to_owned(), format!("{v:?}")));
        }
    }
}

thread_local! {
    /// The lines this thread is capturing, while [`with_logs`] runs.
    static SINK: std::cell::RefCell<Option<Vec<Line>>> = const { std::cell::RefCell::new(None) };
}

/// A `tracing` layer that keeps each event in its thread's [`SINK`].
struct Capture;

impl<S: tracing::Subscriber> Layer<S> for Capture {
    fn on_event(&self, ev: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut r = Rec::default();
        ev.record(&mut r);
        SINK.with(|s| {
            if let Some(lines) = s.borrow_mut().as_mut() {
                lines.push(Line {
                    target: ev.metadata().target().to_owned(),
                    message: r.message,
                    fields: r.fields,
                });
            }
        });
    }
}

/// Runs `f` with every `tracing` event on this thread captured. One global
/// subscriber serves the whole binary, so no test's callsites are cached as
/// unwanted while another runs.
fn with_logs<T>(f: impl FnOnce() -> T) -> (T, Vec<Line>) {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ =
            tracing::subscriber::set_global_default(tracing_subscriber::registry().with(Capture));
    });
    SINK.with(|s| *s.borrow_mut() = Some(Vec::new()));
    let out = f();
    let lines = SINK.with(|s| s.borrow_mut().take()).unwrap_or_default();
    (out, lines)
}
