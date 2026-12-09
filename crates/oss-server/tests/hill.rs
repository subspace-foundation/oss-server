//! The `hill` module: the spec's message vectors, the rules of the game, and
//! a zone running it, with the pack sent its state and every client told in
//! arena messages. Every name, pack and archive here is invented for the
//! test.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::hill::codec::{EventKind, HillError, HillMessage, State};
use oss_server::modules::hill::{DEFAULT_PACK_ID, Game, Settings};
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId, Ship};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

// ---- the spec's vectors --------------------------------------------------------

const MESSAGES: &str = include_str!("vectors/extensions/hill/messages.json");

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn freq_json(f: Option<u16>) -> serde_json::Value {
    f.map_or(serde_json::Value::Null, serde_json::Value::from)
}

fn kind_name(k: EventKind) -> &'static str {
    match k {
        EventKind::Taken => "taken",
        EventKind::Won => "won",
        EventKind::Round => "round",
    }
}

fn to_json(m: &HillMessage) -> serde_json::Value {
    match m {
        HillMessage::State(s) => serde_json::json!({
            "msg": "state", "x": s.x, "y": s.y, "radius": s.radius,
            "owner": freq_json(s.owner), "capturing": freq_json(s.capturing),
            "progress": s.progress, "contested": s.contested, "paused": s.paused,
            "target": s.target,
            "scores": s.scores.iter().map(|&(f, v)| serde_json::json!({"freq": f, "score": v})).collect::<Vec<_>>(),
        }),
        HillMessage::Event { kind, freq } => serde_json::json!({
            "msg": "event", "kind": kind_name(*kind), "freq": freq_json(*freq),
        }),
    }
}

fn from_json(v: &serde_json::Value) -> HillMessage {
    let n = |k: &str| v[k].as_u64().expect("number") as u16;
    let f = |k: &str| v[k].as_u64().map(|x| x as u16);
    match v["msg"].as_str().expect("msg") {
        "state" => HillMessage::State(State {
            x: n("x"),
            y: n("y"),
            radius: n("radius"),
            owner: f("owner"),
            capturing: f("capturing"),
            progress: v["progress"].as_u64().expect("progress") as u8,
            contested: v["contested"].as_bool().expect("contested"),
            paused: v["paused"].as_bool().expect("paused"),
            target: n("target"),
            scores: v["scores"]
                .as_array()
                .expect("scores")
                .iter()
                .map(|r| {
                    (
                        r["freq"].as_u64().expect("freq") as u16,
                        r["score"].as_u64().expect("score") as u16,
                    )
                })
                .collect(),
        }),
        "event" => HillMessage::Event {
            kind: match v["kind"].as_str().expect("kind") {
                "taken" => EventKind::Taken,
                "won" => EventKind::Won,
                _ => EventKind::Round,
            },
            freq: f("freq"),
        },
        other => panic!("unknown msg {other}"),
    }
}

fn result_json<T>(
    r: Result<T, HillError>,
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
    assert_eq!(cases.len(), 41, "the vendored messages.json has 41 cases");
    for case in cases {
        let id = case["id"].as_str().expect("id");
        let got = match case["op"].as_str().expect("op") {
            "decode" => {
                let bytes = unhex(case["input"]["payload_hex"].as_str().expect("hex"));
                result_json(HillMessage::decode(&bytes), |m| to_json(&m))
            }
            "encode" => {
                let msg = from_json(&case["input"]["message"]);
                result_json(
                    msg.encode(),
                    |b| serde_json::json!({ "payload_hex": hex(&b) }),
                )
            }
            other => panic!("{id}: unknown op {other}"),
        };
        assert_eq!(got, case["expect"], "{id}");
    }
}

// ---- the rules ---------------------------------------------------------------

fn rules() -> Settings {
    Settings {
        x: 1608,
        y: 1608,
        radius: 80,
        capture_ticks: 200,
        target: 3,
        pause_ticks: 100,
        pack: DEFAULT_PACK_ID.into(),
    }
}

/// Runs `secs` seconds in steps of 10 ticks, collecting the events.
fn run(g: &mut Game, s: &Settings, inside: &[u16], ticks: u64) -> Vec<(EventKind, Option<u16>)> {
    let mut out = Vec::new();
    for _ in 0..ticks / 10 {
        out.extend(g.step(s, inside, 10));
    }
    out
}

#[test]
fn a_team_alone_takes_the_ring_and_scores_each_second() {
    let s = rules();
    let mut g = Game::default();
    assert!(run(&mut g, &s, &[1], 190).is_empty());
    assert_eq!(g.capturing, Some(1));
    assert_eq!(g.state(&s).progress, (190 * 255 / 200) as u8);
    assert_eq!(run(&mut g, &s, &[1], 10), vec![(EventKind::Taken, Some(1))]);
    assert_eq!(
        (g.owner, g.capturing, g.state(&s).progress),
        (Some(1), None, 0)
    );
    // the owner scores whether or not it stays in the ring
    run(&mut g, &s, &[], 200);
    assert_eq!(g.scores.get(&1), Some(&2));
}

#[test]
fn a_contested_ring_freezes() {
    let s = rules();
    let mut g = Game::default();
    run(&mut g, &s, &[1], 100);
    let before = g.clone();
    run(&mut g, &s, &[1, 2, 1], 500);
    assert!(g.contested);
    assert_eq!(
        (g.capturing, g.progress, g.owner),
        (before.capturing, before.progress, None)
    );
    assert!(g.state(&s).contested);
    // an owner in a contested ring doesn't score
    let mut g = Game::default();
    run(&mut g, &s, &[1], 200);
    run(&mut g, &s, &[1, 2], 1000);
    assert_eq!(g.scores.get(&1), None);
}

#[test]
fn another_team_must_first_undo_the_capture() {
    let s = rules();
    let mut g = Game::default();
    run(&mut g, &s, &[1], 100);
    run(&mut g, &s, &[2], 90);
    assert_eq!(g.capturing, Some(1), "freq 1's progress falls first");
    run(&mut g, &s, &[2], 10);
    assert_eq!((g.capturing, g.progress), (None, 0));
    run(&mut g, &s, &[2], 10);
    assert_eq!(g.capturing, Some(2));
}

#[test]
fn progress_falls_at_half_rate_when_empty_and_full_rate_when_the_owner_returns() {
    let s = rules();
    let mut g = Game::default();
    run(&mut g, &s, &[1], 100);
    run(&mut g, &s, &[], 100);
    assert_eq!(g.progress, 50);
    run(&mut g, &s, &[], 100);
    assert_eq!((g.capturing, g.progress), (None, 0));

    // freq 2 owns; freq 1 half takes it; freq 2 coming back undoes it at full rate
    let mut g = Game::default();
    run(&mut g, &s, &[2], 200);
    run(&mut g, &s, &[1], 100);
    run(&mut g, &s, &[2], 50);
    assert_eq!((g.capturing, g.progress), (Some(1), 50));
}

#[test]
fn reaching_the_target_wins_pauses_and_starts_a_new_round() {
    let s = rules();
    let mut g = Game::default();
    let mut events = run(&mut g, &s, &[4], 500);
    assert_eq!(
        events,
        vec![(EventKind::Taken, Some(4)), (EventKind::Won, Some(4))]
    );
    let st = g.state(&s);
    assert!(st.paused);
    assert_eq!(st.scores, vec![(4, 3)]);
    // nothing changes while paused
    events = run(&mut g, &s, &[5], 90);
    assert!(events.is_empty());
    assert_eq!(g.scores.get(&4), Some(&3));
    assert_eq!(run(&mut g, &s, &[5], 10), vec![(EventKind::Round, None)]);
    assert_eq!(g, Game::default());
}

#[test]
fn state_rows_are_highest_first_and_at_most_eight() {
    let s = Settings {
        target: 60000,
        ..rules()
    };
    let mut g = Game::default();
    for f in 0..10u16 {
        g.scores.insert(f, f % 4);
    }
    let st = g.state(&s);
    assert_eq!(st.scores.len(), 8);
    assert_eq!(&st.scores[..3], &[(3, 3), (7, 3), (2, 2)]);
    HillMessage::State(st)
        .encode()
        .expect("a state the module makes always encodes");
}

// ---- a zone running the hill ----------------------------------------------------

/// An invented pack archive, one the zone's pack checks take.
static ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive("foundation.hill", "1.0.0", "", &[]));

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
    let dir = std::env::temp_dir().join(format!("oss-hill-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: [(&str, &[u8]); 7] = [
        (
            "conf/global.conf",
            b"[Chat]\nMessageReliable = 1\n[Packs]\nOptional = foundation.hill 1.0.0\n",
        ),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", b"[default]\ncmd_go = 1\n"),
        ("conf/staff.conf", b""),
        (
            "arenas/(default)/arena.conf",
            b"[Hill]\nX = 100\nY = 100\nRadius = 5\nCaptureSecs = 2\nTarget = 3\nPauseSecs = 1\n",
        ),
        ("arenas/nohill/arena.conf", b"[Misc]\nA = 1\n"),
        ("packs/foundation.hill-1.0.0.zip", &ARCHIVE[..]),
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

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "hill"]);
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
                    id: DEFAULT_PACK_ID.into(),
                    version: [1, 0, 0],
                    sha256: sha256(&ARCHIVE[..]),
                }],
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
            arena_type: if arena.is_some() { -3 } else { -1 },
            arena: FixedStr::new(arena.unwrap_or("").as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        self.lo.take(p);
        p
    }

    /// Puts `p` in a ship on `freq` at `(x, y)` pixels.
    fn place(&mut self, p: PlayerId, freq: u16, x: i16, y: i16) {
        let pl = self.zone.players.get_mut(p).expect("player");
        pl.ship = Ship(1);
        pl.freq = freq;
        pl.pos.x = x;
        pl.pos.y = y;
    }

    /// The hill messages and the arena texts `p` was sent since the last call.
    fn take(&mut self, p: PlayerId) -> (Vec<HillMessage>, Vec<String>) {
        let mut msgs = Vec::new();
        let mut texts = Vec::new();
        for (d, _) in self.lo.take(p) {
            if d.first() == Some(&ext::TYPE) {
                let f = Frame::decode(&d, Via::DATAGRAM).expect("valid frame");
                if let Message::Data(payload) = f.message {
                    msgs.push(HillMessage::decode(&payload).expect("valid hill payload"));
                }
            } else if d.first() == Some(&s2c::kind::CHAT) {
                let c = S2CChat::decode(&d).expect("chat").0;
                texts.push(String::from_utf8_lossy(&c.text).into_owned());
            }
        }
        (msgs, texts)
    }
}

fn states(msgs: &[HillMessage]) -> Vec<&State> {
    msgs.iter()
        .filter_map(|m| match m {
            HillMessage::State(s) => Some(s),
            HillMessage::Event { .. } => None,
        })
        .collect()
}

#[test]
fn the_pack_gets_state_every_second_and_classic_clients_get_nothing_but_chat() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let alpha = h.join("alpha-tester", true, None);
    let classic = h.join("classic-pilot", false, None);
    h.take(alpha);
    h.tick(300);
    let (msgs, _) = h.take(alpha);
    let st = states(&msgs);
    assert!(
        (3..=4).contains(&st.len()),
        "an idle hill is sent once a second, got {}",
        st.len()
    );
    assert_eq!(
        (st[0].x, st[0].y, st[0].radius, st[0].target),
        (1608, 1608, 80, 3)
    );
    assert_eq!(st[0].owner, None);
    let (msgs, _) = h.take(classic);
    assert!(msgs.is_empty());
}

#[test]
fn players_in_the_ring_take_it_and_win_and_everyone_is_told() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let alpha = h.join("alpha-tester", true, None);
    let classic = h.join("classic-pilot", false, None);
    let spec = h.join("spec-pilot", true, None);
    // a spectator in the ring doesn't count; neither does a ship outside it
    {
        let pl = h.zone.players.get_mut(spec).expect("spec");
        pl.pos.x = 1608;
        pl.pos.y = 1608;
    }
    h.place(classic, 2, 1608 + 81, 1608);
    h.place(alpha, 1, 1608, 1608 + 79);
    h.tick(150);
    let (msgs, _) = h.take(alpha);
    let last = *states(&msgs).last().expect("states");
    assert_eq!(last.capturing, Some(1));
    assert!(last.progress > 100 && !last.contested);
    assert!(states(&msgs).len() > 5, "progress is sent as it changes");

    h.tick(100);
    let (msgs, _) = h.take(alpha);
    assert!(msgs.contains(&HillMessage::Event {
        kind: EventKind::Taken,
        freq: Some(1)
    }));
    let (msgs, texts) = h.take(classic);
    assert!(msgs.is_empty());
    assert!(
        texts.iter().any(|t| t.contains("freq 1 took the ring")),
        "{texts:?}"
    );

    // three points later freq 1 wins, then a new round starts
    h.tick(310);
    let (msgs, _) = h.take(alpha);
    assert!(msgs.contains(&HillMessage::Event {
        kind: EventKind::Won,
        freq: Some(1)
    }));
    assert!(
        states(&msgs)
            .iter()
            .any(|s| s.paused && s.scores == vec![(1, 3)])
    );
    let (_, texts) = h.take(classic);
    assert!(texts.iter().any(|t| t.contains("freq 1 wins")), "{texts:?}");
    h.tick(150);
    let (msgs, _) = h.take(alpha);
    assert!(msgs.contains(&HillMessage::Event {
        kind: EventKind::Round,
        freq: None
    }));
}

#[test]
fn two_teams_in_the_ring_contest_it() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let alpha = h.join("alpha-tester", true, None);
    let beta = h.join("beta-tester", true, None);
    h.place(alpha, 1, 1600, 1600);
    h.place(beta, 2, 1620, 1620);
    h.tick(400);
    let (msgs, _) = h.take(beta);
    let last = *states(&msgs).last().expect("states");
    assert!(last.contested);
    assert_eq!((last.owner, last.capturing), (None, None));
}

#[test]
fn an_arena_without_a_hill_sends_nothing() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let alpha = h.join("alpha-tester", true, Some("nohill"));
    h.place(alpha, 1, 1608, 1608);
    h.tick(300);
    let (msgs, texts) = h.take(alpha);
    assert!(msgs.is_empty());
    assert!(texts.iter().all(|t| !t.starts_with("Hill")));
}

#[test]
fn client_data_on_the_pack_changes_nothing() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let alpha = h.join("alpha-tester", true, None);
    for payload in [
        vec![0x12, 0x01, 0x01, 0x00],
        vec![0x11; 40],
        vec![],
        vec![0xFF; 300],
    ] {
        let bytes = Frame::data(0, payload)
            .encode(Via::DATAGRAM)
            .expect("encode");
        h.zone.handle_packet(alpha, &bytes);
    }
    h.tick(300);
    let (msgs, _) = h.take(alpha);
    assert!(
        states(&msgs)
            .iter()
            .all(|s| s.owner.is_none() && s.capturing.is_none())
    );
}
