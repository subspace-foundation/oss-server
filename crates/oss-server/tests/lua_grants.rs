//! `grants` (lua-server-api 0.11.0) in a zone: Lua modules give, take and
//! read grants in the zone's real grant store (`modules::grants`), limited
//! to global.conf's `[Grants] ScriptKinds`. The `shop` example
//! (`examples/lua/shop`) sells a banner of a banner pack with
//! `grants.give`, and a small module checks the three calls against the
//! store, with `ScriptKinds` set and empty. Every name and price in the zone
//! is invented for the test.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::{grants, items, pack_archive};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const BANNERS: &str = "example.banners";
const LANTERN: &str = "example.banners/lanternkeeper";

/// An indexed 24x8 PNG: one frame of a banner.
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 24, 0, 0, 0, 8, 8, 3, 0,
    0, 0, 212, 127, 207, 81, 0, 0, 0, 9, 80, 76, 84, 69, 0, 0, 0, 0, 0, 0, 0, 0, 0, 131, 99, 233,
    192, 0, 0, 0, 18, 73, 68, 65, 84, 120, 156, 99, 96, 68, 2, 76, 72, 128, 97, 104, 73, 0, 0, 111,
    8, 1, 33, 95, 237, 235, 225, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

/// The banner pack: `lanternkeeper` and `ember`.
static BANNER_PACK: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
    pack_archive::build_archive(
        BANNERS,
        "1.0.0",
        r#"cosmetic=true
[[banner]]
id=1
key="lanternkeeper"
name="Lanternkeeper"
frames="assets/lantern.png"
hold=12
[[banner]]
id=2
key="ember"
name="Ember"
frames="assets/lantern.png"
hold=12
"#,
        &[("assets/lantern.png", PNG)],
    )
});

/// The shop's pack, which the module is tied to.
static SHOP_PACK: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
    pack_archive::build_archive(
        "example.shop",
        "1.0.0",
        "",
        &[("assets/readme.txt", b"test shop pack")],
    )
});

fn global(script_kinds: &str) -> String {
    format!(
        "\
[Chat]
MessageReliable = 1
[Packs]
Optional = example.shop 1.0.0, example.banners 1.0.0
[Banners]
Packs = example.banners
MaxFrames = 5
[Grants]
ScriptKinds = {script_kinds}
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
"
    )
}

const ARENA: &str = "\
[Modules]
AttachModules = items
[Items]
Shop = 0
[Lua]
Modules = shop:example.shop probe
[Ledger.shop]
Items = cell frame
SpendPerPlayerHour = 5000
ItemsPerPlayerHour = 10
EarnPerPlayerHour = 5000
[shop]
Categories = Hull
";

/// `?g <pid> <kind> <item> [reason]`, `?t ...` and `?h <pid> <kind> <item>`
/// answer with what `grants.give`, `grants.take` and `grants.has` returned.
const PROBE: &str = r#"
local function show(...)
  local out = {}
  for i = 1, select('#', ...) do out[#out + 1] = tostring((select(i, ...))) end
  return table.concat(out, ' ')
end
local function call(f)
  return function(p, args)
    local pid, kind, item, reason = args:match('^(%d+) (%S+) (%S+) ?(.*)$')
    if reason == '' then reason = nil end
    server.message(p.pid, 'probe: ' .. show(f(tonumber(pid), kind, item, reason)))
  end
end
command.add('g', 'give', call(grants.give))
command.add('t', 'take', call(grants.take))
command.add('h', 'has', function(p, args)
  local pid, kind, item = args:match('^(%d+) (%S+) (%S+)$')
  server.message(p.pid, 'probe: ' .. show(grants.has(tonumber(pid), kind, item)))
end)
"#;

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

/// A zone with the shop example (as it is in `examples/lua/shop`) and the
/// probe, whose global.conf lists `script_kinds` in `[Grants] ScriptKinds`.
fn temp_zone(script_kinds: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("oss-lua-grants-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("conf/global.conf".into(), global(script_kinds).into_bytes()),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_shop = 1\ncmd_buy = 1\ncmd_sell = 1\ncmd_g = 1\ncmd_t = 1\ncmd_h = 1\n"
                .to_vec(),
        ),
        ("conf/staff.conf".into(), Vec::new()),
        ("arenas/(default)/arena.conf".into(), ARENA.into()),
        ("packs/example.shop-1.0.0.zip".into(), SHOP_PACK.clone()),
        ("packs/example.banners-1.0.0.zip".into(), BANNER_PACK.clone()),
        ("lua/probe/main.lua".into(), PROBE.into()),
    ];
    for f in [
        "main.lua",
        "module.toml",
        "scripts/bytes.lua",
        "scripts/catalog.lua",
    ] {
        let data = std::fs::read(example().join(f)).expect("example file");
        files.push((format!("lua/shop/{f}"), data));
    }
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        // grants before banners, which registers the banner kind with it
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.retain(|m| *m != "banners");
        modules.extend(["grants", "banners", "extension", "items", "lua"]);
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

    /// Logs in as `name` and enters the arena as a spectator.
    fn join(&mut self, name: &str) -> PlayerId {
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
        self.chat(p);
        p
    }

    fn leave(&mut self, p: PlayerId) {
        self.zone.handle_packet(p, &[c2s::kind::LEAVE_ARENA]);
        self.tick(5);
        core_mod::kick(&mut self.zone, p);
        self.tick(5);
    }

    /// Says `text` in public chat (a command if it starts with `?`); the
    /// chat lines `p` was sent.
    fn say(&mut self, p: PlayerId, text: &str) -> Vec<String> {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(3);
        self.chat(p)
    }

    fn chat(&mut self, p: PlayerId) -> Vec<String> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
            .map(|(d, _)| {
                String::from_utf8_lossy(&S2CChat::decode(&d).expect("chat").0.text).into_owned()
            })
            .collect()
    }

    /// The probe's answer to `text`.
    fn probe(&mut self, p: PlayerId, text: &str) -> String {
        let lines = self.say(p, text);
        lines
            .iter()
            .find_map(|l| l.strip_prefix("probe: ").map(str::to_owned))
            .unwrap_or_else(|| panic!("no probe answer to {text}: {lines:?}"))
    }

    /// The banner ids stored for `name` in the grant store.
    fn stored(&self, name: &str) -> Vec<u32> {
        grants::held_by_name(&self.zone, name, "banner").expect("grant store")
    }

    fn lantern(&self) -> u32 {
        grants::find(&self.zone, "banner", LANTERN).expect("the banner pack is installed")
    }
}

#[test]
fn the_shop_sells_a_banner_through_grants_give() {
    let dir = temp_zone("banner");
    let mut h = H::new(&dir);
    let p = h.join("Lamplighter");
    assert_eq!(items::money(&h.zone, p), Some(1000));
    let listed = h.say(p, "?shop");
    assert!(
        listed
            .iter()
            .any(|l| l == "Banner Lanternkeeper (lanternkeeper): buy 500."),
        "{listed:?}"
    );

    let got = h.say(p, "?buy lanternkeeper");
    assert_eq!(got, vec!["Bought the Lanternkeeper banner for 500."]);
    assert_eq!(h.stored("Lamplighter"), vec![h.lantern()], "in the store");
    assert_eq!(items::money(&h.zone, p), Some(500));
    // what the grant store holds is the zone's, so the banner module has it
    assert_eq!(grants::held(&h.zone, p, "banner"), vec![h.lantern()]);

    let again = h.say(p, "?buy lanternkeeper");
    assert_eq!(again, vec!["You have the Lanternkeeper banner already."]);
    assert_eq!(items::money(&h.zone, p), Some(500), "not charged twice");

    let sell = h.say(p, "?sell lanternkeeper");
    assert_eq!(sell, vec!["Banners can't be sold back."]);
    assert_eq!(h.stored("Lamplighter"), vec![h.lantern()]);
}

#[test]
fn without_script_kinds_the_shop_sells_no_banner_and_grants_are_not_allowed() {
    let dir = temp_zone("");
    let mut h = H::new(&dir);
    let p = h.join("Lamplighter");
    let listed = h.say(p, "?shop");
    assert!(
        !listed.iter().any(|l| l.starts_with("Banner ")),
        "{listed:?}"
    );
    let got = h.say(p, "?buy lanternkeeper");
    assert_eq!(
        got,
        vec!["There's no item called lanternkeeper. ?shop lists the items."]
    );
    assert_eq!(items::money(&h.zone, p), Some(1000));

    let pid = p.0;
    assert_eq!(
        h.probe(p, &format!("?g {pid} banner {LANTERN}")),
        "nil not_allowed"
    );
    assert_eq!(
        h.probe(p, &format!("?h {pid} banner {LANTERN}")),
        "nil not_allowed"
    );
    assert_eq!(
        h.probe(p, &format!("?t {pid} banner {LANTERN}")),
        "nil not_allowed"
    );
    assert!(h.stored("Lamplighter").is_empty(), "nothing stored");
}

#[test]
fn give_take_and_has_reach_the_grant_store_and_last_past_the_session() {
    let dir = temp_zone("banner");
    let mut h = H::new(&dir);
    let p = h.join("Wick");
    let pid = p.0;
    let id = h.lantern();

    assert_eq!(
        h.probe(p, &format!("?h {pid} banner lanternkeeper")),
        "false"
    );
    assert_eq!(
        h.probe(p, &format!("?g {pid} banner lanternkeeper event prize")),
        "true"
    );
    assert_eq!(h.stored("Wick"), vec![id]);
    assert_eq!(h.probe(p, &format!("?h {pid} banner {LANTERN}")), "true");
    assert_eq!(h.probe(p, &format!("?g {pid} banner {LANTERN}")), "false");
    // a kind ScriptKinds doesn't list, an unknown item, an unknown player
    assert_eq!(
        h.probe(p, &format!("?g {pid} skin anything")),
        "nil not_allowed"
    );
    assert_eq!(
        h.probe(p, &format!("?g {pid} banner example.banners/nope")),
        "nil unknown"
    );
    assert_eq!(
        h.probe(p, &format!("?g 999 banner {LANTERN}")),
        "nil unknown"
    );

    // a grant made elsewhere (staff, another module) is seen too
    let ember = grants::find(&h.zone, "banner", "example.banners/ember").expect("ember");
    grants::grant(&mut h.zone, "banner", "Wick", ember, "staff", "test").expect("granted");
    assert_eq!(h.probe(p, &format!("?h {pid} banner ember")), "true");

    // kept under the name: a later session has it
    h.leave(p);
    let p = h.join("Wick");
    let pid = p.0;
    assert_eq!(h.probe(p, &format!("?h {pid} banner {LANTERN}")), "true");
    assert_eq!(
        h.probe(p, &format!("?t {pid} banner {LANTERN} refund")),
        "true"
    );
    assert_eq!(h.stored("Wick"), vec![ember]);
    assert_eq!(grants::held(&h.zone, p, "banner"), vec![ember]);
    assert_eq!(h.probe(p, &format!("?t {pid} banner {LANTERN}")), "false");
    assert_eq!(h.probe(p, &format!("?h {pid} banner {LANTERN}")), "false");
}
