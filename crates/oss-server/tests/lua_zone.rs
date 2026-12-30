//! The `lua` module in a zone: modules start with their arena, hear players
//! enter, answer pack `DATA`, decide ship changes, keep saved data across a
//! restart, keep running through a failed reload, and are stopped, not the
//! zone, when they run away.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login, SetShip};
use oss_proto::common::chat_type;
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::capman::Capabilities as CapMan;
use oss_server::modules::core as core_mod;
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

/// An invented pack archive, one the zone's pack checks take.
static ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(PACK, "1.0.0", "", &[]));
const PACK: &str = "example.echo";
/// The default game HUD pack, with its own invented archive (an empty zip
/// whose end record carries a one-byte comment).
const HUD_PACK: &str = "foundation.round-hud";
/// An invented pack archive, one the zone's pack checks take.
static HUD_ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(HUD_PACK, "1.0.0", "", &[]));

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A zone whose default arena runs `modules`, each `(name, main.lua)`, with
/// `setting` as its `[Lua] Modules`.
fn temp_zone(setting: &str, modules: &[(&str, &str)]) -> TempDir {
    temp_zone_with(setting, "", modules)
}

/// [`temp_zone`] with more lines for the arena's configuration.
fn temp_zone_with(setting: &str, arena_conf: &str, modules: &[(&str, &str)]) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-lua-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let arena = format!("[Lua]\nModules = {setting}\n{arena_conf}");
    let global = format!(
        "[Chat]\nMessageReliable = 1\n[Packs]\nOptional = {PACK} 1.0.0, {HUD_PACK} 1.0.0\n"
    );
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("conf/global.conf".into(), global.into_bytes()),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_luareload = 1\ncmd_luastatus = 1\ncmd_jointeam = 1\ncmd_ping = 1\ncmd_grab = 1\ncmd_lose = 1\ncmd_setup = 1\ncmd_hud = 1\ncmd_spin = 1\n"
                .to_vec(),
        ),
        ("conf/staff.conf".into(), Vec::new()),
        ("arenas/(default)/arena.conf".into(), arena.into_bytes()),
        (format!("packs/{PACK}-1.0.0.zip"), ARCHIVE.to_vec()),
        (format!("packs/{HUD_PACK}-1.0.0.zip"), HUD_ARCHIVE.to_vec()),
    ];
    for (name, src) in modules {
        files.push((format!("lua/{name}/main.lua"), src.as_bytes().to_vec()));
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

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        Self::with_modules(dir, &[])
    }

    /// [`H::new`], with `extra` modules loaded too.
    fn with_modules(dir: &TempDir, extra: &[&str]) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "lua"]);
        modules.extend(extra);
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

    /// `p` reports its position at tile `x_tile`, `y_tile`.
    fn at(&mut self, p: PlayerId, x_tile: i16, y_tile: i16) {
        let pos = oss_proto::position::C2SPosition {
            time: self.t as u32 + 1,
            x: x_tile * 16,
            y: y_tile * 16,
            ..Default::default()
        };
        let mut buf = Vec::new();
        pos.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(1);
    }

    fn leave(&mut self, p: PlayerId) {
        let mut buf = Vec::new();
        c2s::LeaveArena {}.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    fn join(&mut self, name: &str, packed: bool) -> PlayerId {
        let packs: &[(&str, &[u8])] = &[(PACK, &ARCHIVE[..])];
        self.join_with(name, packed.then_some(packs), None)
    }

    /// Joins `arena` (the default one if `None`); with `packs`, after the
    /// extension handshake saying it holds those `(id, archive)` packs.
    fn join_with(
        &mut self,
        name: &str,
        packs: Option<&[(&str, &[u8])]>,
        arena: Option<&str>,
    ) -> PlayerId {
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
        if let Some(packs) = packs {
            let caps = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities::default(),
                packs: packs
                    .iter()
                    .map(|(id, zip)| PackEntry {
                        id: (*id).into(),
                        version: [1, 0, 0],
                        sha256: sha256(zip),
                    })
                    .collect(),
            }));
            let bytes = caps.encode(Via::DATAGRAM).expect("encode");
            self.zone.handle_packet(p, &bytes);
            self.tick(2);
        }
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
        p
    }

    /// `p` asks for the archive `zip` and so comes to hold it.
    fn want_pack(&mut self, p: PlayerId, zip: &[u8]) {
        let f = Frame::control(Message::PackWant {
            sha256: sha256(zip),
        });
        self.zone
            .handle_packet(p, &f.encode(Via::DATAGRAM).expect("encode"));
        self.tick(1);
    }

    fn chat(&mut self, p: PlayerId, text: &str) {
        self.chat_kind(p, chat_type::PUBLIC, 0, text);
    }

    /// Chat of `kind`; `pid` is the target player for an enemy-freq message.
    fn chat_kind(&mut self, p: PlayerId, kind: u8, pid: i16, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind,
            sound: 0,
            pid,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    fn data(&mut self, p: PlayerId, payload: &[u8]) {
        let f = Frame::data(0, payload.to_vec());
        self.zone
            .handle_packet(p, &f.encode(Via::DATAGRAM).expect("encode"));
        self.tick(2);
    }

    fn set_ship(&mut self, p: PlayerId, ship: u8) {
        let mut buf = Vec::new();
        SetShip { ship }.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    /// Chat texts and pack `DATA` payloads `p` was sent since the last call.
    fn take(&mut self, p: PlayerId) -> (Vec<String>, Vec<Vec<u8>>) {
        let mut texts = Vec::new();
        let mut data = Vec::new();
        for (d, _) in self.lo.take(p) {
            if d.first() == Some(&ext::TYPE) {
                if let Ok(f) = Frame::decode(&d, Via::DATAGRAM)
                    && let Message::Data(payload) = f.message
                {
                    data.push(payload);
                }
            } else if d.first() == Some(&s2c::kind::CHAT) {
                let c = S2CChat::decode(&d).expect("chat").0;
                texts.push(String::from_utf8_lossy(&c.text).into_owned());
            }
        }
        (texts, data)
    }

    fn texts(&mut self, p: PlayerId) -> Vec<String> {
        self.take(p).0
    }

    /// The chat lines `p` was sent, with their sound bytes.
    fn chats(&mut self, p: PlayerId) -> Vec<(String, u8)> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
            .map(|(d, _)| {
                let c = S2CChat::decode(&d).expect("chat").0;
                (String::from_utf8_lossy(&c.text).into_owned(), c.sound)
            })
            .collect()
    }

    /// The first byte of every packet `p` was sent since the last call.
    fn kinds(&mut self, p: PlayerId) -> Vec<u8> {
        self.lo
            .take(p)
            .into_iter()
            .filter_map(|(d, _)| d.first().copied())
            .collect()
    }

    fn player(&self, p: PlayerId) -> &oss_server::player::Player {
        self.zone.players.get(p).expect("player")
    }

    fn arena(&self) -> oss_server::arena::ArenaId {
        self.zone.arenas.ids().first().copied().expect("arena")
    }
}

#[test]
fn a_module_greets_a_player_entering_its_arena() {
    let dir = temp_zone(
        "greet",
        &[(
            "greet",
            "on('player.enter', function(p) server.message(p.pid, 'Welcome, ' .. p.name) end)",
        )],
    );
    let mut h = H::new(&dir);
    let p = h.join("alpha-tester", false);
    assert!(h.texts(p).iter().any(|t| t == "Welcome, alpha-tester"));
}

#[test]
fn a_module_tied_to_a_pack_answers_its_data_and_only_holders_get_it() {
    let dir = temp_zone(
        &format!("echo:{PACK}"),
        &[(
            "echo",
            "on('ext.data', function(p, payload) server.send('arena', string.char(#payload) .. payload) end)",
        )],
    );
    let mut h = H::new(&dir);
    let alpha = h.join("alpha-tester", true);
    let classic = h.join("classic-pilot", false);
    h.take(alpha);
    h.take(classic);
    h.data(alpha, b"hi");
    assert_eq!(h.take(alpha).1, vec![b"\x02hi".to_vec()]);
    assert!(h.take(classic).1.is_empty());
}

#[test]
fn a_module_without_a_pack_sends_nothing() {
    let dir = temp_zone(
        "loud",
        &[(
            "loud",
            "on('player.enter', function(p) server.send(p.pid, 'x') end)",
        )],
    );
    let mut h = H::new(&dir);
    let p = h.join("alpha-tester", true);
    assert!(h.take(p).1.is_empty());
}

#[test]
fn a_ship_change_request_can_be_denied() {
    let dir = temp_zone(
        "ships",
        &[(
            "ships",
            "on('ship_change.request', function(p, ship) return ship ~= 2 end)",
        )],
    );
    let mut h = H::new(&dir);
    let p = h.join("alpha-tester", false);
    h.set_ship(p, 2);
    assert_eq!(
        h.zone.players.get(p).expect("player").ship.0,
        8,
        "ship 2 is refused"
    );
    h.set_ship(p, 1);
    assert_eq!(
        h.zone.players.get(p).expect("player").ship.0,
        1,
        "ship 1 is allowed"
    );
}

#[test]
fn chat_reaches_a_module_but_commands_do_not() {
    let dir = temp_zone(
        "ears",
        &[(
            "ears",
            "on('chat.message', function(p, kind, text) server.arena_message(kind .. ': ' .. text) end)",
        )],
    );
    let mut h = H::new(&dir);
    let p = h.join("alpha-tester", false);
    h.take(p);
    h.chat(p, "hello all");
    h.chat(p, "?luastatus");
    let texts = h.texts(p);
    assert!(texts.iter().any(|t| t == "public: hello all"), "{texts:?}");
    assert!(!texts.iter().any(|t| t.contains("?luastatus")), "{texts:?}");
}

#[test]
fn team_and_other_freq_chat_reach_a_module_with_their_kind() {
    let dir = temp_zone(
        "ears",
        &[(
            "ears",
            "on('chat.message', function(p, kind, text, freq) server.arena_message(kind .. ' ' .. tostring(freq) .. ': ' .. text) end)",
        )],
    );
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    let b = h.join("beta-tester", false);
    oss_server::modules::game::set_freq(&mut h.zone, a, 3);
    oss_server::modules::game::set_freq(&mut h.zone, b, 5);
    h.tick(2);
    h.take(a);
    h.chat_kind(a, chat_type::FREQ, 0, "to my team");
    h.chat_kind(a, chat_type::ENEMY_FREQ, b.0 as i16, "to yours");
    let texts = h.texts(a);
    assert!(texts.iter().any(|t| t == "team 3: to my team"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "freq 5: to yours"), "{texts:?}");
}

/// Private, remote private, channel and staff chat, and chat the player's
/// chat mask drops, never reach a module's `chat.message` (lua-server-api
/// 0.2.0); public chat after the mask is lifted does. The private, remote
/// private and staff lines do reach beta, so none of them is left out only
/// because it went nowhere.
#[test]
fn private_remote_channel_and_muted_chat_never_reach_a_module() {
    let dir = temp_zone(
        "ears",
        &[(
            "ears",
            "on('chat.message', function(p, kind, text) server.arena_message('heard ' .. kind .. ': ' .. text) end)",
        )],
    );
    // everyone may send staff chat and see it: alpha sends, beta sees
    let groups = std::fs::read_to_string(dir.0.join("conf/groupdef.conf")).expect("groupdef");
    let groups = groups.replacen(
        "[default]\n",
        "[default]\nsendmodchat = 1\nseemodchat = 1\n",
        1,
    );
    std::fs::write(dir.0.join("conf/groupdef.conf"), groups).expect("write");
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    let b = h.join("beta-tester", false);
    h.take(a);
    h.take(b);
    h.chat_kind(a, chat_type::PRIVATE, b.0 as i16, "just to beta");
    h.chat_kind(a, chat_type::REMOTE_PRIVATE, 0, ":beta-tester:from afar");
    h.chat_kind(a, chat_type::CHANNEL, 0, "1;on a channel");
    // public chat beginning with a backslash, from a player who may send
    // staff chat, is staff chat
    h.chat(a, "\\for staff only");
    let mask = 1 << oss_server::modules::chat::mask_type::PUB;
    oss_server::modules::chat::set_player_chat_mask(&mut h.zone, a, mask, 0);
    h.chat(a, "while muted");
    oss_server::modules::chat::set_player_chat_mask(&mut h.zone, a, 0, 0);
    h.chat(a, "unmuted");
    let texts = h.texts(b);
    let heard: Vec<&String> = texts.iter().filter(|t| t.starts_with("heard ")).collect();
    assert_eq!(heard, ["heard public: unmuted"], "{texts:?}");
    assert!(
        texts.iter().any(|t| t.contains("just to beta")),
        "the private message was delivered: {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("from afar")),
        "the remote private message was delivered: {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t == "alpha-tester> for staff only"),
        "the staff chat was delivered: {texts:?}"
    );
}

#[test]
fn saved_data_survives_a_restart() {
    let src = "on('player.enter', function(p)\n  local n = tonumber(store.get('visits') or '0') + 1\n  store.set('visits', tostring(n))\n  server.message(p.pid, 'visit ' .. n)\nend)";
    let dir = temp_zone("count", &[("count", src)]);
    {
        let mut h = H::new(&dir);
        let p = h.join("alpha-tester", false);
        assert!(h.texts(p).iter().any(|t| t == "visit 1"));
        h.tick(200);
    }
    let mut h = H::new(&dir);
    let p = h.join("alpha-tester", false);
    assert!(h.texts(p).iter().any(|t| t == "visit 2"));
}

#[test]
fn a_failed_reload_keeps_the_running_version() {
    let dir = temp_zone(
        "greet",
        &[(
            "greet",
            "on('player.enter', function(p) server.message(p.pid, 'v1') end)",
        )],
    );
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    assert!(h.texts(a).iter().any(|t| t == "v1"));
    std::fs::write(dir.0.join("lua/greet/main.lua"), "this is not lua (").expect("write");
    h.chat(a, "?luareload");
    let b = h.join("beta-tester", false);
    assert!(
        h.texts(b).iter().any(|t| t == "v1"),
        "the old version still runs"
    );
    h.chat(a, "?luastatus");
    let status = h.texts(a);
    assert!(
        status
            .iter()
            .any(|t| t.starts_with("greet [no pack]: running")),
        "{status:?}"
    );
    assert!(status.iter().any(|t| t.contains("syntax")), "{status:?}");

    std::fs::write(
        dir.0.join("lua/greet/main.lua"),
        "on('player.enter', function(p) server.message(p.pid, 'v2') end)",
    )
    .expect("write");
    h.chat(a, "?luareload greet");
    let c = h.join("gamma-tester", false);
    assert!(h.texts(c).iter().any(|t| t == "v2"));
}

#[test]
fn a_runaway_module_is_stopped_and_the_zone_keeps_going() {
    let dir = temp_zone(
        "spin greet",
        &[
            (
                "spin",
                "on('player.enter', function() while true do end end)",
            ),
            (
                "greet",
                "on('player.enter', function(p) server.message(p.pid, 'hi ' .. p.name) end)",
            ),
        ],
    );
    let mut h = H::new(&dir);
    let mut last = None;
    for name in ["pilot-one", "pilot-two", "pilot-three", "pilot-four"] {
        let p = h.join(name, false);
        assert!(
            h.texts(p).iter().any(|t| *t == format!("hi {name}")),
            "other modules keep running"
        );
        last = Some(p);
    }
    let p = last.expect("a player");
    h.chat(p, "?luastatus");
    let status = h.texts(p);
    assert!(
        status
            .iter()
            .any(|t| t.starts_with("spin [no pack]: stopped (budget)")),
        "{status:?}"
    );
    assert!(
        status
            .iter()
            .any(|t| t.starts_with("greet [no pack]: running")),
        "{status:?}"
    );
}

#[test]
fn modules_setting_parses_names_and_packs() {
    use oss_server::lua::host::parse_modules;
    let m = parse_modules("ctf, hud:example.hud  Bad! x: y:BAD");
    assert_eq!(m.get("ctf"), Some(&None));
    assert_eq!(m.get("hud"), Some(&Some("example.hud".to_owned())));
    assert!(!m.contains_key("bad!"));
    assert_eq!(m.len(), 2, "{m:?}");
}

/// A module that announces what it hears in the arena.
const NOTICES: &str = "\
on('player.ship', function(p, old) server.arena_message('ship ' .. old .. '>' .. p.ship) end)
on('player.freq', function(p, old) server.arena_message('freq ' .. old .. '>' .. p.freq) end)
on('player.spawn', function(p) server.arena_message('spawn ' .. p.name) end)
on('flag.pickup', function(p, f) server.arena_message('pickup ' .. f.id .. ' by ' .. f.carrier) end)
";

#[test]
fn ship_freq_and_spawn_reach_a_module() {
    let dir = temp_zone("notices", &[("notices", NOTICES)]);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    h.take(a);
    h.set_ship(a, 1);
    let texts = h.texts(a);
    assert!(texts.iter().any(|t| t == "ship 8>1"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "spawn alpha-tester"), "{texts:?}");
    let freq = h.player(a).freq;
    oss_server::modules::game::set_freq(&mut h.zone, a, 7);
    h.tick(2);
    let texts = h.texts(a);
    assert!(
        texts.iter().any(|t| *t == format!("freq {freq}>7")),
        "{texts:?}"
    );
}

#[test]
fn a_player_spawns_again_after_the_enter_delay() {
    let dir = temp_zone_with(
        "notices",
        "[Kill]\nEnterDelay = 50\n",
        &[("notices", NOTICES)],
    );
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    let b = h.join("beta-tester", false);
    h.set_ship(a, 1);
    h.set_ship(b, 2);
    h.take(a);
    let arena = h.arena();
    h.zone.fire(&oss_server::modules::game::Kill {
        arena,
        killer: b,
        killed: a,
        bounty: 5,
        flags: 0,
        points: std::cell::Cell::new(0),
        green: std::cell::Cell::new(0),
    });
    h.tick(10);
    assert!(!h.texts(a).iter().any(|t| t.starts_with("spawn")));
    h.tick(50);
    let texts = h.texts(a);
    assert!(texts.iter().any(|t| t == "spawn alpha-tester"), "{texts:?}");
}

#[test]
fn a_module_command_changes_the_game() {
    let src = "\
command.add('jointeam', 'Joins team 5 in a Javelin', function(p, args)
  local me = server.player(p.pid)
  player.set_freq(p.pid, 5)
  player.set_ship(p.pid, 1)
  score.add(p.pid, 7)
  player.warp(p.pid, 1600, 3200)
  player.prize(p.pid, 13, 2)
  player.reset(p.pid)
  server.message(p.pid, 'went from ' .. me.x .. ',' .. me.y .. ' ' .. tostring(me.alive) .. ' ' .. config.get('greeting'))
end)";
    let dir = temp_zone_with("teams", "[teams]\nGreeting = hello\n", &[("teams", src)]);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    h.take(a);
    h.chat(a, "?jointeam");
    assert_eq!(h.player(a).freq, 5);
    assert_eq!(h.player(a).ship.0, 1);
    assert_eq!(h.player(a).score.flag_points, 7);
    let kinds = h.kinds(a);
    for k in [
        s2c::kind::WARP_TO,
        s2c::kind::PRIZE_RECEIVE,
        s2c::kind::SHIP_RESET,
    ] {
        assert!(kinds.contains(&k), "{k:#x} not in {kinds:?}");
    }
    h.chat(a, "?jointeam");
    let texts = h.texts(a);
    assert!(
        texts.iter().any(|t| t == "went from 0,0 true hello"),
        "{texts:?}"
    );
}

/// lua-server-api 0.12.0 in the zone: `player.level` and `player.has` read
/// capman's groups, and a command with a level runs, and is listed in
/// command discovery, only for players at that level or above.
#[test]
fn a_levelled_module_command_is_for_staff_only() {
    let src = "\
command.add('call', 'Calls the match', function(p)
  server.message(p.pid, 'called ' .. player.level(p.pid) .. ' ' .. tostring(player.has(p.pid, 'cmd_warn')))
end, 'mod')
command.add('ping', '', function(p)
  server.message(p.pid, 'pong ' .. player.level(p.pid) .. ' ' .. tostring(player.has(p.pid, 'cmd_warn')))
end)";
    let dir = temp_zone("staff", &[("staff", src)]);
    std::fs::write(
        dir.0.join("conf/groupdef.conf"),
        "[default]\ncmd_call = 1\ncmd_ping = 1\n[mod]\ncmd_call = 1\ncmd_ping = 1\ncmd_warn = 1\n",
    )
    .expect("write");
    // a staff group counts only for a name that logged in with its password
    let hash = oss_server::modules::auth_file::hash_password("beta-tester", "x");
    std::fs::write(
        dir.0.join("conf/passwd.conf"),
        format!(
            "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[users]\nbeta-tester = {hash}\n"
        ),
    )
    .expect("write");
    std::fs::write(
        dir.0.join("conf/staff.conf"),
        "[(global)]\nbeta-tester = mod\n",
    )
    .expect("write");
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    let b = h.join("beta-tester", false);
    h.take(a);
    h.take(b);

    h.chat(a, "?ping");
    assert_eq!(h.texts(a), vec!["pong default false".to_owned()]);
    h.chat(b, "?ping");
    assert_eq!(h.texts(b), vec!["pong mod true".to_owned()]);

    h.chat(a, "?call");
    let texts = h.texts(a);
    assert!(!texts.iter().any(|t| t.starts_with("called")), "{texts:?}");
    h.chat(b, "?call");
    assert_eq!(h.texts(b), vec!["called mod true".to_owned()]);

    let listed = |h: &mut H, p| -> Vec<String> {
        oss_server::modules::cmdlist::list_for(&mut h.zone, p)
            .into_iter()
            .map(|c| c.name)
            .collect()
    };
    let for_a = listed(&mut h, a);
    assert!(for_a.contains(&"ping".to_owned()), "{for_a:?}");
    assert!(!for_a.contains(&"call".to_owned()), "{for_a:?}");
    let for_b = listed(&mut h, b);
    assert!(for_b.contains(&"call".to_owned()), "{for_b:?}");
}

/// lua-server-api 0.13.0 in the zone, by the groups capman counts: the
/// staff list's entry for the base name, an active record's owner and
/// co-mod in a numbered copy of its arena (their groups and its grant, here
/// with `arenaowner` and `arenacomod` defined without arena capabilities),
/// and a session group from `?grplogin` mid-session, which replaces the
/// others for `player.level`, `player.has`, the command level, command
/// discovery and `?help`.
#[test]
fn staff_levels_follow_the_groups_capman_counts() {
    let src = "\
command.add('call', 'Calls the match', function(p)
  server.message(p.pid, 'called')
end, 'mod')
command.add('judge', '', function(p)
  server.message(p.pid, 'judged')
end, 'smod')
command.add('ping', '', function(p)
  server.message(p.pid, 'pong ' .. player.level(p.pid) .. ' '
    .. tostring(player.has(p.pid, 'arena_settings')) .. ' '
    .. tostring(player.has(p.pid, 'cmd_warn')))
end)";
    let dir = temp_zone("staff", &[("staff", src)]);
    let w = |p: &str, data: String| {
        let path = dir.0.join(p);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, data).expect("write");
    };
    let cmds =
        "cmd_go = 1\ncmd_call = 1\ncmd_judge = 1\ncmd_ping = 1\ncmd_help = 1\ncmd_grplogin = 1\n";
    w(
        "conf/groupdef.conf",
        format!(
            "[default]\n{cmds}[mod]\n{cmds}cmd_warn = 1\n[smod]\n{cmds}cmd_warn = 1\n\
             [arenaowner]\n{cmds}[arenacomod]\n{cmds}"
        ),
    );
    w(
        "conf/staff.conf",
        "[duel]\ngamma-tester = mod\n[GroupPasswords]\nsmod = sesame\nmod = opensesame\n"
            .to_owned(),
    );
    let mut passwd = "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[users]\n".to_owned();
    for name in ["gamma-tester", "olive-tester", "coral-tester"] {
        let hash = oss_server::modules::auth_file::hash_password(name, "x");
        passwd.push_str(&format!("{name} = {hash}\n"));
    }
    w("conf/passwd.conf", passwd);
    w(
        "arena-templates/default/arena.conf",
        "[Lua]\nModules = staff\n".to_owned(),
    );
    w(
        "data/arenas.json",
        serde_json::json!({
            "records": [{
                "name": "duel", "owner": "olive-tester", "state": "active",
                "template": "default", "pitch": "One on one.", "reason": null,
                "comods": ["coral-tester"]
            }],
            "log": []
        })
        .to_string(),
    );
    let mut h = H::with_modules(&dir, &["arenaown"]);
    // all in duel2, a numbered copy of the owned arena duel
    let join = |h: &mut H, name: &str| {
        let p = h.join_with(name, None, Some("duel2"));
        h.take(p);
        p
    };
    let alpha = join(&mut h, "alpha-tester");
    let gamma = join(&mut h, "gamma-tester");
    let olive = join(&mut h, "olive-tester");
    let coral = join(&mut h, "coral-tester");

    let listed = |h: &mut H, p| -> bool {
        oss_server::modules::cmdlist::list_for(&mut h.zone, p)
            .iter()
            .any(|c| c.name == "call")
    };
    let check = |h: &mut H, p, pong: &str, may: bool| {
        h.chat(p, "?ping");
        assert_eq!(h.texts(p), vec![pong.to_owned()]);
        h.chat(p, "?call");
        let called = h.texts(p).iter().any(|t| t == "called");
        assert_eq!(called, may, "{pong}");
        assert_eq!(listed(h, p), may, "{pong}");
        h.chat(p, "?help call");
        let help = h.texts(p);
        assert_eq!(
            help.iter().any(|t| t == "Help on '?call':"),
            may,
            "{pong}: {help:?}"
        );
    };
    // no password login: the [default] group alone
    check(&mut h, alpha, "pong default false false", false);
    // the staff list's [duel] entry covers duel2
    check(&mut h, gamma, "pong mod false true", true);
    // the record of duel covers duel2: its groups and its grant
    check(&mut h, olive, "pong smod true false", true);
    check(&mut h, coral, "pong mod true false", true);

    // through capman, in duel and its numbered copy duel2 (oss-server#502):
    // the record grants its owner and co-mod their arena capabilities,
    // though their groups have none, and no one else
    let d = h.join_with("delta-tester", None, Some("duel"));
    h.take(d);
    let arena = |h: &H, name: &str| {
        let ids = h.zone.arenas.ids();
        ids.into_iter()
            .find(|i| h.zone.arenas.get(*i).is_some_and(|a| a.name == name))
            .expect("arena")
    };
    let (duel, duel2) = (arena(&h, "duel"), arena(&h, "duel2"));
    let cm = h.zone.iface::<dyn CapMan>().expect("capman");
    for (p, cap, want) in [
        (olive, "arena_scripts", true),
        (olive, "arena_controls", true),
        (coral, "arena_controls", true),
        (coral, "arena_scripts", false),
        (gamma, "arena_scripts", false),
        (gamma, "arena_controls", false),
        (alpha, "arena_scripts", false),
        (alpha, "arena_controls", false),
        (d, "arena_controls", false),
    ] {
        assert_eq!(cm.has_capability(&mut h.zone, p, cap), want, "{cap}");
        for a in [duel, duel2] {
            assert_eq!(
                cm.has_capability_in_arena(&mut h.zone, p, a, cap),
                want,
                "{cap} in {a:?}"
            );
        }
    }

    // the grant goes with the player: a session group adds to it and
    // hides none of it (the owner, now in duel itself, logs in as mod)
    h.chat(olive, "?go duel");
    h.tick(20);
    assert_eq!(h.player(olive).arena, Some(duel));
    h.take(olive);
    h.chat(olive, "?grplogin mod opensesame");
    let texts = h.texts(olive);
    assert!(
        texts.iter().any(|t| t == "You are now in group mod."),
        "{texts:?}"
    );
    assert!(cm.has_capability(&mut h.zone, olive, "arena_scripts"));
    assert!(cm.has_capability(&mut h.zone, olive, "cmd_warn"));
    check(&mut h, olive, "pong smod true true", true);
    // and the record's level gates commands under it: smod for the owner
    h.chat(olive, "?judge");
    assert_eq!(h.texts(olive), vec!["judged".to_owned()]);
    h.chat(coral, "?judge");
    assert!(h.texts(coral).is_empty(), "a co-mod is mod");
    let lists = |h: &mut H, p| {
        oss_server::modules::cmdlist::list_for(&mut h.zone, p)
            .iter()
            .any(|c| c.name == "judge")
    };
    assert!(lists(&mut h, olive), "listed to the owner");
    assert!(!lists(&mut h, coral), "not to a co-mod");

    // a session group replaces the others mid-session
    h.chat(alpha, "?grplogin smod sesame");
    let texts = h.texts(alpha);
    assert!(
        texts.iter().any(|t| t == "You are now in group smod."),
        "{texts:?}"
    );
    check(&mut h, alpha, "pong smod false true", true);
}

#[test]
fn a_module_command_goes_when_a_reload_drops_it() {
    let dir = temp_zone(
        "cmds",
        &[(
            "cmds",
            "command.add('ping', '', function(p) server.message(p.pid, 'pong') end)",
        )],
    );
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    let arena = h.arena();
    h.take(a);
    h.chat(a, "?ping");
    assert!(h.texts(a).iter().any(|t| t == "pong"));
    assert_eq!(h.zone.commands.lookup("ping", Some(arena)).len(), 1);
    std::fs::write(dir.0.join("lua/cmds/main.lua"), "print('no commands')").expect("write");
    h.chat(a, "?luareload");
    assert!(h.zone.commands.lookup("ping", Some(arena)).is_empty());
}

#[test]
fn a_module_cannot_take_a_server_command() {
    let src = "\
on('player.enter', function(p)
  local ok = pcall(command.add, 'go', '', function() end)
  server.message(p.pid, 'took go: ' .. tostring(ok))
end)";
    let dir = temp_zone("thief", &[("thief", src)]);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    let texts = h.texts(a);
    assert!(texts.iter().any(|t| t == "took go: false"), "{texts:?}");
}

#[test]
fn a_module_runs_the_arena_flags_and_hands_them_back() {
    let src = "\
flags.take(2)
flags.place(0, 512, 640)
on('flag.touch', function(p, f) return p.freq ~= 3 end)
on('flag.pickup', function(p, f) server.arena_message('pickup ' .. f.id .. ' by ' .. f.carrier) end)";
    let dir = temp_zone("ctf", &[("ctf", src)]);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    let arena = h.arena();
    use oss_server::modules::flagcore::{self, FlagState};
    assert_eq!(flagcore::flag_count(&h.zone, arena), 2);
    let f = flagcore::get_flag(&h.zone, arena, 0).expect("flag 0");
    assert_eq!((f.state, f.x, f.y), (FlagState::OnMap, 32, 40));

    h.set_ship(a, 1);
    oss_server::modules::game::set_freq(&mut h.zone, a, 3);
    h.tick(2);
    h.take(a);
    let touch = |h: &mut H| {
        let mut buf = Vec::new();
        c2s::PickupFlag { flag_id: 0 }.encode(&mut buf);
        h.zone.handle_packet(a, &buf);
        h.tick(2);
    };
    touch(&mut h);
    assert_eq!(
        flagcore::get_flag(&h.zone, arena, 0).expect("flag").state,
        FlagState::OnMap
    );
    oss_server::modules::game::set_freq(&mut h.zone, a, 4);
    h.tick(2);
    touch(&mut h);
    let f = flagcore::get_flag(&h.zone, arena, 0).expect("flag");
    assert_eq!((f.state, f.carrier), (FlagState::Carried, Some(a)));
    let texts = h.texts(a);
    assert!(
        texts.iter().any(|t| *t == format!("pickup 0 by {}", a.0)),
        "{texts:?}"
    );

    // a new version without a flag game hands the flags back
    std::fs::write(dir.0.join("lua/ctf/main.lua"), "print('no flags')").expect("write");
    h.chat(a, "?luareload");
    assert_eq!(flagcore::flag_count(&h.zone, arena), 0);
    assert_eq!(h.player(a).flags_carried, 0);
}

#[test]
fn the_last_player_leaving_empties_the_arena() {
    let dir = temp_zone(
        "watch",
        &[("watch", "on('arena.empty', function() print('empty') end)")],
    );
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    h.leave(a);
    let b = h.join("beta-tester", false);
    h.take(b);
    h.chat(b, "?luastatus");
    let texts = h.texts(b);
    assert!(texts.iter().any(|t| t.contains("> empty")), "{texts:?}");
}

#[test]
fn regions_reach_a_module() {
    use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap};
    let mut tiles = RegionBitmap::new();
    for x in 100..110 {
        for y in 100..110 {
            tiles.set(x, y, true);
        }
    }
    let level = Level {
        metadata: Some(Metadata {
            reserved: 0,
            chunks: vec![Chunk::Region(Region::new("base", &tiles))],
        }),
        ..Level::default()
    };
    let src = "\
on('region.enter', function(p, r) server.message(p.pid, 'enter ' .. r) end)
on('region.leave', function(p, r) server.message(p.pid, 'leave ' .. r) end)";
    let dir = temp_zone_with(
        "zones",
        "[General]\nMap = test.lvl\n[Misc]\nRegionCheckInterval = 50\n",
        &[("zones", src)],
    );
    std::fs::create_dir_all(dir.0.join("maps")).expect("mkdir");
    std::fs::write(dir.0.join("maps/test.lvl"), level.to_bytes()).expect("write");
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    h.set_ship(a, 1);
    h.at(a, 50, 50);
    h.tick(60);
    h.take(a);
    h.at(a, 105, 105);
    h.tick(60);
    let texts = h.texts(a);
    assert_eq!(texts, vec!["enter base".to_owned()]);
    h.at(a, 50, 50);
    h.tick(60);
    let texts = h.texts(a);
    assert_eq!(texts, vec!["leave base".to_owned()]);
}

#[test]
fn a_kill_passes_module_flags_to_the_killer_and_other_drops_land_on_the_map() {
    let src = "\
flags.take(1)
on('flag.drop', function(p, f, why)
  server.arena_message('drop ' .. f.id .. ' ' .. why .. ' by ' .. p.name .. ' at ' .. tostring(f.x) .. ',' .. tostring(f.y))
end)
on('flag.pickup', function(p, f) server.arena_message('pickup ' .. f.id .. ' by ' .. p.name) end)
on('player.kill', function(k, d, bounty, n)
  server.arena_message('kill ' .. k.name .. ' ' .. d.name .. ' ' .. bounty .. ' flags ' .. n)
end)
command.add('grab', '', function(p) flags.give(0, p.pid) end)
command.add('lose', '', function(p) flags.remove(0) end)";
    let dir = temp_zone("ctf", &[("ctf", src)]);
    let mut h = H::new(&dir);
    use oss_server::modules::flagcore::{self, FlagState};
    let a = h.join("alpha-tester", false);
    let b = h.join("beta-tester", false);
    let arena = h.arena();
    h.set_ship(a, 1);
    h.set_ship(b, 2);
    oss_server::modules::game::set_freq(&mut h.zone, a, 0);
    oss_server::modules::game::set_freq(&mut h.zone, b, 1);
    h.tick(2);
    h.chat(a, "?grab");
    assert_eq!(h.player(a).flags_carried, 1);
    h.take(b);

    // b kills a: the killer takes the flag
    let mut buf = Vec::new();
    c2s::Death {
        killer: b.0 as i16,
        bounty: 40,
    }
    .encode(&mut buf);
    h.zone.handle_packet(a, &buf);
    h.tick(2);
    let texts = h.texts(b);
    let drop = texts
        .iter()
        .position(|t| t.starts_with("drop 0 death by alpha-tester"));
    let pickup = texts.iter().position(|t| t == "pickup 0 by beta-tester");
    assert!(
        matches!((drop, pickup), (Some(d), Some(p)) if d < p),
        "{texts:?}"
    );
    // the handler gets the killer, the killed, the bounty and the flags
    assert!(
        texts
            .iter()
            .any(|t| t == "kill beta-tester alpha-tester 40 flags 1"),
        "{texts:?}"
    );
    let f = flagcore::get_flag(&h.zone, arena, 0).expect("flag");
    assert_eq!((f.state, f.carrier), (FlagState::Carried, Some(b)));

    // b changes ship: the flag lands where b was
    h.at(b, 80, 90);
    h.set_ship(b, 3);
    let texts = h.texts(b);
    assert!(
        texts
            .iter()
            .any(|t| t == "drop 0 ship by beta-tester at 1280,1440"),
        "{texts:?}"
    );
    let f = flagcore::get_flag(&h.zone, arena, 0).expect("flag");
    assert_eq!((f.state, f.x, f.y), (FlagState::OnMap, 80, 90));
    assert_eq!(h.player(b).flags_carried, 0);

    // removed, it is neither on the map nor carried
    h.chat(b, "?grab");
    assert_eq!(h.player(b).flags_carried, 1);
    h.chat(b, "?lose");
    assert_eq!(h.player(b).flags_carried, 0);
    let f = flagcore::get_flag(&h.zone, arena, 0).expect("flag");
    assert!(f.state != FlagState::OnMap && f.carrier.is_none(), "{f:?}");
}

#[test]
fn balls_prizes_settings_time_and_hud_reach_a_module() {
    let src = "\
command.add('setup', '', function(p)
  balls.place(0, 4000, 4100)
  server.prize_arena(13, 1)
  assert(hud.state({ phase = 'playing', round = 1, objective = 'Push', scores = { [0] = 2 } }))
  assert(hud.banner('Go!', { style = 'alert', secs = 2 }))
  assert(hud.point(0, 1, p.pid))
  server.message(p.pid, 'limit ' .. config.int('limit', 0) .. ' now ' .. tostring(server.now() >= 0))
end)
on('ball.pickup', function(p, b) server.arena_message('ball pickup ' .. b.id .. ' by ' .. p.name) end)
on('ball.fire', function(p, b) server.arena_message('ball fire ' .. b.id .. ' by ' .. p.name) end)
on('ball.goal', function(p, b, freq) server.arena_message('goal ' .. b.id .. ' for ' .. freq) end)";
    let dir = temp_zone_with(
        "soccer",
        "[Soccer]\nBallCount = 1\nSpawnX = 512\nSpawnY = 512\nSpawnRadius = 1\n[soccer]\nLimit = 42\n",
        &[("soccer", src)],
    );
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    let b = h.join("beta-tester", false);
    let arena = h.arena();
    h.set_ship(a, 1);
    h.set_ship(b, 2);
    oss_server::modules::game::set_freq(&mut h.zone, a, 4);
    h.tick(2);
    h.kinds(b);
    h.chat(a, "?setup");
    let ball = oss_server::modules::balls::balls(&h.zone, arena)[0];
    assert_eq!((ball.x, ball.y, ball.carrier), (4000, 4100, None));
    assert!(h.kinds(b).contains(&s2c::kind::PRIZE_RECEIVE));
    let texts = h.texts(a);
    assert!(texts.iter().any(|t| t == "limit 42 now true"), "{texts:?}");

    use oss_server::modules::balls::{BallFire, BallPickup, Goal};
    h.zone.fire(&BallPickup {
        arena,
        player: a,
        ball: 0,
    });
    h.zone.fire(&BallFire {
        arena,
        player: a,
        ball: 0,
    });
    h.zone.fire(&Goal {
        arena,
        player: a,
        ball: 0,
        x: 10,
        y: 10,
    });
    h.tick(2);
    let texts = h.texts(a);
    for want in [
        "ball pickup 0 by alpha-tester",
        "ball fire 0 by alpha-tester",
        "goal 0 for 4",
    ] {
        assert!(texts.iter().any(|t| t == want), "{want}: {texts:?}");
    }
}

/// A module that sets the HUD from `?hud <round>`, or sends a banner and a
/// point with `?hud bang`.
const HUD_MODULE: &str = "\
command.add('hud', '', function(p, args)
  if args == 'bang' then
    hud.banner('Capture!', { style = 'win', freq = 1 })
    hud.point(1, 1, p.pid)
  else
    hud.state({ phase = 'playing', round = tonumber(args) - 1 })
    hud.state({ phase = 'playing', round = tonumber(args) })
  end
end)";

fn hud_zone() -> TempDir {
    temp_zone_with(
        "game",
        &format!("HudPack = {PACK}\n"),
        &[("game", HUD_MODULE)],
    )
}

fn hud_msgs(h: &mut H, p: PlayerId) -> Vec<oss_server::lua::hud::Message> {
    h.take(p)
        .1
        .iter()
        .map(|d| oss_server::lua::hud::decode(d).expect("a game HUD message"))
        .collect()
}

fn rounds(msgs: &[oss_server::lua::hud::Message]) -> Vec<u16> {
    msgs.iter()
        .filter_map(|m| match m {
            oss_server::lua::hud::Message::State(s) => Some(s.round),
            _ => None,
        })
        .collect()
}

#[test]
fn the_hud_state_reaches_pack_holders_on_change_and_every_five_seconds() {
    let dir = hud_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    let classic = h.join("classic-pilot", false);
    h.take(a);
    h.take(classic);
    h.chat(a, "?hud 3");
    h.tick(10);
    // two calls in one go: only the last state is sent, once
    assert_eq!(rounds(&hud_msgs(&mut h, a)), vec![3]);
    assert!(h.take(classic).1.is_empty());

    // a change right after waits for the 100 ms gap
    h.chat(a, "?hud 5");
    h.chat(a, "?hud 7");
    h.tick(10);
    assert_eq!(rounds(&hud_msgs(&mut h, a)), vec![7]);

    // nothing changes: a refresh within five seconds, not before
    h.tick(400);
    assert!(hud_msgs(&mut h, a).is_empty());
    h.tick(110);
    assert_eq!(rounds(&hud_msgs(&mut h, a)), vec![7]);
}

#[test]
fn a_player_entering_gets_the_hud_state_at_once() {
    let dir = hud_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    h.chat(a, "?hud 2");
    h.tick(10);
    let b = h.join("beta-tester", true);
    h.tick(10);
    assert_eq!(rounds(&hud_msgs(&mut h, b)), vec![2]);
}

#[test]
fn hud_banners_and_points_go_at_once_to_pack_holders_only() {
    use oss_server::lua::hud::{Message, Style};
    let dir = hud_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    let classic = h.join("classic-pilot", false);
    h.take(a);
    h.take(classic);
    h.chat(a, "?hud bang");
    let msgs = hud_msgs(&mut h, a);
    assert_eq!(
        msgs,
        vec![
            Message::Banner {
                style: Style::Win,
                freq: Some(1),
                ms: 3000,
                text: b"Capture!".to_vec(),
            },
            Message::Point {
                freq: 1,
                delta: 1,
                pid: Some(a.0),
            },
        ]
    );
    assert!(h.take(classic).1.is_empty());
}

#[test]
fn the_hud_state_stops_with_its_module() {
    let dir = hud_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    h.chat(a, "?hud 1");
    h.tick(10);
    h.take(a);
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        format!("[Lua]\nModules =\nHudPack = {PACK}\n"),
    )
    .expect("write");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.tick(600);
    assert!(hud_msgs(&mut h, a).is_empty());
}

#[test]
fn a_reload_drops_the_old_versions_hud_state() {
    let dir = hud_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    h.chat(a, "?hud 1");
    h.tick(10);
    std::fs::write(dir.0.join("lua/game/main.lua"), "print('no hud')").expect("write");
    h.chat(a, "?luareload");
    h.take(a);
    h.tick(600);
    assert!(hud_msgs(&mut h, a).is_empty());
}

#[test]
fn a_hud_state_set_while_unloading_goes_with_the_module() {
    let src =
        format!("{HUD_MODULE}\non('module.unload', function() hud.state({{ round = 99 }}) end)");
    let dir = temp_zone_with("game", &format!("HudPack = {PACK}\n"), &[("game", &src)]);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    h.chat(a, "?hud 1");
    h.tick(10);
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        format!("[Lua]\nModules =\nHudPack = {PACK}\n"),
    )
    .expect("write");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.take(a);
    h.tick(600);
    assert!(hud_msgs(&mut h, a).is_empty());
}

#[test]
fn the_old_versions_unload_does_not_set_the_new_versions_hud() {
    let src =
        format!("{HUD_MODULE}\non('module.unload', function() hud.state({{ round = 99 }}) end)");
    let dir = temp_zone_with("game", &format!("HudPack = {PACK}\n"), &[("game", &src)]);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    h.chat(a, "?hud 1");
    h.tick(10);
    std::fs::write(dir.0.join("lua/game/main.lua"), "print('no hud')").expect("write");
    h.chat(a, "?luareload");
    h.take(a);
    h.tick(600);
    assert!(hud_msgs(&mut h, a).is_empty());
}

fn clock_ms(msgs: &[oss_server::lua::hud::Message]) -> Vec<u32> {
    msgs.iter()
        .filter_map(|m| match m {
            oss_server::lua::hud::Message::State(s) => s.clock.map(|c| c.ms),
            _ => None,
        })
        .collect()
}

#[test]
fn a_running_hud_clock_is_sent_as_it_stands() {
    let src = "command.add('hud', '', function() hud.state({ phase = 'playing', timer = 60 }) end)";
    let dir = temp_zone_with("game", &format!("HudPack = {PACK}\n"), &[("game", src)]);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    h.chat(a, "?hud");
    h.tick(10);
    let first = clock_ms(&hud_msgs(&mut h, a));
    assert_eq!(first.len(), 1);
    assert!((59_800..=60_000).contains(&first[0]), "{first:?}");
    // a late joiner sees the time left
    h.tick(200);
    let b = h.join("beta-tester", true);
    h.tick(10);
    let late = clock_ms(&hud_msgs(&mut h, b));
    assert_eq!(late.len(), 1);
    assert!(late[0] < first[0] - 2000, "{late:?} after {first:?}");
    // and so does the refresh
    h.tick(300);
    let refresh = clock_ms(&hud_msgs(&mut h, a));
    assert_eq!(refresh.len(), 1);
    assert!(
        (first[0] - 5200..=first[0] - 4800).contains(&refresh[0]),
        "{refresh:?} after {first:?}"
    );
}

#[test]
fn hud_text_that_is_not_utf8_is_an_error() {
    let src = "\
command.add('hud', '', function(p)
  local banner = pcall(hud.banner, '\\255\\254')
  local state = pcall(hud.state, { objective = '\\255' })
  server.message(p.pid, 'banner ' .. tostring(banner) .. ' state ' .. tostring(state))
end)";
    let dir = temp_zone_with("game", &format!("HudPack = {PACK}\n"), &[("game", src)]);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    h.take(a);
    h.chat(a, "?hud");
    h.tick(10);
    let (texts, data) = h.take(a);
    assert!(
        texts.iter().any(|t| t == "banner false state false"),
        "{texts:?}"
    );
    assert!(data.is_empty());
}

#[test]
fn a_player_loading_the_hud_pack_gets_the_state() {
    let dir = hud_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    h.chat(a, "?hud 4");
    h.tick(10);
    // handshake done, no pack yet: nothing
    let b = h.join_with("beta-tester", Some(&[]), None);
    h.tick(20);
    assert!(h.take(b).1.is_empty());
    h.want_pack(b, &ARCHIVE[..]);
    h.tick(10);
    assert_eq!(rounds(&hud_msgs(&mut h, b)), vec![4]);
}

#[test]
fn another_arena_gets_none_of_the_hud() {
    let dir = hud_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    let packs: &[(&str, &[u8])] = &[(PACK, &ARCHIVE[..])];
    let elsewhere = h.join_with("beta-tester", Some(packs), Some("elsewhere"));
    assert_ne!(h.player(a).arena, h.player(elsewhere).arena);
    h.take(elsewhere);
    h.chat(a, "?hud 2");
    h.chat(a, "?hud bang");
    h.tick(600);
    assert!(h.take(elsewhere).1.is_empty());
}

#[test]
fn a_destroyed_arena_leaves_no_hud_behind() {
    let dir = hud_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    h.chat(a, "?hud 2");
    h.tick(10);
    h.leave(a);
    h.tick(600);
    // the arena comes back with its module started afresh: no state yet
    let b = h.join("beta-tester", true);
    h.tick(600);
    assert!(hud_msgs(&mut h, b).is_empty());
}

#[test]
fn the_hud_goes_to_the_default_pack_when_none_is_set() {
    let dir = temp_zone("game", &[("game", HUD_MODULE)]);
    let mut h = H::new(&dir);
    let packs: &[(&str, &[u8])] = &[(PACK, &ARCHIVE[..]), (HUD_PACK, &HUD_ARCHIVE[..])];
    let a = h.join_with("alpha-tester", Some(packs), None);
    let echo_only = h.join("beta-tester", true);
    h.take(a);
    h.take(echo_only);
    h.chat(a, "?hud 6");
    h.tick(10);
    assert_eq!(rounds(&hud_msgs(&mut h, a)), vec![6]);
    assert!(h.take(echo_only).1.is_empty());
}

/// A manifest for `module` naming `hud` as its HUD pack.
fn hud_manifest(module: &str, hud: &str) -> String {
    format!(
        "id = \"{module}\"\nname = \"Game\"\nversion = \"1.0.0\"\napi = \"0.4.0\"\n\
         summary = \"A test game.\"\nhud = \"{hud}\"\n"
    )
}

/// The holders of each of the two test packs, and of both.
fn hud_players(h: &mut H) -> (PlayerId, PlayerId) {
    let echo: &[(&str, &[u8])] = &[(PACK, &ARCHIVE[..])];
    let round: &[(&str, &[u8])] = &[(HUD_PACK, &HUD_ARCHIVE[..])];
    let e = h.join_with("echo-holder", Some(echo), None);
    let r = h.join_with("round-holder", Some(round), None);
    h.take(e);
    h.take(r);
    (e, r)
}

/// With no `[Lua] HudPack`, a module's HUD goes to the pack its manifest
/// names (lua-server-api 0.4.0, "Module manifest"): state, banners, points
/// and markers alike, and not to the default pack.
#[test]
fn a_modules_hud_goes_to_the_pack_its_manifest_names() {
    let src = format!(
        "{HUD_MODULE}\ncommand.add('spin', '', function() hud.marker(1, {{ kind = 'zone', x = 9, y = 9 }}) end)"
    );
    let dir = temp_zone("game", &[("game", &src)]);
    manifest(&dir, "game", &hud_manifest("game", PACK));
    let mut h = H::new(&dir);
    let (e, r) = hud_players(&mut h);
    h.chat(e, "?hud 4");
    h.chat(e, "?hud bang");
    h.chat(e, "?spin");
    h.tick(10);
    let got = hud_msgs(&mut h, e);
    assert_eq!(rounds(&got), vec![4]);
    assert_eq!(banners(&got).len(), 1);
    assert_eq!(marks(&got).0, vec![(1, Some(9))]);
    assert!(
        h.take(r).1.is_empty(),
        "the default pack's holder got the HUD"
    );
}

/// `[Lua] HudPack` still wins over a manifest's `hud`.
#[test]
fn the_arenas_hud_pack_wins_over_the_manifest() {
    let dir = temp_zone_with(
        "game",
        &format!("HudPack = {HUD_PACK}\n"),
        &[("game", HUD_MODULE)],
    );
    manifest(&dir, "game", &hud_manifest("game", PACK));
    let mut h = H::new(&dir);
    let (e, r) = hud_players(&mut h);
    h.chat(r, "?hud 5");
    h.chat(r, "?hud bang");
    h.tick(10);
    let got = hud_msgs(&mut h, r);
    assert_eq!(rounds(&got), vec![5]);
    assert_eq!(banners(&got).len(), 1);
    assert!(
        h.take(e).1.is_empty(),
        "the manifest's pack's holder got the HUD"
    );
}

/// An installed feature's record (data/features/installed.json) carrying
/// `module` with the pack `pack`: in `arenas`, or zone-wide when empty.
fn installed(dir: &TempDir, features: &[(&str, &str, &[&str])]) {
    let records: Vec<String> = features
        .iter()
        .enumerate()
        .map(|(i, (module, pack, arenas))| {
            let scope = if arenas.is_empty() { "zone" } else { "arena" };
            let arenas: Vec<String> = arenas.iter().map(|a| format!("\"{a}\"")).collect();
            format!(
                "\"example.f{i}\": {{\"id\": \"example.f{i}\", \"version\": \"1.0.0\", \
                 \"sha256\": \"{z}\", \"name\": \"F{i}\", \"module\": \"{module}\", \
                 \"pack\": {{\"id\": \"{pack}\", \"version\": \"1.0.0\", \"sha256\": \"{z}\", \"required\": false}}, \
                 \"scope\": \"{scope}\", \"arenas\": [{}], \"requires_features\": [], \
                 \"uses\": {{\"ledger\": null, \"store\": \"none\", \"scope\": [\"{scope}\"]}}, \
                 \"settings\": {{}}}}",
                arenas.join(", "),
                z = "0".repeat(64),
            )
        })
        .collect();
    let path = dir.0.join("data/features/installed.json");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, format!("{{{}}}", records.join(", "))).expect("write");
}

// The fallback order for a module's HUD pack (oss-server#264, lua-server-api
// "HUD"): the arena's `[Lua] HudPack`, else the manifest's `hud`, else the
// pack of the feature bundle installed to run the module there, else
// `foundation.round-hud`. One test for each step; step 4 alone is
// `the_hud_goes_to_the_default_pack_when_none_is_set`.

/// Step 3: with no `[Lua] HudPack` and no manifest `hud`, the HUD goes to
/// the pack of the feature bundle installed to run the module in the arena.
#[test]
fn with_no_hudpack_or_manifest_hud_the_installed_bundles_pack_gets_the_hud() {
    let dir = temp_zone("game", &[("game", HUD_MODULE)]);
    installed(&dir, &[("game", PACK, &["0"])]);
    let mut h = H::new(&dir);
    let (e, r) = hud_players(&mut h);
    h.chat(e, "?hud 4");
    h.chat(e, "?hud bang");
    h.tick(10);
    let got = hud_msgs(&mut h, e);
    assert_eq!(rounds(&got), vec![4]);
    assert_eq!(banners(&got).len(), 1);
    assert!(h.take(r).1.is_empty(), "the round HUD's holder got the HUD");
}

/// Step 3, zone-wide: a bundle installed for the whole zone counts too.
#[test]
fn a_zone_wide_install_counts_as_the_modules_bundle() {
    let dir = temp_zone("game", &[("game", HUD_MODULE)]);
    installed(&dir, &[("game", PACK, &[])]);
    let mut h = H::new(&dir);
    let (e, r) = hud_players(&mut h);
    h.chat(e, "?hud 6");
    h.tick(10);
    assert_eq!(rounds(&hud_msgs(&mut h, e)), vec![6]);
    assert!(rounds(&hud_msgs(&mut h, r)).is_empty());
}

/// Step 3: a bundle installed in the arena comes before one installed
/// zone-wide, and a bundle that carries another module counts for nothing.
#[test]
fn the_arenas_own_install_comes_before_a_zone_wide_one() {
    let dir = temp_zone("game", &[("game", HUD_MODULE)]);
    installed(
        &dir,
        &[
            ("game", PACK, &[]),
            ("game", HUD_PACK, &["0"]),
            ("other", PACK, &["0"]),
        ],
    );
    let mut h = H::new(&dir);
    let (e, r) = hud_players(&mut h);
    h.chat(e, "?hud 7");
    h.tick(10);
    assert_eq!(rounds(&hud_msgs(&mut h, r)), vec![7]);
    assert!(rounds(&hud_msgs(&mut h, e)).is_empty());
}

/// Step 3: an install in another arena isn't this arena's bundle.
#[test]
fn an_install_in_another_arena_is_not_the_modules_bundle_here() {
    let dir = temp_zone("game", &[("game", HUD_MODULE)]);
    installed(&dir, &[("game", PACK, &["elsewhere"])]);
    let mut h = H::new(&dir);
    let (e, r) = hud_players(&mut h);
    h.chat(e, "?hud 9");
    h.tick(10);
    assert_eq!(rounds(&hud_msgs(&mut h, r)), vec![9]);
    assert!(rounds(&hud_msgs(&mut h, e)).is_empty());
}

/// Step 2 before step 3: the manifest's `hud` wins over the bundle's pack.
#[test]
fn the_manifest_hud_wins_over_the_installed_bundles_pack() {
    let dir = temp_zone("game", &[("game", HUD_MODULE)]);
    manifest(&dir, "game", &hud_manifest("game", HUD_PACK));
    installed(&dir, &[("game", PACK, &["0"])]);
    let mut h = H::new(&dir);
    let (e, r) = hud_players(&mut h);
    h.chat(e, "?hud 5");
    h.tick(10);
    assert_eq!(rounds(&hud_msgs(&mut h, r)), vec![5]);
    assert!(rounds(&hud_msgs(&mut h, e)).is_empty());
}

/// Step 1 before step 3: `[Lua] HudPack` wins over the bundle's pack.
#[test]
fn the_arenas_hud_pack_wins_over_the_installed_bundles_pack() {
    let dir = temp_zone_with(
        "game",
        &format!("HudPack = {HUD_PACK}\n"),
        &[("game", HUD_MODULE)],
    );
    installed(&dir, &[("game", PACK, &["0"])]);
    let mut h = H::new(&dir);
    let (e, r) = hud_players(&mut h);
    h.chat(e, "?hud 2");
    h.tick(10);
    assert_eq!(rounds(&hud_msgs(&mut h, r)), vec![2]);
    assert!(rounds(&hud_msgs(&mut h, e)).is_empty());
}

/// A reload picks up an install made after the module started.
#[test]
fn a_reload_follows_a_new_install() {
    let dir = temp_zone("game", &[("game", HUD_MODULE)]);
    let mut h = H::new(&dir);
    let (e, r) = hud_players(&mut h);
    h.chat(e, "?hud 1");
    h.tick(10);
    assert_eq!(rounds(&hud_msgs(&mut h, r)), vec![1]);
    installed(&dir, &[("game", PACK, &["0"])]);
    h.chat(e, "?luareload");
    h.take(e);
    h.take(r);
    h.chat(e, "?hud 8");
    h.tick(10);
    assert_eq!(rounds(&hud_msgs(&mut h, e)), vec![8]);
    assert!(rounds(&hud_msgs(&mut h, r)).is_empty());
}

/// A reload picks up a changed manifest `hud`: the new version's HUD goes
/// to the pack it names now.
#[test]
fn a_reload_follows_a_changed_manifest_hud() {
    let dir = temp_zone("game", &[("game", HUD_MODULE)]);
    manifest(&dir, "game", &hud_manifest("game", PACK));
    let mut h = H::new(&dir);
    let (e, r) = hud_players(&mut h);
    h.chat(e, "?hud 2");
    h.tick(10);
    assert_eq!(rounds(&hud_msgs(&mut h, e)), vec![2]);
    manifest(&dir, "game", &hud_manifest("game", HUD_PACK));
    h.chat(e, "?luareload");
    h.take(e);
    h.take(r);
    h.chat(e, "?hud 8");
    h.tick(10);
    assert_eq!(rounds(&hud_msgs(&mut h, r)), vec![8]);
    assert!(rounds(&hud_msgs(&mut h, e)).is_empty());
}

/// Two modules in one arena naming different HUD packs: each module's
/// messages go to its own pack's holders only (docs/lua.md).
#[test]
fn two_modules_with_different_hud_packs_each_reach_their_own() {
    let other = "\
command.add('spin', '', function(p, args)
  hud.state({ phase = 'playing', round = 40 + tonumber(args) })
  hud.banner('Other!', { style = 'info' })
  hud.marker(2, { kind = 'object', x = 20, y = 20 })
end)";
    let dir = temp_zone("game other", &[("game", HUD_MODULE), ("other", other)]);
    manifest(&dir, "game", &hud_manifest("game", PACK));
    // `other` has no manifest: the default pack
    let mut h = H::new(&dir);
    let (e, r) = hud_players(&mut h);
    h.chat(e, "?hud 3");
    h.chat(e, "?hud bang");
    h.chat(e, "?spin 2");
    h.tick(10);
    let to_echo = hud_msgs(&mut h, e);
    let to_round = hud_msgs(&mut h, r);
    assert_eq!(rounds(&to_echo), vec![3], "{to_echo:?}");
    assert_eq!(rounds(&to_round), vec![42], "{to_round:?}");
    let texts = |m: &[oss_server::lua::hud::Message]| -> Vec<String> {
        banners(m).into_iter().map(|(_, t)| t).collect()
    };
    assert_eq!(texts(&to_echo), vec!["Capture!".to_string()]);
    assert_eq!(texts(&to_round), vec!["Other!".to_string()]);
    assert!(marks(&to_echo).0.is_empty());
    assert_eq!(marks(&to_round).0, vec![(2, Some(20))]);

    // each pack keeps its own state, refreshed on its own
    h.tick(510);
    assert_eq!(rounds(&hud_msgs(&mut h, e)), vec![3]);
    assert_eq!(rounds(&hud_msgs(&mut h, r)), vec![42]);
}

#[test]
fn a_module_stopped_for_overruns_keeps_no_hud_state() {
    let src = "\
command.add('hud', '', function() hud.state({ phase = 'playing', timer = 60 }) end)
command.add('spin', '', function() while true do end end)";
    let dir = temp_zone_with("game", &format!("HudPack = {PACK}\n"), &[("game", src)]);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    h.chat(a, "?hud");
    h.tick(10);
    assert_eq!(clock_ms(&hud_msgs(&mut h, a)).len(), 1);
    for _ in 0..3 {
        h.chat(a, "?spin");
    }
    h.chat(a, "?luastatus");
    let status = h.texts(a);
    assert!(
        status.iter().any(|t| t.contains("stopped (budget)")),
        "{status:?}"
    );
    h.take(a);
    h.tick(600);
    assert!(hud_msgs(&mut h, a).is_empty());
}

/// The example module `examples/lua/flag-announcer`.
const ANNOUNCER: &str = include_str!("../../../examples/lua/flag-announcer/main.lua");
const ANNOUNCER_MANIFEST: &str = include_str!("../../../examples/lua/flag-announcer/module.toml");

/// Writes `module.toml` for `module` in a test zone.
fn manifest(dir: &TempDir, module: &str, text: &str) {
    std::fs::write(dir.0.join(format!("lua/{module}/module.toml")), text).expect("write");
}

fn touch_flag(h: &mut H, p: PlayerId, fid: i16) {
    let mut buf = Vec::new();
    c2s::PickupFlag { flag_id: fid }.encode(&mut buf);
    h.zone.handle_packet(p, &buf);
    h.tick(2);
}

fn drop_flags(h: &mut H, p: PlayerId) {
    h.zone.handle_packet(p, &[c2s::kind::DROP_FLAGS]);
    h.tick(2);
}

fn banners(msgs: &[oss_server::lua::hud::Message]) -> Vec<(oss_server::lua::hud::Style, String)> {
    msgs.iter()
        .filter_map(|m| match m {
            oss_server::lua::hud::Message::Banner { style, text, .. } => {
                Some((*style, String::from_utf8_lossy(text).into_owned()))
            }
            _ => None,
        })
        .collect()
}

/// The flag-announcer example over the classic warzone flag game: a
/// pack-holding client gets banners, points and the state with round wins;
/// a classic client gets the same words as arena messages.
#[test]
fn the_flag_announcer_tells_a_classic_flag_game() {
    use oss_server::lua::hud::{Message, Style};
    let conf = format!(
        "HudPack = {PACK}\n[Modules]\nAttachModules = fg_wz\n\
         [Flag]\nFlagCount = 2\nSpawnX = 512\nSpawnY = 512\nSpawnRadius = 5\nDropRadius = 1\nWinDelay = 50\n\
         [flag-announcer]\nBannerSecs = 2\n"
    );
    let dir = temp_zone_with("flag-announcer", &conf, &[("flag-announcer", ANNOUNCER)]);
    manifest(&dir, "flag-announcer", ANNOUNCER_MANIFEST);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    let b = h.join("beta-tester", false);
    h.set_ship(a, 1);
    h.set_ship(b, 2);
    oss_server::modules::game::set_freq(&mut h.zone, a, 0);
    oss_server::modules::game::set_freq(&mut h.zone, b, 1);
    // the flags spawn
    h.tick(500);
    let start = hud_msgs(&mut h, a);
    assert!(
        start.iter().any(|m| matches!(m, Message::State(s)
            if s.round == 1 && s.objective == b"Own every flag to win the round"
                && s.clock.is_some_and(|c| c.running && c.up))),
        "{start:?}"
    );
    h.take(b);

    // a picks up flag 0 and drops it
    h.at(a, 300, 300);
    touch_flag(&mut h, a, 0);
    drop_flags(&mut h, a);
    let got = banners(&hud_msgs(&mut h, a));
    assert_eq!(
        got,
        vec![
            (Style::Info, "alpha-tester has a flag for Team 0".to_owned()),
            (Style::Info, "Team 0 dropped a flag".to_owned()),
        ]
    );
    let classic = h.texts(b);
    for t in [
        "alpha-tester has a flag for Team 0",
        "Team 0 dropped a flag",
    ] {
        assert!(classic.iter().any(|c| c == t), "{t}: {classic:?}");
    }

    // a owns both flags on the map: Team 0 wins the round
    touch_flag(&mut h, a, 1);
    drop_flags(&mut h, a);
    h.take(a);
    h.take(b);
    h.tick(100);
    let msgs = hud_msgs(&mut h, a);
    assert_eq!(
        banners(&msgs),
        vec![(Style::Win, "Team 0 wins round 1".to_owned())]
    );
    assert!(msgs.contains(&Message::Point {
        freq: 0,
        delta: 1,
        pid: None
    }));
    assert!(
        msgs.iter().any(|m| matches!(m, Message::State(s)
            if s.round == 2 && s.scores == vec![(0, 1)])),
        "{msgs:?}"
    );
    assert!(h.texts(b).iter().any(|t| t == "Team 0 wins round 1"));

    // the next game: b kills a, who carries a flag
    h.tick(500);
    touch_flag(&mut h, a, 0);
    h.take(a);
    h.take(b);
    let mut buf = Vec::new();
    c2s::Death {
        killer: b.0 as i16,
        bounty: 10,
    }
    .encode(&mut buf);
    h.zone.handle_packet(a, &buf);
    h.tick(2);
    let got = banners(&hud_msgs(&mut h, a));
    assert!(
        got.contains(&(
            Style::Alert,
            "beta-tester took a flag from alpha-tester".to_owned()
        )),
        "{got:?}"
    );
    assert!(
        h.texts(b)
            .iter()
            .any(|t| t == "beta-tester took a flag from alpha-tester")
    );
}

/// The bundled zone's ctf arena, written out with `--init-zone` and its
/// commented `[Lua]` lines uncommented, runs the flag-announcer module.
#[test]
fn the_bundled_ctf_arena_runs_the_announcer_once_uncommented() {
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("oss-lua-ctf-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    let dir = TempDir(path);
    oss_server::default_zone::write_to(&dir.0).expect("init zone");
    let conf = dir.0.join("arenas/ctf/arena.conf");
    let text = std::fs::read_to_string(&conf).expect("ctf arena.conf");
    let uncommented: String = text
        .lines()
        .map(|l| match l.strip_prefix("; ") {
            Some(rest) if rest.starts_with("[ ") || rest.contains(" = ") => rest,
            _ => l,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(uncommented.contains("\n[ Lua ]\nModules = flag-announcer\n"));
    std::fs::write(&conf, uncommented).expect("write");
    let groupdef = dir.0.join("conf/groupdef.conf");
    let mut g = std::fs::read_to_string(&groupdef).expect("groupdef");
    g.push_str("\n[default]\ncmd_luastatus = 1\n");
    std::fs::write(&groupdef, g).expect("write");
    // any name and password, as in the other test zones
    let passwd = dir.0.join("conf/passwd.conf");
    let mut c = std::fs::read_to_string(&passwd).expect("passwd.conf");
    c.push_str("\n[General]\nAllowAnyLogin = yes\n");
    std::fs::write(&passwd, c).expect("write");

    // the zone as written, with its own modules.conf
    let mut h = H {
        zone: ServerBuilder::new(&dir.0).build_zone().expect("zone"),
        lo: Loopback::default(),
        t: 0,
    };
    let a = h.join_with("alpha-tester", None, Some("ctf"));
    h.take(a);
    h.chat(a, "?luastatus");
    let texts = h.texts(a);
    assert!(
        texts
            .iter()
            .any(|t| t.starts_with("flag-announcer") && t.contains("running")),
        "{texts:?}"
    );
}

/// A level whose regions are `(name, x0..x1, y0..y1)` squares of tiles.
fn level_with(regions: &[(&str, std::ops::Range<u32>, std::ops::Range<u32>)]) -> Vec<u8> {
    use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap};
    let chunks = regions
        .iter()
        .map(|(name, xs, ys)| {
            let mut tiles = RegionBitmap::new();
            for x in xs.clone() {
                for y in ys.clone() {
                    tiles.set(x, y, true);
                }
            }
            Chunk::Region(Region::new(*name, &tiles))
        })
        .collect();
    Level {
        metadata: Some(Metadata {
            reserved: 0,
            chunks,
        }),
        ..Level::default()
    }
    .to_bytes()
}

/// A zone running `module` (`main.lua` and `module.toml`) on a map with
/// the regions `base` (tiles 100–109) and `hill` (tiles 300–301 by 200).
fn manifest_zone(module: &str, main: &str, toml: &str, section: &str) -> TempDir {
    let conf = format!("[General]\nMap = test.lvl\n[{module}]\n{section}");
    let dir = temp_zone_with(module, &conf, &[(module, main)]);
    manifest(&dir, module, toml);
    std::fs::create_dir_all(dir.0.join("maps")).expect("mkdir");
    std::fs::write(
        dir.0.join("maps/test.lvl"),
        level_with(&[("base", 100..110, 100..110), ("hill", 300..302, 200..201)]),
    )
    .expect("write");
    dir
}

const MODE_TOML: &str = r#"
id = "mode"
name = "Test mode"
version = "0.1.0"
api = "0.4.0"

[[setting]]
key = "RoundSecs"
type = "int"
label = "Round length"
min = 10
max = 600
default = 60

[[setting]]
key = "On"
type = "bool"
label = "On"
default = false

[[setting]]
key = "Hold"
type = "region"
label = "Hold area"

[[setting]]
key = "Track"
type = "path"
label = "Track"
default = [[1, 1], [2, 1], [3, 1]]
"#;

const MODE_MAIN: &str = "\
on('player.enter', function(p)
  server.message(p.pid, settings.RoundSecs .. ' ' .. tostring(settings.On) .. ' '
    .. settings.Hold .. ' ' .. #settings.Track .. ' ' .. settings.Track[2].x)
end)";

fn status(h: &mut H, p: PlayerId) -> Vec<String> {
    h.take(p);
    h.chat(p, "?luastatus");
    h.texts(p)
}

/// A module with a manifest gets its settings typed and checked; a value it
/// can't read takes the default, and `?luastatus` warns of it and of a key
/// the manifest doesn't declare.
#[test]
fn a_module_reads_typed_settings_and_warns_of_bad_ones() {
    let dir = manifest_zone(
        "mode",
        MODE_MAIN,
        MODE_TOML,
        "RoundSecs = 5000\nOn = yes\nHold = hill\nTrack = 4,4; 5,4\nExtra = 1\n",
    );
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    assert!(h.texts(a).contains(&"60 true hill 2 88".to_owned()));
    let st = status(&mut h, a);
    assert!(
        st.iter()
            .any(|t| t.starts_with("mode") && t.contains("running")),
        "{st:?}"
    );
    assert!(
        st.iter()
            .any(|t| t == "  warning: setting RoundSecs: invalid"),
        "{st:?}"
    );
    assert!(
        st.iter().any(|t| t == "  warning: setting extra: unknown"),
        "{st:?}"
    );
}

/// A map-bound setting the map can't satisfy stops the module from loading,
/// and `?luastatus` says which.
#[test]
fn a_module_whose_region_the_map_lacks_does_not_run() {
    let dir = manifest_zone("mode", MODE_MAIN, MODE_TOML, "Hold = lake\n");
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    assert!(h.texts(a).iter().all(|t| !t.contains("hill")));
    let st = status(&mut h, a);
    assert!(
        st.iter()
            .any(|t| t.starts_with("mode") && t.contains("stopped")),
        "{st:?}"
    );
    assert!(
        st.iter()
            .any(|t| t.contains("setting Hold has no valid value")),
        "{st:?}"
    );
}

/// A manifest is refused when its id isn't the module's name, or it needs a
/// newer API.
#[test]
fn a_bad_manifest_stops_the_module() {
    for (toml, why) in [
        (
            MODE_TOML.replace("\"mode\"", "\"other\""),
            "not the module's name",
        ),
        (
            MODE_TOML.replace("\"0.4.0\"", "\"0.10.0\""),
            "newer than this server's",
        ),
    ] {
        let dir = manifest_zone("mode", MODE_MAIN, &toml, "Hold = hill\n");
        let mut h = H::new(&dir);
        let a = h.join("alpha-tester", false);
        let st = status(&mut h, a);
        assert!(st.iter().any(|t| t.contains("stopped")), "{st:?}");
        assert!(st.iter().any(|t| t.contains(why)), "{why}: {st:?}");
    }
}

/// map.* reads the arena map's regions.
#[test]
fn map_regions_reach_a_module() {
    let main = "\
on('player.enter', function(p)
  local b = map.region('base')
  local x, y = map.pick('hill')
  server.message(p.pid, table.concat(map.regions(), ',') .. ' ' .. b.left .. ' ' .. b.top .. ' '
    .. b.right .. ' ' .. b.bottom .. ' ' .. b.tiles .. ' ' .. tostring(map.contains('hill', x, y))
    .. ' ' .. tostring(map.contains('base', 1600, 1760)) .. ' ' .. tostring(map.region('lake')))
end)";
    let toml = "id = \"mode\"\nname = \"M\"\nversion = \"0.1.0\"\napi = \"0.4.0\"\n";
    let dir = manifest_zone("mode", main, toml, "");
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    let texts = h.texts(a);
    assert!(
        texts.contains(&"base,hill 1600 1600 1760 1760 100 true false nil".to_owned()),
        "{texts:?}"
    );
}

/// An arena message carries its sound to classic clients.
#[test]
fn an_arena_message_carries_its_sound() {
    let src = "on('player.enter', function(p) server.arena_message('Go', 7) server.arena_message('Hush') end)";
    let dir = temp_zone("sounds", &[("sounds", src)]);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    let chats = h.chats(a);
    assert!(chats.contains(&("Go".to_owned(), 7)), "{chats:?}");
    assert!(chats.contains(&("Hush".to_owned(), 0)), "{chats:?}");
}

/// The announcer counts the flag game's wins only: an enemy taking a flag
/// before the win delay, or a flag reset with no winner, is no win.
#[test]
fn the_flag_announcer_sees_no_win_without_one() {
    use oss_server::lua::hud::Style;
    let conf = format!(
        "HudPack = {PACK}\n[Modules]\nAttachModules = fg_wz\n\
         [Flag]\nFlagCount = 2\nSpawnX = 512\nSpawnY = 512\nSpawnRadius = 5\nDropRadius = 1\nWinDelay = 300\n"
    );
    let dir = temp_zone_with("flag-announcer", &conf, &[("flag-announcer", ANNOUNCER)]);
    manifest(&dir, "flag-announcer", ANNOUNCER_MANIFEST);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    let b = h.join("beta-tester", false);
    h.set_ship(a, 1);
    h.set_ship(b, 2);
    oss_server::modules::game::set_freq(&mut h.zone, a, 0);
    oss_server::modules::game::set_freq(&mut h.zone, b, 1);
    h.tick(500);
    let wins = |h: &mut H| {
        banners(&hud_msgs(h, a))
            .into_iter()
            .filter(|(s, _)| *s == Style::Win)
            .count()
    };
    wins(&mut h);

    // a owns both flags; b takes one before the win delay is up
    h.at(a, 300, 300);
    touch_flag(&mut h, a, 0);
    touch_flag(&mut h, a, 1);
    drop_flags(&mut h, a);
    h.tick(100);
    h.at(b, 300, 300);
    touch_flag(&mut h, b, 0);
    h.tick(400);
    assert_eq!(wins(&mut h), 0);

    // b drops it: a owns one and b the other; a flag reset with no winner
    drop_flags(&mut h, b);
    touch_flag(&mut h, a, 0);
    drop_flags(&mut h, a);
    h.tick(100);
    let arena = h.arena();
    oss_server::modules::flagcore::flag_reset(&mut h.zone, arena, -1, 0);
    h.tick(400);
    assert_eq!(wins(&mut h), 0);
    assert!(h.texts(b).iter().all(|t| !t.contains("wins")));
}

/// A region with no tiles has a zero box and no tile to pick; a region with
/// no name isn't listed.
#[test]
fn an_empty_region_has_a_zero_box_and_an_unnamed_one_is_not_listed() {
    let main = "\
on('player.enter', function(p)
  local ok, b = pcall(map.region, 'empty')
  server.message(p.pid, table.concat(map.regions(), ',') .. ' ' .. tostring(ok) .. ' '
    .. b.left .. ' ' .. b.top .. ' ' .. b.right .. ' ' .. b.bottom .. ' ' .. b.tiles .. ' '
    .. tostring(map.pick('empty')) .. ' ' .. tostring(map.contains('empty', 0, 0)))
end)";
    let toml = "id = \"mode\"\nname = \"M\"\nversion = \"0.1.0\"\napi = \"0.4.0\"\n";
    let dir = manifest_zone("mode", main, toml, "");
    std::fs::write(
        dir.0.join("maps/test.lvl"),
        level_with(&[
            ("empty", 0..0, 0..0),
            ("", 5..6, 5..6),
            ("base", 1..2, 1..2),
        ]),
    )
    .expect("write");
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    let texts = h.texts(a);
    assert!(
        texts.contains(&"base,empty true 0 0 0 0 0 nil false".to_owned()),
        "{texts:?}"
    );
}

/// `settings` can't be written, not even by the table library (which
/// writes past `__newindex`); the sandbox has no `rawset`.
#[test]
fn the_settings_table_cannot_be_written() {
    let main = "\
on('player.enter', function(p)
  local a = pcall(function() settings.On = true end)
  local b = pcall(table.insert, settings, 'x')
  local c = pcall(table.insert, settings, 1, 'x')
  server.message(p.pid, tostring(a) .. ' ' .. tostring(b) .. ' ' .. tostring(c) .. ' '
    .. tostring(settings.On) .. ' ' .. tostring(settings[1]) .. ' ' .. tostring(rawset))
end)";
    let dir = manifest_zone("mode", main, MODE_TOML, "Hold = hill\n");
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    let texts = h.texts(a);
    let st = status(&mut h, a);
    assert!(
        texts.contains(&"false false false false nil nil".to_owned()),
        "{texts:?} {st:?}"
    );
}

/// A reload whose manifest is refused keeps the running version and its
/// settings.
#[test]
fn a_refused_reload_keeps_the_old_settings() {
    let dir = manifest_zone(
        "mode",
        MODE_MAIN,
        MODE_TOML,
        "RoundSecs = 90\nHold = hill\n",
    );
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    assert!(h.texts(a).contains(&"90 false hill 3 40".to_owned()));
    manifest(&dir, "mode", &MODE_TOML.replace("\"0.4.0\"", "\"0.10.0\""));
    h.chat(a, "?luareload");
    let st = status(&mut h, a);
    assert!(
        st.iter()
            .any(|t| t.starts_with("mode") && t.contains("running")),
        "{st:?}"
    );
    assert!(
        st.iter().any(|t| t.contains("newer than this server's")),
        "{st:?}"
    );
    let b = h.join("beta-tester", false);
    assert!(h.texts(b).contains(&"90 false hill 3 40".to_owned()));
}

/// A real `fg_wz` win runs `flag.win` once, for the winning team, after
/// every other `FlagReset` handler (the rewards among them).
#[test]
fn a_flag_game_win_runs_flag_win_once_after_the_rewards() {
    let main = "on('flag.win', function(freq, points) server.arena_message('win ' .. freq .. ' ' .. points) end)";
    let conf = "[Modules]\nAttachModules = fg_wz\n\
         [Flag]\nFlagCount = 2\nSpawnX = 512\nSpawnY = 512\nSpawnRadius = 5\nDropRadius = 1\nWinDelay = 50\n";
    let dir = temp_zone_with("watch", conf, &[("watch", main)]);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    let b = h.join("beta-tester", false);
    h.set_ship(a, 1);
    h.set_ship(b, 2);
    oss_server::modules::game::set_freq(&mut h.zone, a, 3);
    oss_server::modules::game::set_freq(&mut h.zone, b, 1);
    // stands for the rewards: an arena handler registered after the host's
    let arena = h.arena();
    h.zone.on::<oss_server::modules::flagcore::FlagReset>(
        oss_server::registry::Owner(9999),
        oss_server::registry::Scope::Arena(arena),
        move |z, _| oss_server::modules::chat::message(z, a, "rewarded"),
    );
    h.tick(500);
    h.take(a);
    h.at(a, 300, 300);
    touch_flag(&mut h, a, 0);
    touch_flag(&mut h, a, 1);
    drop_flags(&mut h, a);
    h.tick(300);
    let texts: Vec<String> = h
        .texts(a)
        .into_iter()
        .filter(|t| t == "rewarded" || t.starts_with("win "))
        .collect();
    assert_eq!(texts, ["rewarded", "win 3 1000"], "{texts:?}");
}

/// After a `?luareload`, a win still runs `flag.win` once, after the
/// rewards, while the flags are off the map. This doesn't line the game's
/// next flag spawn up with the win; what keeps that spawn from coming first
/// is that `flag.win` runs inside the reset, before any timer can.
#[test]
fn a_flag_game_win_after_a_reload_runs_flag_win_once_with_the_flags_off_the_map() {
    let main = "on('flag.win', function(freq, points)
  local placed = 0
  for _, f in ipairs(flags.list()) do if f.x then placed = placed + 1 end end
  server.arena_message('win ' .. freq .. ' ' .. points .. ' placed ' .. placed)
end)";
    let conf = "[Modules]\nAttachModules = fg_wz\n\
         [Flag]\nFlagCount = 2\nSpawnX = 512\nSpawnY = 512\nSpawnRadius = 5\nDropRadius = 1\nWinDelay = 50\n";
    let dir = temp_zone_with("watch", conf, &[("watch", main)]);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", false);
    let b = h.join("beta-tester", false);
    h.set_ship(a, 1);
    h.set_ship(b, 2);
    oss_server::modules::game::set_freq(&mut h.zone, a, 3);
    oss_server::modules::game::set_freq(&mut h.zone, b, 1);
    // stands for the rewards: an arena handler registered after the host's
    let arena = h.arena();
    h.zone.on::<oss_server::modules::flagcore::FlagReset>(
        oss_server::registry::Owner(9999),
        oss_server::registry::Scope::Arena(arena),
        move |z, _| oss_server::modules::chat::message(z, a, "rewarded"),
    );
    h.tick(500);
    // a reload, then the win
    h.chat(a, "?luareload");
    h.tick(10);
    h.take(a);
    h.at(a, 300, 300);
    touch_flag(&mut h, a, 0);
    touch_flag(&mut h, a, 1);
    drop_flags(&mut h, a);
    h.tick(300);
    let texts: Vec<String> = h
        .texts(a)
        .into_iter()
        .filter(|t| t == "rewarded" || t.starts_with("win "))
        .collect();
    assert_eq!(texts, ["rewarded", "win 3 1000 placed 0"], "{texts:?}");
}

/// `?hud x` moves marker 0 to `x` (twice, the first soon replaced), `?hud`
/// alone removes it; `?spin n` sets the track with `n` pushers.
const MARKS_MODULE: &str = "\
command.add('hud', '', function(p, args)
  if args == '' then
    hud.marker(0, nil)
  else
    hud.marker(0, { kind = 'object', x = tonumber(args) - 1, y = 8 })
    hud.marker(0, { kind = 'object', x = tonumber(args), y = 8 })
  end
end)
command.add('spin', '', function(p, args)
  hud.track({ progress = 0.5, stops = { 0.25, 0.75 }, pushers = tonumber(args) })
end)";

fn marks_zone(src: &str) -> TempDir {
    temp_zone_with("game", &format!("HudPack = {PACK}\n"), &[("game", src)])
}

/// Markers as `(id, x)` and tracks as their pushers, `None` for removals.
type Marks = (Vec<(u8, Option<u16>)>, Vec<Option<u8>>);

fn marks(msgs: &[oss_server::lua::hud::Message]) -> Marks {
    use oss_server::lua::hud::Message;
    let mut m = Vec::new();
    let mut t = Vec::new();
    for msg in msgs {
        match msg {
            Message::Marker { id, marker } => m.push((*id, marker.as_ref().map(|k| k.x))),
            Message::Track(tr) => t.push(tr.as_ref().map(|tr| tr.pushers)),
            _ => {}
        }
    }
    (m, t)
}

#[test]
fn markers_go_at_most_ten_a_second_with_their_latest_value() {
    let dir = marks_zone(MARKS_MODULE);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    let classic = h.join("classic-pilot", false);
    h.take(a);
    h.take(classic);
    h.chat(a, "?hud 100");
    h.chat(a, "?spin 2");
    h.tick(10);
    assert_eq!(
        marks(&hud_msgs(&mut h, a)),
        (vec![(0, Some(100))], vec![Some(2)])
    );
    // changes between two checks (100 ms apart) go as the latest only
    h.chat(a, "?hud 200");
    h.chat(a, "?hud 300");
    h.tick(10);
    assert_eq!(marks(&hud_msgs(&mut h, a)), (vec![(0, Some(300))], vec![]));
    // the same value again is not sent
    h.chat(a, "?hud 300");
    h.tick(20);
    assert_eq!(marks(&hud_msgs(&mut h, a)), (vec![], vec![]));
    h.chat(a, "?hud");
    h.tick(20);
    assert_eq!(marks(&hud_msgs(&mut h, a)), (vec![(0, None)], vec![]));
    assert!(h.take(classic).1.is_empty());
}

#[test]
fn a_player_entering_gets_the_current_markers_and_track() {
    let dir = marks_zone(MARKS_MODULE);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    h.chat(a, "?hud 100");
    h.chat(a, "?spin 4");
    h.tick(10);
    let b = h.join("beta-tester", true);
    h.tick(10);
    assert_eq!(
        marks(&hud_msgs(&mut h, b)),
        (vec![(0, Some(100))], vec![Some(4)])
    );
    // a removed marker is not sent to a newcomer
    h.chat(a, "?hud");
    h.tick(20);
    let c = h.join("gamma-tester", true);
    h.tick(10);
    assert_eq!(marks(&hud_msgs(&mut h, c)), (vec![], vec![Some(4)]));
}

#[test]
fn markers_and_the_track_go_with_their_module() {
    let src = format!(
        "{MARKS_MODULE}\non('module.unload', function() hud.marker(5, {{ kind = 'zone', x = 1, y = 1 }}) end)"
    );
    let dir = marks_zone(&src);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    h.chat(a, "?hud 100");
    h.chat(a, "?spin 1");
    h.tick(10);
    h.take(a);
    std::fs::write(
        dir.0.join("arenas/(default)/arena.conf"),
        format!("[Lua]\nModules =\nHudPack = {PACK}\n"),
    )
    .expect("write");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.tick(20);
    assert_eq!(marks(&hud_msgs(&mut h, a)), (vec![(0, None)], vec![None]));
    let b = h.join("beta-tester", true);
    h.tick(20);
    assert_eq!(marks(&hud_msgs(&mut h, b)), (vec![], vec![]));
}

#[test]
fn a_reload_replaces_the_old_versions_markers() {
    let dir = marks_zone(MARKS_MODULE);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    h.chat(a, "?hud 100");
    h.chat(a, "?spin 1");
    h.tick(10);
    h.take(a);
    std::fs::write(
        dir.0.join("lua/game/main.lua"),
        "hud.marker(0, { kind = 'object', x = 50, y = 8 })",
    )
    .expect("write");
    h.chat(a, "?luareload");
    h.tick(20);
    // marker 0 moves; the track the new version doesn't set goes
    assert_eq!(
        marks(&hud_msgs(&mut h, a)),
        (vec![(0, Some(50))], vec![None])
    );
}

#[test]
fn a_player_loading_the_hud_pack_gets_the_markers_and_track() {
    let dir = marks_zone(MARKS_MODULE);
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", true);
    h.chat(a, "?hud 100");
    h.chat(a, "?spin 3");
    h.tick(10);
    let b = h.join_with("beta-tester", Some(&[]), None);
    h.tick(20);
    assert!(h.take(b).1.is_empty());
    h.want_pack(b, &ARCHIVE[..]);
    h.tick(10);
    assert_eq!(
        marks(&hud_msgs(&mut h, b)),
        (vec![(0, Some(100))], vec![Some(3)])
    );
}
