//! The `cmdlist` module (command discovery, spec page `commands` 0.1.0) with
//! the `extension` module: a granted client lists the commands its player may
//! use, staff commands are hidden from other players, an unchanged list is
//! answered `unchanged`, and the list changes after an arena change, a group
//! change and a new command. Every name here is invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::commands::{self, CmdList, CommandEntry, targets};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, Via};
use oss_proto::wire::FixedStr;

use oss_server::module::{Module, ModuleError};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::capman::Groups;
use oss_server::modules::core as core_mod;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::registry::Owner;
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn temp_zone(files: &[(&str, &[u8])]) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-cmdlist-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

const FIND_HELP: &str =
    "Module: finder\nTargets: none or player\nArgs: <name>\nWhere a player is.\n";
const NEXT_HELP: &str = "Module: matches\nTargets: none\nArgs: [queue]\nJoin the next match.\nWith no queue, the arena's own.\n";
const KICK_HELP: &str = "Module: finder\nTargets: player\nArgs: none\nKicks a player.\n";

/// Registers the test's commands: `?locate` and `?next` for everyone, `?kick`
/// for staff (by `groupdef.conf`), and `?bad name`, which the page can't list.
struct Commands;

impl Module for Commands {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.add_command(me, "locate", None, Some(FIND_HELP), |_, _| {});
        zone.add_command(me, "next", None, Some(NEXT_HELP), |_, _| {});
        zone.add_command(me, "kick", None, Some(KICK_HELP), |_, _| {});
        zone.add_command(me, "bad name", None, None, |_, _| {});
        Ok(())
    }
}

fn files() -> Vec<(&'static str, &'static [u8])> {
    vec![
        ("conf/global.conf", b"[Chat]\nMessageReliable = 1\n"),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        (
            "conf/groupdef.conf",
            b"[default]\ncmd_go = 1\ncmd_locate = 1\nprivcmd_locate = 1\ncmd_next = 1\ncmd_ready = 1\n\
              [mod]\ncmd_go = 1\ncmd_locate = 1\nprivcmd_locate = 1\ncmd_next = 1\ncmd_ready = 1\nprivcmd_kick = 1\n",
        ),
        ("conf/staff.conf", b""),
        ("arenas/(default)/arena.conf", b"[Misc]\nA = 1\n"),
        ("arenas/duel/arena.conf", b"[Misc]\nA = 1\n"),
    ]
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    _dir: TempDir,
}

impl H {
    fn new(cmdlist: bool) -> Self {
        Self::with(cmdlist, true)
    }

    /// Without `capman`, cmdman lets everyone run everything.
    fn with(cmdlist: bool, capman: bool) -> Self {
        let dir = temp_zone(&files());
        let mut modules: Vec<&str> = DEFAULT_MODULES
            .iter()
            .copied()
            .filter(|m| capman || *m != "capman")
            .collect();
        modules.extend(["extension", "test-commands"]);
        if cmdlist {
            modules.push("cmdlist");
        }
        let zone = ServerBuilder::new(&dir.0)
            .module("test-commands", &[], || Commands)
            .modules(modules)
            .build_zone()
            .expect("zone");
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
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

    fn login(&mut self, name: &str) -> PlayerId {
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
        p
    }

    fn go(&mut self, p: PlayerId, arena: Option<&str>) {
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
        self.tick(10);
    }

    fn frame(&mut self, p: PlayerId, f: Frame) {
        let bytes = f.encode(Via::DATAGRAM).expect("encode");
        self.zone.handle_packet(p, &bytes);
        self.tick(2);
    }

    /// The extension frames the player was sent since the last call,
    /// datagrams and sized transfers.
    fn frames(&mut self, p: PlayerId) -> Vec<Frame> {
        self.lo
            .take(p)
            .into_iter()
            .map(|(d, _)| d)
            .filter(|d| d.first() == Some(&ext::TYPE))
            .map(|d| {
                Frame::decode(&d, Via::DATAGRAM)
                    .or_else(|_| Frame::decode(&d, Via::Sized))
                    .expect("server sends valid frames")
            })
            .collect()
    }

    /// Logs in, offers `commands` (when `offer`) and enters the public arena;
    /// returns the player and whether `CAPS_ACK` granted `commands`.
    fn client(&mut self, name: &str, offer: bool) -> (PlayerId, bool) {
        let p = self.login(name);
        self.frame(
            p,
            Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities {
                    commands: offer,
                    ..Capabilities::default()
                },
                packs: Vec::new(),
            })),
        );
        self.go(p, None);
        let granted = self
            .frames(p)
            .iter()
            .any(|f| matches!(&f.message, Message::CapsAck(a) if a.caps.commands));
        (p, granted)
    }

    /// Sends `CMD_LIST_REQ` holding `held`; returns every `CMD_LIST` answer.
    fn ask(&mut self, p: PlayerId, held: u32) -> Vec<CmdList> {
        self.frame(
            p,
            Frame::control(Message::CmdListReq(commands::encode_req(held))),
        );
        self.frames(p)
            .into_iter()
            .filter_map(|f| match f.message {
                Message::CmdList(b) => Some(CmdList::decode(&b).expect("valid CMD_LIST")),
                _ => None,
            })
            .collect()
    }

    fn list(&mut self, p: PlayerId, held: u32) -> CmdList {
        let mut answers = self.ask(p, held);
        assert_eq!(answers.len(), 1, "one CMD_LIST per request");
        answers.remove(0)
    }

    /// The `CMD_LIST_CHANGED` revisions the player was sent since the last call.
    fn changed(&mut self, p: PlayerId) -> Vec<u32> {
        self.frames(p)
            .into_iter()
            .filter_map(|f| match f.message {
                Message::CmdListChanged(b) => Some(commands::decode_changed(&b).expect("valid")),
                _ => None,
            })
            .collect()
    }

    fn set_group(&mut self, p: PlayerId, group: &str) {
        let g = self.zone.iface::<dyn Groups>().expect("capman");
        g.set_temp_group(&mut self.zone, p, group);
    }
}

fn names(l: &CmdList) -> Vec<&str> {
    l.commands.iter().map(|c| c.name.as_str()).collect()
}

fn entry<'a>(l: &'a CmdList, name: &str) -> &'a CommandEntry {
    l.commands.iter().find(|c| c.name == name).expect(name)
}

#[test]
fn a_granted_client_lists_the_commands_its_player_may_use() {
    let mut h = H::new(true);
    let (p, granted) = h.client("Lister", true);
    assert!(granted);

    let l = h.list(p, 0);
    assert!(!l.unchanged);
    assert_ne!(l.revision, 0);
    // ?go has no help: public chat only. ?kick is staff's; "bad name" can't be listed.
    assert_eq!(names(&l), ["go", "locate", "next"]);
    let find = entry(&l, "locate");
    assert_eq!(find.targets, targets::NONE | targets::PLAYER);
    assert_eq!(find.category, "finder");
    assert_eq!(find.args, "<name>");
    assert_eq!(find.summary, "Where a player is.");
    assert_eq!(find.help, "");
    let next = entry(&l, "next");
    assert_eq!(next.args, "[queue]");
    assert_eq!(
        next.help,
        "Join the next match.\nWith no queue, the arena's own."
    );
    assert_eq!(entry(&l, "go").targets, targets::NONE);

    // The same revision again: unchanged.
    let again = h.list(p, l.revision);
    assert!(again.unchanged && again.commands.is_empty());
    assert_eq!(again.revision, l.revision);
    assert!(!h.list(p, l.revision + 5).unchanged);
}

#[test]
fn staff_commands_are_hidden_from_other_players() {
    let mut h = H::new(true);
    let (player, _) = h.client("Player", true);
    let (staff, _) = h.client("Staffer", true);
    h.set_group(staff, "mod");

    assert!(!names(&h.list(player, 0)).contains(&"kick"));
    let l = h.list(staff, 0);
    assert_eq!(entry(&l, "kick").targets, targets::PLAYER);
}

#[test]
fn the_list_changes_after_an_arena_change_a_group_change_and_a_new_command() {
    let mut h = H::new(true);
    let (p, _) = h.client("Mover", true);
    let first = h.list(p, 0);
    h.tick(200);
    assert!(h.changed(p).is_empty(), "nothing changed");

    // An arena-only command in "duel": listed once the player is there.
    h.go(p, Some("duel"));
    let duel = h.zone.arenas.find("duel").expect("duel");
    h.zone.add_command(
        Owner(9999),
        "ready",
        Some(duel),
        Some("Targets: none\nReady up.\n"),
        |_, _| {},
    );
    h.tick(100);
    let changed = h.changed(p);
    assert_eq!(changed.len(), 1, "one CMD_LIST_CHANGED");
    assert!(changed[0] > first.revision);
    h.tick(300);
    assert!(h.changed(p).is_empty(), "once");
    let in_duel = h.list(p, first.revision);
    assert_eq!(in_duel.revision, changed[0]);
    assert_eq!(entry(&in_duel, "ready").summary, "Ready up.");

    // Back to the public arena: "ready" goes.
    h.go(p, None);
    h.tick(100);
    let back = h.changed(p);
    assert_eq!(back.len(), 1);
    assert!(!names(&h.list(p, in_duel.revision)).contains(&"ready"));

    // A group change.
    h.set_group(p, "mod");
    h.tick(100);
    let staff = h.changed(p);
    assert_eq!(staff.len(), 1);
    assert!(staff[0] > back[0]);
    assert!(names(&h.list(p, back[0])).contains(&"kick"));
}

#[test]
fn changes_coalesce_to_one_a_second() {
    // Without capman everyone may use every command, so each new one is listed.
    let mut h = H::with(true, false);
    let (p, _) = h.client("Busy", true);
    let first = h.list(p, 0);
    let mut sent: Vec<u32> = Vec::new();
    // A new command every tenth of a second for three seconds.
    for i in 0..30 {
        h.zone
            .add_command(Owner(9999), &format!("burst{i:02}"), None, None, |_, _| {});
        h.tick(10);
        sent.extend(h.changed(p));
    }
    h.tick(100);
    sent.extend(h.changed(p));
    assert!(
        (3..=4).contains(&sent.len()),
        "one CMD_LIST_CHANGED a second at most, and the last change heard: {sent:?}"
    );
    assert!(sent.windows(2).all(|w| w[0] < w[1]), "{sent:?}");
    let l = h.list(p, first.revision);
    assert_eq!(l.revision, *sent.last().unwrap());
    assert_eq!(
        l.commands
            .iter()
            .filter(|c| c.name.starts_with("burst"))
            .count(),
        30
    );
}

#[test]
fn a_player_who_never_asked_is_not_told_of_changes() {
    let mut h = H::new(true);
    let (p, _) = h.client("Quiet", true);
    h.set_group(p, "mod");
    h.tick(200);
    assert!(h.changed(p).is_empty());
}

#[test]
fn without_cmdlist_or_the_offer_nothing_is_granted_or_answered() {
    let mut h = H::new(false);
    let (p, granted) = h.client("NoModule", true);
    assert!(!granted);
    assert!(h.ask(p, 0).is_empty());

    let mut h = H::new(true);
    let (p, granted) = h.client("NoOffer", false);
    assert!(!granted);
    assert!(h.ask(p, 0).is_empty());
}

#[test]
fn a_list_too_big_for_a_datagram_goes_in_a_sized_transfer() {
    let mut h = H::with(true, false);
    let (p, _) = h.client("Big", true);
    let long = "x".repeat(150);
    for i in 0..40 {
        let help = format!("Targets: none\n{long} {i}\n");
        h.zone.add_command(
            Owner(9999),
            &format!("long{i:02}"),
            None,
            Some(&help),
            |_, _| {},
        );
    }
    let l = h.list(p, 0);
    assert_eq!(
        l.commands
            .iter()
            .filter(|c| c.name.starts_with("long"))
            .count(),
        40
    );
    let mut body = Vec::new();
    l.encode(&mut body).unwrap();
    assert!(
        body.len() > ext::DEFAULT_FRAME_LIMIT,
        "{} bytes",
        body.len()
    );
}
