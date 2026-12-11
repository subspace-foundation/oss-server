//! `record` (ASSS `funky/record.c`): `?rec record` writes ASSS's game file,
//! `?rec play` plays it back through fake players.

use std::io::Write;
use std::path::PathBuf;

use flate2::Compression;
use flate2::write::GzEncoder;
use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::position::C2SPosition;
use oss_proto::s2c;
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::modules::core as core_mod;
use oss_server::modules::game::KillAnnounced;
use oss_server::modules::record::format::{self, Event, Header};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    dir: PathBuf,
}

impl Drop for H {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl H {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("oss-record-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("conf")).expect("mkdir");
        std::fs::create_dir_all(dir.join("arenas/(default)")).expect("mkdir");
        for (f, text) in [
            ("conf/global.conf", "[Chat]\nFloodLimit = 0\n"),
            (
                "conf/passwd.conf",
                "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
            ),
            (
                "conf/groupdef.conf",
                "[default]\ncmd_gamerecord = 1\ncmd_rec = 1\n",
            ),
            ("conf/staff.conf", ""),
            ("arenas/(default)/arena.conf", ""),
        ] {
            std::fs::write(dir.join(f), text).expect("write");
        }
        let mut zone = ServerBuilder::new(&dir).build_zone().expect("zone");
        zone.res.insert(oss_server::prng::Prng::new(1));
        for m in ["fake", "record"] {
            let _ = oss_server::module::load(&mut zone, m);
        }
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            dir,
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
        self.lo.collect(&mut self.zone);
    }

    fn take(&mut self, p: PlayerId) -> Vec<Vec<u8>> {
        self.lo.take(p).into_iter().map(|(d, _)| d).collect()
    }

    fn player(&mut self, name: &str) -> PlayerId {
        let p = core_mod::new_connection(&mut self.zone, ClientKind::Vie, None).expect("slot");
        let login = Login {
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
        };
        let mut buf = Vec::new();
        login.encode(&mut buf);
        self.send(p, &buf);
        self.tick(10);
        buf.clear();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(10);
        p
    }

    fn arena(&self, p: PlayerId) -> ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|p| p.arena)
            .expect("arena")
    }

    fn say(&mut self, p: PlayerId, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(s2c::ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
    }

    /// Types a command; the chat lines `watcher` got (after one tick).
    fn cmd(&mut self, p: PlayerId, text: &str, watcher: PlayerId) -> Vec<String> {
        chats(&self.cmd_raw(p, text, watcher))
    }

    /// Types a command; the packets `watcher` got (after one tick).
    fn cmd_raw(&mut self, p: PlayerId, text: &str, watcher: PlayerId) -> Vec<Vec<u8>> {
        self.take(watcher);
        self.say(p, text);
        self.tick(1);
        self.take(watcher)
    }

    fn ship(&mut self, p: PlayerId, ship: u8) {
        self.send(p, &[c2s::kind::SET_SHIP, ship]);
    }

    fn position(&mut self, p: PlayerId, x: i16, y: i16) {
        let mut buf = Vec::new();
        C2SPosition {
            time: self.t as u32,
            x,
            y,
            energy: 1000,
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
    }

    fn find(&self, name: &str) -> Option<PlayerId> {
        self.zone.players.find_by_name(name).map(|p| p.id)
    }

    fn ship_of(&self, p: PlayerId) -> u8 {
        self.zone.players.get(p).expect("player").ship.0
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.join("recordings").join(name)
    }

    /// Writes a game file with `header`'s layout and `events`.
    fn fixture(&self, name: &str, header: &[u8], events: &[(u32, Event)]) {
        std::fs::create_dir_all(self.dir.join("recordings")).expect("mkdir");
        let mut raw = Vec::new();
        for (tm, e) in events {
            e.encode(*tm, &mut raw);
        }
        let mut gz = GzEncoder::new(header.to_vec(), Compression::new(9));
        gz.write_all(&raw).expect("gz");
        std::fs::write(self.file(name), gz.finish().expect("gz")).expect("write");
    }
}

fn chats(pkts: &[Vec<u8>]) -> Vec<String> {
    chat_bodies(pkts).into_iter().map(|c| c.2).collect()
}

/// (kind, pid, text) of each chat packet.
fn chat_bodies(pkts: &[Vec<u8>]) -> Vec<(u8, i16, String)> {
    pkts.iter()
        .filter(|d| d[0] == s2c::kind::CHAT)
        .map(|d| {
            let c = s2c::S2CChat::decode(d).expect("chat").0;
            (c.kind, c.pid, String::from_utf8_lossy(&c.text).into_owned())
        })
        .collect()
}

fn entering(pkts: &[Vec<u8>]) -> Vec<(i16, String)> {
    pkts.iter()
        .filter(|d| d[0] == s2c::kind::PLAYER_ENTERING)
        .flat_map(|d| s2c::PlayerEntering::decode(d).expect("entering").players)
        .map(|p| {
            (
                p.pid,
                String::from_utf8_lossy(p.name.as_bytes()).into_owned(),
            )
        })
        .collect()
}

fn leaving(pkts: &[Vec<u8>]) -> Vec<i16> {
    pkts.iter()
        .filter(|d| d[0] == s2c::kind::PLAYER_LEAVING)
        .map(|d| s2c::PlayerLeaving::decode(d).expect("leaving").pid)
        .collect()
}

fn kills(pkts: &[Vec<u8>]) -> Vec<(i16, i16, i16, i16)> {
    pkts.iter()
        .filter(|d| d[0] == s2c::kind::KILL)
        .map(|d| {
            let k = s2c::Kill::decode(d).expect("kill");
            (k.killer, k.killed, k.bounty, k.flags)
        })
        .collect()
}

fn header(offset: usize, checksum: u32) -> Header {
    Header {
        magic: *format::MAGIC,
        version: format::VERSION,
        offset: offset as u32,
        events: 3,
        endtime: 20,
        maxpid: 4,
        specfreq: 8025,
        recorded: 1_700_000_000,
        mapchecksum: checksum,
        recorder: "someone".into(),
        arenaname: "elsewhere".into(),
    }
}

/// ASSS's key for the map checksum; with no map, the checksum is the key.
const NO_MAP: u32 = 0x4669_2018;

fn small_game() -> Vec<(u32, Event)> {
    vec![
        (
            0,
            Event::Enter {
                pid: 4,
                name: "zed the twentieth char".into(),
                squad: String::new(),
                ship: 0,
                freq: 1,
            },
        ),
        (
            5,
            Event::Chat {
                pid: 4,
                kind: chat_type::PUBLIC,
                sound: 0,
                msg: b"hi there".to_vec(),
            },
        ),
        (
            8,
            Event::Chat {
                pid: -1,
                kind: chat_type::ARENA,
                sound: 0,
                msg: b"an arena message".to_vec(),
            },
        ),
        (20, Event::Leave { pid: 4 }),
    ]
}

#[test]
fn record_and_play_back() {
    let mut h = H::new("roundtrip");
    let a = h.player("alpha");
    let b = h.player("bravo");
    h.ship(b, 0);
    h.tick(1);
    let watch = h.cmd(a, "?rec record game1", b);
    assert_eq!(watch, vec!["Starting game recording".to_owned()]);
    assert_eq!(
        h.cmd(a, "?rec", a),
        vec!["A game is being recorded (to 'recordings/game1').".to_owned()]
    );
    let c = h.player("charlie"); // enters while recording
    h.tick(10);
    h.ship(b, 2);
    h.tick(5);
    h.say(b, "hello");
    h.tick(5);
    h.position(b, 8000, 8000);
    h.tick(5);
    let arena = h.arena(a);
    h.zone.fire(&KillAnnounced {
        arena,
        killer: b,
        killed: c,
        points: 25,
        flags: 1,
        green: 0,
    });
    h.tick(200);
    h.say(b, "bye");
    h.tick(1);
    let reply = h.cmd(a, "?rec stop", a);
    let size = std::fs::metadata(h.file("game1")).expect("file").len();
    assert_eq!(
        reply,
        vec![
            "Game recording stopped".to_owned(),
            format!("Stopped recording. The game file is {size} bytes long."),
        ]
    );

    // the header, finished
    let bytes = std::fs::read(h.file("game1")).expect("read");
    let hd = Header::decode(&bytes).expect("header");
    assert_eq!(&hd.magic, format::MAGIC);
    assert_eq!(hd.version, 2);
    assert_eq!(hd.offset, 92);
    assert_eq!(hd.recorder, "alpha");
    assert_eq!(hd.arenaname, "0");
    assert_eq!(hd.specfreq, 8025);
    assert_eq!(hd.mapchecksum, NO_MAP);
    assert_eq!(hd.maxpid, u32::from(c.0.max(b.0).max(a.0)));
    assert!(hd.endtime >= 230);
    // the events: the three players here at the start aren't counted
    let mut r = format::Reader::new(flate2::read::GzDecoder::new(&bytes[92..]));
    let mut evs = Vec::new();
    while let Some((tm, e)) = r.next_event().expect("event") {
        evs.push((tm, e));
    }
    assert_eq!(hd.events as usize, evs.len() - 2);
    let kinds: Vec<&str> = evs
        .iter()
        .map(|(_, e)| match e {
            Event::Enter { .. } => "enter",
            Event::ShipChange { .. } => "ship",
            Event::FreqChange { .. } => "freq",
            Event::Chat { .. } => "chat",
            Event::Pos(_) => "pos",
            Event::Kill { .. } => "kill",
            Event::Leave { .. } => "leave",
            _ => "other",
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "enter", "enter", "enter", "ship", "chat", "pos", "kill", "chat"
        ]
    );
    assert_eq!(evs[0].0, 0);
    assert!(evs.windows(2).all(|w| w[0].0 <= w[1].0));
    assert!(matches!(&evs[2].1, Event::Enter { name, .. } if name == "charlie"));
    assert!(matches!(&evs[4].1, Event::Chat { msg, kind: 2, .. } if msg == b"hello"));

    // play it back for charlie
    let mut pkts = h.cmd_raw(a, "?rec play game1", c);
    let msgs = chats(&pkts);
    assert_eq!(msgs[0], "Starting game playback: game1");
    assert!(
        msgs[1].starts_with("Game recorded in arena 0 by alpha on "),
        "{msgs:?}"
    );
    // humans are held in spectator mode
    assert_eq!(h.ship_of(b), 8);
    h.tick(60);
    pkts.extend(h.take(c));
    let names: Vec<String> = entering(&pkts).into_iter().map(|e| e.1).collect();
    assert_eq!(names, ["~alpha", "~bravo", "~charlie"]);
    let fb = h.find("~bravo").expect("fake bravo");
    let fc = h.find("~charlie").expect("fake charlie");
    assert_eq!(h.ship_of(fb), 2);
    assert!(
        chat_bodies(&pkts).contains(&(chat_type::PUBLIC, fb.0 as i16, "hello".to_owned())),
        "{:?}",
        chat_bodies(&pkts)
    );
    assert_eq!(kills(&pkts), vec![(fb.0 as i16, fc.0 as i16, 25, 1)]);
    let pos = h.zone.players.get(fb).expect("fake").pos;
    assert_eq!((pos.x, pos.y), (8000, 8000));
    assert!(!chats(&pkts).contains(&"bye".to_owned()));
    // the end of the file ends playback
    h.tick(200);
    let pkts = h.take(c);
    assert_eq!(
        chats(&pkts),
        vec!["bye".to_owned(), "Game playback stopped".to_owned()]
    );
    let mut left = leaving(&pkts);
    left.sort();
    assert_eq!(left.len(), 3);
    assert!(h.find("~bravo").is_none());
    // and frees the arena's players
    h.ship(b, 1);
    assert_eq!(h.ship_of(b), 1);
}

#[test]
fn plays_asss_files_of_both_layouts() {
    for (tag, bytes) in [
        ("wide", header(92, NO_MAP).encode()),
        ("narrow", header(88, NO_MAP).encode_32()),
    ] {
        let mut h = H::new(tag);
        let a = h.player("alpha");
        h.fixture("old.game", &bytes, &small_game());
        let mut pkts = h.cmd_raw(a, "?gamerecord play old.game", a);
        assert_eq!(
            chats(&pkts),
            vec![
                "Starting game playback: old.game".to_owned(),
                "Game recorded in arena elsewhere by someone on Tue Nov 14 22:13:20 2023"
                    .to_owned(),
            ],
            "{tag}"
        );
        h.tick(11);
        pkts.extend(h.take(a));
        let pkts: Vec<Vec<u8>> = pkts
            .into_iter()
            .filter(|d| {
                d[0] != s2c::kind::CHAT
                    || !chats(std::slice::from_ref(d))[0].starts_with("Starting")
                        && !chats(std::slice::from_ref(d))[0].starts_with("Game recorded")
            })
            .collect();
        // "~" and the name's first 19 characters
        let fake = h.find("~zed the twentieth c").expect("fake");
        assert_eq!(
            entering(&pkts),
            vec![(fake.0 as i16, "~zed the twentieth c".into())]
        );
        assert_eq!(
            chat_bodies(&pkts),
            vec![
                (chat_type::PUBLIC, fake.0 as i16, "hi there".to_owned()),
                (chat_type::ARENA, -1, "an arena message".to_owned()),
            ]
        );
        h.tick(12);
        let pkts = h.take(a);
        assert_eq!(leaving(&pkts), vec![fake.0 as i16]);
        assert_eq!(chats(&pkts), vec!["Game playback stopped".to_owned()]);
        assert_eq!(
            h.cmd(a, "?rec status", a),
            vec!["No games are being played or recorded.".to_owned()]
        );
    }
}

#[test]
fn refuses_bad_files_and_names() {
    let mut h = H::new("refuse");
    let a = h.player("alpha");
    let err = "There was an error playing the recorded game. Check the server log for details.";
    h.fixture("othermap", &header(92, 12345).encode(), &small_game());
    let mut v1 = header(92, NO_MAP);
    v1.version = 1;
    h.fixture("v1", &v1.encode(), &small_game());
    let mut unfinished = header(92, NO_MAP);
    unfinished.magic = *format::MAGIC_UNFINISHED;
    h.fixture("unfinished", &unfinished.encode(), &small_game());
    std::fs::write(h.file("short"), b"asssgame").expect("write");
    for f in ["othermap", "v1", "unfinished", "short", "missing"] {
        assert_eq!(
            h.cmd(a, &format!("?rec play {f}"), a),
            vec![err.to_owned()],
            "{f}"
        );
    }
    // a name already starting with recordings/ is used as it is
    h.fixture("ok", &header(92, NO_MAP).encode(), &small_game());
    assert_eq!(
        h.cmd(a, "?rec play recordings/ok", a)[0],
        "Starting game playback: recordings/ok"
    );
    h.cmd(a, "?rec stop", a);
    h.tick(2);

    // D1: names that would leave recordings/
    let refused = "Game file names can't start with / or contain .. or a backslash.";
    for cmd in [
        "?rec record ../escape",
        "?rec record a/../../escape",
        "?rec record /tmp/escape",
        "?rec record a\\b",
        "?rec play ../conf/global.conf",
    ] {
        assert_eq!(h.cmd(a, cmd, a), vec![refused.to_owned()], "{cmd}");
    }
    assert!(!h.dir.join("escape").exists());
    // a file name "..x" is fine
    assert_eq!(
        h.cmd(a, "?rec record ..x", a),
        vec!["Starting game recording".to_owned()]
    );
    assert_eq!(
        h.cmd(a, "?rec record again", a),
        vec!["There was an error recording. Check the server log for details.".to_owned()]
    );
    assert_eq!(h.cmd(a, "?rec play ok", a), vec![err.to_owned()]);
    h.cmd(a, "?rec stop", a);
    assert!(h.file("..x").exists());

    assert_eq!(
        h.cmd(a, "?rec record", a),
        vec!["You must specify a filename to record to.".to_owned()]
    );
    assert_eq!(
        h.cmd(a, "?rec play", a),
        vec!["You must specify a filename to play from.".to_owned()]
    );
    assert_eq!(
        h.cmd(a, "?rec stop", a),
        vec!["There's nothing being played or recorded here.".to_owned()]
    );
    assert_eq!(
        h.cmd(a, "?rec pause", a),
        vec!["There is no game being played here.".to_owned()]
    );
}

#[test]
fn pause_resume_stop_and_the_spec_lock() {
    let mut h = H::new("control");
    let a = h.player("alpha");
    let mut game = small_game();
    game[3].0 = 1000; // the leave, late
    let long = Header {
        endtime: 1000,
        ..header(92, NO_MAP)
    };
    h.fixture("long", &long.encode(), &game);
    h.cmd(a, "?rec play long", a);
    h.tick(10);
    let pos = |h: &mut H| -> (f64, bool) {
        let line = h.cmd(a, "?rec", a).remove(0);
        let rest = line
            .strip_prefix("A game is being played (from 'long'), current pos ")
            .unwrap_or_else(|| panic!("{line}"));
        let (n, tail) = rest.split_once('%').expect("%");
        (n.parse().expect("number"), tail == ", paused")
    };
    // the header says the game is 1000 ticks long
    let (p1, paused) = pos(&mut h);
    assert!((1.0..=1.3).contains(&p1) && !paused, "{p1}");
    // the spectator lock
    h.take(a);
    h.ship(a, 1);
    assert_eq!(
        chats(&h.take(a)),
        vec!["Ships are disabled for playback.".to_owned()]
    );
    assert_eq!(h.ship_of(a), 8);
    let mut buf = Vec::new();
    c2s::SetFreq { freq: 3 }.encode(&mut buf);
    h.send(a, &buf);
    assert_eq!(
        chats(&h.take(a)),
        vec!["Teams are locked for playback.".to_owned()]
    );

    assert_eq!(
        h.cmd(a, "?rec pause", a),
        vec!["Game playback paused".to_owned()]
    );
    let (p2, paused) = pos(&mut h);
    assert!(paused);
    h.tick(50);
    // restart isn't a command: it shows the status
    let line = h.cmd(a, "?rec restart", a).remove(0);
    assert_eq!(
        line,
        format!("A game is being played (from 'long'), current pos {p2:.1}%, paused")
    );
    // ?rec play with no file resumes, and the pause doesn't count
    assert_eq!(
        h.cmd(a, "?rec play", a),
        vec!["Game playback resumed".to_owned()]
    );
    h.tick(9);
    let (p3, paused) = pos(&mut h);
    assert!(!paused && p3 > p2 && p3 < p2 + 1.5, "{p2} {p3}");
    // pause twice toggles
    assert_eq!(
        h.cmd(a, "?rec pause", a),
        vec!["Game playback paused".to_owned()]
    );
    assert_eq!(
        h.cmd(a, "?rec pause", a),
        vec!["Game playback resumed".to_owned()]
    );

    let fake = h.find("~zed the twentieth c").expect("fake");
    h.take(a);
    h.say(a, "?rec stop");
    assert_eq!(chats(&h.take(a)), vec!["Stopped playback.".to_owned()]);
    h.tick(1);
    let pkts = h.take(a);
    assert_eq!(leaving(&pkts), vec![fake.0 as i16]);
    assert_eq!(chats(&pkts), vec!["Game playback stopped".to_owned()]);
    h.ship(a, 1);
    assert_eq!(h.ship_of(a), 1);
}

#[test]
fn unload_and_bad_events_end_playback() {
    let mut h = H::new("unload");
    let a = h.player("alpha");
    let mut game = small_game();
    game[3].0 = 1000;
    h.fixture("long", &header(92, NO_MAP).encode(), &game);
    h.cmd(a, "?rec play long", a);
    h.tick(10);
    assert!(h.find("~zed the twentieth c").is_some());
    h.take(a);
    oss_server::module::unload(&mut h.zone, "record").expect("unload");
    h.lo.collect(&mut h.zone);
    assert_eq!(chats(&h.take(a)), vec!["Game playback stopped".to_owned()]);
    assert!(h.find("~zed the twentieth c").is_none());

    // unloading while recording finishes the file
    oss_server::module::load(&mut h.zone, "record").expect("load");
    h.cmd(a, "?rec record cut", a);
    h.tick(3);
    oss_server::module::unload(&mut h.zone, "record").expect("unload");
    let bytes = std::fs::read(h.file("cut")).expect("read");
    assert_eq!(&bytes[..8], format::MAGIC);

    // a pid outside the header's maxpid stops playback
    oss_server::module::load(&mut h.zone, "record").expect("load");
    let mut game = small_game();
    game.insert(1, (2, Event::Leave { pid: 5 }));
    h.fixture("badpid", &header(92, NO_MAP).encode(), &game);
    h.cmd(a, "?rec play badpid", a);
    h.tick(3);
    let pkts = h.take(a);
    assert!(chats(&pkts).contains(&"Game playback stopped".to_owned()));
    assert_eq!(leaving(&pkts).len(), 1);
}
