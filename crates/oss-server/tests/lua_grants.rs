//! `grants` (lua-server-api 0.11.0) in a zone: Lua modules give, take and
//! read grants in the zone's real grant store (`modules::grants`), limited
//! to global.conf's `[Grants] ScriptKinds`. The `shop` example
//! (`examples/lua/shop`) sells a banner of a banner pack with
//! `grants.give`, and a small module checks the three calls against the
//! store, with `ScriptKinds` set and empty: a banner pack's banners, a
//! pack's `rewards.toml` looks, titles and banners (`<pack>/<local id>`),
//! and the settings' skins and name effects (by name). Every name and price
//! in the zone is invented for the test.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::lua::host;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::{grants, items, pack_archive, packrewards, persist};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const BANNERS: &str = "example.banners";
const LANTERN: &str = "example.banners/lanternkeeper";

/// A pack's rewards: a look, a title and a banner, each `win`, and a second
/// banner whose local id is a banner pack banner's key.
const REWARDS_PACK: &str = "example.quest";
const REWARDS: &str = r#"
[[titles]]
id="win"
name="Champion"
[[looks]]
id="win"
name="Golden"
sheet=1
[[banners]]
id="win"
name="Laurel"
[[banners]]
id="ember"
name="Ember Reward"
"#;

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
[Skins]
Pack = example.zone
Skin2 = all, Rustwing
Skin3 = all, Twin
Skin4 = all, Twin
[NameEffects]
Effect1 = Sparkle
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

/// The Lua modules `ARENA` runs.
const MODULES: [&str; 2] = ["shop", "probe"];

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
        modules.extend([
            "grants",
            "banners",
            "extension",
            "shipvisual",
            "skins",
            "titles",
            "nameeffects",
            "items",
            "lua",
        ]);
        let mut zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        packrewards::register_pack_rewards(&mut zone, REWARDS_PACK, REWARDS).expect("rewards");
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
        self.running(p);
        self.chat(p)
    }

    /// Fails, saying why, if a module of `p`'s arena isn't running: a
    /// stopped module answers nothing, which would read as a wrong answer.
    fn running(&self, p: PlayerId) {
        let arena = self
            .zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("in an arena");
        for module in MODULES {
            let state = host::module_state(&self.zone, arena, module);
            if state.as_ref().is_some_and(|s| s.running) {
                continue;
            }
            let log: Vec<String> = host::module_log(&self.zone, arena, module)
                .into_iter()
                .map(|l| l.text)
                .collect();
            panic!("module {module} isn't running: {state:?}; its log: {log:?}");
        }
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
        self.stored_of(name, "banner")
    }

    /// The ids of `kind` stored for `name` in the grant store.
    fn stored_of(&self, name: &str, kind: &str) -> Vec<u32> {
        grants::held_by_name(&self.zone, name, kind).expect("grant store")
    }

    /// The id of `kind` listed under `name`.
    fn listed(&self, kind: &str, name: &str) -> u32 {
        grants::items(&self.zone, kind)
            .into_iter()
            .find(|l| l.name == name)
            .unwrap_or_else(|| panic!("{kind} {name} not listed"))
            .id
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

/// Each kind names its items as a module calls them: what a pack brings as
/// `<pack>/<local id>` (a banner pack's banners also by bare key), the
/// settings' skins and name effects by name.
#[test]
fn every_kind_lists_its_items_by_the_names_modules_use() {
    let dir = temp_zone("banner");
    let h = H::new(&dir);
    let names = |kind: &str| -> Vec<(String, bool)> {
        let mut v: Vec<(String, bool)> = grants::items(&h.zone, kind)
            .into_iter()
            .map(|l| (l.name, l.by_key))
            .collect();
        v.sort();
        v
    };
    let own = |n: &str, by_key: bool| (n.to_owned(), by_key);
    assert_eq!(
        names("banner"),
        vec![
            own("example.banners/ember", true),
            own(LANTERN, true),
            own("example.quest/ember", false),
            own("example.quest/win", false),
        ]
    );
    assert_eq!(
        names("skin"),
        vec![
            own("Rustwing", false),
            own("Twin", false),
            own("Twin", false),
            own("example.quest/win", false),
        ]
    );
    assert_eq!(names("title"), vec![own("example.quest/win", false)]);
    assert_eq!(names("name-effect"), vec![own("Sparkle", false)]);
    // each listed id is one the kind knows: what ?grant would give
    for kind in ["banner", "skin", "title", "name-effect"] {
        for l in grants::items(&h.zone, kind) {
            assert!(
                grants::find(&h.zone, kind, &l.id.to_string()).is_some()
                    || grants::find(&h.zone, kind, &l.name).is_some(),
                "{kind} {}",
                l.name
            );
        }
    }
}

#[test]
fn pack_looks_titles_and_settings_skins_are_given_by_their_names() {
    let dir = temp_zone("banner skin title name-effect");
    let mut h = H::new(&dir);
    let p = h.join("Gilder");
    let pid = p.0;
    let look = h.listed("skin", "example.quest/win");
    let title = h.listed("title", "example.quest/win");
    let rust = h.listed("skin", "Rustwing");
    let sparkle = h.listed("name-effect", "Sparkle");

    assert_eq!(
        h.probe(p, &format!("?g {pid} skin example.quest/win")),
        "true"
    );
    assert_eq!(
        h.probe(p, &format!("?g {pid} title example.quest/win")),
        "true"
    );
    // a pack look is not named by its display name
    assert_eq!(h.probe(p, &format!("?g {pid} skin golden")), "nil unknown");
    assert_eq!(
        h.probe(p, &format!("?h {pid} skin example.quest/win")),
        "true"
    );
    let mut skins = h.stored_of("Gilder", "skin");
    skins.sort_unstable();
    assert_eq!(skins, vec![look]);
    assert_eq!(h.stored_of("Gilder", "title"), vec![title]);
    // the look is the zone's: the skins module's cache has it
    assert_eq!(grants::held(&h.zone, p, "skin"), vec![look]);
    assert_eq!(grants::held(&h.zone, p, "title"), vec![title]);

    // a settings skin and a name effect by name, case ignored
    assert_eq!(h.probe(p, &format!("?g {pid} skin rustwing")), "true");
    let mut skins = h.stored_of("Gilder", "skin");
    skins.sort_unstable();
    let mut want = vec![look, rust];
    want.sort_unstable();
    assert_eq!(skins, want);
    let lua = format!("?g {pid} name-effect sparkle");
    assert_eq!(h.probe(p, &lua), "true");
    assert_eq!(h.stored_of("Gilder", "name-effect"), vec![sparkle]);
    // a name two skins have names neither
    assert_eq!(h.probe(p, &format!("?g {pid} skin Twin")), "nil unknown");

    // a bare key names a banner pack's banner only: `win` is a reward's
    assert_eq!(h.probe(p, &format!("?g {pid} banner win")), "nil unknown");
    // `ember` is a banner pack's key and a reward's local id: the banner
    // pack's is the only one a bare key may name
    let ember = h.listed("banner", "example.banners/ember");
    assert_eq!(h.probe(p, &format!("?g {pid} banner ember")), "true");
    assert_eq!(h.stored("Gilder"), vec![ember]);
}

/// A change is written to the store during the call, so a write that fails
/// answers `failed`, changes nothing, and the shop refunds the price.
#[test]
fn a_change_the_store_cannot_write_answers_failed_and_the_shop_refunds() {
    let dir = temp_zone("banner");
    let mut h = H::new(&dir);
    let p = h.join("Lamplighter");
    let pid = p.0;
    persist::with_db(&h.zone, |db| {
        db.execute_batch("ALTER TABLE grants RENAME TO grants_away")
    })
    .expect("persist")
    .expect("renamed");
    assert_eq!(
        h.probe(p, &format!("?g {pid} banner {LANTERN}")),
        "nil failed"
    );
    assert_eq!(h.probe(p, &format!("?h {pid} banner {LANTERN}")), "false");
    assert!(grants::held(&h.zone, p, "banner").is_empty());
    let got = h.say(p, "?buy lanternkeeper");
    assert_eq!(
        got,
        vec!["The banner couldn't be given (failed). Your money was refunded."]
    );
    assert_eq!(items::money(&h.zone, p), Some(1000));
}
