//! Animated banners over the loopback, including a classic spectator.
use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::banners::{self, BannerSeq, BannerSeqSet};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::config::MemSource;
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

// Vendored subspace-extensions/conformance/vectors/banners 0.1.0.
// Each string is the original JSON compressed with zlib and encoded as base64.
fn vectors(encoded: &str) -> Vec<serde_json::Value> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .expect("base64");
    let mut file: serde_json::Value =
        serde_json::from_reader(flate2::read::ZlibDecoder::new(&bytes[..])).expect("vectors");
    std::mem::take(file["cases"].as_array_mut().expect("cases"))
}

fn hex(value: &serde_json::Value) -> Vec<u8> {
    let s = value.as_str().expect("hex");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("byte"))
        .collect()
}

#[test]
fn wire_vectors() {
    for case in vectors(MESSAGES) {
        let input = &case["input"];
        let expected = &case["expect"];
        let (msg, mut body) = if case["op"] == "decode" {
            (&input["msg"], hex(&input["body_hex"]))
        } else if expected["ok"].is_object() {
            (&input["message"]["msg"], hex(&expected["ok"]["body_hex"]))
        } else {
            continue;
        };
        let result = if msg == "seq" {
            BannerSeq::decode(&body).and_then(|m| m.encode())
        } else {
            BannerSeqSet::decode(&body).and_then(|m| m.encode())
        };
        match result {
            Ok(encoded) => {
                assert!(expected["ok"].is_object(), "{case}");
                if expected["ok"]["form"] == "options" {
                    body[5] &= 7; // reserved flag bits are ignored
                }
                assert!(body.starts_with(&encoded), "{case}");
            }
            Err(e) => assert_eq!(expected["error"], e.code(), "{case}"),
        }
    }
    for case in vectors(ASSEMBLE) {
        let mut a = banners::Assembler::default();
        let result = case["input"]["bodies"]
            .as_array()
            .expect("bodies")
            .iter()
            .try_for_each(|body| a.push(&BannerSeq::decode(&hex(body))?));
        if let Err(e) = result {
            assert_eq!(case["expect"]["error"], e.code());
        } else {
            for player in case["expect"]["ok"]["players"].as_array().expect("players") {
                let pid = player["pid"].as_u64().expect("pid") as u16;
                assert_eq!(player["pending"], a.pending(pid));
                if let Some(banners::Shown::Frames { frames, .. }) = a.shown(pid) {
                    assert_eq!(
                        frames.as_flattened(),
                        player["frames"]
                            .as_array()
                            .expect("frames")
                            .iter()
                            .flat_map(hex)
                            .collect::<Vec<_>>()
                    );
                }
            }
        }
    }
    assert_eq!(vectors(CHECK).len(), 20);
    assert_eq!(vectors(FRAME_AT).len(), 11);
}

const MESSAGES: &str = "\
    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";

const ASSEMBLE: &str = "\
    eNrtXN1z4jYQf89fsePpI+YMSa5J7+k6c50+3fTrrZPJCHsBNUaikoAwN/nfu5JtiCFwaSZgk6zJhy1pZf/QfkorfzsDiH6w\
    6RgnIvoJom73A/0U1x/mmDptbLe47P5jtYo6nsBOMfWtB0IpNHZdeDunS0nNqDLp9rpJUZWhTY2curLms7U4GeRSjcCNEX7+\
    /PXrlz9u//zyO0zQWjFCCwLSXKJyYDBFOacSqZyGxVg4kA7sWC9st+g8FRYtdfs3XQB8C3+pWGb+VqK4FcZaYVz2HshCm83n\
    gn48NGKCYPHfGaoU6a5AlNVzgbTh1groMTTVd9d9Wfqyyn7ECl8s4qqrdUs9ffxk63KppjNHVRUEKhroTD4CV5Yml0mSnCe9\
    JE36dOZ/v3dcBprt45o+Tx0f6dOuo8UIotXg3JRnD6tBxXsSi41R1Xe168ASnnf8QKtZnnceV01zsfQyVucBqNEXDQPHX3Y2\
    y4faTDzDBc620Vb9WOeesNffpiwoNu9c8OCJ89zW9/A8TCfChyU3bo3oFFVGaomGdChyi7Xqh0dXN2ebpcX/kq93KVm30PFU\
    GGd3q1gFV0/oWCKEQLjWsIsxqmAeSLFqlYEwxtuBBjVuL2jcKzq7OPhQXienfjCCN4ygpj3r0nFxBOngEWIELUbA/uDp8dmL\
    /cEWo2oI00FRNYbpWNb0uJgOhqpRTAdC1TCmg6BqHNNB7W9DcXAIZWOhlrE2GZqd0fBvIeSdiGUZ3fpQmKggULUg0mVfnhG8\
    d1++w/NAjIARcKTLkS5HuhzpcqTLkS5HuhzplpHuTA2lknaM2c4g91eRD0GslnvJ0Gs39rk/xTrvEl2Hgt4MyiflBV52ixkB\
    O/bPceyVVhjtUXnOzA6o8eI7xKmNpwbnUs/25rysiUDhYp36kqPwuY0+zaXqJuQbBtXYuCbk5MI2JHVtT0D12U4xAkbAE1Cn\
    qZHfe+rtIbwS8iricu9FnBlNbolnrd0bHfwKJWgfl3l/pKSEQBm8kUcOC/kjn6hdLhyuyHwTukHhq7iwiln0VD7QkqM4ti2M\
    oFXTrSvfsYckIUn4fWueMScuMAJG8HY84/Pk9Zdm2Yvcm7cWZ9KKkUG033MfF9KNix1afjtX5UP6qXzhp/jRQKpnyvktXROR\
    +xHHjP1C1qiMoIV+YSEdH0k2+jxCzSL4v5YbjdHGa8iVlo226JwY1bVipHAknJxj1fbmOQYiGN/YLWS67y0K1f5e0v2hKYSF\
    kmAq/CyCgcHStWAn73nyPpY3TmcysD46vWeqIh6fIzikPL3O0+stmerht3W8VrSX3pWLBdW0/U6j/guJGvTBIAltirZ8EdPq\
    bUgU8xVrB6KW68CrAezPMoIWR319+pz3r07F0HuN9US+F5XeyuzezxduVRavqLsNHV8kx1axPkEtFkOKeeINJ+VJBZvASJNy\
    HRAgcLqYW3Myz6FAwQlh7JPvEOM3krB5ECGsgO0Svb/CvIR14J8SzmEkq5zMkvITlF8ACENNpXXk20gFhLbJrdpDOhL/Isir\
    5McNprgOItsPmYK7Q2wW59aJ82pML5Lea4p0XVKjibi/XcXAF3WBjISSE0EsXi4ybdSm5PlXkrpRpedkae1YTp+Q5AcO/TlM\
    biBM7jyHv65f7nH293qcvWPbuoHIYrIWy73GbigNWbsMU50hhNUDH8p7g2fQznLXqJ+502i9eFmElJhKg0J7+bLImT97OPsP\
    RgxJDw==";

const CHECK: &str = "\
    eNrtnW1v27oVx9/nUxDBgG5AnPoxjbtX7V3vNqDYLu7NUGBFYdAWE2mRRUOk4+QW97uP1IMtyzzyY+yo+R8XaaRzRB5RjvTX\
    TyT1/Yyx8z+pkS/G/Pw9O7+8fGv+pctvH8RIy1hdpouX/1MyOr+wG6iJGNnoIY8iEavFysGDWQxMmHE2L1uXzdTlCTWKg4nO\
    PD/5YnQfRHeMs7QENuGj+zeKff2aLn/7xjQfhkIxHnmMx/qCzQLtmyUWRA8i0sJjravGSIZyGjMtlDYlhEJrcZlWOOJKKFPV\
    V7PA2Pfkp1kdeLb6ka2+8cBDs3iRu0op3swkSyKyDNXlIlSZZsnCUmfDpq8WAXIyr2aQRgxsxCIgiCZTbWLyxGzGUo2FDmyz\
    6ngqLhaevJHzvUnte+H3fM9aF8sr78WTTSTkpsHi6LzkjfhYWPdnt/s2Nn5b6zlXSmj1NsvjbVbc5SS6K2/jyzDJo11Y/cfF\
    mqzb7qxnPLynUv7i8JH52oIqkm33isnOf/9WOALBmN8lRRfTr2qW9+UdnQWe9s3q7nU5CRHc+farUHYEkScehbfydUick+BR\
    hGrgi8fkD+141jOfbTzbxvfNx21uz7bxV+bjNrdn23jYCeycOtuQZwLy77N/Ve+/Txjs5Vn/B/PAYLten84cV6rz7OalJPG/\
    Ll1UmheVi4WlbxdkIe1e72Ltis2K6pYyWF3eNaXubvt2XdqsvLzxnrWuSlu2mrvuW3NdThsXdLFmecNda5d0jGvFhimVD1Or\
    vHP9DZNaae7y3l1tWFB/ZbtSwZset5Vdca3YsKjmui+TWbFhi68e9XJRm7ZUZ01LLR+6s/Jv83PXuXiciFEJZcj78q1yylre\
    l5JY1uAExFiHMYp3/t0VlwtIlG4SqDzaVB4OMFFM4ppKYgk0FK8EpSNlbi3m7bXsmPE4CqK7BAUtDkpeUPp/tm9O5BVJ3Zhz\
    Jop8fUxvllgQMZ5wOaZ9rlmgmNmc5ZszHotkxVQJ74hs7JaH6keCY+BN4E3gTeBN4E0wGHgTDAbeBN4E3gTeBN60N28iwcoa\
    AGTFtglrrrCcWHCV4o1I6sEKTCkhhw2Bz75cZ8i9xm0gQk+RVOcTH/nMxLEkjo35vVAs0CrvgJU1zV+Z9gWT5kesmNL8Ke0E\
    VYfOT0033/ldxLJR6OhV4jv/te5/ei+t89N/JhMRUzk7nUfLuOPOOJKNJD8i55Ol23WnK6daBR6Z7r/d7kXWSk4j7/DZ9tzZ\
    Kl/GupGUSCT8WxLxD0fEHi3d3yb1K/J7UZX3vyTzd016m+wc0CRLcChlWHGC+GjdJzxBXLuzntpzgDn1ar/yLNH4xRFB5v75\
    wLn33bnfBhH5h/ezwwfYDtgO2A6YAdgOgwG2A7bDANsB2wHbAdsB22vVubNPdap0MIGdenZu0qlyf/Y/5N4gAekE+G9u1900\
    q7G1R43tnWps71FjZ6caO3vU2N2pxu4eNfZ2qrG3R41XO9V4tVGNOxX9bo+duT7S8y9vOgmDEdeiUTGi/9ODiJ/yx13K53Ey\
    AUHEAs/2bZ4//+LJU7Jk9oE3yjo9KVT0xvZ8nka6xrMAcAq5fjgZ2yYyHZIs/qU9phtRmf700jL9yOknHNwDcQdxB3GHgbjD\
    YCDuIO4wEHcQdxB3EHcQ91oTd3Iag1F9cPuc7w0Cb7Ou9gcg7s9WaedwmP8IRNV+W7ZDqsxsUkCqNUamqqJD+28O36kh34vN\
    lxgzkIwzIbvgu5wAkwCTAJO48QOYhMEAJgEmYQCTAJMAkwCTAJO1ApMdCky6qEAt4GQRlR2PTtK1HgsWjgOlzPaN2yAUJCtM\
    Dx+L0p+SJaylxmzwTtKD2P8utxjEbgsCtgK2ArYCtgK2gsGArYCtYMBWwFbAVsBWwFY/xHSxGSQZLEGSSkr0bLzGvgYovz+g\
    cM2HKCU0+ct/7AjYbJsaQ5v4jhxb+uuqi0Q2ppgjEJu8FvJusN3d/m6w9P4kx+0g5ADkAOQA5ADkwHPPHl++Bp9GDSRXuYYK\
    fheN7PpBagKmtFlkfZZeMZjmYVhjNWDTp+TAjcNH6oGkHZ5fEMyrIRVBq00pgj74MLgHhA6EDoQOhM4xhU5y0RxYefFydE56\
    uVwnc1qdXOeY+Dp3VZlVvOjkS+VbTsoPqG07PL/OmVdD65wOnoND30DfQN9A30DfQN8s9E0ySykpbVrvWNYPN1BMPojYHLoa\
    C5tQrmqRXNh8dvjo0eMm+Bh9cPNq6Ec6zS6UzWs0qicy1p92PdWDG+tPu57q3471p10Pg8FgMBhIJkgmSCZIJkhmjUjmMkA8\
    DcpUwaMWImpkvI6kmVcFmsnDUM5q3Tk922tyAk+3m2SaWXFHwJrFmuhHtv02yOZrJJiHmnsB8dWe556bAvHVnueeuwPxYI8w\
    GAwGAxkEGQQZBBkEGdxiytUWNeWqGz0V6VLr6pCzrh6452PIlZ9MQMoV3ffxix9owXjksWHIR/dMJC8vMt8QNlZmL5pMzWwS\
    jDMlRjKqNUnUsRzSbwJyemmOmIRXYcTmgTDioqKDTnmxHiK2iM874oP4g8ZDxEHEQcRBxEHEPevj3UwlnXqYSi7WVChnW4q1\
    XibW2rlWCyIT8/QDCLZiW5TlmsNHizUTXCHVeoeSank1EGoQahBqEGoQahBqoG2b0rbVK3rxmt6mSNvS1fvEpE1OY1K8dYvy\
    LBNn7M/tnhVvWY+9v9gue3lpNRZuS+1QEm4/O3ykcLMFVQi3du8wwm1ezZFfAQRhhXgIZwhnCGcIZwhnEM5XQTi1Hwv6hZgd\
    p0rudMsquf4DW5bboaSSb1xOeqZlG12hkzvdA021PK8HQhnxiIdQhlCGUIZQhlCuBWF2Ka6irOpSiHlJP50WMQ9DHmWzWlZN\
    1S2E1dlyeuenopn5XLFhbKVYJJQyJ3+mJBuGQXRvSjVKe5Z0LUiFXoqghaqxuE72jBLXH11OUlwnRR2ho+einhfSfYAyxB80\
    HuIO4g7iDuIO4u41UdBQykljFvMJqeJufMGUFhMj4OSYabNkttWZnBva7p9aJqtvg1jZl9GmC3Iaaz+FqEWGWucXtRRbqSTl\
    vjh89ItaTHBVb4IDCbl5NaSOK/891QOSngqWoV7U+wrqxX0A7gNwH4D7ANwHvIL7gCRVo7uVbuRndZLmRiyJTuR9Fszs8C/F\
    kllJFbNo166oscb3eEzi2r85fKTGtwUdAdbOq3kZrHZ07f4g/rDx0GjQaNBo0GjQaK9Ao2nBx42RDKsGdX3IH5mPpdLhkyWu\
    VrawJ2H7p7I7YeUZyzJJRu4rzZ8US1qrzkPzp/SM7NMtZmOfVs3E3jnUuPzpulnYTzAJe6/wKVqn8HmO9ZhEEloHWgdaB1rn\
    SMPap5UTSJJdDg86qn2nHcgKSHpOGik0yKQQndd+GqvBG9oPYo/UWp8e+chqLM6SOKfWimQutmo9MqjYDCV5deNyVowMMtFH\
    kFiLel6UyFo1ShL1Sh/M1A2RBZEFkQWRVY+RHasXxRPILFIBndn2+ePs/7JhzW8=";

const FRAME_AT: &str = "\
    eNrVl19v2jAQwN/5FCe0R5zGrISyt32HvU0T8pIjcZvYzDZ0XdXvvrMTSNYSVLUTSRGC+P75/MM+H48TgOknmxZYiekXmEbR\
    Fb3r8dUeU6eNjephdGu1ms68g91i6q1/CqXQ2Fa43tNQkhkp44hHca3K0KZGbl2j+VYgbIyoEASkpUTlwBb63oJwJMnlHhU4\
    WWFUe6fCoiW/7zQAeAyfJJaZjxXiMOGYdcK44BC0z6b86kJEiGfNzHHU2lpaZ2Pn85AqZ4JZ/LVDlWJrprfHCdeiM5VU250j\
    1SEzEhW69Nnx+ayVpXqnvNlNR+bWlV9Z3EiejjHxN9F8FlTf/TOGJpeOP0WYdL+beH3IUGVMb9hGGutYSLkPH+crqCxI5TT9\
    Qnwe+5H3mIF1sizHCJVyHgYrrVyr7NxWrAEetiIfFbX5ezcjfxu1Utizx3e1WAVmjooHyrxwRY1vTPAox3fCW74RnqZFnYOX\
    hBPr2XlTCMWS6m0upBoVwGSgUlhqWmta6vSuHyMEPdW/TDzAZbjNFye4JS+53STXsX8NA08rZHWIfnb1NVE3DCBp65X34sFe\
    8t6YL07B5KdK4OfrRTIMSp8ro3Wfa2XCxQt6AysPUu+cfzZC5Rephav/2dKgMdr4DCpRbrSpMJu+8HMib7u/IFGYC0dd4sH2\
    x2vIhlzZHzT63An3Rh7ncJ1M/GFY8uVrSPLlYCj58gOwPDr1szyYdP4UjeO6ZvzyNCf+6WnyFzZjkpg=";
