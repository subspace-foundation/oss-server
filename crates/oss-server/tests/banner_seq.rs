//! Animated banners over the loopback, including a classic spectator.
use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::banners::{self, BannerSeq, BannerSeqSet};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::config::MemSource;
use oss_server::modules::banners as server;
use serde_json::{Value, json};
use std::sync::LazyLock;

use oss_server::modules::DEFAULT_MODULES;

use oss_server::modules::core as core_mod;
use oss_server::modules::grants;
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const PACK: &str = "example.flags";
// Indexed PNG with a black colour table. The indices must survive unchanged.
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 24, 0, 0, 0, 8, 8, 3, 0,
    0, 0, 212, 127, 207, 81, 0, 0, 0, 9, 80, 76, 84, 69, 0, 0, 0, 0, 0, 0, 0, 0, 0, 131, 99, 233,
    192, 0, 0, 0, 18, 73, 68, 65, 84, 120, 156, 99, 96, 68, 2, 76, 72, 128, 97, 104, 73, 0, 0, 111,
    8, 1, 33, 95, 237, 235, 225, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];
static ARCHIVE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    pack_archive::build_archive(
        PACK,
        "1.0.0",
        r#"cosmetic=true
[[banner]]
id=7
key="wave"
name="Wave"
frames="assets/wave.png"
hold=12
[[banner]]
id=8
key="broken"
"#,
        &[("assets/wave.png", PNG)],
    )
});
/// How a test client talks to the zone.
#[derive(Clone, Copy, PartialEq)]
enum Client {
    /// Never sends CAPS: Continuum, for one.
    Classic,
    /// Offers `animated_banners` but doesn't hold the pack.
    Granted,
    /// Offers `animated_banners` and holds the pack.
    Packed,
}

#[derive(Default, Debug)]
struct Got {
    seq: Vec<BannerSeq>,
    still: Vec<[u8; 96]>,
    ack: bool,
    chat: Vec<String>,
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new() -> Self {
        Self::with_modules(&["grants", "banners", "extension"])
    }

    fn with_modules(extra: &[&str]) -> Self {
        let mut src = MemSource::new([
            (
                "conf/global.conf",
                "[Packs]\nOptional=example.flags 1.0.0\n[Banners]\nPacks=example.flags\nMaxFrames=5\n",
            ),
            (
                "conf/passwd.conf",
                "[General]\nAllowUnknown=yes\nAllowAnyLogin=yes\n",
            ),
            (
                "conf/groupdef.conf",
                "[default]\ncmd_banner=1\ncmd_grant=1\ncmd_go=1\n",
            ),
            ("conf/staff.conf", ""),
            ("arenas/(default)/arena.conf", "[Banners]\nChat=0\n"),
        ]);
        src.insert("packs/example.flags-1.0.0.zip", &ARCHIVE[..]);
        let mut modules = DEFAULT_MODULES.to_vec();
        modules.retain(|m| *m != "banners");
        modules.extend_from_slice(extra);
        let zone = ServerBuilder::with_source(src)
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

    /// Logs in as `name`, does the handshake `client` does, enters the
    /// public arena in spectator mode.
    fn join(&mut self, name: &str, client: Client) -> PlayerId {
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
                    sha256: pack_archive::sha256(&ARCHIVE[..]),
                }]
            } else {
                vec![]
            };
            let caps = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities {
                    animated_banners: true,
                    ..Capabilities::default()
                },
                packs,
            }));
            self.send(p, &caps.encode(Via::DATAGRAM).expect("encode"));
        }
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

    fn take(&mut self, p: PlayerId) -> Got {
        let mut got = Got::default();
        for (d, _) in self.lo.take(p) {
            match d.first() {
                Some(&k) if k == s2c::kind::CHAT => {
                    let c = S2CChat::decode(&d).expect("chat").0;
                    got.chat.push(String::from_utf8_lossy(&c.text).into_owned());
                }
                Some(&s2c::kind::BANNER) => got
                    .still
                    .push(s2c::Banner::decode(&d).expect("banner").banner.0),
                Some(&ext::TYPE) => {
                    let f = Frame::decode(&d, Via::DATAGRAM).expect("valid frame");
                    match f.message {
                        Message::BannerSeq(body) => {
                            got.seq.push(BannerSeq::decode(&body).expect("sequence"))
                        }
                        Message::CapsAck(a) => got.ack = a.caps.animated_banners,
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        got
    }
    fn upload(&mut self, p: PlayerId, part: banners::Part) {
        let body = BannerSeqSet::Part(part).encode().expect("body");
        let packet = Frame::control(Message::BannerSeqSet(body))
            .encode(Via::DATAGRAM)
            .expect("packet");
        self.send(p, &packet);
    }
}

#[test]
fn classic_without_prior_grants() {
    for extra in [
        &["banners", "extension"][..],
        &["banners", "grants", "extension"],
    ] {
        let mut h = H::with_modules(extra);
        let p = h.join("Ace", Client::Granted);
        let viewer = h.join("Bob", Client::Granted);
        let mut packet = vec![c2s::kind::BANNER];
        packet.extend([6; 96]);
        h.send(p, &packet);
        let got = h.take(viewer);
        assert_eq!(got.still, vec![[6; 96]]);
        assert!(got.seq.is_empty());
        h.command(p, "?banner");
        let got = h.take(p);
        assert!(
            got.chat.iter().any(|s| s.contains("require grants")),
            "{got:?}"
        );
        assert!(got.seq.is_empty());
    }
}

#[test]
fn sequences_with_prior_grants() {
    let mut h = H::new();
    let p = h.join("Ace", Client::Granted);
    assert!(matches!(h.take(p).seq.as_slice(), [BannerSeq::Options(_)]));
    let frames = [[1; 96], [2; 96]];
    for part in banners::split(0, 1, 12, &frames).expect("parts") {
        h.upload(p, part);
    }
    assert!(matches!(h.take(p).seq.as_slice(), [BannerSeq::Part(part)] if part.frames == frames));
}

#[test]
fn uploads_and_classic() {
    let mut h = H::new();
    let p = h.join("Ace", Client::Granted);
    let classic = h.join("Bob", Client::Classic);
    let got = h.take(p);
    assert!(got.ack);
    assert!(
        matches!(got.seq.as_slice(),[BannerSeq::Options(o)] if !o.chat && o.over_ship && o.animated && o.max_frames==5)
    );
    let old = banners::split(0, 1, 11, &[[9; 96]; 6]).expect("parts");
    let parts = banners::split(0, 2, 12, &[[4; 96]; 6]).expect("parts");
    h.upload(p, old[0].clone());
    h.upload(p, parts[0].clone());
    h.upload(p, old[1].clone());
    assert!(h.take(p).seq.is_empty());
    h.upload(p, parts[1].clone());
    let got = h.take(classic);
    assert_eq!(got.still, vec![[4; 96]]);
    assert!(got.seq.is_empty());
    assert!(
        matches!(h.take(p).seq.as_slice(),[BannerSeq::Part(a),BannerSeq::Part(b)] if a.count==5 && b.frames==vec![[4;96]])
    );
    h.command(p, "?banner off");
    let got = h.take(p);
    assert!(
        got.chat
            .iter()
            .any(|s| s.contains("You can change your banner again in 30 s.")),
        "{got:?}"
    );
    assert!(got.seq.is_empty());
    let mut packet = vec![c2s::kind::BANNER];
    packet.extend([6; 96]);
    h.send(p, &packet);
    assert_eq!(h.take(classic).still, vec![[6; 96]]);
    assert!(matches!(h.take(p).seq.as_slice(), [BannerSeq::None { .. }]));
}

#[test]
fn grants_and_leave() {
    let mut h = H::new();
    let p = h.join("Ace", Client::Granted);
    let holder = h.join("Bob", Client::Packed);
    h.take(p);
    h.take(holder);
    let id = oss_server::modules::persist::with_db(&h.zone, |db| {
        db.query_row(
            "SELECT id FROM banner_refs WHERE ref='example.flags/wave'",
            [],
            |r| r.get::<_, u32>(0),
        )
    })
    .expect("persist")
    .expect("wave");
    h.command(holder, "?grant banner Ace:example.flags/wave");
    assert_eq!(grants::held(&h.zone, p, "banner"), vec![id]);
    h.tick(1);
    assert!(matches!(
        h.take(holder).seq.as_slice(),
        [BannerSeq::Pack {
            pack_idx: 0,
            banner_id: 7,
            ..
        }]
    ));
    assert!(
        matches!(h.take(p).seq.as_slice(),[BannerSeq::Part(a)] if a.frames==vec![[1;96],[2;96]])
    );
    assert_eq!(grants::revoke(&mut h.zone, "banner", "Ace", id), Ok(true));
    h.tick(1);
    assert!(matches!(
        h.take(holder).seq.as_slice(),
        [BannerSeq::None { .. }]
    ));
    let parts = banners::split(0, 1, 12, &[[3; 96]; 2]).expect("own");
    h.upload(p, parts[0].clone());
    assert_eq!(
        grants::grant(&mut h.zone, "banner", "Ace", id, "test", ""),
        Ok(true)
    );
    h.tick(3000);
    h.take(holder);
    h.command(p, "?banner wave");
    assert!(matches!(
        h.take(holder).seq.as_slice(),
        [BannerSeq::Pack { .. }]
    ));
    assert_eq!(grants::revoke(&mut h.zone, "banner", "Ace", id), Ok(true));
    h.tick(1);
    assert!(
        matches!(h.take(holder).seq.as_slice(),[BannerSeq::Part(a)] if a.frames==vec![[3;96];2])
    );
    h.command(p, "?go elsewhere");
    h.tick(20);
    assert!(matches!(h.take(holder).seq.as_slice(),[BannerSeq::None{pid,..}] if *pid==p.0));
}

#[test]
fn choices_survive_reconnect() {
    let mut h = H::new();
    let p = h.join("Pilot", Client::Granted);
    assert!(
        oss_server::modules::cmdlist::list_for(&mut h.zone, p)
            .iter()
            .any(|entry| entry.name == "banner")
    );
    h.take(p);
    let parts = banners::split(0, 1, 15, &[[7; 96]; 2]).expect("own");
    h.upload(p, parts[0].clone());
    h.tick(3000);
    h.take(p);
    h.command(p, "?banner off");
    assert!(matches!(h.take(p).seq.as_slice(), [BannerSeq::None { .. }]));
    core_mod::kick(&mut h.zone, p);
    h.tick(30);
    let p = h.join("PILOT", Client::Granted);
    let got = h.take(p);
    assert!(
        matches!(got.seq.as_slice(), [BannerSeq::Options(_)]),
        "{got:?}"
    );
    assert_eq!(got.still, vec![[7; 96]]);
    h.command(p, "?banner");
    assert!(h.take(p).chat.iter().any(|s| s.contains("own")));
    h.command(p, "?banner own");
    assert!(
        matches!(h.take(p).seq.as_slice(),[BannerSeq::Part(a)] if a.hold==15 && a.frames==vec![[7;96];2])
    );
}

#[test]
fn entry_is_paced_and_nearest_first() {
    let mut h = H::new();
    let mut players = Vec::new();
    for n in 0..18 {
        let p = h.join(&format!("Pilot{n}"), Client::Granted);
        h.zone.players.get_mut(p).expect("player").pos.x = 180 - n * 10;
        for part in banners::split(0, 1, 10, &[[1; 96]; 5]).expect("frames") {
            h.upload(p, part);
        }
        players.push(p);
    }
    let viewer = h.join("Viewer", Client::Granted);
    let first = h.take(viewer);
    assert!(matches!(first.seq.first(), Some(BannerSeq::Options(_))));
    assert!(matches!(&first.seq[1],BannerSeq::Part(part) if part.pid==players[17].0));
    assert!(
        first
            .seq
            .iter()
            .map(|s| ext::HEADER_LEN + s.encode().expect("encode").len())
            .sum::<usize>()
            <= 8192
    );
    h.tick(110);
    let rest = h.take(viewer);
    assert!(!rest.seq.is_empty());
    assert_eq!(first.seq.len() + rest.seq.len(), 1 + 2 * players.len());
}

fn vectors(data: &str, count: usize) -> Vec<Value> {
    let mut file: Value = serde_json::from_str(data).expect("vectors");
    let cases = std::mem::take(file["cases"].as_array_mut().expect("cases"));
    assert_eq!(cases.len(), count);
    cases
}

fn hex(value: &Value) -> Vec<u8> {
    let s = value.as_str().expect("hex");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("byte"))
        .collect()
}

fn number<T: TryFrom<u64>>(v: &Value) -> T {
    v.as_u64().and_then(|n| n.try_into().ok()).expect("number")
}

fn frames(v: &Value) -> Vec<[u8; 96]> {
    v["frames"]
        .as_array()
        .expect("frames")
        .iter()
        .map(|f| hex(f).try_into().expect("frame"))
        .collect()
}

fn options(v: &Value) -> banners::Options {
    banners::Options {
        max_frames: number(&v["max_frames"]),
        animated: v["animated"] == true,
        chat: v["chat"] == true,
        over_ship: v["over_ship"] == true,
    }
}

fn message(v: &Value) -> BannerSeq {
    let pid = if v["msg"] == "set" {
        0
    } else {
        number(&v["pid"])
    };
    let version = number(&v["version"]);
    match v["form"].as_str().expect("form") {
        "none" => BannerSeq::None { pid, version },
        "pack" => BannerSeq::Pack {
            pid,
            version,
            pack_idx: number(&v["pack_idx"]),
            banner_id: number(&v["banner_id"]),
        },
        "frames" => BannerSeq::Part(banners::Part {
            pid,
            version,
            hold: number(&v["hold"]),
            count: number(&v["count"]),
            first: number(&v["first"]),
            frames: frames(v),
        }),
        "options" => BannerSeq::Options(options(v)),
        _ => panic!("unknown form"),
    }
}

#[test]
fn wire_vectors() {
    for case in vectors(include_str!("vectors/extensions/banners/messages.json"), 37) {
        let input = &case["input"];
        let expected = &case["expect"];
        match case["op"].as_str().expect("op") {
            "decode" => {
                let mut body = hex(&input["body_hex"]);
                let result = if input["msg"] == "seq" {
                    BannerSeq::decode(&body).and_then(|m| {
                        assert_eq!(m, message(&expected["ok"]));
                        m.encode()
                    })
                } else {
                    BannerSeqSet::decode(&body).and_then(|m| {
                        let seq = match &m {
                            BannerSeqSet::None { version } => BannerSeq::None {
                                pid: 0,
                                version: *version,
                            },
                            BannerSeqSet::Part(p) => BannerSeq::Part(p.clone()),
                        };
                        assert_eq!(seq, message(&expected["ok"]));
                        m.encode()
                    })
                };
                match result {
                    Ok(encoded) => {
                        if expected["ok"]["form"] == "options" {
                            body[5] &= 7;
                        }
                        assert!(body.starts_with(&encoded), "{case}");
                    }
                    Err(e) => assert_eq!(expected["error"], e.code(), "{case}"),
                }
            }
            "encode" => {
                let v = &input["message"];
                let seq = message(v);
                let result = if v["msg"] == "seq" {
                    seq.encode()
                } else {
                    match seq {
                        BannerSeq::Part(p) => BannerSeqSet::Part(p).encode(),
                        // Pack is unrepresentable as a SET. Check its body at the SET boundary.
                        BannerSeq::Pack { .. } => {
                            BannerSeqSet::decode(&seq.encode().expect("pack")[2..])
                                .and_then(|m| m.encode())
                        }
                        _ => panic!("unexpected SET"),
                    }
                };
                match result {
                    Ok(body) => assert_eq!(body, hex(&expected["ok"]["body_hex"])),
                    Err(e) => assert_eq!(expected["error"], e.code(), "{case}"),
                }
            }
            _ => panic!("unknown operation"),
        }
    }
}

#[test]
fn assemble_vectors() {
    for case in vectors(include_str!("vectors/extensions/banners/assemble.json"), 12) {
        assert_eq!(case["op"], "assemble");
        let mut a = banners::Assembler::default();
        let result = case["input"]["bodies"]
            .as_array()
            .expect("bodies")
            .iter()
            .try_for_each(|body| a.push(&BannerSeq::decode(&hex(body))?));
        if let Err(e) = result {
            assert_eq!(case["expect"]["error"], e.code());
        } else {
            let ok = &case["expect"]["ok"];
            assert_eq!(
                a.options(),
                ok["options"].is_object().then(|| options(&ok["options"]))
            );
            let players = ok["players"].as_array().expect("players");
            assert_eq!(a.pids().count(), players.len());
            for player in players {
                let pid = number(&player["pid"]);
                assert_eq!(player["pending"], a.pending(pid));
                let shown = match player["form"].as_str().expect("form") {
                    "none" => banners::Shown::None,
                    "frames" => banners::Shown::Frames {
                        hold: number(&player["hold"]),
                        frames: frames(player),
                    },
                    "pack" => banners::Shown::Pack {
                        pack_idx: number(&player["pack_idx"]),
                        banner_id: number(&player["banner_id"]),
                    },
                    _ => panic!("unknown form"),
                };
                assert_eq!(a.shown(pid), Some(&shown));
            }
        }
    }
}

#[test]
fn check_vectors() {
    for case in vectors(include_str!("vectors/extensions/banners/check.json"), 20) {
        assert_eq!(case["op"], "check_banner_pack");
        let input = &case["input"];
        let tables: Vec<toml::Value> =
            serde_json::from_value(input["banners"].clone()).expect("tables");
        let palette: Vec<[u8; 3]> =
            serde_json::from_value(input["palette"].clone()).expect("palette");
        let mut valid = Vec::new();
        let mut invalid = Vec::new();
        let mut warnings = Vec::new();
        for (index, check) in server::check_tables(&tables, input["cosmetic"] == true)
            .into_iter()
            .enumerate()
        {
            let b = &input["banners"][index];
            let id = &b["id"];
            let result = check.and_then(|()| {
                let image = input["images"]
                    .get(b["frames"].as_str().expect("path"))
                    .ok_or("missing_file")?;
                let count = server::frame_count(
                    number(&image["width"]),
                    number(&image["height"]),
                    image["indexed"] == true,
                )?;
                let hold: u8 = number(&b["hold"]);
                if let Some(warning) =
                    server::check_art(&hex(&image["pixels_hex"]), count, hold, &palette)?
                {
                    warnings.push(json!({"id":id,"warning":warning}));
                }
                valid.push(json!({"id":id,"key":b["key"],"frames":count,"hold":hold}));
                Ok(())
            });
            if let Err(reason) = result {
                let mut issue = json!({"index":index,"reason":reason});
                if id.is_number() {
                    issue["id"] = id.clone();
                }
                invalid.push(issue);
            }
        }
        assert_eq!(
            json!({"valid":valid,"invalid":invalid,"warnings":warnings}),
            case["expect"]["ok"],
            "{}",
            case["id"]
        );
    }
}

#[test]
fn frame_at_vectors() {
    for case in vectors(include_str!("vectors/extensions/banners/frame-at.json"), 11) {
        assert_eq!(case["op"], "frame_at");
        let i = &case["input"];
        let result = i["t_ms"].as_u64().ok_or("malformed").and_then(|t| {
            banners::frame_at(number(&i["hold"]), number(&i["count"]), t).map_err(|e| e.code())
        });
        match result {
            Ok(frame) => assert_eq!(case["expect"]["ok"]["frame"], frame),
            Err(e) => assert_eq!(case["expect"]["error"], e),
        }
    }
}
