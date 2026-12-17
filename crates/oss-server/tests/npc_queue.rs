//! The npc module's spawn queue: `MaxPerArena` and `MaxPerZone` bound the
//! engine's own spawns (spawners, respawns) and the host's (spawn lines,
//! staff), a spawn at a limit waits and is made when room frees, first come
//! first served across the zone's arenas, and `BossReserve` keeps the last
//! places under whichever limit binds for prominent NPCs. Every name, pack
//! and map here is invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::npc;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const DRONE: &str = "format = 1\nid = \"drone\"\nname = \"Drone\"\nattitude = \"neutral\"\n\
[stats]\nhp = 100\nship = 3\nspeed = 400\n\
[behaviour]\ninitial = \"w\"\nstates = [ { id = \"w\", kind = \"wander\", region = \"field\" } ]\n";

const TYRANT: &str = "format = 1\nid = \"tyrant\"\nname = \"Tyrant\"\nattitude = \"neutral\"\n\
prominence = 3\n\
[stats]\nhp = 500\nship = 5\nspeed = 300\n\
[behaviour]\ninitial = \"w\"\nstates = [ { id = \"w\", kind = \"wander\", region = \"field\" } ]\n";

/// Drones, one at a time, up to `max_alive`, a second apart.
fn spawner(max_alive: u32) -> String {
    format!(
        "[[spawner]]\nnpc = \"drone\"\nregion = \"field\"\ngroup_size = 1\n\
         max_alive = {max_alive}\nrespawn_s = 1\n"
    )
}

const GROUPS: &str = "[default]\ncmd_go = 1\ncmd_npc = 1\ncmd_npcstatus = 1\n\
[smod]\ncmd_go = 1\ncmd_npc = 1\ncmd_npcstatus = 1\nmanagenpcs\n";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A level whose `field` region is tiles 500–519 square.
fn level() -> Vec<u8> {
    use oss_formats::{Chunk, Level, Metadata, Region, RegionBitmap};
    let mut tiles = RegionBitmap::new();
    for x in 500..520 {
        for y in 500..520 {
            tiles.set(x, y, true);
        }
    }
    Level {
        metadata: Some(Metadata {
            reserved: 0,
            chunks: vec![Chunk::Region(Region::new("field", &tiles))],
        }),
        ..Level::default()
    }
    .to_bytes()
}

/// A zone with `global` in its global config, and each arena of `arenas`
/// (its directory name and `[Npc]` lines) on the drone and tyrant pack;
/// `spawners` is the pack's `spawners.toml`, if any.
fn zone(global: &str, arenas: &[(&str, &str)], spawners: Option<&str>) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-npcq-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let mut files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            format!("[Chat]\nMessageReliable = 1\n{global}").into_bytes(),
        ),
        (
            "conf/passwd.conf".into(),
            format!(
                "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[Users]\nstaffer = {}\nkeeper = {}\n",
                oss_server::modules::auth_file::hash_password("staffer", "x"),
                oss_server::modules::auth_file::hash_password("keeper", "x")
            )
            .into_bytes(),
        ),
        ("conf/groupdef.conf".into(), GROUPS.as_bytes().to_vec()),
        (
            "conf/staff.conf".into(),
            b"[(global)]\nstaffer = smod\nkeeper = smod\n".to_vec(),
        ),
        ("maps/npcq.lvl".into(), level()),
        (
            "packs/q.npcs/server/npcs/drone.npc.toml".into(),
            DRONE.as_bytes().to_vec(),
        ),
        (
            "packs/q.npcs/server/npcs/tyrant.npc.toml".into(),
            TYRANT.as_bytes().to_vec(),
        ),
    ];
    if let Some(s) = spawners {
        files.push((
            "packs/q.npcs/server/spawners.toml".into(),
            s.as_bytes().to_vec(),
        ));
    }
    for (name, npc) in arenas {
        files.push((
            format!("arenas/{name}/arena.conf"),
            format!("[General]\nMap = npcq.lvl\n[Npc]\nPacks = packs/q.npcs\n{npc}").into_bytes(),
        ));
    }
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
    _dir: TempDir,
}

impl H {
    fn new(dir: TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "shipvisual", "fake", "npc"]);
        let zone = ServerBuilder::new(&dir.0)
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

    fn send(&mut self, p: PlayerId, data: &[u8]) {
        self.zone.handle_packet(p, data);
        self.lo.collect(&mut self.zone);
    }

    /// Logs in and enters `arena` (the public one when empty), spectating.
    fn join(&mut self, name: &str, arena: &str) -> PlayerId {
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
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: if arena.is_empty() { -1 } else { -3 },
            arena: FixedStr::new(arena.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(20);
        self.lo.take(p);
        p
    }

    /// Fake players named `name`.
    fn fakes_named(&self, name: &str) -> Vec<PlayerId> {
        self.zone
            .players
            .iter()
            .filter(|p| p.kind == ClientKind::Fake && p.name == name)
            .map(|p| p.id)
            .collect()
    }

    fn arena_of(&self, p: PlayerId) -> ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|pl| pl.arena)
            .expect("in an arena")
    }

    fn command(&mut self, p: PlayerId, text: &str) -> Vec<String> {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(2);
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
            .map(|(d, _)| {
                String::from_utf8_lossy(&S2CChat::decode(&d).expect("chat").0.text).into_owned()
            })
            .collect()
    }

    /// Sends `text` as `p`'s chat without ticking, so commands from several
    /// players land between the same two ticks.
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

    /// `?npcstatus`'s spawn queue line.
    fn queue_line(&mut self, p: PlayerId) -> String {
        let said = self.command(p, "?npcstatus");
        said.into_iter()
            .find(|l| l.starts_with("Spawn queue:"))
            .expect("a queue line")
    }

    /// Ticks `n` times, failing if the arena of `p` ever has more than
    /// `most` NPCs, or the zone more than `zone_most`.
    fn tick_within(&mut self, n: u64, a: ArenaId, most: usize, zone_most: usize) {
        for _ in 0..n {
            self.tick(1);
            let here = npc::alive(&self.zone, Some(a));
            let all = npc::alive(&self.zone, None);
            assert!(here <= most, "{here} NPCs in the arena at tick {}", self.t);
            assert!(
                all <= zone_most,
                "{all} NPCs in the zone at tick {}",
                self.t
            );
        }
    }
}

#[test]
fn at_the_arena_limit_a_spawner_waits_and_spawns_when_room_frees() {
    let dir = zone(
        "",
        &[("(default)", "MaxPerArena = 2\nBossReserve = 0\n")],
        Some(&spawner(4)),
    );
    let mut h = H::new(dir);
    let staffer = h.join("staffer", "");
    let a = h.arena_of(staffer);
    h.tick_within(300, a, 2, 2);
    assert_eq!(npc::alive(&h.zone, Some(a)), 2);
    // its third drone waits for room
    assert_eq!(
        h.queue_line(staffer),
        "Spawn queue: 1 waiting: 0 drone (spawner)"
    );
    let said = h.command(staffer, "?npc kill 0");
    assert!(said.iter().any(|l| l == "NPC #0 killed."), "{said:?}");
    h.tick(2);
    assert_eq!(npc::alive(&h.zone, Some(a)), 1);
    // at its next try, within its second, it takes the place
    h.tick_within(150, a, 2, 2);
    assert_eq!(npc::alive(&h.zone, Some(a)), 2);
    // and the next one it wants waits again
    h.tick_within(150, a, 2, 2);
    assert_eq!(
        h.queue_line(staffer),
        "Spawn queue: 1 waiting: 0 drone (spawner)"
    );
}

/// Tyrants, one at a time, at most one.
const TYRANT_SPAWNER: &str = "[[spawner]]\nnpc = \"tyrant\"\nregion = \"field\"\n\
group_size = 1\nmax_alive = 1\nrespawn_s = 1\n";

/// Under `global` and `npc`, where the binding limit is 3 with a reserve
/// of 1: the spawners' drones stop at 2, and their tyrant takes the
/// reserve's place while the drones wait.
fn the_reserve_holds_under(global: &str, npc: &str) {
    let spawners = format!("{}{TYRANT_SPAWNER}", spawner(6));
    let dir = zone(global, &[("(default)", npc)], Some(&spawners));
    let mut h = H::new(dir);
    let staffer = h.join("staffer", "");
    let a = h.arena_of(staffer);
    h.tick_within(400, a, 3, 3);
    assert_eq!(npc::alive(&h.zone, Some(a)), 3, "{global} {npc}");
    assert_eq!(h.fakes_named("Tyrant").len(), 1, "{global} {npc}");
    assert_eq!(h.fakes_named("Drone").len(), 2, "{global} {npc}");
    assert_eq!(
        h.queue_line(staffer),
        "Spawn queue: 1 waiting: 0 drone (spawner)",
        "{global} {npc}"
    );
    // a staff spawn obeys the limit
    let said = h.command(staffer, "?npc spawn drone 8100 8100");
    assert!(said.iter().any(|l| l == "full"), "{global} {npc}: {said:?}");
}

#[test]
fn a_boss_spawns_from_the_reserve_at_the_arena_limit_while_drones_wait() {
    the_reserve_holds_under("", "MaxPerArena = 3\nBossReserve = 1\n");
}

#[test]
fn a_boss_spawns_from_the_reserve_at_the_zone_limit_while_drones_wait() {
    the_reserve_holds_under(
        "[Npc]\nMaxPerZone = 3\n",
        "MaxPerArena = 10\nBossReserve = 1\n",
    );
}

/// Under `global` and `npc`, where the binding limit is 3 with a reserve
/// of 1: the spawner's drones stop at 2, leaving the reserve's place, which
/// a staff spawn of a drone may take; then the limit stops staff spawns.
fn staff_spawns_take_the_reserve_under(global: &str, npc: &str) {
    let dir = zone(global, &[("(default)", npc)], Some(&spawner(6)));
    let mut h = H::new(dir);
    let staffer = h.join("staffer", "");
    let a = h.arena_of(staffer);
    h.tick_within(400, a, 2, 2);
    // the spawner's drone is refused the reserve's place, and waits
    assert_eq!(npc::alive(&h.zone, Some(a)), 2, "{global} {npc}");
    assert_eq!(
        h.queue_line(staffer),
        "Spawn queue: 1 waiting: 0 drone (spawner)",
        "{global} {npc}"
    );
    let said = h.command(staffer, "?npc spawn drone 8100 8100");
    assert!(
        said.iter().any(|l| l.starts_with("Spawned drone as #")),
        "{global} {npc}: {said:?}"
    );
    h.tick_within(200, a, 3, 3);
    assert_eq!(npc::alive(&h.zone, Some(a)), 3, "{global} {npc}");
    // at the limit: full, for an ordinary NPC and a prominent one alike
    for id in ["drone", "tyrant"] {
        let said = h.command(staffer, &format!("?npc spawn {id} 8200 8200"));
        assert!(
            said.iter().any(|l| l == "full"),
            "{global} {npc} {id}: {said:?}"
        );
    }
    h.tick_within(100, a, 3, 3);
}

#[test]
fn a_staff_spawn_takes_the_reserve_and_stops_at_the_arena_limit() {
    staff_spawns_take_the_reserve_under("", "MaxPerArena = 3\nBossReserve = 1\n");
}

#[test]
fn a_staff_spawn_takes_the_reserve_and_stops_at_the_zone_limit() {
    staff_spawns_take_the_reserve_under(
        "[Npc]\nMaxPerZone = 3\n",
        "MaxPerArena = 10\nBossReserve = 1\n",
    );
}

#[test]
fn max_per_zone_holds_across_two_arenas_and_the_first_in_line_goes_first() {
    let lines = "BossReserve = 0\nSpawn1 = drone 8100 8100\nSpawn2 = drone 8150 8150\n";
    let dir = zone(
        "[Npc]\nMaxPerZone = 3\n",
        &[("(default)", lines), ("second", lines)],
        None,
    );
    let mut h = H::new(dir);
    let staffer = h.join("staffer", "");
    let a = h.arena_of(staffer);
    assert_eq!(npc::alive(&h.zone, Some(a)), 2);
    let other = h.join("other", "second");
    let b = h.arena_of(other);
    assert_ne!(a, b);
    // the second arena's first line takes the zone's last place, and its
    // second waits
    assert_eq!(npc::alive(&h.zone, Some(b)), 1);
    assert_eq!(npc::alive(&h.zone, None), 3);
    assert_eq!(
        h.queue_line(staffer),
        "Spawn queue: 1 waiting: second drone (spawn line)"
    );
    // a staff spawn here doesn't jump the queue
    let said = h.command(staffer, "?npc spawn drone 8200 8200");
    assert!(said.iter().any(|l| l == "full"), "{said:?}");
    let said = h.command(staffer, "?npc spawn drone 8200 8200 queue");
    assert!(
        said.iter().any(|l| l == "full; queued, 2 waiting."),
        "{said:?}"
    );
    h.tick_within(50, a, 2, 3);
    // a place frees here: the second arena's line, first in the queue, takes it
    let said = h.command(staffer, "?npc despawn 0");
    assert!(said.iter().any(|l| l == "NPC #0 removed."), "{said:?}");
    h.tick_within(5, a, 2, 3);
    assert_eq!(npc::alive(&h.zone, Some(b)), 2);
    assert_eq!(npc::alive(&h.zone, Some(a)), 1);
    assert_eq!(
        h.queue_line(staffer),
        "Spawn queue: 1 waiting: 0 drone (staff)"
    );
    // and another, for the queued staff spawn
    let said = h.command(staffer, "?npc despawn 1");
    assert!(said.iter().any(|l| l == "NPC #1 removed."), "{said:?}");
    h.tick_within(5, a, 2, 3);
    assert_eq!(npc::alive(&h.zone, Some(a)), 1);
    assert_eq!(npc::alive(&h.zone, None), 3);
    assert_eq!(h.queue_line(staffer), "Spawn queue: empty");
}

/// Building a world while the worlds are taken would count the zone from
/// the empty stand-in; nothing does, and debug builds check it.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "a world was built while the worlds were taken")]
fn building_a_world_while_the_worlds_are_taken_is_caught() {
    let dir = zone(
        "",
        &[("(default)", "MaxPerArena = 2\nBossReserve = 0\n")],
        Some(&spawner(1)),
    );
    let mut h = H::new(dir);
    let staffer = h.join("staffer", "");
    let a = h.arena_of(staffer);
    h.tick(10);
    assert!(npc::has_world(&h.zone, a));
    let _taken = npc::take(&h.zone);
    let _ = npc::ensure_world(&mut h.zone, a, true);
}

/// Taking the worlds again before they are put back would hand out the
/// stand-in; debug builds check that too.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "the worlds were taken while already taken")]
fn taking_the_worlds_twice_is_caught() {
    let dir = zone(
        "",
        &[("(default)", "MaxPerArena = 2\nBossReserve = 0\n")],
        Some(&spawner(1)),
    );
    let mut h = H::new(dir);
    let staffer = h.join("staffer", "");
    let a = h.arena_of(staffer);
    h.tick(10);
    assert!(npc::has_world(&h.zone, a));
    let _taken = npc::take(&h.zone);
    let _again = npc::take(&h.zone);
}

/// Two arenas' spawners come due in the same ticks and, in the last of
/// them, want more than the zone has left: the first arena stepped spends
/// the zone's place, the second is refused and waits, and spawns when room
/// frees.
#[test]
fn spawners_due_in_two_arenas_in_the_same_tick_share_the_zone_limit() {
    let dir = zone(
        "[Npc]\nMaxPerZone = 4\n",
        &[
            ("(default)", "MaxPerArena = 10\nBossReserve = 0\n"),
            ("second", "MaxPerArena = 10\nBossReserve = 0\n"),
        ],
        Some(&spawner(2)),
    );
    let mut h = H::new(dir);
    let staffer = h.join("staffer", "");
    let a = h.arena_of(staffer);
    let keeper = h.join("keeper", "second");
    let b = h.arena_of(keeper);
    assert_ne!(a, b);
    h.tick_within(50, a, 2, 4);
    assert_eq!(npc::alive(&h.zone, Some(a)), 2);
    assert_eq!(npc::alive(&h.zone, Some(b)), 2);
    // both arenas' drones die between the same two ticks, so both spawners
    // are short from the same step, and due again in the same tick
    for (p, n) in [(staffer, 0), (staffer, 1), (keeper, 0), (keeper, 1)] {
        h.say(p, &format!("?npc kill {n}"));
    }
    h.tick_within(5, a, 2, 4);
    assert_eq!(npc::alive(&h.zone, None), 0);
    // a staff drone takes one of the zone's places before they are due
    let said = h.command(staffer, "?npc spawn drone 8100 8100");
    let staff_drone = said
        .iter()
        .find_map(|l| l.strip_prefix("Spawned drone as #")?.strip_suffix('.'))
        .unwrap_or_else(|| panic!("{said:?}"))
        .to_owned();
    assert_eq!(npc::alive(&h.zone, None), 1);
    // each spawner makes a drone a second, both in the same ticks: the
    // first time they take two of the three places left, and a second later
    // both want the last one
    h.tick_within(200, a, 3, 4);
    assert_eq!(npc::alive(&h.zone, None), 4);
    let (here, there) = (npc::alive(&h.zone, Some(a)), npc::alive(&h.zone, Some(b)));
    assert_eq!(here + there, 4, "{here} here, {there} there");
    let waiting = if here == 3 { "second" } else { "0" };
    assert_eq!(
        h.queue_line(staffer),
        format!("Spawn queue: 1 waiting: {waiting} drone (spawner)")
    );
    // the staff drone goes, and the waiting spawner takes its place at its
    // next try, within its second
    let said = h.command(staffer, &format!("?npc despawn {staff_drone}"));
    let removed = format!("NPC #{staff_drone} removed.");
    assert!(said.contains(&removed), "{said:?}");
    h.tick_within(200, a, 3, 4);
    assert_eq!(npc::alive(&h.zone, None), 4);
    assert_eq!(npc::alive(&h.zone, Some(a)), 2);
    assert_eq!(npc::alive(&h.zone, Some(b)), 2);
    assert_eq!(h.queue_line(staffer), "Spawn queue: empty");
}
