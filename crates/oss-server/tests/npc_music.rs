//! An NPC's `[music]` (npc 0.40.0, "Music"): its encounter's events sent as
//! music `CUE`s on its pack's `pack_idx` (pack-cues 0.1.0). Each key on its
//! event, a key with no track sending nothing, the audience (the engage's
//! players, and a hit that isn't blocked), death keeping the music, leaving
//! the arena or spectating stopping it and coming back restoring it, `stop`
//! only to listeners, one cue a tick, the pacing, and nothing to a player
//! without the pack or `pack_cues`. No vector covers this, so it is tested
//! here. Every name, pack and map here is invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::cues::{Cue, CueKind, CueOp};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::position::C2SPosition;
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::{npc, pack_archive};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::{TICKS_PER_SECOND, Ticks};
use oss_server::zone::Zone;

/// The NPC pack, whose client half the zone also offers.
const PACK: &str = "yard.npcs";

/// Every track, two phases split at half health, a soft enrage 3 s in.
const MAESTRO: &str = r#"format = 1
id = "maestro"
name = "Maestro"
attitude = "hostile"
[stats]
hp = 10000
ship = 4
radius = 30
[behaviour]
initial = "i"
aggro_radius = 0
states = [ { id = "i", kind = "idle" } ]
[encounter]
trigger = "yard"
reset_after = 2
late_join = "open"
[enrage]
soft_at = 3
hard_at = 6
[[phase]]
id = "one"
until_hp = 0.5
[[phase]]
id = "two"
[music]
engage = "drums"
enrage = "fury"
victory = "fanfare"
phase = ["verse", "chorus"]
"#;

/// Only an engage track, with phases and an enrage that name none, late
/// joiners welcome.
const DRUMMER: &str = r#"format = 1
id = "drummer"
name = "Drummer"
attitude = "hostile"
[stats]
hp = 10000
ship = 4
radius = 30
[behaviour]
initial = "i"
aggro_radius = 0
states = [ { id = "i", kind = "idle" } ]
[encounter]
trigger = "yard"
reset_after = 2
late_join = "open"
[enrage]
soft_at = 3
[[phase]]
id = "one"
until_hp = 0.5
[[phase]]
id = "two"
[music]
engage = "drums"
"#;

/// Only a victory track: no fight track, so never a `stop`.
const HERALD: &str = r#"format = 1
id = "herald"
name = "Herald"
attitude = "hostile"
[stats]
hp = 10000
ship = 4
radius = 30
[behaviour]
initial = "i"
aggro_radius = 0
states = [ { id = "i", kind = "idle" } ]
[encounter]
trigger = "yard"
reset_after = 2
[music]
victory = "fanfare"
"#;

/// An engage track, late joiners locked out.
const WARDEN: &str = r#"format = 1
id = "warden"
name = "Warden"
attitude = "hostile"
[stats]
hp = 10000
ship = 4
radius = 30
[behaviour]
initial = "i"
aggro_radius = 0
states = [ { id = "i", kind = "idle" } ]
[encounter]
trigger = "yard"
reset_after = 2
late_join = "locked"
[music]
engage = "drums"
"#;

/// Four phases, a track each, for the pacing; late joiners welcome.
const QUARTET: &str = r#"format = 1
id = "quartet"
name = "Quartet"
attitude = "hostile"
[stats]
hp = 10000
ship = 4
radius = 30
[behaviour]
initial = "i"
aggro_radius = 0
states = [ { id = "i", kind = "idle" } ]
[encounter]
trigger = "yard"
reset_after = 2
late_join = "open"
[[phase]]
id = "a"
until_hp = 0.8
[[phase]]
id = "b"
until_hp = 0.6
[[phase]]
id = "c"
until_hp = 0.4
[[phase]]
id = "d"
[music]
phase = ["one", "two", "three", "four"]
"#;

/// No engage or phase track: only an enrage, 1 s in.
const FIDDLER: &str = r#"format = 1
id = "fiddler"
name = "Fiddler"
attitude = "hostile"
[stats]
hp = 10000
ship = 4
radius = 30
[behaviour]
initial = "i"
aggro_radius = 0
states = [ { id = "i", kind = "idle" } ]
[encounter]
trigger = "yard"
reset_after = 2
late_join = "open"
[enrage]
soft_at = 1
[music]
enrage = "reel"
"#;

/// Another encounter of the pack, in another place, late joiners welcome.
const DUET: &str = r#"format = 1
id = "duet"
name = "Duet"
attitude = "hostile"
[stats]
hp = 10000
ship = 4
radius = 30
[behaviour]
initial = "i"
aggro_radius = 0
states = [ { id = "i", kind = "idle" } ]
[encounter]
trigger = "court"
reset_after = 2
late_join = "open"
[music]
engage = "duet"
"#;

/// A quest of the pack whose music goes to the whole arena.
const ANTHEM: &str = r#"format = 1
id = "anthem"
name = "Anthem"
repeat = "always"
start = { on = "signal", name = "anthem" }
[[stage]]
id = "s"
on_enter = [ { do = "music", id = "anthem", to = "arena" }, { do = "complete" } ]
"#;

const PLACES: &str = "[circle]\nyard = { x = 8192, y = 8192, r = 500 }\n\
                      court = { x = 3000, y = 3000, r = 500 }\n";

const IN_YARD: (i16, i16) = (8192, 8400);
const FAR: (i16, i16) = (12000, 12000);
const IN_COURT: (i16, i16) = (3000, 3200);

fn archive() -> Vec<u8> {
    pack_archive::build_archive(PACK, "1.0.0", "", &[])
}

fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(data).into()
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A zone whose public arena runs the pack with `spawns`.
fn zone(spawns: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("oss-npc-music-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let mut files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            format!(
                "[Chat]\nMessageReliable = 1\nFloodLimit = 0\n[Packs]\nOptional = {PACK} 1.0.0\n"
            )
            .into(),
        ),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_go = 1\ncmd_npc = 1\nmanagenpcs\n".to_vec(),
        ),
        (
            "arenas/(default)/arena.conf".into(),
            format!("[General]\nMap = yard.lvl\n[Npc]\nPacks = packs/{PACK}\n{spawns}").into(),
        ),
        // an arena with no NPC world
        (
            "arenas/elsewhere/arena.conf".into(),
            b"[General]\nMap = yard.lvl\n".to_vec(),
        ),
        (
            "maps/yard.lvl".into(),
            oss_formats::Level::default().to_bytes(),
        ),
        (format!("packs/{PACK}-1.0.0.zip"), archive()),
        (format!("packs/{PACK}/server/places.toml"), PLACES.into()),
        (
            format!("packs/{PACK}/server/quests/anthem.quest.toml"),
            ANTHEM.into(),
        ),
    ];
    for (id, text) in [
        ("maestro", MAESTRO),
        ("drummer", DRUMMER),
        ("herald", HERALD),
        ("warden", WARDEN),
        ("quartet", QUARTET),
        ("duet", DUET),
        ("fiddler", FIDDLER),
    ] {
        files.push((
            format!("packs/{PACK}/server/npcs/{id}.npc.toml"),
            text.into(),
        ));
    }
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

/// What a test client sends: `CAPS` (unless classic) holding the pack when
/// `pack`, offering `pack_cues` when `cues`.
#[derive(Clone, Copy)]
struct Client {
    pack: bool,
    cues: bool,
}

const FULL: Client = Client {
    pack: true,
    cues: true,
};

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    /// Where each player is kept, for [`H::run`].
    at: Vec<(PlayerId, (i16, i16))>,
    _dir: TempDir,
}

impl H {
    fn new(spawns: &str) -> Self {
        let dir = zone(spawns);
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "lua", "fake", "npc"]);
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        let mut h = Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            at: Vec::new(),
            _dir: dir,
        };
        h.tick(2);
        h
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

    fn arena(&self) -> ArenaId {
        self.zone.arenas.ids().into_iter().next().expect("an arena")
    }

    /// Logs in as `c` says, enters the public arena in a ship and is kept
    /// at (`x`, `y`).
    fn join(&mut self, name: &str, c: Client, at: (i16, i16)) -> PlayerId {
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
        self.send(p, &buf);
        self.tick(10);
        let f = Frame::control(Message::Caps(Caps {
            ext_protocol: 1,
            api_version: 1,
            caps: Capabilities {
                pack_cues: c.cues,
                ..Capabilities::default()
            },
            packs: if c.pack {
                vec![PackEntry {
                    id: PACK.into(),
                    version: [1, 0, 0],
                    sha256: sha256(&archive()),
                }]
            } else {
                Vec::new()
            },
        }));
        self.send(p, &f.encode(Via::DATAGRAM).expect("encode"));
        self.tick(2);
        self.go(p, "");
        self.at.push((p, at));
        self.move_to(p, at);
        self.tick(2);
        p
    }

    /// `p` enters arena `name` (the public one when empty) in a ship.
    fn go(&mut self, p: PlayerId, name: &str) {
        self.ask_go(p, name);
        self.tick(20);
    }

    /// `p` asks to go to arena `name`, with no tick after.
    fn ask_go(&mut self, p: PlayerId, name: &str) {
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: if name.is_empty() { -1 } else { -3 },
            arena: FixedStr::new(name.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
    }

    fn move_to(&mut self, p: PlayerId, (x, y): (i16, i16)) {
        let mut buf = Vec::new();
        C2SPosition {
            x,
            y,
            time: self.t as u32,
            energy: 1000,
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
    }

    /// Keeps `p` at `at` from now on.
    fn keep(&mut self, p: PlayerId, at: (i16, i16)) {
        self.at.retain(|(q, _)| *q != p);
        self.at.push((p, at));
        self.move_to(p, at);
    }

    /// Ticks `n` times, each player kept where it is.
    fn run(&mut self, n: u64) {
        for i in 0..n {
            if i % 10 == 0 {
                for (p, at) in self.at.clone() {
                    self.move_to(p, at);
                }
            }
            self.tick(1);
        }
    }

    /// Ticks to the start of the next whole second.
    fn next_second(&mut self) {
        let left = TICKS_PER_SECOND - self.t % TICKS_PER_SECOND;
        self.run(left);
    }

    /// `p` asks for ship `ship` (8: spectator).
    fn ship(&mut self, p: PlayerId, ship: u8) {
        let mut buf = Vec::new();
        c2s::SetShip { ship }.encode(&mut buf);
        self.send(p, &buf);
        self.tick(2);
    }

    /// `p` dies, killed by the fake player `by`.
    fn die(&mut self, p: PlayerId, by: PlayerId) {
        let mut buf = Vec::new();
        c2s::Death {
            killer: by.0 as i16,
            bounty: 0,
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(2);
    }

    /// The fake player that is the body of the NPC named `name`.
    fn body(&self, name: &str) -> PlayerId {
        self.zone
            .players
            .iter()
            .find(|p| p.kind == ClientKind::Fake && p.name == name)
            .map(|p| p.id)
            .expect("the NPC's body")
    }

    /// A shot of `p`'s landing on NPC 0, as the weapon tap reports it.
    fn hit(&mut self, p: PlayerId, damage: i64) {
        self.hit_npc(0, p, damage);
    }

    /// A shot of `p`'s landing on NPC `n`.
    fn hit_npc(&mut self, n: usize, p: PlayerId, damage: i64) {
        let a = self.arena();
        self.hit_in(a, n, p, damage);
    }

    /// A shot of `p`'s landing on NPC `n` of arena `a`, for when there is
    /// more than one arena and [`H::arena`] may name another.
    fn hit_in(&mut self, a: ArenaId, n: usize, p: PlayerId, damage: i64) {
        npc::with(&self.zone, |w| {
            w.arenas
                .get_mut(&a)
                .expect("a world")
                .world
                .run(|eng| eng.hit(n, i64::from(p.0), None, "bullet", damage))
        })
        .expect("loaded");
    }

    /// `p` says `text` (a command, say).
    fn say(&mut self, p: PlayerId, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(oss_proto::s2c::ChatBody {
            kind: oss_proto::common::chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(2);
    }

    /// `p` leaves the zone.
    fn leave_zone(&mut self, p: PlayerId) {
        core_mod::kick(&mut self.zone, p);
        self.at.retain(|(q, _)| *q != p);
        self.tick(20);
    }

    /// Starts the pack's `anthem` quest for `p`.
    fn anthem(&mut self, p: PlayerId) {
        let a = self.arena();
        npc::quest::fire(
            &mut self.zone,
            a,
            oss_npc::quest::Trigger::StartQuest {
                pid: i64::from(p.0),
                quest: "anthem".into(),
            },
        );
        self.tick(1);
    }

    /// The music `CUE`s sent to `p` since the last call: `(op, name)`.
    fn cues(&mut self, p: PlayerId) -> Vec<(CueOp, String)> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&ext::TYPE))
            .filter_map(
                |(d, _)| match Frame::decode(&d, Via::DATAGRAM).ok()?.message {
                    Message::Cue(Cue {
                        kind: CueKind::Music,
                        op,
                        name,
                        ..
                    }) => Some((op, name)),
                    _ => None,
                },
            )
            .collect()
    }

    /// Clears what was sent to each of `ps`.
    fn clear(&mut self, ps: &[PlayerId]) {
        for &p in ps {
            self.lo.take(p);
        }
    }
}

fn lp(name: &str) -> (CueOp, String) {
    (CueOp::Loop, name.into())
}

fn play(name: &str) -> (CueOp, String) {
    (CueOp::Play, name.into())
}

fn stop() -> (CueOp, String) {
    (CueOp::Stop, String::new())
}

#[test]
fn each_key_plays_on_its_event_and_the_engage_s_tick_sends_phase_1_s_track() {
    let mut h = H::new("Spawn1 = maestro 8192 8192\n");
    let no_pack = h.join(
        "Bo",
        Client {
            pack: false,
            cues: true,
        },
        FAR,
    );
    let no_cues = h.join(
        "Cy",
        Client {
            pack: true,
            cues: false,
        },
        FAR,
    );
    let ann = h.join("Ann", FULL, FAR);
    h.run(30);
    h.clear(&[ann, no_pack, no_cues]);

    // the engage enters phase 1 in the same tick: phase 1's track alone
    h.keep(ann, IN_YARD);
    h.run(50);
    assert_eq!(h.cues(ann), vec![lp("verse")]);

    h.hit(ann, 6000);
    h.run(20);
    assert_eq!(h.cues(ann), vec![lp("chorus")], "phase 2");

    h.run(300);
    assert_eq!(h.cues(ann), vec![lp("fury")], "the soft enrage");
    h.run(300);
    assert_eq!(h.cues(ann), vec![], "the hard enrage sends nothing new");

    h.hit(ann, 10000);
    h.run(20);
    assert_eq!(h.cues(ann), vec![play("fanfare")], "the defeat");

    assert_eq!(h.cues(no_pack), vec![], "doesn't hold the pack");
    assert_eq!(h.cues(no_cues), vec![], "not granted pack_cues");
}

#[test]
fn a_key_with_no_track_sends_nothing_and_a_defeat_with_no_victory_sends_stop() {
    let mut h = H::new("Spawn1 = drummer 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    h.run(50);
    assert_eq!(
        h.cues(ann),
        vec![lp("drums")],
        "the engage; phase 1 has none"
    );
    h.hit(ann, 6000);
    h.run(350);
    assert_eq!(h.cues(ann), vec![], "phase 2 and the enrage have none");
    h.hit(ann, 10000);
    h.run(20);
    assert_eq!(h.cues(ann), vec![stop()]);
}

#[test]
fn an_npc_with_no_fight_track_never_sends_stop_and_its_victory_still_plays() {
    let mut h = H::new("Spawn1 = herald 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    h.run(50);
    assert_eq!(h.cues(ann), vec![], "no engage track");
    // out of the yard for its 2 s reset_after
    h.keep(ann, FAR);
    h.run(300);
    assert_eq!(h.cues(ann), vec![], "its reset: no listeners, no stop");
    h.keep(ann, IN_YARD);
    h.run(50);
    h.hit(ann, 10000);
    h.run(20);
    assert_eq!(h.cues(ann), vec![play("fanfare")]);
}

#[test]
fn an_accepted_hit_joins_the_audience_and_a_stop_goes_only_to_listeners() {
    let mut h = H::new("Spawn1 = drummer 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    let bo = h.join("Bo", FULL, FAR);
    let cy = h.join("Cy", FULL, FAR);
    h.run(50);
    assert_eq!(h.cues(ann), vec![lp("drums")]);
    assert_eq!(h.cues(bo), vec![], "not in the engage");

    h.hit(bo, 10);
    h.run(5);
    assert_eq!(h.cues(bo), vec![lp("drums")], "joined by a hit: the loop");

    // the reset: stop to its two listeners, not to Cy
    h.keep(ann, FAR);
    h.run(300);
    assert_eq!(h.cues(ann), vec![stop()]);
    assert_eq!(h.cues(bo), vec![stop()]);
    assert_eq!(h.cues(cy), vec![], "never a listener");
}

#[test]
fn a_blocked_hit_does_not_join() {
    let mut h = H::new("Spawn1 = warden 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    let bo = h.join("Bo", FULL, FAR);
    h.run(50);
    assert_eq!(h.cues(ann), vec![lp("drums")]);
    h.hit(bo, 10);
    h.run(5);
    assert_eq!(h.cues(bo), vec![], "locked out: blocked");
}

#[test]
fn death_keeps_the_music_spectating_or_leaving_stops_it_and_coming_back_restores_it() {
    let mut h = H::new("Spawn1 = drummer 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    let bo = h.join("Bo", FULL, IN_YARD);
    h.run(50);
    // Bo came after the engage: a hit makes him one of its audience
    h.hit(bo, 10);
    h.run(5);
    assert_eq!(h.cues(bo), vec![lp("drums")]);
    h.clear(&[ann]);

    let body = h.body("Drummer");
    h.die(bo, body);
    h.run(600);
    assert_eq!(h.cues(bo), vec![], "a death keeps the music");

    h.next_second();
    h.ship(bo, 8);
    h.run(5);
    assert_eq!(h.cues(bo), vec![stop()], "spectating");
    h.ship(bo, 0);
    h.keep(bo, IN_YARD);
    h.run(5);
    assert_eq!(h.cues(bo), vec![lp("drums")], "back in a ship");

    // the same second: the pace is full, so leaving's stop waits, and is
    // sent in an arena with no NPC world
    h.go(bo, "elsewhere");
    h.run(5);
    assert_eq!(h.cues(bo), vec![], "waits for the pace");
    h.next_second();
    h.run(1);
    assert_eq!(h.cues(bo), vec![stop()], "leaving the arena");
    h.next_second();
    h.go(bo, "");
    h.keep(bo, IN_YARD);
    h.run(5);
    assert_eq!(h.cues(bo), vec![lp("drums")], "back in the arena");
    assert_eq!(h.cues(ann), vec![], "Ann stayed: nothing new");
}

#[test]
fn two_cues_a_second_and_the_latest_waiting_one_after() {
    let mut h = H::new("Spawn1 = quartet 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    h.run(50);
    assert_eq!(h.cues(ann), vec![lp("one")]);

    // phases 2, 3 and 4 in one second: two go, the third waits
    h.next_second();
    for _ in 0..3 {
        h.hit(ann, 2000);
        h.run(2);
    }
    assert_eq!(h.cues(ann), vec![lp("two"), lp("three")]);
    h.next_second();
    h.run(1);
    assert_eq!(h.cues(ann), vec![lp("four")], "the latest waiting one");
}

#[test]
fn a_defeat_drops_a_loop_still_waiting() {
    let mut h = H::new("Spawn1 = quartet 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    h.run(50);
    h.cues(ann);
    h.next_second();
    for _ in 0..3 {
        h.hit(ann, 2000);
        h.run(2);
    }
    assert_eq!(h.cues(ann), vec![lp("two"), lp("three")]);
    // "four" waits; the defeat drops it and, with no victory track, stops
    h.hit(ann, 10000);
    h.run(2);
    h.next_second();
    h.run(1);
    assert_eq!(h.cues(ann), vec![stop()]);
}

#[test]
fn spectating_drops_a_loop_still_waiting() {
    let mut h = H::new("Spawn1 = quartet 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    let bo = h.join("Bo", FULL, IN_YARD);
    h.run(50);
    h.hit(bo, 10);
    h.run(5);
    h.clear(&[ann, bo]);
    h.next_second();
    for _ in 0..3 {
        h.hit(ann, 2000);
        h.run(2);
    }
    assert_eq!(h.cues(bo), vec![lp("two"), lp("three")]);
    h.ship(bo, 8);
    h.next_second();
    h.run(1);
    assert_eq!(h.cues(bo), vec![stop()], "not the waiting loop");
}

/// A quest's `music` replaces the encounter's loop, so its player is no
/// longer a listener; a loop of the encounter still waiting for them is
/// dropped when they spectate, and no `stop` is sent.
#[test]
fn a_quest_s_music_ends_listening_and_spectating_drops_a_waiting_loop_unheard() {
    let mut h = H::new("Spawn1 = quartet 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    let bo = h.join("Bo", FULL, IN_YARD);
    h.run(50);
    h.hit(bo, 10);
    h.run(5);
    assert_eq!(h.cues(bo), vec![lp("one")], "joined by a hit");
    h.cues(ann);

    // two quest cues fill the second's pace and replace the loop
    h.next_second();
    h.anthem(ann);
    h.anthem(ann);
    assert_eq!(h.cues(bo), vec![play("anthem"), play("anthem")]);
    // phase 2's loop waits for the pace
    h.hit(ann, 2000);
    h.run(2);
    assert_eq!(h.cues(bo), vec![], "waiting");
    h.ship(bo, 8);
    h.next_second();
    h.run(1);
    assert_eq!(
        h.cues(bo),
        vec![],
        "the waiting loop dropped; no listener, no stop"
    );
    assert_eq!(h.cues(ann), vec![play("anthem"), play("anthem"), lp("two")]);
}

/// A player who left the zone is forgotten: one given their id later, in
/// the arena in a ship, is no one's audience.
#[test]
fn a_player_given_a_leaver_s_id_is_sent_nothing() {
    let mut h = H::new("Spawn1 = drummer 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    let bo = h.join("Bo", FULL, IN_YARD);
    h.run(50);
    h.hit(bo, 10);
    h.run(5);
    assert_eq!(h.cues(bo), vec![lp("drums")]);
    h.leave_zone(bo);
    assert_eq!(h.cues(bo), vec![stop()], "leaving, a listener");
    let di = h.join("Di", FULL, IN_YARD);
    assert_eq!(di, bo, "the freed id is given again");
    h.run(50);
    assert_eq!(h.cues(di), vec![], "not the engage's, no hit");
    h.hit(ann, 10000);
    h.run(20);
    assert_eq!(h.cues(di), vec![], "nor the defeat's stop");
}

#[test]
fn a_despawn_stops_its_listeners_and_ends_the_encounter() {
    let mut h = H::new("Spawn1 = drummer 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    h.run(50);
    assert_eq!(h.cues(ann), vec![lp("drums")]);
    h.next_second();
    h.say(ann, "?npc despawn 0");
    h.run(5);
    assert_eq!(h.cues(ann), vec![stop()]);
    // nothing left to restore
    h.ship(ann, 8);
    h.ship(ann, 0);
    h.keep(ann, IN_YARD);
    h.run(20);
    assert_eq!(h.cues(ann), vec![]);
}

#[test]
fn a_dropped_world_drops_a_waiting_loop_and_its_stop_still_goes() {
    let mut h = H::new("Spawn1 = quartet 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    h.run(50);
    h.cues(ann);
    h.next_second();
    for _ in 0..3 {
        h.hit(ann, 2000);
        h.run(2);
    }
    assert_eq!(h.cues(ann), vec![lp("two"), lp("three")], "four waits");
    let a = h.arena();
    let mut npcs = npc::take(&h.zone).expect("loaded");
    let mut st = npcs.arenas.remove(&a).expect("a world");
    npc::world::end_all(&mut h.zone, &mut st);
    npc::put(&mut h.zone, npcs);
    h.next_second();
    h.run(1);
    let got = h.cues(ann);
    assert_eq!(got.first(), Some(&stop()), "{got:?}");
    assert!(!got.contains(&lp("four")), "{got:?}");
}

/// Encounter A (the quartet) ends while a newer loop of the pack, from
/// encounter B (the duet), is due (`same_tick`) or waiting for Ann: A's
/// `stop` is skipped, and B's loop is heard.
fn an_older_encounter_s_stop_gives_way(same_tick: bool) {
    let mut h = H::new("Spawn1 = quartet 8192 8192\nSpawn2 = duet 3000 3000\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    let bo = h.join("Bo", FULL, IN_COURT);
    h.run(50);
    assert_eq!(h.cues(ann), vec![lp("one")]);
    assert_eq!(h.cues(bo), vec![lp("duet")]);
    h.next_second();
    for _ in 0..2 {
        h.hit(ann, 2000);
        h.run(2);
    }
    assert_eq!(
        h.cues(ann),
        vec![lp("two"), lp("three")],
        "the pace is full"
    );
    // Ann joins B: its loop is newer than A's
    h.hit_npc(1, ann, 10);
    if !same_tick {
        h.run(2);
    }
    h.hit(ann, 10000);
    h.run(2);
    assert_eq!(h.cues(ann), vec![], "B's loop waits");
    h.next_second();
    h.run(1);
    assert_eq!(h.cues(ann), vec![lp("duet")], "not A's stop");
}

#[test]
fn an_older_encounter_s_stop_gives_way_to_a_newer_loop_due() {
    an_older_encounter_s_stop_gives_way(true);
}

#[test]
fn an_older_encounter_s_stop_gives_way_to_a_newer_loop_waiting() {
    an_older_encounter_s_stop_gives_way(false);
}

/// Only a listener when they went is sent the loop back: not one whose
/// loop a quest's music replaced, and of two encounters of the pack, only
/// the one they last heard.
#[test]
fn coming_back_restores_only_the_loop_they_were_hearing() {
    let mut h = H::new("Spawn1 = quartet 8192 8192\nSpawn2 = duet 3000 3000\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    let bo = h.join("Bo", FULL, IN_COURT);
    let cy = h.join("Cy", FULL, IN_YARD);
    h.run(50);
    h.hit(cy, 10);
    h.run(5);
    assert_eq!(h.cues(ann), vec![lp("one")]);
    assert_eq!(h.cues(cy), vec![lp("one")]);
    h.cues(bo);
    // a quest's music (to the whole arena) replaces their loops
    h.next_second();
    h.anthem(cy);
    assert_eq!(h.cues(cy), vec![play("anthem")]);
    assert_eq!(h.cues(ann), vec![play("anthem")]);
    h.cues(bo);
    // Ann joins B too: its loop is hers now
    h.hit_npc(1, ann, 10);
    h.run(5);
    assert_eq!(h.cues(ann), vec![lp("duet")]);

    h.next_second();
    h.ship(ann, 8);
    h.ship(cy, 8);
    h.run(2);
    assert_eq!(h.cues(ann), vec![stop()], "B's listener");
    assert_eq!(h.cues(cy), vec![], "no one's listener");
    h.ship(ann, 0);
    h.ship(cy, 0);
    h.keep(ann, IN_YARD);
    h.keep(cy, IN_YARD);
    h.run(5);
    assert_eq!(h.cues(ann), vec![lp("duet")], "B's loop alone");
    assert_eq!(h.cues(cy), vec![], "nothing back");
}

/// How B's waiting loop is dropped before it is sent.
#[derive(Clone, Copy)]
enum Dropped {
    /// The world goes (`end_all`).
    World,
    /// Ann spectates.
    Spectate,
}

/// Encounter A (the quartet, the lower NPC index) ends while B's newer loop
/// waits for Ann, so A's `stop` gives way; then B's loop is dropped before
/// it is sent. Ann would hear A's loop on, so A's `stop` goes after all.
fn a_stop_that_gave_way_goes_when_the_newer_loop_is_dropped(how: Dropped) {
    let mut h = H::new("Spawn1 = quartet 8192 8192\nSpawn2 = duet 3000 3000\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    let bo = h.join("Bo", FULL, IN_COURT);
    h.run(50);
    assert_eq!(h.cues(ann), vec![lp("one")]);
    h.cues(bo);
    h.next_second();
    for _ in 0..2 {
        h.hit(ann, 2000);
        h.run(2);
    }
    assert_eq!(
        h.cues(ann),
        vec![lp("two"), lp("three")],
        "the pace is full"
    );
    h.hit_npc(1, ann, 10);
    h.run(2);
    h.hit(ann, 10000);
    h.run(2);
    assert_eq!(h.cues(ann), vec![], "A's stop gave way to B's waiting loop");
    match how {
        Dropped::World => {
            let a = h.arena();
            let mut npcs = npc::take(&h.zone).expect("loaded");
            let mut st = npcs.arenas.remove(&a).expect("a world");
            npc::world::end_all(&mut h.zone, &mut st);
            npc::put(&mut h.zone, npcs);
        }
        Dropped::Spectate => h.ship(ann, 8),
    }
    h.next_second();
    h.run(1);
    let got = h.cues(ann);
    assert_eq!(got.first(), Some(&stop()), "{got:?}");
    assert!(!got.contains(&lp("duet")), "{got:?}");
}

#[test]
fn a_stop_that_gave_way_goes_when_the_world_drops_the_newer_loop() {
    a_stop_that_gave_way_goes_when_the_newer_loop_is_dropped(Dropped::World);
}

#[test]
fn a_stop_that_gave_way_goes_when_spectating_drops_the_newer_loop() {
    a_stop_that_gave_way_goes_when_the_newer_loop_is_dropped(Dropped::Spectate);
}

/// A quest's music that reaches a listener while they are away replaces the
/// NPC's loop for them: coming back restores nothing.
#[test]
fn a_quest_s_music_while_away_means_no_loop_back() {
    let mut h = H::new("Spawn1 = drummer 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    let bo = h.join("Bo", FULL, IN_YARD);
    h.run(50);
    h.hit(bo, 10);
    h.run(5);
    assert_eq!(h.cues(bo), vec![lp("drums")]);
    h.cues(ann);
    h.next_second();
    h.ship(bo, 8);
    h.run(2);
    assert_eq!(h.cues(bo), vec![stop()], "spectating");
    h.anthem(ann);
    assert_eq!(h.cues(bo), vec![play("anthem")], "reaches the spectator");
    h.next_second();
    h.ship(bo, 0);
    h.keep(bo, IN_YARD);
    h.run(5);
    assert_eq!(h.cues(bo), vec![], "the quest's track plays on");
}

/// A player's leaving the zone seen while the worlds are taken is applied
/// when they are put back: the player is no one's audience, so spectating
/// sends no `stop`.
#[test]
fn a_zone_leaver_seen_while_the_worlds_are_taken_is_forgotten_when_they_are_back() {
    let mut h = H::new("Spawn1 = drummer 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    let bo = h.join("Bo", FULL, IN_YARD);
    h.run(50);
    h.hit(bo, 10);
    h.run(5);
    assert_eq!(h.cues(bo), vec![lp("drums")]);
    h.cues(ann);
    let taken = npc::take(&h.zone).expect("loaded");
    // as a handler running during a tick reports it
    h.zone.fire(&core_mod::PlayerAction {
        player: bo,
        action: core_mod::Action::Disconnect,
        arena: None,
    });
    npc::put(&mut h.zone, taken);
    h.next_second();
    h.ship(bo, 8);
    h.run(5);
    assert_eq!(h.cues(bo), vec![], "forgotten: not a listener of anything");
}

/// A quest's music, then a newer loop of the encounter that the pace leaves
/// waiting: that loop replaced the quest's track, so after spectating and
/// coming back the loop is given back (#686).
#[test]
fn a_loop_newer_than_a_quest_s_music_comes_back_after_spectating() {
    let mut h = H::new("Spawn1 = quartet 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    h.run(50);
    assert_eq!(h.cues(ann), vec![lp("one")]);
    h.next_second();
    h.hit(ann, 2000);
    h.run(2);
    h.anthem(ann);
    assert_eq!(
        h.cues(ann),
        vec![lp("two"), play("anthem")],
        "the pace is full"
    );
    h.hit(ann, 2000);
    h.run(2);
    assert_eq!(h.cues(ann), vec![], "the newer loop waits");
    h.ship(ann, 8);
    h.run(2);
    h.next_second();
    h.run(2);
    assert_eq!(h.cues(ann), vec![], "away: the waiting loop is dropped");
    h.ship(ann, 0);
    h.keep(ann, IN_YARD);
    h.run(5);
    assert_eq!(h.cues(ann), vec![lp("three")], "the loop comes back");
}

/// How Ann goes away in the tick the quartet's loop becomes due.
#[derive(Clone, Copy)]
enum Away {
    Spectate,
    Leave,
}

/// Ann hears the duet (encounter B) and is in the quartet's audience (A).
/// In one tick Bo defeats the duet, whose `stop` gives way to A's new loop
/// due for Ann, and Ann goes away, which drops that due loop. Ann would hear
/// the duet's loop on, so its `stop` goes (#686).
fn a_stop_that_gave_way_to_a_due_loop_goes_when_going_away_drops_it(how: Away) {
    let mut h = H::new("Spawn1 = quartet 8192 8192\nSpawn2 = duet 3000 3000\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    let bo = h.join("Bo", FULL, IN_COURT);
    let cy = h.join("Cy", FULL, IN_YARD);
    h.run(50);
    assert_eq!(h.cues(ann), vec![lp("one")]);
    h.clear(&[bo, cy]);
    h.next_second();
    h.hit_npc(1, ann, 10);
    h.run(2);
    assert_eq!(h.cues(ann), vec![lp("duet")], "Ann joins the duet");
    h.next_second();
    // one tick: the quartet's next phase, the duet's defeat, Ann away
    let yard = h.arena();
    match how {
        Away::Spectate => {
            h.hit_npc(0, cy, 2000);
            h.hit_npc(1, bo, 10000);
            h.ship(ann, 8);
        }
        Away::Leave => {
            // the arena is left a few ticks after the ask, after that
            // tick's NPC step: the hits go in the next tick's step, the
            // first that sees Ann gone
            h.ask_go(ann, "elsewhere");
            for _ in 0..20 {
                if h.zone.players.get(ann).and_then(|p| p.arena) != Some(yard) {
                    break;
                }
                h.tick(1);
            }
            assert_ne!(h.zone.players.get(ann).and_then(|p| p.arena), Some(yard));
            h.hit_in(yard, 0, cy, 2000);
            h.hit_in(yard, 1, bo, 10000);
            h.tick(2);
        }
    }
    h.next_second();
    h.run(2);
    let got = h.cues(ann);
    assert_eq!(got, vec![stop()], "the duet's stop goes, and no loop");
}

#[test]
fn a_stop_that_gave_way_to_a_due_loop_goes_when_spectating_drops_it() {
    a_stop_that_gave_way_to_a_due_loop_goes_when_going_away_drops_it(Away::Spectate);
}

#[test]
fn a_stop_that_gave_way_to_a_due_loop_goes_when_leaving_drops_it() {
    a_stop_that_gave_way_to_a_due_loop_goes_when_going_away_drops_it(Away::Leave);
}

/// Ann hears the quartet (encounter A, the lower NPC index, so its end is
/// handled first). In one NPC step Ann joins the duet, whose loop becomes
/// due for her; the quartet is defeated (no victory track), and its `stop`
/// gives way to that loop; and the duet is defeated too (no victory track),
/// which drops the loop. Ann would hear the quartet's loop on, so its `stop`
/// goes (#686).
#[test]
fn a_stop_that_gave_way_to_a_due_loop_goes_when_a_defeat_drops_it() {
    let mut h = H::new("Spawn1 = quartet 8192 8192\nSpawn2 = duet 3000 3000\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    let bo = h.join("Bo", FULL, IN_COURT);
    let cy = h.join("Cy", FULL, IN_YARD);
    h.run(50);
    assert_eq!(h.cues(ann), vec![lp("one")], "Ann hears the quartet");
    h.clear(&[bo, cy]);
    h.next_second();
    // one step: Ann joins the duet, then both encounters end
    h.hit_npc(1, ann, 10);
    h.hit_npc(0, cy, 10000);
    h.hit_npc(1, bo, 10000);
    h.run(2);
    h.next_second();
    h.run(2);
    assert_eq!(
        h.cues(ann),
        vec![stop()],
        "the quartet's stop goes, and no loop"
    );
}

/// `?npc reset` with Ann and Bo in the yard: the old encounter (Ann's) ends
/// and a new one engages in the same step, with both in its audience. Bo,
/// who was not in the old one, gets the engage loop; Ann gets no `stop` in
/// its place, and the loop again (#686).
#[test]
fn a_reset_that_engages_again_sends_the_new_audience_its_loop() {
    let mut h = H::new("Spawn1 = drummer 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    h.run(50);
    assert_eq!(h.cues(ann), vec![lp("drums")]);
    let bo = h.join("Bo", FULL, IN_YARD);
    h.run(20);
    assert_eq!(
        h.cues(bo),
        vec![],
        "in the yard after the engage: not yet a listener"
    );
    h.next_second();
    h.say(ann, "?npc reset 0");
    h.run(20);
    assert_eq!(h.cues(bo), vec![lp("drums")], "the new engage's loop");
    assert_eq!(h.cues(ann), vec![lp("drums")], "no stop, the new loop");
}

/// `?npc reset` of the fiddler, enraged, with Ann in the yard: the new
/// encounter engages in the same step with Ann, but has no loop until its
/// enrage, so the old encounter's `stop` goes to her; the enrage loop
/// must not play on into the fresh fight (#686).
#[test]
fn a_reset_that_engages_again_with_no_loop_yet_sends_stop() {
    let mut h = H::new("Spawn1 = fiddler 8192 8192\n");
    let ann = h.join("Ann", FULL, IN_YARD);
    h.run(50);
    assert_eq!(h.cues(ann), vec![], "no engage track");
    h.run(150);
    assert_eq!(h.cues(ann), vec![lp("reel")], "the enrage");
    h.next_second();
    h.say(ann, "?npc reset 0");
    h.run(20);
    assert_eq!(h.cues(ann), vec![stop()], "the fresh fight has no loop yet");
}
