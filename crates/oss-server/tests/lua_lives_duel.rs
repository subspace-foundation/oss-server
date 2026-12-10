//! The lives duel example module (`examples/lua/lives-duel`) in a zone with
//! matchmaking, on an invented map with two spawns, played by test players
//! matched in a 1v1 queue: lives count down with every death (one in your
//! own spawn too), the last player alive wins through `mm.finish`, a player
//! who leaves and does not come back loses by forfeit, the time limit goes
//! to the player with more lives, spawns may be owner rectangles, and a
//! reload ends the match and plays the next.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::s2c::{self, ChatBody, S2CChat, WarpTo};
use oss_proto::wire::FixedStr;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::matchmaking::{self as mm, lifecycle};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const MAIN: &str = include_str!("../../../examples/lua/lives-duel/main.lua");
const MANIFEST: &str = include_str!("../../../examples/lua/lives-duel/module.toml");

/// The map's spawns: tiles 100–109 square and 200–209 square.
const SPAWN_A: std::ops::Range<i16> = 100..110;
const SPAWN_B: std::ops::Range<i16> = 200..210;
/// The owner rectangle given for `SpawnA`: tiles 300–309 square.
const OWNED: std::ops::Range<i16> = 300..310;
/// Ticks of 10 ms in a second.
const SEC: u64 = 100;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A level whose regions are `(name, x0..x1, y0..y1)` squares of tiles.
fn level_with(regions: &[(&str, std::ops::Range<u32>, std::ops::Range<u32>)]) -> Vec<u8> {
    use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap};
    let chunks = regions
        .iter()
        .map(|(name, xs, ys)| {
            let mut tiles = RegionBitmap::new();
            for x in xs.clone() {
                for y in ys.clone() {
                    tiles.set(x, y, true);
                }
            }
            Chunk::Region(Region::new(*name, &tiles))
        })
        .collect();
    Level {
        metadata: Some(Metadata {
            reserved: 0,
            chunks,
        }),
        ..Level::default()
    }
    .to_bytes()
}

/// A `duel-1v1` queue whose mode is the module's type, one player a side.
const QUEUE: &str = "[Matchmaking]\nQueues = duel-1v1\nArriveSeconds = 10\nReadySeconds = 10\n\
CountdownSeconds = 2\nReturnSeconds = 5\nSubPrioritySeconds = 0\n\
[Queue.duel-1v1]\nTeams = 2\nTeamSize = 1\nArena = 0\nMode = lives-duel\nTimeLimitSeconds = 120\n";

/// Two lives each, on the map's spawns.
const RULES: &str = "Lives = 2\nSpawnA = spawn-a\nSpawnB = spawn-b\n";

/// A zone whose default arena runs the module with the `[lives-duel]` lines
/// `section`, with `global` in the zone's global configuration.
fn zone(section: &str, global: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("oss-lives-duel-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let arena = format!(
        "[General]\nMap = duel-test.lvl\n[Lua]\nModules = lives-duel\n[lives-duel]\n{section}"
    );
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            format!("[Chat]\nMessageReliable = 1\n{global}").into_bytes(),
        ),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_luareload = 1\ncmd_luastatus = 1\ncmd_duel = 1\ncmd_next = 1\n\
              cmd_ready = 1\ncmd_return = 1\n"
                .to_vec(),
        ),
        ("conf/staff.conf".into(), Vec::new()),
        ("arenas/(default)/arena.conf".into(), arena.into_bytes()),
        ("lua/lives-duel/main.lua".into(), MAIN.as_bytes().to_vec()),
        (
            "lua/lives-duel/module.toml".into(),
            MANIFEST.as_bytes().to_vec(),
        ),
        (
            "maps/duel-test.lvl".into(),
            level_with(&[
                ("spawn-a", 100..110, 100..110),
                ("spawn-b", 200..210, 200..210),
            ]),
        ),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

/// The results matchmaking recorded for ratings.
struct Results(Arc<Mutex<Vec<mm::MatchResult>>>);

impl mm::Ratings for Results {
    fn rating(&self, _: &mut Zone, _: &str, _: &str) -> Option<u16> {
        Some(500)
    }
    fn record(&self, _: &mut Zone, r: &mm::MatchResult) -> Vec<mm::RatingChange> {
        self.0.lock().expect("results").push(r.clone());
        Vec::new()
    }
}

/// A match side: its player, and the warps they were sent on the way in, in tiles.
type Side = (PlayerId, Vec<(i16, i16)>);

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    results: Arc<Mutex<Vec<mm::MatchResult>>>,
}

impl H {
    /// A zone with matchmaking, recording its results.
    fn new(dir: &TempDir) -> Self {
        Self::with(dir, &["matchmaking"])
    }

    /// The zone of `dir`, with `more` modules loaded before `lua`.
    fn with(dir: &TempDir, more: &[&'static str]) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.push("extension");
        modules.extend(more);
        modules.push("lua");
        let mut zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        let results = Arc::default();
        if !more.is_empty() {
            mm::set_ratings(&mut zone, Arc::new(Results(Arc::clone(&results))));
        }
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            results,
        }
    }

    /// Runs `n` ticks of 10 ms.
    fn tick(&mut self, n: u64) {
        for _ in 0..n {
            self.t += 1;
            self.zone.set_now(Ticks(self.t));
            oss_server::timers::run_due(&mut self.zone);
            self.lo.collect(&mut self.zone);
        }
    }

    /// A player joins the arena as a spectator.
    fn join(&mut self, name: &str) -> PlayerId {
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
        self.enter(p);
        p
    }

    fn enter(&mut self, p: PlayerId) {
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
    }

    fn leave(&mut self, p: PlayerId) {
        let mut buf = Vec::new();
        c2s::LeaveArena {}.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    /// `p` reports its position at tile `(x, y)`.
    fn at(&mut self, p: PlayerId, (x, y): (i16, i16)) {
        let pos = oss_proto::position::C2SPosition {
            time: self.t as u32 + 1,
            x: x * 16,
            y: y * 16,
            ..Default::default()
        };
        let mut buf = Vec::new();
        pos.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(5);
    }

    /// `p` was killed by `killer`.
    fn die(&mut self, p: PlayerId, killer: PlayerId) {
        let mut buf = Vec::new();
        c2s::Death {
            killer: killer.0 as i16,
            bounty: 10,
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    fn command(&mut self, p: PlayerId, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: oss_proto::common::chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    /// The chat lines and warps (in tiles) `p` was sent since the last call.
    fn take(&mut self, p: PlayerId) -> (Vec<String>, Vec<(i16, i16)>) {
        let (mut chat, mut warps) = (Vec::new(), Vec::new());
        for (d, _) in self.lo.take(p) {
            match d.first() {
                Some(&s2c::kind::CHAT) => {
                    let c = S2CChat::decode(&d).expect("chat").0;
                    chat.push(String::from_utf8_lossy(&c.text).into_owned());
                }
                Some(&s2c::kind::WARP_TO) => {
                    let w = WarpTo::decode(&d).expect("warp");
                    warps.push((w.x, w.y));
                }
                _ => {}
            }
        }
        (chat, warps)
    }

    /// Whether `p` was sent `line` since the last call.
    fn heard(&mut self, p: PlayerId, line: &str) -> bool {
        let (chat, _) = self.take(p);
        let found = chat.iter().any(|t| t == line);
        if !found {
            eprintln!("{chat:?}");
        }
        found
    }

    /// What `?duel` tells `p`.
    fn duel(&mut self, p: PlayerId) -> String {
        self.take(p);
        self.command(p, "?duel");
        let (chat, _) = self.take(p);
        chat.into_iter()
            .find(|t| t.starts_with("Lives duel: "))
            .expect("?duel")
    }

    fn status(&mut self, p: PlayerId) -> String {
        self.take(p);
        self.command(p, "?luastatus");
        self.take(p).0.join("\n")
    }

    /// `a` and `b` matched in `duel-1v1`, ready and playing: the match, and
    /// its first and second team's players, each with their warps on the
    /// way in.
    fn matched(&mut self, a: PlayerId, b: PlayerId) -> (mm::MatchId, Side, Side) {
        self.command(a, "?next duel-1v1");
        self.command(b, "?next duel-1v1");
        self.tick(SEC);
        let ids = lifecycle::matches(&mut self.zone);
        assert_eq!(ids.len(), 1, "one match");
        let id = ids[0];
        self.command(a, "?ready");
        self.command(b, "?ready");
        self.take(a);
        self.take(b);
        self.tick(3 * SEC);
        let view = lifecycle::view(&mut self.zone, id).expect("the match");
        assert_eq!(view.phase, lifecycle::Phase::Playing);
        let first = view.teams[0].freq;
        let (one, two) = if self.zone.players.get(a).map(|x| x.freq) == Some(first) {
            (a, b)
        } else {
            (b, a)
        };
        let w1 = self.take(one).1;
        let w2 = self.take(two).1;
        (id, (one, w1), (two, w2))
    }

    /// The lives `p`'s slot shows.
    fn lives(&mut self, id: mm::MatchId, p: PlayerId) -> Option<u8> {
        let name = self.zone.players.get(p).expect("player").name.clone();
        let view = lifecycle::view(&mut self.zone, id).expect("the match");
        view.teams
            .iter()
            .flat_map(|t| &t.slots)
            .find(|s| s.name == name)
            .and_then(|s| s.lives)
    }

    fn freq(&self, p: PlayerId) -> u16 {
        self.zone.players.get(p).expect("player").freq
    }

    fn results(&self) -> Vec<mm::MatchResult> {
        self.results.lock().expect("results").clone()
    }
}

fn inside(r: &std::ops::Range<i16>, (x, y): (i16, i16)) -> bool {
    r.contains(&x) && r.contains(&y)
}

#[test]
fn lives_count_down_and_the_last_player_alive_wins() {
    let dir = zone(RULES, QUEUE);
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot");
    let b = h.join("beta-pilot");
    assert_eq!(h.duel(a), "Lives duel: waiting for a match.");
    let (id, (one, w1), (two, w2)) = h.matched(a, b);
    assert!(w1.iter().any(|&t| inside(&SPAWN_A, t)), "{w1:?}");
    assert!(w2.iter().any(|&t| inside(&SPAWN_B, t)), "{w2:?}");
    assert_eq!((h.lives(id, one), h.lives(id, two)), (Some(2), Some(2)));
    let (n1, n2) = (
        h.zone.players.get(one).expect("p").name.clone(),
        h.zone.players.get(two).expect("p").name.clone(),
    );

    // a death costs a life; back in play, the player is at their own spawn
    h.take(two);
    h.die(one, two);
    assert_eq!(h.lives(id, one), Some(1));
    assert!(h.heard(two, &format!("{n1} died: 1 life left.")));
    assert_eq!(h.duel(two), format!("Lives duel: {n1} 1, {n2} 2"));
    h.take(one);
    h.tick(10 * SEC);
    let (_, warps) = h.take(one);
    assert!(warps.iter().any(|&t| inside(&SPAWN_A, t)), "{warps:?}");

    // the last life: the other player wins, a rated result
    h.die(one, two);
    assert!(h.heard(two, &format!("{n1} is out of lives: {n2} wins the duel.")));
    h.tick(10);
    assert!(
        lifecycle::view(&mut h.zone, id).is_none(),
        "the match ended"
    );
    let r = h.results();
    assert_eq!(r.len(), 1, "one result");
    assert!(r[0].rated);
    assert_eq!(
        (r[0].winner, r[0].reason),
        (Some(h.freq(two)), mm::EndReason::Decided)
    );
    assert_eq!(h.duel(a), "Lives duel: waiting for a match.");
}

#[test]
fn a_kill_in_your_own_spawn_still_costs_a_life() {
    let dir = zone(RULES, QUEUE);
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot");
    let b = h.join("beta-pilot");
    let (id, (one, _), (two, _)) = h.matched(a, b);
    h.at(two, (205, 205));
    h.at(one, (204, 205));
    h.die(two, one);
    assert_eq!(h.lives(id, two), Some(1), "no spawn protection");
    assert_eq!(h.lives(id, one), Some(2));
}

#[test]
fn a_player_who_leaves_and_does_not_come_back_loses_by_forfeit() {
    let dir = zone(RULES, QUEUE);
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot");
    let b = h.join("beta-pilot");
    let (id, (one, _), (two, _)) = h.matched(a, b);
    let (n1, n2) = (
        h.zone.players.get(one).expect("p").name.clone(),
        h.zone.players.get(two).expect("p").name.clone(),
    );
    h.take(two);
    h.leave(one);
    h.tick(SEC);
    assert!(h.heard(two, &format!("{n1} left the duel: ?return to come back.")));
    assert!(lifecycle::view(&mut h.zone, id).is_some(), "the slot waits");
    h.tick(6 * SEC);
    assert!(h.heard(
        two,
        &format!("{n1} did not come back: {n2} wins by forfeit.")
    ));
    h.tick(10);
    assert!(
        lifecycle::view(&mut h.zone, id).is_none(),
        "the match ended"
    );
    let r = h.results();
    assert_eq!(r.len(), 1, "one result");
    assert_eq!(
        (r[0].winner, r[0].reason),
        (Some(h.freq(two)), mm::EndReason::Forfeit)
    );
}

#[test]
fn a_player_who_returns_in_time_keeps_their_lives() {
    let dir = zone(RULES, QUEUE);
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot");
    let b = h.join("beta-pilot");
    let (id, (one, _), (two, _)) = h.matched(a, b);
    h.die(one, two);
    h.leave(one);
    h.tick(SEC);
    h.enter(one);
    h.command(one, "?return");
    h.tick(10 * SEC);
    assert!(lifecycle::view(&mut h.zone, id).is_some(), "still played");
    assert_eq!(h.lives(id, one), Some(1));
    h.die(one, two);
    h.tick(10);
    let r = h.results();
    assert_eq!(r.len(), 1, "one result");
    assert_eq!(
        (r[0].winner, r[0].reason),
        (Some(h.freq(two)), mm::EndReason::Decided)
    );
}

#[test]
fn at_the_time_limit_more_lives_wins_and_level_is_a_draw() {
    let short = QUEUE.replace("TimeLimitSeconds = 120", "TimeLimitSeconds = 8");
    let dir = zone(RULES, &short);
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot");
    let b = h.join("beta-pilot");
    let (id, (one, _), (two, _)) = h.matched(a, b);
    let n2 = h.zone.players.get(two).expect("p").name.clone();
    h.die(one, two);
    h.take(two);
    h.tick(10 * SEC);
    assert!(h.heard(
        two,
        &format!("Time is up: {n2} wins the duel, 2 lives to 1.")
    ));
    assert!(
        lifecycle::view(&mut h.zone, id).is_none(),
        "the match ended"
    );
    let r = h.results();
    assert_eq!(
        (r[0].winner, r[0].reason, r[0].rated),
        (Some(h.freq(two)), mm::EndReason::TimeLimit, true)
    );

    // a second match with no deaths: a draw
    h.tick(5 * SEC);
    let (_, _, (two, _)) = h.matched(a, b);
    h.take(two);
    h.tick(10 * SEC);
    assert!(h.heard(two, "Time is up: the duel is a draw, 2 lives each."));
    let r = h.results();
    assert_eq!(r.len(), 2, "two results");
    assert_eq!((r[1].winner, r[1].reason), (None, mm::EndReason::TimeLimit));
}

#[test]
fn spawns_may_be_owner_rectangles() {
    let dir = zone(
        &RULES.replace("SpawnA = spawn-a", "SpawnA = rect:300,300,309,309"),
        QUEUE,
    );
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot");
    let b = h.join("beta-pilot");
    let (_, (one, w1), (_, w2)) = h.matched(a, b);
    assert!(w1.iter().any(|&t| inside(&OWNED, t)), "{w1:?}");
    assert!(!w1.iter().any(|&t| inside(&SPAWN_A, t)), "{w1:?}");
    assert!(w2.iter().any(|&t| inside(&SPAWN_B, t)), "{w2:?}");
    let two = if one == a { b } else { a };
    h.die(one, two);
    h.take(one);
    h.tick(10 * SEC);
    let (_, warps) = h.take(one);
    assert!(warps.iter().any(|&t| inside(&OWNED, t)), "{warps:?}");
}

#[test]
fn a_reload_ends_the_match_unrated_and_the_next_one_plays() {
    let dir = zone(RULES, QUEUE);
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot");
    let b = h.join("beta-pilot");
    let (id, (one, _), (two, _)) = h.matched(a, b);
    h.die(one, two);
    h.command(a, "?luareload");
    h.tick(10);
    assert!(
        lifecycle::view(&mut h.zone, id).is_none(),
        "the match ended"
    );
    let r = h.results();
    assert!(r.iter().all(|r| !r.rated), "{r:?}");
    assert_eq!(h.duel(a), "Lives duel: waiting for a match.");

    h.tick(5 * SEC);
    let (id, (one, _), (two, _)) = h.matched(a, b);
    assert_eq!((h.lives(id, one), h.lives(id, two)), (Some(2), Some(2)));
}

#[test]
fn without_matchmaking_the_module_stays_off() {
    let dir = zone(RULES, "");
    let mut h = H::with(&dir, &[]);
    let a = h.join("alpha-pilot");
    let st = h.status(a);
    assert!(
        st.contains("lives-duel: this zone gives the module no matchmaking"),
        "{st}"
    );
}
