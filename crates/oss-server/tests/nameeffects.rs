//! The `nameeffects` module (spec page `name-effects` 0.1.0) with `persist`,
//! `grants` and `extension`, over the loopback: the spec's message vectors,
//! who may wear which effect, what each kind of client is sent and when,
//! `HELLO`, grants and revocations by staff through the shared `grants`
//! store, and grants and worn effects surviving a restart. Every name, pack
//! and archive here is invented for the test.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::capman::Groups;
use oss_server::modules::core as core_mod;
use oss_server::modules::grants;
use oss_server::modules::nameeffects::{self, codec::NameEffectsError, codec::NameEffectsMessage};
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

// ---- the spec's vectors --------------------------------------------------------

const MESSAGES: &str = include_str!("vectors/extensions/name-effects/messages.json");

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn entries_json(e: &[(u16, u8)]) -> serde_json::Value {
    e.iter()
        .map(|&(pid, effect)| serde_json::json!({ "pid": pid, "effect": effect }))
        .collect()
}

fn to_json(m: &NameEffectsMessage) -> serde_json::Value {
    match m {
        NameEffectsMessage::Hello => serde_json::json!({ "msg": "hello" }),
        NameEffectsMessage::All(e) => {
            serde_json::json!({ "msg": "all", "entries": entries_json(e) })
        }
        NameEffectsMessage::Set(e) => {
            serde_json::json!({ "msg": "set", "entries": entries_json(e) })
        }
    }
}

/// The message a vector describes, or `None` when a value can't be held by
/// the wire types at all (a pid over 65535, an effect over 255), which an
/// encoder refuses as malformed.
fn from_json(v: &serde_json::Value) -> Option<NameEffectsMessage> {
    let entries = || -> Option<Vec<(u16, u8)>> {
        v["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(|e| {
                Some((
                    u16::try_from(e["pid"].as_u64()?).ok()?,
                    u8::try_from(e["effect"].as_u64()?).ok()?,
                ))
            })
            .collect()
    };
    Some(match v["msg"].as_str().expect("msg") {
        "hello" => NameEffectsMessage::Hello,
        "all" => NameEffectsMessage::All(entries()?),
        "set" => NameEffectsMessage::Set(entries()?),
        other => panic!("unknown msg {other}"),
    })
}

fn result_json<T>(
    r: Result<T, NameEffectsError>,
    ok: impl FnOnce(T) -> serde_json::Value,
) -> serde_json::Value {
    match r {
        Ok(v) => serde_json::json!({ "ok": ok(v) }),
        Err(e) => serde_json::json!({ "error": e.code() }),
    }
}

#[test]
fn message_vectors() {
    let doc: serde_json::Value = serde_json::from_str(MESSAGES).expect("json");
    let cases = doc["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 32, "the vendored messages.json has 32 cases");
    for case in cases {
        let id = case["id"].as_str().expect("id");
        let got = match case["op"].as_str().expect("op") {
            "decode" => {
                let bytes = unhex(case["input"]["payload_hex"].as_str().expect("hex"));
                result_json(NameEffectsMessage::decode(&bytes), |m| to_json(&m))
            }
            "encode" => match from_json(&case["input"]["message"]) {
                Some(msg) => result_json(
                    msg.encode(),
                    |b| serde_json::json!({ "payload_hex": hex(&b) }),
                ),
                None => serde_json::json!({ "error": "malformed" }),
            },
            other => panic!("{id}: unknown op {other}"),
        };
        assert_eq!(got, case["expect"], "{id}");
    }
}

// ---- the module over the loopback ------------------------------------------------

/// An invented pack archive, one the zone's pack checks take.
static ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive("example.test-fx", "1.0.0", "", &[]));
const PACK: &str = "example.test-fx";
/// The pack's index in a holding client's session: the only pack offered.
const PACK_IDX: u16 = 0;

const GLOBAL: &str = "\
[Chat]
MessageReliable = 1
[Packs]
Optional = example.test-fx 1.0.0
[NameEffects]
Pack = example.test-fx
Effect1 = Flames
Effect2 = Sparkles
Effect3 = Smoke
Effect4 = Arcs
Effect6 = Orbit
Free = 1 2
Staff = 3
[NameEffectSquads]
Vanguard = 4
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
        "oss-nameeffects-{}-{nanos}-{n}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: [(&str, &[u8]); 6] = [
        ("conf/global.conf", GLOBAL.as_bytes()),
        // The invented staff login `keeper` / `x`, sysop by `staff.conf`.
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[Users]\nkeeper = ed2e7ed23c22c5651ce22dffe5a737e2\n",
        ),
        (
            "conf/groupdef.conf",
            b"[default]\ncmd_go = 1\ncmd_nameeffect = 1\n[sysop]\ncmd_go = 1\ncmd_nameeffect = 1\ncmd_grant = 1\ncmd_revoke = 1\ncmd_grants = 1\n",
        ),
        ("conf/staff.conf", b"[(global)]\nkeeper = sysop\n"),
        ("arenas/(default)/arena.conf", b""),
        ("packs/example.test-fx-1.0.0.zip", &ARCHIVE[..]),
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

/// How a test client talks to the zone.
#[derive(Clone, Copy, PartialEq)]
enum Client {
    /// Never sends CAPS: Continuum, for one.
    Classic,
    /// Completes the handshake but doesn't hold the pack.
    NoPack,
    /// Completes the handshake and holds the pack.
    Packed,
}

#[derive(Default, Debug)]
struct Got {
    /// Name-effects messages on the pack's index.
    msgs: Vec<NameEffectsMessage>,
    /// `DATA` on any other index.
    other_data: usize,
    chat: Vec<String>,
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["grants", "extension", "nameeffects"]);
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
        self.tick(2);
    }

    fn login(&mut self, name: &str, client: Client) -> PlayerId {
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
        if client != Client::Classic {
            let packs = if client == Client::Packed {
                vec![PackEntry {
                    id: PACK.into(),
                    version: [1, 0, 0],
                    sha256: sha256(&ARCHIVE[..]),
                }]
            } else {
                vec![]
            };
            let caps = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities::default(),
                packs,
            }));
            self.send(p, &caps.encode(Via::DATAGRAM).expect("encode"));
        }
        p
    }

    fn go(&mut self, p: PlayerId, arena: &str) {
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: if arena.is_empty() {
                c2s::arena_type::ANY_PUBLIC
            } else {
                c2s::arena_type::NAMED
            },
            arena: FixedStr::new(arena.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
    }

    /// Logs in as `name`, does the handshake `client` does and enters the
    /// public arena. What it was sent so far is dropped.
    fn join(&mut self, name: &str, client: Client) -> PlayerId {
        let p = self.login(name, client);
        self.go(p, "");
        self.take(p);
        p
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

    fn data(&mut self, p: PlayerId, payload: &[u8]) {
        let f = Frame::data(PACK_IDX, payload.to_vec());
        self.send(p, &f.encode(Via::DATAGRAM).expect("encode"));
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
                    let f = Frame::decode(&d, Via::DATAGRAM).expect("valid frame");
                    if let Message::Data(b) = f.message {
                        if f.pack_idx == PACK_IDX {
                            got.msgs
                                .push(NameEffectsMessage::decode(&b).expect("valid message"));
                        } else {
                            got.other_data += 1;
                        }
                    }
                }
                _ => {}
            }
        }
        got
    }
}

fn set(p: PlayerId, effect: u8) -> NameEffectsMessage {
    NameEffectsMessage::Set(vec![(p.0, effect)])
}

#[test]
fn a_worn_effect_reaches_every_holder_and_only_them() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("Ace", Client::Packed);
    let b = h.join("Bee", Client::Packed);
    let c = h.join("Cee", Client::Classic);
    let d = h.join("Dee", Client::NoPack);

    h.command(a, "?nameeffect");
    let got = h.take(a);
    assert!(
        got.chat[0].contains("Flames (1), Sparkles (2)"),
        "{:?}",
        got.chat
    );
    assert!(
        !got.chat[0].contains("Orbit"),
        "not granted: {:?}",
        got.chat
    );

    h.command(a, "?nameeffect sparkles");
    assert_eq!(h.take(a).msgs, [set(a, 2)], "the wearer too");
    assert_eq!(h.take(b).msgs, [set(a, 2)]);
    for p in [c, d] {
        let got = h.take(p);
        assert!(got.msgs.is_empty() && got.other_data == 0, "plain names");
    }

    // Wearing the same again tells nobody anything new.
    h.command(a, "?nameeffect 2");
    assert!(h.take(b).msgs.is_empty());

    // Only effects the player may wear.
    h.command(a, "?nameeffect orbit");
    let got = h.take(a);
    assert!(got.msgs.is_empty());
    assert!(
        got.chat.iter().any(|l| l.contains("not yours")),
        "{:?}",
        got.chat
    );

    // A newcomer holding the pack gets the whole table on entering, and the
    // holders already there hear of the newcomer's effect.
    h.command(b, "?nameeffect flames");
    h.take(a);
    h.take(b);
    let e = h.login("Eve", Client::Packed);
    h.go(e, "");
    assert_eq!(
        h.take(e).msgs,
        [NameEffectsMessage::All(vec![(a.0, 2), (b.0, 1)])]
    );
    assert!(h.take(a).msgs.is_empty(), "Eve wears none");

    // Off: everyone holding the pack is told.
    h.command(a, "?nameeffect off");
    assert_eq!(h.take(b).msgs, [set(a, 0)]);
    assert_eq!(h.take(e).msgs, [set(a, 0)]);
}

#[test]
fn entering_and_leaving_an_arena() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("Ace", Client::Packed);
    let b = h.join("Bee", Client::Packed);
    h.command(a, "?nameeffect flames");
    h.take(a);
    h.take(b);

    // Ace goes to another arena: Bee is told Ace's pid is plain now, and
    // Ace gets that arena's table, where nobody else wears one.
    h.go(a, "other");
    assert_eq!(h.take(b).msgs, [set(a, 0)]);
    assert_eq!(
        h.take(a).msgs,
        [NameEffectsMessage::All(vec![(a.0, 1)])],
        "only its own arena"
    );

    // Back again: Bee hears of it, Ace gets both.
    h.command(b, "?nameeffect sparkles");
    h.take(b);
    assert!(h.take(a).msgs.is_empty(), "another arena hears nothing");
    h.go(a, "");
    assert_eq!(h.take(b).msgs, [set(a, 1)]);
    let mut all = h.take(a).msgs;
    if let Some(NameEffectsMessage::All(e)) = all.first_mut() {
        e.sort_unstable();
    }
    assert_eq!(all, [NameEffectsMessage::All(vec![(a.0, 1), (b.0, 2)])]);
}

#[test]
fn hello_is_answered_at_most_once_a_second_and_never_dropped() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("Ace", Client::Packed);
    let b = h.join("Bee", Client::Packed);
    h.command(a, "?nameeffect 1");
    h.take(a);
    h.take(b);
    let all = || vec![NameEffectsMessage::All(vec![(a.0, 1)])];

    // Just entered: the table went out then, so a HELLO at once waits for
    // the second to be up, and a second one while it waits adds nothing.
    h.data(b, &[nameeffects::codec::HELLO]);
    h.data(b, &[nameeffects::codec::HELLO]);
    assert!(h.take(b).msgs.is_empty());
    h.tick(50);
    assert!(h.take(b).msgs.is_empty(), "not before the second is up");
    h.tick(60);
    assert_eq!(h.take(b).msgs, all(), "answered once, when it is up");
    assert!(h.take(a).msgs.is_empty(), "the answer goes to Bee alone");

    // A second later a HELLO is answered at once.
    h.tick(100);
    h.data(b, &[nameeffects::codec::HELLO]);
    assert_eq!(h.take(b).msgs, all());
    h.tick(200);
    assert!(h.take(b).msgs.is_empty(), "nothing waits after an answer");

    // A waiting answer is dropped when the player leaves the arena: the
    // next arena's entry sends its own table.
    h.data(b, &[nameeffects::codec::HELLO]);
    assert_eq!(h.take(b).msgs, all(), "over a second since the last");
    h.data(b, &[nameeffects::codec::HELLO]);
    h.go(b, "elsewhere");
    assert_eq!(h.take(b).msgs, [NameEffectsMessage::All(vec![])]);
    h.tick(200);
    assert!(h.take(b).msgs.is_empty(), "the waiting answer was dropped");

    // A timer left from before a leave answers nothing: Bee leaves and
    // comes back within the second, is answered at once, and a HELLO right
    // after waits a full second from that answer.
    h.tick(100);
    h.data(b, &[nameeffects::codec::HELLO]);
    assert_eq!(h.take(b).msgs, [NameEffectsMessage::All(vec![])]);
    h.data(b, &[nameeffects::codec::HELLO]);
    h.tick(40);
    h.go(b, "");
    assert_eq!(h.take(b).msgs, all(), "the entry's table");
    h.data(b, &[nameeffects::codec::HELLO]);
    // (`go` takes 20 ticks: the old timer was due 40 ticks from here, the
    // new one is due about 80 from here.)
    h.tick(10);
    h.data(b, &[nameeffects::codec::HELLO]);
    h.tick(40);
    assert!(h.take(b).msgs.is_empty(), "the old timer answers nothing");
    h.tick(50);
    assert_eq!(h.take(b).msgs, all(), "answered when its own second is up");
    h.go(b, "elsewhere");
    h.take(b);

    // Anything else from a client changes nothing.
    h.go(b, "");
    h.take(b);
    h.tick(100);
    h.data(
        b,
        &NameEffectsMessage::Set(vec![(a.0, 0)])
            .encode()
            .expect("encode"),
    );
    h.data(b, &[0x7f, 1, 2]);
    h.tick(200);
    assert!(h.take(a).msgs.is_empty());
    assert!(h.take(b).msgs.is_empty());
    assert_eq!(nameeffects::worn(&h.zone, a), Some(1));
}

#[test]
fn a_staff_effect_comes_off_when_its_wearer_leaves_staff() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let boss = h.join("keeper", Client::Packed);
    let a = h.join("Ace", Client::Packed);
    h.take(boss);
    h.take(a);

    h.command(boss, "?nameeffect smoke");
    assert_eq!(h.take(a).msgs, [NameEffectsMessage::Set(vec![(boss.0, 3)])]);

    // Out of staff mid-session: it comes off at once, for everyone, and
    // the choice is not kept.
    let g = h.zone.iface::<dyn Groups>().expect("capman");
    g.remove_group(&mut h.zone, boss, "test");
    h.tick(2);
    assert_eq!(h.take(a).msgs, [NameEffectsMessage::Set(vec![(boss.0, 0)])]);
    assert_eq!(nameeffects::worn(&h.zone, boss), None);
    h.command(a, "?nameeffect smoke");
    assert_eq!(nameeffects::worn(&h.zone, a), None, "not Ace's either");

    // Made staff mid-session: it may be worn.
    g.set_temp_group(&mut h.zone, a, "sysop");
    h.tick(2);
    h.command(a, "?nameeffect smoke");
    assert_eq!(nameeffects::worn(&h.zone, a), Some(3));
}

#[test]
fn a_squad_effect_comes_off_when_its_wearer_leaves_the_squad() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("Ace", Client::Packed);
    let b = h.join("Bee", Client::Packed);
    h.take(a);
    h.take(b);

    h.command(a, "?nameeffect arcs");
    assert_eq!(nameeffects::worn(&h.zone, a), None, "not in Vanguard");

    // Joining the squad mid-session makes its effect wearable.
    core_mod::set_squad(&mut h.zone, a, "vanguard");
    h.tick(2);
    h.command(a, "?nameeffect arcs");
    assert_eq!(h.take(b).msgs, [NameEffectsMessage::Set(vec![(a.0, 4)])]);

    // Another squad: it comes off, for everyone.
    core_mod::set_squad(&mut h.zone, a, "Others");
    h.tick(2);
    assert_eq!(h.take(b).msgs, [NameEffectsMessage::Set(vec![(a.0, 0)])]);
    assert_eq!(nameeffects::worn(&h.zone, a), None);

    // A free effect is untouched by a squad change.
    h.command(a, "?nameeffect flames");
    h.take(b);
    core_mod::set_squad(&mut h.zone, a, "");
    h.tick(2);
    assert!(h.take(b).msgs.is_empty());
    assert_eq!(nameeffects::worn(&h.zone, a), Some(1));
}

#[test]
fn staff_grant_and_revoke_through_the_shared_store_and_it_lasts_a_restart() {
    let dir = temp_zone();
    {
        let mut h = H::new(&dir);
        let boss = h.join("keeper", Client::Packed);
        let a = h.join("Ace", Client::Packed);

        // A player can't grant.
        h.command(a, "?grant name-effect Ace:Orbit");
        assert!(h.take(a).msgs.is_empty());
        assert_eq!(
            grants::held_by_name(&h.zone, "ace", "name-effect"),
            Ok(vec![])
        );

        // Staff can; Ace wears it at once, wearing nothing.
        h.command(boss, "?grant name-effect ace:orbit for the test event");
        let got = h.take(boss);
        assert!(
            got.chat
                .iter()
                .any(|l| l.contains("Granted name-effect 6 to ace")),
            "{:?}",
            got.chat
        );
        assert_eq!(got.msgs, [set(a, 6)]);
        assert_eq!(h.take(a).msgs, [set(a, 6)]);
        assert_eq!(
            grants::held_by_name(&h.zone, "ACE", "name-effect"),
            Ok(vec![6])
        );
        h.command(boss, "?grants Ace");
        assert!(
            h.take(boss)
                .chat
                .iter()
                .any(|l| l.contains("name-effect: Orbit (6)")),
            "?grants lists it"
        );

        // A grant while wearing another doesn't change what is worn.
        h.command(a, "?nameeffect flames");
        h.take(a);
        h.take(boss);
        grants::revoke(&mut h.zone, "name-effect", "ace", 6).expect("revoke");
        assert!(h.take(boss).msgs.is_empty(), "flames are free, still worn");
        grants::grant(&mut h.zone, "name-effect", "ace", 6, "test", "").expect("grant");
        assert!(h.take(boss).msgs.is_empty());
        h.command(a, "?nameeffect orbit");
        h.take(a);
        h.take(boss);
    }
    // After a restart: the grant and the worn effect are kept.
    {
        let mut h = H::new(&dir);
        let boss = h.join("keeper", Client::Packed);
        let a = h.login("Ace", Client::Packed);
        h.go(a, "");
        assert_eq!(h.take(boss).msgs, [set(a, 6)]);
        let mut all = h.take(a).msgs;
        assert_eq!(all.len(), 1);
        assert_eq!(all.pop(), Some(NameEffectsMessage::All(vec![(a.0, 6)])));

        // Revoked: it comes off, and every holder sees a plain name.
        h.command(boss, "?revoke name-effect Ace:Orbit");
        assert!(h.take(boss).msgs.contains(&set(a, 0)));
        assert_eq!(h.take(a).msgs, [set(a, 0)]);
        h.command(a, "?nameeffect 6");
        assert!(h.take(a).chat.iter().any(|l| l.contains("not yours")));
        assert_eq!(
            grants::held_by_name(&h.zone, "Ace", "name-effect"),
            Ok(vec![])
        );
    }
}

#[test]
fn it_needs_grants() {
    let dir = temp_zone();
    let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
    modules.extend(["extension", "nameeffects"]);
    let err = ServerBuilder::new(&dir.0)
        .modules(modules)
        .build_zone()
        .err()
        .expect("nameeffects without grants fails to load");
    assert!(format!("{err}").contains("load grants first"), "{err}");
}
