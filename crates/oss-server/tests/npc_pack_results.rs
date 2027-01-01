//! An arena's NPC packs keep their lasting results under their own pack ids
//! (npc.md, "Lasting results"): two packs in one arena with a faction of
//! the same name keep two standings, each pack's dialogue and quests set
//! its own flags, each pack's quest state is stored under its own id, and
//! removing the arena's first pack leaves the second pack's standing, flags
//! and quest state where they were. Quest state the arena's first pack
//! kept for a quest of another pack moves to that pack.
//! Every name, pack and map here is invented for the test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::common::chat_type;
use oss_proto::position::C2SPosition;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;
use oss_proto::{
    Packet,
    c2s::{self, GoArena, Login},
};

use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::npc::dialogue::Progression;
use oss_server::modules::npc::store;
use oss_server::modules::{arenaman, grants, npc, pack_archive, packrewards, persist};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const ALPHA: &str = "alpha.npcs";
const BETA: &str = "beta.npcs";

/// The first pack's NPC: a `dock` faction, a lamp flag.
const WARDEN: &str = r#"format = 1
id = "warden"
name = "Warden"
attitude = "friendly"
faction = "dock"
[stats]
hp = 500
ship = 2
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
[dialogue]
start = "s"
[[dialogue.node]]
id = "s"
text = "The warden's dock."
options = [
  { text = "For the warden.", do = "standing", arg = "dock", amount = 20, go = "s" },
  { text = "Light the warden's lamp.", do = "set_flag", arg = "lamp", go = "s" },
]
"#;

/// The second pack's NPC: a `dock` faction of its own, a lamp flag of its
/// own.
const ENVOY: &str = r#"format = 1
id = "envoy"
name = "Envoy"
attitude = "friendly"
faction = "dock"
[stats]
hp = 500
ship = 5
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
[dialogue]
start = "s"
[[dialogue.node]]
id = "s"
text = "The envoy's dock."
options = [
  { text = "For the envoy.", do = "standing", arg = "dock", amount = 30, go = "s" },
  { text = "Light the envoy's lamp.", do = "set_flag", arg = "lamp", go = "s" },
  { text = "The envoy's lamp is lit.", go = "s", if = "flag:lamp", else_text = "[Dark]" },
]
"#;

/// The second pack's quest that waits an hour.
const ERRAND: &str = r#"format = 1
id = "errand"
name = "Errand"
repeat = "always"
start = { on = "signal", name = "errand" }
[[stage]]
id = "s"
goals = [ { id = "wait", on = "elapsed", seconds = 3600 } ]
"#;

/// The second pack's quest that ends at once, with a flag and standing.
const PASS: &str = r#"format = 1
id = "pass"
name = "Pass"
repeat = "always"
start = { on = "signal", name = "pass" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [ { do = "set_flag", flag = "pass" }, { do = "standing", faction = "dock", amount = 5 } ]
"#;

/// The second pack's quest that grants a title and a look of its own
/// rewards, ids the first pack's rewards also have.
const MEDAL: &str = r#"format = 1
id = "medal"
name = "Medal"
repeat = "always"
start = { on = "signal", name = "medal" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [ { do = "title", id = "champion" }, { do = "look", id = "gilded" } ]
"#;

/// The first pack's quest that grants the same title and look of its own.
const CREST: &str = r#"format = 1
id = "crest"
name = "Crest"
repeat = "always"
start = { on = "signal", name = "crest" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [ { do = "title", id = "champion" }, { do = "look", id = "gilded" } ]
"#;

/// The second pack's quest that needs its own pack's `champion` title,
/// which it reads as `beta.npcs:champion`.
const PODIUM: &str = r#"format = 1
id = "podium"
name = "Podium"
repeat = "always"
requires = "title:champion"
start = { on = "signal", name = "podium" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [ { do = "set_flag", flag = "podium" } ]
"#;

/// The first pack's quest that needs its own `champion` title, bare.
const PLINTH: &str = r#"format = 1
id = "plinth"
name = "Plinth"
repeat = "always"
requires = "title:champion"
start = { on = "signal", name = "plinth" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [ { do = "set_flag", flag = "plinth" } ]
"#;

/// A title and a look with the same ids, which both packs' `rewards.toml`
/// register.
const REWARDS: &str = r#"
[[titles]]
id = "champion"
name = "Champion"
[[looks]]
id = "gilded"
name = "Gilded"
sheet = 1
"#;

/// The first pack's quest that keeps a time on its `time` board.
const LAP: &str = r#"format = 1
id = "lap"
name = "Lap"
repeat = "always"
start = { on = "signal", name = "lap" }
[[stage]]
id = "s"
goals = [ { id = "go", on = "elapsed", seconds = 1 } ]
[rewards]
on_complete = [ { do = "record", board = "time" } ]
"#;

/// The second pack's quest that keeps a time on a `time` board of its own.
const SPRINT: &str = r#"format = 1
id = "sprint"
name = "Sprint"
repeat = "always"
start = { on = "signal", name = "sprint" }
[[stage]]
id = "s"
goals = [ { id = "go", on = "elapsed", seconds = 2 } ]
[rewards]
on_complete = [ { do = "record", board = "time" } ]
"#;

/// Where a player stays to talk to both NPCs.
const NEAR: (i16, i16) = (8120, 8110);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// An arena's config running the pack directories `packs`, in order.
fn arena_conf(packs: &[&str]) -> String {
    let dirs: Vec<String> = packs.iter().map(|p| format!("packs/{p}")).collect();
    let mut spawns = Vec::new();
    if packs.contains(&ALPHA) {
        spawns.push("warden 8100 8100");
    }
    if packs.contains(&BETA) {
        spawns.push("envoy 8150 8100");
    }
    let spawns: String = spawns
        .iter()
        .enumerate()
        .map(|(i, s)| format!("Spawn{} = {s}\n", i + 1))
        .collect();
    format!(
        "[General]\nMap = duo.lvl\n[Npc]\nPacks = {}\n{spawns}",
        dirs.join(" ")
    )
}

/// A zone whose arena `duo` runs both packs, the first one first, and whose
/// arena `solo` runs only the first. `gate`, `bare`, `own`, `stray` and
/// `kin` run both and set `[Rpg] EntryFlag`: `gate` the second pack's lamp
/// (`beta.npcs/lamp`), `bare` and `own` the first pack's (`lamp`,
/// `alpha.npcs/lamp`), `stray` a pack no arena runs (`nowhere.npcs/lamp`),
/// and `kin` the second pack's lamp in `duo`'s arena group
/// (`ScoreGroup = duo`). The second pack's `feature.toml` is
/// `beta_feature` (none if `None`).
fn zone(beta_feature: Option<&str>) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "oss-npc-pack-results-{}-{nanos}-{n}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let mut files: Vec<(String, Vec<u8>)> = vec![
        (
            "conf/global.conf".into(),
            b"[Chat]\nMessageReliable = 1\nFloodLimit = 0\n".to_vec(),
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
            "maps/duo.lvl".into(),
            oss_formats::Level::default().to_bytes(),
        ),
        (
            format!("packs/{ALPHA}/server/npcs/warden.npc.toml"),
            WARDEN.into(),
        ),
        (
            format!("packs/{BETA}/server/npcs/envoy.npc.toml"),
            ENVOY.into(),
        ),
        (
            format!("packs/{BETA}/server/quests/errand.quest.toml"),
            ERRAND.into(),
        ),
        (
            format!("packs/{BETA}/server/quests/pass.quest.toml"),
            PASS.into(),
        ),
        (
            format!("packs/{BETA}/server/quests/medal.quest.toml"),
            MEDAL.into(),
        ),
        (
            format!("packs/{ALPHA}/server/quests/crest.quest.toml"),
            CREST.into(),
        ),
        (
            format!("packs/{BETA}/server/quests/podium.quest.toml"),
            PODIUM.into(),
        ),
        (
            format!("packs/{ALPHA}/server/quests/plinth.quest.toml"),
            PLINTH.into(),
        ),
        (
            format!("packs/{ALPHA}/server/quests/lap.quest.toml"),
            LAP.into(),
        ),
        (
            format!("packs/{BETA}/server/quests/sprint.quest.toml"),
            SPRINT.into(),
        ),
        (
            "arenas/duo/arena.conf".into(),
            arena_conf(&[ALPHA, BETA]).into(),
        ),
        ("arenas/solo/arena.conf".into(), arena_conf(&[ALPHA]).into()),
        (
            "arenas/gate/arena.conf".into(),
            format!(
                "{}[Rpg]\nEntryFlag = {BETA}/lamp\n",
                arena_conf(&[ALPHA, BETA])
            )
            .into(),
        ),
        (
            "arenas/bare/arena.conf".into(),
            format!("{}[Rpg]\nEntryFlag = lamp\n", arena_conf(&[ALPHA, BETA])).into(),
        ),
        (
            "arenas/own/arena.conf".into(),
            format!(
                "{}[Rpg]\nEntryFlag = {ALPHA}/lamp\n",
                arena_conf(&[ALPHA, BETA])
            )
            .into(),
        ),
        (
            "arenas/stray/arena.conf".into(),
            format!(
                "{}[Rpg]\nEntryFlag = nowhere.npcs/lamp\n",
                arena_conf(&[ALPHA, BETA])
            )
            .into(),
        ),
        (
            "arenas/kin/arena.conf".into(),
            format!(
                "{}[Rpg]\nEntryFlag = {BETA}/lamp\n",
                arena_conf(&[ALPHA, BETA])
            )
            .replacen("Map = duo.lvl\n", "Map = duo.lvl\nScoreGroup = duo\n", 1)
            .into(),
        ),
    ];
    if let Some(f) = beta_feature {
        files.push((format!("packs/{BETA}/feature.toml"), f.into()));
    }
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

fn modules() -> Vec<&'static str> {
    let mut m: Vec<&str> = DEFAULT_MODULES.to_vec();
    m.extend([
        "extension",
        "lua",
        "fake",
        "npc",
        "rpg",
        "shipvisual",
        "grants",
        "skins",
        "titles",
    ]);
    m
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    dir: TempDir,
}

impl H {
    fn new() -> Self {
        Self::with(None)
    }

    /// [`H::new`], with the second pack's `feature.toml`.
    fn with(beta_feature: Option<&str>) -> Self {
        Self::open(zone(beta_feature), modules())
    }

    /// A zone from `dir`, with `modules`.
    fn open(dir: TempDir, modules: Vec<&'static str>) -> Self {
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        let mut h = Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            dir,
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

    /// Logs in a classic client and enters `arena` in a ship, near both
    /// NPCs.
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
        self.go(p, arena);
        p
    }

    /// Sends `p` to `arena` in a ship, near both NPCs.
    fn go(&mut self, p: PlayerId, arena: &str) {
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: -3,
            arena: FixedStr::new(arena.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(20);
        assert!(npc::has_world(&self.zone, self.arena_of(p)), "{arena}");
        let mut buf = Vec::new();
        C2SPosition {
            x: NEAR.0,
            y: NEAR.1,
            time: self.t as u32,
            energy: 1000,
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(5);
    }

    /// The name of the arena `p` is in.
    fn arena_name(&self, p: PlayerId) -> String {
        let a = self.arena_of(p);
        self.zone.arenas.get(a).expect("arena").name.clone()
    }

    fn arena_of(&self, p: PlayerId) -> ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("in an arena")
    }

    fn prog(&self) -> std::sync::Arc<dyn Progression> {
        self.zone
            .iface::<dyn Progression>()
            .expect("the rpg module provides it")
    }

    fn standing(&self, p: PlayerId, pack: &str) -> Option<i64> {
        self.prog()
            .standing(&self.zone, p)
            .and_then(|s| s.get(&format!("{pack}/dock")).copied())
    }

    fn flags(&self, p: PlayerId, pack: &str) -> Vec<String> {
        self.prog().flags(&self.zone, p, pack).into_iter().collect()
    }

    /// Says `said` to the NPC named `name` in private messages; returns
    /// what it answered.
    fn talk(&mut self, p: PlayerId, name: &str, said: &str) -> Vec<String> {
        let a = self.arena_of(p);
        let to = self
            .zone
            .players
            .iter()
            .find(|x| x.kind == ClientKind::Fake && x.name == name && x.arena == Some(a))
            .map(|x| x.id)
            .expect("the NPC's body in the arena");
        self.lo.take(p);
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PRIVATE,
            sound: 0,
            pid: to.0 as i16,
            text: said.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(25);
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
            .filter_map(|(d, _)| {
                let c = S2CChat::decode(&d).ok()?.0;
                (c.kind == chat_type::PRIVATE)
                    .then(|| String::from_utf8_lossy(&c.text).into_owned())
            })
            .collect()
    }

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

    /// What is stored of `name`'s quest state in `pack`.
    fn stored(&self, name: &str, pack: &str) -> serde_json::Value {
        persist::with_db(&self.zone, |db| {
            store::load_quest_state(db, &store::player_key(name), pack)
        })
        .expect("persist")
        .expect("read")
        .unwrap_or_default()
    }

    /// Rewrites `duo`'s config to run `packs`, as staff would.
    fn duo_runs(&mut self, packs: &[&str]) {
        std::fs::write(self.dir.0.join("arenas/duo/arena.conf"), arena_conf(packs)).expect("write");
        arenaman::reload_config(&mut self.zone);
        self.tick(200);
    }
}

#[test]
fn two_packs_with_a_faction_of_one_name_keep_two_standings_and_their_own_flags() {
    let mut h = H::new();
    let p = h.join("dock-pilot", "duo");
    h.talk(p, "Warden", "hi");
    h.talk(p, "Warden", "1");
    h.talk(p, "Warden", "2");
    h.talk(p, "Warden", "bye");
    // the warden's lamp is not the envoy's
    let envoy = h.talk(p, "Envoy", "hi");
    assert!(envoy.iter().any(|l| l.contains("[Dark]")), "{envoy:?}");
    h.talk(p, "Envoy", "1");
    assert_eq!(h.standing(p, ALPHA), Some(20));
    assert_eq!(h.standing(p, BETA), Some(30), "a standing of its own");
    assert_eq!(h.flags(p, ALPHA), vec!["lamp".to_owned()]);
    assert_eq!(h.flags(p, BETA), Vec::<String>::new());
    h.talk(p, "Envoy", "2");
    assert_eq!(h.flags(p, BETA), vec!["lamp".to_owned()]);
    // the envoy reads its own pack's flag
    h.talk(p, "Envoy", "bye");
    let envoy = h.talk(p, "Envoy", "hi");
    assert!(
        envoy.iter().any(|l| l.starts_with("3. The envoy's lamp")),
        "{envoy:?}"
    );
    assert!(!envoy.iter().any(|l| l.contains("[Dark]")), "{envoy:?}");
}

#[test]
fn an_entry_flag_names_a_pack_s_flag_as_pack_slash_flag() {
    let mut h = H::new();
    // the first pack's lamp only
    let p = h.join("dock-pilot", "duo");
    h.talk(p, "Warden", "hi");
    h.talk(p, "Warden", "1");
    h.talk(p, "Warden", "2");
    h.talk(p, "Warden", "bye");
    assert_eq!(h.flags(p, ALPHA), vec!["lamp".to_owned()]);
    h.go(p, "gate");
    assert_eq!(h.arena_name(p), "duo", "the second pack's lamp isn't held");
    h.go(p, "bare");
    assert_eq!(h.arena_name(p), "bare", "a bare name is the first pack's");
    h.go(p, "own");
    assert_eq!(
        h.arena_name(p),
        "own",
        "the first pack named as alpha.npcs/lamp"
    );
    h.go(p, "stray");
    assert_eq!(
        h.arena_name(p),
        "own",
        "a pack the arena doesn't run: its whole name, which no one holds"
    );
    // the second pack's lamp only
    let q = h.join("lamp-pilot", "duo");
    h.talk(q, "Envoy", "hi");
    h.talk(q, "Envoy", "1");
    h.talk(q, "Envoy", "2");
    h.talk(q, "Envoy", "bye");
    assert_eq!(h.flags(q, BETA), vec!["lamp".to_owned()]);
    assert_eq!(h.flags(q, ALPHA), Vec::<String>::new());
    h.go(q, "bare");
    assert_eq!(h.arena_name(q), "duo", "the first pack's lamp isn't held");
    h.go(q, "own");
    assert_eq!(h.arena_name(q), "duo", "nor named as alpha.npcs/lamp");
    h.go(q, "gate");
    assert_eq!(h.arena_name(q), "gate", "the second pack's lamp is held");
}

#[test]
fn an_entry_flag_reads_a_per_arena_pack_s_flag_in_its_own_arena_group() {
    let mut h = H::with(Some("progress = \"arena\"\n"));
    let q = h.join("lamp-pilot", "duo");
    h.talk(q, "Envoy", "hi");
    h.talk(q, "Envoy", "1");
    h.talk(q, "Envoy", "2");
    h.talk(q, "Envoy", "bye");
    assert_eq!(
        h.flags(q, BETA),
        vec!["lamp".to_owned()],
        "kept for duo's group"
    );
    h.go(q, "gate");
    assert_eq!(h.arena_name(q), "duo", "gate's own group has no lamp");
    h.go(q, "kin");
    assert_eq!(
        h.arena_name(q),
        "kin",
        "kin shares duo's group, and its lamp"
    );
}

#[test]
fn a_quest_of_the_second_pack_keeps_its_flag_standing_and_state_under_that_pack() {
    let mut h = H::new();
    let p = h.join("dock-pilot", "duo");
    h.start_quest(p, "pass");
    h.start_quest(p, "errand");
    let states = npc::quest::states(&h.zone, p);
    assert_eq!(
        states.get("pass").map(String::as_str),
        Some("done"),
        "{states:?}"
    );
    assert_eq!(
        states.get("errand").map(String::as_str),
        Some("active"),
        "{states:?}"
    );
    assert_eq!(h.flags(p, BETA), vec!["pass".to_owned()]);
    assert_eq!(h.flags(p, ALPHA), Vec::<String>::new());
    assert_eq!(h.standing(p, BETA), Some(5));
    assert_eq!(h.standing(p, ALPHA), None);
    // leaving stores it under the quests' own pack
    h.go(p, "solo");
    let beta = h.stored("dock-pilot", BETA);
    assert_eq!(beta["quests"]["pass"], "done", "{beta}");
    assert_eq!(beta["quests"]["errand"], "failed", "{beta}");
    assert!(beta["run"]["last_end"]["pass"].is_i64(), "{beta}");
    let alpha = h.stored("dock-pilot", ALPHA);
    assert_eq!(alpha["quests"], serde_json::json!({}), "{alpha}");
}

#[test]
fn a_quest_of_the_second_pack_grants_that_pack_s_title_and_look() {
    let mut h = H::new();
    for pack in [ALPHA, BETA] {
        packrewards::register_pack_rewards(&mut h.zone, pack, REWARDS).expect("registered");
    }
    let p = h.join("dock-pilot", "duo");
    let id = |zone: &Zone, pack: &str, kind: &str, local: &str| {
        u32::from(packrewards::id(zone, pack, kind, local).expect("registered"))
    };
    let kinds = [("title", "champion"), ("skin", "gilded")];
    let mut want = Vec::new();
    for (kind, local) in kinds {
        let (alpha, beta) = (
            id(&h.zone, ALPHA, kind, local),
            id(&h.zone, BETA, kind, local),
        );
        assert_ne!(alpha, beta, "{kind}");
        want.push((kind, alpha, beta));
    }
    h.start_quest(p, "medal");
    // the second pack's items, not the first pack's of the same id: the
    // engine names them beta.npcs:champion and beta.npcs:gilded
    for &(kind, _, beta) in &want {
        assert_eq!(grants::held(&h.zone, p, kind), vec![beta], "{kind}");
    }
    // the first pack's quest still grants the first pack's, by the bare id
    h.start_quest(p, "crest");
    for &(kind, alpha, beta) in &want {
        let mut held = grants::held(&h.zone, p, kind);
        held.sort_unstable();
        let mut both = vec![alpha, beta];
        both.sort_unstable();
        assert_eq!(held, both, "{kind}");
    }
}

/// A `title:` condition in the second pack's quest reads the title that
/// pack's quest granted (`beta.npcs:champion` in the player's titles), and
/// the first pack's bare `title:` reads only the first pack's own
/// (npc 0.36.0).
#[test]
fn a_second_pack_s_title_condition_reads_the_title_its_own_quest_granted() {
    let mut h = H::new();
    for pack in [ALPHA, BETA] {
        packrewards::register_pack_rewards(&mut h.zone, pack, REWARDS).expect("registered");
    }
    let p = h.join("dock-pilot", "duo");
    h.start_quest(p, "podium");
    assert!(
        !h.flags(p, BETA).contains(&"podium".to_owned()),
        "no title yet"
    );

    h.start_quest(p, "medal");
    let beta = packrewards::id(&h.zone, BETA, "title", "champion").expect("registered");
    assert_eq!(grants::held(&h.zone, p, "title"), vec![u32::from(beta)]);
    h.start_quest(p, "podium");
    assert!(
        h.flags(p, BETA).contains(&"podium".to_owned()),
        "the second pack's quest sees the second pack's title"
    );
    h.start_quest(p, "plinth");
    assert!(
        !h.flags(p, ALPHA).contains(&"plinth".to_owned()),
        "the first pack's quest doesn't take it for its own"
    );

    h.start_quest(p, "crest");
    h.start_quest(p, "plinth");
    assert!(
        h.flags(p, ALPHA).contains(&"plinth".to_owned()),
        "its own title, once the first pack's quest grants it"
    );
}

#[test]
fn removing_the_first_pack_leaves_the_second_pack_s_results_where_they_were() {
    let mut h = H::new();
    let p = h.join("dock-pilot", "duo");
    h.talk(p, "Envoy", "hi");
    h.talk(p, "Envoy", "1");
    h.talk(p, "Envoy", "2");
    h.talk(p, "Envoy", "bye");
    h.start_quest(p, "pass");
    assert_eq!(h.standing(p, BETA), Some(35));
    h.duo_runs(&[BETA]);
    assert!(npc::has_world(&h.zone, h.arena_of(p)), "rebuilt");
    assert_eq!(h.standing(p, BETA), Some(35), "standing kept");
    let mut flags = h.flags(p, BETA);
    flags.sort();
    assert_eq!(
        flags,
        vec!["lamp".to_owned(), "pass".to_owned()],
        "flags kept"
    );
    let states = npc::quest::states(&h.zone, p);
    assert_eq!(
        states.get("pass").map(String::as_str),
        Some("done"),
        "{states:?}"
    );
    // the envoy's pack is the world's own now, and reads the same flag
    let envoy = h.talk(p, "Envoy", "hi");
    assert!(
        envoy.iter().any(|l| l.starts_with("3. The envoy's lamp")),
        "{envoy:?}"
    );
}

#[test]
fn quest_state_the_first_pack_kept_for_another_pack_s_quest_moves_to_that_pack() {
    let mut h = H::new();
    // as an arena running both packs stored it before each pack kept its own
    let old = serde_json::json!({
        "run": {"last_end": {"pass": 1_700_000_000}, "day": {}, "xp_day": {}},
        "quests": {"pass": "done", "gone": "done"},
        "records": {},
    })
    .to_string();
    persist::with_db(&h.zone, |db| {
        store::quest_init(db)?;
        store::save_quest_state(db, "dock-pilot", ALPHA, &old)
    })
    .expect("persist")
    .expect("saved");
    let p = h.join("dock-pilot", "duo");
    let states = npc::quest::states(&h.zone, p);
    assert_eq!(
        states.get("pass").map(String::as_str),
        Some("done"),
        "{states:?}"
    );
    h.go(p, "solo");
    let beta = h.stored("dock-pilot", BETA);
    assert_eq!(beta["quests"]["pass"], "done", "{beta}");
    assert_eq!(beta["run"]["last_end"]["pass"], 1_700_000_000, "{beta}");
    let alpha = h.stored("dock-pilot", ALPHA);
    assert_eq!(alpha["quests"].get("pass"), None, "{alpha}");
    // a quest no pack here has a file of stays with the pack it was read from
    assert_eq!(alpha["quests"]["gone"], "done", "{alpha}");
}

#[test]
fn the_second_pack_keeps_its_flags_at_its_own_progress_scope() {
    let mut h = H::with(Some("progress = \"arena\"\n"));
    let p = h.join("dock-pilot", "duo");
    h.talk(p, "Envoy", "hi");
    h.talk(p, "Envoy", "2");
    assert_eq!(h.flags(p, BETA), vec!["lamp".to_owned()]);
    let scopes: Vec<String> = persist::with_db(&h.zone, |db| {
        let mut st = db.prepare("SELECT scope FROM npc_progress WHERE pack = ?1")?;
        let rows = st.query_map([BETA], |r| r.get(0))?;
        rows.collect::<Result<Vec<String>, _>>()
    })
    .expect("persist")
    .expect("read");
    assert_eq!(
        scopes,
        vec!["arena:duo".to_owned()],
        "the arena group's record"
    );
}

/// Stores `data` as `name`'s quest state in `pack`.
fn seed(h: &H, name: &str, pack: &str, data: serde_json::Value) {
    persist::with_db(&h.zone, |db| {
        store::quest_init(db)?;
        store::save_quest_state(db, name, pack, &data.to_string())
    })
    .expect("persist")
    .expect("saved");
}

/// `name`'s best time on each board, as the zone keeps it (the server has
/// made the table).
fn times(h: &H, name: &str) -> std::collections::BTreeMap<String, i64> {
    persist::with_db(&h.zone, |db| store::load_records(db, name))
        .expect("persist")
        .expect("read")
}

#[test]
fn quest_state_is_kept_as_it_is_while_the_quest_tables_can_t_be_made() {
    let mut h = H::new();
    persist::with_db(&h.zone, |db| {
        db.execute_batch(
            "CREATE TABLE npc_quest_state (player TEXT NOT NULL, pack TEXT NOT NULL, \
             data TEXT NOT NULL, PRIMARY KEY (player, pack))",
        )?;
        store::save_quest_state(
            db,
            "dock-pilot",
            BETA,
            r#"{"quests": {"sprint": "done"}, "records": {"time": 500}}"#,
        )?;
        // the fold can't write the quest state again, so the tables aren't
        // made when the player joins
        db.execute_batch(
            "CREATE TRIGGER stop BEFORE UPDATE ON npc_quest_state \
             BEGIN SELECT RAISE(ABORT, 'stopped'); END",
        )
    })
    .expect("persist")
    .expect("saved");
    let p = h.join("dock-pilot", "duo");
    persist::with_db(&h.zone, |db| db.execute_batch("DROP TRIGGER stop"))
        .expect("persist")
        .expect("dropped");
    // leaving stores what is in play, once the tables can be made
    h.go(p, "solo");
    let beta = h.stored("dock-pilot", BETA);
    assert_eq!(beta["quests"]["sprint"], "done", "{beta}");
    assert_eq!(times(&h, "dock-pilot")["time"], 500);
}

#[test]
fn legacy_times_two_packs_kept_fold_into_one_best_for_the_zone() {
    let mut h = H::new();
    // as a server before this stored them: in each pack's quest state, the
    // quest host's tables made but the times not yet folded
    persist::with_db(&h.zone, |db| {
        db.execute_batch(
            "CREATE TABLE npc_quest_state (player TEXT NOT NULL, pack TEXT NOT NULL, \
             data TEXT NOT NULL, PRIMARY KEY (player, pack))",
        )?;
        store::save_quest_state(db, "dock-pilot", ALPHA, r#"{"records": {"time": 900}}"#)?;
        store::save_quest_state(
            db,
            "dock-pilot",
            BETA,
            r#"{"records": {"time": 500, "loop": 70}}"#,
        )
    })
    .expect("persist")
    .expect("saved");
    let p = h.join("dock-pilot", "duo");
    h.go(p, "solo");
    assert_eq!(
        times(&h, "dock-pilot"),
        [("loop".to_owned(), 70), ("time".to_owned(), 500)].into()
    );
    assert_eq!(h.stored("dock-pilot", ALPHA).get("records"), None);
    assert_eq!(h.stored("dock-pilot", BETA).get("records"), None);
}

#[test]
fn overlapping_runs_of_two_packs_quests_keep_one_best_on_their_board() {
    let mut h = H::new();
    let p = h.join("dock-pilot", "duo");
    // beta's two-second sprint starts first; alpha's one-second lap
    // finishes first, and its time is the best on `time`
    h.start_quest(p, "sprint");
    h.tick(20);
    h.start_quest(p, "lap");
    h.tick(300);
    let states = npc::quest::states(&h.zone, p);
    assert_eq!(
        states.get("lap").map(String::as_str),
        Some("done"),
        "{states:?}"
    );
    assert_eq!(
        states.get("sprint").map(String::as_str),
        Some("done"),
        "{states:?}"
    );
    let best = times(&h, "dock-pilot")["time"];
    assert!((1000..1500).contains(&best), "the lap's time: {best}");
    // one best for the zone: an arena running only alpha has it too, and a
    // slower lap there doesn't replace it
    h.go(p, "solo");
    h.start_quest(p, "lap");
    h.tick(150);
    assert_eq!(times(&h, "dock-pilot")["time"], best);
    // removing a pack moves no time
    h.duo_runs(&[BETA]);
    h.go(p, "duo");
    assert_eq!(times(&h, "dock-pilot")["time"], best);
    // nor is it in any pack's quest state
    assert_eq!(h.stored("dock-pilot", ALPHA).get("records"), None);
    assert_eq!(h.stored("dock-pilot", BETA).get("records"), None);
}

#[test]
fn quest_state_for_another_pack_stays_with_the_first_while_that_pack_s_record_is_unreadable() {
    let mut h = H::new();
    seed(
        &h,
        "dock-pilot",
        ALPHA,
        serde_json::json!({"quests": {"pass": "done"}, "run": {"last_end": {"pass": 1_700_000_000}}}),
    );
    persist::with_db(&h.zone, |db| {
        store::save_quest_state(db, "dock-pilot", BETA, "[not an object]")
    })
    .expect("persist")
    .expect("saved");
    let p = h.join("dock-pilot", "duo");
    h.go(p, "solo");
    let alpha = h.stored("dock-pilot", ALPHA);
    assert_eq!(alpha["quests"]["pass"], "done", "{alpha}");
    assert_eq!(alpha["run"]["last_end"]["pass"], 1_700_000_000, "{alpha}");
}

/// The second pack's quest that grants a banner by its bare key, `laurel`.
const PENNANT: &str = r#"format = 1
id = "pennant"
name = "Pennant"
repeat = "always"
start = { on = "signal", name = "pennant" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [ { do = "grant_banner", banner = "laurel" } ]
"#;

/// The second pack's quest that grants a banner by a bare key, `thistle`,
/// that no banner pack has.
const THISTLE: &str = r#"format = 1
id = "thistle"
name = "Thistle"
repeat = "always"
start = { on = "signal", name = "thistle" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [ { do = "grant_banner", banner = "thistle" } ]
"#;

/// The title and look the packs' quests grant, as an NPC pack's
/// `server/rewards.toml` lists them.
const NPC_REWARDS: &str = r#"
[[titles]]
id = "champion"
text = "Champion"
[[looks]]
id = "gilded"
name = "Gilded"
sheet = "assets/gilded.png"
ships = [1]
"#;

/// Two banner packs, each with a banner of the key `laurel`.
const BANNER_PACKS: [&str; 2] = ["alpha.banners", "beta.banners"];

/// A 24 by 8 banner strip of two frames.
const BANNER_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 24, 0, 0, 0, 8, 8, 3, 0,
    0, 0, 212, 127, 207, 81, 0, 0, 0, 9, 80, 76, 84, 69, 0, 0, 0, 0, 0, 0, 0, 0, 0, 131, 99, 233,
    192, 0, 0, 0, 18, 73, 68, 65, 84, 120, 156, 99, 96, 68, 2, 76, 72, 128, 97, 104, 73, 0, 0, 111,
    8, 1, 33, 95, 237, 235, 225, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

impl H {
    /// A zone with both banner packs installed, the second NPC pack's
    /// `server/rewards.toml` listing `uses` in its `uses_banners` (and the
    /// title and look of [`NPC_REWARDS`], which the merged pack's quests
    /// name), and its
    /// quests `pennant` and `thistle`. The first NPC pack has no
    /// `rewards.toml`, so the merged pack's `uses_banners` are the second
    /// pack's.
    fn with_banner_packs(uses: &[&str]) -> Self {
        let dir = zone(None);
        let conf = dir.0.join("conf/global.conf");
        let mut global = std::fs::read_to_string(&conf).expect("global.conf");
        let optional: Vec<String> = BANNER_PACKS.iter().map(|p| format!("{p} 1.0.0")).collect();
        global.push_str(&format!(
            "[Packs]\nOptional = {}\n[Banners]\nPacks = {}\n",
            optional.join(", "),
            BANNER_PACKS.join(" ")
        ));
        std::fs::write(&conf, global).expect("global.conf");
        for pack in BANNER_PACKS {
            let zip = pack_archive::build_archive(
                pack,
                "1.0.0",
                "cosmetic = true\n[[banner]]\nid = 1\nkey = \"laurel\"\nname = \"Laurel\"\n\
                 frames = \"assets/laurel.png\"\nhold = 12\n",
                &[("assets/laurel.png", BANNER_PNG)],
            );
            std::fs::write(dir.0.join(format!("packs/{pack}-1.0.0.zip")), zip).expect("zip");
        }
        let used: Vec<String> = uses.iter().map(|p| format!("\"{p}\"")).collect();
        for (path, text) in [
            (
                "server/rewards.toml".to_owned(),
                format!("uses_banners = [{}]\n{NPC_REWARDS}", used.join(", ")),
            ),
            (
                "server/quests/pennant.quest.toml".to_owned(),
                PENNANT.into(),
            ),
            (
                "server/quests/thistle.quest.toml".to_owned(),
                THISTLE.into(),
            ),
        ] {
            std::fs::write(dir.0.join(format!("packs/{BETA}/{path}")), text).expect("write");
        }
        // grants before banners and titles, as a zone loads it: a grant
        // kind needs it
        let mut m = modules();
        m.retain(|&x| x != "grants");
        let at = m.iter().position(|&x| x == "persist").expect("persist");
        m.insert(at + 1, "grants");
        Self::open(dir, m)
    }

    /// The zone's id of banner pack `pack`'s `laurel`.
    fn laurel(&self, pack: &str) -> u32 {
        grants::find(&self.zone, "banner", &format!("{pack}/laurel")).expect("installed")
    }

    /// What the quest engine of `p`'s arena was last given of their ledger.
    fn sent(&self, p: PlayerId) -> serde_json::Value {
        npc::quest::sent_ledger(&self.zone, self.arena_of(p), p).expect("in the engine")
    }

    /// The banners the quest engine of `p`'s arena was last given of them.
    fn sent_banners(&self, p: PlayerId) -> Vec<String> {
        let mut out: Vec<String> = self.sent(p)["banners"]
            .as_array()
            .expect("banners")
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        out.sort_unstable();
        out
    }

    /// The banner `p` wears, as the banners module keeps it: 0 their own,
    /// else a banner pack banner's id; `None` before any choice.
    fn worn(&self, p: PlayerId) -> Option<i64> {
        let name = self.zone.players.get(p).expect("there").name.clone();
        persist::with_db(&self.zone, |db| {
            db.query_row(
                "SELECT choice FROM banner_choices WHERE name = ?1",
                [&name],
                |r| r.get::<_, i64>(0),
            )
            .ok()
        })
        .expect("persist")
    }
}

#[test]
fn a_quest_of_the_second_pack_grants_a_bare_banner_key_from_that_pack_s_banner_packs() {
    let mut h = H::with_banner_packs(&["beta.banners"]);
    let (alpha, beta) = (h.laurel("alpha.banners"), h.laurel("beta.banners"));
    assert_ne!(alpha, beta);
    let p = h.join("dock-pilot", "duo");
    // the engine names it beta.npcs:laurel; the second pack uses only
    // beta.banners, which has it
    h.start_quest(p, "pennant");
    assert_eq!(grants::held(&h.zone, p, "banner"), vec![beta]);
    // worn, being the first, in the zone; the engine wore it too, and is
    // not told otherwise
    assert_eq!(h.worn(p), Some(i64::from(beta)));
    // the engine is given it by its reference, and as the second pack's
    // quests name it, so it is not granted again
    h.tick(150);
    assert_eq!(
        h.sent_banners(p),
        ["beta.banners/laurel", "beta.npcs:laurel"]
    );
    assert_eq!(h.sent(p).get("wearing"), None);
}

#[test]
fn a_bare_banner_key_several_or_none_of_the_pack_s_banner_packs_have_is_not_granted() {
    // both banner packs the second pack uses have `laurel`: it names no
    // banner (npc 0.39.0)
    let mut h = H::with_banner_packs(&["alpha.banners", "beta.banners"]);
    let p = h.join("dock-pilot", "duo");
    h.start_quest(p, "pennant");
    assert!(grants::held(&h.zone, p, "banner").is_empty());
    assert_eq!(h.worn(p), None, "the choice changed");
    // the engine wore it at once, being the first: it is taken off there
    // too, and the engine holds no banner
    h.tick(150);
    assert_eq!(h.sent(p)["wearing"], "still");
    assert!(h.sent_banners(p).is_empty());
    // neither has `thistle`: no banner either, and not the pack's own
    // reward of that key, as npc 0.38.0 fell back to
    packrewards::register_pack_rewards(
        &mut h.zone,
        BETA,
        "[[banners]]\nid = \"thistle\"\nname = \"Thistle\"\n",
    )
    .expect("registered");
    assert!(packrewards::id(&h.zone, BETA, "banner", "thistle").is_some());
    let q = h.join("kelp-pilot", "duo");
    h.start_quest(q, "thistle");
    assert!(grants::held(&h.zone, q, "banner").is_empty());
    assert_eq!(h.worn(q), None, "the choice changed");
    h.tick(150);
    assert_eq!(h.sent(q)["wearing"], "still");
    assert!(h.sent_banners(q).is_empty());
    // what the engine was given of `wearing` stays across later ticks
    h.tick(150);
    assert_eq!(h.sent(p)["wearing"], "still");
}
