//! The game HUD 0.3.0 host (`oss_server::lua::hud`): units sent within
//! range with each player's own flags, at most 10 a second, and again to
//! joiners; hits to the shooter only; quests, experience and titles for
//! joiners; `DIALOG_PICK` checked against the node held and routed to the
//! registered handler; and nothing of 0.3.0 for a pack that doesn't
//! declare it. Every name, pack and archive here is invented for the test.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message as ExtMessage, PackEntry, Via};
use oss_proto::wire::FixedStr;

use oss_server::lua::hud::{
    self, Attitude, Choice, Dialog, DialogOption, DialogPicked, Hit, HitKind, Holder, Message,
    NpcHud, Pick, Progress, Quest, Reason, Style, Unit, UnitMarker, unit_flags,
};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

// ---- the host on its own ------------------------------------------------------

fn unit(prominence: u8, x: u16, y: u16) -> Unit {
    Unit {
        pid: None,
        x,
        y,
        prominence,
        attitude: Attitude::Hostile,
        level: 5,
        marker: UnitMarker::None,
        flags: 0,
        hp: 100,
        hp_max: 100,
        phase: 0,
        phases: 0,
        enrage_s: None,
        notches: vec![],
        name: b"Drone".to_vec(),
        title: vec![],
    }
}

fn at(x: i32, y: i32) -> Holder {
    Holder { at: Some((x, y)) }
}

fn holders(list: &[(u16, Holder)]) -> HashMap<PlayerId, Holder> {
    list.iter().map(|&(p, h)| (PlayerId(p), h)).collect()
}

fn no_ships(_: u16) -> Option<(i32, i32)> {
    None
}

/// What `p` was sent, decoded.
fn to(sent: &[(PlayerId, Vec<u8>)], p: u16) -> Vec<Message> {
    sent.iter()
        .filter(|(q, _)| q.0 == p)
        .map(|(_, b)| hud::decode(b).expect("the host sends valid messages"))
        .collect()
}

fn flags_of(m: &[Message], id: u16) -> Option<u8> {
    m.iter().find_map(|m| match m {
        Message::Unit {
            id: i,
            unit: Some(u),
        } if *i == id => Some(u.flags),
        _ => None,
    })
}

fn removed(m: &[Message], id: u16) -> bool {
    m.iter()
        .any(|m| matches!(m, Message::Unit { id: i, unit: None } if *i == id))
}

#[test]
fn each_player_gets_their_own_engaged_and_target_flags() {
    let mut h = NpcHud::default();
    let mut u = unit(4, 100, 100);
    // what the module says of the per-player bits is replaced
    u.flags = unit_flags::ELITE | unit_flags::ENGAGED | unit_flags::YOU_ARE_TARGET;
    h.unit_set(41, u, &[PlayerId(1), PlayerId(2)], &[PlayerId(2)], 0)
        .expect("valid");
    let sent = h.due(
        0,
        &holders(&[(1, at(0, 0)), (2, at(0, 0)), (3, at(0, 0))]),
        no_ships,
    );
    assert_eq!(
        flags_of(&to(&sent, 1), 41),
        Some(unit_flags::ELITE | unit_flags::ENGAGED)
    );
    assert_eq!(
        flags_of(&to(&sent, 2), 41),
        Some(unit_flags::ELITE | unit_flags::ENGAGED | unit_flags::YOU_ARE_TARGET)
    );
    assert_eq!(flags_of(&to(&sent, 3), 41), Some(unit_flags::ELITE));
}

#[test]
fn a_unit_goes_to_each_player_at_most_ten_times_a_second() {
    let mut h = NpcHud::default();
    let who = holders(&[(1, at(0, 0))]);
    let set = |h: &mut NpcHud, hp: u32, now: u64| {
        let mut u = unit(4, 0, 0);
        u.hp = hp;
        h.unit_set(7, u, &[], &[], now).expect("valid");
    };
    set(&mut h, 100, 0);
    assert_eq!(h.due(0, &who, no_ships).len(), 1);
    // three changes within 100 ms: only the latest goes, 100 ms after the last
    set(&mut h, 90, 10);
    set(&mut h, 80, 20);
    set(&mut h, 70, 30);
    assert!(h.due(50, &who, no_ships).is_empty());
    let sent = h.due(100, &who, no_ships);
    assert_eq!(sent.len(), 1);
    match &to(&sent, 1)[0] {
        Message::Unit { unit: Some(u), .. } => assert_eq!(u.hp, 70),
        m => panic!("unexpected {m:?}"),
    }
    // the same value again is no change
    set(&mut h, 70, 200);
    assert!(h.due(300, &who, no_ships).is_empty());
    // a second of changes every 10 ms sends at most 10
    let mut sends = 0;
    for t in 0..100u64 {
        set(&mut h, 1 + (t % 50) as u32, 1000 + t * 10);
        sends += h.due(1000 + t * 10, &who, no_ships).len();
    }
    assert!(sends <= 10, "{sends} sends in a second");
}

#[test]
fn units_reach_players_within_range_or_arena_wide_from_prominence_three() {
    let mut h = NpcHud::default();
    h.unit_set(1, unit(2, 1000, 1000), &[], &[], 0)
        .expect("valid");
    h.unit_set(2, unit(3, 1000, 1000), &[], &[], 0)
        .expect("valid");
    let near = (1, at(1000, 2999)); // 1999 px away
    let far = (2, at(1000, 3001)); // 2001 px away
    let nowhere = (3, Holder { at: None });
    let sent = h.due(0, &holders(&[near, far, nowhere]), no_ships);
    assert!(flags_of(&to(&sent, 1), 1).is_some());
    assert!(flags_of(&to(&sent, 2), 1).is_none());
    assert!(flags_of(&to(&sent, 3), 1).is_none());
    for p in 1..=3 {
        assert!(
            flags_of(&to(&sent, p), 2).is_some(),
            "prominence 3 reaches {p}"
        );
    }
    // flying out of range removes it; back in range shows it again
    let sent = h.due(
        100,
        &holders(&[(1, at(1000, 3500)), far, nowhere]),
        no_ships,
    );
    assert!(removed(&to(&sent, 1), 1));
    let sent = h.due(
        200,
        &holders(&[(1, at(1000, 1000)), far, nowhere]),
        no_ships,
    );
    assert!(flags_of(&to(&sent, 1), 1).is_some());
}

#[test]
fn a_unit_on_a_ship_moves_with_the_ship() {
    let mut h = NpcHud::default();
    let mut u = unit(1, 0, 0);
    u.pid = Some(130);
    h.unit_set(9, u, &[], &[], 0).expect("valid");
    let who = holders(&[(1, at(5000, 5000))]);
    let sent = h.due(0, &who, |pid| (pid == 130).then_some((100, 100)));
    assert!(to(&sent, 1).is_empty());
    let sent = h.due(100, &who, |pid| (pid == 130).then_some((5100, 5100)));
    assert!(flags_of(&to(&sent, 1), 9).is_some());
}

#[test]
fn a_defeated_unit_is_removed_three_seconds_later() {
    let mut h = NpcHud::default();
    let who = holders(&[(1, at(0, 0))]);
    h.unit_set(5, unit(4, 0, 0), &[], &[], 0).expect("valid");
    h.due(0, &who, no_ships);
    let mut u = unit(4, 0, 0);
    u.flags = unit_flags::DEFEATED;
    u.hp = 0;
    h.unit_set(5, u.clone(), &[], &[], 1000).expect("valid");
    // setting it again while defeated keeps the first time
    h.unit_set(5, u, &[], &[], 2000).expect("valid");
    let sent = h.due(1100, &who, no_ships);
    assert_eq!(flags_of(&to(&sent, 1), 5), Some(unit_flags::DEFEATED));
    assert!(h.due(3999, &who, no_ships).is_empty());
    let sent = h.due(4000, &who, no_ships);
    assert!(removed(&to(&sent, 1), 5));
    assert!(!h.has_unit(5));
}

#[test]
fn a_removed_unit_is_removed_for_those_shown_it() {
    let mut h = NpcHud::default();
    h.unit_set(5, unit(4, 0, 0), &[], &[], 0).expect("valid");
    h.due(0, &holders(&[(1, at(0, 0))]), no_ships);
    h.unit_remove(5);
    let sent = h.due(10, &holders(&[(1, at(0, 0)), (2, at(0, 0))]), no_ships);
    assert!(removed(&to(&sent, 1), 5));
    assert!(to(&sent, 2).is_empty());
}

#[test]
fn a_player_is_sent_at_most_32_units_the_most_prominent_first() {
    let mut h = NpcHud::default();
    for id in 0..40u16 {
        let p = if id >= 30 { 4 } else { 3 };
        h.unit_set(id, unit(p, 0, 0), &[], &[], 0).expect("valid");
    }
    let sent = h.due(0, &holders(&[(1, at(0, 0))]), no_ships);
    let m = to(&sent, 1);
    assert_eq!(m.len(), hud::MAX_UNITS);
    for id in 30..40 {
        assert!(flags_of(&m, id).is_some(), "prominence 4 unit {id} sent");
    }
    // a slot freed goes to one not yet shown
    h.unit_remove(30);
    let m = to(&h.due(100, &holders(&[(1, at(0, 0))]), no_ships), 1);
    assert!(removed(&m, 30));
    assert_eq!(m.len(), 2);
}

#[test]
fn joiners_get_the_current_units_quest_progress_and_titles() {
    let mut h = NpcHud::default();
    h.unit_set(3, unit(4, 0, 0), &[], &[], 0).expect("valid");
    let q = Quest {
        name: b"The Long Haul".to_vec(),
        stage: b"Follow the barge".to_vec(),
        goals: vec![],
        timers: vec![],
    };
    h.quest(PlayerId(2), Some(&q)).expect("valid");
    let prog = Progress {
        track: b"main".to_vec(),
        level: 3,
        xp: 10,
        xp_next: 100,
        gain: 10,
        reason: Reason::Kill,
        level_up: false,
    };
    h.progress(PlayerId(2), &prog, false).expect("valid");
    h.title(7, Some(b"Wayfinder")).expect("valid");
    h.due(0, &holders(&[(1, at(0, 0))]), no_ships);
    // player 2 enters: everything current within the next check
    let m = to(
        &h.due(100, &holders(&[(1, at(0, 0)), (2, at(0, 0))]), no_ships),
        2,
    );
    assert!(flags_of(&m, 3).is_some());
    assert!(m.contains(&Message::Quest(Some(q.clone()))));
    assert!(m.contains(&Message::Progress(Progress {
        gain: 0,
        reason: Reason::None,
        ..prog.clone()
    })));
    assert!(m.contains(&Message::Title {
        pid: 7,
        title: Some(b"Wayfinder".to_vec())
    }));
    assert!(
        to(
            &h.due(200, &holders(&[(1, at(0, 0)), (2, at(0, 0))]), no_ships),
            2
        )
        .is_empty()
    );
    // on coming back the arena's units and titles go again; what was
    // theirs went when they left
    h.forget(PlayerId(2));
    let m = to(
        &h.due(300, &holders(&[(1, at(0, 0)), (2, at(0, 0))]), no_ships),
        2,
    );
    assert_eq!(m.len(), 2);
    assert!(flags_of(&m, 3).is_some());
    assert!(m.iter().any(|m| matches!(m, Message::Title { pid: 7, .. })));
}

#[test]
fn a_player_who_gets_a_leavers_id_gets_none_of_their_state() {
    let mut h = NpcHud::default();
    let a = PlayerId(2);
    h.unit_set(3, unit(4, 0, 0), &[a], &[a], 0).expect("valid");
    h.quest(
        a,
        Some(&Quest {
            name: b"The Long Haul".to_vec(),
            stage: vec![],
            goals: vec![],
            timers: vec![],
        }),
    )
    .expect("valid");
    let prog = Progress {
        track: b"main".to_vec(),
        level: 3,
        xp: 10,
        xp_next: 100,
        gain: 10,
        reason: Reason::Kill,
        level_up: false,
    };
    h.progress(a, &prog, true).expect("valid");
    h.title(a.0, Some(b"Wayfinder")).expect("valid");
    h.dialog(a, 3, Some(&node(1))).expect("valid");
    let m = to(&h.due(0, &holders(&[(2, at(0, 0))]), no_ships), 2);
    assert_eq!(
        flags_of(&m, 3),
        Some(unit_flags::ENGAGED | unit_flags::YOU_ARE_TARGET)
    );
    // A leaves; B connects and is given the same id
    h.forget(a);
    let b = a;
    let m = to(&h.due(1000, &holders(&[(2, at(0, 0))]), no_ships), 2);
    assert_eq!(m.len(), 1, "only the arena's unit: {m:?}");
    assert_eq!(flags_of(&m, 3), Some(0), "not A's engaged or target bits");
    assert_eq!(h.held_node(b, 3), None);
    assert_eq!(h.pick(b, pick(3, Some(1), Choice::Option(0)), 1000), None);
    assert!(h.due(1100, &holders(&[(2, at(0, 0))]), no_ships).is_empty());
}

#[test]
fn quest_changes_go_at_most_ten_a_second() {
    let mut h = NpcHud::default();
    let who = holders(&[(1, at(0, 0))]);
    let q = |stage: &str| Quest {
        name: b"Errand".to_vec(),
        stage: stage.as_bytes().to_vec(),
        goals: vec![],
        timers: vec![],
    };
    h.quest(PlayerId(1), Some(&q("one"))).expect("valid");
    assert_eq!(h.due(0, &who, no_ships).len(), 1);
    h.quest(PlayerId(1), Some(&q("two"))).expect("valid");
    h.quest(PlayerId(1), Some(&q("three"))).expect("valid");
    assert!(h.due(50, &who, no_ships).is_empty());
    assert_eq!(
        to(&h.due(100, &who, no_ships), 1),
        vec![Message::Quest(Some(q("three")))]
    );
    h.quest(PlayerId(1), None).expect("valid");
    assert_eq!(
        to(&h.due(200, &who, no_ships), 1),
        vec![Message::Quest(None)]
    );
    assert!(h.due(300, &who, no_ships).is_empty());
}

#[test]
fn hits_to_a_player_are_capped_at_twenty_a_second() {
    let mut h = NpcHud::default();
    let p = PlayerId(1);
    let n = (0..30).filter(|i| h.hit_allowed(p, 1000 + i)).count();
    assert_eq!(n, 20);
    assert!(h.hit_allowed(p, 2000), "the next second has room again");
    assert!(
        h.hit_allowed(PlayerId(2), 1500),
        "each player has their own"
    );
}

fn node(id: u16) -> Dialog {
    Dialog {
        node: id,
        text: b"Well met.".to_vec(),
        options: vec![
            DialogOption {
                text: b"Hello".to_vec(),
                enabled: true,
                reason: None,
            },
            DialogOption {
                text: b"Later".to_vec(),
                enabled: false,
                reason: Some(b"Lv 9+".to_vec()),
            },
            DialogOption {
                text: b"Bye".to_vec(),
                enabled: true,
                reason: None,
            },
        ],
    }
}

fn pick(unit: u16, node: Option<u16>, choice: Choice) -> Pick {
    Pick { unit, node, choice }
}

#[test]
fn only_an_enabled_option_of_the_node_held_is_acted_on() {
    let mut h = NpcHud::default();
    let p = PlayerId(1);
    // nothing held: dropped
    assert_eq!(h.pick(p, pick(12, Some(1), Choice::Option(0)), 0), None);
    h.dialog(p, 12, Some(&node(1))).expect("valid");
    assert_eq!(h.held_node(p, 12), Some(1));
    // another node, a disabled option, one not offered, another unit: dropped
    assert_eq!(h.pick(p, pick(12, Some(2), Choice::Option(0)), 1000), None);
    assert_eq!(h.pick(p, pick(12, Some(1), Choice::Option(1)), 1001), None);
    assert_eq!(h.pick(p, pick(12, Some(1), Choice::Option(3)), 1002), None);
    assert_eq!(h.pick(p, pick(13, Some(1), Choice::Option(0)), 1003), None);
    // the node held, enabled: acted on, and the node cleared
    let ok = pick(12, Some(1), Choice::Option(2));
    assert_eq!(h.pick(p, ok, 2000), Some(ok));
    assert_eq!(h.held_node(p, 12), None);
    assert_eq!(h.pick(p, ok, 2001), None, "no skipping back");
    // a close for the node held clears it; a HUD_DIALOG close does too
    h.dialog(p, 12, Some(&node(4))).expect("valid");
    assert_eq!(h.pick(p, pick(12, Some(3), Choice::Close), 3000), None);
    let close = pick(12, Some(4), Choice::Close);
    assert_eq!(h.pick(p, close, 3001), Some(close));
    assert_eq!(h.held_node(p, 12), None);
    h.dialog(p, 12, Some(&node(5))).expect("valid");
    h.dialog(p, 12, None).expect("valid");
    assert_eq!(h.pick(p, pick(12, Some(5), Choice::Option(0)), 3002), None);
    // an open always passes, for the module to decide
    let open = pick(12, None, Choice::Open);
    assert_eq!(h.pick(p, open, 4000), Some(open));
    // holds are per player and unit
    h.dialog(p, 12, Some(&node(6))).expect("valid");
    assert_eq!(h.held_node(PlayerId(2), 12), None);
    h.forget(p);
    assert_eq!(h.held_node(p, 12), None, "leaving clears the holds");
}

#[test]
fn picks_beyond_five_in_a_second_are_dropped_first() {
    let mut h = NpcHud::default();
    let p = PlayerId(1);
    let open = pick(12, None, Choice::Open);
    let n = (0..8)
        .filter(|i| h.pick(p, open, 5000 + i * 100).is_some())
        .count();
    assert_eq!(n, 5);
    // the rate is checked first: a valid pick in a full second is dropped
    // and its node stays held
    h.dialog(p, 12, Some(&node(1))).expect("valid");
    assert_eq!(h.pick(p, pick(12, Some(1), Choice::Option(0)), 5900), None);
    assert_eq!(h.held_node(p, 12), Some(1));
    // the window is whole seconds of server time
    assert!(
        h.pick(p, pick(12, Some(1), Choice::Option(0)), 6000)
            .is_some()
    );
}

#[test]
fn only_packs_declaring_030_or_a_later_minor_read_it() {
    assert!(hud::reads_030([0, 3, 0]));
    assert!(hud::reads_030([0, 3, 7]));
    assert!(hud::reads_030([0, 4, 0]));
    assert!(!hud::reads_030([0, 2, 9]));
    assert!(!hud::reads_030([1, 3, 0]));
}

#[test]
fn a_game_hud_field_is_read_from_the_manifest() {
    let m = |extra: &str| {
        let zip = pack_archive::build_archive("example.some-hud", "1.0.0", extra, &[]);
        pack_archive::check_archive(&zip, 1, 1)
            .expect("a valid pack")
            .manifest
            .game_hud
    };
    assert_eq!(m("game_hud = \"0.3.0\""), Some([0, 3, 0]));
    assert_eq!(m(""), None);
    // a value that isn't a version leaves the pack valid, declaring none
    assert_eq!(m("game_hud = \"three\""), None);
    assert_eq!(m("game_hud = 3"), None);
}

// ---- in a zone ----------------------------------------------------------------

const NEW_PACK: &str = "example.npc-hud";
const OLD_PACK: &str = "example.old-hud";
const ALT_PACK: &str = "example.alt-hud";

static NEW_ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(NEW_PACK, "1.0.0", "game_hud = \"0.3.0\"", &[]));
static OLD_ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(OLD_PACK, "1.0.0", "", &[]));
static ALT_ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(ALT_PACK, "1.0.0", "game_hud = \"0.3.1\"", &[]));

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
    let dir = std::env::temp_dir().join(format!("oss-hud-npc-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let global = format!(
        "[Chat]\nMessageReliable = 1\n[Packs]\nOptional = {NEW_PACK} 1.0.0, {OLD_PACK} 1.0.0, {ALT_PACK} 1.0.0\n"
    );
    let files: [(&str, &[u8]); 8] = [
        ("conf/global.conf", global.as_bytes()),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", b"[default]\ncmd_go = 1\n"),
        ("conf/staff.conf", b""),
        (
            "arenas/(default)/arena.conf",
            b"[Lua]\nHudPack = example.old-hud\n",
        ),
        (&format!("packs/{NEW_PACK}-1.0.0.zip"), &NEW_ARCHIVE[..]),
        (&format!("packs/{OLD_PACK}-1.0.0.zip"), &OLD_ARCHIVE[..]),
        (&format!("packs/{ALT_PACK}-1.0.0.zip"), &ALT_ARCHIVE[..]),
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

/// The `pack_idx` of each pack: the zone offers them in `[Packs]` order.
const NEW_IDX: u16 = 0;
const OLD_IDX: u16 = 1;
const ALT_IDX: u16 = 2;

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

thread_local! {
    /// The picks the handler was given, on this test's thread.
    static PICKS: RefCell<Vec<DialogPicked>> = const { RefCell::new(Vec::new()) };
}

fn record(_: &mut Zone, ev: &DialogPicked) {
    PICKS.with(|p| p.borrow_mut().push(*ev));
}

fn picks() -> Vec<DialogPicked> {
    PICKS.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "lua"]);
        let mut zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        hud::on_dialog_pick(&mut zone, record);
        picks();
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

    /// Ticks to the start of the next whole second.
    fn next_second(&mut self) {
        let n = 100 - self.t % 100;
        self.tick(n);
    }

    fn send(&mut self, p: PlayerId, data: &[u8]) {
        self.zone.handle_packet(p, data);
        self.tick(2);
    }

    fn frame(&mut self, p: PlayerId, f: Frame) {
        let bytes = f.encode(Via::DATAGRAM).expect("encode");
        self.send(p, &bytes);
    }

    /// Logs in, lists `packs` in its CAPS and enters the public arena.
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
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            arena: FixedStr::new(b""),
            ..Default::default()
        }
        .encode(&mut buf);
        // what the zone sent before entering; what it sends on entering is kept
        self.lo.take(p);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        assert!(self.arena(p).is_some(), "{name} is in an arena");
        p
    }

    fn arena(&self, p: PlayerId) -> Option<oss_server::arena::ArenaId> {
        self.zone.players.get(p).and_then(|x| x.arena)
    }

    /// The game HUD messages `p` was sent since the last call, with the
    /// `pack_idx` each came on.
    fn hud(&mut self, p: PlayerId) -> Vec<(u16, Message)> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&ext::TYPE))
            .filter_map(|(d, _)| {
                let f = Frame::decode(&d, Via::DATAGRAM).expect("server sends valid frames");
                match f.message {
                    ExtMessage::Data(b) => Some((
                        f.pack_idx,
                        hud::decode(&b).expect("server sends valid HUD messages"),
                    )),
                    _ => None,
                }
            })
            .collect()
    }

    fn pick(&mut self, p: PlayerId, idx: u16, pk: Pick) {
        let b = Message::Pick(pk).encode().expect("valid pick");
        self.frame(p, Frame::data(idx, b));
    }
}

fn new_pack() -> (&'static str, &'static [u8]) {
    (NEW_PACK, &NEW_ARCHIVE[..])
}

fn old_pack() -> (&'static str, &'static [u8]) {
    (OLD_PACK, &OLD_ARCHIVE[..])
}

#[test]
fn a_pick_reaches_the_handler_and_a_flood_beyond_five_a_second_is_dropped() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-tester", &[new_pack()]);
    let arena = h.arena(p).expect("arena");
    assert!(hud::dialog(&mut h.zone, p, 12, &node(1)).expect("valid"));
    h.tick(1);
    assert_eq!(
        h.hud(p),
        vec![(
            NEW_IDX,
            Message::Dialog {
                unit: 12,
                dialog: Some(node(1))
            }
        )]
    );
    h.next_second();
    let ok = pick(12, Some(1), Choice::Option(0));
    h.pick(p, NEW_IDX, ok);
    assert_eq!(
        picks(),
        vec![DialogPicked {
            player: p,
            arena,
            pick: ok
        }]
    );
    // the node is cleared: the same pick again goes nowhere
    h.pick(p, NEW_IDX, ok);
    assert!(picks().is_empty());
    h.next_second();
    let open = pick(12, None, Choice::Open);
    for _ in 0..8 {
        h.pick(p, NEW_IDX, open);
    }
    assert_eq!(picks().len(), 5);
    h.next_second();
    h.pick(p, NEW_IDX, open);
    assert_eq!(picks().len(), 1);
}

#[test]
fn a_pack_that_does_not_declare_030_gets_none_of_it() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let new = h.join("alpha-tester", &[new_pack()]);
    let old = h.join("beta-tester", &[old_pack()]);
    let arena = h.arena(new).expect("arena");
    hud::unit_set(&mut h.zone, arena, 41, unit(4, 8200, 7944), &[], &[]).expect("valid");
    hud::title(&mut h.zone, arena, new, Some(b"Wayfinder")).expect("valid");
    h.tick(20);
    let got = h.hud(new);
    assert!(
        got.iter()
            .any(|(_, m)| matches!(m, Message::Unit { id: 41, .. }))
    );
    assert!(got.iter().all(|(i, _)| *i == NEW_IDX));
    assert!(h.hud(old).is_empty(), "no 0.3.0 message for an older pack");
    // a boss banner shows as info on the older pack
    hud::banner_to(&mut h.zone, arena, Style::Boss, None, 3000, b"WARDEN").expect("valid");
    h.tick(1);
    let banner = |style| Message::Banner {
        style,
        freq: None,
        ms: 3000,
        text: b"WARDEN".to_vec(),
    };
    assert_eq!(h.hud(new), vec![(NEW_IDX, banner(Style::Boss))]);
    assert_eq!(h.hud(old), vec![(OLD_IDX, banner(Style::Info))]);
    // no dialogue for it, and its picks are ignored
    assert!(!hud::dialog(&mut h.zone, old, 12, &node(1)).expect("valid"));
    h.pick(old, OLD_IDX, pick(12, None, Choice::Open));
    assert!(picks().is_empty());
    assert!(h.hud(old).is_empty());
}

#[test]
fn joiners_get_the_units_and_titles_and_a_hit_reaches_only_the_shooter() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let a = h.join("alpha-tester", &[new_pack()]);
    let arena = h.arena(a).expect("arena");
    hud::unit_set(&mut h.zone, arena, 41, unit(4, 8200, 7944), &[a], &[a]).expect("valid");
    hud::title(&mut h.zone, arena, a, Some(b"Wayfinder")).expect("valid");
    h.tick(20);
    h.hud(a);
    // b is sent them within a second of entering
    let b = h.join("beta-tester", &[new_pack()]);
    let got: Vec<Message> = h.hud(b).into_iter().map(|(_, m)| m).collect();
    assert_eq!(
        flags_of(&got, 41),
        Some(0),
        "b is neither engaged nor targeted"
    );
    assert!(got.contains(&Message::Title {
        pid: a.0,
        title: Some(b"Wayfinder".to_vec())
    }));
    h.hud(a);
    let hit = Hit {
        unit: 41,
        part: 0,
        kind: HitKind::Hit,
        amount: 12,
        x: 8200,
        y: 7944,
    };
    h.next_second();
    let sent = (0..25)
        .filter(|_| hud::hit(&mut h.zone, a, &hit).expect("valid"))
        .count();
    assert_eq!(sent, 20);
    h.tick(1);
    assert_eq!(h.hud(a).len(), 20);
    assert!(h.hud(b).is_empty(), "a hit goes to the shooter only");
}

#[test]
fn a_pick_counts_only_on_the_pack_the_hud_is_sent_to() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    // both declare 0.3.x; the first held is the one sent to
    let p = h.join("alpha-tester", &[new_pack(), (ALT_PACK, &ALT_ARCHIVE[..])]);
    assert_eq!(hud::npc_pack(&h.zone, p).as_deref(), Some(NEW_PACK));
    assert!(hud::dialog(&mut h.zone, p, 12, &node(1)).expect("valid"));
    h.tick(1);
    assert!(h.hud(p).iter().all(|(i, _)| *i == NEW_IDX));
    h.next_second();
    let ok = pick(12, Some(1), Choice::Option(0));
    h.pick(p, ALT_IDX, ok);
    assert!(picks().is_empty(), "a pick on the other pack is ignored");
    h.pick(p, NEW_IDX, ok);
    assert_eq!(picks().len(), 1);
}
