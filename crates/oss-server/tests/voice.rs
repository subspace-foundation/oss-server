//! The `voice` module: Voice Menu requests broadcast to the arena's players
//! who hold the pack, the clip and rate checks, and payloads that must not
//! hurt the zone. Every name, pack and archive here is invented for the test.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::voice::{NACK_INVALID_CLIP, VoiceMessage};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::pack_archive;
use oss_server::modules::voice::PACK_ID;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

/// An invented pack archive, one the zone's pack checks take.
static ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive("example.voice-menu", "1.0.0", "", &[]));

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
    let dir = std::env::temp_dir().join(format!("oss-voice-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: [(&str, &[u8]); 7] = [
        (
            "conf/global.conf",
            b"[Chat]\nMessageReliable = 1\n[Packs]\nOptional = example.voice-menu 1.0.0\n",
        ),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", b"[default]\ncmd_go = 1\n"),
        ("conf/staff.conf", b""),
        ("arenas/(default)/arena.conf", b"[Misc]\nA = 1\n"),
        (
            "arenas/fourclips/arena.conf",
            b"[VoiceMenu]\nClips = 4\nInterval = 50\n",
        ),
        ("packs/example.voice-menu-1.0.0.zip", &ARCHIVE[..]),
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
    /// Never sends CAPS.
    Classic,
    /// Completes the handshake but doesn't have the pack.
    NoPack,
    /// Completes the handshake and lists the pack in its CAPS.
    Packed,
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "voice"]);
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

    fn frame(&mut self, p: PlayerId, f: Frame) {
        let bytes = f.encode(Via::DATAGRAM).expect("encode");
        self.send(p, &bytes);
    }

    /// Logs in, does the handshake `client` does, and enters `arena` (the
    /// public arena for `None`).
    fn join(&mut self, name: &str, client: Client, arena: Option<&str>) -> PlayerId {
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
                    id: PACK_ID.into(),
                    version: [1, 0, 0],
                    sha256: sha256(&ARCHIVE[..]),
                }]
            } else {
                vec![]
            };
            self.frame(
                p,
                Frame::control(Message::Caps(Caps {
                    ext_protocol: 1,
                    api_version: 1,
                    caps: Capabilities::default(),
                    packs,
                })),
            );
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
        let a = self
            .zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("in an arena");
        assert!(self.zone.players.get(p).expect("player").is_playing_in(a));
        self.lo.take(p);
        p
    }

    /// Sends a Voice Menu payload on the pack's `pack_idx` (0: it's the only
    /// pack offered).
    fn voice(&mut self, p: PlayerId, payload: &[u8]) {
        self.frame(p, Frame::data(0, payload.to_vec()));
    }

    fn play_req(&mut self, p: PlayerId, clip_id: u8) {
        let payload = VoiceMessage::PlayReq { clip_id }.encode().expect("encode");
        self.voice(p, &payload);
    }

    /// Every extension frame `p` was sent since the last call.
    fn ext_frames(&mut self, p: PlayerId) -> Vec<Frame> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&ext::TYPE))
            .map(|(d, _)| Frame::decode(&d, Via::DATAGRAM).expect("server sends valid frames"))
            .collect()
    }

    /// The Voice Menu messages `p` was sent since the last call.
    fn voice_msgs(&mut self, p: PlayerId) -> Vec<VoiceMessage> {
        self.ext_frames(p)
            .into_iter()
            .map(|f| match f.message {
                Message::Data(d) => VoiceMessage::decode(&d).expect("valid voice payload"),
                other => panic!("unexpected extension message {other:?}"),
            })
            .collect()
    }
}

fn play(clip_id: u8, from: PlayerId) -> VoiceMessage {
    VoiceMessage::Play {
        clip_id,
        pid: from.0,
    }
}

#[test]
fn two_packed_clients_both_hear_clip_one_and_others_hear_nothing() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let alpha = h.join("alpha-tester", Client::Packed, None);
    let beta = h.join("beta-tester", Client::Packed, None);
    let classic = h.join("classic-pilot", Client::Classic, None);
    let nopack = h.join("gamma-tester", Client::NoPack, None);

    h.play_req(alpha, 1);
    assert_eq!(h.voice_msgs(alpha), vec![play(1, alpha)]);
    assert_eq!(h.voice_msgs(beta), vec![play(1, alpha)]);
    assert!(
        h.ext_frames(classic).is_empty(),
        "classic clients see no extension frame"
    );
    assert!(
        h.ext_frames(nopack).is_empty(),
        "clients without the pack are sent nothing"
    );
}

#[test]
fn a_client_without_the_pack_is_unaffected_and_cannot_play() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let alpha = h.join("alpha-tester", Client::Packed, None);
    let nopack = h.join("gamma-tester", Client::NoPack, None);
    let classic = h.join("classic-pilot", Client::Classic, None);

    // a request from a client that doesn't hold the pack plays nothing
    h.play_req(nopack, 1);
    assert!(h.ext_frames(nopack).is_empty());
    assert!(h.ext_frames(alpha).is_empty());

    // voice data from a classic client (no CAPS) is dropped before routing
    h.play_req(classic, 1);
    assert!(h.ext_frames(alpha).is_empty());
    assert!(h.ext_frames(classic).is_empty());
}

#[test]
fn players_in_other_arenas_hear_nothing() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let alpha = h.join("alpha-tester", Client::Packed, None);
    let away = h.join("delta-tester", Client::Packed, Some("fourclips"));
    h.play_req(alpha, 2);
    assert_eq!(h.voice_msgs(alpha), vec![play(2, alpha)]);
    assert!(h.ext_frames(away).is_empty());
}

#[test]
fn an_invalid_clip_is_nacked_to_the_requester_and_never_broadcast() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let alpha = h.join("alpha-tester", Client::Packed, None);
    let beta = h.join("beta-tester", Client::Packed, None);

    h.play_req(alpha, 4);
    assert_eq!(
        h.voice_msgs(alpha),
        vec![VoiceMessage::Nack {
            reason: NACK_INVALID_CLIP,
            seconds: None,
        }]
    );
    assert!(h.ext_frames(beta).is_empty());

    // clip 0 is malformed: dropped without an answer
    h.tick(300);
    h.voice(alpha, &[0x01, 0x00]);
    assert!(h.ext_frames(alpha).is_empty());
    assert!(h.ext_frames(beta).is_empty());
}

#[test]
fn spam_is_dropped_until_the_interval_passes() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let alpha = h.join("alpha-tester", Client::Packed, None);
    let beta = h.join("beta-tester", Client::Packed, None);

    h.play_req(alpha, 1);
    assert_eq!(h.voice_msgs(alpha), vec![play(1, alpha)]);
    assert_eq!(h.voice_msgs(beta), vec![play(1, alpha)]);
    // a burst inside the 2 s interval: nothing reaches anyone, not even a NACK
    for clip in [1, 2, 3, 9, 1, 1] {
        h.play_req(alpha, clip);
    }
    assert!(h.ext_frames(alpha).is_empty());
    assert!(h.ext_frames(beta).is_empty());

    // one player's spam doesn't hold back another player
    h.play_req(beta, 3);
    assert_eq!(h.voice_msgs(alpha), vec![play(3, beta)]);
    h.voice_msgs(beta);

    // two seconds after alpha's accepted request, alpha may play again
    h.tick(200);
    h.play_req(alpha, 2);
    assert_eq!(h.voice_msgs(beta), vec![play(2, alpha)]);
}

#[test]
fn an_invalid_clip_counts_against_the_rate() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let alpha = h.join("alpha-tester", Client::Packed, None);
    h.play_req(alpha, 200);
    assert_eq!(h.voice_msgs(alpha).len(), 1, "one NACK");
    for _ in 0..10 {
        h.play_req(alpha, 200);
    }
    assert!(h.ext_frames(alpha).is_empty(), "NACKs are rate limited too");
}

#[test]
fn arena_settings_change_the_clip_count_and_interval() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let alpha = h.join("alpha-tester", Client::Packed, Some("fourclips"));
    h.play_req(alpha, 4);
    assert_eq!(h.voice_msgs(alpha), vec![play(4, alpha)]);
    h.play_req(alpha, 1);
    assert!(h.ext_frames(alpha).is_empty());
    h.tick(50);
    h.play_req(alpha, 1);
    assert_eq!(h.voice_msgs(alpha), vec![play(1, alpha)]);
}

#[test]
fn bad_voice_payloads_never_take_the_zone_down() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let alpha = h.join("alpha-tester", Client::Packed, None);
    let beta = h.join("beta-tester", Client::Packed, None);

    let junk: &[&[u8]] = &[
        &[],
        &[0x01],
        &[0x01, 0x00],
        // a client may not send PLAY or NACK: never relayed
        &[0x02, 0x01, 0x34, 0x12],
        &[0x03, 0x01],
        &[0x99, 0x01],
        &[0xFF; 300],
    ];
    for payload in junk {
        h.voice(alpha, payload);
    }
    // extension frames that are themselves broken
    for raw in [
        &[ext::TYPE][..],
        &[ext::TYPE, 1, 0x10, 0, 0, 0, 0xFF, 0xFF],
        &[ext::TYPE, 1, 0x10, 0, 0, 0, 5, 0, 1],
        &[ext::TYPE, 9, 0x10, 0, 0, 0, 2, 0, 1, 1],
    ] {
        h.send(alpha, raw);
    }
    assert!(h.ext_frames(alpha).is_empty());
    assert!(h.ext_frames(beta).is_empty());

    // the zone still serves a good request afterwards
    h.play_req(alpha, 3);
    assert_eq!(h.voice_msgs(beta), vec![play(3, alpha)]);
}
