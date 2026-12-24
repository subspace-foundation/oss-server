//! Signed pack entries (extension-packet 0.17.0, "Signed pack entries";
//! pack-format 0.15.0, "Where a signature travels"): a zone that holds a
//! verified `<pack_id>-<version>.pack.sig` beside a pack archive sends the
//! file's key and signature with the pack's entry, to clients granted
//! `pack_signatures` only, in `CAPS_ACK`, `PACK_LIST` and `PACK_LIST_ADD`.
//! A client that doesn't offer the capability gets the same frames as from
//! a zone with no signatures at all.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, Once};
use std::thread::ThreadId;

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::{self, AckPack, Capabilities, Caps, Frame, Message, PackSignature, Via};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::extension;
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use ring::signature::{Ed25519KeyPair, KeyPair};
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;

// ---- zone files -------------------------------------------------------------

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// Zone files: path and contents.
type Files = Vec<(String, Vec<u8>)>;

fn temp_zone(files: &Files) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-psig-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

fn key(seed: u8) -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).expect("seed")
}

/// A pack signature file over `archive`, made with `key`.
fn sign(key: &Ed25519KeyPair, archive: &[u8]) -> String {
    let message = format!(
        "pack/1 sign\n{}\n",
        pack_archive::hex(&pack_archive::sha256(archive))
    );
    format!(
        "pack-signature 1\nkey {}\nsig {}\n",
        pack_archive::hex(key.public_key().as_ref()),
        pack_archive::hex(key.sign(message.as_bytes()).as_ref())
    )
}

/// The key and signature a signature file carries.
fn wire_sig(text: &str) -> PackSignature {
    let s = pack_archive::parse_pack_signature(text).expect("a pack signature");
    PackSignature {
        key: s.key,
        sig: s.sig,
    }
}

/// How a test pack is signed.
#[derive(Clone, Copy, PartialEq)]
enum Sig {
    /// No `.pack.sig`.
    None,
    /// A valid signature over the archive.
    Good,
    /// A signature over another archive: it doesn't verify.
    Other,
}

/// One test pack: id, archive, and its signature file, if any.
struct Pack {
    id: String,
    zip: Vec<u8>,
    sig: Option<String>,
}

fn pack(id: &str, sig: Sig) -> Pack {
    let zip = pack_archive::build_archive(id, "1.0.0", "", &[]);
    let sig = match sig {
        Sig::None => None,
        Sig::Good => Some(sign(&key(7), &zip)),
        Sig::Other => Some(sign(
            &key(7),
            &pack_archive::build_archive("example.someone-else", "1.0.0", "", &[]),
        )),
    };
    Pack {
        id: id.into(),
        zip,
        sig,
    }
}

/// A zone offering `packs`, all optional, in order. With `sigs` false the
/// `.pack.sig` files are left out, as for a zone that holds none.
fn zone_files(packs: &[Pack], sigs: bool) -> Files {
    let mut files: Files = vec![
        (
            "conf/global.conf".into(),
            format!(
                "[Packs]\nOptional = {}\n",
                packs
                    .iter()
                    .map(|p| format!("{} 1.0.0", p.id))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
            .into_bytes(),
        ),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_go = 1\n".to_vec(),
        ),
        ("conf/staff.conf".into(), Vec::new()),
        (
            "arenas/(default)/arena.conf".into(),
            b"[Misc]\nA = 1\n".to_vec(),
        ),
    ];
    for p in packs {
        files.push((format!("packs/{}-1.0.0.zip", p.id), p.zip.clone()));
        if sigs && let Some(s) = &p.sig {
            files.push((
                format!("packs/{}-1.0.0.pack.sig", p.id),
                s.clone().into_bytes(),
            ));
        }
    }
    files
}

// ---- the zone -----------------------------------------------------------------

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
        modules.push("extension");
        modules.extend(more);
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

    /// Asks for an arena by name.
    fn go(&mut self, p: PlayerId, arena: &str) {
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -3,
            arena: FixedStr::new(arena.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(10);
    }

    /// The extension packets the player was sent since the last call, as
    /// sent.
    fn ext_packets(&mut self, p: PlayerId) -> Vec<Vec<u8>> {
        self.lo
            .take(p)
            .into_iter()
            .map(|(d, _)| d)
            .filter(|d| d.first() == Some(&ext::TYPE))
            .collect()
    }

    /// Sends `CAPS` offering `caps` and gives the extension packets that
    /// answered it.
    fn caps(&mut self, p: PlayerId, caps: Capabilities) -> Vec<Vec<u8>> {
        self.ext_packets(p);
        let f = Frame::control(Message::Caps(Caps {
            ext_protocol: 1,
            api_version: 1,
            caps,
            packs: vec![],
        }));
        let bytes = f.encode(Via::DATAGRAM).expect("encode");
        self.zone.handle_packet(p, &bytes);
        self.tick(2);
        self.ext_packets(p)
    }
}

fn decode(d: &[u8]) -> Frame {
    Frame::decode(d, Via::Sized).expect("server sends valid frames")
}

/// The CAPS_ACK, and the whole list from the `PACK_LIST` frames after it
/// with each frame's size.
fn answer(packets: &[Vec<u8>]) -> (ext::CapsAck, Vec<AckPack>, Vec<usize>) {
    let mut it = packets.iter();
    let Message::CapsAck(ack) = decode(it.next().expect("a CAPS_ACK")).message else {
        panic!("the first frame is not CAPS_ACK");
    };
    let mut list = ext::PackListBuilder::new();
    let mut sizes = Vec::new();
    let mut any = false;
    for d in it {
        match decode(d).message {
            Message::PackList(l) => {
                list.add(&l).expect("a valid list");
                sizes.push(d.len());
                any = true;
            }
            other => panic!("expected only PACK_LIST after CAPS_ACK, got {other:?}"),
        }
    }
    let packs = if any {
        assert!(list.is_complete());
        list.into_packs()
    } else {
        Vec::new()
    };
    (ack, packs, sizes)
}

/// Each entry's id and signature.
fn sigs(packs: &[AckPack]) -> Vec<(&str, Option<PackSignature>)> {
    packs
        .iter()
        .map(|a| (a.pack.id.as_str(), a.signature.clone()))
        .collect()
}

fn three() -> Vec<Pack> {
    vec![
        pack("example.signed-hud", Sig::Good),
        pack("example.plain-sounds", Sig::None),
        pack("example.wrong-sig", Sig::Other),
    ]
}

// ---- log capture --------------------------------------------------------------

#[derive(Clone, Debug)]
struct Line {
    level: tracing::Level,
    target: String,
    message: String,
    fields: Vec<(String, String)>,
}

#[derive(Default)]
struct Rec {
    message: String,
    fields: Vec<(String, String)>,
}

impl Visit for Rec {
    fn record_debug(&mut self, f: &Field, v: &dyn std::fmt::Debug) {
        if f.name() == "message" {
            self.message = format!("{v:?}");
        } else {
            self.fields.push((f.name().to_owned(), format!("{v:?}")));
        }
    }
}

/// Every event, with the thread that logged it.
static SINK: Mutex<Vec<(ThreadId, Line)>> = Mutex::new(Vec::new());

struct Capture;

impl<S: tracing::Subscriber> Layer<S> for Capture {
    fn on_event(&self, ev: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut r = Rec::default();
        ev.record(&mut r);
        if let Ok(mut sink) = SINK.lock() {
            sink.push((
                std::thread::current().id(),
                Line {
                    level: *ev.metadata().level(),
                    target: ev.metadata().target().to_owned(),
                    message: r.message,
                    fields: r.fields,
                },
            ));
        }
    }
}

/// Runs `f` and gives the events this thread logged meanwhile.
///
/// One global subscriber, set once: a scoped one (`with_default`) can miss
/// events when tests without one run beside it and a callsite's interest is
/// cached while no subscriber wants it.
fn with_logs<T>(f: impl FnOnce() -> T) -> (T, Vec<Line>) {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = tracing_subscriber::registry().with(Capture).try_init();
    });
    let me = std::thread::current().id();
    let start = SINK.lock().map_or(0, |g| g.len());
    let out = f();
    let lines = SINK
        .lock()
        .map(|g| {
            g[start..]
                .iter()
                .filter(|(t, _)| *t == me)
                .map(|(_, l)| l.clone())
                .collect()
        })
        .unwrap_or_default();
    (out, lines)
}

// ---- tests --------------------------------------------------------------------

#[test]
fn a_granted_client_gets_signed_entries_in_caps_ack() {
    let packs = three();
    let dir = temp_zone(&zone_files(&packs, true));
    let (mut h, log) = with_logs(|| H::new(&dir));

    // the signature that doesn't verify is logged when the pack loads
    let wrong = log
        .iter()
        .filter(|l| l.target == "extension" && l.message.contains("pack signature not sent"))
        .collect::<Vec<_>>();
    assert_eq!(wrong.len(), 1, "{log:?}");
    assert!(
        wrong[0]
            .fields
            .iter()
            .any(|(k, v)| k == "file" && v.contains("example.wrong-sig-1.0.0.pack.sig")),
        "{wrong:?}"
    );
    assert!(
        wrong[0]
            .message
            .contains("The signature does not match the pack."),
        "{wrong:?}"
    );

    let p = h.login("signed-tester");
    let (ack, list, _) = answer(&h.caps(
        p,
        Capabilities {
            pack_signatures: true,
            ..Capabilities::default()
        },
    ));
    assert!(ack.caps.pack_signatures, "granted when offered");
    assert_eq!(
        sigs(&ack.packs),
        vec![
            (
                "example.signed-hud",
                Some(wire_sig(packs[0].sig.as_deref().expect("sig")))
            ),
            ("example.plain-sounds", None),
            ("example.wrong-sig", None),
        ]
    );
    assert!(list.is_empty());
    // the signed pack downloads as any pack does
    let sha = ack.packs[0].pack.sha256;
    let f = Frame::control(Message::PackWant { sha256: sha });
    h.zone
        .handle_packet(p, &f.encode(Via::DATAGRAM).expect("encode"));
    h.tick(2);
    let got = h.ext_packets(p);
    assert!(
        matches!(&got[..], [d] if matches!(decode(d).message, Message::PackBlob { sha256, .. } if sha256 == sha)),
        "{got:?}"
    );
}

#[test]
fn a_granted_pack_list_client_gets_signed_entries_in_pack_list() {
    let packs = three();
    let dir = temp_zone(&zone_files(&packs, true));
    let mut h = H::new(&dir);
    let p = h.login("list-signed-tester");
    let (ack, list, _) = answer(&h.caps(
        p,
        Capabilities {
            pack_signatures: true,
            pack_list: true,
            ..Capabilities::default()
        },
    ));
    assert!(ack.caps.pack_signatures && ack.caps.pack_list);
    assert!(ack.packs.is_empty());
    assert_eq!(
        sigs(&list),
        vec![
            (
                "example.signed-hud",
                Some(wire_sig(packs[0].sig.as_deref().expect("sig")))
            ),
            ("example.plain-sounds", None),
            ("example.wrong-sig", None),
        ]
    );
}

/// A client that doesn't offer `pack_signatures` gets, byte for byte, what
/// a zone holding no signatures sends: with and without `pack_list`.
#[test]
fn a_client_without_the_capability_gets_todays_frames() {
    let packs = three();
    let signed = temp_zone(&zone_files(&packs, true));
    let plain = temp_zone(&zone_files(&packs, false));
    for offer in [
        Capabilities::default(),
        Capabilities {
            pack_list: true,
            ..Capabilities::default()
        },
        Capabilities {
            pack_list: true,
            max_datagram: Some(1200),
            ..Capabilities::default()
        },
    ] {
        let mut got = Vec::new();
        for dir in [&signed, &plain] {
            let mut h = H::new(dir);
            let p = h.login("old-tester");
            got.push(h.caps(p, offer.clone()));
        }
        assert!(!got[0].is_empty());
        assert_eq!(got[0], got[1], "{offer:?}");
        let (ack, list, _) = answer(&got[0]);
        assert!(!ack.caps.pack_signatures);
        assert!(
            ack.packs
                .iter()
                .chain(list.iter())
                .all(|a| a.signature.is_none())
        );
    }
}

/// `PACK_LIST` frames hold fewer entries when they are signed, and each
/// stays within the frame limit (spec, "Signed pack entries").
#[test]
fn a_long_signed_list_is_split_within_the_frame_limit() {
    let packs: Vec<Pack> = (0..24)
        .map(|i| pack(&format!("example.signed-pack-{i:02}"), Sig::Good))
        .collect();
    let dir = temp_zone(&zone_files(&packs, true));
    let mut h = H::new(&dir);
    for (name, max_datagram, max_frame) in
        [("big-dgram", Some(1200), 1168), ("small-dgram", None, 480)]
    {
        let mut frames = Vec::new();
        for signed in [true, false] {
            let p = h.login(&format!("{name}-{signed}"));
            let (_, list, sizes) = answer(&h.caps(
                p,
                Capabilities {
                    pack_signatures: signed,
                    pack_list: true,
                    max_datagram,
                    ..Capabilities::default()
                },
            ));
            assert_eq!(list.len(), 24);
            for (i, (a, pk)) in list.iter().zip(&packs).enumerate() {
                assert_eq!(a.pack.id, pk.id);
                assert_eq!(usize::from(a.pack_idx), i);
                let want = signed.then(|| wire_sig(pk.sig.as_deref().expect("sig")));
                assert_eq!(a.signature, want, "{name} {i}");
            }
            for n in &sizes {
                assert!(*n <= max_frame, "{name}: {n} > {max_frame}");
            }
            frames.push(sizes.len());
        }
        assert!(
            frames[0] > frames[1],
            "{name}: signed entries take more frames ({} vs {})",
            frames[0],
            frames[1]
        );
    }
}

/// A `CAPS_ACK` whose packs don't all fit drops signatures before packs:
/// it lists as many packs as for a client without the capability, and the
/// signatures it keeps are on the first entries. Four packs fit the 480-byte
/// frame unsigned but not all signed; 24 don't fit even unsigned.
#[test]
fn a_full_caps_ack_drops_signatures_before_packs() {
    for count in [4, 24] {
        let packs: Vec<Pack> = (0..count)
            .map(|i| pack(&format!("example.signed-pack-{i:02}"), Sig::Good))
            .collect();
        let dir = temp_zone(&zone_files(&packs, true));
        let mut h = H::new(&dir);
        let q = h.login("unsigned-ack");
        let (plain, _, _) = answer(&h.caps(q, Capabilities::default()));
        let n = plain.packs.len();

        let p = h.login("signed-ack");
        let (sent, log) = with_logs(|| {
            h.caps(
                p,
                Capabilities {
                    pack_signatures: true,
                    ..Capabilities::default()
                },
            )
        });
        let (ack, _, _) = answer(&sent);
        assert!(ack.caps.pack_signatures);
        // one line for the CAPS_ACK, at debug, however many it left out
        let left_out: Vec<&Line> = log
            .iter()
            .filter(|l| l.target == "extension" && l.message.contains("signature"))
            .collect();
        assert_eq!(left_out.len(), 1, "{count}: {log:?}");
        assert_eq!(left_out[0].level, tracing::Level::DEBUG, "{count}");
        // every signature it took off, including those of packs cut after
        let dropped = count - ack.packs.iter().filter(|a| a.signature.is_some()).count();
        assert!(
            left_out[0]
                .fields
                .iter()
                .any(|(k, v)| k == "signatures" && *v == dropped.to_string()),
            "{count}: {left_out:?}"
        );
        assert_eq!(
            ack.packs.len(),
            n,
            "{count}: no pack dropped for a signature"
        );
        let kept = ack.packs.iter().filter(|a| a.signature.is_some()).count();
        assert!(kept < n, "{count}: {kept} of {n} signed");
        assert!(
            ack.packs[..kept].iter().all(|a| a.signature.is_some()),
            "{count}: the signatures kept are on the first entries"
        );
        for (a, pk) in ack.packs.iter().zip(&packs).take(kept) {
            assert_eq!(a.signature, Some(wire_sig(pk.sig.as_deref().expect("sig"))));
        }
        if count == 4 {
            assert_eq!(n, 4, "four packs fit unsigned");
            assert!(kept >= 1, "some signatures fit");
        } else {
            assert!(n < 24, "a cut list, {n} packs");
        }
    }
}

/// A pack added during the session goes out in `PACK_LIST_ADD`, signed for
/// a client granted `pack_signatures` and plain for one that wasn't.
#[test]
fn an_added_pack_is_signed_in_pack_list_add() {
    let packs = vec![pack("example.plain-sounds", Sig::None)];
    let dir = temp_zone(&zone_files(&packs, true));
    let mut h = H::new(&dir);
    let p = h.login("add-signed");
    h.caps(
        p,
        Capabilities {
            pack_signatures: true,
            pack_list: true,
            ..Capabilities::default()
        },
    );
    let q = h.login("add-plain");
    h.caps(
        q,
        Capabilities {
            pack_list: true,
            ..Capabilities::default()
        },
    );

    // the install: archive and signature in the pack folder, the pack on
    // global [Packs], the config re-read, then the announcement
    let new = pack("example.signed-hud", Sig::Good);
    std::fs::write(dir.0.join("packs/example.signed-hud-1.0.0.zip"), &new.zip).expect("zip");
    let sig = new.sig.clone().expect("sig");
    std::fs::write(dir.0.join("packs/example.signed-hud-1.0.0.pack.sig"), &sig).expect("sig");
    std::fs::write(
        dir.0.join("conf/global.conf"),
        "[Packs]\nOptional = example.plain-sounds 1.0.0, example.signed-hud 1.0.0\n",
    )
    .expect("global.conf");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.tick(5);
    assert_eq!(extension::announce_catalogue(&mut h.zone), 2);
    h.tick(2);
    for (who, want) in [(p, Some(wire_sig(&sig))), (q, None)] {
        let adds: Vec<AckPack> = h
            .ext_packets(who)
            .iter()
            .filter_map(|d| match decode(d).message {
                Message::PackListAdd(a) => Some(a.packs),
                _ => None,
            })
            .flatten()
            .collect();
        let [entry] = &adds[..] else {
            panic!("expected one added entry, got {adds:?}");
        };
        assert_eq!(
            (entry.pack.id.as_str(), entry.pack_idx),
            ("example.signed-hud", 1)
        );
        assert_eq!(entry.signature, want);
    }
}

/// An owner arena's pack (arena-only, zone-link 0.5.0) is signed like any
/// other: a granted client entering the arena gets its entry signed in
/// `PACK_LIST_ADD`, and one that wasn't granted gets it plain.
#[test]
fn an_arena_only_pack_is_signed_in_pack_list_add() {
    let zone_pack = pack("example.plain-sounds", Sig::None);
    let owner = pack("example.owner-skin", Sig::Good);
    let sig = owner.sig.clone().expect("sig");
    let mut files = zone_files(&[zone_pack], true);
    files.extend([
        ("packs/example.owner-skin-1.0.0.zip".into(), owner.zip.clone()),
        (
            "packs/example.owner-skin-1.0.0.pack.sig".into(),
            sig.clone().into_bytes(),
        ),
        (
            "data/arenas.json".into(),
            br#"{"records": [{"name": "duel", "owner": "duel owner", "state": "active", "template": "default", "pitch": "Two ships.", "reason": null}], "log": []}"#.to_vec(),
        ),
        (
            "arenas/duel/arena.conf".into(),
            b"[Packs]\nOptional = example.owner-skin 1.0.0\n".to_vec(),
        ),
    ]);
    let dir = temp_zone(&files);
    let mut h = H::with(&dir, &["arenaown"]);
    for (name, signed, want) in [
        ("owner-signed", true, Some(wire_sig(&sig))),
        ("owner-plain", false, None),
    ] {
        let p = h.login(name);
        let (_, list, _) = answer(&h.caps(
            p,
            Capabilities {
                pack_signatures: signed,
                pack_list: true,
                ..Capabilities::default()
            },
        ));
        assert_eq!(sigs(&list), vec![("example.plain-sounds", None)], "{name}");
        h.go(p, "duel");
        let adds: Vec<AckPack> = h
            .ext_packets(p)
            .iter()
            .filter_map(|d| match decode(d).message {
                Message::PackListAdd(a) => Some(a.packs),
                _ => None,
            })
            .flatten()
            .collect();
        let [entry] = &adds[..] else {
            panic!("{name}: expected one added entry, got {adds:?}");
        };
        assert_eq!(
            (entry.pack.id.as_str(), entry.pack_idx, entry.required),
            ("example.owner-skin", 1, false),
            "{name}"
        );
        assert_eq!(entry.signature, want, "{name}");
    }
}
