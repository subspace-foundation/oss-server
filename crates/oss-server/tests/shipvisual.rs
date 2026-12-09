//! The `shipvisual` module (spec page `ship-visual` 0.1.0) with the
//! `extension` module: the spec's `fanout` vectors, and over the loopback who
//! is sent which `SHIP_VISUAL` when a player changes ship, enters the arena,
//! or the arena's config changes. Every name, pack and archive here is
//! invented for the test.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, ShipVisual, Via};
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaman::{ArenaAction, ArenaActionKind};
use oss_server::modules::core as core_mod;
use oss_server::modules::game::set_ship_and_freq;
use oss_server::modules::pack_archive;
use oss_server::modules::shipvisual::{Malformed, Recipient, Subject, Visual, fanout};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId, Ship};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

// ---- the spec's fanout vectors ------------------------------------------------

const FANOUT: &str = include_str!("vectors/extensions/ship-visual/fanout.json");

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn u(v: &serde_json::Value) -> u64 {
    v.as_u64().expect("a number")
}

#[test]
fn fanout_vectors() {
    let doc: serde_json::Value = serde_json::from_str(FANOUT).expect("json");
    let cases = doc["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 8, "the vendored fanout.json has 8 cases");
    for case in cases {
        let id = case["id"].as_str().expect("id");
        assert_eq!(case["op"], "fanout", "{id}");
        let s = &case["input"]["subject"];
        let subject = Subject {
            pid: u(&s["pid"]) as u16,
            ship: u(&s["ship"]) as u8,
            visual: Visual {
                radius_px: u(&s["radius_px"]) as u16,
                sheet: s["sprite"].as_object().map(|sp| {
                    (
                        sp["pack"].as_str().expect("pack").to_owned(),
                        u(&sp["sprite_id"]) as u16,
                    )
                }),
            },
        };
        let players: Vec<Recipient> = case["input"]["players"]
            .as_array()
            .expect("players")
            .iter()
            .map(|p| Recipient {
                pid: u(&p["pid"]) as u16,
                granted: p["granted"].as_bool().expect("granted"),
                packs: p["packs"]
                    .as_object()
                    .expect("packs")
                    .iter()
                    .map(|(k, v)| (k.clone(), u(v) as u16))
                    .collect::<BTreeMap<_, _>>(),
            })
            .collect();
        let got = fanout(&subject, &players);
        if let Some(err) = case["expect"].get("error") {
            assert_eq!(err, "malformed", "{id}");
            assert_eq!(got, Err(Malformed), "{id}");
            continue;
        }
        let got: Vec<(u64, String)> = got
            .unwrap_or_else(|_| panic!("{id}: refused"))
            .into_iter()
            .map(|(to, v)| {
                let bytes = Frame::control(Message::ShipVisual(v))
                    .encode(Via::DATAGRAM)
                    .expect("encode");
                (u64::from(to), hex(&bytes))
            })
            .collect();
        let want: Vec<(u64, String)> = case["expect"]["ok"]["frames"]
            .as_array()
            .expect("frames")
            .iter()
            .map(|f| {
                (
                    u(&f["to"]),
                    f["frame_hex"].as_str().expect("hex").to_owned(),
                )
            })
            .collect();
        assert_eq!(got, want, "{id}");
    }
}

// ---- over the loopback ----------------------------------------------------------

/// An invented pack archive, one the zone's pack checks take.
static ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive("example.big-hull", "1.0.0", "", &[]));
const PACK: &str = "example.big-hull";
const JAVELIN: u8 = 1;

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
    let dir =
        std::env::temp_dir().join(format!("oss-shipvisual-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: [(&str, &[u8]); 6] = [
        (
            "conf/global.conf",
            b"[Chat]\nMessageReliable = 1\n[Packs]\nOptional = example.other 1.0.0, example.big-hull 1.0.0\n",
        ),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", b"[default]\ncmd_go = 1\n"),
        ("conf/staff.conf", b""),
        (
            "arenas/(default)/arena.conf",
            b"[ShipVisual]\nJavelinRadius = 28\nJavelinSheet = example.big-hull:3\n[Javelin]\nRadius = 28\n",
        ),
        ("packs/example.big-hull-1.0.0.zip", &ARCHIVE[..]),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    std::fs::write(
        owned.0.join("packs/example.other-1.0.0.zip"),
        pack_archive::build_archive("example.other", "1.0.0", "", &[]),
    )
    .expect("write");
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
    /// Sends CAPS without offering `ship_visual`.
    NoOffer,
    /// Offers `ship_visual` but doesn't hold the pack.
    Granted,
    /// Offers `ship_visual` and holds the pack.
    Packed,
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    _dir: TempDir,
}

impl H {
    fn new(shipvisual: bool) -> Self {
        let dir = temp_zone();
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.push("extension");
        if shipvisual {
            modules.push("shipvisual");
        }
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            _dir: dir,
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

    fn frame(&mut self, p: PlayerId, f: Frame) {
        let bytes = f.encode(Via::DATAGRAM).expect("encode");
        self.zone.handle_packet(p, &bytes);
        self.tick(2);
    }

    /// Logs in, does the handshake `client` does and enters the public arena
    /// in `ship` (8 for spectator). Returns the player and whether its
    /// `CAPS_ACK` granted `ship_visual`; what it was sent is left for
    /// [`H::visuals`].
    fn client(&mut self, name: &str, client: Client, ship: u8) -> (PlayerId, bool) {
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
        let mut granted = false;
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
            self.frame(
                p,
                Frame::control(Message::Caps(Caps {
                    ext_protocol: 1,
                    api_version: 1,
                    caps: Capabilities {
                        ship_visual: client != Client::NoOffer,
                        ..Capabilities::default()
                    },
                    packs,
                })),
            );
            granted = self
                .frames(p)
                .iter()
                .any(|f| matches!(&f.message, Message::CapsAck(a) if a.caps.ship_visual));
        }
        let mut buf = Vec::new();
        GoArena {
            ship,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            arena: FixedStr::new(b""),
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
        (p, granted)
    }

    fn frames(&mut self, p: PlayerId) -> Vec<Frame> {
        self.lo
            .take(p)
            .into_iter()
            .map(|(d, _)| d)
            .filter(|d| d.first() == Some(&ext::TYPE))
            .map(|d| Frame::decode(&d, Via::DATAGRAM).expect("server sends valid frames"))
            .collect()
    }

    /// The `SHIP_VISUAL`s the player was sent since the last call.
    fn visuals(&mut self, p: PlayerId) -> Vec<ShipVisual> {
        self.frames(p)
            .into_iter()
            .filter_map(|f| match f.message {
                Message::ShipVisual(v) => Some(v),
                _ => None,
            })
            .collect()
    }

    fn set_ship(&mut self, p: PlayerId, ship: u8) {
        set_ship_and_freq(&mut self.zone, p, Ship(ship), 0);
        self.tick(2);
    }

    /// Changes the public arena's `[ShipVisual]` and tells the arena, as a
    /// `?seta` would.
    fn set_arena(&mut self, p: PlayerId, key: &str, value: &str) {
        let arena = self
            .zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("arena");
        let a = self.zone.arenas.get_mut(arena).expect("arena");
        let mut cfg = (*a.cfg).clone();
        cfg.set("ShipVisual", key, value);
        a.cfg = Arc::new(cfg);
        self.zone.fire(&ArenaAction {
            arena,
            action: ArenaActionKind::ConfChanged,
        });
        self.tick(2);
    }
}

fn visual(pid: PlayerId, radius_px: u16, sprite: Option<(u16, u16)>) -> ShipVisual {
    ShipVisual {
        pid: pid.0,
        radius_px,
        ship_kind: JAVELIN,
        sprite: sprite.map(|(sprite_id, sheet_pack_idx)| ext::ShipSprite {
            sprite_id,
            sheet_pack_idx,
        }),
    }
}

#[test]
fn a_ship_change_reaches_every_granted_client_with_its_own_pack_idx() {
    let mut h = H::new(true);
    let (packed, g) = h.client("Packed", Client::Packed, 8);
    assert!(g, "ship_visual granted when offered");
    let (granted, _) = h.client("Granted", Client::Granted, 8);
    let (no_offer, g) = h.client("NoOffer", Client::NoOffer, 8);
    assert!(!g, "not granted without the offer");
    let (classic, _) = h.client("Classic", Client::Classic, 8);
    for p in [packed, granted, no_offer, classic] {
        assert!(h.visuals(p).is_empty(), "spectators have no visual");
    }

    h.set_ship(packed, JAVELIN);
    // The pack is second in the catalog, so its pack_idx is 1.
    assert_eq!(h.visuals(packed), [visual(packed, 28, Some((3, 1)))]);
    assert_eq!(h.visuals(granted), [visual(packed, 28, None)]);
    assert!(h.visuals(no_offer).is_empty());
    assert!(h.visuals(classic).is_empty());

    // A stock ship: the clients cleared the visual themselves.
    h.set_ship(packed, 0);
    for p in [packed, granted, no_offer, classic] {
        assert!(h.visuals(p).is_empty());
    }
    h.set_ship(packed, JAVELIN);
    assert_eq!(h.visuals(granted), [visual(packed, 28, None)]);
    h.set_ship(packed, 8);
    assert!(h.visuals(granted).is_empty());
}

#[test]
fn an_entering_client_hears_the_others_and_they_hear_it() {
    let mut h = H::new(true);
    let (first, _) = h.client("First", Client::Granted, 8);
    let (stock, _) = h.client("Stock", Client::Granted, 8);
    h.set_ship(first, JAVELIN);
    h.set_ship(stock, 0);
    h.visuals(first);

    // Entering as a spectator: told about First only, with the sprite, as
    // it holds the pack.
    let (late, _) = h.client("Late", Client::Packed, 8);
    assert_eq!(h.visuals(late), [visual(first, 28, Some((3, 1)))]);

    // Entering in the ship: everyone, the entrant included, hears it.
    let (flyer, _) = h.client("Flyer", Client::Packed, JAVELIN);
    let ship = h.zone.players.get(flyer).expect("flyer").ship;
    assert_eq!(ship, Ship(JAVELIN), "entered in the Javelin");
    let mut got = h.visuals(flyer);
    got.sort_by_key(|v| v.pid);
    assert_eq!(
        got,
        [
            visual(first, 28, Some((3, 1))),
            visual(flyer, 28, Some((3, 1)))
        ]
    );
    assert_eq!(h.visuals(first), [visual(flyer, 28, None)]);
    assert_eq!(h.visuals(late), [visual(flyer, 28, Some((3, 1)))]);
}

#[test]
fn a_config_change_announces_the_new_visual_or_a_reset() {
    let mut h = H::new(true);
    let (a, _) = h.client("Alpha", Client::Granted, 8);
    let (b, _) = h.client("Bravo", Client::Granted, 8);
    h.set_ship(a, JAVELIN);
    h.visuals(a);
    h.visuals(b);

    h.set_arena(a, "JavelinRadius", "40");
    assert_eq!(h.visuals(b), [visual(a, 40, None)]);
    h.set_arena(a, "JavelinRadius", "40");
    assert!(h.visuals(b).is_empty(), "nothing changed");

    h.set_arena(a, "JavelinRadius", "0");
    h.set_arena(a, "JavelinSheet", "");
    let got = h.visuals(b);
    assert_eq!(got.last(), Some(&visual(a, 0, None)), "back to stock");
    assert_eq!(h.visuals(a).last(), Some(&visual(a, 0, None)));
}

#[test]
fn without_the_module_nothing_is_granted_or_sent() {
    let mut h = H::new(false);
    let (a, g) = h.client("Alpha", Client::Packed, 8);
    assert!(!g);
    h.set_ship(a, JAVELIN);
    assert!(h.visuals(a).is_empty());
}
