//! Live swap (zone-link 0.45.0 and 0.46.0) over the loopback: what a zone
//! sends in `LEVEL_FILE` (extension-packet 0.19.0) when an arena's settled
//! graphics files change. The schedule itself runs against the spec's
//! vectors in `level_swap_vectors.rs`.

use std::collections::BTreeMap;
use std::sync::Arc;

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::{self, Capabilities, Caps, Frame, LevelFile, LevelFileAction, Message, Via};
use oss_proto::wire::FixedStr;
use oss_server::arena::ArenaId;
use oss_server::config::MemSource;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::level_swap::{self, ArenaFile, ArenaGraphics};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use sha2::Digest;

const NAME: &str = "zlgfx-0123456789abcdef.lvz";
const OTHER: &str = "zlgfx-fedcba9876543210.lvz";

/// How a test client talks to the zone.
#[derive(Clone, Copy, PartialEq)]
enum Client {
    /// Never sends CAPS.
    Classic,
    /// Sends CAPS without `level_file_swap`.
    Other,
    /// Offers `level_file_swap`.
    Swap,
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    /// Frames sent to each player and not yet looked at.
    got: BTreeMap<u16, Vec<(Vec<u8>, bool)>>,
    /// The `optional_graphics` of the next entries.
    optional_graphics: u8,
}

/// One `LEVEL_FILE`, and whether it came in a sized transfer.
#[derive(Debug, Clone, PartialEq)]
struct Got {
    file: LevelFile,
    sized: bool,
}

fn file(fill: u8, len: usize) -> ArenaFile {
    let bytes: Vec<u8> = (0..len).map(|i| fill.wrapping_add(i as u8)).collect();
    ArenaFile {
        sha256: sha2::Sha256::digest(&bytes).into(),
        bytes: Arc::from(bytes),
    }
}

impl H {
    fn new() -> Self {
        let src = MemSource::new([
            ("conf/global.conf", String::new()),
            ("conf/groupdef.conf", "[default]\ncmd_go\n".to_owned()),
            (
                "conf/passwd.conf",
                "[General]\nAllowUnknown=yes\nAllowAnyLogin=yes\n".to_owned(),
            ),
            ("arenas/(default)/arena.conf", String::new()),
        ]);
        let zone = ServerBuilder::with_source(src)
            .modules(DEFAULT_MODULES.iter().copied().chain(["extension"]))
            .build_zone()
            .expect("zone");
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            got: BTreeMap::new(),
            optional_graphics: 1,
        }
    }

    /// `n` ticks, each collected by the loopback, which acknowledges a sized
    /// transfer as it collects it.
    fn tick(&mut self, n: u64) {
        for _ in 0..n {
            self.tick_uncollected(1);
            self.collect();
        }
    }

    /// `n` ticks with nothing collected: a sized transfer handed over stays
    /// on its way.
    fn tick_uncollected(&mut self, n: u64) {
        for _ in 0..n {
            self.t += 1;
            self.zone.set_now(Ticks(self.t));
            oss_server::timers::run_due(&mut self.zone);
        }
    }

    fn collect(&mut self) {
        self.lo.collect(&mut self.zone);
        for id in self.zone.players.ids() {
            for (d, _) in self.lo.take(id) {
                if d.first() == Some(&ext::TYPE) {
                    let sized = Frame::decode(&d, Via::DATAGRAM).is_err();
                    self.got.entry(id.0).or_default().push((d, sized));
                }
            }
        }
    }

    /// Logs in as `name`, does `client`'s handshake and enters `arena`.
    fn join(&mut self, name: &str, client: Client, arena: &str) -> PlayerId {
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
        if let Some(pl) = self.zone.players.get_mut(p) {
            pl.authenticated = true;
        }
        if client != Client::Classic {
            let caps = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities {
                    level_file_swap: client == Client::Swap,
                    ..Capabilities::default()
                },
                packs: vec![],
            }));
            self.zone
                .handle_packet(p, &caps.encode(Via::DATAGRAM).expect("encode"));
            self.tick(2);
        }
        self.go(p, arena);
        p
    }

    fn go(&mut self, p: PlayerId, arena: &str) {
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: c2s::arena_type::NAMED,
            arena: FixedStr::new(arena.as_bytes()),
            // 1: listed every level file at entry, graphics files included
            optional_graphics: Some(self.optional_graphics),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
    }

    fn arena(&self, name: &str) -> ArenaId {
        self.zone
            .arenas
            .iter()
            .find(|a| a.name == name)
            .map(|a| a.id)
            .expect("arena")
    }

    /// The arena's settled graphics files become `files`, as `mapnewsdl`
    /// sets them when an op settles.
    fn settle(&mut self, arena: &str, files: &[(&str, &ArenaFile)]) {
        let id = self.arena(arena);
        let g = ArenaGraphics(
            files
                .iter()
                .map(|(n, f)| (n.to_string(), (*f).clone()))
                .collect(),
        );
        self.zone.arenas.get_mut(id).expect("arena").ext.insert(g);
        level_swap::arena_files(&mut self.zone, id);
    }

    /// The `LEVEL_FILE` frames sent to `p` since the last call.
    fn swaps(&mut self, p: PlayerId) -> Vec<Got> {
        self.collect();
        self.got
            .remove(&p.0)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(d, sized)| {
                let via = if sized { Via::Sized } else { Via::DATAGRAM };
                match Frame::decode(&d, via).expect("valid frame").message {
                    Message::LevelFile(file) => Some(Got { file, sized }),
                    _ => None,
                }
            })
            .collect()
    }

    /// Whether `p`'s `CAPS_ACK` granted `level_file_swap`.
    fn granted(&mut self, p: PlayerId) -> Option<bool> {
        self.collect();
        self.got.get(&p.0).into_iter().flatten().find_map(|(d, _)| {
            match Frame::decode(d, Via::DATAGRAM).ok()?.message {
                Message::CapsAck(a) => Some(a.caps.level_file_swap),
                _ => None,
            }
        })
    }
}

fn swap(stay: u32, seq: u32, name: &str, f: &ArenaFile) -> LevelFile {
    LevelFile {
        version: 0,
        stay,
        seq,
        name: name.into(),
        action: LevelFileAction::Swap {
            sha256: f.sha256,
            file: f.bytes.to_vec(),
        },
    }
}

fn removal(stay: u32, seq: u32, name: &str) -> LevelFile {
    LevelFile {
        version: 0,
        stay,
        seq,
        name: name.into(),
        action: LevelFileAction::Remove,
    }
}

fn files(got: &[Got]) -> Vec<LevelFile> {
    got.iter().map(|g| g.file.clone()).collect()
}

#[test]
fn level_file_swap_is_granted_when_offered() {
    let mut h = H::new();
    let a = h.join("ann", Client::Swap, "duel");
    let b = h.join("bob", Client::Other, "duel");
    assert_eq!(h.granted(a), Some(true));
    assert_eq!(h.granted(b), Some(false));
}

#[test]
fn a_change_goes_at_once_to_granted_clients_in_the_arena_only() {
    let mut h = H::new();
    let ann = h.join("ann", Client::Swap, "duel");
    let bob = h.join("bob", Client::Other, "duel");
    let cy = h.join("cy", Client::Classic, "duel");
    let dee = h.join("dee", Client::Swap, "race");
    for p in [ann, bob, cy, dee] {
        h.swaps(p);
    }
    let small = file(1, 100);
    h.settle("duel", &[(NAME, &small)]);
    let got = h.swaps(ann);
    assert_eq!(files(&got), [swap(1, 1, NAME, &small)]);
    assert!(!got[0].sized, "a swap that fits goes in a datagram");
    assert!(h.swaps(bob).is_empty(), "not granted");
    assert!(h.swaps(cy).is_empty(), "no extension");
    assert!(h.swaps(dee).is_empty(), "another arena");
}

#[test]
fn a_large_swap_goes_in_a_sized_transfer_and_a_removal_in_a_datagram() {
    let mut h = H::new();
    let ann = h.join("ann", Client::Swap, "duel");
    h.swaps(ann);
    let big = file(2, 20_000);
    h.settle("duel", &[(NAME, &big)]);
    let got = h.swaps(ann);
    assert_eq!(files(&got), [swap(1, 1, NAME, &big)]);
    assert!(got[0].sized);
    h.tick(100);
    h.settle("duel", &[]);
    let got = h.swaps(ann);
    assert_eq!(files(&got), [removal(1, 2, NAME)]);
    assert!(!got[0].sized);
}

#[test]
fn changes_within_a_second_wait_for_it_and_only_the_latest_goes() {
    let mut h = H::new();
    let ann = h.join("ann", Client::Swap, "duel");
    h.swaps(ann);
    let (a, b, c) = (file(1, 50), file(2, 50), file(3, 50));
    h.settle("duel", &[(NAME, &a)]);
    assert_eq!(files(&h.swaps(ann)), [swap(1, 1, NAME, &a)]);
    h.tick(20);
    h.settle("duel", &[(NAME, &b)]);
    h.tick(30);
    h.settle("duel", &[(NAME, &c)]);
    assert!(h.swaps(ann).is_empty(), "the second is not over");
    // 100 ticks are one second after the first send
    h.tick(49);
    assert!(h.swaps(ann).is_empty());
    h.tick(1);
    assert_eq!(files(&h.swaps(ann)), [swap(1, 2, NAME, &c)]);
}

#[test]
fn a_change_back_to_what_clients_hold_is_not_sent() {
    let mut h = H::new();
    let ann = h.join("ann", Client::Swap, "duel");
    h.swaps(ann);
    let (a, b) = (file(1, 50), file(2, 50));
    h.settle("duel", &[(NAME, &a)]);
    h.swaps(ann);
    h.tick(10);
    h.settle("duel", &[(NAME, &b)]);
    h.tick(10);
    h.settle("duel", &[(NAME, &a)]);
    h.tick(200);
    assert!(h.swaps(ann).is_empty());
    // and that moment started no second: a change now goes at once
    h.settle("duel", &[(NAME, &b)]);
    assert_eq!(files(&h.swaps(ann)), [swap(1, 2, NAME, &b)]);
}

#[test]
fn a_waiting_sized_swap_is_replaced_by_a_newer_one_of_the_same_file() {
    let mut h = H::new();
    let ann = h.join("ann", Client::Swap, "duel");
    h.swaps(ann);
    let (x, y, z) = (file(1, 20_000), file(2, 20_000), file(3, 20_000));
    let other = file(4, 20_000);
    // x is handed to the transport and stays on its way: nothing collects it
    h.settle("duel", &[(NAME, &x)]);
    h.tick_uncollected(100);
    h.settle("duel", &[(NAME, &y), (OTHER, &other)]);
    h.tick_uncollected(100);
    h.settle("duel", &[(NAME, &z), (OTHER, &other)]);
    // x arrives; then the waiting swaps go one at a time: y was replaced
    // by z, and the other file's waits its turn
    let mut got = Vec::new();
    for _ in 0..5 {
        got.extend(files(&h.swaps(ann)));
        h.tick_uncollected(1);
    }
    assert_eq!(
        got,
        [
            swap(1, 1, NAME, &x),
            swap(1, 1, OTHER, &other),
            swap(1, 3, NAME, &z),
        ]
    );
}

#[test]
fn stay_counts_the_entries_of_the_session() {
    let mut h = H::new();
    let ann = h.join("ann", Client::Swap, "duel");
    h.go(ann, "race");
    h.go(ann, "duel");
    h.swaps(ann);
    let a = file(1, 50);
    h.settle("duel", &[(NAME, &a)]);
    assert_eq!(files(&h.swaps(ann)), [swap(3, 1, NAME, &a)]);
}

#[test]
fn a_client_entering_gets_the_settled_files_and_is_not_sent_them_again() {
    let mut h = H::new();
    let ann = h.join("ann", Client::Swap, "duel");
    let (a, b) = (file(1, 50), file(2, 50));
    h.settle("duel", &[(NAME, &a)]);
    h.tick(10);
    // waits for the second to end
    h.settle("duel", &[(NAME, &b)]);
    // the settled files are what an entering client holds
    let bob = h.join("bob", Client::Swap, "duel");
    h.swaps(ann);
    assert!(h.swaps(bob).is_empty(), "nothing at entry: it got b listed");
    h.tick(100);
    assert_eq!(files(&h.swaps(ann)), [swap(1, 2, NAME, &b)]);
    assert!(h.swaps(bob).is_empty(), "it got b at entry");
}

#[test]
fn a_change_after_the_files_were_taken_is_caught_up_at_entry() {
    let mut h = H::new();
    let ann = h.join("ann", Client::Swap, "duel");
    let bob = h.join("bob", Client::Swap, "race");
    h.swaps(ann);
    h.swaps(bob);
    let a = file(1, 50);
    let duel = h.arena("duel");
    // bob's files for duel are taken; the change settles, and goes to ann;
    // then bob's entry completes
    level_swap::taken(&mut h.zone, bob, duel);
    h.settle("duel", &[(NAME, &a)]);
    assert_eq!(files(&h.swaps(ann)), [swap(1, 1, NAME, &a)]);
    assert!(h.swaps(bob).is_empty());
    level_swap::entered(&mut h.zone, bob, duel);
    // its second entry: caught up at once, alone, the arena's second send
    // of the file
    assert_eq!(files(&h.swaps(bob)), [swap(2, 2, NAME, &a)]);
    assert!(h.swaps(ann).is_empty());
    // and the catch-up started no second: ann's first send did, so a change
    // now still waits for it
    let b = file(2, 50);
    h.settle("duel", &[(NAME, &b)]);
    assert!(h.swaps(ann).is_empty());
}

#[test]
fn a_client_that_left_is_sent_nothing() {
    let mut h = H::new();
    let ann = h.join("ann", Client::Swap, "duel");
    h.go(ann, "race");
    h.swaps(ann);
    h.settle("duel", &[(NAME, &file(1, 50))]);
    assert!(h.swaps(ann).is_empty());
}

#[test]
fn a_removal_replaces_a_waiting_sized_swap_of_the_same_file() {
    let mut h = H::new();
    let ann = h.join("ann", Client::Swap, "duel");
    h.swaps(ann);
    let (x, y) = (file(1, 20_000), file(2, 20_000));
    // x is handed to the transport and stays on its way; y waits behind it;
    // then the file is removed, in a datagram
    h.settle("duel", &[(NAME, &x)]);
    h.tick_uncollected(100);
    h.settle("duel", &[(NAME, &y)]);
    h.tick_uncollected(100);
    h.settle("duel", &[]);
    let mut got = Vec::new();
    for _ in 0..5 {
        got.extend(files(&h.swaps(ann)));
        h.tick_uncollected(1);
    }
    got.sort_by_key(|f| f.seq);
    // y never goes: the removal is the file's latest send
    assert_eq!(got, [swap(1, 1, NAME, &x), removal(1, 3, NAME)]);
}

#[test]
fn a_granted_client_that_took_no_level_files_is_sent_no_swaps() {
    let mut h = H::new();
    let ann = h.join("ann", Client::Swap, "duel");
    let a = file(1, 50);
    h.settle("duel", &[(NAME, &a)]);
    h.tick(100);
    // cid declines optional graphics: listed only the map at entry
    h.optional_graphics = 0;
    let cid = h.join("cid", Client::Swap, "duel");
    assert_eq!(h.granted(cid), Some(true));
    h.swaps(ann);
    assert!(h.swaps(cid).is_empty(), "no catch-up of files it declined");
    let b = file(2, 50);
    h.settle("duel", &[(NAME, &b)]);
    h.tick(100);
    assert_eq!(files(&h.swaps(ann)), [swap(1, 2, NAME, &b)]);
    assert!(h.swaps(cid).is_empty(), "nor a change to them");
    // and on entering again, likewise
    h.go(cid, "duel");
    assert!(h.swaps(cid).is_empty());
}
