//! A quest's `music` action is a `CUE` (pack-cues 0.1.0, npc 0.37.2): a
//! `play` of kind `music` on the `pack_idx` of the pack whose quest file it
//! is in, to the players `to` names who hold that pack and were granted
//! `pack_cues`, at most two a second to a player for one pack. Others hear
//! nothing. `pack_cues` is granted to a client that offers it.
//! Every name, pack and map here is invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::ext::cues::{Cue, CueKind, CueOp};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::position::C2SPosition;
use oss_proto::wire::FixedStr;
use oss_proto::{
    Packet,
    c2s::{self, GoArena, Login},
};

use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::{npc, pack_archive};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

/// The arena's world pack.
const ALPHA: &str = "alpha.npcs";
/// The arena's second pack.
const BETA: &str = "beta.npcs";

/// Zone ticks in a second.
const TICKS: u64 = oss_server::time::TICKS_PER_SECOND;

/// The world pack's quest: its music to the attempt's own players.
const ANTHEM: &str = r#"format = 1
id = "anthem"
name = "Anthem"
repeat = "always"
start = { on = "signal", name = "anthem" }
[[stage]]
id = "s"
on_enter = [ { do = "music", id = "anthem" }, { do = "complete" } ]
"#;

/// The second pack's quest: its music to the whole arena.
const CHORUS: &str = r#"format = 1
id = "chorus"
name = "Chorus"
repeat = "always"
start = { on = "signal", name = "chorus" }
[[stage]]
id = "s"
on_enter = [ { do = "music", id = "chorus-2", to = "arena" }, { do = "complete" } ]
"#;

/// An NPC of the world pack, so the arena has a world.
const HERALD: &str = r#"format = 1
id = "herald"
name = "Herald"
attitude = "friendly"
[stats]
hp = 500
ship = 2
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
"#;

/// The client half each pack serves, as an optional pack.
fn archive(id: &str) -> Vec<u8> {
    pack_archive::build_archive(id, "1.0.0", "", &[])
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

/// A zone whose arena `hall` runs both NPC packs, the world pack first, and
/// which offers both packs' client halves.
fn zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-npc-cue-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            format!(
                "[Chat]\nMessageReliable = 1\nFloodLimit = 0\n\
                 [Packs]\nOptional = {ALPHA} 1.0.0, {BETA} 1.0.0\n"
            )
            .into(),
        ),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_go = 1\n".to_vec(),
        ),
        (
            "maps/hall.lvl".into(),
            oss_formats::Level::default().to_bytes(),
        ),
        (format!("packs/{ALPHA}-1.0.0.zip"), archive(ALPHA)),
        (format!("packs/{BETA}-1.0.0.zip"), archive(BETA)),
        (
            format!("packs/{ALPHA}/server/npcs/herald.npc.toml"),
            HERALD.into(),
        ),
        (
            format!("packs/{ALPHA}/server/quests/anthem.quest.toml"),
            ANTHEM.into(),
        ),
        (
            format!("packs/{BETA}/server/quests/chorus.quest.toml"),
            CHORUS.into(),
        ),
        (
            "arenas/hall/arena.conf".into(),
            format!(
                "[General]\nMap = hall.lvl\n[Npc]\nPacks = packs/{ALPHA} packs/{BETA}\n\
                 Spawn1 = herald 8100 8100\n"
            )
            .into(),
        ),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

/// What a test client sends: nothing (a classic client), or `CAPS` holding
/// `packs`, offering `pack_cues` when `cues`.
struct Client {
    caps: bool,
    cues: bool,
    packs: &'static [&'static str],
}

const CLASSIC: Client = Client {
    caps: false,
    cues: false,
    packs: &[],
};

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    _dir: TempDir,
}

impl H {
    fn new() -> Self {
        let dir = zone();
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

    /// Logs `name` in as `c` says and enters `hall` in a ship. Gives the
    /// player and the frames it was sent on the way (its `CAPS_ACK` among
    /// them).
    fn join(&mut self, name: &str, c: &Client) -> (PlayerId, Vec<Frame>) {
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
        if c.caps {
            let f = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities {
                    pack_cues: c.cues,
                    ..Capabilities::default()
                },
                packs: c
                    .packs
                    .iter()
                    .map(|id| PackEntry {
                        id: (*id).into(),
                        version: [1, 0, 0],
                        sha256: sha256(&archive(id)),
                    })
                    .collect(),
            }));
            self.send(p, &f.encode(Via::DATAGRAM).expect("encode"));
            self.tick(2);
        }
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: -3,
            arena: FixedStr::new(b"hall"),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(20);
        assert!(npc::has_world(&self.zone, self.arena_of(p)), "hall");
        let mut buf = Vec::new();
        C2SPosition {
            x: 8120,
            y: 8110,
            time: self.t as u32,
            energy: 1000,
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(5);
        let frames = self.frames(p);
        (p, frames)
    }

    fn arena_of(&self, p: PlayerId) -> ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("in an arena")
    }

    /// The extension frames sent to `p` in datagrams since the last call.
    fn frames(&mut self, p: PlayerId) -> Vec<Frame> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&ext::TYPE))
            .filter_map(|(d, _)| Frame::decode(&d, Via::DATAGRAM).ok())
            .collect()
    }

    /// The `CUE`s sent to `p` since the last call, each with its `pack_idx`.
    fn cues(&mut self, p: PlayerId) -> Vec<(u16, Cue)> {
        self.frames(p)
            .into_iter()
            .filter_map(|f| match f.message {
                Message::Cue(c) => Some((f.pack_idx, c)),
                _ => None,
            })
            .collect()
    }

    /// Starts `quest` for `p`, as its signal would.
    fn start_quest(&mut self, p: PlayerId, quest: &str) {
        let a = self.arena_of(p);
        npc::quest::fire(
            &mut self.zone,
            a,
            oss_npc::quest::Trigger::StartQuest {
                pid: i64::from(p.0),
                quest: quest.into(),
            },
        );
        self.tick(5);
    }
}

/// The `CAPS_ACK` among `frames`: whether it granted `pack_cues`, and the
/// `pack_idx` it gave pack `id`.
fn ack(frames: &[Frame], id: &str) -> (bool, Option<u16>) {
    frames
        .iter()
        .find_map(|f| match &f.message {
            Message::CapsAck(a) => Some((
                a.caps.pack_cues,
                a.packs.iter().find(|p| p.pack.id == id).map(|p| p.pack_idx),
            )),
            _ => None,
        })
        .expect("a CAPS_ACK")
}

fn play(name: &str) -> Cue {
    Cue {
        version: 0,
        op: CueOp::Play,
        kind: CueKind::Music,
        name: name.into(),
    }
}

#[test]
fn pack_cues_is_granted_to_a_client_that_offers_it() {
    let mut h = H::new();
    let (_, offered) = h.join(
        "Vega",
        &Client {
            caps: true,
            cues: true,
            packs: &[BETA],
        },
    );
    assert!(ack(&offered, BETA).0, "offered: granted");
    let (_, not) = h.join(
        "Nova",
        &Client {
            caps: true,
            cues: false,
            packs: &[BETA],
        },
    );
    assert!(!ack(&not, BETA).0, "not offered: not granted");
}

#[test]
fn a_second_pack_s_quest_music_is_a_cue_on_that_pack_s_idx_to_the_granted_who_hold_it() {
    let mut h = H::new();
    let (both, f) = h.join(
        "Vega",
        &Client {
            caps: true,
            cues: true,
            packs: &[ALPHA, BETA],
        },
    );
    let (_, beta_idx) = ack(&f, BETA);
    let beta_idx = beta_idx.expect("the second pack has a pack_idx");
    assert_ne!(Some(beta_idx), ack(&f, ALPHA).1, "two packs, two indexes");
    let (only_alpha, _) = h.join(
        "Nova",
        &Client {
            caps: true,
            cues: true,
            packs: &[ALPHA],
        },
    );
    let (not_granted, _) = h.join(
        "Orin",
        &Client {
            caps: true,
            cues: false,
            packs: &[ALPHA, BETA],
        },
    );
    let (classic, _) = h.join("Pell", &CLASSIC);
    for p in [both, only_alpha, not_granted, classic] {
        h.cues(p);
    }

    // its music goes to the whole arena, started by one player
    h.start_quest(classic, "chorus");
    assert_eq!(
        h.cues(both),
        vec![(beta_idx, play("chorus-2"))],
        "on the second pack's pack_idx, as a play of kind music"
    );
    assert_eq!(h.cues(only_alpha), vec![], "doesn't hold the pack");
    assert_eq!(h.cues(not_granted), vec![], "not granted pack_cues");
    assert_eq!(h.cues(classic), vec![], "no extension session");
}

#[test]
fn the_world_pack_s_quest_music_goes_to_the_attempt_s_players_alone() {
    let mut h = H::new();
    let holds = Client {
        caps: true,
        cues: true,
        packs: &[ALPHA, BETA],
    };
    let (runner, f) = h.join("Vega", &holds);
    let alpha_idx = ack(&f, ALPHA).1.expect("the world pack has a pack_idx");
    let (watcher, _) = h.join("Nova", &holds);
    for p in [runner, watcher] {
        h.cues(p);
    }

    h.start_quest(runner, "anthem");
    assert_eq!(h.cues(runner), vec![(alpha_idx, play("anthem"))]);
    assert_eq!(h.cues(watcher), vec![], "not in the attempt");
}

/// At most two cues a second go to a player for one pack (pack cues' limit
/// on music changes); one over it is dropped, another pack's still goes,
/// and sending resumes in the next second.
#[test]
fn a_burst_of_quest_music_sends_a_player_at_most_two_cues_a_second_for_a_pack() {
    let mut h = H::new();
    let (p, f) = h.join(
        "Vega",
        &Client {
            caps: true,
            cues: true,
            packs: &[ALPHA, BETA],
        },
    );
    let beta_idx = ack(&f, BETA).1.expect("the second pack has a pack_idx");
    let alpha_idx = ack(&f, ALPHA).1.expect("the world pack has a pack_idx");
    // to the start of a second, so the burst (5 ticks a start) stays in it
    let left = TICKS - h.t % TICKS;
    h.tick(left);
    h.cues(p);

    for _ in 0..3 {
        h.start_quest(p, "chorus");
    }
    assert_eq!(
        h.cues(p),
        vec![(beta_idx, play("chorus-2")); 2],
        "three in a second: the third dropped"
    );
    h.start_quest(p, "anthem");
    assert_eq!(
        h.cues(p),
        vec![(alpha_idx, play("anthem"))],
        "another pack's cue in the same second"
    );

    let left = TICKS - h.t % TICKS;
    h.tick(left);
    h.start_quest(p, "chorus");
    assert_eq!(
        h.cues(p),
        vec![(beta_idx, play("chorus-2"))],
        "the next second"
    );
}
