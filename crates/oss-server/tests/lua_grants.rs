//! `grants` in a zone (lua-server-api 0.11): a module gives, takes and reads
//! the banners `[Grants] ScriptKinds` lists, the zone keeps them under the
//! player's name, and a kind it doesn't list is not allowed at all.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::{grants, pack_archive};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

// Indexed PNG with a black colour table, as `banner_seq` uses.
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 24, 0, 0, 0, 8, 8, 3, 0,
    0, 0, 212, 127, 207, 81, 0, 0, 0, 9, 80, 76, 84, 69, 0, 0, 0, 0, 0, 0, 0, 0, 0, 131, 99, 233,
    192, 0, 0, 0, 18, 73, 68, 65, 84, 120, 156, 99, 96, 68, 2, 76, 72, 128, 97, 104, 73, 0, 0, 111,
    8, 1, 33, 95, 237, 235, 225, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

/// The zone's banner packs: `ember` is in both, so its bare key is unknown.
static FLAGS: LazyLock<Vec<u8>> = LazyLock::new(|| {
    pack_archive::build_archive(
        "example.flags",
        "1.0.0",
        r#"cosmetic=true
[[banner]]
id=7
key="wave"
name="Wave"
frames="assets/wave.png"
hold=12
[[banner]]
id=9
key="ember"
name="Ember"
frames="assets/wave.png"
hold=12
"#,
        &[("assets/wave.png", PNG)],
    )
});
static MINE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    pack_archive::build_archive(
        "example.mine",
        "1.0.0",
        r#"cosmetic=true
[[banner]]
id=3
key="ember"
name="Mine"
frames="assets/wave.png"
hold=12
"#,
        &[("assets/wave.png", PNG)],
    )
});

/// The module under test: `?gtest <give|take|has> <item>`.
const MODULE: &str = r#"
command.add('gtest', 'grants under test', function(p, args)
  local op, item = (args or ''):match('^(%S+)%s+(%S+)$')
  if not op then
    server.message(p.pid, 'usage')
    return
  end
  local ok, code
  if op == 'give' then
    ok, code = grants.give(p.pid, 'banner', item, 'test')
  elseif op == 'take' then
    ok, code = grants.take(p.pid, 'banner', item)
  else
    ok, code = grants.has(p.pid, 'banner', item)
  end
  server.message(p.pid, tostring(ok) .. ' ' .. tostring(code))
end)
"#;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A zone whose default arena runs `MODULE`, with `[Grants] ScriptKinds`
/// set to `kinds`.
fn temp_zone(kinds: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("oss-lua-grants-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            format!(
                "[Chat]\nMessageReliable = 1\n\
                 [Packs]\nOptional = example.flags 1.0.0, example.mine 1.0.0\n\
                 [Banners]\nPacks = example.flags example.mine\nMaxFrames = 5\n\
                 [Grants]\nScriptKinds = {kinds}\n"
            )
            .into_bytes(),
        ),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_go = 1\ncmd_gtest = 1\n".to_vec(),
        ),
        ("conf/staff.conf".into(), Vec::new()),
        (
            "arenas/(default)/arena.conf".into(),
            b"[Lua]\nModules = gtest\n[Banners]\nChat = 0\n".to_vec(),
        ),
        ("packs/example.flags-1.0.0.zip".into(), FLAGS.to_vec()),
        ("packs/example.mine-1.0.0.zip".into(), MINE.to_vec()),
        ("lua/gtest/main.lua".into(), MODULE.as_bytes().to_vec()),
    ];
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
        // `banners` reads its sequences only once `grants` is loaded, so the
        // two go in that order, as the zone's own module list has them
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.retain(|m| *m != "banners");
        modules.extend(["grants", "banners", "extension", "lua"]);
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
            arena: FixedStr::new(b""),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        p
    }

    fn ask(&mut self, p: PlayerId, args: &str) -> Vec<String> {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: format!("?gtest {args}").into_bytes(),
        })
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
            .map(|(d, _)| {
                let c = S2CChat::decode(&d).expect("chat").0;
                String::from_utf8_lossy(&c.text).into_owned()
            })
            .collect()
    }

    /// The banners `p` holds, by ref.
    fn held(&self, p: PlayerId) -> Vec<String> {
        grants::held(&self.zone, p, "banner")
            .iter()
            .map(|&id| grants::describe(&self.zone, "banner", id).expect("a banner of the zone"))
            .collect()
    }
}

/// A banner the zone lists is given and taken, and stays in the zone.
#[test]
fn a_listed_banner_is_given_and_taken() {
    let dir = temp_zone("banner");
    let mut h = H::new(&dir);
    let p = h.join("pilot-one");
    assert_eq!(h.ask(p, "has wave"), ["false nil"]);
    assert_eq!(h.ask(p, "give wave"), ["true nil"]);
    assert_eq!(h.held(p), ["example.flags/wave"]);
    // given twice changes nothing, and reading sees it
    assert_eq!(h.ask(p, "give wave"), ["false nil"]);
    assert_eq!(h.ask(p, "has wave"), ["true nil"]);
    assert_eq!(h.ask(p, "take wave"), ["true nil"]);
    assert!(h.held(p).is_empty());
    assert_eq!(h.ask(p, "take wave"), ["false nil"]);
}

/// A full ref names one banner however many packs share its key.
#[test]
fn a_full_ref_names_the_banner() {
    let dir = temp_zone("banner");
    let mut h = H::new(&dir);
    let p = h.join("pilot-one");
    // the bare key two packs have is unknown
    assert_eq!(h.ask(p, "give ember"), ["nil unknown"]);
    assert!(h.held(p).is_empty());
    assert_eq!(h.ask(p, "give example.flags/ember"), ["true nil"]);
    assert_eq!(h.held(p), ["example.flags/ember"]);
    assert_eq!(h.ask(p, "give example.mine/ember"), ["true nil"]);
    assert_eq!(h.held(p), ["example.flags/ember", "example.mine/ember"]);
}

/// A kind `[Grants] ScriptKinds` doesn't list is not allowed, for reads too.
#[test]
fn a_kind_the_zone_does_not_list_is_not_allowed() {
    let dir = temp_zone("");
    let mut h = H::new(&dir);
    let p = h.join("pilot-one");
    assert_eq!(h.ask(p, "give wave"), ["nil not_allowed"]);
    assert_eq!(h.ask(p, "take wave"), ["nil not_allowed"]);
    assert_eq!(h.ask(p, "has wave"), ["nil not_allowed"]);
    assert!(h.held(p).is_empty());
}

/// A banner the zone doesn't have is unknown, however the kind is listed.
#[test]
fn a_banner_the_zone_does_not_have_is_unknown() {
    let dir = temp_zone("banner");
    let mut h = H::new(&dir);
    let p = h.join("pilot-one");
    assert_eq!(h.ask(p, "give example.flags/nope"), ["nil unknown"]);
    assert_eq!(h.ask(p, "has nope"), ["nil unknown"]);
    assert!(h.held(p).is_empty());
}

/// `give` to a bot is refused; `has` answers false for one.
#[test]
fn a_bot_is_refused() {
    let dir = temp_zone("banner");
    let mut h = H::new(&dir);
    let p = h.join("bot-one");
    h.zone.players.get_mut(p).expect("slot").kind = ClientKind::Fake;
    h.tick(2);
    assert_eq!(h.ask(p, "give wave"), ["nil bot"]);
    assert!(h.held(p).is_empty());
}
