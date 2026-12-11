//! `turf_stats` (ASSS `turf/turf_stats.c`): team stats for past turf dings,
//! `?turfstats` and `?forcestats`, line for line as ASSS prints them.

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::s2c;
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::config::MemSource;
use oss_server::modules::core as core_mod;
use oss_server::modules::turf_reward::{CalcState, TurfData, TurfPostReward, TurfTeam};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new(arena_conf: &str) -> Self {
        let src = MemSource::new([
            ("conf/global.conf", String::new()),
            (
                "conf/passwd.conf",
                "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_owned(),
            ),
            (
                "conf/groupdef.conf",
                "[default]\ncmd_turfstats = 1\ncmd_forcestats = 1\n".to_owned(),
            ),
            ("conf/staff.conf", String::new()),
            ("arenas/(default)/arena.conf", arena_conf.to_owned()),
        ]);
        let mut zone = ServerBuilder::with_source(src).build_zone().expect("zone");
        zone.res.insert(oss_server::prng::Prng::new(1));
        oss_server::module::load(&mut zone, "turf_stats").expect("load");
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

    fn chat(&mut self, p: PlayerId, kind: u8, to: i16, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(s2c::ChatBody {
            kind,
            sound: 0,
            pid: to,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(1);
    }

    fn arena(&self, p: PlayerId) -> oss_server::arena::ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|p| p.arena)
            .expect("arena")
    }

    fn attach(&mut self, p: PlayerId) -> ArenaId {
        let a = self.arena(p);
        oss_server::module::attach(&mut self.zone, "turf_stats", a).expect("attach");
        a
    }

    /// A ding whose teams are `teams`; returns the chat lines `watcher` got.
    fn ding(&mut self, a: ArenaId, teams: Vec<TurfTeam>, watcher: PlayerId) -> Vec<String> {
        self.take(watcher);
        self.zone.fire(&TurfPostReward {
            arena: a,
            state: CalcState::failed(),
            data: TurfData {
                teams,
                ..Default::default()
            },
        });
        self.lo.collect(&mut self.zone);
        chats(&self.take(watcher))
    }

    /// Types a command; returns the chat lines `watcher` got.
    fn cmd(&mut self, p: PlayerId, text: &str, watcher: PlayerId) -> Vec<String> {
        self.take(watcher);
        self.take(p);
        self.chat(p, oss_proto::common::chat_type::PUBLIC, 0, text);
        chats(&self.take(watcher))
    }

    /// Sets `section:key` in the arena's config, as ?set does.
    fn set(&mut self, a: ArenaId, section: &str, key: &str, value: &str) {
        let old = self.zone.arenas.get(a).expect("arena").cfg.clone();
        let new = self.zone.cfg.set(&old, section, key, value, None, false);
        oss_server::modules::arenaman::config_updated(&mut self.zone, &old, &new);
        self.lo.collect(&mut self.zone);
    }
}

fn chats(pkts: &[Vec<u8>]) -> Vec<String> {
    pkts.iter()
        .filter(|d| d[0] == s2c::kind::CHAT)
        .map(|d| {
            String::from_utf8_lossy(&s2c::S2CChat::decode(d).expect("chat").0.text).into_owned()
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn team(
    freq: i16,
    players: u32,
    flags: u32,
    pct_flags: f64,
    weights: i64,
    pct_weights: f64,
    per_capita: f64,
    pct: f64,
    points: i32,
) -> TurfTeam {
    TurfTeam {
        freq,
        num_players: players,
        num_flags: flags,
        percent_flags: pct_flags,
        num_weights: weights,
        percent_weights: pct_weights,
        per_capita_weights: per_capita,
        percent: pct,
        num_points: points,
        ..Default::default()
    }
}

/// A public team, a team with no points (not listed) and a private team.
fn ding_one() -> Vec<TurfTeam> {
    vec![
        team(1, 3, 4, 40.0, 12, 37.5, 4.0, 40.0, 120),
        team(2, 2, 0, 0.0, 0, 0.0, 0.0, 0.0, 0),
        team(150, 2, 6, 60.0, 20, 62.5, 10.0, 60.0, 180),
    ]
}

fn ding_two() -> Vec<TurfTeam> {
    vec![team(7, 10, 1, 33.333, 3, 7.25, 0.3, 100.0, 1000)]
}

const HEAD: [&str; 2] = [
    "Freq Plyrs Flags %Flgs  Wghts %Wghts   PerCap   %JP    Pts",
    "---- ----- ----- ----- ------ ------ -------- ----- ------",
];

fn table(rows: &[&str]) -> Vec<String> {
    HEAD.iter().chain(rows).map(|s| (*s).to_owned()).collect()
}

fn table_one() -> Vec<String> {
    table(&[
        "0001     3     4  40.0     12   37.5      4.0  40.0    120",
        "priv     2     6  60.0     20   62.5     10.0  60.0    180",
    ])
}

fn table_two() -> Vec<String> {
    table(&["0007    10     1  33.3      3    7.2      0.3 100.0   1000"])
}

const NONE: &str = "History from 0 dings ago is not available.";

#[test]
fn max_history_two_shows_each_ding() {
    let mut h = H::new("[TurfStats]\nMaxHistory = 2\n");
    let a = h.player("alpha");
    let b = h.player("bravo");
    let arena = h.attach(a);
    // nothing yet
    assert_eq!(h.cmd(a, "?turfstats", a), vec![NONE.to_owned()]);
    assert_eq!(h.cmd(a, "?forcestats", a), vec![NONE.to_owned()]);
    assert!(h.cmd(a, "?forcestats", b).is_empty());
    // each ding goes to the arena
    assert_eq!(h.ding(arena, ding_one(), b), table_one());
    // ?turfstats to the sender only, ?forcestats to the arena
    assert_eq!(h.cmd(a, "?turfstats", a), table_one());
    assert!(h.cmd(a, "?turfstats", b).is_empty());
    assert_eq!(h.cmd(a, "?forcestats", b), table_one());
    assert_eq!(h.ding(arena, ding_two(), b), table_two());
    // a third ding with the history full: the newest is still what shows
    assert_eq!(h.ding(arena, ding_one(), b), table_one());
    assert_eq!(h.cmd(a, "?turfstats", a), table_one());
}

#[test]
fn max_history_zero_shows_nothing_as_in_asss() {
    // the default: ASSS's count goes to -1 and back to 0 each ding
    let mut h = H::new("");
    let a = h.player("alpha");
    let arena = h.attach(a);
    for _ in 0..3 {
        assert!(h.ding(arena, ding_one(), a).is_empty());
    }
    assert_eq!(h.cmd(a, "?turfstats", a), vec![NONE.to_owned()]);
    assert_eq!(h.cmd(a, "?forcestats", a), vec![NONE.to_owned()]);
}

#[test]
fn stats_on_ding() {
    // shown from the third ding on, every ding
    let mut h = H::new("[TurfStats]\nMaxHistory = 2\nStatsOnDing = 3\n");
    let a = h.player("alpha");
    let arena = h.attach(a);
    assert!(h.ding(arena, ding_one(), a).is_empty());
    // the stats are kept even when not shown
    assert_eq!(h.cmd(a, "?turfstats", a), table_one());
    assert!(h.ding(arena, ding_two(), a).is_empty());
    assert_eq!(h.ding(arena, ding_one(), a), table_one());
    assert_eq!(h.ding(arena, ding_two(), a), table_two());

    // StatsOnDing 0 counts as 1
    let mut h = H::new("[TurfStats]\nMaxHistory = 2\nStatsOnDing = 0\n");
    let a = h.player("alpha");
    let arena = h.attach(a);
    assert_eq!(h.ding(arena, ding_one(), a), table_one());
}

#[test]
fn config_changes() {
    let mut h = H::new("[TurfStats]\nMaxHistory = 2\n");
    let a = h.player("alpha");
    let arena = h.attach(a);
    h.ding(arena, ding_one(), a);
    // a new StatsOnDing is read, and the history stays
    h.set(arena, "TurfStats", "StatsOnDing", "2");
    assert_eq!(h.cmd(a, "?turfstats", a), table_one());
    // the ding count stays too: this is the second ding
    assert_eq!(h.ding(arena, ding_two(), a), table_two());
    // a smaller MaxHistory erases the history and the ding count
    h.set(arena, "TurfStats", "MaxHistory", "1");
    assert_eq!(h.cmd(a, "?turfstats", a), vec![NONE.to_owned()]);
    assert!(h.ding(arena, ding_one(), a).is_empty());
    assert_eq!(h.ding(arena, ding_two(), a), table_two());
    // setting MaxHistory to what it is changes nothing
    h.set(arena, "TurfStats", "MaxHistory", "1");
    assert_eq!(h.cmd(a, "?turfstats", a), table_two());
}

#[test]
fn only_attached_arenas() {
    let mut h = H::new("[TurfStats]\nMaxHistory = 2\n");
    let a = h.player("alpha");
    let arena = h.arena(a);
    // not attached: the commands say nothing and dings aren't kept
    assert!(h.ding(arena, ding_one(), a).is_empty());
    assert!(h.cmd(a, "?turfstats", a).is_empty());
    assert!(h.cmd(a, "?forcestats", a).is_empty());
    h.attach(a);
    assert_eq!(h.ding(arena, ding_one(), a), table_one());
    oss_server::module::detach(&mut h.zone, "turf_stats", arena).expect("detach");
    assert!(h.cmd(a, "?turfstats", a).is_empty());
    assert!(h.ding(arena, ding_one(), a).is_empty());
}
