//! The `extension` module: the capability handshake, pack downloads, pack
//! data, arena entry for arenas that require packs, and classic clients.
//! Every name, pack and archive here is invented for the test.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::compress::{self, Dir};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::wire::FixedStr;

use oss_server::module::{Module, ModuleError};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::extension::{self, ExtensionData, parse_packs_setting};
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::registry::{Owner, Scope};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const PACK_ID: &str = "example.voice-menu";
/// An invented pack archive for `PACK_ID`, one the zone's checks take.
static ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(PACK_ID, "1.0.0", "", &[]));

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
        Self::with(dir, &[])
    }

    /// A zone running `more` modules as well.
    fn with(dir: &TempDir, more: &[&'static str]) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "echo"]);
        modules.extend(more);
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
        ("packs/example.voice-menu-1.0.0.zip", &ARCHIVE[..]),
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
    let want = sha256(&ARCHIVE[..]);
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
        // max_datagram is granted (the default ceiling is the offer), and so
        // is zstd compression
        assert_eq!(
            ack.caps,
            Capabilities {
                max_datagram: Some(1200),
                compress: vec![ext::compression::ZSTD],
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
        assert_eq!(zip, &ARCHIVE[..]);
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
            sha256: sha256(&ARCHIVE[..]),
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
    assert_ne!(stale, sha256(&ARCHIVE[..]));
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
            sha256: sha256(&ARCHIVE[..]),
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
fn a_classic_client_is_told_and_disconnected_when_every_arena_requires_a_pack() {
    // pack-format 0.8.0: no message refuses arena entry, so a player no
    // running arena admits is told why and then disconnected, rather than
    // left on a loading screen outside any arena
    let mut files = base_files();
    files.push((
        "arenas/(public)/arena.conf",
        b"[Packs]\nRequired = example.voice-menu 1.0.0\n",
    ));
    let dir = temp_zone(&files);
    let mut h = H::new(&dir);
    let p = h.login("classic-pilot");
    h.go(p, None);
    h.tick(20);
    assert_eq!(h.arena_name(p), None);
    let line = b"Arena 0 requires add-on packs you don't have. There is no other arena to join.";
    assert_eq!(
        h.packets(p)
            .iter()
            .filter(|d| d.windows(line.len()).any(|w| w == line))
            .count(),
        1
    );
    let dropped = h.lo.take_disconnects();
    assert_eq!(dropped.len(), 1, "and disconnected");
    assert_eq!(dropped[0].player, p);
    assert!(h.zone.players.get(p).is_none(), "and the slot freed");
}

/// oss-server#732: where `arenaperm` runs, a player without a staff arena's
/// capability whose client can take packs is sent on to an arena whose
/// required pack they are still to download, not disconnected. (They enter
/// it at once, as before #732: a player sent on at pre-enter isn't held for
/// the new arena's packs, oss-server#737.) A classic client, which can't
/// take the pack, has nowhere to go: it is told and disconnected, and never
/// plays in the staff arena.
#[test]
fn arenaperm_sends_a_client_still_to_download_on_and_disconnects_a_classic_one() {
    let mut files = base_files();
    files.push((
        "arenas/staff/arena.conf",
        b"[Misc]\nA = 1\n[General]\nNeedCap = invented_staff_cap\n",
    ));
    let dir = temp_zone(&files);
    let mut h = H::with(&dir, &["arenaperm"]);
    // someone in the pack arena, so it is running; nobody in the public one
    let anchor = h.login("anchor-pilot");
    h.frame(
        anchor,
        caps(vec![PackEntry {
            id: PACK_ID.into(),
            version: [1, 0, 0],
            sha256: sha256(&ARCHIVE[..]),
        }]),
    );
    h.go(anchor, Some("needpack"));
    h.tick(20);
    assert_eq!(h.arena_name(anchor).as_deref(), Some("needpack"));

    let p = h.login("caps-pilot");
    h.frame(p, caps(vec![]));
    let got = ext_frames(&h.packets(p));
    assert!(
        matches!(
            got.first(),
            Some(Frame {
                message: Message::CapsAck(_),
                ..
            })
        ),
        "no CAPS_ACK: {got:?}"
    );
    h.go(p, Some("staff"));
    h.tick(50);
    assert!(h.zone.players.get(p).is_some(), "not disconnected");
    assert!(h.lo.take_disconnects().is_empty(), "not disconnected");
    assert_eq!(h.arena_name(p).as_deref(), Some("needpack"), "sent on");

    let classic = h.login("classic-pilot");
    h.packets(classic);
    h.go(classic, Some("staff"));
    for _ in 0..50 {
        assert_ne!(h.arena_name(classic).as_deref(), Some("staff"));
        h.tick(1);
    }
    let line = b"no other arena you may join";
    assert_eq!(
        h.packets(classic)
            .iter()
            .filter(|d| d.windows(line.len()).any(|w| w == line))
            .count(),
        1,
        "told once"
    );
    let dropped = h.lo.take_disconnects();
    assert_eq!(dropped.len(), 1, "and disconnected");
    assert_eq!(dropped[0].player, classic);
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

// ---- compression (spec page `compression`) ----------------------------------

/// A pack payload of `n` bytes of invented, repetitive text: large enough to
/// be compressed, small enough for the echo to fit one datagram frame.
fn chatter(n: usize) -> Vec<u8> {
    b"Outpost relay: all quiet on deck four. "
        .iter()
        .copied()
        .cycle()
        .take(n)
        .collect()
}

/// The `COMPRESSED` frame a client would send for `packet`.
fn c2s_compressed(packet: &[u8]) -> Frame {
    compress::compress(Dir::C2S, packet).expect("compressible")
}

/// Decodes an S2C `COMPRESSED` body with the zstd grant.
fn unpack(body: &[u8]) -> Vec<u8> {
    compress::decompress(Dir::S2C, Some(ext::compression::ZSTD), body)
        .expect("valid frame")
        .expect("granted")
}

fn settings_packet(packets: &[Vec<u8>]) -> Option<&Vec<u8>> {
    packets
        .iter()
        .find(|d| d.first() == Some(&oss_proto::s2c::kind::SETTINGS))
}

#[test]
fn a_granted_client_gets_large_reliables_compressed_and_a_classic_one_does_not() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let classic = h.login("classic-tester");
    let granted = h.login("zstd-tester");
    h.frame(granted, caps(vec![]));
    h.packets(granted);
    h.go(classic, None);
    h.go(granted, None);

    // The arena settings packet (1428 bytes, reliable) goes plain to the
    // classic client and as COMPRESSED to the granted one.
    let plain = h.packets(classic);
    let settings = settings_packet(&plain).expect("classic client gets settings");
    assert!(settings.len() >= compress::MIN_LEN);
    assert!(
        ext_frames(&plain).is_empty(),
        "a classic client never sees an extension frame"
    );
    let got = h.packets(granted);
    assert!(settings_packet(&got).is_none(), "no plain settings packet");
    let inner: Vec<Vec<u8>> = got
        .iter()
        .filter(|d| d.first() == Some(&ext::TYPE))
        .filter_map(
            |d| match Frame::decode(d, Via::Datagram { max_frame: 1168 }) {
                Ok(Frame {
                    message: Message::Compressed(body),
                    ..
                }) => {
                    assert!(d.len() <= 1168, "fits the session's frame limit");
                    Some(unpack(&body))
                }
                _ => None,
            },
        )
        .collect();
    let unpacked = settings_packet(&inner).expect("settings arrive compressed");
    assert_eq!(unpacked, settings, "and decompress to the same bytes");
    let wire = got
        .iter()
        .filter(|d| d.first() == Some(&ext::TYPE))
        .map(Vec::len)
        .min()
        .unwrap_or(0);
    assert!(
        wire * 2 < settings.len(),
        "compressed {wire} of {}",
        settings.len()
    );
    // Positions are never compressed.
    assert!(inner.iter().all(|p| p[0] != oss_proto::s2c::kind::POSITION));
}

#[test]
fn compressed_data_from_a_granted_client_is_handled_and_the_reply_compressed() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let p = h.login("echo-tester");
    h.frame(p, caps(vec![]));
    h.packets(p);
    let payload = chatter(1100);
    let inner = Frame::data(0, payload.clone())
        .encode(Via::Sized)
        .expect("encode");
    h.frame(p, c2s_compressed(&inner));
    let got = ext_frames(&h.packets(p));
    let [
        Frame {
            message: Message::Compressed(body),
            ..
        },
    ] = &got[..]
    else {
        panic!("expected the echo as one COMPRESSED frame, got {got:?}");
    };
    let mut back = payload;
    back.reverse();
    let echo = Frame::decode(&unpack(body), Via::Sized).expect("inner frame");
    assert_eq!(echo, Frame::data(0, back));
}

#[test]
fn compression_off_or_not_offered_changes_nothing() {
    let mut files = base_files();
    files[0] = (
        "conf/global.conf",
        b"[Packs]\nOptional = example.voice-menu 1.0.0\n[Extensions]\nCompress = 0\n",
    );
    let dir = temp_zone(&files);
    let mut h = H::new(&dir);
    let p = h.login("plain-tester");
    h.frame(p, caps(vec![]));
    let got = ext_frames(&h.packets(p));
    let [
        Frame {
            message: Message::CapsAck(ack),
            ..
        },
    ] = &got[..]
    else {
        panic!("expected CAPS_ACK, got {got:?}");
    };
    assert!(ack.caps.compress.is_empty(), "not granted");
    h.go(p, None);
    let got = h.packets(p);
    assert!(settings_packet(&got).is_some(), "settings go plain");
    // COMPRESSED from a client without the grant is ignored.
    let inner = Frame::data(0, chatter(1100))
        .encode(Via::Sized)
        .expect("encode");
    h.frame(p, c2s_compressed(&inner));
    assert!(ext_frames(&h.packets(p)).is_empty());
}

#[test]
fn hostile_compressed_frames_are_dropped_and_the_zone_carries_on() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let p = h.login("bomb-tester");
    h.frame(p, caps(vec![]));
    h.packets(p);
    // An RLE bomb: 9 blocks of 128 KiB (1152 KiB) from 47 bytes, claiming 1 MiB.
    let mut bomb = vec![ext::compression::ZSTD];
    bomb.extend_from_slice(&(1u32 << 20).to_le_bytes());
    bomb.extend_from_slice(&compress::ZSTD_MAGIC);
    bomb.extend_from_slice(&[0x00, 0x38]);
    for i in 0..9u32 {
        let hdr = ((128u32 * 1024) << 3) | (1 << 1) | u32::from(i == 8);
        bomb.extend_from_slice(&hdr.to_le_bytes()[..3]);
        bomb.push(0);
    }
    let inner = Frame::data(0, chatter(1100))
        .encode(Via::Sized)
        .expect("encode");
    let Message::Compressed(good) = c2s_compressed(&inner).message else {
        unreachable!()
    };
    let truncated = good[..good.len() - 7].to_vec();
    let mut oversize = good.clone();
    oversize[1..5].copy_from_slice(&(17u32 << 20).to_le_bytes());
    for body in [
        bomb,
        truncated,
        oversize,
        vec![0x01],
        vec![0x02, 0, 0, 0, 0],
    ] {
        h.frame(p, Frame::control(Message::Compressed(body)));
        assert!(
            ext_frames(&h.packets(p)).is_empty(),
            "dropped, nothing echoed"
        );
    }
    // the session still works
    h.frame(p, c2s_compressed(&inner));
    assert_eq!(ext_frames(&h.packets(p)).len(), 1);
}

// ---- a long pack list (`pack_list`, spec page `extension-packet` 0.8.0) ------

/// A zone whose catalog holds `n` packs, the first three required, each
/// with its own invented archive. Returns the files and each pack's id, hash
/// and required flag, in catalog order.
/// Zone files: path and contents.
type Files = Vec<(String, Vec<u8>)>;
/// A catalog pack: id, archive hash, required.
type CatalogPack = (String, [u8; 32], bool);

fn big_catalog(n: usize) -> (Files, Vec<CatalogPack>) {
    let mut files: Files = Vec::new();
    let mut packs = Vec::new();
    for i in 0..n {
        let id = format!("example.catalog-pack-{i:02}");
        let zip = pack_archive::build_archive(&id, "1.0.0", "", &[]);
        packs.push((id.clone(), sha256(&zip), i < 3));
        files.push((format!("packs/{id}-1.0.0.zip"), zip));
    }
    let list = |req: bool| {
        packs
            .iter()
            .filter(|(_, _, r)| *r == req)
            .map(|(id, _, _)| format!("{id} 1.0.0"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    files.push((
        "conf/global.conf".into(),
        format!(
            "[Packs]\nRequired = {}\nOptional = {}\n",
            list(true),
            list(false)
        )
        .into_bytes(),
    ));
    for (path, data) in base_files() {
        if !path.starts_with("conf/global.conf") && !path.starts_with("arenas/orphan") {
            files.push((path.into(), data.to_vec()));
        }
    }
    (files, packs)
}

fn temp_zone_owned(files: &Files) -> TempDir {
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(p, d)| (p.as_str(), d.as_slice()))
        .collect();
    temp_zone(&refs)
}

fn caps_with(caps: Capabilities) -> Frame {
    Frame::control(Message::Caps(Caps {
        ext_protocol: 1,
        api_version: 1,
        caps,
        packs: vec![],
    }))
}

/// The extension frames the player was sent, with `COMPRESSED` ones
/// unwrapped, each with its size on the wire before unwrapping.
fn frames_unwrapped(packets: &[Vec<u8>]) -> Vec<(Frame, usize)> {
    packets
        .iter()
        .filter(|d| d.first() == Some(&ext::TYPE))
        .map(|d| {
            let f = Frame::decode(d, Via::Sized).expect("server sends valid frames");
            match &f.message {
                Message::Compressed(body) => (
                    Frame::decode(&unpack(body), Via::Sized).expect("valid inner frame"),
                    d.len(),
                ),
                _ => (f, d.len()),
            }
        })
        .collect()
}

/// Runs the handshake with `offer` and returns the CAPS_ACK and the
/// `PACK_LIST` frames that followed it, with their sizes.
fn handshake(
    h: &mut H,
    p: PlayerId,
    offer: Capabilities,
) -> (ext::CapsAck, Vec<(ext::PackList, usize)>) {
    h.packets(p);
    h.frame(p, caps_with(offer));
    let mut got = frames_unwrapped(&h.packets(p)).into_iter();
    let Some((
        Frame {
            message: Message::CapsAck(ack),
            ..
        },
        _,
    )) = got.next()
    else {
        panic!("the first frame is not CAPS_ACK");
    };
    let lists = got
        .map(|(f, n)| match f.message {
            Message::PackList(l) => (l, n),
            other => panic!("expected only PACK_LIST after CAPS_ACK, got {other:?}"),
        })
        .collect();
    (ack, lists)
}

#[test]
fn a_pack_list_client_is_offered_all_24_packs() {
    let (files, packs) = big_catalog(24);
    let dir = temp_zone_owned(&files);
    let mut h = H::new(&dir);
    // with and without a larger datagram: frames of up to 1168 or 480 bytes
    for (name, max_datagram, max_frame) in [
        ("list-tester-a", Some(1200), 1168),
        ("list-tester-b", None, 480),
    ] {
        let p = h.login(name);
        let (ack, lists) = handshake(
            &mut h,
            p,
            Capabilities {
                compress: vec![ext::compression::ZSTD],
                max_datagram,
                pack_list: true,
                ..Capabilities::default()
            },
        );
        assert!(ack.caps.pack_list);
        assert!(
            ack.packs.is_empty(),
            "CAPS_ACK lists no packs with pack_list"
        );
        assert!(lists.len() > 1, "24 packs take several frames");
        let mut list = ext::PackListBuilder::new();
        for (l, size) in &lists {
            assert!(*size <= max_frame, "{size} > {max_frame}");
            list.add(l).expect("a valid list");
        }
        assert!(list.is_complete());
        let got = list.into_packs();
        assert_eq!(got.len(), 24);
        for (i, (id, sha, required)) in packs.iter().enumerate() {
            let a = &got[i];
            assert_eq!(
                (&a.pack.id, a.pack.sha256, a.required),
                (id, *sha, *required)
            );
            assert_eq!(usize::from(a.pack_idx), i);
        }

        // the last pack is offered: it downloads, and its DATA is routed
        let last = &got[23];
        h.frame(
            p,
            Frame::control(Message::PackWant {
                sha256: last.pack.sha256,
            }),
        );
        let blob = ext_frames(&h.packets(p));
        assert!(
            matches!(&blob[..], [Frame { message: Message::PackBlob { sha256, .. }, .. }] if *sha256 == last.pack.sha256),
            "{blob:?}"
        );
        h.frame(p, Frame::data(last.pack_idx, vec![1, 2]));
        assert_eq!(
            ext_frames(&h.packets(p)),
            vec![Frame::data(last.pack_idx, vec![2, 1])]
        );
    }
}

#[test]
fn a_client_without_pack_list_gets_the_packs_that_fit() {
    let (files, packs) = big_catalog(24);
    let dir = temp_zone_owned(&files);
    let mut h = H::new(&dir);
    let p = h.login("old-client-tester");
    let (ack, lists) = handshake(&mut h, p, Capabilities::default());
    assert!(lists.is_empty(), "no PACK_LIST without the grant");
    assert!(!ack.caps.pack_list);
    let n = ack.packs.len();
    assert!((3..24).contains(&n), "a cut list, {n} packs");
    // required first, then the optional ones in catalog order
    for (i, a) in ack.packs.iter().enumerate() {
        assert_eq!(a.pack.id, packs[i].0);
        assert_eq!(a.required, i < 3);
    }
    // a pack left out is not offered to this client
    h.frame(
        p,
        Frame::control(Message::PackWant {
            sha256: packs[23].1,
        }),
    );
    let got = ext_frames(&h.packets(p));
    assert!(
        matches!(
            &got[..],
            [Frame {
                message: Message::PackUnavailable { reason: 1, .. },
                ..
            }]
        ),
        "{got:?}"
    );
}

#[test]
fn a_pack_list_client_of_a_zone_without_packs_gets_an_empty_list() {
    let files: Files = base_files()
        .into_iter()
        .filter(|(p, _)| !p.starts_with("arenas/"))
        .map(|(p, d)| {
            if p == "conf/global.conf" {
                (p.into(), b"[Chat]\nMessageReliable = 1\n".to_vec())
            } else {
                (p.into(), d.to_vec())
            }
        })
        .collect();
    let dir = temp_zone_owned(&files);
    let mut h = H::new(&dir);
    let p = h.login("empty-list-tester");
    let (ack, lists) = handshake(
        &mut h,
        p,
        Capabilities {
            pack_list: true,
            ..Capabilities::default()
        },
    );
    assert!(ack.caps.pack_list && ack.packs.is_empty());
    let [(l, _)] = &lists[..] else {
        panic!("expected one PACK_LIST, got {lists:?}");
    };
    assert_eq!(l.total, 0);
    assert!(l.packs.is_empty());
}

// ---- cosmetic packs and the entry wait (oss-server#128) ----------------------

/// A zip of `files`, each stored (`deflate` false) or deflated.
fn zip(files: &[(&str, &[u8])], deflate: bool) -> Vec<u8> {
    use std::io::Write;
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in files {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let body = if deflate {
            let mut e =
                flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(data).expect("deflate");
            e.finish().expect("deflate")
        } else {
            data.to_vec()
        };
        let method: u16 = if deflate { 8 } else { 0 };
        let offset = out.len() as u32;
        let head = |sig: u32, central: bool| {
            let mut h = Vec::new();
            h.extend(sig.to_le_bytes());
            if central {
                h.extend(20u16.to_le_bytes());
            }
            h.extend(20u16.to_le_bytes());
            h.extend(0u16.to_le_bytes());
            h.extend(method.to_le_bytes());
            h.extend(0u32.to_le_bytes());
            h.extend(crc.sum().to_le_bytes());
            h.extend((body.len() as u32).to_le_bytes());
            h.extend((data.len() as u32).to_le_bytes());
            h.extend((name.len() as u16).to_le_bytes());
            h.extend(0u16.to_le_bytes());
            if central {
                h.extend([0u8; 6]); // comment length, disk, internal attributes
                h.extend(0u32.to_le_bytes());
                h.extend(offset.to_le_bytes());
            }
            h.extend(name.as_bytes());
            h
        };
        out.extend(head(0x0403_4b50, false));
        out.extend(&body);
        central.extend(head(0x0201_4b50, true));
    }
    let cd_offset = out.len() as u32;
    out.extend(&central);
    out.extend(0x0605_4b50u32.to_le_bytes());
    out.extend([0u8; 4]);
    out.extend((files.len() as u16).to_le_bytes());
    out.extend((files.len() as u16).to_le_bytes());
    out.extend((central.len() as u32).to_le_bytes());
    out.extend(cd_offset.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out
}

#[test]
fn the_cosmetic_flag_comes_from_the_checked_manifest() {
    let pack = |extra: &str| pack_archive::build_archive("example.trails", "1.0.0", extra, &[]);
    let cosmetic = |zip: &[u8]| {
        pack_archive::check_listed(zip, "example.trails", "1.0.0").map(|p| p.manifest.cosmetic)
    };
    assert_eq!(cosmetic(&pack("cosmetic = true")), Ok(true));
    assert_eq!(cosmetic(&pack("cosmetic = false")), Ok(false));
    assert_eq!(cosmetic(&pack("")), Ok(false));
    // not a boolean: the pack is refused, not taken as not cosmetic
    let refused = cosmetic(&pack("cosmetic = \"yes\"")).expect_err("refused");
    assert_eq!(refused.code(), "wrong_type");
}

/// A zone whose `needpack` arena requires `example.trails`, cosmetic or not,
/// plus `also` (more `, id version` entries), with the `[Extensions]`
/// line `wait`.
fn trails_zone(cosmetic: bool, wait: &str, also: &str) -> (TempDir, [u8; 32]) {
    let archive = pack_archive::build_archive(
        "example.trails",
        "1.0.0",
        if cosmetic { "cosmetic = true" } else { "" },
        &[("scripts/main.lua", b"-- nothing")],
    );
    let global = format!(
        "[Chat]\nMessageReliable = 1\n[Extensions]\n{wait}\n[Packs]\nRequired = example.trails 1.0.0\nOptional = example.voice-menu 1.0.0\n"
    );
    let mut files = base_files();
    files.retain(|(p, _)| !p.starts_with("conf/global") && !p.starts_with("arenas/needpack"));
    let arena = format!("[Packs]\nRequired = example.trails 1.0.0{also}\n");
    let files: Vec<(&str, &[u8])> = files
        .into_iter()
        .chain([
            ("conf/global.conf", global.as_bytes()),
            ("arenas/needpack/arena.conf", arena.as_bytes()),
            ("packs/example.trails-1.0.0.zip", &archive[..]),
        ])
        .collect();
    (temp_zone(&files), sha256(&archive))
}

fn ack_packs(h: &mut H, p: PlayerId) -> Vec<ext::AckPack> {
    let got = ext_frames(&h.packets(p));
    match got.first() {
        Some(Frame {
            message: Message::CapsAck(ack),
            ..
        }) => ack.packs.clone(),
        _ => panic!("no CAPS_ACK: {got:?}"),
    }
}

#[test]
fn a_required_cosmetic_pack_is_offered_as_optional_and_holds_no_one_out() {
    let (dir, sha) = trails_zone(true, "PackWaitSeconds = 0", "");
    let mut h = H::new(&dir);
    let anchor = h.login("anchor-pilot");
    h.go(anchor, None);

    let p = h.login("plain-pilot");
    h.frame(p, caps(vec![]));
    let packs = ack_packs(&mut h, p);
    let trails = packs
        .iter()
        .find(|a| a.pack.sha256 == sha)
        .expect("the cosmetic pack is offered");
    assert!(
        !trails.required,
        "a cosmetic pack is never offered as required"
    );

    // it never asks for the pack, and the wait never gives up (0), yet it
    // walks straight in
    h.go(p, Some("needpack"));
    h.tick(20);
    assert_eq!(h.arena_name(p).as_deref(), Some("needpack"));
}

#[test]
fn a_client_that_never_asks_for_a_required_pack_is_refused_at_the_wait() {
    let (dir, sha) = trails_zone(false, "PackWaitSeconds = 3", "");
    let mut h = H::new(&dir);
    let anchor = h.login("anchor-pilot");
    h.go(anchor, None);

    let p = h.login("quiet-pilot");
    h.frame(p, caps(vec![]));
    let packs = ack_packs(&mut h, p);
    assert!(packs.iter().any(|a| a.pack.sha256 == sha && a.required));
    // time spent before asking for the arena doesn't count against the wait
    h.tick(500);

    h.go(p, Some("needpack"));
    h.tick(250);
    assert_eq!(h.arena_name(p), None, "still waiting inside the 3 s");
    h.packets(p);
    h.tick(60);
    assert_eq!(h.arena_name(p).as_deref(), Some("0"), "refused after 3 s");
    assert!(
        h.packets(p)
            .iter()
            .any(|d| d.windows(14).any(|w| w == b"add-on packs t")),
        "the player is told why"
    );
}

#[test]
fn only_a_required_request_extends_the_grace() {
    for (settings, ticks) in [
        ("", 270),
        ("PackWaitSeconds = 0", 270),
        ("PackAskSeconds = 1", 70),
    ] {
        let (dir, _) = trails_zone(false, settings, "");
        let mut h = H::new(&dir);
        let anchor = h.login("anchor-pilot");
        h.go(anchor, None);
        let p = h.login("quiet-pilot");
        h.frame(p, caps(vec![]));
        h.go(p, Some("needpack"));
        if settings.is_empty() {
            h.frame(
                p,
                Frame::control(Message::PackWant {
                    sha256: sha256(&ARCHIVE[..]),
                }),
            );
        }
        h.tick(ticks);
        assert_eq!(h.arena_name(p), None);
        h.tick(40);
        assert_eq!(h.arena_name(p).as_deref(), Some("0"), "{settings}");
    }
}

#[test]
fn asking_for_a_required_pack_already_held_does_not_extend_the_grace() {
    for settings in ["", "PackWaitSeconds = 0"] {
        let (dir, sha) = trails_zone(false, settings, ", example.voice-menu 1.0.0");
        let mut h = H::new(&dir);
        let anchor = h.login("anchor-pilot");
        h.go(anchor, None);
        let p = h.login("eager-pilot");
        h.frame(
            p,
            caps(vec![PackEntry {
                id: "example.trails".into(),
                version: [1, 0, 0],
                sha256: sha,
            }]),
        );
        h.go(p, Some("needpack"));
        for _ in 0..5 {
            h.tick(48);
            h.frame(p, Frame::control(Message::PackWant { sha256: sha }));
        }
        assert_eq!(h.arena_name(p), None);
        h.tick(70);
        assert_eq!(h.arena_name(p).as_deref(), Some("0"), "{settings}");
    }
}

#[test]
fn a_required_request_gets_the_full_download_wait() {
    let (dir, sha) = trails_zone(
        false,
        "PackAskSeconds = 1\nPackWaitSeconds = 5",
        ", example.voice-menu 1.0.0",
    );
    let mut h = H::new(&dir);
    let anchor = h.login("anchor-pilot");
    h.go(anchor, None);
    let p = h.login("slow-pilot");
    h.frame(p, caps(vec![]));
    h.go(p, Some("needpack"));
    h.frame(p, Frame::control(Message::PackWant { sha256: sha }));
    h.tick(480);
    assert_eq!(h.arena_name(p), None);
    h.frame(
        p,
        Frame::control(Message::PackWant {
            sha256: sha256(&ARCHIVE[..]),
        }),
    );
    h.tick(20);
    assert_eq!(h.arena_name(p).as_deref(), Some("needpack"));
}

/// A client fetching two required packs one after the other: each
/// `PACK_WANT` restarts the wait, so it gets in though the whole fetch takes
/// longer than the wait.
#[test]
fn asking_for_a_pack_restarts_the_wait() {
    let (dir, sha) = trails_zone(false, "PackWaitSeconds = 3", ", example.voice-menu 1.0.0");
    let mut h = H::new(&dir);
    let anchor = h.login("anchor-pilot");
    h.go(anchor, None);
    let p = h.login("slow-pilot");
    h.frame(p, caps(vec![]));
    h.packets(p);
    h.go(p, Some("needpack"));
    h.tick(250);
    h.frame(p, Frame::control(Message::PackWant { sha256: sha }));
    h.tick(250);
    assert_eq!(h.arena_name(p), None, "one of two packs is not enough");
    h.frame(
        p,
        Frame::control(Message::PackWant {
            sha256: sha256(&ARCHIVE[..]),
        }),
    );
    h.tick(20);
    assert_eq!(h.arena_name(p).as_deref(), Some("needpack"));
}

/// Asking again for a pack already sent re-sends it but doesn't restart the
/// wait, so a client can't hold its place at the door forever.
#[test]
fn repeating_a_pack_want_does_not_extend_the_wait() {
    let (dir, sha) = trails_zone(false, "PackWaitSeconds = 3", ", example.voice-menu 1.0.0");
    let mut h = H::new(&dir);
    let anchor = h.login("anchor-pilot");
    h.go(anchor, None);
    let p = h.login("eager-pilot");
    h.frame(p, caps(vec![]));
    h.packets(p);
    h.go(p, Some("needpack"));
    // the first request restarts the wait; the rest, every half second, don't
    h.frame(p, Frame::control(Message::PackWant { sha256: sha }));
    for _ in 0..5 {
        h.tick(48);
        h.frame(p, Frame::control(Message::PackWant { sha256: sha }));
    }
    assert_eq!(h.arena_name(p), None);
    h.tick(70);
    assert_eq!(
        h.arena_name(p).as_deref(),
        Some("0"),
        "refused 3 s after the first request"
    );
}

/// A player refused at the wait who asks for the arena again later gets a
/// fresh wait, not an instant refusal.
#[test]
fn a_later_request_for_the_arena_gets_a_fresh_wait() {
    let (dir, sha) = trails_zone(false, "PackWaitSeconds = 3", "");
    let mut h = H::new(&dir);
    let anchor = h.login("anchor-pilot");
    h.go(anchor, None);
    // someone with the pack stays in the arena, so it lives on between the
    // two requests (an empty arena is closed, and a new one is a new id)
    let resident = h.login("resident-pilot");
    h.frame(resident, caps(vec![]));
    h.packets(resident);
    h.go(resident, Some("needpack"));
    h.frame(resident, Frame::control(Message::PackWant { sha256: sha }));
    h.tick(20);
    assert_eq!(h.arena_name(resident).as_deref(), Some("needpack"));

    let p = h.login("returning-pilot");
    h.frame(p, caps(vec![]));
    h.packets(p);
    h.go(p, Some("needpack"));
    h.tick(320);
    assert_eq!(
        h.arena_name(p).as_deref(),
        Some("0"),
        "refused the first time"
    );

    h.tick(1000);
    h.go(p, Some("needpack"));
    h.tick(100);
    assert_eq!(h.arena_name(p), None, "held again, not refused at once");
    h.frame(p, Frame::control(Message::PackWant { sha256: sha }));
    h.tick(20);
    assert_eq!(h.arena_name(p).as_deref(), Some("needpack"));
}

// ---- the pack format's archive checks (oss-server#141) ----------------------

/// The base zone with `example.voice-menu` served as `archive`, listed in
/// `global.conf` under `list` (`Required` or `Optional`), beside a good
/// optional `example.lights`.
fn zone_serving(archive: &[u8], list: &str) -> (TempDir, [u8; 32]) {
    let lights = pack_archive::build_archive("example.lights", "1.0.0", "", &[]);
    let global = format!(
        "[Chat]\nMessageReliable = 1\n[Packs]\n{list} = example.voice-menu 1.0.0\n{}\n",
        if list == "Optional" {
            "Optional = example.voice-menu 1.0.0, example.lights 1.0.0"
        } else {
            "Optional = example.lights 1.0.0"
        }
    );
    let mut files: Vec<(&str, &[u8])> = base_files()
        .into_iter()
        .filter(|(p, _)| {
            !p.starts_with("conf/global")
                && !p.starts_with("packs/")
                && !p.starts_with("arenas/orphan")
        })
        .collect();
    files.push(("conf/global.conf", global.as_bytes()));
    files.push(("packs/example.voice-menu-1.0.0.zip", archive));
    files.push(("packs/example.lights-1.0.0.zip", &lights));
    (temp_zone(&files), sha256(&lights))
}

fn incompatible_pack(api: u8, protocol: u8) -> (TempDir, H, PlayerId, [u8; 32]) {
    let extra = format!("min_ext_protocol = {protocol}");
    let base = pack_archive::build_archive(PACK_ID, "1.0.0", &extra, &[]);
    let manifest = String::from_utf8(read_manifest(&base))
        .unwrap()
        .replace("api_version = 1", &format!("api_version = {api}"));
    let archive = zip(&[("manifest.toml", manifest.as_bytes())], false);
    let sha = sha256(&archive);
    let (dir, _) = zone_serving(&archive, "Required");
    let mut h = H::new(&dir);
    let anchor = h.login("anchor-pilot");
    h.go(anchor, None);
    let p = h.login("caps-pilot");
    h.frame(
        p,
        Frame::control(Message::Caps(Caps {
            api_version: 2,
            ext_protocol: 1,
            caps: Capabilities::default(),
            packs: vec![],
        })),
    );
    assert!(ack_packs(&mut h, p).iter().any(|a| a.pack.sha256 == sha));
    (dir, h, p, sha)
}

#[test]
fn a_required_pack_needing_a_newer_api_or_protocol_sends_the_player_elsewhere() {
    for (api, protocol) in [(3, 1), (2, 2)] {
        let (_dir, mut h, p, _) = incompatible_pack(api, protocol);
        h.go(p, Some("needpack"));
        h.tick(20);
        assert_eq!(h.arena_name(p).as_deref(), Some("0"));
    }
}

/// A `PACK_WANT` for a pack the client's CAPS versions rule out gets
/// `PACK_UNAVAILABLE` reason 2 (refused) and not the pack (pack-format
/// 0.10.0, Compatibility gates), so the client still gets an answer.
#[test]
fn pack_want_for_an_incompatible_pack_is_refused_not_sent() {
    for (api, protocol) in [(3, 1), (2, 2)] {
        let (_dir, mut h, p, sha) = incompatible_pack(api, protocol);
        h.frame(p, Frame::control(Message::PackWant { sha256: sha }));
        let frames = ext_frames(&h.packets(p));
        assert_eq!(frames.len(), 1, "one answer, no pack: {frames:?}");
        assert!(
            matches!(frames[0].message, Message::PackUnavailable { sha256, reason: 2 } if sha256 == sha),
            "refused: {:?}",
            frames[0].message
        );
    }
}

/// Archives for `example.voice-menu 1.0.0` that the checks refuse, each
/// with the code it fails on.
fn refused_archives() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        // an empty zip: no manifest
        (
            "missing_manifest",
            b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0".to_vec(),
        ),
        // a path that climbs out of the folder
        (
            "unsafe_path",
            zip(
                &[("manifest.toml", b"x = 1\n"), ("../escape.lua", b"--")],
                true,
            ),
        ),
        // a file the manifest's [files] doesn't list
        ("file_not_listed", {
            let good = pack_archive::build_archive(PACK_ID, "1.0.0", "", &[]);
            let manifest = read_manifest(&good);
            zip(
                &[("manifest.toml", &manifest), ("scripts/main.lua", b"--")],
                false,
            )
        }),
        // the manifest is another version than the file name and [Packs]
        (
            "pack_mismatch",
            pack_archive::build_archive(PACK_ID, "1.0.1", "", &[]),
        ),
    ]
}

/// The (stored) `manifest.toml` of an archive `build_archive` made: its
/// first entry.
fn read_manifest(zip: &[u8]) -> Vec<u8> {
    let name = u16::from_le_bytes([zip[26], zip[27]]) as usize;
    let size = u32::from_le_bytes(zip[22..26].try_into().unwrap()) as usize;
    zip[30 + name..30 + name + size].to_vec()
}

#[test]
fn the_refused_archives_fail_on_their_codes() {
    for (code, archive) in refused_archives() {
        let e = pack_archive::check_listed(&archive, PACK_ID, "1.0.0").expect_err(code);
        assert_eq!(e.code(), code);
    }
    // a deflated pack is taken like a stored one
    let stored =
        pack_archive::build_archive(PACK_ID, "1.0.0", "", &[("scripts/main.lua", b"-- a")]);
    let deflated = zip(
        &[
            ("manifest.toml", &read_manifest(&stored)),
            ("scripts/main.lua", b"-- a"),
        ],
        true,
    );
    let pack = pack_archive::check_listed(&deflated, PACK_ID, "1.0.0").expect("taken");
    assert_eq!(pack.entry.as_deref(), Some("scripts/main.lua"));
}

#[test]
fn a_required_pack_that_fails_its_checks_is_not_offered_and_its_arena_refuses_everyone() {
    for (code, archive) in refused_archives() {
        let (dir, lights) = zone_serving(&archive, "Required");
        let mut h = H::new(&dir);
        let anchor = h.login("anchor-pilot");
        h.go(anchor, None);
        let p = h.login("caps-pilot");
        h.frame(p, caps(vec![]));
        let offered = ack_packs(&mut h, p);
        assert!(
            offered.iter().all(|a| a.pack.id != PACK_ID),
            "{code}: the refused pack is not offered"
        );
        assert!(
            offered
                .iter()
                .any(|a| a.pack.sha256 == lights && !a.required),
            "{code}: the zone's other packs still are"
        );
        // needpack requires it: nobody can satisfy the arena
        h.go(p, Some("needpack"));
        h.tick(20);
        assert_eq!(
            h.arena_name(p).as_deref(),
            Some("0"),
            "{code}: sent elsewhere"
        );
    }
}

#[test]
fn an_optional_pack_that_fails_its_checks_is_left_out_and_its_arena_still_opens() {
    for (code, archive) in refused_archives() {
        let (dir, lights) = zone_serving(&archive, "Optional");
        let mut h = H::new(&dir);
        let p = h.login("caps-pilot");
        h.frame(p, caps(vec![]));
        let offered = ack_packs(&mut h, p);
        assert_eq!(
            offered.iter().map(|a| a.pack.sha256).collect::<Vec<_>>(),
            vec![lights],
            "{code}: only the good pack is offered"
        );
    }
}

#[test]
fn a_pack_that_passes_is_offered_as_listed() {
    let good = pack_archive::build_archive(PACK_ID, "1.0.0", "", &[("scripts/main.lua", b"-- a")]);
    let (dir, _) = zone_serving(&good, "Required");
    let mut h = H::new(&dir);
    let p = h.login("caps-pilot");
    h.frame(p, caps(vec![]));
    let offered = ack_packs(&mut h, p);
    assert!(
        offered
            .iter()
            .any(|a| a.pack.id == PACK_ID && a.pack.sha256 == sha256(&good) && a.required)
    );
}

// ---- packs added during a session (`PACK_LIST_ADD`, spec `extension-packet` 0.10.0) ----

/// The `PACK_LIST_ADD` frames among what the player was sent, and whether
/// anything else was sent too.
fn list_adds(packets: &[Vec<u8>]) -> (Vec<ext::PackListAdd>, usize) {
    let mut adds = Vec::new();
    let mut other = 0;
    for (f, _) in frames_unwrapped(packets) {
        match f.message {
            Message::PackListAdd(a) => adds.push(a),
            _ => other += 1,
        }
    }
    (adds, other)
}

/// What a feature install does to the zone's files: the pack archive in the
/// pack folder, the pack on global `[Packs]`, and an arena that requires it.
fn install_pack(dir: &TempDir, id: &str, version: &str) -> [u8; 32] {
    let zip = pack_archive::build_archive(id, version, "", &[]);
    std::fs::write(dir.0.join(format!("packs/{id}-{version}.zip")), &zip).expect("write pack");
    let global = dir.0.join("conf/global.conf");
    let mut text = std::fs::read_to_string(&global).expect("global.conf");
    text = text.replace(
        "Optional = example.voice-menu 1.0.0",
        &format!("Optional = example.voice-menu 1.0.0, {id} {version}"),
    );
    std::fs::write(&global, text).expect("write global.conf");
    std::fs::create_dir_all(dir.0.join("arenas/escort")).expect("mkdir");
    std::fs::write(
        dir.0.join("arenas/escort/arena.conf"),
        format!("[Packs]\nRequired = {id} {version}\n"),
    )
    .expect("write arena.conf");
    sha256(&zip)
}

#[test]
fn a_connected_pack_list_player_gets_a_newly_installed_pack_with_no_reconnect() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let anchor = h.login("anchor-pilot");
    h.go(anchor, None);

    // a client granted pack_list, one with the extension but not pack_list,
    // and a classic client that never sends CAPS
    let p = h.login("list-pilot");
    let (_, lists) = handshake(
        &mut h,
        p,
        Capabilities {
            pack_list: true,
            ..Capabilities::default()
        },
    );
    let mut list = ext::PackListBuilder::new();
    for (l, _) in &lists {
        list.add(l).expect("a valid list");
    }
    assert_eq!(list.into_packs().len(), 1, "the voice menu");
    let q = h.login("caps-pilot");
    h.frame(q, caps(vec![]));
    let c = h.login("classic-pilot");
    h.go(c, None);
    for who in [p, q, c] {
        h.packets(who);
    }

    // the install: files changed and config re-read, not yet announced
    let sha = install_pack(&dir, "example.escort-hud", "1.0.0");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.tick(5);
    assert_eq!(
        list_adds(&h.packets(p)).0.len(),
        0,
        "nothing before the install has succeeded"
    );

    // entering an arena that already requires the pack is held, not refused
    h.go(p, Some("escort"));
    h.tick(30);
    assert_eq!(h.arena_name(p), None, "held while the pack is coming");

    // the install succeeded: announce
    assert_eq!(
        extension::announce_catalogue(&mut h.zone),
        1,
        "only the pack_list client"
    );
    h.tick(2);
    let (adds, _) = list_adds(&h.packets(p));
    let [add] = &adds[..] else {
        panic!("expected one PACK_LIST_ADD, got {adds:?}");
    };
    let [entry] = &add.packs[..] else {
        panic!("expected one entry, got {add:?}");
    };
    assert_eq!(
        (
            entry.pack.id.as_str(),
            entry.pack.version,
            entry.pack.sha256,
            entry.required,
            entry.pack_idx
        ),
        ("example.escort-hud", [1, 0, 0], sha, false, 1),
        "the next pack_idx after the voice menu's 0; optional, as global [Packs] lists it"
    );

    // it fetches the pack and enters, in the same session
    h.frame(p, Frame::control(Message::PackWant { sha256: sha }));
    let blob = ext_frames(&h.packets(p));
    assert!(
        matches!(&blob[..], [Frame { message: Message::PackBlob { sha256, .. }, .. }] if *sha256 == sha),
        "{blob:?}"
    );
    h.tick(20);
    assert_eq!(h.arena_name(p).as_deref(), Some("escort"));
    // and its DATA is routed by the new index
    h.frame(p, Frame::data(1, vec![1, 2]));
    assert_eq!(ext_frames(&h.packets(p)), vec![Frame::data(1, vec![2, 1])]);

    // the others were told nothing, and their sessions are as they were
    assert_eq!(list_adds(&h.packets(q)), (vec![], 0));
    assert_eq!(list_adds(&h.packets(c)), (vec![], 0));
    h.frame(q, Frame::control(Message::PackWant { sha256: sha }));
    assert!(
        matches!(
            &ext_frames(&h.packets(q))[..],
            [Frame {
                message: Message::PackUnavailable { reason: 1, .. },
                ..
            }]
        ),
        "the new pack is not offered to a client without pack_list"
    );
    h.go(q, Some("escort"));
    h.tick(30);
    assert_ne!(
        h.arena_name(q).as_deref(),
        Some("escort"),
        "refused, as before"
    );

    // a second call has nothing new to say
    assert_eq!(extension::announce_catalogue(&mut h.zone), 0);
    h.tick(2);
    assert_eq!(list_adds(&h.packets(p)).0.len(), 0);
}

#[test]
fn a_newer_version_is_a_new_entry_with_a_new_index() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let p = h.login("list-pilot");
    handshake(
        &mut h,
        p,
        Capabilities {
            pack_list: true,
            ..Capabilities::default()
        },
    );
    install_pack(&dir, "example.escort-hud", "1.0.0");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    extension::announce_catalogue(&mut h.zone);
    h.tick(2);
    h.packets(p);

    // an update: the newer version replaces the older one on the list
    let zip = pack_archive::build_archive("example.escort-hud", "1.0.1", "", &[]);
    std::fs::write(dir.0.join("packs/example.escort-hud-1.0.1.zip"), &zip).expect("write");
    let global = dir.0.join("conf/global.conf");
    let text = std::fs::read_to_string(&global)
        .expect("read")
        .replace("example.escort-hud 1.0.0", "example.escort-hud 1.0.1");
    std::fs::write(&global, text).expect("write");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    assert_eq!(extension::announce_catalogue(&mut h.zone), 1);
    h.tick(2);
    let (adds, _) = list_adds(&h.packets(p));
    let idx: Vec<(String, [u16; 3], u16)> = adds
        .iter()
        .flat_map(|a| a.packs.iter())
        .map(|e| (e.pack.id.clone(), e.pack.version, e.pack_idx))
        .collect();
    assert_eq!(
        idx,
        vec![("example.escort-hud".to_string(), [1, 0, 1], 2)],
        "index 1 is never reused"
    );
}

#[test]
fn many_new_packs_are_split_within_the_frame_limit() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let p = h.login("list-pilot");
    handshake(
        &mut h,
        p,
        Capabilities {
            pack_list: true,
            ..Capabilities::default()
        },
    );
    h.packets(p);
    let mut listed = vec!["example.voice-menu 1.0.0".to_string()];
    for i in 0..30 {
        let id = format!("example.added-pack-{i:02}");
        let zip = pack_archive::build_archive(&id, "1.0.0", "", &[]);
        std::fs::write(dir.0.join(format!("packs/{id}-1.0.0.zip")), zip).expect("write");
        listed.push(format!("{id} 1.0.0"));
    }
    std::fs::write(
        dir.0.join("conf/global.conf"),
        format!(
            "[Chat]\nMessageReliable = 1\n[Packs]\nOptional = {}\n",
            listed.join(", ")
        ),
    )
    .expect("write");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    assert_eq!(extension::announce_catalogue(&mut h.zone), 1);
    h.tick(2);
    let sent = frames_unwrapped(&h.packets(p));
    let adds: Vec<&ext::PackListAdd> = sent
        .iter()
        .filter_map(|(f, _)| match &f.message {
            Message::PackListAdd(a) => Some(a),
            _ => None,
        })
        .collect();
    assert!(adds.len() > 1, "30 packs take several frames");
    for (f, size) in &sent {
        if matches!(f.message, Message::PackListAdd(_)) {
            assert!(*size <= 480, "{size} > 480, the default frame limit");
        }
    }
    let idx: Vec<u16> = adds
        .iter()
        .flat_map(|a| a.packs.iter().map(|e| e.pack_idx))
        .collect();
    assert_eq!(idx, (1..=30).collect::<Vec<u16>>());
}

/// A client granted `pack_list`, logged in and past its handshake.
fn list_client(h: &mut H, name: &str, max_datagram: Option<u16>) -> PlayerId {
    let p = h.login(name);
    handshake(
        h,
        p,
        Capabilities {
            pack_list: true,
            max_datagram,
            ..Capabilities::default()
        },
    );
    h.packets(p);
    p
}

#[test]
fn a_pack_a_rollback_took_off_the_list_is_never_announced_or_waited_for() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let anchor = h.login("anchor-pilot");
    h.go(anchor, None);
    let p = list_client(&mut h, "list-pilot", None);

    // the install changes the files and re-reads them, then fails and puts
    // global [Packs] back; the arena's file still requires the pack
    let global = dir.0.join("conf/global.conf");
    let before = std::fs::read_to_string(&global).expect("read");
    install_pack(&dir, "example.escort-hud", "1.0.0");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.go(p, Some("escort"));
    h.tick(10);
    assert_eq!(h.arena_name(p), None, "held while the install runs");
    std::fs::write(&global, format!("{before}\n")).expect("restore");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.tick(10);
    assert_ne!(
        h.arena_name(p).as_deref(),
        Some("escort"),
        "no longer held: refused"
    );
    assert!(h.arena_name(p).is_some(), "sent elsewhere");

    assert_eq!(
        extension::announce_catalogue(&mut h.zone),
        0,
        "the pack is off the list"
    );
    h.tick(2);
    assert_eq!(list_adds(&h.packets(p)).0.len(), 0);
}

#[test]
fn an_unavailable_required_pack_ends_the_hold() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let anchor = h.login("anchor-pilot");
    h.go(anchor, None);
    let p = list_client(&mut h, "list-pilot", None);
    let sha = install_pack(&dir, "example.escort-hud", "1.0.0");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.go(p, Some("escort"));
    assert_eq!(h.arena_name(p), None);
    h.frame(p, Frame::control(Message::PackWant { sha256: sha }));
    assert!(
        ext_frames(&h.packets(p))
            .iter()
            .any(|f| matches!(f.message, Message::PackUnavailable { sha256, .. } if sha256 == sha))
    );
    h.tick(10);
    assert_eq!(h.arena_name(p).as_deref(), Some("0"));
}

#[test]
fn with_pack_wait_off_the_hold_for_an_unannounced_pack_still_ends() {
    let files: Files = base_files()
        .into_iter()
        .map(|(path, d)| {
            if path == "conf/global.conf" {
                // The reload timer is off: an operator's reload announces a
                // newly listed pack (oss-server#173), and this test is about
                // a pack that is never announced.
                (
                    path.into(),
                    [
                        d,
                        b"[Extensions]\nPackWaitSeconds = 0\n[Config]\nCheckModifiedFilesInterval = 0\n",
                    ]
                    .concat(),
                )
            } else {
                (path.into(), d.to_vec())
            }
        })
        .collect();
    let dir = temp_zone_owned(&files);
    let mut h = H::new(&dir);
    let anchor = h.login("anchor-pilot");
    h.go(anchor, None);
    let p = list_client(&mut h, "list-pilot", None);
    install_pack(&dir, "example.escort-hud", "1.0.0");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.go(p, Some("escort"));
    h.tick(2000);
    assert_eq!(h.arena_name(p), None, "held for a while");
    // no announcement comes: after the default 30 s it is refused, not held for good
    h.tick(1100);
    assert!(h.arena_name(p).is_some(), "the hold ended");
    assert_ne!(h.arena_name(p).as_deref(), Some("escort"));
}

#[test]
fn a_player_who_left_before_the_announcement_is_skipped() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let gone = list_client(&mut h, "leaving-pilot", None);
    let stays = list_client(&mut h, "staying-pilot", None);
    install_pack(&dir, "example.escort-hud", "1.0.0");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    core_mod::kick(&mut h.zone, gone);
    h.tick(20);
    assert_eq!(
        extension::announce_catalogue(&mut h.zone),
        1,
        "only the one still here"
    );
    h.tick(2);
    assert_eq!(list_adds(&h.packets(stays)).0.len(), 1);
    assert_eq!(list_adds(&h.packets(gone)).0.len(), 0);
}

#[test]
fn a_larger_granted_frame_takes_fewer_larger_frames() {
    let dir = temp_zone(&base_files());
    let mut h = H::new(&dir);
    let p = list_client(&mut h, "big-frame-pilot", Some(1200));
    let mut listed = vec!["example.voice-menu 1.0.0".to_string()];
    for i in 0..30 {
        let id = format!("example.added-pack-{i:02}");
        let zip = pack_archive::build_archive(&id, "1.0.0", "", &[]);
        std::fs::write(dir.0.join(format!("packs/{id}-1.0.0.zip")), zip).expect("write");
        listed.push(format!("{id} 1.0.0"));
    }
    std::fs::write(
        dir.0.join("conf/global.conf"),
        format!(
            "[Chat]\nMessageReliable = 1\n[Packs]\nOptional = {}\n",
            listed.join(", ")
        ),
    )
    .expect("write");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    assert_eq!(extension::announce_catalogue(&mut h.zone), 1);
    h.tick(2);
    let sizes: Vec<usize> = frames_unwrapped(&h.packets(p))
        .into_iter()
        .filter(|(f, _)| matches!(f.message, Message::PackListAdd(_)))
        .map(|(_, n)| n)
        .collect();
    assert!(!sizes.is_empty());
    assert!(
        sizes.iter().all(|&n| n <= 1168),
        "{sizes:?} within the granted 1168"
    );
    assert!(
        sizes.iter().any(|&n| n > 480),
        "{sizes:?}: the larger limit is used"
    );
    assert!(sizes.len() < 5, "{sizes:?}: fewer frames than at 480 bytes");
}

/// The pack ids a pack_list handshake listed.
fn listed_ids(lists: &[(ext::PackList, usize)]) -> Vec<String> {
    let mut list = ext::PackListBuilder::new();
    for (l, _) in lists {
        list.add(l).expect("a valid list");
    }
    list.into_packs().into_iter().map(|p| p.pack.id).collect()
}

/// An owner arena's packs (zone-link 0.5.0, arena-only packs): never in the
/// list a session gets at login; a player entering the arena is sent them
/// in `PACK_LIST_ADD` before entering, a player in another arena never is,
/// and a pack added to the arena reaches the players in it.
#[test]
fn an_owner_arenas_packs_go_only_to_players_entering_or_in_it() {
    let skin = pack_archive::build_archive("example.owner-skin", "1.0.0", "", &[]);
    let more = pack_archive::build_archive("example.owner-more", "1.0.0", "", &[]);
    let records = br#"{"records": [{"name": "duel", "owner": "duel owner", "state": "active", "template": "default", "pitch": "Two ships.", "reason": null}], "log": []}"#;
    let mut files = base_files();
    files.extend([
        ("packs/example.owner-skin-1.0.0.zip", &skin[..]),
        ("packs/example.owner-more-1.0.0.zip", &more[..]),
        ("data/arenas.json", &records[..]),
        (
            "arenas/duel/arena.conf",
            b"[Packs]\nOptional = example.owner-skin 1.0.0\n",
        ),
    ]);
    let dir = temp_zone(&files);
    let mut h = H::with(&dir, &["arenaown"]);
    let list_offer = Capabilities {
        pack_list: true,
        ..Capabilities::default()
    };
    let outside = h.login("outside-pilot");
    let (_, lists) = handshake(&mut h, outside, list_offer.clone());
    assert_eq!(listed_ids(&lists), ["example.voice-menu"], "not at login");
    let inside = h.login("inside-pilot");
    let (_, lists) = handshake(&mut h, inside, list_offer);
    assert_eq!(listed_ids(&lists), ["example.voice-menu"], "not at login");

    h.go(outside, None);
    assert_eq!(list_adds(&h.packets(outside)).0.len(), 0);

    // entering the owner arena sends its pack, optional, at the next index
    h.go(inside, Some("duel"));
    assert_eq!(h.arena_name(inside).as_deref(), Some("duel"));
    let (adds, _) = list_adds(&h.packets(inside));
    let entries: Vec<_> = adds.iter().flat_map(|a| a.packs.iter()).collect();
    let [entry] = &entries[..] else {
        panic!("expected one entry, got {adds:?}");
    };
    assert_eq!(
        (
            entry.pack.id.as_str(),
            entry.pack.sha256,
            entry.required,
            entry.pack_idx
        ),
        ("example.owner-skin", sha256(&skin), false, 1)
    );
    h.frame(
        inside,
        Frame::control(Message::PackWant {
            sha256: sha256(&skin),
        }),
    );
    assert!(
        matches!(
            &ext_frames(&h.packets(inside))[..],
            [Frame {
                message: Message::PackBlob { .. },
                ..
            }]
        ),
        "the player in the arena may fetch it"
    );

    // the player elsewhere was told nothing and can't fetch it
    assert_eq!(list_adds(&h.packets(outside)).0.len(), 0);
    h.frame(
        outside,
        Frame::control(Message::PackWant {
            sha256: sha256(&skin),
        }),
    );
    assert!(
        matches!(
            &ext_frames(&h.packets(outside))[..],
            [Frame {
                message: Message::PackUnavailable { reason: 1, .. },
                ..
            }]
        ),
        "an owner pack is not offered outside its arena"
    );
    assert_eq!(
        extension::announce_catalogue(&mut h.zone),
        0,
        "the zone's own list never names it"
    );

    // a pack added to the arena reaches the player in it, and only them
    std::fs::write(
        dir.0.join("arenas/duel/arena.conf"),
        b"[Packs]\nOptional = example.owner-skin 1.0.0, example.owner-more 1.0.0\n",
    )
    .expect("arena.conf");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.tick(5);
    let (adds, _) = list_adds(&h.packets(inside));
    let ids: Vec<_> = adds
        .iter()
        .flat_map(|a| a.packs.iter().map(|e| (e.pack.id.clone(), e.pack_idx)))
        .collect();
    assert_eq!(ids, [("example.owner-more".to_owned(), 2)]);
    assert_eq!(list_adds(&h.packets(outside)).0.len(), 0);
}

/// An owner arena's pack that global `[Packs]` listed and no longer does is
/// arena-only again: a later login isn't offered it, entering the arena is.
#[test]
fn a_pack_global_packs_no_longer_lists_is_arena_only_again() {
    let skin = pack_archive::build_archive("example.owner-skin", "1.0.0", "", &[]);
    let records = br#"{"records": [{"name": "duel", "owner": "duel owner", "state": "active", "template": "default", "pitch": "Two ships.", "reason": null}], "log": []}"#;
    let mut files = base_files();
    files.retain(|(p, _)| *p != "conf/global.conf");
    files.extend([
        (
            "conf/global.conf",
            &b"[Chat]\nMessageReliable = 1\n[Packs]\nOptional = example.voice-menu 1.0.0, example.owner-skin 1.0.0\n"[..],
        ),
        ("packs/example.owner-skin-1.0.0.zip", &skin[..]),
        ("data/arenas.json", &records[..]),
        (
            "arenas/duel/arena.conf",
            b"[Packs]\nOptional = example.owner-skin 1.0.0\n",
        ),
    ]);
    let dir = temp_zone(&files);
    let mut h = H::with(&dir, &["arenaown"]);
    let list_offer = Capabilities {
        pack_list: true,
        ..Capabilities::default()
    };
    let early = h.login("early-pilot");
    let (_, lists) = handshake(&mut h, early, list_offer.clone());
    assert_eq!(
        listed_ids(&lists),
        ["example.voice-menu", "example.owner-skin"],
        "listed globally"
    );

    std::fs::write(
        dir.0.join("conf/global.conf"),
        b"[Chat]\nMessageReliable = 1\n[Packs]\nOptional = example.voice-menu 1.0.0\n",
    )
    .expect("global.conf");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.tick(5);
    let late = h.login("late-pilot");
    let (_, lists) = handshake(&mut h, late, list_offer);
    assert_eq!(listed_ids(&lists), ["example.voice-menu"], "not at login");
    assert_eq!(extension::announce_catalogue(&mut h.zone), 0);
    h.go(late, Some("duel"));
    assert_eq!(h.arena_name(late).as_deref(), Some("duel"));
    let (adds, _) = list_adds(&h.packets(late));
    let ids: Vec<_> = adds
        .iter()
        .flat_map(|a| a.packs.iter().map(|e| (e.pack.id.clone(), e.required)))
        .collect();
    assert_eq!(ids, [("example.owner-skin".to_owned(), false)]);
}

/// One pack per id (oss-server#265, zone-link 0.17.0): global `[Packs]`
/// offers `x 1.0.1` and an owner arena lists `x 1.0.0`. A session's list
/// can't lose the zone-wide one and clients run every pack on it, so the
/// arena's own copy is never offered: a player in that arena has one `x`.
#[test]
fn an_arena_copy_of_a_pack_id_the_zone_offers_is_not_offered() {
    let new = pack_archive::build_archive("example.x", "1.0.1", "", &[]);
    let old = pack_archive::build_archive("example.x", "1.0.0", "", &[]);
    let skin = pack_archive::build_archive("example.owner-skin", "1.0.0", "", &[]);
    let records = br#"{"records": [{"name": "duel", "owner": "duel owner", "state": "active", "template": "default", "pitch": "Two ships.", "reason": null}], "log": []}"#;
    let mut files = base_files();
    files.retain(|(p, _)| *p != "conf/global.conf");
    files.extend([
        (
            "conf/global.conf",
            &b"[Chat]\nMessageReliable = 1\n[Packs]\nOptional = example.voice-menu 1.0.0, example.x 1.0.1\n"[..],
        ),
        ("packs/example.x-1.0.1.zip", &new[..]),
        ("packs/example.x-1.0.0.zip", &old[..]),
        ("packs/example.owner-skin-1.0.0.zip", &skin[..]),
        ("data/arenas.json", &records[..]),
        (
            "arenas/duel/arena.conf",
            b"[Packs]\nOptional = example.x 1.0.0, example.owner-skin 1.0.0\n",
        ),
    ]);
    let dir = temp_zone(&files);
    let mut h = H::with(&dir, &["arenaown"]);
    let p = h.login("duel-pilot");
    let (_, lists) = handshake(
        &mut h,
        p,
        Capabilities {
            pack_list: true,
            ..Capabilities::default()
        },
    );
    assert_eq!(
        listed_ids(&lists),
        ["example.voice-menu", "example.x"],
        "the zone's x at login"
    );
    h.go(p, Some("duel"));
    assert_eq!(h.arena_name(p).as_deref(), Some("duel"));
    let (adds, _) = list_adds(&h.packets(p));
    let ids: Vec<_> = adds
        .iter()
        .flat_map(|a| a.packs.iter().map(|e| (e.pack.id.clone(), e.pack.sha256)))
        .collect();
    // the arena's other pack still comes; its x 1.0.0 doesn't
    assert_eq!(ids, [("example.owner-skin".to_owned(), sha256(&skin))]);
    h.frame(
        p,
        Frame::control(Message::PackWant {
            sha256: sha256(&old),
        }),
    );
    assert!(
        matches!(
            &ext_frames(&h.packets(p))[..],
            [Frame {
                message: Message::PackUnavailable { .. },
                ..
            }]
        ),
        "the arena's x 1.0.0 is not served to its players"
    );

    // once global [Packs] stops offering x, the arena's own copy is offered
    std::fs::write(
        dir.0.join("conf/global.conf"),
        b"[Chat]\nMessageReliable = 1\n[Packs]\nOptional = example.voice-menu 1.0.0\n",
    )
    .expect("global.conf");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.tick(5);
    let late = h.login("late-pilot");
    handshake(
        &mut h,
        late,
        Capabilities {
            pack_list: true,
            ..Capabilities::default()
        },
    );
    h.go(late, Some("duel"));
    let (adds, _) = list_adds(&h.packets(late));
    let ids: Vec<_> = adds
        .iter()
        .flat_map(|a| a.packs.iter().map(|e| (e.pack.id.clone(), e.pack.sha256)))
        .collect();
    assert!(
        ids.contains(&("example.x".to_owned(), sha256(&old))),
        "{ids:?}"
    );
}

// ---- personal_packs ----------------------------------------------------------

use oss_proto::ext::personal_scope::{ALL, HUD_STYLE};

/// A zone whose `global.conf` sets `Extensions:PersonalPacks` to `setting`,
/// or leaves it out.
fn personal_zone(setting: Option<&str>) -> TempDir {
    let mut global = String::from("[Packs]\nOptional = example.voice-menu 1.0.0\n");
    if let Some(v) = setting {
        global.push_str(&format!("[Extensions]\nPersonalPacks = {v}\n"));
    }
    let mut files: Files = base_files()
        .into_iter()
        .map(|(p, d)| (p.to_owned(), d.to_vec()))
        .collect();
    files[0].1 = global.into_bytes();
    temp_zone_owned(&files)
}

/// The `personal_packs` scope granted to a client offering `offer`.
fn personal_grant(setting: Option<&str>, offer: &[u8]) -> Vec<u8> {
    let dir = personal_zone(setting);
    let mut h = H::new(&dir);
    let p = h.login("own-packs");
    let (ack, _) = handshake(
        &mut h,
        p,
        Capabilities {
            personal_packs: offer.to_vec(),
            compress: vec![ext::compression::ZSTD],
            ..Capabilities::default()
        },
    );
    assert_eq!(
        ack.caps.compress,
        [ext::compression::ZSTD],
        "others unaffected"
    );
    ack.caps.personal_packs
}

#[test]
fn personal_packs_are_off_by_default_and_when_set_to_0() {
    for setting in [None, Some("0")] {
        assert!(personal_grant(setting, &[ALL]).is_empty(), "{setting:?}");
        assert!(
            personal_grant(setting, &[HUD_STYLE]).is_empty(),
            "{setting:?}"
        );
    }
}

#[test]
fn a_zone_allowing_personal_packs_grants_the_first_scope_offered() {
    for setting in ["all", "1", "ALL"] {
        assert_eq!(personal_grant(Some(setting), &[ALL]), [ALL], "{setting}");
        // the client's preference order decides
        assert_eq!(
            personal_grant(Some(setting), &[HUD_STYLE, ALL]),
            [HUD_STYLE],
            "{setting}"
        );
        assert_eq!(personal_grant(Some(setting), &[HUD_STYLE]), [HUD_STYLE]);
    }
    // not offered: nothing granted
    assert!(personal_grant(Some("all"), &[]).is_empty());
}

#[test]
fn a_hud_style_zone_never_grants_all() {
    assert!(personal_grant(Some("hud_style"), &[ALL]).is_empty());
    assert_eq!(
        personal_grant(Some("hud_style"), &[ALL, HUD_STYLE]),
        [HUD_STYLE]
    );
}

#[test]
fn any_other_setting_keeps_personal_packs_off() {
    for setting in ["yes", "on", "everything", "2"] {
        assert!(
            personal_grant(Some(setting), &[ALL]).is_empty(),
            "{setting}"
        );
    }
}

/// A `CAPS` offering `personal_packs` `[ALL, HUD_STYLE]`, with the two scope
/// bytes replaced by `scopes`.
fn caps_with_scopes(scopes: [u8; 2]) -> Vec<u8> {
    let mut d = caps_with(Capabilities {
        personal_packs: vec![ALL, HUD_STYLE],
        ..Capabilities::default()
    })
    .encode(Via::DATAGRAM)
    .expect("encode");
    let at = d
        .windows(4)
        .position(|w| w == [ext::cap::PERSONAL_PACKS, 2, ALL, HUD_STYLE])
        .expect("the personal_packs entry");
    d[at + 2..at + 4].copy_from_slice(&scopes);
    d
}

/// The one `CAPS_ACK` among the player's new packets.
fn only_ack(h: &mut H, p: PlayerId) -> ext::CapsAck {
    let got = ext_frames(&h.packets(p));
    match &got[..] {
        [
            Frame {
                message: Message::CapsAck(ack),
                ..
            },
        ] => ack.clone(),
        _ => panic!("expected CAPS_ACK, got {got:?}"),
    }
}

#[test]
fn an_offer_of_unknown_scopes_only_counts_as_not_offered() {
    let dir = personal_zone(Some("all"));
    let mut h = H::new(&dir);
    let p = h.login("unknown-scopes");
    h.packets(p);
    h.send(p, &caps_with_scopes([0x07, 0x09]));
    assert!(
        only_ack(&mut h, p).caps.personal_packs.is_empty(),
        "nothing granted"
    );
    // an unknown scope beside a known one is dropped, and the known one granted
    let p = h.login("mixed-scopes");
    h.packets(p);
    h.send(p, &caps_with_scopes([0x07, ALL]));
    assert_eq!(only_ack(&mut h, p).caps.personal_packs, [ALL]);
}

#[test]
fn a_malformed_personal_packs_list_is_dropped_with_its_caps() {
    let dir = personal_zone(Some("all"));
    let mut h = H::new(&dir);
    let p = h.login("bad-scopes");
    h.packets(p);
    // id 0, and a duplicate
    for scopes in [[0, ALL], [ALL, ALL]] {
        h.send(p, &caps_with_scopes(scopes));
        assert!(
            ext_frames(&h.packets(p)).is_empty(),
            "{scopes:?}: no CAPS_ACK"
        );
    }
    assert!(h.lo.take_disconnects().is_empty());
    // a well-formed CAPS afterwards still gets its grant
    h.send(p, &caps_with_scopes([ALL, HUD_STYLE]));
    assert_eq!(only_ack(&mut h, p).caps.personal_packs, [ALL]);
}

// ---- hud_layout and HUD_POLICY ------------------------------------------------

use oss_proto::ext::HudPolicy;

/// A zone whose `hud` arena sets `[HUD]` to `hud` (the default arena sets
/// nothing).
fn hud_zone(hud: &str) -> TempDir {
    let mut files: Files = base_files()
        .into_iter()
        .map(|(p, d)| (p.to_owned(), d.to_vec()))
        .collect();
    files.push(("arenas/hud/arena.conf".into(), hud.as_bytes().to_vec()));
    temp_zone_owned(&files)
}

/// The `HUD_POLICY` frames among `packets`, in order.
fn hud_policies(packets: &[Vec<u8>]) -> Vec<HudPolicy> {
    ext_frames(packets)
        .into_iter()
        .filter_map(|f| match f.message {
            Message::HudPolicy(p) => {
                assert_eq!(f.pack_idx, ext::CONTROL, "a control message");
                Some(p)
            }
            _ => None,
        })
        .collect()
}

fn policy(pack_slots: u16, personal_styles: bool) -> HudPolicy {
    HudPolicy {
        version: 0,
        pack_slots,
        personal_styles,
    }
}

const RADAR: u16 = 1 << 6;
const STAT_BOX: u16 = 1 << 7;
const CHAT: u16 = 1 << 8;

/// A client offering `hud_layout` is granted it, and each arena entry brings
/// that arena's `HUD_POLICY`: the default arena's with no `[HUD]` settings
/// (every slot, personal styles on), the `hud` arena's from its settings.
#[test]
fn hud_layout_is_granted_and_each_entry_brings_the_arenas_policy() {
    let dir = hud_zone("[HUD]\nPackSlots = Radar , chat, minimap\nPlayerStyles = off\n");
    let mut h = H::new(&dir);
    let p = h.login("hud-pilot");
    let (ack, _) = handshake(
        &mut h,
        p,
        Capabilities {
            hud_layout: true,
            ..Capabilities::default()
        },
    );
    assert!(ack.caps.hud_layout);
    h.go(p, None);
    assert_eq!(hud_policies(&h.packets(p)), [policy(0x03ff, true)]);
    h.go(p, Some("hud"));
    assert_eq!(h.arena_name(p).as_deref(), Some("hud"));
    assert_eq!(hud_policies(&h.packets(p)), [policy(RADAR | CHAT, false)]);
    h.tick(20);
    assert!(hud_policies(&h.packets(p)).is_empty(), "once per entry");
}

/// A reload of the arena's settings sends its players the new policy, and
/// nothing to a granted player in another arena whose settings didn't change.
#[test]
fn a_reload_sends_the_policy_again() {
    let dir = hud_zone("[HUD]\nPackSlots = chat\n");
    let mut h = H::new(&dir);
    let grant = Capabilities {
        hud_layout: true,
        ..Capabilities::default()
    };
    let p = h.login("hud-pilot");
    handshake(&mut h, p, grant.clone());
    h.go(p, Some("hud"));
    assert_eq!(hud_policies(&h.packets(p)), [policy(CHAT, true)]);
    let q = h.login("public-pilot");
    handshake(&mut h, q, grant);
    h.go(q, None);
    assert_eq!(hud_policies(&h.packets(q)), [policy(0x03ff, true)]);

    std::fs::write(
        dir.0.join("arenas/hud/arena.conf"),
        "[HUD]\nPackSlots = stat_box, radar\nPlayerStyles = no\n",
    )
    .expect("write arena.conf");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.tick(5);
    assert_eq!(
        hud_policies(&h.packets(p)),
        [policy(STAT_BOX | RADAR, false)]
    );
    assert!(hud_policies(&h.packets(q)).is_empty(), "another arena");

    std::fs::write(
        dir.0.join("arenas/hud/arena.conf"),
        "[HUD]\nPackSlots = none\n",
    )
    .expect("write arena.conf");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.tick(5);
    assert_eq!(hud_policies(&h.packets(p)), [policy(0, true)]);
    assert!(hud_policies(&h.packets(q)).is_empty(), "another arena");
}

/// Without `hud_layout`, no `HUD_POLICY` is ever sent: not to a client that
/// did the handshake without offering it, nor to a classic client, on entry
/// or on a reload.
#[test]
fn no_policy_without_the_capability() {
    let dir = hud_zone("[HUD]\nPackSlots = none\nPlayerStyles = off\n");
    let mut h = H::new(&dir);
    let p = h.login("caps-pilot");
    let (ack, _) = handshake(
        &mut h,
        p,
        Capabilities {
            compress: vec![ext::compression::ZSTD],
            ..Capabilities::default()
        },
    );
    assert!(!ack.caps.hud_layout);
    let c = h.login("classic-pilot");
    for who in [p, c] {
        h.go(who, None);
        h.go(who, Some("hud"));
        assert_eq!(h.arena_name(who).as_deref(), Some("hud"));
    }
    std::fs::write(
        dir.0.join("arenas/hud/arena.conf"),
        "[HUD]\nPackSlots = chat\n",
    )
    .expect("write arena.conf");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.tick(5);
    assert!(hud_policies(&h.packets(p)).is_empty());
    assert!(
        ext_frames(&h.packets(c)).is_empty(),
        "a classic client sees no extension frame"
    );
}

/// A player already in an arena when its `CAPS` with `hud_layout` arrives
/// gets that arena's policy at once, after the `CAPS_ACK` and its pack list,
/// and no second one on a later tick.
#[test]
fn caps_from_a_player_already_in_an_arena_brings_its_policy() {
    let dir = hud_zone("[HUD]\nPackSlots = radar\nPlayerStyles = off\n");
    let mut h = H::new(&dir);
    let p = h.login("late-caps-pilot");
    h.go(p, Some("hud"));
    assert_eq!(h.arena_name(p).as_deref(), Some("hud"));
    assert!(ext_frames(&h.packets(p)).is_empty(), "classic so far");

    h.frame(
        p,
        caps_with(Capabilities {
            hud_layout: true,
            pack_list: true,
            ..Capabilities::default()
        }),
    );
    let frames = ext_frames(&h.packets(p));
    let kinds: Vec<u8> = frames.iter().map(|f| f.message.msg()).collect();
    let Some(Message::CapsAck(ack)) = frames.first().map(|f| &f.message) else {
        panic!("the first frame is not CAPS_ACK: {kinds:?}");
    };
    assert!(ack.caps.hud_layout);
    assert_eq!(
        kinds.last(),
        Some(&ext::msg::HUD_POLICY),
        "the policy comes after the pack list: {kinds:?}"
    );
    let policies: Vec<HudPolicy> = frames
        .iter()
        .filter_map(|f| match f.message {
            Message::HudPolicy(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(policies, [policy(RADAR, false)]);
    h.tick(20);
    assert!(hud_policies(&h.packets(p)).is_empty(), "sent once");
}
