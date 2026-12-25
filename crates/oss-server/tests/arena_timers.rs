//! Owner timers in a real zone (module `arenaown`, zone-link 0.32.0, and
//! game-hud 0.4.0's `HUD_TIMER`): `set_arena_timers` keeps an arena's timers
//! in `timers.json` in its folder, and the live arena runs them. Players
//! whose pack reads game-hud 0.4.0 are sent `HUD_TIMER`; the others hear a
//! timer's end in an arena message. Every test drives the zone the way the
//! link does (`begin_write`, then `finish_write`) and reads what the players
//! were sent off the wire.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message as ExtMessage, PackEntry, Via};
use oss_proto::s2c::{self, S2CChat};
use oss_proto::wire::FixedStr;
use oss_server::arena::{ArenaId, ArenaStatus};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaman;
use oss_server::modules::arenaown;
use oss_server::modules::balls::Goal;
use oss_server::modules::core as core_mod;
use oss_server::modules::flagcore::{self, FlagGame, FlagReset};
use oss_server::modules::pack_archive;
use oss_server::modules::zonelink::writes::Begun;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId, Ship};
use oss_server::registry::{Owner, Scope};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use serde_json::{Map, Value, json};

const TIMER_PACK: &str = "example.timer-hud";
const OLD_PACK: &str = "example.older-hud";
/// A second pack that reads 0.4.0, which a test makes the arena's HUD pack.
const ARENA_PACK: &str = "example.arena-hud";

static TIMER_ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(TIMER_PACK, "1.0.0", "game_hud = \"0.4.0\"", &[]));
static OLD_ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(OLD_PACK, "1.0.0", "game_hud = \"0.3.0\"", &[]));
static ARENA_ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(ARENA_PACK, "1.0.0", "game_hud = \"0.4.0\"", &[]));

static NEXT: AtomicU64 = AtomicU64::new(0);

fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(data).into()
}

/// One `HUD_TIMER`: `Some(ms left)` for a `set`, `None` for a `clear`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sent {
    id: String,
    set: Option<(u32, u32, u16, String)>,
    /// The pack it went to, as its session index.
    pack: u16,
}

fn decode_timer(b: &[u8], pack: u16) -> Sent {
    assert_eq!(b[0], 0x0e);
    assert!(b[1] <= 1, "op");
    let n = b[2] as usize;
    let id = String::from_utf8(b[3..3 + n].to_vec()).expect("id");
    if b[1] == 0 {
        assert_eq!(b.len(), 3 + n, "a clear ends after its id");
        return Sent {
            id,
            set: None,
            pack,
        };
    }
    let r = &b[3 + n..];
    let u32_at = |i: usize| u32::from_le_bytes(r[i..i + 4].try_into().expect("u32"));
    let (ms, total) = (u32_at(0), u32_at(4));
    assert!(ms <= total && (1..=86_400_000).contains(&total));
    assert_eq!(r[8], 1, "running");
    assert!(r[9] <= 8 && r[14] <= 1);
    let freq = u16::from_le_bytes([r[18], r[19]]);
    let len = r[20] as usize;
    let label = String::from_utf8(r[21..21 + len].to_vec()).expect("label");
    assert_eq!(r.len(), 21 + len);
    Sent {
        id,
        set: Some((ms, total, freq, label)),
        pack,
    }
}

struct H {
    zone: Zone,
    lo: Loopback,
    dir: PathBuf,
    t: u64,
    n: u32,
    bindings: std::collections::BTreeMap<String, String>,
}

impl Drop for H {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl H {
    /// A zone whose `[Arenas]` section holds `arenas`, its public arenas
    /// running `arena_conf`.
    fn new(arenas: &str, arena_conf: &str) -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("arena-timers-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = format!(
            "[Directory]\nName = Invented Zone\n[Chat]\nMessageReliable = 1\n[Packs]\nOptional = {TIMER_PACK} 1.0.0, {OLD_PACK} 1.0.0, {ARENA_PACK} 1.0.0\n[Arenas]\n{arenas}\n"
        );
        let files: [(&str, &[u8]); 8] = [
            ("conf/global.conf", global.as_bytes()),
            (
                "conf/passwd.conf",
                b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
            ),
            (
                "conf/groupdef.conf",
                b"[default]\ncmd_go\n[sysop]\ncmd_go\nzonelink_arenas\n",
            ),
            ("conf/staff.conf", b"[(global)]\nzone op = sysop\n"),
            ("arenas/(default)/arena.conf", arena_conf.as_bytes()),
            (&format!("packs/{TIMER_PACK}-1.0.0.zip"), &TIMER_ARCHIVE[..]),
            (&format!("packs/{OLD_PACK}-1.0.0.zip"), &OLD_ARCHIVE[..]),
            (&format!("packs/{ARENA_PACK}-1.0.0.zip"), &ARENA_ARCHIVE[..]),
        ];
        for (path, data) in files {
            let p = dir.join(path);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::fs::write(p, data).expect("write");
        }
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "lua", "arenaown"]);
        let zone = ServerBuilder::new(&dir)
            .modules(modules)
            .build_zone()
            .expect("zone");
        let bindings = [("b_op", "Zone Op"), ("b_pilot", "Kite Pilot")]
            .into_iter()
            .map(|(b, n)| (b.to_owned(), n.to_owned()))
            .collect();
        Self {
            zone,
            lo: Loopback::default(),
            dir,
            t: 0,
            n: 0,
            bindings,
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

    fn go(&mut self, p: PlayerId, arena: &str) {
        self.go_type(p, if arena.is_empty() { -1 } else { -3 }, arena);
    }

    /// Enters public arena `n`.
    fn go_public(&mut self, p: PlayerId, n: i16) {
        self.go_type(p, n, "");
    }

    fn go_type(&mut self, p: PlayerId, arena_type: i16, arena: &str) {
        self.ask_to_go(p, arena_type, arena);
        self.tick(20);
    }

    /// Sends `p`'s request to enter an arena, without letting time pass.
    fn ask_to_go(&mut self, p: PlayerId, arena_type: i16, arena: &str) {
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type,
            arena: FixedStr::new(arena.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
    }

    /// Logs in, lists `packs` in its CAPS and enters public arena 0.
    fn join(&mut self, name: &str, packs: &[(&str, &[u8])]) -> PlayerId {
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
        let packs = packs
            .iter()
            .map(|(id, zip)| PackEntry {
                id: (*id).into(),
                version: [1, 0, 0],
                sha256: sha256(zip),
            })
            .collect();
        self.frame(
            p,
            Frame::control(ExtMessage::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities::default(),
                packs,
            })),
        );
        self.lo.take(p);
        self.go(p, "");
        assert!(self.arena(p).is_some(), "{name} is in an arena");
        p
    }

    fn arena(&self, p: PlayerId) -> Option<ArenaId> {
        self.zone.players.get(p).and_then(|x| x.arena)
    }

    /// The `HUD_TIMER`s and arena lines `p` was sent since the last call.
    fn take(&mut self, p: PlayerId) -> (Vec<Sent>, Vec<String>) {
        let mut timers = Vec::new();
        let mut lines = Vec::new();
        for (d, _) in self.lo.take(p) {
            if d.first() == Some(&ext::TYPE) {
                // a pack's archive goes as a sized transfer, the rest as datagrams
                let f = Frame::decode(&d, Via::DATAGRAM)
                    .or_else(|_| Frame::decode(&d, Via::Sized))
                    .expect("valid frame");
                if let ExtMessage::Data(b) = f.message
                    && b.first() == Some(&0x0e)
                {
                    timers.push(decode_timer(&b, f.pack_idx));
                }
            } else if d.first() == Some(&s2c::kind::CHAT) {
                let c = S2CChat::decode(&d).expect("chat").0;
                lines.push(String::from_utf8_lossy(&c.text).into_owned());
            }
        }
        (timers, lines)
    }

    /// A timer op as the link runs it: the `res`.
    fn op(&mut self, binding: &str, op: &str, a: Value) -> Value {
        self.n += 1;
        let id = format!("w{}", self.n);
        let args: Map<String, Value> = serde_json::from_value(a).expect("args");
        let scopes = vec!["read".to_owned(), "arenas".to_owned()];
        let (begun, _) = arenaown::begin_write(
            &mut self.zone,
            &self.bindings,
            &scopes,
            0,
            &id,
            op,
            binding,
            &args,
        );
        let plan = match begun {
            Begun::Done(res) => return serde_json::to_value(res).expect("res"),
            Begun::Go(plan) => plan,
        };
        assert!(plan.fetch.is_none(), "a timer op fetches nothing");
        let (res, events) =
            arenaown::finish_write(&mut self.zone, &self.bindings, &plan, Ok(None), None);
        arenaown::publish(&mut self.zone, &events);
        serde_json::to_value(res).expect("res")
    }

    fn set(&mut self, timers: Value) -> Value {
        self.set_on("0", timers)
    }

    fn set_on(&mut self, name: &str, timers: Value) -> Value {
        let res = self.op(
            "b_op",
            "set_arena_timers",
            json!({"name": name, "timers": timers}),
        );
        assert!(res["error"].is_null(), "{res}");
        res["ok"].clone()
    }
}

fn timer_pack() -> (&'static str, &'static [u8]) {
    (TIMER_PACK, &TIMER_ARCHIVE[..])
}

fn old_pack() -> (&'static str, &'static [u8]) {
    (OLD_PACK, &OLD_ARCHIVE[..])
}

fn ids(s: &[Sent]) -> Vec<(bool, &str)> {
    s.iter().map(|x| (x.set.is_some(), x.id.as_str())).collect()
}

const ON: &str = "OwnerWrites = timers";

#[test]
fn timers_are_kept_in_the_arena_folder_and_reach_each_player_as_their_pack_reads() {
    let mut h = H::new(ON, "");
    let alpha = h.join("alpha-tester", &[timer_pack()]);
    let beta = h.join("beta-tester", &[old_pack()]);
    h.take(alpha);
    h.take(beta);
    let got = h.set(json!([
        {"id": "wave", "label": "Next wave", "seconds": 2, "colour": "#ffc83c",
         "on_end": [{"do": "message", "text": "Here they come."}]},
        {"id": "rest", "label": "Rest", "seconds": 60, "start": ["end:wave"]},
        {"id": "far", "label": "Far team", "seconds": 60, "team": 9999},
    ]));
    assert_eq!(got["arena"], "0");
    assert_eq!(
        got["timers"][1]["place"],
        json!({"anchor": "tc", "dx": 0, "dy": 0})
    );
    // kept in the public arenas' folder, outside their configuration
    let kept: Value = serde_json::from_slice(
        &std::fs::read(h.dir.join("arenas/(public)/timers.json")).expect("timers.json"),
    )
    .expect("json");
    assert_eq!(kept, got["timers"]);
    let read = h.op("b_op", "get_arena_timers", json!({"name": "0"}));
    assert_eq!(read["ok"], got);

    h.tick(10);
    let (sent, _) = h.take(alpha);
    assert_eq!(sent.len(), 1, "{sent:?}");
    let (ms, total, freq, label) = sent[0].set.clone().expect("set");
    assert_eq!(
        (sent[0].id.as_str(), total, freq, label.as_str()),
        ("wave", 2000, 0xffff, "Next wave")
    );
    assert!(ms <= 2000 && ms > 1800, "{ms}");
    assert!(
        h.take(beta).0.is_empty(),
        "a 0.3.0 pack is sent no HUD_TIMER"
    );

    h.tick(200);
    let (sent, lines) = h.take(alpha);
    assert_eq!(ids(&sent), vec![(false, "wave"), (true, "rest")]);
    assert_eq!(lines, vec!["Here they come."]);
    let (sent, lines) = h.take(beta);
    assert!(sent.is_empty());
    assert_eq!(lines, vec!["Here they come.", "Next wave: time is up."]);
}

#[test]
fn a_new_list_clears_the_running_timers_first_then_starts_from_set() {
    let mut h = H::new(ON, "");
    let alpha = h.join("alpha-tester", &[timer_pack()]);
    h.set(
        json!([{"id": "a", "label": "A", "seconds": 60}, {"id": "b", "label": "B", "seconds": 60}]),
    );
    h.tick(10);
    assert_eq!(ids(&h.take(alpha).0), vec![(true, "a"), (true, "b")]);
    h.set(json!([{"id": "c", "label": "C", "seconds": 30}]));
    h.tick(10);
    assert_eq!(
        ids(&h.take(alpha).0),
        vec![(false, "a"), (false, "b"), (true, "c")]
    );
    h.set(json!([]));
    h.tick(10);
    assert_eq!(ids(&h.take(alpha).0), vec![(false, "c")]);
}

#[test]
fn sends_over_ten_a_second_are_held_never_dropped_clears_first() {
    let mut h = H::new("OwnerWrites = timers\nTimersMax = 16", "");
    let alpha = h.join("alpha-tester", &[timer_pack()]);
    // to the start of a whole second, so the window is one second long
    h.tick(100 - h.t % 100);
    let sixteen: Vec<Value> = (0..16)
        .map(|i| json!({"id": format!("t{i:02}"), "label": "T", "seconds": 600}))
        .collect();
    h.set(Value::Array(sixteen.clone()));
    h.tick(90);
    assert_eq!(h.take(alpha).0.len(), 10, "at most 10 in a second");
    h.tick(100);
    let rest = h.take(alpha).0;
    assert_eq!(rest.len(), 6, "the held ones follow");
    assert!(rest.iter().all(|s| s.set.is_some()));
    // replacing them: 16 clears, then the new one, clears first
    h.tick(100 - h.t % 100);
    h.set(json!([{"id": "new", "label": "New", "seconds": 60}]));
    h.tick(300);
    let all = h.take(alpha).0;
    assert_eq!(all.len(), 17);
    assert!(all[..16].iter().all(|s| s.set.is_none()));
    assert_eq!(all[16].id, "new");
}

#[test]
fn a_new_team_while_the_arena_had_no_timers_still_gets_new_timers_at_the_rate() {
    let mut h = H::new("OwnerWrites = timers\nTimersMax = 16", "");
    let alpha = h.join("alpha-tester", &[timer_pack()]);
    h.set(json!([{"id": "a", "label": "A", "seconds": 600}]));
    h.tick(10);
    assert_eq!(ids(&h.take(alpha).0), vec![(true, "a")]);
    h.set(json!([]));
    h.tick(10);
    assert_eq!(ids(&h.take(alpha).0), vec![(false, "a")]);
    // the arena is idle now: the change of team happens unseen
    oss_server::modules::game::set_freq(&mut h.zone, alpha, 3);
    h.tick(100 - h.t % 100);
    h.take(alpha);
    let sixteen: Vec<Value> = (0..16)
        .map(|i| json!({"id": format!("t{i:02}"), "label": "T", "seconds": 600}))
        .collect();
    h.set(Value::Array(sixteen));
    h.tick(90);
    assert_eq!(h.take(alpha).0.len(), 10, "at most 10 in a second");
    h.tick(100);
    assert_eq!(h.take(alpha).0.len(), 6, "the held ones follow");
}

#[test]
fn occupied_waits_for_the_next_first_player_and_empty_stops() {
    let mut h = H::new(ON, "");
    let alpha = h.join("alpha-tester", &[timer_pack()]);
    let beta = h.join("beta-tester", &[old_pack()]);
    h.set(json!([{"id": "round", "label": "Round", "seconds": 600,
        "start": ["occupied"], "stop": ["empty"]}]));
    h.tick(10);
    assert!(
        h.take(alpha).0.is_empty(),
        "set while the arena had players: it waits"
    );
    h.go(alpha, "elsewhere");
    h.go(beta, "elsewhere");
    h.take(alpha);
    // alpha first back in: the arena was empty, so occupied
    h.go(alpha, "");
    h.tick(10);
    let sent = h.take(alpha).0;
    assert_eq!(ids(&sent), vec![(true, "round")]);
    // back after some time, with beta keeping the arena occupied: it went on
    h.tick(300);
    h.go(beta, "");
    h.go(alpha, "elsewhere");
    h.go(alpha, "");
    h.tick(10);
    let (ms, ..) = h.take(alpha).0[0].set.clone().expect("set");
    assert!(ms < 597_000, "it kept running: {ms}");
    // everyone out, the arena kept live: empty stops it; the next in starts
    // it afresh
    let arena = h.arena(alpha).expect("arena");
    h.zone.arenas.get_mut(arena).expect("arena").keep_alive = true;
    h.go(alpha, "elsewhere");
    h.go(beta, "elsewhere");
    // a fake player the zone makes (an NPC, say) is a bot: entering the
    // empty arena occupies nothing, so the timer stays stopped
    let npc = oss_server::modules::fake::create(&mut h.zone, "npc-sentry", arena, Ship::SPEC, 0)
        .expect("fake player");
    h.zone.fire(&core_mod::PlayerAction {
        player: npc,
        action: core_mod::Action::EnterArena,
        arena: Some(arena),
    });
    h.tick(300);
    h.go(alpha, "");
    assert_eq!(h.arena(alpha), Some(arena), "the same live arena");
    h.tick(10);
    let (ms, ..) = h.take(alpha).0[0].set.clone().expect("set");
    assert!(ms > 599_000, "started again from its full length: {ms}");
}

/// A flag game a module put in charge (as a Lua module's `flags.take`
/// does): its wins are not the arena's own.
struct ModuleGame;

impl FlagGame for ModuleGame {
    fn init(&self, zone: &mut Zone, arena: ArenaId) {
        flagcore::set_carry_mode(zone, arena, flagcore::CARRY_ALL);
        flagcore::reserve_flags(zone, arena, 1);
    }
    fn flag_touch(&self, _: &mut Zone, _: ArenaId, _: PlayerId, _: usize) {}
    fn cleanup(
        &self,
        _: &mut Zone,
        _: ArenaId,
        _: usize,
        _: flagcore::Cleanup,
        _: PlayerId,
        _: i16,
    ) {
    }
}

#[test]
fn a_win_of_the_arenas_own_flag_game_and_a_goal_are_triggers_and_reset_flags_has_no_winner() {
    let mut h = H::new(ON, "[Modules]\nAttachModules = fg_wz\n");
    let alpha = h.join("alpha-tester", &[timer_pack()]);
    let arena = h.arena(alpha).expect("arena");
    let resets = Arc::new(Mutex::new(Vec::new()));
    let r = resets.clone();
    h.zone
        .on::<FlagReset>(Owner(9901), Scope::Global, move |_, ev| {
            r.lock().expect("lock").push(ev.freq);
        });
    h.set(json!([
        {"id": "win", "label": "Won", "seconds": 600, "start": ["flag_win"]},
        {"id": "goal", "label": "Goal", "seconds": 600, "start": ["ball_goal"]},
        {"id": "reset", "label": "Reset", "seconds": 1, "start": ["ball_goal"],
         "on_end": [{"do": "reset_flags"}]},
    ]));
    h.tick(10);
    assert!(h.take(alpha).0.is_empty());
    // a team wins the arena's own flag game
    flagcore::flag_reset(&mut h.zone, arena, 0, 100);
    h.tick(10);
    assert_eq!(ids(&h.take(alpha).0), vec![(true, "win")]);
    resets.lock().expect("lock").clear();
    // a goal with any ball
    h.zone.fire(&Goal {
        arena,
        player: alpha,
        ball: 0,
        x: 10,
        y: 10,
    });
    h.tick(10);
    assert_eq!(ids(&h.take(alpha).0), vec![(true, "goal"), (true, "reset")]);
    // reset_flags ends the arena's own game with no winner, so no flag_win
    h.tick(120);
    assert_eq!(*resets.lock().expect("lock"), vec![-1]);
    assert_eq!(ids(&h.take(alpha).0), vec![(false, "reset")]);
    // a module's flag game: its wins start nothing
    let game: Arc<dyn FlagGame> = Arc::new(ModuleGame);
    flagcore::replace_game(&mut h.zone, arena, Some(game.clone()));
    assert!(
        flagcore::is_game(&h.zone, arena, &game),
        "the module's game is in charge"
    );
    h.set(
        json!([{"id": "win", "label": "Won", "seconds": 600, "start": ["flag_win"]},
        {"id": "reset", "label": "Reset", "seconds": 1, "on_end": [{"do": "reset_flags"}]}]),
    );
    h.tick(10);
    h.take(alpha);
    resets.lock().expect("lock").clear();
    flagcore::flag_reset(&mut h.zone, arena, 1, 100);
    assert_eq!(
        *resets.lock().expect("lock"),
        vec![1],
        "the module's game was won"
    );
    h.tick(10);
    assert!(h.take(alpha).0.is_empty(), "not the arena's own flag game");
    // and reset_flags leaves the module's flags alone
    resets.lock().expect("lock").clear();
    h.tick(120);
    assert!(resets.lock().expect("lock").is_empty());
}

#[test]
fn the_limit_and_the_rules_refuse_and_change_nothing() {
    let mut h = H::new("OwnerWrites = timers\nTimersMax = 2", "");
    let alpha = h.join("alpha-tester", &[timer_pack()]);
    let three = json!([
        {"id": "a", "label": "A", "seconds": 5},
        {"id": "b", "label": "B", "seconds": 5},
        {"id": "c", "label": "C", "seconds": 5},
    ]);
    let e = h.op(
        "b_op",
        "set_arena_timers",
        json!({"name": "0", "timers": three}),
    );
    assert_eq!(e["error"]["code"], "limit_reached");
    assert_eq!(e["error"]["limit"], "timers");
    let e = h.op(
        "b_op",
        "set_arena_timers",
        json!({"name": "0", "timers": [{"id": "a", "label": "A", "seconds": 5},
            {"id": "b", "label": "B", "seconds": 5, "look": "ring"}]}),
    );
    assert_eq!(e["error"]["code"], "bad_timer");
    assert_eq!(
        (e["error"]["index"].clone(), e["error"]["field"].clone()),
        (json!(1), json!("look"))
    );
    let e = h.op(
        "b_op",
        "set_arena_timers",
        json!({"name": "0", "timers": [{"id": "a"}]}),
    );
    assert_eq!(e["error"]["code"], "bad_request");
    // a player with no rights there
    let e = h.op("b_pilot", "get_arena_timers", json!({"name": "0"}));
    assert_eq!(e["error"]["code"], "forbidden");
    assert!(!h.dir.join("arenas/(public)/timers.json").exists());
    h.tick(10);
    assert!(h.take(alpha).0.is_empty());
}

#[test]
fn without_timers_on_owner_writes_staff_may_read_but_not_set() {
    let mut h = H::new("OwnerWrites = settings\nTimersMax = 4", "");
    h.join("alpha-tester", &[timer_pack()]);
    let e = h.op(
        "b_op",
        "set_arena_timers",
        json!({"name": "0", "timers": [{"id": "a", "label": "A", "seconds": 5}]}),
    );
    assert_eq!(e["error"]["code"], "forbidden");
    let ok = h.op("b_op", "get_arena_timers", json!({"name": "0"}));
    assert_eq!(ok["ok"], json!({"arena": "0", "timers": []}));
}

#[test]
fn a_teams_timer_and_its_messages_reach_only_that_team() {
    let mut h = H::new(ON, "");
    let alpha = h.join("alpha-tester", &[timer_pack()]);
    let gamma = h.join("gamma-tester", &[timer_pack()]);
    let beta = h.join("beta-tester", &[old_pack()]);
    oss_server::modules::game::set_freq(&mut h.zone, alpha, 3);
    oss_server::modules::game::set_freq(&mut h.zone, beta, 3);
    oss_server::modules::game::set_freq(&mut h.zone, gamma, 4);
    h.tick(10);
    for p in [alpha, beta, gamma] {
        h.take(p);
    }
    h.set(
        json!([{"id": "base", "label": "Base", "seconds": 1, "team": 3,
        "on_end": [{"do": "message", "text": "Hold the base."}]}]),
    );
    h.tick(10);
    let sent = h.take(alpha).0;
    assert_eq!(ids(&sent), vec![(true, "base")]);
    assert_eq!(sent[0].set.as_ref().map(|s| s.2), Some(3), "its freq");
    assert!(h.take(gamma).0.is_empty(), "another team's timer");
    h.tick(120);
    assert_eq!(h.take(alpha).1, vec!["Hold the base."]);
    assert_eq!(h.take(beta).1, vec!["Hold the base.", "Base: time is up."]);
    let heard = h.take(gamma).1;
    assert!(heard.is_empty(), "another team hears nothing: {heard:?}");
}

/// The session index of `pack` for player `p`.
fn idx(h: &H, p: PlayerId, pack: &str) -> u16 {
    let ids = oss_server::modules::extension::session_pack_ids(&h.zone, p);
    ids.iter().position(|x| x == pack).expect("offered") as u16
}

#[test]
fn a_pack_that_takes_over_after_the_first_sync_gets_the_set_and_the_first_is_cleared() {
    let mut h = H::new(ON, &format!("[Lua]\nHudPack = {ARENA_PACK}\n"));
    let alpha = h.join("alpha-tester", &[timer_pack()]);
    h.set(json!([{"id": "round", "label": "Round", "seconds": 600}]));
    h.tick(10);
    let first = idx(&h, alpha, TIMER_PACK);
    let sent = h.take(alpha).0;
    assert_eq!(ids(&sent), vec![(true, "round")]);
    assert_eq!(sent[0].pack, first, "the only 0.4.0 pack held");
    // the arena's own HUD pack finishes downloading: it draws them now
    let sha = sha256(&ARENA_ARCHIVE);
    h.frame(alpha, Frame::control(ExtMessage::PackWant { sha256: sha }));
    h.tick(10);
    let arena = idx(&h, alpha, ARENA_PACK);
    assert_ne!(arena, first);
    let sent = h.take(alpha).0;
    let got: Vec<(bool, &str, u16)> = sent
        .iter()
        .map(|x| (x.set.is_some(), x.id.as_str(), x.pack))
        .collect();
    assert_eq!(
        got,
        vec![(false, "round", first), (true, "round", arena)],
        "the first pack keeps no stale row, the new one gets every timer"
    );
    // a later change reaches the pack that draws them
    h.set(json!([]));
    h.tick(10);
    let sent = h.take(alpha).0;
    assert_eq!(ids(&sent), vec![(false, "round")]);
    assert_eq!(sent[0].pack, arena);
}

#[test]
fn every_live_public_arena_runs_what_is_set_on_0() {
    let mut h = H::new(ON, "");
    let alpha = h.join("alpha-tester", &[timer_pack()]);
    let beta = h.join("beta-tester", &[timer_pack()]);
    h.go_public(beta, 1);
    let (a0, a1) = (h.arena(alpha), h.arena(beta));
    assert_ne!(a0, a1, "two public arenas");
    h.take(alpha);
    h.take(beta);
    // set on 0, kept in (public): every live public arena runs them
    h.set(json!([{"id": "round", "label": "Round", "seconds": 600}]));
    h.tick(10);
    assert_eq!(ids(&h.take(alpha).0), vec![(true, "round")]);
    assert_eq!(
        ids(&h.take(beta).0),
        vec![(true, "round")],
        "public arena 1 too"
    );
    // a public arena loaded later runs them as well
    let gamma = h.join("gamma-tester", &[timer_pack()]);
    h.take(gamma);
    h.go_public(gamma, 2);
    h.tick(10);
    let sent = h.take(gamma).0;
    assert_eq!(ids(&sent), vec![(true, "round")], "public arena 2");
}

#[test]
fn an_arena_still_loading_when_its_timers_are_set_starts_with_the_new_list() {
    let mut h = H::new(ON, "");
    let alpha = h.join("alpha-tester", &[timer_pack()]);
    h.take(alpha);
    // public arena 1 is created (its timers read, none yet) and held there,
    // short of running
    h.ask_to_go(alpha, 1, "");
    let mut loading = None;
    for _ in 0..20 {
        h.tick(1);
        loading = h
            .zone
            .arenas
            .iter()
            .find(|a| a.name == "1" && a.status == ArenaStatus::WaitHolds1)
            .map(|a| a.id);
        if loading.is_some() {
            break;
        }
    }
    let loading = loading.expect("arena 1 is created and not yet running");
    arenaman::hold(&mut h.zone, loading);
    h.set(json!([{"id": "round", "label": "Round", "seconds": 600}]));
    arenaman::unhold(&mut h.zone, loading);
    h.tick(20);
    assert_eq!(h.arena(alpha), Some(loading));
    assert_eq!(ids(&h.take(alpha).0), vec![(true, "round")]);
}

#[test]
fn a_public_arena_runs_the_public_timers_even_with_a_folder_of_its_own() {
    let mut h = H::new(ON, "");
    std::fs::create_dir_all(h.dir.join("arenas/1")).expect("mkdir");
    std::fs::write(h.dir.join("arenas/1/arena.conf"), b"").expect("write");
    let alpha = h.join("alpha-tester", &[timer_pack()]);
    // timers kept in that folder, as a write there would keep them
    h.set(json!([{"id": "own", "label": "Own", "seconds": 600}]));
    let kept = std::fs::read(h.dir.join("arenas/(public)/timers.json")).expect("read");
    std::fs::write(h.dir.join("arenas/1/timers.json"), kept).expect("write");
    h.set(json!([{"id": "round", "label": "Round", "seconds": 600}]));
    h.take(alpha);
    h.go_public(alpha, 1);
    let sent = h.take(alpha).0;
    assert!(sent.iter().all(|x| x.id != "own"), "{sent:?}");
    assert!(ids(&sent).contains(&(true, "round")), "{sent:?}");
    // and a write to 0 reaches it while it runs
    h.set(json!([{"id": "next", "label": "Next", "seconds": 60}]));
    h.tick(10);
    let sent = h.take(alpha).0;
    assert_eq!(ids(&sent), vec![(false, "round"), (true, "next")]);
}
