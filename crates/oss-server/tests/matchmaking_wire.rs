//! The matchmaking module's pack side: the `matchmaking` page's `DATA`
//! messages, sent to and from clients that hold the pack, decoded here with
//! oss-proto's codec.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::matchmaking::{
    self as page, Action, GroupOp, MatchState, MatchmakingMessage as M, Phase, QueueState, status,
};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::matchmaking::{lifecycle, wire};
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const PACK: &str = "example.matchmaking";

fn global(pack: &str) -> String {
    format!(
        "[Chat]\nMessageReliable = 1\nFloodLimit = 1000\nCommandLimit = 1000\n\
         [Packs]\nOptional = {pack} 1.0.0\n\
         [Matchmaking]\nPack = {pack}\nQueues = duel, 2v2, big\nArriveSeconds = 10\n\
         ReadySeconds = 10\nCountdownSeconds = 2\nReturnSeconds = 2\nInviteSeconds = 20\n\
         SubPrioritySeconds = 0\n\
         [Queue.duel]\nDescription = One on one.\nTeams = 2\nTeamSize = 1\nArena = duel\n\
         [Queue.2v2]\nTeams = 2\nTeamSize = 2\nArena = twos\n\
         [Queue.big]\nTeams = 2\nTeamSize = 8\nArena = big\n"
    )
}

const GROUPDEF: &str = "[default]\ncmd_go = 1\ncmd_next = 1\ncmd_cancel = 1\ncmd_group = 1\n\
cmd_ready = 1\ncmd_return = 1\ncmd_sub = 1\ncmd_requestsub = 1\ncmd_mm = 1\n\
matchmaking_admin = 1\n";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn pack_zip(pack: &str) -> Vec<u8> {
    pack_archive::build_archive(pack, "1.0.0", "", &[("assets/readme.txt", b"test pack")])
}

fn temp_zone(pack: &str, groupdef: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-mmw-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let zip = pack_zip(pack);
    let g = global(pack);
    let zip_path = format!("packs/{pack}-1.0.0.zip");
    let files: [(&str, &[u8]); 6] = [
        ("conf/global.conf", g.as_bytes()),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", groupdef.as_bytes()),
        ("conf/staff.conf", b""),
        ("arenas/(default)/arena.conf", b"[Misc]\nA = 1\n"),
        (&zip_path, &zip),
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

/// What a client was sent.
#[derive(Default, Debug)]
struct Got {
    mm: Vec<M>,
    chat: Vec<String>,
    /// The size of each matchmaking payload.
    sizes: Vec<usize>,
}

impl Got {
    fn matches(&self) -> Vec<&MatchState> {
        self.mm
            .iter()
            .filter_map(|m| match m {
                M::MatchState(s) => Some(s),
                _ => None,
            })
            .collect()
    }
    fn result(&self, req: u16) -> &page::MmResult {
        self.mm
            .iter()
            .find_map(|m| match m {
                M::Result(r) if r.req == req => Some(r),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no RESULT for req {req} in {:#?}", self.mm))
    }
    fn heard(&self, what: &str) -> bool {
        self.chat.iter().any(|l| l.contains(what))
    }
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    req: u16,
    pack: String,
    _dir: TempDir,
}

impl H {
    fn new() -> Self {
        Self::with_pack(PACK)
    }

    fn with_pack(pack: &str) -> Self {
        Self::with(pack, GROUPDEF)
    }

    fn with(pack: &str, groupdef: &str) -> Self {
        let dir = temp_zone(pack, groupdef);
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "matchmaking"]);
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            req: 0,
            pack: pack.to_owned(),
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

    fn seconds(&mut self, n: u64) {
        self.tick(100 * n);
    }

    fn send(&mut self, p: PlayerId, data: &[u8]) {
        self.zone.handle_packet(p, data);
        self.lo.collect(&mut self.zone);
    }

    /// Logs in, offering the pack if `packed`, enters `arena` and takes a
    /// Warbird. What the zone sent until then is dropped.
    fn join(&mut self, name: &str, packed: bool, arena: &str) -> PlayerId {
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
        if packed {
            let caps = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities::default(),
                packs: vec![PackEntry {
                    id: self.pack.clone(),
                    version: [1, 0, 0],
                    sha256: sha256(&pack_zip(&self.pack)),
                }],
            }));
            self.send(p, &caps.encode(Via::DATAGRAM).expect("encode"));
            self.tick(2);
        }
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
        self.tick(20);
        self.send(p, &[c2s::kind::SET_SHIP, 0]);
        self.tick(2);
        self.take(p);
        p
    }

    fn data(&mut self, p: PlayerId, m: &M) {
        self.raw(p, &m.encode().expect("encode"));
    }

    fn raw(&mut self, p: PlayerId, payload: &[u8]) {
        let f = Frame::data(0, payload.to_vec());
        self.send(p, &f.encode(Via::DATAGRAM).expect("encode"));
    }

    fn next_req(&mut self) -> u16 {
        self.req += 1;
        self.req
    }

    fn join_queue(&mut self, p: PlayerId, queue: &str) -> u16 {
        let req = self.next_req();
        self.data(
            p,
            &M::Join {
                req,
                queue: queue.into(),
            },
        );
        req
    }

    fn ready(&mut self, p: PlayerId) -> u16 {
        let req = self.next_req();
        self.data(p, &M::Ready { req, ready: true });
        req
    }

    fn say(&mut self, p: PlayerId, text: &str) {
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
        self.tick(20);
    }

    fn take(&mut self, p: PlayerId) -> Got {
        let mut got = Got::default();
        for (d, _) in self.lo.take(p) {
            match d.first() {
                Some(&k) if k == s2c::kind::CHAT => {
                    let c = S2CChat::decode(&d).expect("chat").0;
                    got.chat.push(String::from_utf8_lossy(&c.text).into_owned());
                }
                Some(&ext::TYPE) => {
                    let f = Frame::decode(&d, Via::DATAGRAM)
                        .or_else(|_| Frame::decode(&d, Via::Sized))
                        .expect("valid frame");
                    if let Message::Data(b) = f.message {
                        got.sizes.push(b.len());
                        got.mm.push(M::decode(&b).expect("matchmaking message"));
                    }
                }
                _ => {}
            }
        }
        got
    }

    /// Two pack holders matched in a duel and playing.
    fn duel(&mut self) -> (PlayerId, PlayerId, u32) {
        let a = self.join("ace-pilot", true, "duel");
        let b = self.join("bolt-pilot", true, "duel");
        self.join_queue(a, "duel");
        self.join_queue(b, "duel");
        self.seconds(1);
        let id = lifecycle::match_of(&mut self.zone, a).expect("matched");
        self.ready(a);
        self.ready(b);
        self.seconds(3);
        self.take(a);
        self.take(b);
        (a, b, id)
    }
}

#[test]
fn status_req_answers_with_queues_and_group() {
    let mut h = H::new();
    let a = h.join("ace-pilot", true, "duel");
    h.data(a, &M::StatusReq);
    let got = h.take(a);
    let M::Queues(q) = &got.mm[0] else {
        panic!("{:#?}", got.mm)
    };
    let names: Vec<&str> = q.queues.iter().map(|q| q.name.as_str()).collect();
    assert_eq!(names, ["duel", "2v2", "big"]);
    assert_eq!(q.queues[0].description, "One on one.");
    assert!(q.queues[0].solo && q.queues[0].groups);
    assert_eq!(q.hold, Some(0), "a 0.2.0 server always sends hold");
    assert!(
        matches!(&got.mm[1], M::GroupState(g) if g.members.is_empty() && g.invite_from.is_none())
    );
    assert_eq!(got.mm.len(), 2, "no match, so no MATCH_STATE");
}

#[test]
fn join_and_leave_run_through_the_commands_rules() {
    let mut h = H::new();
    let a = h.join("ace-pilot", true, "duel");
    let c = h.join("comet-pilot", false, "duel");
    let req = h.join_queue(a, "duel");
    h.tick(30);
    let got = h.take(a);
    let r = got.result(req);
    assert_eq!((r.action, r.status), (Action::Join, status::OK));
    assert!(r.message.contains("duel"), "the command's line: {r:?}");
    let q = got
        .mm
        .iter()
        .rev()
        .find_map(|m| match m {
            M::Queues(q) => Some(q),
            _ => None,
        })
        .expect("QUEUES after the change");
    assert_eq!(q.queues[0].state, QueueState::Searching);
    assert_eq!(q.queues[0].queued, 1);

    // an unknown queue: the same refusal, word for word, as ?next
    let req = h.join_queue(a, "nowhere");
    let r = h.take(a).result(req).clone();
    assert_eq!(r.status, status::UNKNOWN_QUEUE);
    h.say(c, "?next nowhere");
    assert!(h.take(c).heard(&r.message), "{r:?}");

    // LEAVE with no queue: every queue
    let req = h.next_req();
    h.data(
        a,
        &M::Leave {
            req,
            queue: String::new(),
        },
    );
    assert_eq!(h.take(a).result(req).status, status::OK);
    let req = h.next_req();
    h.data(
        a,
        &M::Leave {
            req,
            queue: "duel".into(),
        },
    );
    assert_eq!(h.take(a).result(req).status, status::NOT_QUEUED);
}

#[test]
fn a_match_is_shown_from_found_to_end() {
    let mut h = H::new();
    let a = h.join("ace-pilot", true, "duel");
    let b = h.join("bolt-pilot", true, "duel");
    h.join_queue(a, "duel");
    h.join_queue(b, "duel");
    h.seconds(1);
    let got = h.take(a);
    let ms = got.matches();
    let m = ms.last().expect("MATCH_STATE");
    assert_eq!(m.match_type, "duel");
    assert_eq!(m.phase, Phase::ReadyCheck, "both were in the arena already");
    assert_eq!(m.teams.len(), 2);
    let names: Vec<&str> = m.teams.iter().map(|t| t.slots[0].name.as_str()).collect();
    assert!(names.contains(&"ace-pilot") && names.contains(&"bolt-pilot"));
    assert!(m.ticks_left.is_some());
    let id = m.match_id;

    let req = h.ready(a);
    h.tick(30);
    let got = h.take(a);
    assert_eq!(got.result(req).status, status::OK);
    let m = got.matches().last().copied().cloned().expect("an update");
    let me = m
        .teams
        .iter()
        .flat_map(|t| &t.slots)
        .find(|s| s.name == "ace-pilot")
        .expect("slot");
    assert!(me.ready);
    h.ready(b);
    h.seconds(3);
    let got = h.take(a);
    assert_eq!(got.matches().last().map(|m| m.phase), Some(Phase::Playing));

    // ready outside a ready check: the command's refusal
    let req = h.ready(a);
    assert_eq!(h.take(a).result(req).status, status::NO_MATCH);

    // a STATUS_REQ in a match brings its MATCH_STATE
    h.data(a, &M::StatusReq);
    let got = h.take(a);
    assert!(got.matches().iter().any(|m| m.match_id == id));
    let M::Queues(q) = &got.mm[0] else { panic!() };
    assert_eq!(q.queues[0].state, QueueState::Playing);

    h.say(a, &format!("?mm cancel {id}"));
    h.tick(30);
    let got = h.take(b);
    let end = got
        .mm
        .iter()
        .find_map(|m| match m {
            M::MatchEnd(e) => Some(e),
            _ => None,
        })
        .expect("MATCH_END");
    assert_eq!(
        (end.match_id, end.winner, end.reason),
        (id, None, page::reason::CANCELLED)
    );
}

#[test]
fn changes_are_gathered_into_one_message_per_flush() {
    let mut h = H::new();
    let a = h.join("ace-pilot", true, "duel");
    let b = h.join("bolt-pilot", true, "duel");
    h.join_queue(a, "duel");
    h.join_queue(b, "duel");
    h.seconds(1);
    h.take(a);
    // four changes with no tick between them
    for ready in [true, false, true, false] {
        let req = h.next_req();
        h.data(a, &M::Ready { req, ready });
    }
    let got = h.take(a);
    assert_eq!(
        got.mm.iter().filter(|m| matches!(m, M::Result(_))).count(),
        4
    );
    assert!(got.matches().is_empty(), "nothing sent before the flush");
    h.tick(wire::FLUSH_TICKS);
    let got = h.take(a);
    let ms = got.matches();
    assert_eq!(ms.len(), 1, "one MATCH_STATE for the burst");
    let me = ms[0]
        .teams
        .iter()
        .flat_map(|t| &t.slots)
        .find(|s| s.name == "ace-pilot")
        .expect("slot");
    assert!(!me.ready, "the latest state");
}

#[test]
fn an_open_slot_is_offered_and_taken_once() {
    let mut h = H::new();
    let (a, b, id) = h.duel();
    let c = h.join("comet-pilot", true, "duel");
    let d = h.join("dart-pilot", true, "duel");
    let e = h.join("echo-pilot", true, "lobby");
    h.join_queue(e, "duel");
    h.tick(30);
    h.take(e);
    // bolt leaves; once their time to return runs out the slot opens
    h.go(b, "lobby");
    h.seconds(3);
    for p in [c, d, e] {
        let got = h.take(p);
        let offer = got
            .mm
            .iter()
            .find_map(|m| match m {
                M::SubOffer(o) => Some(o.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no SUB_OFFER for {p:?}: {:#?}", got.mm));
        assert_eq!((offer.match_id, offer.match_type.as_str()), (id, "duel"));
        assert!(
            !got.heard("?sub to take it"),
            "a pack holder gets the offer, not the line"
        );
    }
    assert!(
        !h.take(a).mm.iter().any(|m| matches!(m, M::SubOffer(_))),
        "not the match's own players"
    );
    let req = h.next_req();
    h.data(c, &M::SubAccept { req, match_id: id });
    assert_eq!(h.take(c).result(req).status, status::OK);
    let req = h.next_req();
    h.data(d, &M::SubAccept { req, match_id: id });
    assert_eq!(h.take(d).result(req).status, status::NO_SLOT);
}

#[test]
fn groups_are_managed_and_shown() {
    let mut h = H::new();
    let a = h.join("ace-pilot", true, "twos");
    let b = h.join("bolt-pilot", true, "twos");
    let req = h.next_req();
    h.data(
        a,
        &M::Group {
            req,
            op: GroupOp::Invite,
            name: "bolt-pilot".into(),
        },
    );
    h.tick(30);
    assert_eq!(h.take(a).result(req).status, status::OK);
    let got = h.take(b);
    assert!(
        got.mm.iter().any(|m| matches!(m, M::GroupState(g)
            if g.invite_from.as_deref() == Some("ace-pilot") && g.invite_ticks.is_some())),
        "{:#?}",
        got.mm
    );
    assert!(
        !got.heard("invites you"),
        "the line is left out for a holder"
    );
    let req = h.next_req();
    h.data(
        b,
        &M::Group {
            req,
            op: GroupOp::Accept,
            name: "ace-pilot".into(),
        },
    );
    h.tick(30);
    assert_eq!(h.take(b).result(req).status, status::OK);
    h.data(a, &M::StatusReq);
    let got = h.take(a);
    assert!(got.mm.iter().any(|m| matches!(m, M::GroupState(g)
        if g.members == ["ace-pilot", "bolt-pilot"])));
    let req = h.next_req();
    h.data(
        b,
        &M::Group {
            req,
            op: GroupOp::Disband,
            name: String::new(),
        },
    );
    assert_eq!(
        h.take(b).result(req).status,
        status::NOT_ALLOWED,
        "only the leader"
    );
}

#[test]
fn holders_are_spared_repeated_lines_but_not_the_rest() {
    let mut h = H::new();
    let a = h.join("ace-pilot", true, "lobby");
    let c = h.join("comet-pilot", false, "lobby");
    h.join_queue(a, "duel");
    h.say(c, "?next duel");
    h.seconds(1);
    let got_a = h.take(a);
    let got_c = h.take(c);
    // where to go is in no message, so both hear it
    for g in [&got_a, &got_c] {
        assert!(g.heard("?go duel"), "{:?}", g.chat);
    }
    h.go(a, "duel");
    h.go(c, "duel");
    h.seconds(1);
    let got_a = h.take(a);
    let got_c = h.take(c);
    assert!(got_c.heard("Ready check"), "{:?}", got_c.chat);
    assert!(!got_a.heard("Ready check"), "{:?}", got_a.chat);
    assert_eq!(
        got_a.matches().last().map(|m| m.phase),
        Some(Phase::ReadyCheck)
    );
    // a classic player's own replies always come
    h.say(a, "?ready");
    assert!(h.take(a).heard("ready"));
}

/// A match found with everyone already in its arena: the pack's card says
/// so, and only the classic player hears it in chat.
#[test]
fn holders_in_the_arena_are_spared_the_match_found_line() {
    let mut h = H::new();
    let a = h.join("ace-pilot", true, "duel");
    let c = h.join("comet-pilot", false, "duel");
    h.join_queue(a, "duel");
    h.say(c, "?next duel");
    h.seconds(1);
    let got_a = h.take(a);
    let got_c = h.take(c);
    assert!(got_c.heard("Match found"), "{:?}", got_c.chat);
    assert!(!got_a.heard("Match found"), "{:?}", got_a.chat);
    assert!(!got_a.matches().is_empty(), "the card");
}

#[test]
fn a_full_match_is_sent_within_one_frame() {
    let mut h = H::new();
    let names: Vec<String> = (0..16)
        .map(|i| format!("long-pilot-name-{i:02}x"))
        .collect();
    assert!(names.iter().all(|n| n.len() == 19));
    let ps: Vec<PlayerId> = names.iter().map(|n| h.join(n, true, "big")).collect();
    for &p in &ps {
        h.join_queue(p, "big");
    }
    h.seconds(1);
    let got = h.take(ps[0]);
    let m = got.matches().last().copied().cloned().expect("MATCH_STATE");
    assert_eq!(m.teams.iter().map(|t| t.slots.len()).sum::<usize>(), 16);
    assert!(
        got.sizes.iter().all(|&s| s <= page::MAX_PAYLOAD),
        "{:?}",
        got.sizes
    );
    // the names were shortened to fit, and still tell the players apart
    let shown: Vec<&str> = m
        .teams
        .iter()
        .flat_map(|t| t.slots.iter().map(|s| s.name.as_str()))
        .collect();
    assert!(shown.iter().all(|n| names.iter().any(|f| f.starts_with(n))));
}

#[test]
fn another_pack_id_is_served_when_configured() {
    let mut h = H::with_pack("zone.queues");
    let a = h.join("ace-pilot", true, "duel");
    h.data(a, &M::StatusReq);
    assert!(matches!(h.take(a).mm.first(), Some(M::Queues(_))));
}

#[test]
fn hostile_input_is_dropped_and_floods_answered_busy() {
    let mut h = H::new();
    let a = h.join("ace-pilot", true, "duel");
    // junk, a truncated JOIN, and a server's message from a client
    h.raw(a, &[0x7F, 1, 2]);
    h.raw(a, &[0x02, 0x01]);
    h.data(
        a,
        &M::Result(page::MmResult {
            req: 1,
            action: Action::Join,
            status: 0,
            message: String::new(),
        }),
    );
    h.tick(30);
    assert!(h.take(a).mm.is_empty());
    // a flood: the first eight run, the next eight are busy, the rest dropped
    let reqs: Vec<u16> = (0..20)
        .map(|_| {
            let req = h.next_req();
            h.data(
                a,
                &M::Leave {
                    req,
                    queue: "duel".into(),
                },
            );
            req
        })
        .collect();
    let got = h.take(a);
    let results: Vec<u8> = reqs
        .iter()
        .filter_map(|r| {
            got.mm.iter().find_map(|m| match m {
                M::Result(x) if x.req == *r => Some(x.status),
                _ => None,
            })
        })
        .collect();
    assert_eq!(results.len(), 16, "{results:?}");
    assert!(results[..8].iter().all(|&s| s == status::NOT_QUEUED));
    assert!(results[8..].iter().all(|&s| s == status::BUSY));
}

#[test]
fn queues_and_group_states_go_out_at_most_twice_a_second() {
    let mut h = H::new();
    let a = h.join("ace-pilot", true, "duel");
    let b = h.join("bolt-pilot", false, "duel");
    // start on a whole second
    h.tick(100 - h.t % 100);
    h.take(a);
    // each second's QUEUES and GROUP_STATE, by second of server time
    let mut per: BTreeMap<u64, (usize, usize)> = BTreeMap::new();
    let mut last = None;
    let mut count = |h: &mut H, per: &mut BTreeMap<u64, (usize, usize)>| {
        let second = h.t / 100;
        for m in h.take(a).mm {
            let e = per.entry(second).or_default();
            match m {
                M::Queues(q) => {
                    e.0 += 1;
                    last = Some(q);
                }
                M::GroupState(_) => e.1 += 1,
                _ => {}
            }
        }
    };
    for i in 0..300 {
        // b searches and stops every tenth of a second; a asks twice a second
        if i % 10 == 0 {
            let line = if (i / 10) % 2 == 0 {
                "?next duel"
            } else {
                "?cancel"
            };
            h.say(b, line);
        }
        if i % 50 == 0 {
            for _ in 0..3 {
                h.data(a, &M::StatusReq);
            }
        }
        count(&mut h, &mut per);
        h.tick(1);
        count(&mut h, &mut per);
    }
    h.seconds(1);
    count(&mut h, &mut per);
    assert!(
        per.values().all(|&(q, g)| q <= 2 && g <= 2),
        "per second: {per:?}"
    );
    assert!(
        per.values().filter(|&&(q, g)| q == 2 && g == 2).count() >= 3,
        "the asks are answered up to the limit: {per:?}"
    );
    // the one held back went out last, with the latest view: b stopped
    let duel = last
        .expect("QUEUES")
        .queues
        .into_iter()
        .find(|q| q.name == "duel")
        .expect("duel");
    assert_eq!(duel.queued, 0);
}

#[test]
fn queues_go_to_holders_in_a_queue_arena_or_searching() {
    let mut h = H::new();
    let near = h.join("ace-pilot", true, "duel");
    let far = h.join("bolt-pilot", true, "lobby");
    let seeker = h.join("comet-pilot", true, "lobby");
    let c = h.join("dawn-pilot", false, "duel");
    h.join_queue(seeker, "2v2");
    h.tick(30);
    for p in [near, far, seeker] {
        h.take(p);
    }
    h.say(c, "?next duel");
    h.tick(30);
    let got = |h: &mut H, p| h.take(p).mm.iter().any(|m| matches!(m, M::Queues(_)));
    assert!(got(&mut h, near), "in the queue's arena");
    assert!(got(&mut h, seeker), "searching, from elsewhere");
    assert!(!got(&mut h, far), "neither");
    // one who stops searching from elsewhere is told once more
    let req = h.next_req();
    h.data(
        seeker,
        &M::Leave {
            req,
            queue: String::new(),
        },
    );
    h.tick(30);
    let last = h.take(seeker).mm.into_iter().rev().find_map(|m| match m {
        M::Queues(q) => Some(q),
        _ => None,
    });
    let twos = last
        .expect("QUEUES")
        .queues
        .into_iter()
        .find(|q| q.name == "2v2");
    assert_eq!(twos.map(|q| q.state), Some(QueueState::None));
}

#[test]
fn pack_requests_need_the_commands_permissions() {
    let groupdef = GROUPDEF.replace("cmd_ready = 1\n", "");
    assert_ne!(groupdef, GROUPDEF);
    let mut h = H::with(PACK, &groupdef);
    let a = h.join("ace-pilot", true, "duel");
    let b = h.join("bolt-pilot", true, "duel");
    let ja = h.join_queue(a, "duel");
    h.join_queue(b, "duel");
    h.seconds(1);
    assert_eq!(h.take(a).result(ja).status, status::OK, "?next is allowed");
    assert!(lifecycle::match_of(&mut h.zone, a).is_some());
    let req = h.ready(a);
    let got = h.take(a);
    let r = got.result(req);
    assert_eq!(r.status, status::NOT_ALLOWED, "?ready is not");
    assert!(r.message.contains("?ready"), "{}", r.message);
}

#[test]
fn a_second_waiting_invite_reaches_chat() {
    let mut h = H::new();
    let a = h.join("ace-pilot", true, "twos");
    let b = h.join("bolt-pilot", true, "twos");
    let c = h.join("comet-pilot", true, "twos");
    let invite = |h: &mut H, from| {
        let req = h.next_req();
        h.data(
            from,
            &M::Group {
                req,
                op: GroupOp::Invite,
                name: "comet-pilot".into(),
            },
        );
        h.tick(30);
    };
    invite(&mut h, a);
    assert!(
        !h.take(c).heard("invites you"),
        "one invite: the page shows it"
    );
    invite(&mut h, b);
    let got = h.take(c);
    assert!(got.heard("ace-pilot invites you"), "{:?}", got.chat);
    assert!(got.heard("bolt-pilot invites you"), "{:?}", got.chat);
    assert!(got.mm.iter().any(|m| matches!(m, M::GroupState(g)
        if g.invite_from.as_deref() == Some("bolt-pilot"))));
}

#[test]
fn a_new_player_does_not_inherit_a_request_window() {
    let mut h = H::new();
    let a = h.join("ace-pilot", true, "duel");
    for _ in 0..20 {
        h.data(a, &M::StatusReq);
    }
    core_mod::kick(&mut h.zone, a);
    h.tick(30);
    let b = h.join("bolt-pilot", true, "duel");
    assert_eq!(b, a, "the id is reused");
    let req = h.join_queue(b, "duel");
    assert_eq!(h.take(b).result(req).status, status::OK);
}
