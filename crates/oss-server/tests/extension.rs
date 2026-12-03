//! The `extension` module: the capability handshake, pack downloads, pack
//! data, arena entry for arenas that require packs, and classic clients.
//! Every name, pack and archive here is invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::wire::FixedStr;

use oss_server::module::{Module, ModuleError};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::extension::{self, ExtensionData, parse_packs_setting};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::registry::{Owner, Scope};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const PACK_ID: &str = "example.voice-menu";
/// An invented stand-in for a pack archive: an empty zip's end record.
const ARCHIVE: &[u8] = b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn temp_zone(files: &[(&str, &[u8])]) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-ext-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

/// Echoes a pack's DATA back to its sender, reversed, through `send_data`.
struct Echo;

impl Module for Echo {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.on::<ExtensionData>(me, Scope::Global, |z, ev| {
            let mut back = ev.payload.clone();
            back.reverse();
            assert!(extension::send_data(z, ev.player, &ev.pack_id, &back));
        });
        Ok(())
    }
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "echo"]);
        let zone = ServerBuilder::new(&dir.0)
            .module("echo", &[], || Echo)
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

    fn login(&mut self, name: &str) -> PlayerId {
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
        p
    }

    /// Asks for an arena by name, or the public arena for `None`.
    fn go(&mut self, p: PlayerId, arena: Option<&str>) {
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
        self.tick(10);
    }

    fn send(&mut self, p: PlayerId, data: &[u8]) {
        self.zone.handle_packet(p, data);
        self.tick(2);
    }

    fn frame(&mut self, p: PlayerId, f: Frame) {
        let bytes = f.encode(Via::DATAGRAM).expect("encode");
        self.send(p, &bytes);
    }

    /// Everything the player was sent since the last call, sized transfers
    /// included.
    fn packets(&mut self, p: PlayerId) -> Vec<Vec<u8>> {
        self.lo.take(p).into_iter().map(|(d, _)| d).collect()
    }

    fn arena_name(&self, p: PlayerId) -> Option<String> {
        let a = self.zone.players.get(p)?.arena?;
        Some(self.zone.arenas.get(a)?.name.clone())
    }
}

fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(data).into()
}

fn caps(packs: Vec<PackEntry>) -> Frame {
    Frame::control(Message::Caps(Caps {
        ext_protocol: 1,
        api_version: 1,
        caps: Capabilities {
            compress: vec![ext::compression::ZSTD],
            max_datagram: Some(1200),
            ..Capabilities::default()
        },
        packs,
    }))
}

/// The extension frames among `packets` (datagrams and sized transfers).
fn ext_frames(packets: &[Vec<u8>]) -> Vec<Frame> {
    packets
        .iter()
        .filter(|d| d.first() == Some(&ext::TYPE))
        .map(|d| {
            Frame::decode(d, Via::DATAGRAM)
                .or_else(|_| Frame::decode(d, Via::Sized))
                .expect("server sends valid frames")
        })
        .collect()
}

fn base_files() -> Vec<(&'static str, &'static [u8])> {
    vec![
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
            "arenas/needpack/arena.conf",
            b"[Packs]\nRequired = example.voice-menu 1.0.0\n",
        ),
        // requires a pack that is on disk but not in the zone's catalog
        (
            "arenas/orphan/arena.conf",
            b"[Packs]\nRequired = example.lights 1.0.0\n",
        ),
        ("packs/example.voice-menu-1.0.0.zip", ARCHIVE),
        (
            "packs/example.lights-1.0.0.zip",
            b"PK\x05\x06 invented lights",
        ),
    ]
}

#[test]
fn two_caps_clients_complete_the_handshake_and_download_the_pack() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let want = sha256(ARCHIVE);
    for name in ["alpha-tester", "beta-tester"] {
        let p = h.login(name);
        h.packets(p);
        h.frame(p, caps(vec![]));
        let got = ext_frames(&h.packets(p));
        let [
            Frame {
                message: Message::CapsAck(ack),
                ..
            },
        ] = &got[..]
        else {
            panic!("expected one CAPS_ACK, got {got:?}");
        };
        // of what the client offered, only max_datagram is implemented: it
        // is granted (the default ceiling is the offer), compression is not
        assert_eq!(
            ack.caps,
            Capabilities {
                max_datagram: Some(1200),
                ..Capabilities::default()
            }
        );
        assert_eq!(ack.packs.len(), 1);
        assert_eq!(ack.packs[0].pack.id, PACK_ID);
        assert_eq!(ack.packs[0].pack.version, [1, 0, 0]);
        assert_eq!(ack.packs[0].pack.sha256, want);
        assert!(!ack.packs[0].required);

        h.frame(p, Frame::control(Message::PackWant { sha256: want }));
        let got = ext_frames(&h.packets(p));
        let [
            Frame {
                long: true,
                message:
                    Message::PackBlob {
                        sha256: blob_sha,
                        zip,
                    },
                ..
            },
        ] = &got[..]
        else {
            panic!("expected one PACK_BLOB, got {got:?}");
        };
        assert_eq!(*blob_sha, want);
        assert_eq!(zip, ARCHIVE);
        assert_eq!(sha256(zip), want, "the archive matches its hash");
        assert!(extension::has_pack(&h.zone, p, PACK_ID));

        // a second CAPS in the same session is ignored
        h.frame(p, caps(vec![]));
        assert!(ext_frames(&h.packets(p)).is_empty());
    }
}

#[test]
fn an_unoffered_hash_is_unavailable() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let p = h.login("gamma-tester");
    h.frame(p, caps(vec![]));
    h.packets(p);
    h.frame(p, Frame::control(Message::PackWant { sha256: [7; 32] }));
    let got = ext_frames(&h.packets(p));
    assert!(
        matches!(
            &got[..],
            [Frame {
                message: Message::PackUnavailable {
                    sha256: [7, ..],
                    reason: 1
                },
                ..
            }]
        ),
        "{got:?}"
    );
}

#[test]
fn pack_data_is_routed_by_pack_idx() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let p = h.login("delta-tester");
    h.frame(p, caps(vec![]));
    h.packets(p);
    h.frame(p, Frame::data(0, vec![1, 2, 3]));
    let got = ext_frames(&h.packets(p));
    assert_eq!(got, vec![Frame::data(0, vec![3, 2, 1])]);
    // DATA on an index that wasn't assigned is dropped
    h.frame(p, Frame::data(9, vec![1]));
    assert!(ext_frames(&h.packets(p)).is_empty());
}

#[test]
fn a_classic_client_joins_the_public_arena_and_never_sees_an_extension_frame() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let p = h.login("classic-pilot");
    h.go(p, None);
    h.tick(20);
    assert_eq!(h.arena_name(p).as_deref(), Some("0"));
    let sent = h.packets(p);
    assert!(!sent.is_empty());
    assert!(
        sent.iter().all(|d| d.first() != Some(&ext::TYPE)),
        "a client without CAPS was sent an extension frame"
    );
    assert!(h.lo.take_disconnects().is_empty());
}

#[test]
fn a_required_pack_holds_entry_until_downloaded() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    // someone in the public arena, so it is running and can take refusals
    let anchor = h.login("anchor-pilot");
    h.go(anchor, None);

    let p = h.login("caps-pilot");
    h.frame(p, caps(vec![]));
    let got = ext_frames(&h.packets(p));
    let Some(Frame {
        message: Message::CapsAck(ack),
        ..
    }) = got.first()
    else {
        panic!("no CAPS_ACK: {got:?}");
    };
    // the arena requires a pack from the zone's catalog
    let sha = ack.packs[0].pack.sha256;

    h.go(p, Some("needpack"));
    h.tick(50);
    assert_eq!(h.arena_name(p), None, "entered before downloading");

    h.frame(p, Frame::control(Message::PackWant { sha256: sha }));
    h.tick(20);
    assert_eq!(h.arena_name(p).as_deref(), Some("needpack"));
}

#[test]
fn a_client_listing_the_pack_in_caps_enters_at_once() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let p = h.login("cached-pilot");
    h.frame(
        p,
        caps(vec![PackEntry {
            id: PACK_ID.into(),
            version: [1, 0, 0],
            sha256: sha256(ARCHIVE),
        }]),
    );
    h.go(p, Some("needpack"));
    h.tick(20);
    assert_eq!(h.arena_name(p).as_deref(), Some("needpack"));
}

/// Only the archive hash counts. A client listing the same pack id at another
/// version and hash (a stale cached copy) does not hold the arena's pack: it
/// waits outside until it has fetched the catalog's archive.
#[test]
fn a_stale_listed_pack_does_not_count_as_held() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    // someone in the public arena, so it is running and can take refusals
    let anchor = h.login("anchor-pilot");
    h.go(anchor, None);

    let p = h.login("stale-pilot");
    let stale = sha256(b"an older build of the pack");
    assert_ne!(stale, sha256(ARCHIVE));
    h.frame(
        p,
        caps(vec![PackEntry {
            id: PACK_ID.into(),
            version: [0, 9, 0],
            sha256: stale,
        }]),
    );
    h.packets(p);
    h.go(p, Some("needpack"));
    h.tick(50);
    assert_eq!(h.arena_name(p), None, "entered on a stale hash");

    h.frame(
        p,
        Frame::control(Message::PackWant {
            sha256: sha256(ARCHIVE),
        }),
    );
    h.tick(20);
    assert_eq!(h.arena_name(p).as_deref(), Some("needpack"));
}

#[test]
fn a_classic_client_is_sent_elsewhere_from_a_required_pack_arena() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let anchor = h.login("anchor-pilot");
    h.go(anchor, None);
    let p = h.login("classic-pilot");
    h.go(p, Some("needpack"));
    h.tick(20);
    assert_eq!(h.arena_name(p).as_deref(), Some("0"));
    let sent = h.packets(p);
    assert!(sent.iter().all(|d| d.first() != Some(&ext::TYPE)));
    assert!(
        sent.iter()
            .any(|d| d.windows(14).any(|w| w == b"add-on packs t")),
        "the player is told why"
    );
}

#[test]
fn malformed_extension_frames_never_take_the_zone_down() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let p = h.login("fuzz-pilot");
    h.go(p, None);
    // before CAPS: anything but CAPS is dropped
    h.frame(p, Frame::data(0, vec![1]));
    h.frame(p, Frame::control(Message::PackWant { sha256: [1; 32] }));
    let mut junk: Vec<Vec<u8>> = vec![
        vec![ext::TYPE],
        vec![ext::TYPE, 2, 1, 0],
        vec![ext::TYPE, 1, 0x7f, 0, 0xff, 0xff, 0, 0],
        vec![ext::TYPE, 1, 1, 0, 0xff, 0xff, 9, 0, 1],
        vec![ext::TYPE, 1, 1, 1, 0xff, 0xff, 0, 0],
        vec![ext::TYPE, 1, 0x10, 0, 0xff, 0xff, 0, 0],
    ];
    junk.push([&[ext::TYPE, 1, 0x10, 0, 0, 0, 0xd9, 0x01][..], &[0; 473]].concat());
    // every prefix of a valid CAPS
    let good = caps(vec![]).encode(Via::DATAGRAM).expect("encode");
    for n in 1..good.len() {
        junk.push(good[..n].to_vec());
    }
    // a little deterministic noise
    let mut x: u32 = 0x1234_5678;
    for _ in 0..200 {
        let len = (x % 64) as usize;
        let mut d = vec![ext::TYPE];
        for _ in 0..len {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            d.push(x as u8);
        }
        junk.push(d);
    }
    for d in &junk {
        h.send(p, d);
    }
    assert!(h.lo.take_disconnects().is_empty());
    assert!(h.zone.players.get(p).is_some());
    assert_eq!(h.arena_name(p).as_deref(), Some("0"));
    // and the handshake still works afterwards
    h.packets(p);
    h.frame(p, caps(vec![]));
    assert!(matches!(
        &ext_frames(&h.packets(p))[..],
        [Frame {
            message: Message::CapsAck(_),
            ..
        }]
    ));
}

/// The spec's `parse_packs_setting` vectors, vendored from the extension
/// spec repository (see `vectors/extensions/README.md`).
#[test]
fn packs_setting_vectors() {
    let file: serde_json::Value = serde_json::from_str(include_str!(
        "vectors/extensions/pack-format/zone-declaration.json"
    ))
    .expect("json");
    let cases = file["cases"].as_array().expect("cases");
    for c in cases {
        let input = &c["input"];
        let got = parse_packs_setting(
            input["required"].as_str().expect("required"),
            input["optional"].as_str().expect("optional"),
        );
        let got = match got {
            Ok(s) => {
                let list = |v: &[extension::PackRef]| {
                    v.iter()
                        .map(|r| serde_json::json!({"pack_id": r.pack_id, "version": r.version}))
                        .collect::<Vec<_>>()
                };
                serde_json::json!({"valid": true, "required": list(&s.required), "optional": list(&s.optional)})
            }
            Err(e) => serde_json::json!({
                "valid": false, "code": e.code, "where": e.r#where, "message": e.message
            }),
        };
        assert_eq!(got, c["expect"]["ok"], "{}", c["id"]);
    }
    assert_eq!(cases.len(), 8);
}

#[test]
fn an_arena_requiring_a_pack_outside_the_catalog_refuses_everyone() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let anchor = h.login("anchor-pilot");
    h.go(anchor, None);
    let p = h.login("caps-pilot");
    h.frame(p, caps(vec![]));
    let got = ext_frames(&h.packets(p));
    let Some(Frame {
        message: Message::CapsAck(ack),
        ..
    }) = got.first()
    else {
        panic!("no CAPS_ACK: {got:?}");
    };
    // only the catalog is offered, whatever the arenas on disk list
    assert!(ack.packs.iter().all(|a| a.pack.id == PACK_ID));
    h.go(p, Some("orphan"));
    h.tick(20);
    assert_eq!(
        h.arena_name(p).as_deref(),
        Some("0"),
        "sent elsewhere, not held"
    );
    assert!(
        h.packets(p)
            .iter()
            .any(|d| d.windows(14).any(|w| w == b"add-on packs t")),
        "the player is told why"
    );
}
