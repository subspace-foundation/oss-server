//! The `voice` module's phrases (`voice-menu` 0.2.0): lines sent as the
//! player's own public or team chat, `SAY` to the recipients holding the
//! pack, the phrase checks, the chat rules and the burst limit. Every name,
//! pack and phrase here is invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::voice::{
    Code, NACK_NOT_ALLOWED, NACK_SILENCED, NACK_UNKNOWN_PHRASE, Scope, VoiceMessage,
};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::chat;
use oss_server::modules::core as core_mod;
use oss_server::modules::voice::{PHRASE_PACK_ID, PHRASES_PATH};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const TABLE: &str = "voice\t1\tTest voice\nvoice\t2\tOther voice\n\
menu\tg\tGlobal\nsay\tgh\tglobal\tHi\tHi!\n\
menu\tt\tTarget\nsay\tta\tteam\tTarget\tTarget at {square}!\n\
menu\td\tDefend\nsay\tdb\tteam\tDefend the base!\tDefend the base!\n";

/// A zip holding one stored file, as the zip format lays it out.
fn stored_zip(name: &str, data: &[u8]) -> Vec<u8> {
    let n = (name.len() as u16).to_le_bytes();
    let len = (data.len() as u32).to_le_bytes();
    let mut z = Vec::new();
    z.extend_from_slice(b"PK\x03\x04\x14\0\0\0\0\0\0\0\0\0\0\0\0\0");
    z.extend_from_slice(&len);
    z.extend_from_slice(&len);
    z.extend_from_slice(&n);
    z.extend_from_slice(&[0, 0]);
    z.extend_from_slice(name.as_bytes());
    z.extend_from_slice(data);
    let cd = z.len() as u32;
    z.extend_from_slice(b"PK\x01\x02\x14\0\x14\0\0\0\0\0\0\0\0\0\0\0\0\0");
    z.extend_from_slice(&len);
    z.extend_from_slice(&len);
    z.extend_from_slice(&n);
    z.extend_from_slice(&[0; 12]);
    z.extend_from_slice(&0u32.to_le_bytes());
    z.extend_from_slice(name.as_bytes());
    let cd_len = z.len() as u32 - cd;
    z.extend_from_slice(b"PK\x05\x06\0\0\0\0\x01\0\x01\0");
    z.extend_from_slice(&cd_len.to_le_bytes());
    z.extend_from_slice(&cd.to_le_bytes());
    z.extend_from_slice(&[0, 0]);
    z
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn temp_zone(archive: &[u8]) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "oss-voice-phrases-{}-{nanos}-{n}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: [(&str, &[u8]); 7] = [
        (
            "conf/global.conf",
            b"[Chat]\nMessageReliable = 1\n[Packs]\nOptional = foundation.voice-menu 1.0.0\n",
        ),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", b"[default]\ncmd_go = 1\n"),
        ("conf/staff.conf", b""),
        ("arenas/(default)/arena.conf", b"[Misc]\nA = 1\n"),
        ("arenas/quiet/arena.conf", b"[VoiceMenu]\nEnabled = 0\n"),
        ("packs/foundation.voice-menu-1.0.0.zip", archive),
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

/// A chat line as a client got it: `(kind, sound, from, text)`.
type Line = (u8, u8, i16, String);

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    archive: Vec<u8>,
}

impl H {
    fn new(dir: &TempDir, archive: &[u8]) -> Self {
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
            archive: archive.to_vec(),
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

    /// Logs in, offers the pack if `packed` (`None`: a classic client that
    /// never sends CAPS), enters `arena` and is put on `freq`.
    fn join(
        &mut self,
        name: &str,
        packed: Option<bool>,
        arena: Option<&str>,
        freq: u16,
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
        if let Some(packed) = packed {
            let packs = if packed {
                vec![PackEntry {
                    id: PHRASE_PACK_ID.into(),
                    version: [1, 0, 0],
                    sha256: sha256(&self.archive),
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
        let pl = self.zone.players.get_mut(p).expect("player");
        pl.freq = freq;
        self.lo.take(p);
        p
    }

    fn say(&mut self, p: PlayerId, voice: u8, code: &str) {
        let payload = VoiceMessage::SayReq {
            voice,
            code: Code::new(code).expect("code"),
        }
        .encode()
        .expect("encode");
        let f = Frame::data(0, payload);
        self.send(p, &f.encode(Via::DATAGRAM).expect("encode"));
    }

    /// What `p` was sent since the last call: chat lines as
    /// `(kind, sound, from, text)` and Voice Menu messages.
    fn take(&mut self, p: PlayerId) -> (Vec<Line>, Vec<VoiceMessage>) {
        let mut chat = Vec::new();
        let mut voice = Vec::new();
        for (d, _) in self.lo.take(p) {
            if d.first() == Some(&s2c::kind::CHAT) {
                let c = S2CChat::decode(&d).expect("chat").0;
                chat.push((
                    c.kind,
                    c.sound,
                    c.pid,
                    String::from_utf8_lossy(&c.text).into_owned(),
                ));
            } else if d.first() == Some(&ext::TYPE) {
                match Frame::decode(&d, Via::DATAGRAM)
                    .expect("valid frame")
                    .message
                {
                    Message::Data(b) => voice.push(VoiceMessage::decode(&b).expect("voice")),
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
        (chat, voice)
    }
}

fn said(pid: PlayerId, scope: Scope, voice: u8, code: &str) -> VoiceMessage {
    VoiceMessage::Say {
        pid: pid.0,
        scope,
        voice,
        code: Code::new(code).expect("code"),
    }
}

fn nack(reason: u8, seconds: Option<u16>) -> VoiceMessage {
    VoiceMessage::Nack { reason, seconds }
}

fn archive() -> Vec<u8> {
    stored_zip(PHRASES_PATH, TABLE.as_bytes())
}

#[test]
fn a_global_line_is_public_chat_for_everyone_and_a_clip_for_pack_holders() {
    let zip = archive();
    let dir = temp_zone(&zip);
    let mut h = H::new(&dir, &zip);
    let alpha = h.join("alpha-tester", Some(true), None, 0);
    let beta = h.join("beta-tester", Some(true), None, 1);
    let classic = h.join("classic-pilot", None, None, 1);
    let nopack = h.join("gamma-tester", Some(false), None, 0);

    h.say(alpha, 1, "gh");
    let line = (chat_type::PUBLIC, 0, alpha.0 as i16, "Hi!".to_string());
    for p in [alpha, beta] {
        let (chat, voice) = h.take(p);
        assert_eq!(chat, vec![line.clone()]);
        assert_eq!(voice, vec![said(alpha, Scope::Global, 1, "gh")]);
    }
    for p in [classic, nopack] {
        let (chat, voice) = h.take(p);
        assert_eq!(chat, vec![line.clone()], "everyone reads the line");
        assert!(voice.is_empty(), "no clip without the pack");
    }
}

#[test]
fn a_team_line_reaches_only_the_team_and_fills_the_square() {
    let zip = archive();
    let dir = temp_zone(&zip);
    let mut h = H::new(&dir, &zip);
    let alpha = h.join("alpha-tester", Some(true), None, 3);
    let mate = h.join("beta-tester", Some(true), None, 3);
    let enemy = h.join("delta-tester", Some(true), None, 4);
    let classic_mate = h.join("classic-pilot", None, None, 3);
    if let Some(p) = h.zone.players.get_mut(alpha) {
        p.pos.x = 5000;
        p.pos.y = 2500;
    }

    h.say(alpha, 2, "ta");
    let line = (
        chat_type::FREQ,
        0,
        alpha.0 as i16,
        "Target at G4!".to_string(),
    );
    for p in [alpha, mate] {
        let (chat, voice) = h.take(p);
        assert_eq!(chat, vec![line.clone()]);
        assert_eq!(voice, vec![said(alpha, Scope::Team, 2, "ta")]);
    }
    assert_eq!(h.take(classic_mate), (vec![line], vec![]));
    assert_eq!(
        h.take(enemy),
        (vec![], vec![]),
        "the other team hears nothing"
    );
}

#[test]
fn an_unknown_phrase_or_voice_is_nacked_and_says_nothing() {
    let zip = archive();
    let dir = temp_zone(&zip);
    let mut h = H::new(&dir, &zip);
    let alpha = h.join("alpha-tester", Some(true), None, 0);
    let beta = h.join("beta-tester", Some(true), None, 0);
    for (voice, code) in [(1, "gx"), (1, "g"), (3, "gh")] {
        h.say(alpha, voice, code);
        assert_eq!(
            h.take(alpha),
            (vec![], vec![nack(NACK_UNKNOWN_PHRASE, None)])
        );
    }
    assert_eq!(h.take(beta), (vec![], vec![]));
}

#[test]
fn a_burst_silences_the_player_then_lets_them_speak_again() {
    let zip = archive();
    let dir = temp_zone(&zip);
    let mut h = H::new(&dir, &zip);
    let alpha = h.join("alpha-tester", Some(true), None, 0);
    let beta = h.join("beta-tester", Some(true), None, 0);
    for _ in 0..3 {
        h.say(alpha, 1, "db");
    }
    assert_eq!(h.take(beta).1.len(), 3);
    h.take(alpha);
    h.say(alpha, 1, "db");
    assert_eq!(h.take(alpha), (vec![], vec![nack(NACK_SILENCED, Some(10))]));
    h.say(alpha, 1, "db");
    assert_eq!(
        h.take(alpha),
        (vec![], vec![]),
        "dropped during the silence"
    );
    assert_eq!(h.take(beta), (vec![], vec![]));
    h.tick(1000);
    h.say(alpha, 1, "db");
    assert_eq!(h.take(beta).1, vec![said(alpha, Scope::Team, 1, "db")]);
}

/// Refused requests count against the burst too: unknown phrases and lines
/// the player may not say silence a player as said lines do.
#[test]
fn refused_requests_count_against_the_burst() {
    let zip = archive();
    let dir = temp_zone(&zip);
    let mut h = H::new(&dir, &zip);
    let alpha = h.join("alpha-tester", Some(true), None, 0);
    let beta = h.join("beta-tester", Some(true), None, 0);
    chat::set_player_chat_mask(&mut h.zone, alpha, 1 << chat::mask_type::PUB, 0);
    h.say(alpha, 1, "gx");
    h.say(alpha, 1, "gh");
    h.say(alpha, 1, "gx");
    assert_eq!(
        h.take(alpha),
        (
            vec![],
            vec![
                nack(NACK_UNKNOWN_PHRASE, None),
                nack(NACK_NOT_ALLOWED, None),
                nack(NACK_UNKNOWN_PHRASE, None),
            ]
        )
    );
    h.say(alpha, 1, "db");
    assert_eq!(h.take(alpha), (vec![], vec![nack(NACK_SILENCED, Some(10))]));
    assert_eq!(h.take(beta), (vec![], vec![]), "the team line was not said");
}

#[test]
fn a_player_who_may_not_chat_or_an_arena_with_voice_off_gets_not_allowed() {
    let zip = archive();
    let dir = temp_zone(&zip);
    let mut h = H::new(&dir, &zip);
    let alpha = h.join("alpha-tester", Some(true), None, 0);
    let beta = h.join("beta-tester", Some(true), None, 0);
    // masked from public chat: global lines refused, team lines still go
    chat::set_player_chat_mask(&mut h.zone, alpha, 1 << chat::mask_type::PUB, 0);
    h.say(alpha, 1, "gh");
    assert_eq!(h.take(alpha), (vec![], vec![nack(NACK_NOT_ALLOWED, None)]));
    assert_eq!(h.take(beta), (vec![], vec![]));
    h.say(alpha, 1, "db");
    assert_eq!(h.take(beta).1, vec![said(alpha, Scope::Team, 1, "db")]);

    let quiet = h.join("delta-tester", Some(true), Some("quiet"), 0);
    h.say(quiet, 1, "gh");
    assert_eq!(h.take(quiet), (vec![], vec![nack(NACK_NOT_ALLOWED, None)]));
}

#[test]
fn a_pack_with_a_broken_table_says_nothing_and_the_zone_runs_on() {
    let zip = stored_zip(PHRASES_PATH, b"voice\t1\tA\nsay\ttr\tteam\tRed\tRed!\n");
    let dir = temp_zone(&zip);
    let mut h = H::new(&dir, &zip);
    let alpha = h.join("alpha-tester", Some(true), None, 0);
    let beta = h.join("beta-tester", Some(true), None, 0);
    h.say(alpha, 1, "tr");
    h.say(alpha, 1, "tr");
    assert_eq!(h.take(alpha), (vec![], vec![]));
    assert_eq!(h.take(beta), (vec![], vec![]));
}

#[test]
fn a_client_cannot_relay_say_or_nack() {
    let zip = archive();
    let dir = temp_zone(&zip);
    let mut h = H::new(&dir, &zip);
    let alpha = h.join("alpha-tester", Some(true), None, 0);
    let beta = h.join("beta-tester", Some(true), None, 0);
    for m in [
        said(beta, Scope::Global, 1, "gh"),
        nack(NACK_SILENCED, Some(5)),
    ] {
        let f = Frame::data(0, m.encode().expect("encode"));
        h.send(alpha, &f.encode(Via::DATAGRAM).expect("encode"));
    }
    assert_eq!(h.take(alpha), (vec![], vec![]));
    assert_eq!(h.take(beta), (vec![], vec![]));
}
