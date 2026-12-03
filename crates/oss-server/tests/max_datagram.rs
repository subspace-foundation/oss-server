//! `max_datagram` end to end: a real `oss-server` on a UDP port and clients
//! built on `oss-net`'s client role. A client that offers `max_datagram` in
//! its `CAPS` is granted the smaller of its offer and `Extensions:MaxDatagram`,
//! and the map it then downloads arrives in datagrams larger than the
//! original 512 bytes and no larger than the grant. Clients that do not offer
//! it, and classic clients that send no `CAPS`, keep the original limits.
//! Every name and map here is invented for the test.

use std::collections::VecDeque;
use std::io::Read;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use oss_net::{Config, Connection, Event, Limits, VieClientHandshake};
use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, Via};
use oss_proto::s2c;
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::runtime::ServerBuilder;

/// The default modules and `extension`, which answers `CAPS`.
fn modules() -> Vec<&'static str> {
    let mut m = DEFAULT_MODULES.to_vec();
    m.push("extension");
    m
}

/// The original protocol's largest datagram.
const ORIGINAL_MAX: usize = 512;

struct TempZone(PathBuf);

impl Drop for TempZone {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A map of `tiles` tiles at scattered places, so it compresses poorly and
/// its download spans many datagrams.
fn scattered_map(tiles: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(tiles * 4);
    let mut s: u32 = 0x2545_f491;
    for _ in 0..tiles {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        let (x, y, t) = (s % 1024, (s >> 10) % 1024, 1 + (s >> 20) % 160);
        out.extend_from_slice(&(x | (y << 12) | (t << 24)).to_le_bytes());
    }
    out
}

/// A zone with `extensions` as its `[Extensions]` section and a map of
/// `tiles` scattered tiles.
fn make_zone(extensions: &str, tiles: usize) -> TempZone {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("oss-maxdg-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&root).expect("a directory of this name already exists");
    let w = |rel: &str, data: &[u8]| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    };
    w(
        "conf/global.conf",
        format!("[Extensions]\n{extensions}\n").as_bytes(),
    );
    w(
        "conf/passwd.conf",
        b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
    );
    w("conf/groupdef.conf", b"[default]\n");
    w("conf/staff.conf", b"");
    w("arenas/(default)/arena.conf", b"[General]\nMap = big.lvl\n");
    w("maps/big.lvl", &scattered_map(tiles));
    TempZone(root)
}

/// A client on `oss-net`, recording the size of every datagram it receives.
struct Client {
    sock: UdpSocket,
    server: SocketAddr,
    conn: Connection,
    start: Instant,
    inbox: VecDeque<Vec<u8>>,
    connected: bool,
    sizes: Vec<usize>,
    /// Drops this share of datagrams each way (per mille), for the timing run.
    loss_per_mille: u32,
    rng: u32,
}

impl Client {
    fn new(server: SocketAddr, seed: u32) -> Self {
        let sock = UdpSocket::bind("127.0.0.1:0").expect("bind");
        sock.set_read_timeout(Some(Duration::from_millis(1)))
            .expect("timeout");
        let conn = Connection::client(Config::client(), Box::new(VieClientHandshake::new(seed)), 0);
        Self {
            sock,
            server,
            conn,
            start: Instant::now(),
            inbox: VecDeque::new(),
            connected: false,
            sizes: Vec::new(),
            loss_per_mille: 0,
            rng: seed | 1,
        }
    }

    fn lost(&mut self) -> bool {
        if self.loss_per_mille == 0 {
            return false;
        }
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 17;
        self.rng ^= self.rng << 5;
        self.rng % 1000 < self.loss_per_mille
    }

    fn now(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn transmit(&mut self) {
        while let Some(d) = self.conn.poll_transmit() {
            if !self.lost() {
                let _ = self.sock.send_to(&d, self.server);
            }
        }
    }

    fn pump(&mut self) {
        let now = self.now();
        self.conn.tick(now);
        self.transmit();
        let mut buf = [0u8; 2048];
        while let Ok((n, _)) = self.sock.recv_from(&mut buf) {
            if self.lost() {
                continue;
            }
            self.sizes.push(n);
            let now = self.now();
            self.conn.handle_datagram(now, &buf[..n]);
        }
        while let Some(e) = self.conn.poll_event() {
            match e {
                Event::Connected => self.connected = true,
                Event::Packet(p) => self.inbox.push_back(p),
                Event::Disconnected(r) => panic!("disconnected: {r:?}"),
                _ => {}
            }
        }
        self.transmit();
    }

    fn send(&mut self, p: &[u8]) {
        self.conn.send(p, true);
        self.pump();
    }

    fn wait_for(&mut self, kind: u8) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            while let Some(p) = self.inbox.pop_front() {
                if p.first() == Some(&kind) {
                    return p;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for packet {kind:#04x}"
            );
            self.pump();
        }
    }

    /// Connects, logs in as `name` and, unless `caps` is `None`, sends that
    /// `CAPS`; returns the server's `CAPS_ACK` grant, after switching this end
    /// to its limits as the spec has a client do.
    fn join(&mut self, name: &str, caps: Option<Capabilities>) -> Option<ext::Grant> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.connected {
            assert!(Instant::now() < deadline, "handshake timed out");
            self.pump();
        }
        let l = Login {
            kind: c2s::kind::LOGIN,
            flags: 0,
            name: FixedStr::new(name.as_bytes()),
            password: FixedStr::new(b"pw"),
            machine_id: 7,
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
        };
        let mut buf = Vec::new();
        l.encode(&mut buf);
        self.send(&buf);
        self.wait_for(s2c::kind::LOGIN_RESPONSE);
        let caps = caps?;
        let offer = Caps {
            ext_protocol: 1,
            api_version: 1,
            caps: caps.clone(),
            packs: Vec::new(),
        };
        // A client accepts the larger limits as it offers them.
        if let Some(n) = caps.max_datagram {
            self.conn.accept_limits(Limits::granted(n));
        }
        let frame = Frame::control(Message::Caps(offer.clone()))
            .encode(Via::DATAGRAM)
            .expect("CAPS encodes");
        self.send(&frame);
        let ack = self.wait_for(ext::TYPE);
        let Message::CapsAck(ack) = Frame::decode(&ack, Via::DATAGRAM)
            .expect("CAPS_ACK decodes")
            .message
        else {
            panic!("expected CAPS_ACK");
        };
        let grant = ext::check_ack(&offer, &ack).expect("the grant is within the offer");
        if let Some(n) = grant.caps.max_datagram {
            self.conn.use_limits(Limits::granted(n));
        }
        Some(grant)
    }

    /// Enters the public arena and downloads its map; returns the map (inflated)
    /// and the sizes of the datagrams received while it downloaded.
    fn download_map(&mut self) -> (Vec<u8>, Vec<usize>) {
        let go = GoArena {
            ship: 8,
            allow_audio: 0,
            obscenity_filter: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            arena: FixedStr::new(b""),
            optional_graphics: None,
        };
        let mut buf = Vec::new();
        go.encode(&mut buf);
        self.send(&buf);
        self.wait_for(s2c::kind::ENTERING_ARENA);
        self.sizes.clear();
        self.send(&[c2s::kind::MAP_REQUEST]);
        let md = self.wait_for(s2c::kind::MAP_DATA);
        let md = s2c::MapData::decode(&md).expect("0x2A");
        let mut map = Vec::new();
        flate2::read::ZlibDecoder::new(&md.data[..])
            .read_to_end(&mut map)
            .expect("zlib");
        (map, std::mem::take(&mut self.sizes))
    }
}

fn offer(max_datagram: Option<u16>) -> Capabilities {
    Capabilities {
        max_datagram,
        ..Capabilities::default()
    }
}

const TILES: usize = 4000;

/// Starts a zone, joins one client with `caps`, downloads the map and returns
/// the grant and the datagram sizes, checking the map arrived intact.
fn run(extensions: &str, caps: Option<Capabilities>) -> (Option<ext::Grant>, Vec<usize>) {
    let zone = make_zone(extensions, TILES);
    let server = ServerBuilder::new(&zone.0)
        .modules(modules())
        .bind("127.0.0.1:0".parse().expect("addr"))
        .start()
        .expect("server starts");
    let mut c = Client::new(server.game_addr(), 1);
    let grant = c.join("Pilot", caps);
    let (map, sizes) = c.download_map();
    assert_eq!(map, scattered_map(TILES), "the map arrives intact");
    (grant, sizes)
}

#[test]
fn an_offer_is_granted_and_the_download_uses_larger_datagrams() {
    let (grant, sizes) = run("", Some(offer(Some(1400))));
    let grant = grant.expect("CAPS answered");
    assert_eq!(grant.caps.max_datagram, Some(1200), "the default ceiling");
    assert_eq!(grant.max_frame, 1200 - 32);
    let max = sizes.iter().copied().max().unwrap_or(0);
    assert!(
        max > ORIGINAL_MAX,
        "datagrams grow past 512 after the grant (largest {max})"
    );
    assert!(max <= 1200, "and never past the grant (largest {max})");
}

#[test]
fn the_grant_is_the_smaller_of_offer_and_ceiling() {
    let (grant, sizes) = run("MaxDatagram = 800", Some(offer(Some(1400))));
    assert_eq!(grant.expect("CAPS answered").caps.max_datagram, Some(800));
    let max = sizes.iter().copied().max().unwrap_or(0);
    assert!(max > ORIGINAL_MAX && max <= 800, "largest {max}");

    let (grant, _) = run("", Some(offer(Some(700))));
    assert_eq!(grant.expect("CAPS answered").caps.max_datagram, Some(700));
}

#[test]
fn without_an_offer_or_a_grant_the_original_limits_stay() {
    // CAPS without max_datagram, CAPS with the setting off, and a classic
    // client that sends no CAPS at all.
    for (extensions, caps) in [
        ("", Some(offer(None))),
        ("MaxDatagram = 0", Some(offer(Some(1400)))),
        ("", None),
    ] {
        let (grant, sizes) = run(extensions, caps.clone());
        if let Some(g) = grant {
            assert_eq!(g.caps.max_datagram, None, "{extensions:?} {caps:?}");
            assert_eq!(g.max_frame, ext::DEFAULT_FRAME_LIMIT);
        }
        let max = sizes.iter().copied().max().unwrap_or(0);
        assert!(
            max <= ORIGINAL_MAX,
            "{extensions:?} {caps:?}: largest datagram {max}"
        );
        assert!(sizes.len() > 10, "the download spans many datagrams");
    }
}

/// How long a large map download takes with and without the grant, with 2%
/// of datagrams lost each way. A measurement, not a check:
/// `cargo test --release -p oss-server --test max_datagram -- --ignored --nocapture`
#[test]
#[ignore]
fn download_time_with_and_without_the_grant() {
    const BIG: usize = 40_000;
    for (label, caps) in [
        ("original (512)", None),
        ("max_datagram 1200", Some(offer(Some(1200)))),
    ] {
        let mut times = Vec::new();
        let mut datagrams = 0;
        for seed in 1..=5u32 {
            let zone = make_zone("", BIG);
            let server = ServerBuilder::new(&zone.0)
                .modules(modules())
                .bind("127.0.0.1:0".parse().expect("addr"))
                .start()
                .expect("server starts");
            let mut c = Client::new(server.game_addr(), seed);
            c.join("Pilot", caps.clone());
            c.loss_per_mille = 20;
            let t = Instant::now();
            let (map, sizes) = c.download_map();
            times.push(t.elapsed().as_millis());
            datagrams = sizes.len();
            assert_eq!(map.len(), BIG * 4);
        }
        times.sort_unstable();
        println!(
            "{label:>18}: map {} KB raw, median {} ms (min {}, max {}), ~{datagrams} datagrams",
            BIG * 4 / 1024,
            times[times.len() / 2],
            times[0],
            times[times.len() - 1]
        );
    }
}
