//! The `rewards` module: money and experience paid for kills, flags, goals
//! and time online from a fixed arena configuration, the ledger row each
//! payment writes, saturation at both ends, the staff wallet commands and
//! their capabilities, and the in-place upgrade of an older wallet database.
//! Kills are real death packets; flag pickups and wins and goals are fired
//! as the events flagcore and balls raise (synthetic: those need a map and
//! carried flags or balls). Every name and amount here is invented for the
//! test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::balls::Goal;
use oss_server::modules::core as core_mod;
use oss_server::modules::flagcore::{FlagGain, FlagReset, GainHow};
use oss_server::modules::game::KillAnnounced;
use oss_server::modules::items::{self, LedgerEntry};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const GLOBAL: &str = "\
[Chat]
MessageReliable = 1
FloodLimit = 100
CommandLimit = 100
[Items]
StartMoney = 1000
[Item1]
Name = Test Cell
Buy = 300
Sell = 150
Ships = all
Max = 3
Props = energy:200
";

/// The fixture every reward amount is checked against.
const ARENA: &str = "\
[Modules]
AttachModules = items rewards
[Rewards]
KillMoney = 25
KillExp = 3
FlagPickupMoney = 7
FlagWinMoney = 400
FlagWinExp = 40
GoalMoney = 60
GoalExp = 6
GoalTeamMoney = 15
OnlineMoney = 5
OnlineExp = 1
OnlineInterval = 3
MinPlayers = 2
[Misc]
A = 1
";

/// Time spent spectating counts, and a kill costs money.
const SPECTIME: &str = "\
[Modules]
AttachModules = items rewards
[Rewards]
KillMoney = -5000
OnlineMoney = 2
OnlineInterval = 2
OnlineSpectators = 1
MinPlayers = 1
[Misc]
A = 1
";

/// Rewards attached without items: pays nothing.
const NO_ITEMS: &str = "\
[Modules]
AttachModules = rewards
[Rewards]
KillMoney = 25
MinPlayers = 1
";

const GROUPS: &str = "\
[default]
cmd_go = 1
cmd_money = 1
[smod]
cmd_go = 1
cmd_money = 1
cmd_give = 1
privcmd_give = 1
cmd_giveexp = 1
privcmd_giveexp = 1
cmd_setmoney = 1
privcmd_setmoney = 1
cmd_showmoney = 1
privcmd_showmoney = 1
";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn temp_zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-rewards-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    // Staff groups need a checked password: the staff members have one.
    let passwd = format!(
        "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[Users]\ntest-boss = {}\narena-boss = {}\n",
        oss_server::modules::auth_file::hash_password("test-boss", "x"),
        oss_server::modules::auth_file::hash_password("arena-boss", "x"),
    );
    let files: [(&str, &str); 7] = [
        ("conf/global.conf", GLOBAL),
        ("conf/passwd.conf", &passwd),
        ("conf/groupdef.conf", GROUPS),
        (
            "conf/staff.conf",
            "[(global)]\ntest-boss = smod\n[noitems]\narena-boss = smod\n",
        ),
        ("arenas/(default)/arena.conf", ARENA),
        ("arenas/spectime/arena.conf", SPECTIME),
        ("arenas/noitems/arena.conf", NO_ITEMS),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["items", "rewards"]);
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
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

    /// Logs in, enters `arena` (the default arena if `None`), takes a
    /// Warbird and is put on frequency `freq`.
    fn join(&mut self, name: &str, arena: Option<&str>, freq: u16) -> PlayerId {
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
            arena_type: if arena.is_some() { -3 } else { -1 },
            arena: FixedStr::new(arena.unwrap_or("").as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        self.ship(p, 0);
        self.set_freq(p, freq);
        self.take(p);
        p
    }

    fn ship(&mut self, p: PlayerId, ship: u8) {
        self.send(p, &[c2s::kind::SET_SHIP, ship]);
        self.tick(2);
    }

    fn set_freq(&mut self, p: PlayerId, freq: u16) {
        self.zone.players.get_mut(p).expect("player").freq = freq;
    }

    fn arena(&self, p: PlayerId) -> ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("in an arena")
    }

    fn chat(&mut self, p: PlayerId, kind: u8, to: Option<PlayerId>, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind,
            sound: 0,
            pid: to.map_or(0, |t| t.0 as i16),
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
    }

    /// A command typed in public.
    fn command(&mut self, p: PlayerId, text: &str) {
        self.chat(p, chat_type::PUBLIC, None, text);
    }

    /// A command sent privately to `to`.
    fn command_to(&mut self, p: PlayerId, to: PlayerId, text: &str) {
        self.chat(p, chat_type::PRIVATE, Some(to), text);
    }

    /// Chat lines `p` was sent since the last call.
    fn take(&mut self, p: PlayerId) -> Vec<String> {
        let mut lines = Vec::new();
        for (d, _) in self.lo.take(p) {
            if d.first() == Some(&s2c::kind::CHAT) {
                let c = S2CChat::decode(&d).expect("chat").0;
                lines.push(String::from_utf8_lossy(&c.text).into_owned());
            }
        }
        lines
    }

    fn wallet(&self, p: PlayerId) -> (u32, u32) {
        (
            items::money(&self.zone, p).expect("wallet"),
            items::exp(&self.zone, p).expect("wallet"),
        )
    }

    /// `killed` reports being killed by `killer` (a real death packet).
    fn kill(&mut self, killer: PlayerId, killed: PlayerId) {
        let mut buf = Vec::new();
        c2s::Death {
            killer: killer.0 as i16,
            bounty: 0,
        }
        .encode(&mut buf);
        self.send(killed, &buf);
        self.tick(1);
    }

    /// The kill event as `game` raises it, for victims that send no packet.
    fn kill_event(&mut self, killer: PlayerId, killed: PlayerId) {
        let arena = self.arena(killer);
        self.zone.fire(&KillAnnounced {
            arena,
            killer,
            killed,
            points: 0,
            flags: 0,
            green: 0,
        });
    }
}

/// The ledger of `name` as (money delta, money, exp delta, exp, reason),
/// newest first.
fn ledger(h: &H, name: &str) -> Vec<(i64, u32, i64, u32, String)> {
    items::ledger(&h.zone, name, 100)
        .into_iter()
        .map(
            |LedgerEntry {
                 delta,
                 balance,
                 exp_delta,
                 exp,
                 reason,
                 ..
             }| (delta, balance, exp_delta, exp, reason),
        )
        .collect()
}

#[test]
fn a_kill_pays_the_killer_once_with_one_ledger_row() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", None, 0);
    let b = h.join("beta-pilot", None, 1);
    h.kill(a, b);
    assert_eq!(h.wallet(a), (1025, 3));
    assert_eq!(h.wallet(b), (1000, 0), "the killed player gets nothing");
    assert_eq!(
        ledger(&h, "alpha-pilot")[0],
        (25, 1025, 3, 3, "kill".to_string())
    );
    assert_eq!(ledger(&h, "alpha-pilot").len(), 2, "start and kill");
}

#[test]
fn teammate_and_self_kills_pay_nothing() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", None, 0);
    let b = h.join("beta-pilot", None, 0);
    h.kill(a, b);
    h.kill_event(a, a);
    assert_eq!(h.wallet(a), (1000, 0));
    assert_eq!(ledger(&h, "alpha-pilot").len(), 1, "only the start row");
}

#[test]
fn event_rewards_need_min_players_in_ships() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", None, 0);
    let b = h.join("beta-pilot", None, 1);
    h.ship(b, 8);
    h.kill(a, b);
    let arena = h.arena(a);
    h.zone.fire(&FlagGain {
        arena,
        player: a,
        fid: 0,
        how: GainHow::Pickup,
    });
    assert_eq!(h.wallet(a), (1000, 0), "one player in a ship is below 2");
}

#[test]
fn an_arena_without_items_pays_nothing() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", Some("noitems"), 0);
    let b = h.join("beta-pilot", Some("noitems"), 1);
    h.kill(a, b);
    assert_eq!(h.wallet(a), (1000, 0));
}

#[test]
fn flags_pay_the_picker_and_every_winner_in_a_ship() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", None, 0);
    let b = h.join("beta-pilot", None, 0);
    let c = h.join("gamma-pilot", None, 1);
    let d = h.join("delta-pilot", None, 0);
    h.ship(d, 8);
    h.set_freq(d, 0);
    let arena = h.arena(a);
    h.zone.fire(&FlagGain {
        arena,
        player: a,
        fid: 0,
        how: GainHow::Pickup,
    });
    h.zone.fire(&FlagGain {
        arena,
        player: c,
        fid: 0,
        how: GainHow::Kill,
    });
    assert_eq!(h.wallet(a), (1007, 0));
    assert_eq!(
        h.wallet(c),
        (1000, 0),
        "taking a flag by a kill is not a pickup"
    );
    h.zone.fire(&FlagReset {
        arena,
        freq: 0,
        points: 1000,
    });
    assert_eq!(h.wallet(a), (1407, 40));
    assert_eq!(h.wallet(b), (1400, 40));
    assert_eq!(h.wallet(c), (1000, 0), "the losing team");
    assert_eq!(h.wallet(d), (1000, 0), "a spectator on the winning team");
    h.zone.fire(&FlagReset {
        arena,
        freq: -1,
        points: 0,
    });
    assert_eq!(h.wallet(b), (1400, 40), "a plain reset pays nobody");
    assert_eq!(
        ledger(&h, "beta-pilot")[0],
        (400, 1400, 40, 40, "flag win".to_string())
    );
}

#[test]
fn a_goal_pays_the_scorer_and_their_teammates() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", None, 0);
    let b = h.join("beta-pilot", None, 0);
    let c = h.join("gamma-pilot", None, 1);
    let arena = h.arena(a);
    h.zone.fire(&Goal {
        arena,
        player: a,
        ball: 0,
        x: 10,
        y: 10,
    });
    assert_eq!(h.wallet(a), (1060, 6));
    assert_eq!(h.wallet(b), (1015, 0));
    assert_eq!(h.wallet(c), (1000, 0));
    assert_eq!(
        ledger(&h, "beta-pilot")[0],
        (15, 1015, 0, 0, "goal team".to_string())
    );
}

/// How many `online` rows `name` has.
fn online_rows(h: &H, name: &str) -> usize {
    ledger(h, name).iter().filter(|r| r.4 == "online").count()
}

#[test]
fn time_online_pays_every_interval_in_a_ship_and_pauses_while_spectating() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", None, 0);
    let b = h.join("beta-pilot", None, 1);
    let s = h.join("spec-pilot", None, 0);
    h.ship(s, 8);
    // Past the first payment's stagger (at most OnlineInterval - 1 seconds).
    h.tick(1200);
    let (a0, b0) = (
        online_rows(&h, "alpha-pilot"),
        online_rows(&h, "beta-pilot"),
    );
    assert!(a0 >= 1 && b0 >= 1);
    // OnlineInterval = 3 seconds: three payments in any nine seconds.
    let before = h.wallet(a);
    h.tick(900);
    assert_eq!(online_rows(&h, "alpha-pilot"), a0 + 3);
    assert_eq!(online_rows(&h, "beta-pilot"), b0 + 3);
    assert_eq!(h.wallet(a), (before.0 + 15, before.1 + 3));
    assert_eq!(h.wallet(s), (1000, 0), "spectators earn nothing by default");
    assert!(h.wallet(b).0 > 1000, "the second ship earns too");
    let rows = ledger(&h, "alpha-pilot");
    assert_eq!(rows[0], (5, rows[0].1, 1, rows[0].3, "online".to_string()));

    // A brief spectate pauses the count; it isn't reset. Pay at second 3
    // of the count: spectate after second 2 for 10 seconds, come back, and
    // the next payment comes one counted second later.
    let paid = online_rows(&h, "alpha-pilot");
    // The next payment is at most OnlineInterval (3) seconds away.
    for _ in 0..4 {
        if online_rows(&h, "alpha-pilot") != paid {
            break;
        }
        h.tick(100);
    }
    assert_eq!(
        online_rows(&h, "alpha-pilot"),
        paid + 1,
        "a payment within 4 s"
    );
    h.tick(200);
    h.ship(a, 8);
    h.set_freq(a, 0);
    h.tick(1000);
    let paused = online_rows(&h, "alpha-pilot");
    assert_eq!(paused, paid + 1, "no payment while spectating");
    h.ship(a, 0);
    h.set_freq(a, 0);
    h.tick(100);
    assert_eq!(
        online_rows(&h, "alpha-pilot"),
        paused + 1,
        "the count carried over"
    );
}

#[test]
fn time_online_needs_min_players() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", None, 0);
    h.tick(3000);
    assert_eq!(h.wallet(a), (1000, 0), "a lone ship earns nothing");
    assert_eq!(online_rows(&h, "alpha-pilot"), 0);
}

#[test]
fn online_spectators_count_when_the_arena_says_so_and_a_negative_reward_stops_at_0() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", Some("spectime"), 0);
    let s = h.join("spec-pilot", Some("spectime"), 1);
    h.ship(s, 8);
    h.set_freq(s, 1);
    h.tick(1000);
    assert!(online_rows(&h, "spec-pilot") >= 3, "spectating counts here");
    assert!(online_rows(&h, "alpha-pilot") >= 3);
    // KillMoney = -5000 here: a kill costs, down to 0 and no further.
    let b = h.join("beta-pilot", Some("spectime"), 1);
    let before = h.wallet(a).0;
    assert!(before < 5000);
    h.kill(a, b);
    let kill = ledger(&h, "alpha-pilot")
        .into_iter()
        .find(|r| r.4 == "kill")
        .expect("a kill row");
    assert_eq!(kill, (-i64::from(before), 0, 0, 0, "kill".to_string()));
}

#[test]
fn balances_saturate_at_both_ends() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", None, 0);
    let b = h.join("beta-pilot", None, 1);
    let max = i64::from(u32::MAX);
    assert_eq!(
        items::change_wallet(&mut h.zone, a, max, max, "test top-up"),
        Some((u32::MAX, u32::MAX))
    );
    h.kill(a, b);
    assert_eq!(h.wallet(a), (u32::MAX, u32::MAX), "no overflow");
    assert_eq!(
        ledger(&h, "alpha-pilot")[0].4,
        "test top-up",
        "a kill that changes nothing writes no row"
    );
    assert_eq!(
        items::change_wallet(&mut h.zone, a, -3 * max, -3 * max, "test fine"),
        Some((0, 0))
    );
    assert_eq!(
        ledger(&h, "alpha-pilot")[0],
        (-max, 0, -max, 0, "test fine".to_string()),
        "the row holds the change actually made"
    );
}

#[test]
fn every_staff_command_is_refused_without_the_capability_in_both_forms() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", None, 0);
    let b = h.join("beta-pilot", None, 1);
    for cmd in ["give 500", "giveexp 50", "setmoney 9", "showmoney"] {
        h.command_to(a, b, &format!("?{cmd}"));
        let (name, args) = cmd.split_once(' ').unwrap_or((cmd, ""));
        h.command(a, &format!("?{name} beta-pilot:{args}"));
    }
    assert_eq!(h.wallet(b), (1000, 0));
    assert_eq!(ledger(&h, "beta-pilot").len(), 1, "only the start row");
    assert!(
        h.take(a).iter().all(|l| !l.contains("beta-pilot")),
        "nothing about the wallet is shown"
    );
}

#[test]
fn staff_of_one_arena_cannot_touch_wallets_even_their_own() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let boss = h.join("arena-boss", Some("noitems"), 0);
    let b = h.join("beta-pilot", None, 1);
    let c = h.join("gamma-pilot", Some("noitems"), 1);
    h.take(boss);
    h.command(boss, "?give beta-pilot:5000");
    h.command(boss, "?give arena-boss:777777");
    h.command(boss, "?giveexp gamma-pilot:5");
    h.command(boss, "?setmoney arena-boss:9");
    h.command_to(boss, c, "?give 5000");
    h.command_to(boss, boss, "?give 5000");
    h.command(boss, "?showmoney beta-pilot:");
    let refusal = "Wallets are zone-wide: this needs zone-wide staff rights.";
    assert_eq!(h.take(boss), vec![refusal.to_string(); 7]);
    assert_eq!(h.wallet(boss), (1000, 0));
    assert_eq!(h.wallet(b), (1000, 0));
    assert_eq!(h.wallet(c), (1000, 0));
    // Their own wallet, with no target, needs only the command's capability.
    h.command(boss, "?showmoney");
    let lines = h.take(boss);
    assert_eq!(lines[0], "arena-boss has 1000. Experience: 0.");
}

#[test]
fn a_fake_victim_pays_nothing() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", None, 0);
    let b = h.join("beta-pilot", None, 1);
    let f = h.join("fake-pilot", None, 1);
    h.zone.players.get_mut(f).expect("player").kind = ClientKind::Fake;
    h.kill_event(a, f);
    assert_eq!(h.wallet(a), (1000, 0));
    h.kill(a, b);
    assert_eq!(h.wallet(a), (1025, 3));
}

#[test]
fn the_bundled_groups_give_wallet_commands_to_mod_smod_sysop_and_god() {
    use oss_server::modules::capman::Capabilities;
    let mut src = oss_server::default_zone::source();
    src.insert(
        "conf/staff.conf",
        "[(global)]\nsome-mod = mod\nsome-smod = smod\nsome-sysop = sysop\nsome-god = god\n",
    );
    let mut zone = ServerBuilder::with_source(src).build_zone().expect("zone");
    assert!(zone.modules.is_loaded("rewards"));
    let cm = zone.iface::<dyn Capabilities>().expect("capman");
    for prefix in ["cmd", "privcmd"] {
        for (cmd, lowest) in [
            ("showmoney", "some-mod"),
            ("give", "some-smod"),
            ("giveexp", "some-smod"),
            ("setmoney", "some-smod"),
        ] {
            let cap = format!("{prefix}_{cmd}");
            let names = ["some-mod", "some-smod", "some-sysop", "some-god"];
            let from = names.iter().position(|n| *n == lowest).expect("listed");
            for (i, name) in names.iter().enumerate() {
                assert_eq!(
                    cm.has_capability_by_name(&mut zone, name, &cap),
                    i >= from,
                    "{name} {cap}"
                );
            }
            assert!(!cm.has_capability_by_name(&mut zone, "a-player", &cap));
        }
    }
}

#[test]
fn staff_give_set_and_show_change_the_wallet_with_ledger_rows() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let boss = h.join("test-boss", None, 0);
    let b = h.join("beta-pilot", None, 1);

    h.command_to(boss, b, "?give 500 event prize");
    assert_eq!(
        h.take(boss),
        vec!["beta-pilot now has 1500. Experience: 0."]
    );
    h.command(boss, "?giveexp beta-pilot:12");
    assert_eq!(
        h.take(boss),
        vec!["beta-pilot now has 1500. Experience: 12."]
    );
    h.command(boss, "?giveexp beta-pilot:-50");
    assert_eq!(h.wallet(b), (1500, 0), "experience stops at 0");
    h.command(boss, "?give beta-pilot:-99999");
    assert_eq!(h.wallet(b), (0, 0), "money stops at 0");
    h.command_to(boss, b, "?setmoney 4294967295");
    assert_eq!(h.wallet(b), (u32::MAX, 0));
    h.command_to(boss, b, "?give 1");
    assert_eq!(h.wallet(b), (u32::MAX, 0), "no overflow");
    h.take(boss);
    h.command_to(boss, b, "?setmoney -1");
    h.command_to(boss, b, "?give lots");
    h.command(boss, "?give nobody-here:5");
    assert_eq!(
        h.take(boss),
        vec![
            "The amount must be 0 to 4294967295.".to_string(),
            "Usage: ?give <amount> [reason]".to_string(),
            "nobody-here is not online.".to_string(),
        ]
    );

    assert_eq!(
        ledger(&h, "beta-pilot"),
        vec![
            (
                i64::from(u32::MAX),
                u32::MAX,
                0,
                0,
                "setmoney by test-boss".to_string()
            ),
            (-1500, 0, 0, 0, "give by test-boss".to_string()),
            (0, 1500, -12, 0, "giveexp by test-boss".to_string()),
            (0, 1500, 12, 12, "giveexp by test-boss".to_string()),
            (
                500,
                1500,
                0,
                0,
                "give by test-boss: event prize".to_string()
            ),
            (1000, 1000, 0, 0, "start".to_string()),
        ]
    );

    h.command_to(boss, b, "?showmoney 2");
    let lines = h.take(boss);
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(lines[0], "beta-pilot has 4294967295. Experience: 0.");
    assert!(
        lines[1].starts_with("+4294967295 money (4294967295) - setmoney by test-boss - "),
        "{}",
        lines[1]
    );
    assert!(
        lines[2].starts_with("-1500 money (0) - give by test-boss - "),
        "{}",
        lines[2]
    );
}

#[test]
fn an_older_wallet_database_is_upgraded_in_place() {
    let dir = temp_zone();
    let db = dir.0.join("data/oss.db");
    std::fs::create_dir_all(db.parent().expect("parent")).expect("mkdir");
    {
        let c = rusqlite::Connection::open(&db).expect("open");
        c.execute_batch(
            "CREATE TABLE items_wallet (name TEXT PRIMARY KEY NOT NULL, money INTEGER NOT NULL);
             CREATE TABLE items_hull (name TEXT NOT NULL, ship INTEGER NOT NULL,
                 item_id INTEGER NOT NULL, count INTEGER NOT NULL,
                 PRIMARY KEY (name, ship, item_id));
             CREATE TABLE items_ledger (id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL,
                 name TEXT NOT NULL, delta INTEGER NOT NULL, balance INTEGER NOT NULL,
                 reason TEXT NOT NULL, item_id INTEGER NOT NULL, count INTEGER NOT NULL);
             INSERT INTO items_wallet VALUES ('alpha-pilot', 700);
             INSERT INTO items_hull VALUES ('alpha-pilot', 0, 1, 1);
             INSERT INTO items_ledger (at, name, delta, balance, reason, item_id, count)
                 VALUES (1, 'alpha-pilot', 1000, 1000, 'start', 0, 0),
                        (2, 'alpha-pilot', -300, 700, 'buy', 1, 1);",
        )
        .expect("old schema");
    }
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", None, 0);
    let b = h.join("beta-pilot", None, 1);
    assert_eq!(h.wallet(a), (700, 0), "money kept, experience starts at 0");
    assert_eq!(items::hull(&h.zone, a, 0).len(), 1, "the hull is kept");
    h.kill(a, b);
    let upgraded = vec![
        (25, 725, 3, 3, "kill".to_string()),
        (-300, 700, 0, 0, "buy".to_string()),
        (1000, 1000, 0, 0, "start".to_string()),
    ];
    assert_eq!(ledger(&h, "alpha-pilot"), upgraded);
    // A second start finds the new columns there and changes nothing.
    drop(h);
    let mut h = H::new(&dir);
    let a = h.join("alpha-pilot", None, 0);
    assert_eq!(h.wallet(a), (725, 3));
    assert_eq!(items::hull(&h.zone, a, 0).len(), 1);
    assert_eq!(ledger(&h, "alpha-pilot"), upgraded);
}
