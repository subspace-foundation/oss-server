//! A Lua module as a matchmaking game mode (lua-server-api 0.8.0), in a real
//! zone: `mm.play` registers the mode, the zone's matches call it, and
//! however the module fails (a script error, a reload, no result by the time
//! limit) the match ends as an unrated draw and its players are free again.
//! Every name here is invented.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::s2c::ChatBody;
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::lua::host::{LogLevel, module_log, module_state};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::matchmaking::lifecycle::{self, Phase};
use oss_server::modules::matchmaking::{
    self as mm, EndReason, MatchId, MatchResult, RatingChange, Ratings,
};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const GLOBAL: &str = "[Chat]\nMessageReliable = 1\n\
[Matchmaking]\nQueues = duel, tv\nArriveSeconds = 10\nReadySeconds = 10\n\
CountdownSeconds = 2\nReturnSeconds = 5\nSubPrioritySeconds = 0\n\
[Queue.duel]\nTeams = 2\nTeamSize = 1\nArena = duel\nMode = lua_duel\nTimeLimitSeconds = 20\n\
[Queue.tv]\nTeams = 2\nTeamSize = 1\nArena = duel\nMode = team_versus\nTimeLimitSeconds = 60\n";

const GROUPDEF: &str = "[default]\ncmd_go = 1\ncmd_next = 1\ncmd_cancel = 1\n\
cmd_ready = 1\ncmd_return = 1\ncmd_sub = 1\ncmd_requestsub = 1\ncmd_luareload = 1\n\
cmd_win = 1\n";

const MANIFEST: &str = "id = \"duelmode\"\nname = \"Duel mode\"\nversion = \"1.0.0\"\n\
api = \"0.8.0\"\nuses = [\"matchmaking\"]\n";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A zone whose arenas run the Lua module `duelmode`, with `main` as its
/// `main.lua` and `manifest` as its `module.toml`, and `arena_conf` added
/// to the arenas' configuration.
fn temp_zone(main: &str, manifest: &str, arena_conf: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-lua-mm-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let arena = format!("[Lua]\nModules = duelmode\n{arena_conf}");
    let files: [(&str, &str); 7] = [
        ("conf/global.conf", GLOBAL),
        (
            "conf/passwd.conf",
            "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", GROUPDEF),
        ("conf/staff.conf", ""),
        ("arenas/(default)/arena.conf", &arena),
        ("lua/duelmode/main.lua", main),
        ("lua/duelmode/module.toml", manifest),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

/// The results the zone recorded for ratings.
struct Results(Arc<Mutex<Vec<MatchResult>>>);

impl Ratings for Results {
    fn rating(&self, _: &mut Zone, _: &str, _: &str) -> Option<u16> {
        Some(500)
    }
    fn record(&self, _: &mut Zone, r: &MatchResult) -> Vec<RatingChange> {
        self.0.lock().expect("results").push(r.clone());
        Vec::new()
    }
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    results: Arc<Mutex<Vec<MatchResult>>>,
    dir: TempDir,
}

impl H {
    fn new(main: &str) -> Self {
        Self::with(main, MANIFEST, "")
    }

    fn with(main: &str, manifest: &str, arena_conf: &str) -> Self {
        let dir = temp_zone(main, manifest, arena_conf);
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["matchmaking", "lua"]);
        let mut zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        let results = Arc::default();
        mm::set_ratings(&mut zone, Arc::new(Results(Arc::clone(&results))));
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            results,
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

    fn seconds(&mut self, s: u64) {
        self.tick(s * 100);
    }

    fn send(&mut self, p: PlayerId, data: &[u8]) {
        self.zone.handle_packet(p, data);
        self.tick(2);
    }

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
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -3,
            arena: FixedStr::new(b"duel"),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        self.lo.take(p);
        p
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

    fn arena(&self, p: PlayerId) -> ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("in an arena")
    }

    /// The module's prints so far.
    fn prints(&self, p: PlayerId) -> Vec<String> {
        module_log(&self.zone, self.arena(p), "duelmode")
            .into_iter()
            .filter(|l| l.level == LogLevel::Info)
            .map(|l| l.text)
            .collect()
    }

    /// Two players matched in `duel` and taken to play.
    fn duel(&mut self) -> (PlayerId, PlayerId, MatchId) {
        let a = self.join("ace-pilot");
        let b = self.join("bolt-pilot");
        self.say(a, "?next duel");
        self.say(b, "?next duel");
        self.seconds(1);
        let ids = lifecycle::matches(&mut self.zone);
        assert_eq!(ids.len(), 1, "one match");
        let id = ids[0];
        self.say(a, "?ready");
        self.say(b, "?ready");
        self.seconds(3);
        assert_eq!(
            lifecycle::view(&mut self.zone, id).map(|v| v.phase),
            Some(Phase::Playing)
        );
        (a, b, id)
    }

    /// The one result recorded, once the match is over and its players free.
    fn result(&mut self, a: PlayerId, b: PlayerId, id: MatchId) -> MatchResult {
        assert!(
            lifecycle::view(&mut self.zone, id).is_none(),
            "the match is over"
        );
        assert_eq!(lifecycle::match_of(&mut self.zone, a), None);
        assert_eq!(lifecycle::match_of(&mut self.zone, b), None);
        let r = self.results.lock().expect("results");
        assert_eq!(r.len(), 1, "one result");
        r[0].clone()
    }
}

/// A duel mode: the first team scores a point each second and wins at 2.
const DUEL: &str = "local score = {}
mm.play('lua_duel', {
  on_start = function(m)
    score[m.id] = 0
    print('start', m.id, m.type, #m.teams, m.teams[1].freq, m.time_limit)
  end,
  on_tick = function(id)
    score[id] = score[id] + 1
    mm.score(id, 100, score[id])
    if score[id] == 2 then mm.finish(id, 100, 'decided') end
  end,
  on_end = function(id, winner, reason) print('end', id, winner, reason) end,
})";

#[test]
fn a_lua_mode_plays_a_match_to_a_rated_result() {
    let mut h = H::new(DUEL);
    let (a, b, id) = h.duel();
    assert!(mm::mode_names(&h.zone).contains(&"lua_duel".to_owned()));
    h.seconds(1);
    let score = lifecycle::view(&mut h.zone, id).map(|v| v.teams[0].score);
    assert_eq!(score, Some(1), "mm.score reaches what the zone shows");
    h.seconds(2);
    let r = h.result(a, b, id);
    assert!(r.rated);
    assert_eq!((r.winner, r.reason), (Some(100), EndReason::Decided));
    let prints = h.prints(a);
    assert!(
        prints.contains(&format!("start\t{id}\tlua_duel\t2\t100\t20")),
        "{prints:?}"
    );
    assert!(
        prints.contains(&format!("end\t{id}\t100\tdecided")),
        "{prints:?}"
    );
}

#[test]
fn a_script_error_ends_the_match_as_an_unrated_draw() {
    let src = "mm.play('lua_duel', { on_start = function() end,
      on_tick = function() error('broken mode') end,
      on_end = function(id, winner, reason) print('end', id, winner, reason) end })";
    let mut h = H::new(src);
    let (a, b, id) = h.duel();
    h.seconds(2);
    let r = h.result(a, b, id);
    assert!(!r.rated);
    assert_eq!((r.winner, r.reason), (None, EndReason::Cancelled));
    assert!(h.prints(a).contains(&format!("end\t{id}\tnil\tcancelled")));
    // the module still runs, and plays the type
    assert!(module_state(&h.zone, h.arena(a), "duelmode").is_some_and(|s| s.running));
    assert!(mm::mode_names(&h.zone).contains(&"lua_duel".to_owned()));
}

#[test]
fn a_reload_ends_the_match_as_an_unrated_draw() {
    let src = "mm.play('lua_duel', { on_start = function() end,
      on_end = function(id) print('old end', id) end })";
    let mut h = H::new(src);
    let (a, b, id) = h.duel();
    std::fs::write(
        h.dir.0.join("lua/duelmode/main.lua"),
        "mm.play('lua_duel', { on_start = function() end }) print('new')",
    )
    .expect("write");
    h.say(a, "?luareload");
    let r = h.result(a, b, id);
    assert!(!r.rated);
    assert_eq!((r.winner, r.reason), (None, EndReason::Cancelled));
    let prints = h.prints(a);
    assert!(prints.contains(&"new".to_owned()), "{prints:?}");
    assert!(
        !prints.iter().any(|p| p.starts_with("old end")),
        "the old version's on_end doesn't run: {prints:?}"
    );
    assert!(mm::mode_names(&h.zone).contains(&"lua_duel".to_owned()));
}

#[test]
fn a_match_left_unfinished_at_the_time_limit_is_an_unrated_draw() {
    let src = "mm.play('lua_duel', { on_start = function() end,
      on_time_up = function(id) print('time up', id) end })";
    let mut h = H::new(src);
    let (a, b, id) = h.duel();
    h.seconds(22);
    let r = h.result(a, b, id);
    assert!(!r.rated);
    assert_eq!((r.winner, r.reason), (None, EndReason::TimeLimit));
    assert!(h.prints(a).contains(&format!("time up\t{id}")));
}

#[test]
fn stopping_the_module_ends_its_match_and_its_mode() {
    let src = "mm.play('lua_duel', { on_start = function() end })";
    let mut h = H::new(src);
    let (a, b, id) = h.duel();
    std::fs::write(
        h.dir.0.join("arenas/(default)/arena.conf"),
        "[Lua]\nModules =\n",
    )
    .expect("write");
    oss_server::modules::arenaman::reload_config(&mut h.zone);
    h.tick(5);
    let r = h.result(a, b, id);
    assert!(!r.rated);
    assert_eq!(r.reason, EndReason::Cancelled);
    assert!(!mm::mode_names(&h.zone).contains(&"lua_duel".to_owned()));
}

#[test]
fn without_the_grant_mm_is_nil() {
    let src = "print('mm', mm)";
    let no_use = "id = \"duelmode\"\nname = \"Duel mode\"\nversion = \"1.0.0\"\napi = \"0.8.0\"\n";
    for (manifest, conf) in [
        (no_use, ""),
        (MANIFEST, "WithholdMatchmaking = duelmode\n"),
        (MANIFEST, "WithholdMatchmaking = *\n"),
    ] {
        let mut h = H::with(src, manifest, conf);
        let a = h.join("ace-pilot");
        assert_eq!(h.prints(a), vec!["mm\tnil".to_owned()], "{manifest} {conf}");
    }
    // with both, it is a table
    let mut h = H::new("print('mm', type(mm))");
    let a = h.join("ace-pilot");
    assert_eq!(h.prints(a), vec!["mm\ttable".to_owned()]);
}

#[test]
fn a_substitute_takes_the_slot_of_a_player_who_left() {
    let src = "mm.play('lua_duel', { on_start = function() end,
      on_lagout = function(id, freq, name) print('lagout', freq, name) end,
      on_slot_open = function(id, freq, name) print('open', freq, name) end,
      on_sub = function(id, freq, replaced, pid)
        print('sub', freq, replaced, pid, mm.lives(id, pid, 2))
      end })";
    let mut h = H::new(src);
    let (a, b, id) = h.duel();
    let c = h.join("comet-pilot");
    core_mod::kick(&mut h.zone, a);
    h.seconds(6);
    h.say(c, "?sub");
    let prints = h.prints(b);
    assert!(
        prints.contains(&"lagout\t100\tace-pilot".to_owned()),
        "{prints:?}"
    );
    assert!(
        prints.contains(&"open\t100\tace-pilot".to_owned()),
        "{prints:?}"
    );
    let sub = format!("sub\t100\tace-pilot\t{}\ttrue", c.0);
    assert!(prints.contains(&sub), "{prints:?}");
    assert_eq!(lifecycle::match_of(&mut h.zone, c), Some(id));
    let lives = lifecycle::view(&mut h.zone, id).and_then(|v| {
        v.teams[0]
            .slots
            .iter()
            .find(|s| s.name == "comet-pilot")
            .map(|s| s.lives)
    });
    assert_eq!(
        lives,
        Some(Some(2)),
        "mm.lives reached the substitute's slot"
    );
}

/// How many of the module's prints are `line`.
fn count(prints: &[String], line: &str) -> usize {
    prints.iter().filter(|p| *p == line).count()
}

#[test]
fn a_matchmaking_reload_ends_the_lua_match_and_its_old_id_reaches_nothing() {
    let src = "local last
mm.play('lua_duel', { on_start = function(m) last = m.id end,
  on_end = function(id, winner, reason) print('end', id, winner, reason) end })
on('chat.message', function(p, kind, text)
  if text == 'poke' and last then
    print('poke', mm.score(last, 100, 9), mm.finish(last, 100, 'decided'))
  end
end)";
    let mut h = H::new(src);
    let (a, _b, id) = h.duel();
    oss_server::module::unload(&mut h.zone, "matchmaking").expect("unload");
    oss_server::module::load(&mut h.zone, "matchmaking").expect("load");
    h.tick(2);
    assert!(
        mm::mode_names(&h.zone).contains(&"lua_duel".to_owned()),
        "the type is played again"
    );
    // a built-in match gets the same id now
    let c = h.join("comet-pilot");
    let d = h.join("dash-pilot");
    h.say(c, "?next tv");
    h.say(d, "?next tv");
    h.seconds(1);
    assert_eq!(lifecycle::matches(&mut h.zone), vec![id]);
    assert_eq!(
        lifecycle::view(&mut h.zone, id).map(|v| v.match_type),
        Some("tv".to_owned())
    );
    h.say(a, "poke");
    h.seconds(1);
    let v = lifecycle::view(&mut h.zone, id).expect("the built-in match still runs");
    assert!(v.teams.iter().all(|t| t.score == 0), "no score reached it");
    // the module was told its match ended, once
    let line = format!("end\t{id}\tnil\tcancelled");
    assert_eq!(count(&h.prints(a), &line), 1, "{:?}", h.prints(a));
}

#[test]
fn a_matchmaking_reload_registers_the_lua_type_again() {
    let mut h = H::new(DUEL);
    let a = h.join("ace-pilot");
    oss_server::module::unload(&mut h.zone, "matchmaking").expect("unload");
    oss_server::module::load(&mut h.zone, "matchmaking").expect("load");
    mm::set_ratings(&mut h.zone, Arc::new(Results(Arc::clone(&h.results))));
    h.tick(2);
    assert!(mm::mode_names(&h.zone).contains(&"lua_duel".to_owned()));
    let b = h.join("bolt-pilot");
    h.say(a, "?next duel");
    h.say(b, "?next duel");
    h.seconds(1);
    let id = lifecycle::matches(&mut h.zone)[0];
    h.say(a, "?ready");
    h.say(b, "?ready");
    h.seconds(6);
    let r = h.result(a, b, id);
    assert!(r.rated, "the Lua mode played it to a result");
    assert_eq!(r.winner, Some(100));
}

#[test]
fn a_match_the_zone_cancels_runs_on_end_once_with_that_reason() {
    let src = "mm.play('lua_duel', { on_start = function() end,
      on_end = function(id, winner, reason) print('end', id, winner, reason) end })";
    let mut h = H::new(src);
    let (a, _b, id) = h.duel();
    assert!(lifecycle::cancel(&mut h.zone, id));
    h.seconds(2);
    assert!(lifecycle::view(&mut h.zone, id).is_none());
    let line = format!("end\t{id}\tnil\tcancelled");
    assert_eq!(count(&h.prints(a), &line), 1, "{:?}", h.prints(a));
}

#[test]
fn mm_calls_from_on_start_and_on_end() {
    let src = "mm.play('lua_duel', {
      on_start = function(m) print('start', mm.score(m.id, 100, 5)) end,
      on_tick = function(id) mm.finish(id, 100, 'decided') end,
      on_end = function(id, winner, reason)
        print('end', reason, mm.score(id, 100, 7), mm.finish(id, 200, 'decided'))
      end })";
    let mut h = H::new(src);
    let (a, b, id) = h.duel();
    assert_eq!(
        lifecycle::view(&mut h.zone, id).map(|v| v.teams[0].score),
        Some(5),
        "mm.score in on_start reaches the match"
    );
    h.seconds(2);
    let r = h.result(a, b, id);
    assert!(r.rated);
    assert_eq!((r.winner, r.reason), (Some(100), EndReason::Decided));
    let prints = h.prints(a);
    assert!(prints.contains(&"start\ttrue".to_owned()), "{prints:?}");
    assert_eq!(
        prints.iter().filter(|p| p.starts_with("end\t")).count(),
        1,
        "{prints:?}"
    );
    assert!(module_state(&h.zone, h.arena(a), "duelmode").is_some_and(|s| s.running));
}

/// A mode that finishes its match from a timer (when `timer` is true), an
/// event (`gg` in chat) or a command (`?win`), printing how and what
/// `mm.finish` answered, and printing `on_end`.
fn finisher(timer: bool) -> String {
    format!(
        "local cur
local function win(how)
  if cur then
    local id = cur
    cur = nil
    print(how, mm.finish(id, 100, 'decided'))
  end
end
mm.play('lua_duel', {{
  on_start = function(m)
    cur = m.id
    if {timer} then timer.after(2500, function() win('timer') end) end
  end,
  on_end = function(id, winner, reason) print('end', id, winner, reason) end,
}})
on('chat.message', function(p, kind, text) if text == 'gg' then win('event') end end)
command.add('win', 'Finishes the match', function() win('command') end)"
    )
}

/// `on_end` ran once, right after the call that finished the match (the
/// print of `how`), and the match is over with that result.
fn ended_at_once(h: &mut H, a: PlayerId, b: PlayerId, id: MatchId, how: &str) {
    let prints = h.prints(a);
    let at = prints
        .iter()
        .position(|p| p == &format!("{how}\ttrue"))
        .unwrap_or_else(|| panic!("no {how} finish: {prints:?}"));
    let end = format!("end\t{id}\t100\tdecided");
    assert_eq!(prints.get(at + 1), Some(&end), "{prints:?}");
    assert_eq!(count(&prints, &end), 1, "{prints:?}");
    let r = h.result(a, b, id);
    assert_eq!((r.winner, r.reason), (Some(100), EndReason::Decided));
}

#[test]
fn mm_finish_from_a_timer_runs_on_end_once_the_timer_returns() {
    let mut h = H::new(&finisher(true));
    let (a, b, id) = h.duel();
    assert!(
        !h.prints(a).iter().any(|p| p.starts_with("timer")),
        "not yet"
    );
    h.seconds(3);
    ended_at_once(&mut h, a, b, id, "timer");
}

#[test]
fn mm_finish_from_an_event_runs_on_end_once_the_handler_returns() {
    let mut h = H::new(&finisher(false));
    let (a, b, id) = h.duel();
    h.say(a, "gg");
    ended_at_once(&mut h, a, b, id, "event");
}

#[test]
fn mm_finish_from_a_command_runs_on_end_once_it_returns() {
    let mut h = H::new(&finisher(false));
    let (a, b, id) = h.duel();
    h.say(b, "?win");
    ended_at_once(&mut h, a, b, id, "command");
}
