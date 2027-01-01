//! The quest host (`oss_server::modules::npc::quest`), through a zone: quests
//! started from dialogue, progress as `HUD_QUEST` and as messages to a
//! classic client, what lasts by name (and what doesn't: world flags), the
//! triggers and actions it carries, the order of a death's triggers, and
//! what an arena with no running quest is fed. Every name, pack and map here
//! is invented for the test.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use oss_npc::engine::KillMode;
use oss_npc::quest::{ARENA_FLAG, Trigger};
use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message as ExtMessage, PackEntry, Via};
use oss_proto::position::C2SPosition;
use oss_proto::s2c::{
    self, BallPosition, Bricks, ChatBody, FlagLocation, PrizeReceive, S2CChat, ToggleObjects,
    WarpTo,
};
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::lua::hud::{self, Message, Quest};
use oss_server::lua::ledger::Store;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::balls::{self, BallFire, BallPickup, BallState, Goal};
use oss_server::modules::bots::BotMark;
use oss_server::modules::core as core_mod;
use oss_server::modules::flagcore::{
    self, Cleanup, FlagGain, FlagLost, FlagOnMap, FlagState, GainHow,
};
use oss_server::modules::game::{self, Attach, GreenPickup, KillAnnounced};
use oss_server::modules::npc::dialogue::Progression;
use oss_server::modules::npc::quest;
use oss_server::modules::stats::{Stats, stat};
use oss_server::modules::watchdamage;
use oss_server::modules::{grants, items, npc, pack_archive, packrewards, persist};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId, Ship};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;

const HUD_PACK: &str = "example.quest-hud";

static HUD_ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(HUD_PACK, "1.0.0", "game_hud = \"0.3.0\"", &[]));

/// The zone's default group, as shipped.
const SHIPPED_DEFAULT_GROUP: &[u8] = include_bytes!("../../../zone/conf/groupdef.dir/default");

const SKIFF: &str = r#"format = 1
id = "skiff"
name = "Skiff"
attitude = "neutral"
[stats]
hp = 100
ship = 3
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
"#;

const BARGE: &str = r#"format = 1
id = "barge"
name = "Barge"
attitude = "neutral"
flight = "drone"
[stats]
hp = 100
ship = 4
speed = 200
[behaviour]
initial = "p"
states = [ { id = "p", kind = "patrol", path = "lane", loop = "pingpong" } ]
"#;

const WARDEN: &str = r#"format = 1
id = "warden"
name = "Warden"
attitude = "friendly"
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
text = "The harbour needs hands."
options = [
  { text = "Sweep the skiffs.", do = "start_quest", arg = "skiffs", go = "s" },
  { text = "Raise the tide.", do = "start_quest", arg = "tide", go = "s" },
  { text = "Light the lantern.", do = "start_quest", arg = "lantern", go = "s" },
  { text = "Claim the bounty.", do = "start_quest", arg = "bounty", go = "s" },
  { text = "Report.", go = "t" },
  { text = "Try the sweep again.", if = "quest:skiffs = failed", else_text = "(locked)", go = "s" },
]
[[dialogue.node]]
id = "t"
text = "At ease."
options = [ { text = "Dismissed.", go = "s" } ]
"#;

const BOSUN: &str = r#"format = 1
id = "bosun"
name = "Bosun"
attitude = "friendly"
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
text = "Orders?"
options = [
  { text = "Duel a foe.", do = "start_quest", arg = "duel", go = "s" },
  { text = "Drill.", do = "start_quest", arg = "drill", go = "s" },
  { text = "Take the sloop.", do = "start_quest", arg = "sloop", go = "s" },
  { text = "Muster the crew.", do = "start_quest", arg = "muster", go = "s" },
  { text = "Sweep news.", if = "quest:skiffs = active", else_text = "(locked)", go = "s" },
]
"#;

const KEEPER: &str = r#"format = 1
id = "keeper"
name = "Keeper"
attitude = "friendly"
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
text = "The lamp is lit."
options = [ { text = "Watch the ferry.", do = "start_quest", arg = "ferry", go = "s" } ]
"#;

const HARBOUR_PLACES: &str = r#"[rect]
tower = { x = 8800, y = 8000, w = 200, h = 200 }
drop_zone = { x = 8480, y = 8480, w = 160, h = 160 }
goal_mouth = { x = 8484, y = 8644, w = 8, h = 8 }
[point]
moor = [8300, 8300]
[path]
lane = [[8300, 8300], [8600, 8300], [8600, 8600]]
stair = [[9000, 9000], [10600, 10600]]
ramp = [[9000, 9400], [10600, 11000]]
"#;

/// The canal: the barge's lane alone.
const CANAL_PLACES: &str = r#"[path]
lane = [[8100, 8600], [8600, 8600]]
"#;

/// The lock: the barge's lane, and a gate around where it starts.
const LOCK_PLACES: &str = r#"[rect]
gate = { x = 8050, y = 8550, w = 100, h = 100 }
[path]
lane = [[8100, 8600], [8600, 8600]]
"#;

const LIGHTHOUSE_PLACES: &str = r#"[rect]
pier_box = { x = 8560, y = 8560, w = 80, h = 80 }
[point]
pier = [8600, 8600]
[path]
lane = [[8100, 8600], [8600, 8600]]
"#;

/// Two kills, then a cooldown of an hour; every skiff's death without a
/// player's kill counts toward an optional goal of five.
const SKIFFS: &str = r#"format = 1
id = "skiffs"
name = "Skiff Sweep"
repeat = "always"
cooldown_s = 3600
start = { on = "signal", name = "sweep" }
[[stage]]
id = "hunt"
text = "Sink two skiffs."
goals = [
  { id = "sink", on = "kill", npc = "skiff", count = 2, text = "Skiffs sunk" },
  { id = "lost", on = "npc_death", npc = "skiff", count = 5, optional = true, text = "Skiffs lost" },
]
"#;

/// Sets a world flag for 30 seconds.
const TIDE: &str = r#"format = 1
id = "tide"
name = "High Tide"
repeat = "always"
start = { on = "signal", name = "tide" }
[[stage]]
id = "rise"
on_enter = [ { do = "world_flag", flag = "high_tide", for = 30 }, { do = "complete" } ]
"#;

/// Starts only while the flag is set.
const LANTERN: &str = r#"format = 1
id = "lantern"
name = "Lantern Watch"
repeat = "always"
requires = "world:high_tide"
start = { on = "signal", name = "lantern" }
[[stage]]
id = "lit"
on_enter = [ { do = "complete" } ]
"#;

/// Once only.
const BOUNTY: &str = r#"format = 1
id = "bounty"
name = "Skiff Bounty"
start = { on = "signal", name = "bounty" }
[[stage]]
id = "hunt"
text = "Sink a skiff."
goals = [ { id = "sink", on = "kill", npc = "skiff", text = "Skiff sunk" } ]
"#;

/// An event that spawns a raider and ends three seconds on, whoever is in
/// it by then.
const RAID: &str = r#"format = 1
id = "raid"
name = "Raid"
kind = "event"
start = { on = "world", flag = "raid" }
[[stage]]
id = "s"
on_enter = [ { do = "spawn", npc = "skiff", at = "moor", ref = "raider" } ]
goals = [ { id = "go", on = "elapsed", seconds = 3 } ]
"#;

/// Spawns its decoy at each report to the warden; done by sinking the
/// latest.
const DECOY: &str = r#"format = 1
id = "decoy"
name = "Decoy"
repeat = "always"
start = { on = "signal", name = "decoy" }
[[stage]]
id = "s"
rules = [ { on = "talk", npc = "warden", node = "t", do = [ { do = "spawn", npc = "skiff", at = "moor", ref = "decoy" } ] } ]
goals = [ { id = "sunk", on = "kill", npc = "@decoy", text = "Decoy sunk" } ]
"#;

/// Spawns its scout, and sends it away at a report to the warden.
const RECALL: &str = r#"format = 1
id = "recall"
name = "Recall"
repeat = "always"
start = { on = "signal", name = "recall" }
[[stage]]
id = "s"
on_enter = [ { do = "spawn", npc = "skiff", at = "moor", ref = "scout" } ]
rules = [ { on = "talk", npc = "warden", node = "t", do = [ { do = "despawn", npc = "@scout" } ] } ]
goals = [ { id = "sunk", on = "kill", npc = "@scout", text = "Scout sunk" } ]
"#;

/// Spawns its scout, and at a report to the warden sends away every
/// skiff by NPC id (not by `@ref`).
const PURGE: &str = r#"format = 1
id = "purge"
name = "Purge"
repeat = "always"
start = { on = "signal", name = "purge" }
[[stage]]
id = "s"
on_enter = [ { do = "spawn", npc = "skiff", at = "moor", ref = "scout" } ]
rules = [ { on = "talk", npc = "warden", node = "t", do = [ { do = "despawn", npc = "skiff" } ] } ]
goals = [ { id = "wait", on = "elapsed", seconds = 3600 } ]
"#;

/// Spawns sixteen skiffs, each under its own ref, and a seventeenth at a
/// report to the warden: one more than may wait for room.
const SWARM: &str = r#"format = 1
id = "swarm"
name = "Swarm"
repeat = "always"
start = { on = "signal", name = "swarm" }
[[stage]]
id = "s"
on_enter = [ { do = "spawn", npc = "skiff", at = "moor", ref = "s1" }, { do = "spawn", npc = "skiff", at = "moor", ref = "s2" }, { do = "spawn", npc = "skiff", at = "moor", ref = "s3" }, { do = "spawn", npc = "skiff", at = "moor", ref = "s4" }, { do = "spawn", npc = "skiff", at = "moor", ref = "s5" }, { do = "spawn", npc = "skiff", at = "moor", ref = "s6" }, { do = "spawn", npc = "skiff", at = "moor", ref = "s7" }, { do = "spawn", npc = "skiff", at = "moor", ref = "s8" }, { do = "spawn", npc = "skiff", at = "moor", ref = "s9" }, { do = "spawn", npc = "skiff", at = "moor", ref = "s10" }, { do = "spawn", npc = "skiff", at = "moor", ref = "s11" }, { do = "spawn", npc = "skiff", at = "moor", ref = "s12" }, { do = "spawn", npc = "skiff", at = "moor", ref = "s13" }, { do = "spawn", npc = "skiff", at = "moor", ref = "s14" }, { do = "spawn", npc = "skiff", at = "moor", ref = "s15" }, { do = "spawn", npc = "skiff", at = "moor", ref = "s16" } ]
rules = [ { on = "talk", npc = "warden", node = "t", do = [ { do = "spawn", npc = "skiff", at = "moor", ref = "s17" } ] } ]
goals = [ { id = "wait", on = "elapsed", seconds = 3600 } ]
"#;

/// Raises the raid: sets its world flag.
const ALARM: &str = r#"format = 1
id = "alarm"
name = "Alarm"
repeat = "always"
start = { on = "signal", name = "alarm" }
[[stage]]
id = "s"
on_enter = [ { do = "world_flag", flag = "raid", for = 10 }, { do = "complete" } ]
"#;

/// A foe of its own: kills and deaths of it counted apart.
const DUEL: &str = r#"format = 1
id = "duel"
name = "Harbour Duel"
repeat = "always"
start = { on = "signal", name = "duel" }
[[stage]]
id = "fight"
text = "Face the foe."
on_enter = [ { do = "spawn", npc = "skiff", at = "moor", ref = "foe" } ]
rules = [ { on = "npc_death", npc = "@foe", do = [ { do = "message", text = "The foe went down." } ] } ]
goals = [
  { id = "won", on = "kill", npc = "@foe", count = 2, text = "Foe sunk" },
  { id = "lost", on = "npc_death", npc = "@foe", count = 2, optional = true, text = "Foe lost" },
]
"#;

/// Done by dying.
const DRILL: &str = r#"format = 1
id = "drill"
name = "Fire Drill"
repeat = "always"
start = { on = "signal", name = "drill" }
[[stage]]
id = "down"
text = "Go down with the ship."
goals = [ { id = "down", on = "death", text = "Gone down" } ]
"#;

/// Starts for a living player entering the tower.
const PATROL: &str = r#"format = 1
id = "patrol"
name = "Tower Watch"
repeat = "always"
start = { on = "enter", region = "tower" }
[[stage]]
id = "watch"
text = "Keep watch."
goals = [ { id = "n", on = "kill", npc = "skiff", count = 99 } ]
"#;

/// Only in ship 3.
const SLOOP: &str = r#"format = 1
id = "sloop"
name = "Sloop Run"
repeat = "always"
requires = "ship = 3"
start = { on = "signal", name = "sloop" }
[[stage]]
id = "go"
on_enter = [ { do = "complete" } ]
"#;

/// Starts on a change to ship 4, and spawns three skiffs.
const RALLY: &str = r#"format = 1
id = "rally"
name = "Rally"
repeat = "always"
start = { on = "ship_change", ship = 4 }
[[stage]]
id = "rally"
on_enter = [ { do = "spawn_group", npc = "skiff", at = "moor", size = 3 } ]
goals = [ { id = "n", on = "kill", npc = "skiff", count = 99 } ]
"#;

/// Done on a ship change into spectator mode: the spectator ship is 9
/// (npc 0.27.0).
const SPECTATE: &str = r#"format = 1
id = "spectate"
name = "Spectate"
repeat = "always"
start = { on = "signal", name = "spectate" }
[[stage]]
id = "go"
text = "Spectate."
goals = [ { id = "spec", on = "ship_change", if = "ship >= 9", text = "Spectating" } ]
"#;

/// Only for a spectator: the spectator ship is 9 (npc 0.27.0), however the
/// player came to spectate.
const LOOKOUT: &str = r#"format = 1
id = "lookout"
name = "Lookout"
repeat = "always"
requires = "ship >= 9"
start = { on = "signal", name = "lookout" }
[[stage]]
id = "go"
on_enter = [ { do = "complete" } ]
"#;

/// The host's actions, a `talk` and a `choice`, under a time limit.
const MUSTER: &str = r#"format = 1
id = "muster"
name = "Muster"
repeat = "always"
time_limit = 65
start = { on = "signal", name = "muster" }
[[stage]]
id = "gather"
text = "Muster at the moor."
on_enter = [
  { do = "spawn", npc = "skiff", at = "moor", ref = "mate" },
  { do = "spawn_group", npc = "skiff", at = [8300, 8360], size = 2 },
  { do = "banner", text = "All hands!" },
  { do = "message", text = "Crew, assemble." },
]
goals = [ { id = "hail", on = "talk", npc = "warden", node = "t", text = "Report to the warden" } ]
next = "dismiss"
[[stage]]
id = "dismiss"
text = "Dismiss the crew."
on_enter = [ { do = "bark", npc = "@mate", text = "Aye aye!" }, { do = "despawn", npc = "@mate" } ]
goals = [ { id = "ok", on = "choice", npc = "warden", node = "t", option = 0, text = "Dismiss them" } ]
"#;

/// An NPC reaching a named point, then a point given as pixels.
const FERRY: &str = r#"format = 1
id = "ferry"
name = "Ferry Run"
repeat = "always"
start = { on = "signal", name = "ferry" }
[[stage]]
id = "out"
text = "Watch the barge reach the pier."
goals = [ { id = "pier", on = "npc_arrive", npc = "barge", at = "pier", text = "At the pier" } ]
next = "back"
[[stage]]
id = "back"
text = "Watch it come back."
goals = [ { id = "home", on = "npc_arrive", npc = "barge", at = [8100, 8600], text = "Back home" } ]
"#;

/// An event whose area is picked, named `@dock`.
const WATCH: &str = r#"format = 1
id = "watch"
name = "Pier Watch"
kind = "event"
start = { on = "schedule", every_s = 60, pick_region = ["pier_box"], ref = "dock" }
[[stage]]
id = "wait"
text = "The barge must reach the pier."
goals = [ { id = "in", on = "npc_arrive", npc = "barge", at = "@dock", text = "Barge in" } ]
"#;

/// An `lvz` action whose object id is not a number: the pack check refuses
/// it (npc 0.14.0).
const BAD_LVZ: &str = r#"format = 1
id = "bad_lvz"
name = "Bad LVZ"
start = { on = "signal", name = "bad" }
[[stage]]
id = "s"
on_enter = [ { do = "lvz", show = "not-a-number" } ]
"#;

/// Drops bricks along the lane, twice (the second is a no-op), clears them
/// at the warden's report, and is done by sinking a skiff.
const BRICKWALL: &str = r#"format = 1
id = "brickwall"
name = "Brick Wall"
repeat = "always"
start = { on = "signal", name = "brickwall" }
[[stage]]
id = "wall"
on_enter = [ { do = "bricks", id = "lane" }, { do = "bricks", id = "lane" } ]
rules = [ { on = "talk", npc = "warden", node = "t", do = [ { do = "clear_bricks", id = "lane" } ] } ]
goals = [ { id = "done", on = "kill", npc = "skiff", text = "Sink one" } ]
"#;

/// Shows two LVZ objects, one to the arena and one to its participants,
/// and hides them at the warden's report.
const FLARE: &str = r#"format = 1
id = "flare"
name = "Flare"
repeat = "always"
start = { on = "signal", name = "flare" }
[[stage]]
id = "lit"
on_enter = [
  { do = "lvz", show = "1", to = "arena" },
  { do = "lvz", show = "2", to = "participants" },
]
rules = [ { on = "talk", npc = "warden", node = "t", do = [
  { do = "lvz", hide = "1", to = "arena" },
  { do = "lvz", hide = "2", to = "participants" },
] } ]
goals = [ { id = "never", on = "kill", npc = "skiff", count = 99 } ]
"#;

/// Shows the highest object id the spec allows (0-32767).
const HI_LVZ: &str = r#"format = 1
id = "hi_lvz"
name = "High LVZ"
repeat = "always"
start = { on = "signal", name = "hi_lvz" }
[[stage]]
id = "s"
on_enter = [ { do = "lvz", show = "32767", to = "participants" } ]
"#;

const BUOY: &str = r#"format = 1
id = "buoy"
name = "Buoy"
attitude = "neutral"
[stats]
hp = 100
ship = 5
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
"#;

const SPAR: &str = r#"format = 1
id = "spar"
name = "Spar"
attitude = "neutral"
[stats]
hp = 100
ship = 6
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
"#;

const HULK: &str = r#"format = 1
id = "hulk"
name = "Hulk"
attitude = "neutral"
[stats]
hp = 10000000
ship = 7
[behaviour]
initial = "i"
states = [ { id = "i", kind = "idle" } ]
"#;

/// Starts for everyone present on any hulk's death, and is done at once.
const SALVAGE: &str = r#"format = 1
id = "salvage"
name = "Salvage"
repeat = "always"
auto_join = true
start = { on = "npc_death", npc = "hulk" }
[[stage]]
id = "seen"
on_enter = [ { do = "complete" } ]
"#;

/// Never starts (a hulk's health only falls), but has the hulks' health
/// read while the arena is idle.
const GAUGE: &str = r#"format = 1
id = "gauge"
name = "Gauge"
start = { on = "npc_hp", npc = "hulk", above = 0.99 }
[[stage]]
id = "seen"
on_enter = [ { do = "complete" } ]
"#;

/// Done by coming near the buoy, which never moves.
const BEACON: &str = r#"format = 1
id = "beacon"
name = "Beacon"
repeat = "always"
start = { on = "signal", name = "beacon" }
[[stage]]
id = "reach"
goals = [ { id = "lit", on = "near", npc = "buoy", radius = 100, text = "Reach the buoy" } ]
"#;

/// Starts for everyone present on any spar's death, and is done at once.
const WRECK: &str = r#"format = 1
id = "wreck"
name = "Wreck Watch"
repeat = "always"
auto_join = true
start = { on = "npc_death", npc = "spar" }
[[stage]]
id = "seen"
on_enter = [ { do = "complete" } ]
"#;

/// A message to its participants as it starts.
const HAIL: &str = r#"format = 1
id = "hail"
name = "Hail"
repeat = "always"
start = { on = "signal", name = "hail" }
[[stage]]
id = "s"
on_enter = [ { do = "message", text = "Hail." } ]
goals = [ { id = "never", on = "kill", npc = "buoy", count = 99 } ]
"#;

/// Started by coming into the gate, done by coming near the barge.
const LOCKGATE: &str = r#"format = 1
id = "lockgate"
name = "Lock Gate"
repeat = "always"
start = { on = "enter", region = "gate" }
[[stage]]
id = "reach"
goals = [ { id = "tow", on = "near", npc = "barge", radius = 60, text = "Reach the barge" } ]
"#;

/// A message to its participants, and failed at once.
const SQUALL: &str = r#"format = 1
id = "squall"
name = "Squall"
repeat = "always"
start = { on = "signal", name = "squall" }
[[stage]]
id = "s"
on_enter = [ { do = "message", text = "Squall." }, { do = "fail" } ]
"#;

/// Done by coming near the barge on its lane.
const TOWLINE: &str = r#"format = 1
id = "towline"
name = "Towline"
repeat = "always"
start = { on = "signal", name = "towline" }
[[stage]]
id = "reach"
goals = [ { id = "tow", on = "near", npc = "barge", radius = 60, text = "Reach the barge" } ]
"#;

/// A second of hauling, to run while the barge patrols.
const HAUL: &str = r#"format = 1
id = "haul"
name = "Haul"
repeat = "always"
start = { on = "signal", name = "haul" }
[[stage]]
id = "s"
goals = [ { id = "go", on = "elapsed", seconds = 1 } ]
"#;

/// A message and a banner each time a participant enters or leaves the
/// shallows.
const CHATTER: &str = r#"format = 1
id = "chatter"
name = "Chatter"
repeat = "always"
start = { on = "signal", name = "chatter" }
[[stage]]
id = "talk"
rules = [
  { on = "enter", region = "shallows", do = [ { do = "message", text = "Splash." }, { do = "banner", text = "Ahoy!" } ] },
  { on = "leave", region = "shallows", do = [ { do = "message", text = "Splash." }, { do = "banner", text = "Ahoy!" } ] },
]
goals = [ { id = "never", on = "kill", npc = "buoy", count = 99 } ]
"#;

/// A ball carried, dropped or scored.
const BALL_CARRY: &str = r#"format = 1
id = "ballcarry"
name = "Ball Carry"
repeat = "always"
start = { on = "signal", name = "ballcarry" }
[[stage]]
id = "go"
text = "Carry a ball."
goals = [ { id = "carry", on = "ball_carry", text = "Ball carried" } ]
"#;

const BALL_GOAL: &str = r#"format = 1
id = "ballgoal"
name = "Ball Goal"
repeat = "always"
start = { on = "signal", name = "ballgoal" }
[[stage]]
id = "go"
text = "Score a goal."
goals = [ { id = "goal", on = "ball_goal", text = "Ball in" } ]
"#;

/// A ball dropped in the drop zone.
const BALL_DROP_AT: &str = r#"format = 1
id = "balldropat"
name = "Ball Drop"
repeat = "always"
start = { on = "signal", name = "balldropat" }
[[stage]]
id = "go"
text = "Drop a ball in the drop zone."
goals = [ { id = "drop", on = "ball_drop", at = "drop_zone", text = "Ball dropped" } ]
"#;

/// A goal scored in the goal mouth, a few pixels around the centre of tile
/// (530, 540).
const BALL_GOAL_AT: &str = r#"format = 1
id = "ballgoalat"
name = "Ball Goal At"
repeat = "always"
start = { on = "signal", name = "ballgoalat" }
[[stage]]
id = "go"
text = "Score in the goal mouth."
goals = [ { id = "goal", on = "ball_goal", at = "goal_mouth", text = "Ball in" } ]
"#;

const FLAG_PICKUP: &str = r#"format = 1
id = "flagpickup"
name = "Flag Pickup"
repeat = "always"
start = { on = "signal", name = "flagpickup" }
[[stage]]
id = "go"
text = "Take a flag."
goals = [ { id = "taken", on = "flag_pickup", text = "Flag taken" } ]
"#;

const FLAG_DROP: &str = r#"format = 1
id = "flagdrop"
name = "Flag Drop"
repeat = "always"
start = { on = "signal", name = "flagdrop" }
[[stage]]
id = "go"
text = "Drop a flag in the zone."
goals = [ { id = "dropped", on = "flag_drop", at = "drop_zone", text = "Flag dropped" } ]
"#;

/// Done when a flag, any flag, is carried into the drop zone (npc 0.25.0).
const FLAG_TO: &str = r#"format = 1
id = "flagto"
name = "Flag To"
repeat = "always"
start = { on = "signal", name = "flagto" }
[[stage]]
id = "go"
text = "Carry a flag to the zone."
goals = [ { id = "there", on = "ball_carry", to = "drop_zone", text = "Flag there" } ]
"#;

/// Spawns a flag at the mooring; done when it is carried into the drop zone.
const FLAG_HOLD: &str = r#"format = 1
id = "flaghold"
name = "Flag Hold"
repeat = "always"
start = { on = "signal", name = "flaghold" }
[[stage]]
id = "go"
text = "Carry the pennant to the zone."
on_enter = [ { do = "spawn_flag", at = "moor", ref = "pennant" } ]
goals = [ { id = "there", on = "ball_carry", ball = "@pennant", to = "drop_zone", text = "Pennant there" } ]
"#;

const PRIZE_QUEST: &str = r#"format = 1
id = "prizequest"
name = "Prize"
repeat = "always"
start = { on = "signal", name = "prizequest" }
[[stage]]
id = "go"
text = "Take a Thor."
goals = [ { id = "got", on = "prize", kind = "thor", text = "Thor taken" } ]
"#;

const ATTACH_QUEST: &str = r#"format = 1
id = "attachquest"
name = "Attach"
repeat = "always"
start = { on = "signal", name = "attachquest" }
[[stage]]
id = "go"
text = "Attach to a host."
goals = [ { id = "mounted", on = "attach", text = "Attached" } ]
"#;

/// Done only untouched: a reported hit fails it.
const UNTOUCHED: &str = r#"format = 1
id = "untouched"
name = "Untouched"
repeat = "always"
start = { on = "signal", name = "untouched" }
[[stage]]
id = "run"
text = "Don't get hit."
rules = [ { on = "hit_taken", do = [ { do = "fail", text = "You were hit." } ] } ]
goals = [ { id = "ok", on = "elapsed", seconds = 3600 } ]
"#;

/// Spawns a ball at the mooring and is done when that ball is carried.
const CRATE: &str = r#"format = 1
id = "crate"
name = "Crate Run"
repeat = "always"
start = { on = "signal", name = "crate" }
[[stage]]
id = "go"
text = "Carry the crate."
on_enter = [ { do = "spawn_ball", at = "moor", ref = "crate" } ]
goals = [ { id = "carry", on = "ball_carry", ball = "@crate", text = "Crate carried" } ]
rules = [ { on = "talk", npc = "warden", node = "t", do = [ { do = "fail" } ] } ]
"#;

/// Keeps bricks along the lane, and fails at the warden's report.
const SLIPWAY: &str = r#"format = 1
id = "slipway"
name = "Slipway"
repeat = "always"
start = { on = "signal", name = "slipway" }
[[stage]]
id = "wall"
on_enter = [ { do = "bricks", id = "lane" } ]
rules = [ { on = "talk", npc = "warden", node = "t", do = [ { do = "fail" } ] } ]
goals = [ { id = "never", on = "kill", npc = "skiff", count = 99 } ]
"#;

/// Keeps a whole set of bricks (MAX_BRICKS) along the stair.
const STAIRS: &str = r#"format = 1
id = "stairs"
name = "Stairs"
repeat = "always"
start = { on = "signal", name = "stairs" }
[[stage]]
id = "wall"
on_enter = [ { do = "bricks", id = "stair" } ]
goals = [ { id = "never", on = "kill", npc = "skiff", count = 99 } ]
"#;

/// Keeps a whole set of bricks (MAX_BRICKS) along the ramp.
const RAMP: &str = r#"format = 1
id = "ramp"
name = "Ramp"
repeat = "always"
start = { on = "signal", name = "ramp" }
[[stage]]
id = "wall"
on_enter = [ { do = "bricks", id = "ramp" } ]
goals = [ { id = "never", on = "kill", npc = "skiff", count = 99 } ]
"#;

/// Spawns one ball more than an arena holds.
const CRATES: &str = r#"format = 1
id = "crates"
name = "Crate Pile"
repeat = "always"
start = { on = "signal", name = "crates" }
[[stage]]
id = "go"
on_enter = [
  { do = "spawn_ball", at = "moor" }, { do = "spawn_ball", at = "moor" },
  { do = "spawn_ball", at = "moor" }, { do = "spawn_ball", at = "moor" },
  { do = "spawn_ball", at = "moor" }, { do = "spawn_ball", at = "moor" },
  { do = "spawn_ball", at = "moor" }, { do = "spawn_ball", at = "moor" },
  { do = "spawn_ball", at = "moor" },
]
goals = [ { id = "never", on = "kill", npc = "skiff", count = 99 } ]
"#;

/// Spawns a flag at the mooring and is done when that flag is taken.
const STANDARD: &str = r#"format = 1
id = "standard"
name = "Standard"
repeat = "always"
start = { on = "signal", name = "standard" }
[[stage]]
id = "go"
text = "Take the standard."
on_enter = [ { do = "spawn_flag", at = "moor", ref = "standard" } ]
goals = [ { id = "taken", on = "flag_pickup", flag = "@standard", text = "Standard taken" } ]
"#;

/// Gives a Thor.
const GIFT: &str = r#"format = 1
id = "gift"
name = "Gift"
repeat = "always"
start = { on = "signal", name = "gift" }
[[stage]]
id = "s"
on_enter = [ { do = "prize", kind = "thor" } ]
"#;

/// Warps to the tower.
const HOP: &str = r#"format = 1
id = "hop"
name = "Hop"
repeat = "always"
start = { on = "signal", name = "hop" }
[[stage]]
id = "s"
on_enter = [ { do = "warp", to = "tower" } ]
"#;

/// Plays sound 7 to its participants and sound 9 to the arena.
const CHIME: &str = r#"format = 1
id = "chime"
name = "Chime"
repeat = "always"
start = { on = "signal", name = "chime" }
[[stage]]
id = "s"
on_enter = [ { do = "sound", id = "7" }, { do = "sound", id = "9", to = "arena" } ]
"#;

const SHOAL_PLACES: &str = r#"[rect]
shallows = { x = 8000, y = 8000, w = 100, h = 100 }
"#;

const SPAWNS: &str = "Spawn1 = warden 8100 8100\nSpawn2 = bosun 8150 8100\nSpawn3 = skiff 8400 8400\n\
Spawn4 = skiff 8450 8400\nSpawn5 = skiff 8500 8400\nSpawn6 = skiff 8550 8400\nSpawn7 = skiff 8600 8400\n";
const NEAR: (i16, i16) = (8120, 8110);
const TOWER: (i16, i16) = (8900, 8100);
/// Rewards of each kind, one quest a kind, for the `mint` arena.
const WAGES: &str = r#"format = 1
id = "wages"
name = "Wages"
repeat = "always"
start = { on = "signal", name = "wages" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [ { do = "give_xp", amount = 40 } ]
"#;

const PURSE: &str = r#"format = 1
id = "purse"
name = "Purse"
repeat = "always"
start = { on = "signal", name = "purse" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [ { do = "give_credits", amount = 75 } ]
"#;

const COINS: &str = r#"format = 1
id = "coins"
name = "Coins"
repeat = "always"
start = { on = "signal", name = "coins" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [ { do = "give_item", item = "old_coin", count = 3 } ]
"#;

/// Takes two coins, from a player the zone's ledger says holds two.
const DUES: &str = r#"format = 1
id = "dues"
name = "Dues"
repeat = "always"
requires = "items:old_coin >= 2"
start = { on = "signal", name = "dues" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [ { do = "take_item", item = "old_coin", count = 2 } ]
"#;

const GUILD: &str = r#"format = 1
id = "guild"
name = "Guild"
repeat = "always"
start = { on = "signal", name = "guild" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [ { do = "standing", faction = "guild", amount = 400 } ]
"#;

const PASS: &str = r#"format = 1
id = "pass"
name = "Pass"
repeat = "always"
start = { on = "signal", name = "pass" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [ { do = "set_flag", flag = "pass" } ]
"#;

/// Starts only for a player with the pass.
const GATE: &str = r#"format = 1
id = "gate"
name = "Gate"
repeat = "always"
requires = "flag:pass"
start = { on = "signal", name = "gate" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
"#;

const STRONGBOX: &str = r#"format = 1
id = "strongbox"
name = "Strongbox"
repeat = "always"
start = { on = "signal", name = "strongbox" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [ { do = "loot", table = "strongbox" } ]
"#;

/// Starts only for a player holding ten coins, more than a hull holds.
const VAULT: &str = r#"format = 1
id = "vault"
name = "Vault"
repeat = "always"
requires = "items:old_coin >= 10"
start = { on = "signal", name = "vault" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
"#;

/// Keeps the time to finish on the `sprint` board: done once the player
/// leaves the sprint's start.
const SPRINT: &str = r#"format = 1
id = "sprint"
name = "Sprint"
repeat = "always"
start = { on = "signal", name = "sprint" }
[[stage]]
id = "s"
goals = [ { id = "go", on = "elapsed", seconds = 3 } ]
[rewards]
on_complete = [ { do = "record", board = "sprint" } ]
"#;

/// Keeps the time to finish on the `sprint` board, faster.
const DASH: &str = r#"format = 1
id = "dash"
name = "Dash"
repeat = "always"
start = { on = "signal", name = "dash" }
[[stage]]
id = "s"
goals = [ { id = "go", on = "elapsed", seconds = 1 } ]
[rewards]
on_complete = [ { do = "record", board = "sprint" } ]
"#;

/// A title, a look and a banner of the `mint` pack's rewards.
const CROWN: &str = r#"format = 1
id = "crown"
name = "Crown"
repeat = "always"
start = { on = "signal", name = "crown" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [
  { do = "title", id = "champion" },
  { do = "look", id = "gilded" },
  { do = "grant_banner", banner = "laurel" },
]
"#;

/// A banner of the `regalia.banners` banner pack, by its reference.
const REGALIA: &str = r#"format = 1
id = "regalia"
name = "Regalia"
repeat = "always"
start = { on = "signal", name = "regalia" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
[rewards]
on_complete = [ { do = "grant_banner", banner = "regalia.banners/laurel" } ]
"#;

/// Starts only for a champion.
const HERALD: &str = r#"format = 1
id = "herald"
name = "Herald"
repeat = "always"
requires = "title:champion"
start = { on = "signal", name = "herald" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
"#;

/// The `mint` pack's rewards, as its `rewards.toml` registers them.
const MINT_REWARDS: &str = r#"
[[titles]]
id = "champion"
name = "Champion"
[[looks]]
id = "gilded"
name = "Gilded"
sheet = 1
[[banners]]
id = "laurel"
name = "Laurel"
"#;

/// The mint's places: the till, far from where players come in.
const MINT_PLACES: &str = r#"[rect]
till = { x = 9000, y = 9000, w = 200, h = 200 }
"#;

/// Solo (the default): the starter alone.
const ERRAND: &str = r#"format = 1
id = "errand"
name = "Errand"
repeat = "always"
start = { on = "signal", name = "errand" }
[[stage]]
id = "s"
goals = [ { id = "go", on = "elapsed", seconds = 1 } ]
[rewards]
on_complete = [ { do = "give_xp", amount = 10 } ]
"#;

/// A party of two: the starter and one teammate near them.
const CREW: &str = r#"format = 1
id = "crew"
name = "Crew"
repeat = "always"
who = "party"
party_max = 2
join_range = 400
start = { on = "signal", name = "crew" }
[[stage]]
id = "s"
goals = [ { id = "go", on = "elapsed", seconds = 1 } ]
[rewards]
on_complete = [ { do = "give_xp", amount = 10 } ]
"#;

/// An event, ten minutes after the engine starts, at the till: whoever is
/// there, and whoever comes while it runs (`nearby`, which only an event
/// may have).
const ROLL_CALL: &str = r#"format = 1
id = "roll_call"
name = "Till Muster"
kind = "event"
who = "nearby"
join_range = 300
start = { on = "schedule", every_s = 600, pick_region = ["till"] }
[[stage]]
id = "s"
goals = [ { id = "go", on = "elapsed", seconds = 3 } ]
[rewards]
on_complete = [ { do = "give_xp", amount = 10 } ]
"#;

/// Everyone in the arena.
const LEVY: &str = r#"format = 1
id = "levy"
name = "Levy"
repeat = "always"
who = "arena"
start = { on = "signal", name = "levy" }
[[stage]]
id = "s"
goals = [ { id = "go", on = "elapsed", seconds = 1 } ]
[rewards]
on_complete = [ { do = "give_xp", amount = 10 } ]
"#;

/// Two seconds alone, to fill the instance limit.
const TALLY: &str = r#"format = 1
id = "tally"
name = "Tally"
repeat = "always"
start = { on = "signal", name = "tally" }
[[stage]]
id = "s"
goals = [ { id = "go", on = "elapsed", seconds = 2 } ]
"#;

/// Options shown only with the `mint` rewards.
const MINTER: &str = r#"format = 1
id = "minter"
name = "Minter"
attitude = "friendly"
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
text = "The mint is open."
options = [
  { text = "Guild hall.", if = "standing:guild >= 400", else_text = "(no standing)", go = "s" },
  { text = "Through the gate.", if = "flag:pass", else_text = "(no pass)", go = "s" },
  { text = "Count the coins.", if = "items:old_coin >= 3", else_text = "(no coins)", go = "s" },
]
"#;

/// Sure drops of points, credits and a coin, and a coin never won.
const STRONGBOX_LOOT: &str = r#"drops = [
  { points = 30 },
  { credits = 20 },
  { item = "old_coin", count = 1 },
  { item = "old_coin", count = 4, chance = 0.0 },
]
"#;

/// Waits five seconds, then gives experience and credits: an attempt
/// still running when a test changes a member.
const SHIFT: &str = r#"format = 1
id = "shift"
name = "Shift"
repeat = "always"
start = { on = "signal", name = "shift" }
[[stage]]
id = "s"
goals = [ { id = "ok", on = "elapsed", seconds = 5 } ]
[rewards]
on_complete = [ { do = "give_xp", amount = 40 }, { do = "give_credits", amount = 75 } ]
"#;

/// The quest host's wall clock when a test's zone first opens, in seconds
/// since the epoch: the engines' clock reads it, never the real time.
const WALL: i64 = 1_900_000_000;
const COOLING: &str = "Skiff Sweep: not started: it is cooling down.";
const NO_LANTERN: &str = "Lantern Watch: not started: you don't meet its requirements.";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(data).into()
}

/// A tiny LVZ holding two map objects, ids 1 and 2.
fn lvz() -> Vec<u8> {
    use oss_formats::lvz::{CLV2, Lvz, ObjectSection, Section};
    use oss_proto::objects::ObjectData;
    let section = ObjectSection {
        version: CLV2,
        objects: vec![ObjectData::map(1, 100, 200), ObjectData::map(2, 100, 200)],
        images: Vec::new(),
    };
    Lvz {
        sections: vec![Section::objects(&section)],
    }
    .to_bytes()
}

/// A zone whose arena `harbour` (and its numbered copies) runs
/// `packs/harbour.npcs`, `cove` runs it with no spawn lines and no boss
/// reserve, `reef` with no spawn lines and the default reserve, and
/// `lighthouse` runs `packs/lighthouse.npcs`, and `shoal` runs
/// `packs/shoal.npcs`, and `yard` runs `packs/yard.npcs`, and `quay` runs
/// the harbour pack with `quest.lvz` and a short brick time, `pitch` runs
/// it with one ball of the zone's own, `court` with `points_goal`, `pier`
/// with a warzone flag game of no flags, `turf` with a turf game, and
/// `slip` with the shortest brick time (`BrickTime = 0`). `canal` runs
/// `packs/canal.npcs` (a patrolling barge, quests started only by the
/// host's triggers) and `lock` `packs/lock.npcs` (the barge, and a quest
/// the engine starts on entering a region). `mint` runs `packs/mint.npcs`
/// (a reward of each kind) with the items module, whose catalogue has the
/// `old_coin`. `npc` goes into the global `[Npc]` section.
fn zone(npc: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("oss-npc-quest-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let global = format!(
        "[Chat]\nMessageReliable = 1\nFloodLimit = 0\n[Packs]\nOptional = {HUD_PACK} 1.0.0\n\
         [Items]\nStartMoney = 100\nCategory1 = Salvage\n\
         [Item1]\nName = Old Coin\nKey = old_coin\nCategory = 1\nBuy = 5\nSell = 1\nShips = all\nMax = 9\n\
         [Npc]\n{npc}\n"
    );
    let harbour =
        format!("[General]\nMap = quest.lvl\n[Npc]\nPacks = packs/harbour.npcs\n{SPAWNS}");
    let cove = "[General]\nMap = quest.lvl\n[Npc]\nPacks = packs/harbour.npcs\nBossReserve = 0\n";
    let reef = "[General]\nMap = quest.lvl\n[Npc]\nPacks = packs/harbour.npcs\n";
    let lighthouse = "[General]\nMap = quest.lvl\n[Npc]\nPacks = packs/lighthouse.npcs\n\
        Spawn1 = keeper 8100 8100\nSpawn2 = barge 8100 8600\n";
    let canal = "[General]\nMap = quest.lvl\n[Npc]\nPacks = packs/canal.npcs\n\
        Spawn1 = barge 8100 8600\n";
    let lock = "[General]\nMap = quest.lvl\n[Npc]\nPacks = packs/lock.npcs\n\
        Spawn1 = barge 8100 8600\n";
    let mint = "[General]\nMap = quest.lvl\n[Modules]\nAttachModules = items\n\
        [Npc]\nPacks = packs/mint.npcs\nSpawn1 = minter 8100 8100\n";
    let shoal = "[General]\nMap = quest.lvl\n[Npc]\nPacks = packs/shoal.npcs\n\
        Spawn1 = buoy 8300 8300\nSpawn2 = spar 8600 8300\nSpawn3 = spar 8650 8300\n";
    let yard = "[General]\nMap = quest.lvl\n[Npc]\nPacks = packs/yard.npcs\n\
        Spawn1 = hulk 8300 8700\nSpawn2 = hulk 8400 8700\n";
    let broken = "[General]\nMap = quest.lvl\n[Npc]\nPacks = packs/broken.npcs\n";
    let quay = format!(
        "[General]\nMap = quest.lvl\nLevelFiles = quest.lvz\n[Brick]\nBrickTime = 200\n\
         [Npc]\nPacks = packs/harbour.npcs\n{SPAWNS}"
    );
    let slip = format!(
        "[General]\nMap = quest.lvl\n[Brick]\nBrickTime = 0\n[Npc]\nPacks = packs/harbour.npcs\n{SPAWNS}"
    );
    let pitch = format!(
        "[General]\nMap = quest.lvl\n[Soccer]\nBallCount = 1\n[Npc]\nPacks = packs/harbour.npcs\n{SPAWNS}"
    );
    let pier = format!(
        "[General]\nMap = quest.lvl\n[Modules]\nAttachModules = fg_wz\n[Flag]\nFlagCount = 0\nCarryFlags = 1\n\
         [Npc]\nPacks = packs/harbour.npcs\n{SPAWNS}"
    );
    let court = format!(
        "[General]\nMap = quest.lvl\n[Modules]\nAttachModules = points_goal\n\
         [Npc]\nPacks = packs/harbour.npcs\n{SPAWNS}"
    );
    let turf = format!(
        "[General]\nMap = quest.lvl\n[Modules]\nAttachModules = fg_turf\n\
         [Npc]\nPacks = packs/harbour.npcs\n{SPAWNS}"
    );
    let h = "packs/harbour.npcs/server";
    let l = "packs/lighthouse.npcs/server";
    let s = "packs/shoal.npcs/server";
    let c = "packs/canal.npcs/server";
    let k = "packs/lock.npcs/server";
    let m = "packs/mint.npcs/server";
    let y = "packs/yard.npcs/server";
    let b = "packs/broken.npcs/server";
    let files: Vec<(String, Vec<u8>)> = vec![
        ("conf/global.conf".into(), global.into_bytes()),
        (
            "conf/passwd.conf".into(),
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\n#include groupdef.dir/default\n".to_vec(),
        ),
        (
            "conf/groupdef.dir/default".into(),
            SHIPPED_DEFAULT_GROUP.to_vec(),
        ),
        (
            "maps/quest.lvl".into(),
            oss_formats::Level::default().to_bytes(),
        ),
        ("maps/quest.lvz".into(), lvz()),
        (format!("packs/{HUD_PACK}-1.0.0.zip"), HUD_ARCHIVE.clone()),
        ("arenas/harbour/arena.conf".into(), harbour.into_bytes()),
        ("arenas/cove/arena.conf".into(), cove.into()),
        ("arenas/reef/arena.conf".into(), reef.into()),
        ("arenas/lighthouse/arena.conf".into(), lighthouse.into()),
        ("arenas/shoal/arena.conf".into(), shoal.into()),
        ("arenas/yard/arena.conf".into(), yard.into()),
        ("arenas/broken/arena.conf".into(), broken.into()),
        ("arenas/quay/arena.conf".into(), quay.into()),
        ("arenas/pitch/arena.conf".into(), pitch.into()),
        ("arenas/slip/arena.conf".into(), slip.into()),
        ("arenas/canal/arena.conf".into(), canal.into()),
        ("arenas/lock/arena.conf".into(), lock.into()),
        ("arenas/mint/arena.conf".into(), mint.into()),
        (
            "arenas/proving/arena.conf".into(),
            "[General]\nMap = quest.lvl\n[Npc]\nPacks = packs/proving.npcs\n\
             Spawn1 = marshal 8100 8100\n"
                .into(),
        ),
        (
            "arenas/berth/arena.conf".into(),
            "[General]\nMap = quest.lvl\n[Npc]\nPacks = packs/harbour.npcs\nMaxPerArena = 2\n\
             BossReserve = 0\nSpawn1 = warden 8100 8100\nSpawn2 = skiff 8400 8400\n"
                .into(),
        ),
        (
            "arenas/counter/arena.conf".into(),
            format!("{mint}QuestQueue = 0\n").into_bytes(),
        ),
        (
            "arenas/strongroom/arena.conf".into(),
            format!("{mint}[Rpg]\nEntryFlag = pass\n").into_bytes(),
        ),
        (
            "arenas/cellar/arena.conf".into(),
            format!("{mint}[Rpg]\nEntryFlag = key\n").into_bytes(),
        ),
        (
            "arenas/booth/arena.conf".into(),
            format!("{mint}QuestQueue = -3\n").into_bytes(),
        ),
        (
            "arenas/hall/arena.conf".into(),
            format!("{mint}QuestQueue = 100\n").into_bytes(),
        ),
        ("arenas/pier/arena.conf".into(), pier.into()),
        ("arenas/court/arena.conf".into(), court.into()),
        ("arenas/turf/arena.conf".into(), turf.into()),
        (format!("{h}/npcs/skiff.npc.toml"), SKIFF.into()),
        (format!("{h}/npcs/warden.npc.toml"), WARDEN.into()),
        (format!("{h}/npcs/bosun.npc.toml"), BOSUN.into()),
        (format!("{h}/places.toml"), HARBOUR_PLACES.into()),
        (format!("{h}/quests/skiffs.quest.toml"), SKIFFS.into()),
        (format!("{h}/quests/tide.quest.toml"), TIDE.into()),
        (format!("{h}/quests/lantern.quest.toml"), LANTERN.into()),
        (format!("{h}/quests/bounty.quest.toml"), BOUNTY.into()),
        (format!("{h}/quests/duel.quest.toml"), DUEL.into()),
        (format!("{h}/quests/drill.quest.toml"), DRILL.into()),
        (format!("{h}/quests/patrol.quest.toml"), PATROL.into()),
        (format!("{h}/quests/sloop.quest.toml"), SLOOP.into()),
        (format!("{h}/quests/rally.quest.toml"), RALLY.into()),
        (format!("{h}/quests/spectate.quest.toml"), SPECTATE.into()),
        (format!("{h}/quests/lookout.quest.toml"), LOOKOUT.into()),
        (format!("{h}/quests/muster.quest.toml"), MUSTER.into()),
        (format!("{h}/quests/raid.quest.toml"), RAID.into()),
        (format!("{h}/quests/alarm.quest.toml"), ALARM.into()),
        (format!("{h}/quests/decoy.quest.toml"), DECOY.into()),
        (format!("{h}/quests/recall.quest.toml"), RECALL.into()),
        (format!("{h}/quests/purge.quest.toml"), PURGE.into()),
        (format!("{h}/quests/swarm.quest.toml"), SWARM.into()),
        (
            format!("{h}/quests/ballcarry.quest.toml"),
            BALL_CARRY.into(),
        ),
        (format!("{h}/quests/ballgoal.quest.toml"), BALL_GOAL.into()),
        (
            format!("{h}/quests/balldropat.quest.toml"),
            BALL_DROP_AT.into(),
        ),
        (
            format!("{h}/quests/ballgoalat.quest.toml"),
            BALL_GOAL_AT.into(),
        ),
        (
            format!("{h}/quests/flagpickup.quest.toml"),
            FLAG_PICKUP.into(),
        ),
        (format!("{h}/quests/flagdrop.quest.toml"), FLAG_DROP.into()),
        (format!("{h}/quests/flagto.quest.toml"), FLAG_TO.into()),
        (format!("{h}/quests/flaghold.quest.toml"), FLAG_HOLD.into()),
        (
            format!("{h}/quests/prizequest.quest.toml"),
            PRIZE_QUEST.into(),
        ),
        (
            format!("{h}/quests/attachquest.quest.toml"),
            ATTACH_QUEST.into(),
        ),
        (format!("{h}/quests/untouched.quest.toml"), UNTOUCHED.into()),
        (format!("{h}/quests/brickwall.quest.toml"), BRICKWALL.into()),
        (format!("{h}/quests/flare.quest.toml"), FLARE.into()),
        (format!("{h}/quests/hi_lvz.quest.toml"), HI_LVZ.into()),
        (format!("{h}/quests/crate.quest.toml"), CRATE.into()),
        (format!("{h}/quests/crates.quest.toml"), CRATES.into()),
        (format!("{h}/quests/standard.quest.toml"), STANDARD.into()),
        (format!("{h}/quests/gift.quest.toml"), GIFT.into()),
        (format!("{h}/quests/hop.quest.toml"), HOP.into()),
        (format!("{h}/quests/chime.quest.toml"), CHIME.into()),
        (format!("{h}/quests/slipway.quest.toml"), SLIPWAY.into()),
        (format!("{h}/quests/stairs.quest.toml"), STAIRS.into()),
        (format!("{h}/quests/ramp.quest.toml"), RAMP.into()),
        (format!("{l}/npcs/keeper.npc.toml"), KEEPER.into()),
        (format!("{l}/npcs/barge.npc.toml"), BARGE.into()),
        (format!("{l}/places.toml"), LIGHTHOUSE_PLACES.into()),
        (format!("{l}/quests/ferry.quest.toml"), FERRY.into()),
        (format!("{l}/quests/watch.quest.toml"), WATCH.into()),
        (format!("{c}/npcs/barge.npc.toml"), BARGE.into()),
        (format!("{c}/places.toml"), CANAL_PLACES.into()),
        (format!("{c}/quests/towline.quest.toml"), TOWLINE.into()),
        (format!("{c}/quests/haul.quest.toml"), HAUL.into()),
        (format!("{k}/npcs/barge.npc.toml"), BARGE.into()),
        (format!("{k}/places.toml"), LOCK_PLACES.into()),
        (format!("{k}/quests/lockgate.quest.toml"), LOCKGATE.into()),
        (format!("{m}/npcs/minter.npc.toml"), MINTER.into()),
        (format!("{m}/quests/wages.quest.toml"), WAGES.into()),
        (format!("{m}/quests/purse.quest.toml"), PURSE.into()),
        (format!("{m}/quests/coins.quest.toml"), COINS.into()),
        (format!("{m}/quests/dues.quest.toml"), DUES.into()),
        (format!("{m}/quests/guild.quest.toml"), GUILD.into()),
        (format!("{m}/quests/pass.quest.toml"), PASS.into()),
        (format!("{m}/quests/gate.quest.toml"), GATE.into()),
        (format!("{m}/quests/vault.quest.toml"), VAULT.into()),
        (format!("{m}/quests/sprint.quest.toml"), SPRINT.into()),
        (format!("{m}/quests/crown.quest.toml"), CROWN.into()),
        (format!("{m}/quests/herald.quest.toml"), HERALD.into()),
        (format!("{m}/quests/regalia.quest.toml"), REGALIA.into()),
        (format!("{m}/quests/dash.quest.toml"), DASH.into()),
        (format!("{m}/places.toml"), MINT_PLACES.into()),
        (format!("{m}/quests/errand.quest.toml"), ERRAND.into()),
        (format!("{m}/quests/crew.quest.toml"), CREW.into()),
        (format!("{m}/quests/roll_call.quest.toml"), ROLL_CALL.into()),
        (format!("{m}/quests/levy.quest.toml"), LEVY.into()),
        (format!("{m}/quests/tally.quest.toml"), TALLY.into()),
        (format!("{m}/quests/strongbox.quest.toml"), STRONGBOX.into()),
        (format!("{m}/quests/shift.quest.toml"), SHIFT.into()),
        (format!("{m}/loot/strongbox.toml"), STRONGBOX_LOOT.into()),
        (format!("{PROVING_DIR}/places.toml"), PROVING_PLACES.into()),
        (
            format!("{PROVING_DIR}/npcs/marshal.npc.toml"),
            MARSHAL.into(),
        ),
        (format!("{PROVING_DIR}/npcs/tug.npc.toml"), TUG.into()),
        (
            format!("{PROVING_DIR}/quests/convoy.quest.toml"),
            CONVOY.into(),
        ),
        (
            format!("{PROVING_DIR}/quests/gauntlet.quest.toml"),
            GAUNTLET.into(),
        ),
        (
            format!("{PROVING_DIR}/quests/clean.quest.toml"),
            CLEAN.into(),
        ),
        (
            format!("{PROVING_DIR}/quests/cargo.quest.toml"),
            CARGO_RUN.into(),
        ),
        (
            format!("{PROVING_DIR}/quests/curfew.quest.toml"),
            CURFEW.into(),
        ),
        (
            format!("{PROVING_DIR}/quests/nightwatch.quest.toml"),
            NIGHTWATCH.into(),
        ),
        (format!("{s}/npcs/buoy.npc.toml"), BUOY.into()),
        (format!("{s}/places.toml"), SHOAL_PLACES.into()),
        (format!("{s}/npcs/spar.npc.toml"), SPAR.into()),
        (format!("{s}/quests/beacon.quest.toml"), BEACON.into()),
        (format!("{s}/quests/wreck.quest.toml"), WRECK.into()),
        (format!("{s}/quests/chatter.quest.toml"), CHATTER.into()),
        (format!("{s}/quests/hail.quest.toml"), HAIL.into()),
        (format!("{s}/quests/squall.quest.toml"), SQUALL.into()),
        (format!("{y}/npcs/hulk.npc.toml"), HULK.into()),
        (format!("{y}/quests/salvage.quest.toml"), SALVAGE.into()),
        (format!("{y}/quests/gauge.quest.toml"), GAUGE.into()),
        (format!("{b}/quests/bad_lvz.quest.toml"), BAD_LVZ.into()),
    ];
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
        "items",
        "shipvisual",
        "fake",
        "npc",
        "rpg",
        "grants",
        "skins",
        "titles",
        // opt-in (the shipped modules.conf leaves it out), and what carries
        // the clients' damage reports that `hit_taken` needs
        "watchdamage",
    ]);
    m
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    dir: TempDir,
    /// The wall clock this zone opened at.
    wall: i64,
}

/// A brick as sent: `(x1, y1, x2, y2, freq)`.
type Seen = (i16, i16, i16, i16, i16);

/// What a player was sent that the tests look at.
#[derive(Debug, Clone, PartialEq)]
enum Got {
    Chat(String),
    Private(String),
    Quest(Option<Quest>),
    Banner(Vec<u8>),
    /// S2C `0x37`: report damage (true) or stop.
    ReportDamage(bool),
}

impl H {
    fn new() -> Self {
        Self::open(zone(""))
    }

    fn open(dir: TempDir) -> Self {
        Self::open_at(dir, WALL)
    }

    /// Opens the zone in `dir` with the host's wall clock at `wall`.
    fn open_at(dir: TempDir, wall: i64) -> Self {
        Self::open_with(dir, wall, modules())
    }

    /// A zone without the RPG layer.
    fn without_rpg() -> Self {
        let mut m = modules();
        m.retain(|&x| x != "rpg");
        Self::open_with(zone(""), WALL, m)
    }

    fn open_with(dir: TempDir, wall: i64, modules: Vec<&'static str>) -> Self {
        let mut zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        zone.res.insert(quest::WallClock(wall));
        let mut h = Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            dir,
            wall,
        };
        h.tick(2);
        h
    }

    /// Stops the zone and opens it again, its wall clock as far on as the
    /// zone ran.
    fn restart(self) -> Self {
        let H {
            zone, dir, wall, t, ..
        } = self;
        drop(zone);
        let ran = i64::try_from(t / 100).expect("seconds");
        Self::open_at(dir, wall + ran)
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

    /// Logs in as `name`, with the HUD pack when `window`.
    fn login(&mut self, name: &str, window: bool) -> PlayerId {
        self.login_as(name, window, ClientKind::Vie)
    }

    /// Logs in as `name` on a client of `kind`, with the HUD pack when
    /// `window`.
    fn login_as(&mut self, name: &str, window: bool, kind: ClientKind) -> PlayerId {
        let p = core_mod::new_connection(&mut self.zone, kind, None).expect("slot");
        let continuum = kind == ClientKind::Continuum;
        let mut buf = Vec::new();
        Login {
            kind: if continuum {
                c2s::kind::CONT_LOGIN
            } else {
                c2s::kind::LOGIN
            },
            flags: 0,
            name: FixedStr::new(name.as_bytes()),
            password: FixedStr::new(b"x"),
            machine_id: 1,
            connect_type: 4,
            timezone_bias: 0,
            unknown1: 0,
            client_version: if continuum { 40 } else { 134 },
            field444: 444,
            bound_ip: 0,
            permission_id: 1,
            server_ip: 0,
            bound_port: 0,
            redirect_id: 0,
            using_proxy: 0,
            unused: 0,
            cont_id: continuum.then_some([0u8; 64]),
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(10);
        if window {
            let f = Frame::control(ExtMessage::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities::default(),
                packs: vec![PackEntry {
                    id: HUD_PACK.into(),
                    version: [1, 0, 0],
                    sha256: sha256(&HUD_ARCHIVE),
                }],
            }));
            self.send(p, &f.encode(Via::DATAGRAM).expect("encode"));
            self.tick(2);
        }
        p
    }

    /// Logs in (with the HUD pack when `window`) and enters `arena`.
    fn join(&mut self, name: &str, window: bool, arena: &str) -> PlayerId {
        let p = self.login(name, window);
        self.go(p, arena);
        p
    }

    /// Sends `p` to `arena` in a ship, near the warden.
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
        let a = self.arena_of(p);
        assert!(npc::has_world(&self.zone, a), "{arena} has a world");
        self.at(p, NEAR);
    }

    /// Sends `p` to `arena` and returns its id, without requiring a world:
    /// an arena whose pack the pack check refuses has none.
    fn go_refused(&mut self, p: PlayerId, arena: &str) -> ArenaId {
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
        self.arena_of(p)
    }

    /// `p` reports a position.
    fn at(&mut self, p: PlayerId, (x, y): (i16, i16)) {
        let mut buf = Vec::new();
        C2SPosition {
            x,
            y,
            time: self.t as u32,
            energy: 1000,
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(5);
    }

    /// `p` asks for ship `ship` (0 to 7).
    fn ship(&mut self, p: PlayerId, ship: u8) {
        let mut buf = Vec::new();
        c2s::SetShip { ship }.encode(&mut buf);
        self.send(p, &buf);
        self.tick(5);
    }

    fn arena_of(&self, p: PlayerId) -> ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("in an arena")
    }

    fn status(&self, p: PlayerId) -> quest::Status {
        quest::status(&self.zone, self.arena_of(p)).expect("the arena runs quests")
    }

    /// The living NPCs of `id` in `p`'s arena, by number.
    fn npcs(&self, p: PlayerId, id: &str) -> Vec<usize> {
        let a = self.arena_of(p);
        npc::with(&self.zone, |n| {
            n.arenas.get(&a).map(|st| {
                st.world
                    .run(|eng| eng.summary())
                    .expect("the world is free")
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|x| x["alive"].as_bool() == Some(true) && x["id"] == id)
                    .filter_map(|x| x["npc"].as_u64())
                    .map(|n| n as usize)
                    .collect()
            })
        })
        .flatten()
        .unwrap_or_default()
    }

    /// The NPCs the quests spawned in `p`'s arena, by number.
    fn spawned(&self, p: PlayerId) -> Vec<usize> {
        let a = self.arena_of(p);
        npc::with(&self.zone, |n| {
            n.arenas
                .get(&a)
                .map(|st| st.quest_spawns.keys().copied().collect())
        })
        .flatten()
        .unwrap_or_default()
    }

    /// NPC `n` of `p`'s arena dies: a deadly hit from player `by`, or with
    /// no killer.
    fn sink(&mut self, p: PlayerId, n: usize, by: Option<PlayerId>) {
        let a = self.arena_of(p);
        npc::with(&self.zone, |w| {
            let world = &mut w.arenas.get_mut(&a).expect("a world").world;
            match by {
                Some(k) => world.run(|eng| eng.hit(n, i64::from(k.0), None, "bullet", 1000)),
                None => world.run(|eng| eng.kill(n, None, KillMode::NoRewards)),
            }
        })
        .expect("loaded");
        self.tick(5);
        let a = self.arena_of(p);
        let alive = npc::with(&self.zone, |w| {
            w.arenas.get(&a).is_some_and(|st| {
                st.world
                    .run(|eng| eng.summary())
                    .expect("the world is free")
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|x| {
                        x["npc"].as_u64() == Some(n as u64) && x["alive"].as_bool() == Some(true)
                    })
            })
        })
        .unwrap_or(false);
        assert!(!alive, "NPC #{n} died");
    }

    /// NPC `n` of `p`'s arena takes `damage` from player `by`.
    fn hit(&mut self, p: PlayerId, n: usize, by: PlayerId, damage: i64) {
        let a = self.arena_of(p);
        npc::with(&self.zone, |w| {
            let world = &mut w.arenas.get_mut(&a).expect("a world").world;
            world.run(|eng| eng.hit(n, i64::from(by.0), None, "bullet", damage))
        })
        .expect("loaded");
        self.tick(5);
    }

    /// `p` is killed by NPC `name`.
    fn die(&mut self, p: PlayerId, name: &str) {
        let killer = self.body(p, name);
        let mut buf = Vec::new();
        c2s::Death {
            killer: killer.0 as i16,
            bounty: 0,
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(10);
    }

    /// The zone's spawn queue's length.
    fn queued(&self) -> usize {
        npc::with(&self.zone, |n| n.queue.len()).expect("loaded")
    }

    /// `p` alone kills the first living skiff the quests didn't spawn.
    fn kill_skiff(&mut self, p: PlayerId) {
        let spawned = self.spawned(p);
        let n = self
            .npcs(p, "skiff")
            .into_iter()
            .find(|n| !spawned.contains(n))
            .expect("a skiff");
        self.sink(p, n, Some(p));
    }

    /// The body of NPC `name` in `p`'s arena.
    fn body(&self, p: PlayerId, name: &str) -> PlayerId {
        let a = self.arena_of(p);
        self.zone
            .players
            .iter()
            .find(|x| x.kind == ClientKind::Fake && x.name == name && x.arena == Some(a))
            .map(|x| x.id)
            .expect("the NPC's body")
    }

    /// `p` says `said` to NPC `name` in a private message.
    fn talk(&mut self, p: PlayerId, name: &str, said: &str) {
        let to = self.body(p, name);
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
    }

    /// `p` picks NPC `name`'s option `n` (from 1).
    fn pick(&mut self, p: PlayerId, name: &str, n: usize) {
        self.talk(p, name, "hi");
        self.talk(p, name, &n.to_string());
        self.talk(p, name, "bye");
    }

    /// `p` types `?quest`.
    fn quest_cmd(&mut self, p: PlayerId) -> Vec<String> {
        self.typed(p, "?quest")
    }

    /// `p` types `text` in public chat; the lines they are sent.
    fn typed(&mut self, p: PlayerId, text: &str) -> Vec<String> {
        self.got(p);
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: -1,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(2);
        self.chats(p)
    }

    /// `pid` is dealt a start of `quest` in `arena`, as dialogue deals one.
    fn start(&mut self, arena: ArenaId, p: PlayerId, quest: &str) {
        let pid = i64::from(p.0);
        let quest = quest.to_owned();
        quest::fire(&mut self.zone, arena, Trigger::StartQuest { pid, quest });
        self.tick(2);
    }

    fn got(&mut self, p: PlayerId) -> Vec<Got> {
        self.lo
            .take(p)
            .into_iter()
            .filter_map(|(d, _)| match d.first() {
                Some(&s2c::kind::CHAT) => {
                    let c = S2CChat::decode(&d).expect("chat").0;
                    let text = String::from_utf8_lossy(&c.text).into_owned();
                    Some(if c.kind == chat_type::PRIVATE {
                        Got::Private(text)
                    } else {
                        Got::Chat(text)
                    })
                }
                Some(&s2c::kind::TOGGLE_DAMAGE) => Some(Got::ReportDamage(d.get(1) == Some(&1))),
                Some(&ext::TYPE) => match Frame::decode(&d, Via::DATAGRAM).ok()?.message {
                    ExtMessage::Data(b) => match hud::decode(&b) {
                        Ok(Message::Quest(q)) => Some(Got::Quest(q)),
                        Ok(Message::Banner { text, .. }) => Some(Got::Banner(text)),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    fn chats(&mut self, p: PlayerId) -> Vec<String> {
        self.got(p)
            .into_iter()
            .filter_map(|g| match g {
                Got::Chat(t) => Some(t),
                _ => None,
            })
            .collect()
    }

    fn privates(&mut self, p: PlayerId) -> Vec<String> {
        self.got(p)
            .into_iter()
            .filter_map(|g| match g {
                Got::Private(t) => Some(t),
                _ => None,
            })
            .collect()
    }

    fn trackers(&mut self, p: PlayerId) -> Vec<Option<Quest>> {
        self.got(p)
            .into_iter()
            .filter_map(|g| match g {
                Got::Quest(q) => Some(q),
                _ => None,
            })
            .collect()
    }

    /// Each bricks packet `p` was sent, as its bricks
    /// `(x1, y1, x2, y2, freq)`; an empty one is a clear.
    fn brick_packets(&mut self, p: PlayerId) -> Vec<Vec<Seen>> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::BRICK))
            .map(|(d, _)| {
                Bricks::decode(&d)
                    .expect("bricks")
                    .bricks
                    .iter()
                    .map(|b| (b.x1, b.y1, b.x2, b.y2, b.freq))
                    .collect()
            })
            .collect()
    }

    /// The bricks dropped one by one for `p`, without clears or resends.
    fn dropped_bricks(&mut self, p: PlayerId) -> Vec<Seen> {
        self.brick_packets(p)
            .into_iter()
            .filter(|b| b.len() == 1)
            .flatten()
            .collect()
    }

    /// Every LVZ object toggle `p` was sent, as `(id, on)`.
    fn toggles(&mut self, p: PlayerId) -> Vec<(u16, bool)> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::TOGGLE_OBJECTS))
            .flat_map(|(d, _)| ToggleObjects::decode(&d).expect("0x35").toggles)
            .map(|t| (t.id(), t.on()))
            .collect()
    }

    /// The quest states stored, as `(player, data)`.
    fn stored(&self) -> Vec<(String, String)> {
        persist::with_db(&self.zone, |db| {
            let mut q = db
                .prepare("SELECT player, data FROM npc_quest_state ORDER BY player")
                .expect("the table");
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .expect("read")
                .map(|r| r.expect("a row"))
                .collect()
        })
        .expect("persist")
    }

    /// Writes `data` over every stored quest state.
    fn overwrite(&self, data: &str) {
        persist::with_db(&self.zone, |db| {
            db.execute("UPDATE npc_quest_state SET data = ?1", [data])
                .expect("written")
        })
        .expect("persist");
    }
}

fn has(lines: &[String], line: &str) -> bool {
    lines.iter().any(|l| l == line)
}

fn count(lines: &[String], line: &str) -> usize {
    lines.iter().filter(|l| *l == line).count()
}

#[test]
fn a_quest_starts_from_dialogue_and_question_mark_quest_lists_it() {
    let mut h = H::new();
    let p = h.join("deck-hand", false, "harbour");
    assert_eq!(h.status(p).running, 0);
    // the shipped default group has ?quest
    assert_eq!(h.quest_cmd(p), vec!["You have no quest running."]);
    h.pick(p, "Warden", 1);
    assert_eq!(h.status(p).running, 1, "the engine runs it");
    assert_eq!(h.quest_cmd(p), vec!["Skiff Sweep: Sink two skiffs."]);
}

#[test]
fn a_kill_goal_shows_on_the_hud_and_in_messages_and_completes() {
    let mut h = H::new();
    let w = h.join("lamp-wright", true, "harbour");
    let c = h.join("net-mender", false, "harbour");
    h.pick(w, "Warden", 1);
    h.tick(15);
    let shown = h.trackers(w);
    let first = shown.last().cloned().flatten().expect("a tracker");
    assert_eq!(first.name, b"Skiff Sweep".to_vec());
    assert_eq!(first.stage, b"Sink two skiffs.".to_vec());
    assert_eq!(first.goals[0].count, Some((0, 2)));
    assert_eq!(first.goals[0].text, Some(b"Skiffs sunk".to_vec()));
    h.kill_skiff(w);
    h.tick(15);
    let after = h.trackers(w);
    let q = after.last().cloned().flatten().expect("an updated tracker");
    assert_eq!(q.goals[0].count, Some((1, 2)));
    assert!(!q.goals[0].done);
    h.kill_skiff(w);
    h.tick(15);
    assert_eq!(h.trackers(w).last(), Some(&None), "cleared at the end");
    assert_eq!(h.status(w).running, 0);
    // the classic client is told in messages
    h.got(c);
    h.pick(c, "Warden", 1);
    let started = h.chats(c);
    assert!(has(&started, "Skiff Sweep: started."), "{started:?}");
    assert!(has(&started, "Skiff Sweep: Sink two skiffs."));
    h.kill_skiff(c);
    assert!(has(&h.chats(c), "Skiff Sweep: Skiffs sunk: 1/2."));
    h.kill_skiff(c);
    let end = h.chats(c);
    assert!(has(&end, "Skiff Sweep: Skiffs sunk: done."), "{end:?}");
    assert!(has(&end, "Skiff Sweep: complete."));
}

#[test]
fn a_cooldown_is_kept_by_name_across_arenas_rejoins_and_a_restart() {
    let mut h = H::new();
    let p = h.join("rope-coiler", false, "harbour");
    h.pick(p, "Warden", 1);
    h.kill_skiff(p);
    h.kill_skiff(p);
    assert!(has(&h.chats(p), "Skiff Sweep: complete."));
    h.pick(p, "Warden", 1);
    assert!(has(&h.chats(p), COOLING));
    // another arena of the pack, and back
    h.go(p, "harbour2");
    h.got(p);
    h.pick(p, "Warden", 1);
    assert!(has(&h.chats(p), COOLING), "in another arena");
    h.go(p, "harbour");
    h.got(p);
    h.pick(p, "Warden", 1);
    assert!(has(&h.chats(p), COOLING), "back again");
    assert_eq!(h.status(p).running, 0);
    let mut h = h.restart();
    let p = h.join("rope-coiler", false, "harbour");
    h.got(p);
    h.pick(p, "Warden", 1);
    assert!(has(&h.chats(p), COOLING), "after a restart");
    assert_eq!(h.status(p).running, 0);
    // someone else may start it
    let q = h.join("sail-patcher", false, "harbour");
    h.pick(q, "Warden", 1);
    assert_eq!(h.status(q).running, 1);
}

#[test]
fn a_timed_world_flag_ends_on_time_and_a_restart_starts_with_none() {
    let mut h = H::new();
    let p = h.join("tide-reader", false, "harbour");
    h.pick(p, "Warden", 3);
    assert!(has(&h.chats(p), NO_LANTERN));
    h.pick(p, "Warden", 2);
    h.pick(p, "Warden", 3);
    assert!(
        has(&h.chats(p), "Lantern Watch: complete."),
        "the flag is set"
    );
    // 30 seconds after it was set, it is gone
    h.tick(31 * 100);
    h.got(p);
    h.pick(p, "Warden", 3);
    assert!(has(&h.chats(p), NO_LANTERN), "its time is up");
    // set again, then a restart well within its 30 seconds
    h.pick(p, "Warden", 2);
    let mut h = h.restart();
    let p = h.join("tide-reader", false, "harbour");
    h.got(p);
    h.pick(p, "Warden", 3);
    assert!(has(&h.chats(p), NO_LANTERN), "a restart starts with none");
}

#[test]
fn a_player_kill_of_a_quest_spawn_is_its_kill_and_its_death_each_counted_once() {
    let mut h = H::new();
    let p = h.join("bilge-pump", false, "harbour");
    h.pick(p, "Bosun", 1);
    let foe = h.spawned(p);
    assert_eq!(foe.len(), 1, "the foe is spawned");
    h.got(p);
    h.sink(p, foe[0], Some(p));
    h.tick(10);
    let said = h.chats(p);
    assert_eq!(count(&said, "Harbour Duel: Foe sunk: 1/2."), 1, "{said:?}");
    // a kill is also the NPC's death (npc 0.12.0): the npc_death rule and
    // goal see it, once
    assert_eq!(count(&said, "The foe went down."), 1, "{said:?}");
    assert_eq!(count(&said, "Harbour Duel: Foe lost: 1/2."), 1, "{said:?}");
    assert_eq!(h.status(p).running, 1);
}

#[test]
fn a_quest_spawn_dying_without_a_player_killer_is_one_npc_death() {
    let mut h = H::new();
    let p = h.join("hull-scraper", false, "harbour");
    h.pick(p, "Bosun", 1);
    let foe = h.spawned(p);
    h.got(p);
    // no player did it
    h.sink(p, foe[0], None);
    h.tick(10);
    let said = h.chats(p);
    assert_eq!(count(&said, "The foe went down."), 1, "{said:?}");
    assert_eq!(count(&said, "Harbour Duel: Foe lost: 1/2."), 1, "{said:?}");
    assert!(!said.iter().any(|l| l.contains("Foe sunk")), "{said:?}");
}

#[test]
fn a_death_is_never_reported_twice() {
    let mut h = H::new();
    let p = h.join("oar-mender", false, "harbour");
    h.pick(p, "Warden", 1);
    h.got(p);
    h.kill_skiff(p);
    h.tick(10);
    // the kill, and the death it also is (npc 0.12.0), each once
    let said = h.chats(p);
    assert_eq!(
        count(&said, "Skiff Sweep: Skiffs sunk: 1/2."),
        1,
        "{said:?}"
    );
    assert_eq!(
        count(&said, "Skiff Sweep: Skiffs lost: 1/5."),
        1,
        "{said:?}"
    );
    assert_eq!(said.len(), 2, "{said:?}");
    let other = h
        .npcs(p, "skiff")
        .into_iter()
        .next()
        .expect("another skiff");
    h.sink(p, other, None);
    h.tick(10);
    let said = h.chats(p);
    assert_eq!(
        said,
        vec!["Skiff Sweep: Skiffs lost: 2/5."],
        "a death alone"
    );
}

#[test]
fn an_arena_with_no_running_quest_is_fed_only_its_players_state() {
    let mut h = H::new();
    let p = h.join("dock-sweeper", false, "harbour");
    let idle = h.status(p);
    assert!(idle.subscribed.is_empty(), "{idle:?}");
    // moving and a kill feed no trigger
    h.at(p, (8200, 8200));
    h.at(p, NEAR);
    h.kill_skiff(p);
    h.tick(50);
    assert_eq!(h.status(p).fed, idle.fed, "nothing fed");
    h.pick(p, "Warden", 1);
    let running = h.status(p);
    assert_eq!(running.running, 1);
    assert!(running.subscribed.contains(&"kill"));
    h.kill_skiff(p);
    assert!(h.status(p).fed > running.fed, "a kill is fed");
    h.kill_skiff(p);
    h.tick(2);
    let after = h.status(p);
    assert_eq!(after.running, 0);
    assert!(after.subscribed.is_empty());
    h.kill_skiff(p);
    h.tick(20);
    assert_eq!(h.status(p).fed, after.fed, "nothing fed again");
}

#[test]
fn a_death_and_respawn_reach_the_engine_while_no_quest_runs() {
    let mut h = H::new();
    let p = h.join("deck-swab", false, "harbour");
    h.pick(p, "Bosun", 2);
    assert_eq!(h.status(p).running, 1, "the drill runs");
    h.die(p, "Warden");
    assert!(has(&h.chats(p), "Fire Drill: complete."), "done by dying");
    assert_eq!(h.status(p).running, 0, "idle while dead");
    // back in the game, then into the tower
    h.tick(600);
    h.at(p, TOWER);
    h.tick(10);
    let said = h.chats(p);
    assert!(has(&said, "Tower Watch: started."), "{said:?}");
}

#[test]
fn a_ship_change_while_idle_meets_a_ship_condition() {
    let mut h = H::new();
    let p = h.join("sail-mender", false, "harbour");
    h.pick(p, "Bosun", 3);
    let said = h.chats(p);
    assert!(
        has(
            &said,
            "Sloop Run: not started: you don't meet its requirements."
        ),
        "{said:?}"
    );
    assert_eq!(h.status(p).running, 0);
    h.ship(p, 2);
    h.at(p, NEAR);
    h.got(p);
    h.pick(p, "Bosun", 3);
    let said = h.chats(p);
    assert!(has(&said, "Sloop Run: complete."), "{said:?}");
}

#[test]
fn going_into_spectator_mode_is_a_ship_change_to_nine() {
    // npc 0.27.0: the spectator ship is 9; ships stay 1-8
    let mut h = H::new();
    let p = h.join("deck-watcher", false, "harbour");
    let a = h.arena_of(p);
    h.ship(p, 2);
    h.start(a, p, "spectate");
    assert_eq!(h.status(p).running, 1);
    h.got(p);
    // a ship is 1-8, so a change to the Shark is no 9
    h.ship(p, 7);
    assert!(!has(&h.chats(p), "Spectate: complete."), "the Shark is 8");
    // spectating keeping their frequency, which feeds no freq_change
    let freq = h.zone.players.get(p).map_or(0, |x| x.freq);
    game::set_ship_and_freq(&mut h.zone, p, Ship(8), freq);
    h.tick(5);
    assert_eq!(h.zone.players.get(p).map(|x| x.freq), Some(freq));
    let said = h.chats(p);
    assert!(has(&said, "Spectate: Spectating: done."), "{said:?}");
    assert!(has(&said, "Spectate: complete."), "{said:?}");
}

/// Sends `p` to `arena` already spectating.
fn go_spectating(h: &mut H, p: PlayerId, arena: &str) {
    let mut buf = Vec::new();
    GoArena {
        ship: 8,
        x_res: 1024,
        y_res: 768,
        arena_type: -3,
        arena: FixedStr::new(arena.as_bytes()),
        ..Default::default()
    }
    .encode(&mut buf);
    h.send(p, &buf);
    h.tick(20);
}

#[test]
fn a_player_entering_already_spectating_has_ship_nine() {
    // npc 0.27.0: added as on a ship, then a ship_change to 9
    let mut h = H::new();
    let p = h.login("crow-nest", false);
    go_spectating(&mut h, p, "harbour");
    let a = h.arena_of(p);
    assert!(h.zone.players.get(p).is_some_and(|x| x.ship.is_spec()));
    h.got(p);
    h.start(a, p, "lookout");
    let said = h.chats(p);
    assert!(has(&said, "Lookout: complete."), "{said:?}");
    // a player in a ship doesn't meet it
    let q = h.join("deck-hand", false, "harbour");
    h.got(q);
    h.start(a, q, "lookout");
    let said = h.chats(q);
    assert!(!has(&said, "Lookout: complete."), "{said:?}");
}

#[test]
fn a_player_spectating_when_the_engine_is_built_has_ship_nine() {
    let mut h = H::new();
    let p = h.join("mast-climber", false, "harbour");
    let a = h.arena_of(p);
    // into spectator mode while the arena has no engine to tell
    quest::drop_arena(&mut h.zone, a);
    let freq = h.zone.players.get(p).map_or(0, |x| x.freq);
    game::set_ship_and_freq(&mut h.zone, p, Ship(8), freq);
    h.tick(5);
    quest::build(&mut h.zone, a);
    h.tick(5);
    h.got(p);
    h.start(a, p, "lookout");
    let said = h.chats(p);
    assert!(has(&said, "Lookout: complete."), "{said:?}");
}

#[test]
fn spectating_on_the_same_frequency_ends_a_carry() {
    // npc 0.27.0: the ship_change to 9 ends the carry; the zone's flag
    // module is told of no carry here, so nothing else ends it
    for spectate in [false, true] {
        let mut h = H::new();
        let p = h.join("flag-watcher", false, "pier");
        let a = h.arena_of(p);
        h.at(p, FAR_OFF);
        h.start(a, p, "flagto");
        h.got(p);
        h.zone.fire(&FlagGain {
            arena: a,
            player: p,
            fid: 3,
            how: GainHow::Pickup,
        });
        h.tick(2);
        if spectate {
            let freq = h.zone.players.get(p).map_or(0, |x| x.freq);
            game::set_ship_and_freq(&mut h.zone, p, Ship(8), freq);
            h.tick(5);
            assert_eq!(h.zone.players.get(p).map(|x| x.freq), Some(freq));
        }
        h.at(p, IN_DROP_ZONE);
        h.tick(5);
        assert_eq!(
            has(&h.chats(p), "Flag To: complete."),
            !spectate,
            "spectating {spectate}: the zone is reached carrying it only without"
        );
    }
}

#[test]
fn coming_out_of_spectator_mode_is_the_ship_taken() {
    let mut h = H::new();
    let p = h.join("deck-hand", false, "harbour");
    h.ship(p, 8);
    h.got(p);
    // RALLY starts on a change to ship 4, the game's 3
    h.ship(p, 3);
    assert_eq!(h.status(p).running, 1, "rally started from spectating");
}

#[test]
fn completing_in_the_tick_of_leaving_is_stored_as_done() {
    let mut h = H::new();
    let p = h.join("knot-tier", false, "harbour");
    h.pick(p, "Warden", 4);
    assert_eq!(h.status(p).running, 1);
    let a = h.arena_of(p);
    // a wall clock of the test's, first read in the tick it ends, a whole
    // second's
    const END: i64 = WALL + 5_000;
    while h.t % 100 != 99 {
        h.tick(1);
    }
    h.zone.res.insert(quest::WallClock(END));
    // the kill that completes it and the leaving reach the host together
    let n = h.npcs(p, "skiff")[0];
    npc::with(&h.zone, |w| {
        w.arenas
            .get_mut(&a)
            .expect("a world")
            .world
            .run(|eng| eng.hit(n, i64::from(p.0), None, "bullet", 1000))
    })
    .expect("loaded");
    quest::leave(&mut h.zone, a, p);
    h.tick(1);
    let stored = h.stored();
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert!(stored[0].1.contains("\"bounty\":\"done\""), "{stored:?}");
    // its end is on the host's wall clock: the test's, not the real time
    let row: serde_json::Value = serde_json::from_str(&stored[0].1).expect("json");
    assert_eq!(row["run"]["last_end"]["bounty"], END, "{stored:?}");
    // never again
    h.go(p, "harbour2");
    h.got(p);
    h.pick(p, "Warden", 4);
    let said = h.chats(p);
    assert!(
        has(
            &said,
            "Skiff Bounty: not started: it can't be done again yet."
        ),
        "{said:?}"
    );
}

#[test]
fn an_arena_change_within_one_tick_takes_the_state_the_old_arena_stored() {
    let mut h = H::new();
    let o = h.join("lamp-wright", false, "harbour2");
    let p = h.join("rope-coiler", false, "harbour");
    h.pick(p, "Warden", 1);
    assert_eq!(h.status(p).running, 1);
    let (from, to) = (h.arena_of(p), h.arena_of(o));
    // leaving the attempt starts its cooldown; the new arena sees it
    quest::leave(&mut h.zone, from, p);
    h.zone.players.get_mut(p).expect("the player").arena = Some(to);
    quest::enter(&mut h.zone, to, p);
    h.tick(1);
    h.got(p);
    h.start(to, p, "skiffs");
    let said = h.chats(p);
    h.zone.players.get_mut(p).expect("the player").arena = Some(from);
    assert!(has(&said, COOLING), "{said:?}");
}

#[test]
fn a_pid_given_back_in_the_tick_it_left_starts_afresh() {
    let mut h = H::new();
    let p = h.join("rope-coiler", false, "harbour");
    h.pick(p, "Warden", 1);
    let a = h.arena_of(p);
    // one player leaves and another enters with the same pid, in one tick
    quest::leave(&mut h.zone, a, p);
    h.zone.players.get_mut(p).expect("the player").name = "sail-maker".into();
    quest::enter(&mut h.zone, a, p);
    h.tick(1);
    assert_eq!(h.status(p).running, 0, "the attempt ended with the leaver");
    h.got(p);
    h.start(a, p, "skiffs");
    assert!(has(&h.chats(p), "Skiff Sweep: started."), "a fresh player");
    // the leaver's cooldown is kept under their own name
    let stored = h.stored();
    let mine: Vec<_> = stored.iter().filter(|(k, _)| k.contains("rope")).collect();
    assert_eq!(mine.len(), 1, "{stored:?}");
    assert!(mine[0].1.contains("skiffs"), "{stored:?}");
}

#[test]
fn a_stored_state_that_does_not_read_is_never_written_over() {
    let mut h = H::new();
    let p = h.join("deck-hand", false, "harbour");
    h.pick(p, "Warden", 1);
    h.kill_skiff(p);
    h.kill_skiff(p);
    let mut h = h.restart();
    assert_eq!(h.stored().len(), 1);
    h.overwrite("[1]");
    let p = h.join("deck-hand", false, "harbour");
    h.got(p);
    h.pick(p, "Warden", 1);
    assert!(
        has(&h.chats(p), "Skiff Sweep: started."),
        "read as no state"
    );
    h.kill_skiff(p);
    h.kill_skiff(p);
    assert!(has(&h.chats(p), "Skiff Sweep: complete."));
    h.go(p, "harbour2");
    let h = h.restart();
    let stored = h.stored();
    assert_eq!(stored[0].1, "[1]", "left as it was");
}

#[test]
fn a_running_attempt_reloads_as_failed_after_a_restart() {
    let mut h = H::new();
    let p = h.join("net-mender", false, "harbour");
    h.pick(p, "Warden", 1);
    h.go(p, "harbour2");
    assert_eq!(h.stored().len(), 1, "stored on leaving");
    let mut h = h.restart();
    // as if the zone had stopped while it ran
    h.overwrite("{\"run\":{},\"quests\":{\"skiffs\":\"active\"}}");
    let p = h.join("net-mender", false, "harbour");
    let failed = BTreeMap::from([("skiffs".to_owned(), "failed".to_owned())]);
    assert_eq!(quest::states(&h.zone, p), failed);
    assert_eq!(h.quest_cmd(p), vec!["You have no quest running."]);
    h.got(p);
    h.talk(p, "Warden", "hi");
    let said = h.privates(p);
    h.talk(p, "Warden", "bye");
    assert!(has(&said, "6. Try the sweep again."), "enabled: {said:?}");
}

#[test]
fn the_host_carries_out_spawns_despawns_barks_messages_and_banners() {
    let mut h = H::new();
    let w = h.join("lamp-wright", true, "harbour");
    let c = h.join("net-mender", false, "harbour");
    let skiffs = h.npcs(w, "skiff").len();
    h.got(w);
    h.pick(c, "Bosun", 4);
    // a spawn and a group of two
    assert_eq!(h.spawned(c).len(), 3, "spawn and spawn_group");
    assert_eq!(h.npcs(c, "skiff").len(), skiffs + 3);
    let said = h.chats(c);
    assert!(has(&said, "Muster: Muster at the moor."), "{said:?}");
    assert!(has(&said, "All hands!"), "the banner, as a message");
    assert!(has(&said, "Crew, assemble."), "the message");
    // the participants' banner is for them alone
    assert!(!h.got(w).contains(&Got::Banner(b"All hands!".to_vec())));
    // `talk`: reaching the warden's node "t" ends the first stage, whose
    // second barks and despawns the mate
    h.talk(c, "Warden", "hi");
    h.talk(c, "Warden", "5");
    let said = h.chats(c);
    assert!(has(&said, "Muster: Dismiss the crew."), "{said:?}");
    assert!(has(&said, "Skiff: Aye aye!"), "the bark: {said:?}");
    h.tick(10);
    assert_eq!(h.npcs(c, "skiff").len(), skiffs + 2, "the mate is gone");
    // `choice`: option 0 of node "t"
    h.talk(c, "Warden", "1");
    h.talk(c, "Warden", "bye");
    assert!(has(&h.chats(c), "Muster: complete."));
}

#[test]
fn a_banner_reaches_a_game_hud() {
    let mut h = H::new();
    let w = h.join("lamp-wright", true, "harbour");
    h.got(w);
    h.pick(w, "Bosun", 4);
    let got = h.got(w);
    assert!(
        got.contains(&Got::Banner(b"All hands!".to_vec())),
        "{got:?}"
    );
    assert!(!got.contains(&Got::Chat("All hands!".into())));
}

#[test]
fn classic_participants_are_told_the_last_seconds_of_a_time_limit() {
    let mut h = H::new();
    let c = h.join("net-mender", false, "harbour");
    h.pick(c, "Bosun", 4);
    h.got(c);
    h.tick(66 * 100);
    let said = h.chats(c);
    for left in [60, 30, 10] {
        assert!(
            has(&said, &format!("Muster: {left} seconds left.")),
            "{said:?}"
        );
    }
    assert!(
        said.iter().any(|l| l.starts_with("Muster: failed")),
        "{said:?}"
    );
}

#[test]
fn a_quest_spawn_group_keeps_within_max_per_zone() {
    let mut h = H::open(zone("MaxPerZone = 2"));
    let p = h.join("cove-diver", false, "cove");
    let a = h.arena_of(p);
    // the empty world goes, and the quest builds it again
    h.tick(62 * 100);
    assert!(!npc::has_world(&h.zone, a), "dropped while empty");
    h.ship(p, 3);
    h.tick(10);
    assert_eq!(h.status(p).running, 1, "the rally starts");
    assert_eq!(h.npcs(p, "skiff").len(), 2, "two of three: MaxPerZone 2");
}

#[test]
fn an_npc_arriving_at_a_point_or_pixels_counts() {
    let mut h = H::new();
    let p = h.join("pier-hand", false, "lighthouse");
    h.got(p);
    h.pick(p, "Keeper", 1);
    assert!(has(&h.chats(p), "Ferry Run: started."));
    // the barge on its lane comes within ARRIVE_PX of the pier 137 ticks
    // after the pick's last line, and back to its start 250 ticks later
    h.tick(136);
    assert!(h.chats(p).is_empty(), "not at the pier yet");
    h.tick(1);
    let said = h.chats(p);
    assert!(has(&said, "Ferry Run: At the pier: done."), "{said:?}");
    h.tick(249);
    assert!(h.chats(p).is_empty(), "not back yet");
    h.tick(1);
    let said = h.chats(p);
    assert!(has(&said, "Ferry Run: Back home: done."), "{said:?}");
    assert!(has(&said, "Ferry Run: complete."), "{said:?}");
}

#[test]
fn an_npc_arriving_at_an_events_picked_area_counts() {
    let mut h = H::new();
    let p = h.join("pier-watcher", false, "lighthouse");
    // near the pier, so a participant
    h.at(p, (8590, 8500));
    h.got(p);
    // the event starts a minute after the engine was built, with the pier's
    // area picked; the barge on its lane reaches it 230 ticks later
    h.tick(5971);
    assert!(h.chats(p).is_empty(), "not yet");
    h.tick(1);
    let said = h.chats(p);
    assert!(has(&said, "Pier Watch: started."), "{said:?}");
    h.tick(229);
    assert!(h.chats(p).is_empty(), "not there yet");
    h.tick(1);
    let said = h.chats(p);
    assert!(has(&said, "Pier Watch: Barge in: done."), "{said:?}");
    assert!(has(&said, "Pier Watch: complete."), "{said:?}");
}

#[test]
fn without_an_engine_dialogue_keeps_start_quest_itself() {
    let mut h = H::new();
    let p = h.join("deck-hand", false, "harbour");
    let a = h.arena_of(p);
    // as for an arena whose quest engine didn't build
    quest::drop_arena(&mut h.zone, a);
    assert!(quest::status(&h.zone, a).is_none());
    h.pick(p, "Warden", 1);
    // dialogue keeps it by name and pack: another arena's NPCs see it
    h.go(p, "harbour2");
    h.got(p);
    h.talk(p, "Bosun", "hi");
    let said = h.privates(p);
    h.talk(p, "Bosun", "bye");
    assert!(has(&said, "5. Sweep news."), "kept by dialogue: {said:?}");
}

#[test]
fn a_death_while_no_quest_runs_reaches_the_engine_and_a_respawn_undoes_it() {
    let mut h = H::new();
    let p = h.join("hatch-wright", false, "harbour");
    assert_eq!(h.status(p).running, 0);
    h.die(p, "Warden");
    // dead to the engine: entering the tower starts nothing
    h.at(p, TOWER);
    h.tick(10);
    h.at(p, NEAR);
    let said = h.chats(p);
    assert!(!has(&said, "Tower Watch: started."), "{said:?}");
    assert_eq!(h.status(p).running, 0);
    // alive again once back in the game
    h.tick(600);
    h.got(p);
    h.at(p, TOWER);
    h.tick(10);
    assert!(has(&h.chats(p), "Tower Watch: started."), "alive again");
}

#[test]
fn a_pid_given_back_in_the_tick_it_left_gets_nothing_of_the_leavers() {
    let mut h = H::new();
    let p = h.join("knot-tier", false, "harbour");
    h.pick(p, "Warden", 4);
    let a = h.arena_of(p);
    // the kill that completes the bounty and the leaving reach the host
    // together, and another player is given the pid, in the tower
    let n = h.npcs(p, "skiff")[0];
    npc::with(&h.zone, |w| {
        w.arenas
            .get_mut(&a)
            .expect("a world")
            .world
            .run(|eng| eng.hit(n, i64::from(p.0), None, "bullet", 1000))
    })
    .expect("loaded");
    quest::leave(&mut h.zone, a, p);
    let other = h.zone.players.get_mut(p).expect("the player");
    other.name = "sail-maker".into();
    (other.pos.x, other.pos.y) = TOWER;
    quest::enter(&mut h.zone, a, p);
    h.got(p);
    h.tick(1);
    let said = h.chats(p);
    assert!(
        !said.iter().any(|l| l.starts_with("Skiff Bounty")),
        "the leaver's: {said:?}"
    );
    let stored = h.stored();
    let mine = stored
        .iter()
        .find(|(k, _)| k.contains("knot"))
        .expect("the leaver's state");
    assert!(mine.1.contains("\"bounty\":\"done\""), "{stored:?}");
    // their last step had them where they left, not in the tower
    assert!(!mine.1.contains("patrol"), "{stored:?}");
}

#[test]
fn a_quest_kill_is_the_top_damagers_not_the_last_hits() {
    for (first, last, counts) in [(true, false, true), (false, true, false)] {
        let mut h = H::new();
        let p = h.join("gun-layer", false, "harbour");
        let o = h.join("powder-boy", false, "harbour");
        h.pick(p, "Bosun", 1);
        let foe = h.spawned(p)[0];
        h.got(p);
        // the participant `p` and `o`: 70 first, then the last hit of 40
        let by = |mine: bool| if mine { p } else { o };
        h.hit(p, foe, by(first), 70);
        h.hit(p, foe, by(last), 40);
        h.tick(10);
        assert!(!h.spawned(p).contains(&foe), "the foe is dead");
        let said = h.chats(p);
        assert_eq!(
            has(&said, "Harbour Duel: Foe sunk: 1/2."),
            counts,
            "{said:?}"
        );
        // whoever is credited, a kill is also the foe's death (npc 0.12.0)
        assert_eq!(count(&said, "Harbour Duel: Foe lost: 1/2."), 1, "{said:?}");
    }
}

#[test]
fn an_attempt_whose_last_player_leaves_takes_its_npcs_with_it() {
    let mut h = H::new();
    let p = h.join("duel-quitter", false, "harbour");
    let o = h.join("duel-watcher", false, "harbour");
    let a = h.arena_of(p);
    let skiffs = h.npcs(o, "skiff").len();
    h.start(a, p, "duel");
    let foe = h.spawned(o);
    assert_eq!(foe.len(), 1, "the foe");
    assert_eq!(h.npcs(o, "skiff").len(), skiffs + 1);
    // the duel's only participant goes: nothing the pack catches ends it
    oss_server::modules::core::kick(&mut h.zone, p);
    h.tick(5);
    assert_eq!(h.status(o).running, 0, "ended");
    assert!(h.spawned(o).is_empty(), "the foe is gone");
    assert_eq!(
        h.npcs(o, "skiff").len(),
        skiffs,
        "the arena's own skiffs stay"
    );
}

#[test]
fn a_quests_npcs_outlive_an_attempt_that_fails_with_its_player_in_it() {
    let mut h = H::new();
    let p = h.join("muster-late", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "muster");
    let crew = h.spawned(p);
    assert_eq!(crew.len(), 3, "the mate and two hands");
    // out of time, with its player still there: the pack's to clear
    h.tick(66 * 100);
    assert_eq!(h.status(p).running, 0, "failed");
    assert_eq!(h.spawned(p), crew, "they stay");
}

#[test]
fn an_events_npcs_stay_when_it_ends_with_nobody_in_it() {
    let mut h = H::new();
    let p = h.join("raid-runner", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "alarm");
    h.tick(2);
    let raider = h.spawned(p);
    assert_eq!(raider.len(), 1, "the raider");
    // everyone goes; the event runs on and ends without them
    h.go(p, "reef");
    h.tick(4 * 100);
    h.go(p, "harbour");
    assert_eq!(h.status(p).running, 0, "ended");
    assert_eq!(
        h.spawned(p),
        raider,
        "an event's NPCs are its pack's to clear"
    );
}

#[test]
fn a_ref_spawned_twice_into_a_full_room_waits_once_as_its_latest() {
    let mut h = H::new();
    let p = h.join("decoy-pilot", false, "berth");
    let a = h.arena_of(p);
    h.start(a, p, "decoy");
    // reported twice: two spawns of `decoy`, both refused
    for _ in 0..2 {
        h.talk(p, "Warden", "hi");
        h.talk(p, "Warden", "5");
        h.talk(p, "Warden", "bye");
    }
    assert!(h.spawned(p).is_empty(), "refused: no room");
    let own = h.npcs(p, "skiff");
    assert_eq!(own.len(), 1);
    h.sink(p, own[0], None);
    h.tick(100);
    let decoy = h.spawned(p);
    assert_eq!(decoy.len(), 1, "one decoy");
    // the one that came is the one `@decoy` names
    h.sink(p, decoy[0], Some(p));
    h.tick(5);
    assert_eq!(h.status(p).running, 0, "done");
    // and no older one comes after it
    h.tick(300);
    assert!(h.spawned(p).is_empty(), "no other decoy");
}

#[test]
fn a_waiting_spawn_goes_when_its_attempt_ends() {
    let mut h = H::new();
    let p = h.join("berth-quitter", false, "berth");
    let o = h.join("berth-watcher", false, "berth");
    let a = h.arena_of(p);
    h.start(a, p, "duel");
    assert!(h.spawned(o).is_empty(), "refused: no room");
    oss_server::modules::core::kick(&mut h.zone, p);
    h.tick(5);
    assert_eq!(h.status(o).running, 0, "ended");
    let own = h.npcs(o, "skiff");
    h.sink(o, own[0], None);
    h.tick(300);
    assert!(h.spawned(o).is_empty(), "the foe never comes");
}

#[test]
fn a_waiting_spawn_goes_on_a_despawn_of_its_ref() {
    let mut h = H::new();
    let p = h.join("recall-pilot", false, "berth");
    let a = h.arena_of(p);
    h.start(a, p, "recall");
    assert!(h.spawned(p).is_empty(), "refused: no room");
    // reported: the scout is sent away before it came
    h.talk(p, "Warden", "hi");
    h.talk(p, "Warden", "5");
    h.talk(p, "Warden", "bye");
    let own = h.npcs(p, "skiff");
    h.sink(p, own[0], None);
    h.tick(300);
    assert_eq!(h.status(p).running, 1, "still running");
    assert!(h.spawned(p).is_empty(), "the scout never comes");
}

// A despawn by NPC id despawns no quest NPC (npc.md, "A quest's NPCs"):
// the quest's own spawns of the id stay, whether the room let them in or
// they are still waiting for it.
#[test]
fn a_despawn_by_npc_id_leaves_the_quests_own_spawns_made_or_waiting() {
    let mut h = H::new();
    let p = h.join("purge-pilot", false, "berth");
    let a = h.arena_of(p);
    h.start(a, p, "purge");
    assert!(h.spawned(p).is_empty(), "refused: no room");
    let own = h.npcs(p, "skiff");
    assert_eq!(own.len(), 1, "the berth's own skiff");
    // reported: the berth's own skiff goes, which frees a place, and the
    // scout waiting for one stays queued, so it comes
    h.talk(p, "Warden", "hi");
    h.talk(p, "Warden", "5");
    h.talk(p, "Warden", "bye");
    h.tick(300);
    assert_eq!(h.status(p).running, 1, "still running");
    let scout = h.spawned(p);
    assert_eq!(scout.len(), 1, "the waiting scout came");
    assert!(
        !h.npcs(p, "skiff").contains(&own[0]),
        "the berth's own went"
    );
    // reported again: the scout, made now, stays as well
    h.talk(p, "Warden", "hi");
    h.talk(p, "Warden", "5");
    h.talk(p, "Warden", "bye");
    h.tick(5);
    assert_eq!(h.spawned(p), scout, "the made scout stays");
    assert!(h.npcs(p, "skiff").contains(&scout[0]), "alive");
}

#[test]
fn past_the_cap_a_refused_spawn_is_not_kept() {
    let mut h = H::new();
    let p = h.join("swarm-pilot", false, "berth");
    let a = h.arena_of(p);
    // sixteen refs refused, then a seventeenth: one past the cap
    h.start(a, p, "swarm");
    h.talk(p, "Warden", "hi");
    h.talk(p, "Warden", "5");
    h.talk(p, "Warden", "bye");
    assert!(h.spawned(p).is_empty(), "refused: no room");
    // one place, freed again and again: each waiting spawn comes in turn
    let own = h.npcs(p, "skiff");
    assert_eq!(own.len(), 1);
    h.sink(p, own[0], None);
    let mut came = 0;
    for _ in 0..20 {
        h.tick(100);
        let now = h.spawned(p);
        if now.is_empty() {
            break;
        }
        assert_eq!(now.len(), 1, "one place");
        came += 1;
        h.sink(p, now[0], None);
    }
    assert_eq!(
        came,
        quest::MAX_WAITING_SPAWNS,
        "the seventeenth was not kept"
    );
    h.tick(300);
    assert!(h.spawned(p).is_empty(), "and never comes");
}

#[test]
fn waiting_spawns_go_with_a_world_dropped_as_idle() {
    // the lighthouse's two NPCs and the reef's boss reserve (2, the
    // default) fill the zone's four places, so the reef's scout waits
    let mut h = H::open(zone("MaxPerZone = 4"));
    let keeper = h.join("lamp-keeper", false, "lighthouse");
    let p = h.join("reef-scout", false, "reef");
    let a = h.arena_of(p);
    h.start(a, p, "recall");
    assert_eq!(h.status(p).running, 1);
    assert!(npc::has_world(&h.zone, a), "built for the spawn");
    assert!(h.spawned(p).is_empty(), "refused: no room");
    // the reef has no spawn lines: its empty world goes after 60 s
    h.tick(62 * 100);
    assert!(!npc::has_world(&h.zone, a), "dropped while empty");
    // room again: the retry builds no world, and the scout is gone
    for id in ["keeper", "barge"] {
        for n in h.npcs(keeper, id) {
            h.sink(keeper, n, None);
        }
    }
    h.tick(300);
    assert!(!npc::has_world(&h.zone, a), "not built again");
    assert_eq!(h.status(p).running, 1, "the attempt runs on");
    // a second pilot's recall builds the world again, with room for two:
    // only its own scout comes, never the first attempt's stale one
    let q = h.login("reef-second", false);
    assert_eq!(h.go_refused(q, "reef"), a);
    h.start(a, q, "recall");
    h.tick(300);
    assert!(npc::has_world(&h.zone, a), "built for the new spawn");
    assert_eq!(h.spawned(p).len(), 1, "the second pilot's scout alone");
}

#[test]
fn a_named_quest_spawn_the_room_refused_comes_once_there_is_room() {
    let mut h = H::new();
    let p = h.join("berth-pilot", false, "berth");
    let a = h.arena_of(p);
    // the warden and a skiff fill the berth's two places
    h.start(a, p, "duel");
    assert_eq!(h.status(p).running, 1);
    assert!(h.spawned(p).is_empty(), "refused: no room");
    h.tick(300);
    assert!(h.spawned(p).is_empty(), "still no room");
    // the berth's own skiff sinks: its place is the foe's within a second
    let own = h.npcs(p, "skiff");
    assert_eq!(own.len(), 1);
    h.sink(p, own[0], None);
    h.tick(100);
    let foe = h.spawned(p);
    assert_eq!(foe.len(), 1, "the foe, once there was room");
    // and its `@foe` goal and rule meet it
    h.chats(p);
    h.sink(p, foe[0], Some(p));
    let said = h.chats(p);
    assert!(has(&said, "The foe went down."), "{said:?}");
    assert!(has(&said, "Harbour Duel: Foe sunk: 1/2."), "{said:?}");
}

#[test]
fn a_quest_spawn_keeps_the_boss_reserve_and_one_refused_is_never_queued() {
    let mut h = H::open(zone("MaxPerZone = 5"));
    // the lighthouse's two NPCs count toward the zone's five
    h.join("lamp-trimmer", false, "lighthouse");
    let p = h.join("reef-diver", false, "reef");
    let a = h.arena_of(p);
    // the reef's empty world goes, and the quest builds it again
    h.tick(62 * 100);
    assert!(!npc::has_world(&h.zone, a), "dropped while empty");
    h.ship(p, 3);
    h.tick(10);
    assert_eq!(h.status(p).running, 1, "the rally starts");
    // three places are left in the zone, and the reef's boss reserve (2,
    // the default) takes two: one of the rally's three
    assert_eq!(h.spawned(p).len(), 1, "one of three");
    assert_eq!(h.queued(), 0, "the refused aren't queued");
    // room again, once the one spawned is gone: the refused never come
    let one = h.spawned(p)[0];
    h.sink(p, one, None);
    h.tick(30 * 100);
    assert_eq!(h.queued(), 0);
    assert!(npc::has_world(&h.zone, a));
    assert!(h.npcs(p, "skiff").is_empty(), "none came later");
}

#[test]
fn an_engine_dropped_and_built_while_the_engines_are_out_waits_for_them() {
    let mut h = H::new();
    let p = h.join("line-handler", false, "harbour");
    h.pick(p, "Warden", 1);
    let a = h.arena_of(p);
    assert_eq!(h.status(p).running, 1);
    // as a handler running during the quest tick would
    let out = quest::take_engines(&mut h.zone).expect("loaded");
    quest::drop_arena(&mut h.zone, a);
    quest::build(&mut h.zone, a);
    quest::put_engines(&mut h.zone, out);
    // dropped, its attempt ended and stored, then built afresh
    assert_eq!(h.status(p).running, 0, "the old engine is gone");
    let stored = h.stored();
    assert!(stored[0].1.contains("\"skiffs\":\"failed\""), "{stored:?}");
    h.tick(2);
    let failed = BTreeMap::from([("skiffs".to_owned(), "failed".to_owned())]);
    assert_eq!(quest::states(&h.zone, p), failed, "in the new engine");
}

#[test]
fn a_kill_is_also_the_death_an_npc_death_start_waits_for_of_every_npc_of_the_id() {
    let mut h = H::new();
    let p = h.join("reef-pilot", false, "shoal");
    assert_eq!(h.status(p).running, 0);
    assert_eq!(h.status(p).subscribed, vec!["npc_death"]);
    let spars = h.npcs(p, "spar");
    assert_eq!(spars.len(), 2);
    // a player's kill of one: a kill, and the death an idle arena waits for
    h.got(p);
    h.sink(p, spars[0], Some(p));
    let said = h.chats(p);
    assert_eq!(count(&said, "Wreck Watch: started."), 1, "{said:?}");
    assert_eq!(count(&said, "Wreck Watch: complete."), 1, "{said:?}");
    // the other spar, of the same id, killed too: it counts again, though
    // the engine held the id dead (npc 0.13.0) and neither spar moved
    h.sink(p, spars[1], Some(p));
    let said = h.chats(p);
    assert_eq!(count(&said, "Wreck Watch: started."), 1, "{said:?}");
    assert_eq!(count(&said, "Wreck Watch: complete."), 1, "{said:?}");
    assert_eq!(h.status(p).running, 0);
}

#[test]
fn a_death_counts_after_a_health_too_small_for_the_engine_to_read() {
    let mut h = H::new();
    let p = h.join("hull-diver", false, "yard");
    assert_eq!(h.status(p).subscribed, vec!["npc_death", "npc_hp"]);
    let hulks = h.npcs(p, "hulk");
    assert_eq!(hulks.len(), 2);
    h.got(p);
    // one hulk sinks: the engine holds the id dead (npc 0.13.0)
    h.sink(p, hulks[0], None);
    let said = h.chats(p);
    assert_eq!(count(&said, "Salvage: complete."), 1, "{said:?}");
    // the other is left 3 of its 10000000 within one tick, so its first
    // health after the death is a health above 0, but below the millionth
    // the engine reads: the id stays dead to the engine (a hit does at most
    // 1000000)
    let a = h.arena_of(p);
    npc::with(&h.zone, |w| {
        let world = &mut w.arenas.get_mut(&a).expect("a world").world;
        for damage in [1_000_000; 9].into_iter().chain([999_997]) {
            world.run(|eng| eng.hit(hulks[1], i64::from(p.0), None, "bullet", damage));
        }
    })
    .expect("loaded");
    h.tick(5);
    assert!(h.npcs(p, "hulk").contains(&hulks[1]), "still afloat");
    h.got(p);
    // its death still counts: the move before it brings the id back
    h.sink(p, hulks[1], None);
    let said = h.chats(p);
    assert_eq!(count(&said, "Salvage: complete."), 1, "{said:?}");
}

#[test]
fn a_near_on_an_npc_that_never_moves_has_its_centre_sent_once() {
    let mut h = H::new();
    let p = h.join("buoy-tender", false, "shoal");
    // the buoy's position, from its spawn, and not again while it stays
    let fed = h.status(p).fed;
    assert_eq!(fed, 1, "the buoy's place, once");
    h.tick(300);
    assert_eq!(h.status(p).fed, fed, "sent once, not every tick");
    // far from it when the quest starts, then near
    h.at(p, (8800, 8800));
    let a = h.arena_of(p);
    h.got(p);
    h.start(a, p, "beacon");
    assert_eq!(h.status(p).running, 1);
    assert!(h.chats(p).iter().all(|l| !l.contains("done")), "not yet");
    h.at(p, (8320, 8320));
    let said = h.chats(p);
    assert!(has(&said, "Beacon: Reach the buoy: done."), "{said:?}");
    assert!(has(&said, "Beacon: complete."), "{said:?}");
}

#[test]
fn quest_messages_and_banners_keep_to_their_audiences_limit_a_second() {
    let mut h = H::new();
    let p = h.join("gull-watcher", false, "shoal");
    let a = h.arena_of(p);
    h.start(a, p, "chatter");
    assert_eq!(h.status(p).running, 1);
    while h.t % 100 != 99 {
        h.tick(1);
    }
    h.got(p);
    // in and out of the shallows every tick: a rule fires every tick, with
    // a message and a banner, for three whole seconds
    for second in 0..3 {
        for t in 0..100 {
            let x = h.zone.players.get_mut(p).expect("the player");
            (x.pos.x, x.pos.y) = if t % 2 == 0 {
                (8050, 8050)
            } else {
                (8200, 8200)
            };
            h.tick(1);
        }
        let said = h.chats(p);
        assert_eq!(
            said.len(),
            quest::TEXTS_PER_SECOND as usize,
            "second {second}: {said:?}"
        );
        assert_eq!(said, vec!["Splash.", "Ahoy!", "Splash."], "second {second}");
    }
}

#[test]
fn a_wall_clock_put_in_after_the_real_clock_was_read_is_honoured() {
    let mut h = H::new();
    h.zone.res.remove::<quest::WallClock>();
    // the real clock is read for the engine's build, and for the start
    let p = h.join("chart-keeper", false, "harbour");
    h.pick(p, "Warden", 4);
    assert_eq!(h.status(p).running, 1);
    // before the real time, so that the real clock's never going back
    // can't stand in for it; read from the next tick, a whole second
    const LATE: i64 = 1_600_000_000;
    while h.t % 100 != 99 {
        h.tick(1);
    }
    h.zone.res.insert(quest::WallClock(LATE));
    // three whole seconds on, the bounty ends in a whole second's tick
    h.tick(1 + 3 * 100 - 1);
    let a = h.arena_of(p);
    let n = h.npcs(p, "skiff")[0];
    npc::with(&h.zone, |w| {
        w.arenas
            .get_mut(&a)
            .expect("a world")
            .world
            .run(|eng| eng.hit(n, i64::from(p.0), None, "bullet", 1000))
    })
    .expect("loaded");
    quest::leave(&mut h.zone, a, p);
    h.tick(1);
    assert_eq!(h.t % 100, 0);
    let stored = h.stored();
    let row: serde_json::Value = serde_json::from_str(&stored[0].1).expect("json");
    assert_eq!(row["run"]["last_end"]["bounty"], LATE + 3, "{stored:?}");
}

#[test]
fn engines_taken_within_a_take_wait_for_the_outer_put() {
    let mut h = H::new();
    let p = h.join("line-handler", false, "harbour");
    h.pick(p, "Warden", 1);
    let a = h.arena_of(p);
    assert_eq!(h.status(p).running, 1);
    let outer = quest::take_engines(&mut h.zone).expect("loaded");
    let inner = quest::take_engines(&mut h.zone).expect("loaded");
    quest::drop_arena(&mut h.zone, a);
    // the inner put doesn't end the wait: the outer engines are still out
    quest::put_engines(&mut h.zone, inner);
    assert!(h.stored().is_empty(), "nothing dropped yet");
    quest::put_engines(&mut h.zone, outer);
    // then the drop: its attempt ended and stored
    assert!(quest::status(&h.zone, a).is_none(), "dropped");
    let stored = h.stored();
    assert!(stored[0].1.contains("\"skiffs\":\"failed\""), "{stored:?}");
}

#[test]
fn an_engine_found_where_the_engines_are_put_back_is_dropped_with_its_players_stored() {
    let mut h = H::new();
    let p = h.join("line-handler", false, "harbour");
    h.pick(p, "Warden", 1);
    let a = h.arena_of(p);
    assert_eq!(h.status(p).running, 1);
    // put back out of the order they were taken: the harbour's engine is
    // in the zone's worlds when the empty inner take is put back over it
    let outer = quest::take_engines(&mut h.zone).expect("loaded");
    let inner = quest::take_engines(&mut h.zone).expect("loaded");
    quest::put_engines(&mut h.zone, outer);
    quest::put_engines(&mut h.zone, inner);
    assert!(quest::status(&h.zone, a).is_none(), "dropped");
    let stored = h.stored();
    assert!(stored[0].1.contains("\"skiffs\":\"failed\""), "{stored:?}");
    // and built again as any dropped engine is, from what was stored
    quest::build(&mut h.zone, a);
    h.tick(2);
    let failed = BTreeMap::from([("skiffs".to_owned(), "failed".to_owned())]);
    assert_eq!(quest::states(&h.zone, p), failed);
}

/// Collects the `npc` warnings logged while a zone is built or stepped.
struct NpcWarn(Arc<Mutex<Vec<String>>>);

struct WarnMessage(String);

impl tracing::field::Visit for WarnMessage {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: tracing::Subscriber> Layer<S> for NpcWarn {
    fn on_event(&self, ev: &tracing::Event<'_>, _: Context<'_, S>) {
        if ev.metadata().target() != "npc" || *ev.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut m = WarnMessage(String::new());
        ev.record(&mut m);
        if let Ok(mut lines) = self.0.lock() {
            lines.push(m.0);
        }
    }
}

#[test]
fn a_pack_with_an_lvz_action_whose_id_is_not_a_number_is_refused_at_load() {
    let mut h = H::new();
    let p = h.login("brick-layer", false);
    // the pack check refuses the arena at load: it runs, but has no world
    // and no quest engine
    let a = h.go_refused(p, "broken");
    assert!(!npc::has_world(&h.zone, a), "no world built");
    assert!(quest::status(&h.zone, a).is_none(), "no quest engine");
    // the quest host's own pack check refuses it too, with a warning
    let sink = Arc::new(Mutex::new(Vec::new()));
    let sub = tracing_subscriber::registry().with(NpcWarn(Arc::clone(&sink)));
    tracing::subscriber::with_default(sub, || quest::build(&mut h.zone, a));
    let warnings = sink.lock().map(|g| g.clone()).unwrap_or_default();
    assert!(
        warnings.iter().any(|w| w.contains("not-a-number")),
        "a warning by the pack check: {warnings:?}"
    );
    assert!(quest::status(&h.zone, a).is_none(), "still no quest engine");
}

#[test]
fn a_ball_pickup_feeds_ball_carry_to_a_running_quest() {
    let mut h = H::new();
    let p = h.join("ball-boy", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "ballcarry");
    assert_eq!(h.status(p).running, 1);
    h.got(p);
    h.zone.fire(&BallPickup {
        arena: a,
        player: p,
        ball: 0,
    });
    h.tick(5);
    let said = h.chats(p);
    assert!(has(&said, "Ball Carry: Ball carried: done."), "{said:?}");
    assert!(has(&said, "Ball Carry: complete."), "{said:?}");
}

#[test]
fn a_ball_fire_feeds_ball_drop_to_a_running_quest() {
    let mut h = H::new();
    let p = h.join("ball-thrower", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "ballcarry");
    let before = h.status(p).fed;
    h.zone.fire(&BallFire {
        arena: a,
        player: p,
        ball: 0,
    });
    h.tick(5);
    assert!(
        h.status(p).fed > before,
        "a ball drop is fed while a quest runs"
    );
}

#[test]
fn a_goal_feeds_ball_goal_to_a_running_quest() {
    let mut h = H::new();
    let p = h.join("striker", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "ballgoal");
    h.got(p);
    h.zone.fire(&Goal {
        arena: a,
        player: p,
        ball: 0,
        x: 10,
        y: 10,
    });
    h.tick(5);
    let said = h.chats(p);
    assert!(has(&said, "Ball Goal: Ball in: done."), "{said:?}");
    assert!(has(&said, "Ball Goal: complete."), "{said:?}");
}

#[test]
fn a_ball_drop_goal_is_met_by_a_drop_in_its_area() {
    let mut h = H::new();
    let p = h.join("ball-dropper", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "balldropat");
    let drop = |h: &mut H| {
        h.zone.fire(&BallFire {
            arena: a,
            player: p,
            ball: 0,
        });
        h.tick(5);
    };
    h.at(p, (8300, 8300));
    h.tick(2);
    drop(&mut h);
    assert_eq!(h.status(p).running, 1, "dropped outside the drop zone");
    h.got(p);
    h.at(p, (8560, 8560));
    h.tick(2);
    drop(&mut h);
    let said = h.chats(p);
    assert!(has(&said, "Ball Drop: Ball dropped: done."), "{said:?}");
    assert!(has(&said, "Ball Drop: complete."), "{said:?}");
}

#[test]
fn a_ball_goal_with_at_is_met_only_by_a_goal_tile_in_it() {
    let mut h = H::new();
    let p = h.join("sharpshooter", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "ballgoalat");
    let score = |h: &mut H, x: i16, y: i16| {
        h.zone.fire(&Goal {
            arena: a,
            player: p,
            ball: 0,
            x,
            y,
        });
        h.tick(5);
    };
    // the carrier stands in the goal mouth; where the ball scored is what counts
    h.at(p, (8488, 8648));
    h.tick(2);
    score(&mut h, 10, 10);
    // tile 529's centre, 8472, is just outside; so is tile 530's corner, 8480
    score(&mut h, 529, 540);
    // x and y the other way round
    score(&mut h, 540, 530);
    assert_eq!(h.status(p).running, 1, "scored outside the goal mouth");
    h.got(p);
    // tile 530's centre is 8488, tile 540's 8648
    score(&mut h, 530, 540);
    let said = h.chats(p);
    assert!(has(&said, "Ball Goal At: Ball in: done."), "{said:?}");
    assert!(has(&said, "Ball Goal At: complete."), "{said:?}");
}

#[test]
fn a_flag_gain_feeds_flag_pickup_to_a_running_quest() {
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "flagpickup");
    h.got(p);
    h.zone.fire(&FlagGain {
        arena: a,
        player: p,
        fid: 0,
        how: GainHow::Pickup,
    });
    h.tick(5);
    let said = h.chats(p);
    assert!(has(&said, "Flag Pickup: Flag taken: done."), "{said:?}");
    assert!(has(&said, "Flag Pickup: complete."), "{said:?}");
}

#[test]
fn a_flag_drop_feeds_at_the_place_the_flag_is_put() {
    let mut h = H::new();
    let p = h.join("flag-dropper", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "flagdrop");
    h.got(p);
    // dropped outside the zone: no goal
    h.zone.fire(&FlagLost {
        arena: a,
        player: p,
        fid: 0,
        reason: Cleanup::Dropped,
    });
    h.zone.fire(&FlagOnMap {
        arena: a,
        fid: 0,
        x: 100,
        y: 100,
        freq: -1,
    });
    h.tick(5);
    let said = h.chats(p);
    assert!(!said.iter().any(|l| l.contains("Flag dropped")), "{said:?}");
    // dropped inside: the goal is met
    h.zone.fire(&FlagLost {
        arena: a,
        player: p,
        fid: 0,
        reason: Cleanup::Dropped,
    });
    h.zone.fire(&FlagOnMap {
        arena: a,
        fid: 0,
        x: 530,
        y: 530,
        freq: -1,
    });
    h.tick(5);
    let said = h.chats(p);
    assert!(has(&said, "Flag Drop: Flag dropped: done."), "{said:?}");
    assert!(has(&said, "Flag Drop: complete."), "{said:?}");
}

#[test]
fn a_flag_lost_by_a_kill_and_then_gained_is_not_a_drop() {
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "harbour");
    let q = h.join("killer", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "flagdrop");
    h.got(p);
    // killed carrying the flag: it goes to the killer, not to the map
    h.zone.fire(&FlagLost {
        arena: a,
        player: p,
        fid: 0,
        reason: Cleanup::KillNormal,
    });
    h.zone.fire(&FlagGain {
        arena: a,
        player: q,
        fid: 0,
        how: GainHow::Kill,
    });
    // the flag is later put back inside the drop zone: not `p`'s drop
    h.zone.fire(&FlagOnMap {
        arena: a,
        fid: 0,
        x: 530,
        y: 530,
        freq: -1,
    });
    h.tick(5);
    let said = h.chats(p);
    assert!(!said.iter().any(|l| l.contains("Flag dropped")), "{said:?}");
    assert_eq!(h.status(p).running, 1, "the drop goal is not met");
}

#[test]
fn a_green_pickup_feeds_prize_by_its_checker_name() {
    let mut h = H::new();
    let p = h.join("prize-taker", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "prizequest");
    h.got(p);
    h.zone.fire(&GreenPickup {
        arena: a,
        player: p,
        x: 10,
        y: 10,
        prize: 24,
        broadcast: true,
    });
    h.tick(5);
    let said = h.chats(p);
    assert!(has(&said, "Prize: Thor taken: done."), "{said:?}");
    assert!(has(&said, "Prize: complete."), "{said:?}");
}

#[test]
fn attaching_to_a_host_feeds_attach_to_a_running_quest() {
    let mut h = H::new();
    let p = h.join("turret-gunner", false, "harbour");
    let q = h.join("tank-driver", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "attachquest");
    h.got(p);
    h.zone.fire(&Attach {
        arena: a,
        player: p,
        host: Some(q),
    });
    h.tick(5);
    let said = h.chats(p);
    assert!(has(&said, "Attach: Attached: done."), "{said:?}");
    assert!(has(&said, "Attach: complete."), "{said:?}");
}

#[test]
fn an_attach_to_no_host_is_not_fed() {
    let mut h = H::new();
    let p = h.join("turret-gunner", false, "cove");
    let a = h.arena_of(p);
    h.start(a, p, "attachquest");
    let before = h.status(p).fed;
    h.zone.fire(&Attach {
        arena: a,
        player: p,
        host: None,
    });
    h.tick(5);
    assert_eq!(h.status(p).fed, before, "a detach is not fed");
    assert_eq!(h.status(p).running, 1, "the attach goal is not met");
}

#[test]
fn an_arena_with_no_running_quest_is_fed_none_of_the_ball_flag_prize_or_attach_events() {
    let mut h = H::new();
    let p = h.join("idle-watcher", false, "harbour");
    let a = h.arena_of(p);
    let idle = h.status(p);
    assert!(idle.subscribed.is_empty(), "{idle:?}");
    h.zone.fire(&BallPickup {
        arena: a,
        player: p,
        ball: 0,
    });
    h.zone.fire(&BallFire {
        arena: a,
        player: p,
        ball: 0,
    });
    h.zone.fire(&Goal {
        arena: a,
        player: p,
        ball: 0,
        x: 10,
        y: 10,
    });
    h.zone.fire(&FlagGain {
        arena: a,
        player: p,
        fid: 0,
        how: GainHow::Pickup,
    });
    h.zone.fire(&FlagLost {
        arena: a,
        player: p,
        fid: 0,
        reason: Cleanup::Dropped,
    });
    h.zone.fire(&FlagOnMap {
        arena: a,
        fid: 0,
        x: 10,
        y: 10,
        freq: -1,
    });
    h.zone.fire(&GreenPickup {
        arena: a,
        player: p,
        x: 10,
        y: 10,
        prize: 24,
        broadcast: true,
    });
    h.zone.fire(&Attach {
        arena: a,
        player: p,
        host: Some(p),
    });
    h.tick(20);
    assert_eq!(h.status(p).fed, idle.fed, "nothing fed while idle");
}

#[test]
fn a_no_hit_quest_fails_when_the_client_reports_damage() {
    let mut h = H::new();
    let p = h.join("spotter", false, "harbour");
    let a = h.arena_of(p);
    assert_eq!(
        watchdamage::module_watch_count(&h.zone, p),
        0,
        "idle: not watched"
    );
    h.start(a, p, "untouched");
    assert_eq!(h.status(p).running, 1);
    assert_eq!(
        watchdamage::module_watch_count(&h.zone, p),
        1,
        "watched while it runs"
    );
    // the client's own report: the no-hit quest fails
    h.zone.fire(&watchdamage::PlayerDamage {
        arena: a,
        player: p,
        time: 0,
        entries: Vec::new(),
    });
    h.tick(5);
    let said = h.chats(p);
    assert!(has(&said, "Untouched: failed. You were hit."), "{said:?}");
    assert_eq!(h.status(p).running, 0);
    assert_eq!(
        watchdamage::module_watch_count(&h.zone, p),
        0,
        "off once it fails"
    );
}

#[test]
fn damage_watching_turns_off_when_the_player_leaves() {
    let mut h = H::new();
    let p = h.join("lookout", false, "harbour");
    let a = h.arena_of(p);
    assert_eq!(
        watchdamage::module_watch_count(&h.zone, p),
        0,
        "idle: not watched"
    );
    h.start(a, p, "untouched");
    assert_eq!(h.status(p).running, 1);
    assert_eq!(
        watchdamage::module_watch_count(&h.zone, p),
        1,
        "watched while it runs"
    );
    h.go(p, "harbour2");
    assert_eq!(
        watchdamage::module_watch_count(&h.zone, p),
        0,
        "off once they leave"
    );
}

/// The lane's bricks: a row and a column, on the pack's default NPC
/// frequency.
const LANE: [Seen; 2] = [(518, 518, 537, 518, 9999), (537, 519, 537, 537, 9999)];

impl H {
    /// Whether the map tile (`x`, `y`) of `p`'s arena is solid: a brick
    /// counts as a wall.
    fn solid(&self, p: PlayerId, x: i32, y: i32) -> bool {
        let a = self.arena_of(p);
        oss_server::modules::mapdata::arena_map(&self.zone, a).is_some_and(|m| m.tile(x, y) != 0)
    }
}

#[test]
fn bricks_drop_along_the_path_and_a_repeated_bricks_is_a_noop() {
    let mut h = H::new();
    let p = h.join("brick-layer", false, "quay");
    let a = h.arena_of(p);
    h.got(p);
    h.start(a, p, "brickwall");
    assert_eq!(h.status(p).running, 1);
    // the two `bricks` on the stage dropped one set, not two
    let dropped = h.dropped_bricks(p);
    assert_eq!(dropped, LANE.to_vec(), "{dropped:?}");
}

#[test]
fn quest_bricks_are_kept_past_one_brick_lifetime() {
    let mut h = H::new();
    let p = h.join("brick-layer", false, "quay");
    let a = h.arena_of(p);
    h.got(p);
    h.start(a, p, "brickwall");
    h.got(p);
    // the bricks last 200 ticks; held past that, they are dropped again
    h.tick(250);
    let dropped = h.dropped_bricks(p);
    assert_eq!(dropped, LANE.to_vec(), "dropped again: {dropped:?}");
    assert!(h.solid(p, 518, 518) && h.solid(p, 537, 537), "still up");
}

#[test]
fn clear_bricks_lifts_the_path() {
    let mut h = H::new();
    let p = h.join("brick-layer", false, "quay");
    let a = h.arena_of(p);
    h.got(p);
    h.start(a, p, "brickwall");
    h.got(p);
    h.talk(p, "Warden", "hi");
    h.talk(p, "Warden", "5");
    let packets = h.brick_packets(p);
    assert_eq!(packets, vec![Vec::new()], "a clear: {packets:?}");
    assert!(!h.solid(p, 518, 518), "the lane is gone");
}

#[test]
fn quest_bricks_go_when_the_attempt_ends() {
    let mut h = H::new();
    let p = h.join("brick-layer", false, "quay");
    let a = h.arena_of(p);
    h.got(p);
    h.start(a, p, "brickwall");
    h.got(p);
    h.kill_skiff(p);
    assert_eq!(h.status(p).running, 0, "done");
    let packets = h.brick_packets(p);
    assert_eq!(packets.last(), Some(&Vec::new()), "lifted: {packets:?}");
    assert!(!h.solid(p, 518, 518), "the lane is gone");
}

#[test]
fn a_participant_leaving_ends_the_attempt_and_lifts_its_bricks() {
    let mut h = H::new();
    let p = h.join("brick-layer", false, "quay");
    let a = h.arena_of(p);
    h.got(p);
    h.start(a, p, "brickwall");
    h.got(p);
    assert_eq!(h.status(p).running, 1);
    quest::leave(&mut h.zone, a, p);
    h.tick(1);
    assert_eq!(h.status(p).running, 0, "the attempt ended with the leaver");
    let packets = h.brick_packets(p);
    assert_eq!(packets.last(), Some(&Vec::new()), "lifted: {packets:?}");
    assert!(!h.solid(p, 518, 518), "the lane is gone");
}

#[test]
fn lvz_show_and_hide_reach_participants_and_the_arena_and_are_replayed() {
    let mut h = H::new();
    let p = h.join("lamp-lighter", false, "quay");
    let q = h.join("idle-bystander", false, "quay");
    let a = h.arena_of(p);
    h.got(p);
    h.got(q);
    h.start(a, p, "flare");
    // `p` is a participant and the arena: both toggles. `q` is only in the
    // arena: object 1 (arena) but not object 2 (participants).
    let shown = h.toggles(p);
    assert!(shown.contains(&(1, true)), "{shown:?}");
    assert!(shown.contains(&(2, true)), "{shown:?}");
    let others = h.toggles(q);
    assert!(others.contains(&(1, true)), "{others:?}");
    assert!(!others.contains(&(2, true)), "{others:?}");
    // a player joining later is told the arena-wide change
    let r = h.join("late-joiner", false, "quay");
    let replayed = h.toggles(r);
    assert!(replayed.contains(&(1, true)), "replayed: {replayed:?}");
    assert!(!replayed.contains(&(2, true)), "{replayed:?}");
    // the warden's report hides both
    h.talk(p, "Warden", "hi");
    h.talk(p, "Warden", "5");
    let hidden = h.toggles(p);
    assert!(hidden.contains(&(1, false)), "{hidden:?}");
    assert!(hidden.contains(&(2, false)), "{hidden:?}");
    let others = h.toggles(q);
    assert!(others.contains(&(1, false)), "{others:?}");
    assert!(!others.contains(&(2, false)), "{others:?}");
}

#[test]
fn lvz_accepts_the_highest_object_id() {
    let mut h = H::new();
    let p = h.join("lamp-lighter", false, "quay");
    let a = h.arena_of(p);
    h.got(p);
    h.start(a, p, "hi_lvz");
    let shown = h.toggles(p);
    assert!(shown.contains(&(32767, true)), "{shown:?}");
}

// ---- balls, flags, prizes, warps and sounds

/// The mooring, the place the ball and flag actions name, in pixels and in
/// tiles.
const MOOR: (i16, i16) = (8300, 8300);
const MOOR_TILE: (i16, i16) = (518, 518);
/// The middle of the tower, where the warp action sends, in tiles.
const TOWER_TILE: (i16, i16) = (556, 506);

impl H {
    /// The packets of kind `kind` `p` was sent, decoded.
    fn sent<P: Packet>(&mut self, p: PlayerId, kind: u8) -> Vec<P> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&kind))
            .map(|(d, _)| P::decode(&d).expect("decodes"))
            .collect()
    }

    /// The sound bytes of the chat messages `p` was sent.
    fn sounds(&mut self, p: PlayerId) -> Vec<u8> {
        self.sent::<S2CChat>(p, s2c::kind::CHAT)
            .into_iter()
            .map(|c| c.0.sound)
            .filter(|&n| n != 0)
            .collect()
    }

    /// `p` picks up the zone's ball `bid`, as their client asks.
    fn pick_up(&mut self, p: PlayerId, bid: usize) {
        let a = self.arena_of(p);
        let time = balls::balls(&self.zone, a)[bid].time;
        let mut buf = Vec::new();
        c2s::PickupBall {
            ball_id: u8::try_from(bid).expect("a ball id"),
            time,
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(5);
    }

    /// The warnings the quest host logs while `f` runs.
    fn warned(&mut self, f: impl FnOnce(&mut Self)) -> Vec<String> {
        // one subscriber for the whole run, not one per test: a warning first
        // met on a thread with no subscriber would be cached as never wanted
        static GLOBAL: std::sync::Once = std::sync::Once::new();
        GLOBAL.call_once(|| {
            let sub = tracing_subscriber::registry().with(ThreadWarn);
            tracing::subscriber::set_global_default(sub).expect("the only global subscriber");
        });
        let sink = Arc::new(Mutex::new(Vec::new()));
        THREAD_WARN.with(|s| *s.borrow_mut() = Some(NpcWarn(Arc::clone(&sink))));
        f(self);
        THREAD_WARN.with(|s| *s.borrow_mut() = None);
        sink.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// The engine flag index of each `flag_lost` the quest host feeds its
    /// engines while `f` runs (logged as it is fed; the tests check its
    /// effect on goals too).
    fn flag_losts(&mut self, f: impl FnOnce(&mut Self)) -> Vec<u64> {
        // the subscriber `warned` installs sees every event
        self.warned(|_| {});
        THREAD_LOST.with(|n| n.borrow_mut().clear());
        f(self);
        THREAD_LOST.with(|n| n.borrow_mut().split_off(0))
    }

    /// The arena's balls, as `(state, x, y)`.
    fn balls(&self, a: ArenaId) -> Vec<(BallState, i16, i16)> {
        balls::balls(&self.zone, a)
            .into_iter()
            .map(|b| (b.state, b.x, b.y))
            .collect()
    }
}

thread_local! {
    /// Where [`H::warned`] collects this thread's `npc` warnings.
    static THREAD_WARN: std::cell::RefCell<Option<NpcWarn>> =
        const { std::cell::RefCell::new(None) };
}

/// Hands each `npc` warning to the collector of the thread it was logged on.
struct ThreadWarn;

impl<S: tracing::Subscriber> Layer<S> for ThreadWarn {
    fn on_event(&self, ev: &tracing::Event<'_>, cx: Context<'_, S>) {
        if ev.metadata().target() == "npc" && *ev.metadata().level() == tracing::Level::DEBUG {
            let mut m = LostFlag(String::new(), None);
            ev.record(&mut m);
            if let (true, Some(flag)) = (m.0 == "flag_lost", m.1) {
                THREAD_LOST.with(|n| n.borrow_mut().push(flag));
            }
        }
        THREAD_WARN.with(|s| {
            if let Some(w) = s.borrow().as_ref() {
                w.on_event(ev, cx);
            }
        });
    }
}

thread_local! {
    /// The engine flag index of each `flag_lost` the quest host fed on this
    /// thread, for [`H::flag_losts`].
    static THREAD_LOST: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A debug line's message and `flag` field.
struct LostFlag(String, Option<u64>);

impl tracing::field::Visit for LostFlag {
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if field.name() == "flag" {
            self.1 = Some(value);
        }
    }
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

/// A quest ball at rest at the mooring.
const AT_MOOR: (BallState, i16, i16) = (BallState::OnMap, MOOR.0, MOOR.1);

#[test]
fn a_spawned_ball_picked_up_by_a_client_completes_a_ball_goal_and_goes_with_it() {
    let mut h = H::new();
    let p = h.join("crate-runner", false, "harbour");
    let a = h.arena_of(p);
    assert!(h.balls(a).is_empty(), "no balls of its own");
    h.got(p);
    h.start(a, p, "crate");
    // the arena's ball count grows by the quest's ball, at the mooring, and
    // every player is told where it is
    assert_eq!(h.balls(a), vec![AT_MOOR]);
    let seen = h.sent::<BallPosition>(p, s2c::kind::BALL);
    assert!(
        seen.iter().any(|b| b.ball_id == 0 && (b.x, b.y) == MOOR),
        "{seen:?}"
    );
    h.pick_up(p, 0);
    let said = h.chats(p);
    assert!(has(&said, "Crate Run: Crate carried: done."), "{said:?}");
    assert!(has(&said, "Crate Run: complete."), "{said:?}");
    // the attempt over, the ball count shrinks back
    assert!(h.balls(a).is_empty(), "{:?}", h.balls(a));
}

#[test]
fn a_ball_the_quest_didnt_spawn_never_meets_a_goal_on_its_ref() {
    let mut h = H::new();
    let p = h.join("crate-runner", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "crate");
    h.pick_up(p, 0);
    assert_eq!(
        h.status(p).running,
        0,
        "the first attempt (index 0) is done"
    );
    // the second attempt's ball is the engine's index 1, in the zone's
    // slot 0: the zone's ball 1 is not it
    h.start(a, p, "crate");
    assert_eq!(h.balls(a), vec![AT_MOOR]);
    h.got(p);
    h.zone.fire(&BallPickup {
        arena: a,
        player: p,
        ball: 1,
    });
    h.tick(5);
    let said = h.chats(p);
    assert!(
        !said.iter().any(|l| l.contains("Crate carried")),
        "{said:?}"
    );
    assert_eq!(h.status(p).running, 1);
    h.pick_up(p, 0);
    assert_eq!(h.status(p).running, 0, "its own ball counts");
}

#[test]
fn a_free_quest_ball_slot_stays_out_of_play_through_a_reset_game() {
    let mut h = H::new();
    let p = h.join("crate-runner", false, "harbour");
    let q = h.join("crate-keeper", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "crate");
    h.start(a, q, "crate");
    assert_eq!(h.balls(a), vec![AT_MOOR, AT_MOOR]);
    // the first attempt ends: its slot, below a live one, is held off the
    // map, out of play
    h.pick_up(p, 0);
    assert_eq!(h.status(p).running, 1);
    let held = h.balls(a);
    assert_eq!(held.len(), 2, "{held:?}");
    assert_eq!(held[0].0, BallState::None, "{held:?}");
    // a reset game (a win, or ?resetgame) sets every ball waiting: the free
    // slot is held again and the live quest ball goes back to its place,
    // and neither becomes a game ball when the reset's delay is over
    balls::end_game(&mut h.zone, a);
    h.tick(2);
    assert_eq!(h.balls(a)[0].0, BallState::None);
    assert_eq!(h.balls(a)[1], AT_MOOR);
    h.tick(3500);
    assert_eq!(h.balls(a)[0].0, BallState::None);
    assert_eq!(h.balls(a)[1], AT_MOOR);
    // a client can't take the held one
    h.pick_up(q, 0);
    assert_eq!(h.status(q).running, 1);
    // the second ends: every quest slot goes
    h.pick_up(q, 1);
    assert_eq!(h.status(q).running, 0);
    assert!(h.balls(a).is_empty(), "{:?}", h.balls(a));
}

#[test]
fn a_quest_ball_the_zone_takes_away_is_put_back() {
    let mut h = H::new();
    let p = h.join("crate-runner", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "crate");
    // a ball count set lower (a config reload, ?ballcount)
    balls::set_ball_count(&mut h.zone, a, 0);
    h.tick(2);
    assert_eq!(h.balls(a), vec![AT_MOOR], "put back");
    assert_eq!(h.status(p).running, 1);
    h.pick_up(p, 0);
    assert_eq!(h.status(p).running, 0, "and still the quest's ball");
}

#[test]
fn a_quest_ball_scored_goes_back_where_it_was_spawned() {
    let mut h = H::new();
    let p = h.join("crate-kicker", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "crates");
    h.pick_up(p, 0);
    let mut buf = Vec::new();
    c2s::ShootBall {
        ball_id: 0,
        x: 9000,
        y: 9000,
        x_speed: 0,
        y_speed: 0,
        pid: i16::try_from(p.0).expect("a pid"),
        time: u32::try_from(h.t).expect("a time"),
    }
    .encode(&mut buf);
    h.send(p, &buf);
    let mut buf = Vec::new();
    c2s::Goal {
        ball_id: 0,
        x: 562,
        y: 562,
    }
    .encode(&mut buf);
    h.send(p, &buf);
    // the zone puts a scored ball back somewhere as a game ball; the host
    // puts the quest's back at the mooring
    h.tick(2);
    assert_eq!(h.balls(a)[0], AT_MOOR);
}

#[test]
fn quest_balls_go_when_an_attempt_fails_is_left_or_its_engine_is_rebuilt_or_unloaded() {
    let mut h = H::new();
    let p = h.join("crate-runner", false, "harbour");
    let a = h.arena_of(p);
    // failed: the warden's report
    h.start(a, p, "crate");
    assert_eq!(h.balls(a).len(), 1);
    h.talk(p, "Warden", "hi");
    h.talk(p, "Warden", "5");
    assert_eq!(h.status(p).running, 0, "failed");
    assert!(h.balls(a).is_empty(), "after a fail: {:?}", h.balls(a));
    // left
    h.start(a, p, "crate");
    assert_eq!(h.balls(a).len(), 1);
    quest::leave(&mut h.zone, a, p);
    h.tick(1);
    assert!(h.balls(a).is_empty(), "after leaving: {:?}", h.balls(a));
    quest::enter(&mut h.zone, a, p);
    h.tick(2);
    // rebuilt
    h.start(a, p, "crate");
    assert_eq!(h.balls(a).len(), 1);
    quest::drop_arena(&mut h.zone, a);
    quest::build(&mut h.zone, a);
    h.tick(2);
    assert!(h.balls(a).is_empty(), "after a rebuild: {:?}", h.balls(a));
    // unloaded
    h.start(a, p, "crate");
    assert_eq!(h.balls(a).len(), 1);
    quest::unregister(&mut h.zone);
    assert!(h.balls(a).is_empty(), "after an unload: {:?}", h.balls(a));
}

#[test]
fn an_arena_holds_at_most_max_quest_balls() {
    let mut h = H::new();
    let p = h.join("crate-hoarder", false, "harbour");
    let a = h.arena_of(p);
    let warnings = h.warned(|h| h.start(a, p, "crates"));
    assert_eq!(h.balls(a).len(), quest::MAX_QUEST_BALLS);
    assert!(
        warnings.iter().any(|w| w.contains("MAX_QUEST_BALLS")),
        "{warnings:?}"
    );
}

#[test]
fn a_spawn_ball_where_a_goal_game_runs_warns_once_and_places_nothing() {
    for arena in ["pitch", "court"] {
        let mut h = H::new();
        let p = h.join("crate-runner", false, arena);
        let q = h.join("crate-keeper", false, arena);
        let a = h.arena_of(p);
        let before = h.balls(a).len();
        let warnings = h.warned(|h| {
            h.start(a, p, "crate");
            h.start(a, q, "crate");
        });
        assert_eq!(h.status(p).running, 2);
        let goal_game: Vec<&String> = warnings
            .iter()
            .filter(|w| w.contains("another game"))
            .collect();
        assert_eq!(goal_game.len(), 1, "{arena}: warned once: {warnings:?}");
        assert_eq!(h.balls(a).len(), before, "{arena}: nothing placed");
    }
}

#[test]
fn a_spawn_flag_with_no_flag_game_is_placed_by_the_zone_and_goes_with_the_attempt() {
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "harbour");
    let q = h.join("flag-follower", false, "harbour");
    let a = h.arena_of(p);
    assert_eq!(flagcore::carry_mode(&h.zone, a), None, "no flag game");
    let warnings = h.warned(|h| {
        h.start(a, p, "standard");
        h.start(a, q, "standard");
    });
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(h.status(p).running, 2);
    // a flag each, placed by the zone and held by the quests
    for fid in [0, 1] {
        let f = flagcore::get_flag(&h.zone, a, fid).expect("placed");
        assert_eq!(
            (f.state, f.x, f.y),
            (FlagState::OnMap, MOOR_TILE.0, MOOR_TILE.1)
        );
        assert!(
            flagcore::is_held(&h.zone, a, fid),
            "held apart from any game"
        );
    }
    // the first attempt's flag is its `@standard`, not the other's
    h.got(p);
    h.got(q);
    h.zone.fire(&FlagGain {
        arena: a,
        player: p,
        fid: 0,
        how: GainHow::Pickup,
    });
    h.tick(5);
    assert!(has(&h.chats(p), "Standard: complete."));
    assert!(!has(&h.chats(q), "Standard: complete."));
    assert_eq!(h.status(p).running, 1);
    let f = flagcore::get_flag(&h.zone, a, 0).expect("flag 0");
    assert_eq!(f.state, FlagState::None, "taken off with the attempt");
}

#[test]
fn a_spawn_flag_in_a_turf_game_warns_and_places_nothing() {
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "turf");
    let a = h.arena_of(p);
    assert_eq!(flagcore::carry_mode(&h.zone, a), Some(flagcore::CARRY_NONE));
    let before = flagcore::flag_count(&h.zone, a);
    let warnings = h.warned(|h| h.start(a, p, "standard"));
    assert!(
        warnings.iter().any(|w| w.contains("no flag game")),
        "{warnings:?}"
    );
    assert_eq!(flagcore::flag_count(&h.zone, a), before, "nothing placed");
}

#[test]
fn a_spawn_flag_in_a_flag_game_is_placed_counts_and_goes_with_the_attempt() {
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "pier");
    let a = h.arena_of(p);
    assert!(flagcore::carry_mode(&h.zone, a).is_some(), "a flag game");
    h.got(p);
    h.start(a, p, "standard");
    let f = flagcore::get_flag(&h.zone, a, 0).expect("flag 0");
    assert_eq!(
        (f.state, f.x, f.y),
        (FlagState::OnMap, MOOR_TILE.0, MOOR_TILE.1)
    );
    assert!(flagcore::is_held(&h.zone, a, 0), "held apart from the game");
    let seen = h.sent::<FlagLocation>(p, s2c::kind::FLAG_LOCATION);
    assert!(
        seen.iter()
            .any(|l| l.flag_id == 0 && (l.x, l.y) == (518, 518)),
        "{seen:?}"
    );
    h.zone.fire(&FlagGain {
        arena: a,
        player: p,
        fid: 0,
        how: GainHow::Pickup,
    });
    h.tick(5);
    let said = h.chats(p);
    assert!(has(&said, "Standard: Standard taken: done."), "{said:?}");
    assert!(has(&said, "Standard: complete."), "{said:?}");
    let f = flagcore::get_flag(&h.zone, a, 0).expect("flag 0");
    assert_eq!(f.state, FlagState::None, "taken off with the attempt");
    assert!(!flagcore::is_held(&h.zone, a, 0), "given back");
    // the next attempt's flag takes that slot, also after a rebuild
    quest::drop_arena(&mut h.zone, a);
    quest::build(&mut h.zone, a);
    h.tick(2);
    h.start(a, p, "standard");
    assert_eq!(flagcore::flag_count(&h.zone, a), 1);
    let f = flagcore::get_flag(&h.zone, a, 0).expect("flag 0");
    assert_eq!(f.state, FlagState::OnMap);
    assert!(flagcore::is_held(&h.zone, a, 0), "held again");
}

/// Inside the drop zone, and well outside it.
const IN_DROP_ZONE: (i16, i16) = (8560, 8560);
const FAR_OFF: (i16, i16) = (4000, 4000);

#[test]
fn a_flag_games_reset_or_victory_ends_a_game_flags_carry_once() {
    // oss-server#533: a reset with no winner (-1) and a victory (freq 0)
    for freq in [-1, 0] {
        let mut h = H::new();
        let p = h.join("flag-bearer", false, "pier");
        let a = h.arena_of(p);
        h.at(p, IN_DROP_ZONE);
        h.start(a, p, "flagdrop");
        h.at(p, FAR_OFF);
        h.start(a, p, "flagto");
        h.got(p);
        h.zone.fire(&FlagGain {
            arena: a,
            player: p,
            fid: 3,
            how: GainHow::Pickup,
        });
        h.tick(2);
        let lost = h.flag_losts(|h| {
            flagcore::flag_reset(&mut h.zone, a, freq, 10);
            h.tick(5);
        });
        assert!(
            !has(&h.chats(p), "Flag Drop: complete."),
            "freq {freq}: a reset is no drop"
        );
        assert_eq!(
            lost.len(),
            1,
            "freq {freq}: one flag_lost for the one carried flag"
        );
        // the carry ended: the zone is reached with no flag
        h.at(p, IN_DROP_ZONE);
        h.tick(5);
        assert!(!has(&h.chats(p), "Flag To: complete."), "freq {freq}");
        // and a flag taken again is carried again
        h.zone.fire(&FlagGain {
            arena: a,
            player: p,
            fid: 3,
            how: GainHow::Pickup,
        });
        h.tick(5);
        assert!(has(&h.chats(p), "Flag To: complete."), "freq {freq}");
    }
}

#[test]
fn a_flag_reset_with_no_quest_running_still_ends_a_carry_an_attempt_saw() {
    // the flag is taken during an attempt, which then ends; the reset comes
    // with nothing running, and a later quest must not count the flag
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "pier");
    let a = h.arena_of(p);
    h.at(p, FAR_OFF);
    h.start(a, p, "flagto");
    h.zone.fire(&FlagGain {
        arena: a,
        player: p,
        fid: 3,
        how: GainHow::Pickup,
    });
    h.tick(2);
    h.at(p, IN_DROP_ZONE);
    h.tick(5);
    assert!(has(&h.chats(p), "Flag To: complete."), "the first attempt");
    assert_eq!(h.status(p).running, 0);
    h.at(p, FAR_OFF);
    h.tick(2);
    flagcore::flag_reset(&mut h.zone, a, -1, 0);
    h.tick(2);
    h.start(a, p, "flagto");
    h.got(p);
    h.at(p, IN_DROP_ZONE);
    h.tick(5);
    assert!(
        !has(&h.chats(p), "Flag To: complete."),
        "the flag was lost before"
    );
}

#[test]
fn a_flag_dropped_with_no_quest_running_still_ends_a_carry_an_attempt_saw() {
    // oss-server#575: the flag is taken during an attempt, which then ends;
    // the drop comes with nothing running, and a later quest must not count
    // the flag
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "pier");
    let a = h.arena_of(p);
    h.at(p, FAR_OFF);
    h.start(a, p, "flagto");
    h.zone.fire(&FlagGain {
        arena: a,
        player: p,
        fid: 3,
        how: GainHow::Pickup,
    });
    h.tick(2);
    h.at(p, IN_DROP_ZONE);
    h.tick(5);
    assert!(has(&h.chats(p), "Flag To: complete."), "the first attempt");
    assert_eq!(h.status(p).running, 0);
    h.at(p, FAR_OFF);
    h.tick(2);
    let lost = h.flag_losts(|h| {
        h.zone.fire(&FlagLost {
            arena: a,
            player: p,
            fid: 3,
            reason: Cleanup::Dropped,
        });
        h.zone.fire(&FlagOnMap {
            arena: a,
            fid: 3,
            x: 250,
            y: 250,
            freq: -1,
        });
        h.tick(2);
    });
    assert_eq!(lost.len(), 1, "the idle drop is a flag_lost: {lost:?}");
    h.start(a, p, "flagto");
    h.got(p);
    h.at(p, IN_DROP_ZONE);
    h.tick(5);
    assert!(
        !has(&h.chats(p), "Flag To: complete."),
        "the flag was dropped before"
    );
    // and a flag taken again is carried again
    h.zone.fire(&FlagGain {
        arena: a,
        player: p,
        fid: 3,
        how: GainHow::Pickup,
    });
    h.tick(5);
    assert!(has(&h.chats(p), "Flag To: complete."), "carried again");
}

#[test]
fn a_flag_dropped_while_a_quest_runs_is_a_drop_not_a_loss() {
    // while a quest runs the drop goes to the engine as a flag_drop, as
    // before, and meets a flag_drop goal; no flag_lost goes with it
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "pier");
    let a = h.arena_of(p);
    h.at(p, FAR_OFF);
    h.start(a, p, "flagdrop");
    h.got(p);
    h.zone.fire(&FlagGain {
        arena: a,
        player: p,
        fid: 3,
        how: GainHow::Pickup,
    });
    h.tick(2);
    let lost = h.flag_losts(|h| {
        h.zone.fire(&FlagLost {
            arena: a,
            player: p,
            fid: 3,
            reason: Cleanup::Dropped,
        });
        // the drop is reported where the flag is put, inside the zone
        h.zone.fire(&FlagOnMap {
            arena: a,
            fid: 3,
            x: IN_DROP_ZONE.0 / 16,
            y: IN_DROP_ZONE.1 / 16,
            freq: -1,
        });
        h.tick(5);
    });
    assert!(lost.is_empty(), "{lost:?}");
    assert!(has(&h.chats(p), "Flag Drop: complete."));
}

#[test]
fn a_quest_flag_taken_back_at_its_attempts_end_is_lost_under_its_own_index() {
    // the attempt ends with its flag carried: the take-back is a flag_lost
    // of the quest flag's index, not an arena flag's
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "harbour");
    let a = h.arena_of(p);
    h.at(p, FAR_OFF);
    h.start(a, p, "flaghold");
    h.got(p);
    flagcore::set_flag(&mut h.zone, a, 0, flagcore::FlagInfo::carried(p));
    h.zone.fire(&FlagGain {
        arena: a,
        player: p,
        fid: 0,
        how: GainHow::Pickup,
    });
    h.tick(2);
    let lost = h.flag_losts(|h| {
        h.at(p, IN_DROP_ZONE);
        h.tick(5);
    });
    assert!(has(&h.chats(p), "Flag Hold: complete."));
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert!(
        lost[0] < ARENA_FLAG as u64,
        "the quest flag's own index: {lost:?}"
    );
}

#[test]
fn a_flag_dropped_before_a_reset_is_not_lost_again() {
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "pier");
    let a = h.arena_of(p);
    h.at(p, FAR_OFF);
    h.start(a, p, "flagto");
    h.got(p);
    h.zone.fire(&FlagGain {
        arena: a,
        player: p,
        fid: 3,
        how: GainHow::Pickup,
    });
    h.zone.fire(&FlagLost {
        arena: a,
        player: p,
        fid: 3,
        reason: Cleanup::Dropped,
    });
    // the drop is reported where the flag is put
    h.zone.fire(&FlagOnMap {
        arena: a,
        fid: 3,
        x: 100,
        y: 100,
        freq: -1,
    });
    h.tick(2);
    let lost = h.flag_losts(|h| {
        flagcore::flag_reset(&mut h.zone, a, -1, 0);
        h.tick(2);
    });
    assert!(lost.is_empty(), "no longer carried: {lost:?}");
    h.at(p, IN_DROP_ZONE);
    h.tick(5);
    assert!(!has(&h.chats(p), "Flag To: complete."));
}

#[test]
fn a_flag_games_reset_leaves_a_held_flags_carry_alone() {
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "pier");
    let a = h.arena_of(p);
    flagcore::reserve_flags(&mut h.zone, a, 2);
    assert!(flagcore::hold_flag(&mut h.zone, a, 1), "another module's");
    h.at(p, FAR_OFF);
    h.start(a, p, "flagto");
    h.got(p);
    for fid in [1, 3] {
        h.zone.fire(&FlagGain {
            arena: a,
            player: p,
            fid,
            how: GainHow::Pickup,
        });
    }
    h.tick(2);
    let lost = h.flag_losts(|h| {
        flagcore::flag_reset(&mut h.zone, a, -1, 0);
        h.tick(2);
    });
    assert_eq!(lost, [ARENA_FLAG as u64 + 3], "the game's flag only");
    // the held flag is still carried, so the zone is reached carrying it
    h.at(p, IN_DROP_ZONE);
    h.tick(5);
    assert!(has(&h.chats(p), "Flag To: complete."));
}

#[test]
fn a_standalone_reset_ends_a_quest_flags_carry_once() {
    // no flag game: a standalone reset reports each carried flag as lost
    // (Cleanup::Other) and fires no FlagReset; exactly one flag_lost
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "harbour");
    let a = h.arena_of(p);
    h.at(p, FAR_OFF);
    h.start(a, p, "flaghold");
    h.got(p);
    flagcore::set_flag(&mut h.zone, a, 0, flagcore::FlagInfo::carried(p));
    h.zone.fire(&FlagGain {
        arena: a,
        player: p,
        fid: 0,
        how: GainHow::Pickup,
    });
    h.tick(2);
    let lost = h.flag_losts(|h| {
        flagcore::flag_reset(&mut h.zone, a, -1, 0);
        h.tick(2);
    });
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert!(
        lost[0] < ARENA_FLAG as u64,
        "the quest flag's own index: {lost:?}"
    );
    h.at(p, IN_DROP_ZONE);
    h.tick(5);
    assert!(!has(&h.chats(p), "Flag Hold: complete."));
    assert_eq!(h.status(p).running, 1, "the attempt runs on");
}

#[test]
fn a_flag_taken_back_by_another_module_ends_its_carry_and_is_no_drop() {
    // Cleanup::Other: neither a flag_drop nor a carry kept
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "harbour");
    let a = h.arena_of(p);
    h.at(p, FAR_OFF);
    h.start(a, p, "flagto");
    h.start(a, p, "flagdrop");
    h.got(p);
    h.zone.fire(&FlagGain {
        arena: a,
        player: p,
        fid: 2,
        how: GainHow::Pickup,
    });
    h.tick(2);
    let lost = h.flag_losts(|h| {
        h.zone.fire(&FlagLost {
            arena: a,
            player: p,
            fid: 2,
            reason: Cleanup::Other,
        });
        h.zone.fire(&FlagOnMap {
            arena: a,
            fid: 2,
            x: 530,
            y: 530,
            freq: -1,
        });
        h.tick(2);
    });
    assert_eq!(lost, [ARENA_FLAG as u64 + 2]);
    // no drop, though the flag lies in the drop zone; and no carry, so
    // reaching the zone meets nothing
    h.at(p, IN_DROP_ZONE);
    h.tick(5);
    let said = h.chats(p);
    assert!(!has(&said, "Flag Drop: complete."), "{said:?}");
    assert!(!has(&said, "Flag To: complete."), "{said:?}");
}

#[test]
fn a_flag_games_reset_leaves_a_quest_flag_where_it_is() {
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "pier");
    let a = h.arena_of(p);
    h.start(a, p, "standard");
    flagcore::flag_reset(&mut h.zone, a, -1, 0);
    h.tick(2);
    let f = flagcore::get_flag(&h.zone, a, 0).expect("flag 0");
    assert_eq!(
        (f.state, f.x, f.y),
        (FlagState::OnMap, MOOR_TILE.0, MOOR_TILE.1),
        "held: not the game's to reset"
    );
    assert_eq!(h.status(p).running, 1);
}

#[test]
fn a_quest_flag_the_zone_takes_off_the_map_is_put_back() {
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "pier");
    let a = h.arena_of(p);
    h.start(a, p, "standard");
    let none = flagcore::FlagInfo {
        state: FlagState::None,
        carrier: None,
        ..flagcore::FlagInfo::default()
    };
    flagcore::set_flag(&mut h.zone, a, 0, none);
    h.tick(2);
    let f = flagcore::get_flag(&h.zone, a, 0).expect("flag 0");
    assert_eq!(
        (f.state, f.x, f.y),
        (FlagState::OnMap, MOOR_TILE.0, MOOR_TILE.1),
        "put back"
    );
    assert!(flagcore::is_held(&h.zone, a, 0));
}

#[test]
fn a_prize_action_gives_each_participant_the_prize() {
    let mut h = H::new();
    let p = h.join("gift-taker", false, "harbour");
    let q = h.join("onlooker", false, "harbour");
    let a = h.arena_of(p);
    h.got(p);
    h.got(q);
    h.start(a, p, "gift");
    let got = h.sent::<PrizeReceive>(p, s2c::kind::PRIZE_RECEIVE);
    assert_eq!(
        got.iter().map(|g| (g.count, g.prize)).collect::<Vec<_>>(),
        vec![(1, 24)],
        "one Thor"
    );
    let other = h.sent::<PrizeReceive>(q, s2c::kind::PRIZE_RECEIVE);
    assert!(other.is_empty(), "not a participant: {other:?}");
}

#[test]
fn a_warp_action_sends_each_participant_to_the_place_in_tiles() {
    let mut h = H::new();
    let p = h.join("hopper", false, "harbour");
    let q = h.join("onlooker", false, "harbour");
    let a = h.arena_of(p);
    h.got(p);
    h.got(q);
    h.start(a, p, "hop");
    let to = h.sent::<WarpTo>(p, s2c::kind::WARP_TO);
    assert_eq!(
        to.iter().map(|w| (w.x, w.y)).collect::<Vec<_>>(),
        vec![TOWER_TILE]
    );
    assert!(h.sent::<WarpTo>(q, s2c::kind::WARP_TO).is_empty());
}

#[test]
fn a_sound_action_reaches_its_participants_or_the_arena() {
    let mut h = H::new();
    let p = h.join("bell-ringer", false, "harbour");
    let q = h.join("onlooker", false, "harbour");
    let a = h.arena_of(p);
    h.got(p);
    h.got(q);
    h.start(a, p, "chime");
    assert_eq!(h.sounds(p), vec![7, 9]);
    assert_eq!(h.sounds(q), vec![9], "the arena's only");
}

#[test]
fn a_spawn_ball_with_a_game_ball_out_warns_once_and_takes_none() {
    let mut h = H::new();
    let p = h.join("crate-runner", false, "harbour");
    let q = h.join("crate-keeper", false, "harbour");
    let a = h.arena_of(p);
    // staff put balls out where the arena has none of its own (?ballcount 3)
    balls::set_ball_count(&mut h.zone, a, 3);
    h.tick(2);
    let before = h.balls(a);
    assert_eq!(before.len(), 3);
    let warnings = h.warned(|h| {
        h.start(a, p, "crate");
        h.start(a, q, "crate");
    });
    assert_eq!(h.status(p).running, 2);
    let kept_out: Vec<&String> = warnings
        .iter()
        .filter(|w| w.contains("another game"))
        .collect();
    assert_eq!(kept_out.len(), 1, "warned once: {warnings:?}");
    // the game's balls are left as they were, all three
    h.tick(2);
    assert_eq!(h.balls(a), before, "no ball taken or moved");
    // and none of them is the quest's ball
    h.pick_up(p, 0);
    assert_eq!(h.status(p).running, 2, "no goal met");
}

#[test]
fn a_ball_count_raised_while_a_quest_ball_is_out_is_left_to_the_zone() {
    let mut h = H::new();
    let p = h.join("crate-runner", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "crate");
    assert_eq!(h.balls(a), vec![AT_MOOR]);
    let warnings = h.warned(|h| {
        // ?ballcount 3 while the quest's ball is out
        balls::set_ball_count(&mut h.zone, a, 3);
        h.tick(2);
    });
    assert!(
        warnings.iter().any(|w| w.contains("let go")),
        "{warnings:?}"
    );
    // the staff's count stands, through later steps too
    h.tick(100);
    assert_eq!(h.balls(a).len(), 3, "{:?}", h.balls(a));
    // the quest let go of its ball: picking it up meets no goal
    h.pick_up(p, 0);
    assert_eq!(h.status(p).running, 1);
    // and the attempt's end takes no ball away
    h.talk(p, "Warden", "hi");
    h.talk(p, "Warden", "5");
    assert_eq!(h.status(p).running, 0, "failed");
    h.tick(2);
    assert_eq!(h.balls(a).len(), 3, "{:?}", h.balls(a));
}

#[test]
fn a_reload_giving_the_arena_balls_while_a_quest_ball_is_out_leaves_it_a_game_ball() {
    let mut h = H::new();
    let p = h.join("crate-runner", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "crate");
    assert_eq!(h.balls(a), vec![AT_MOOR]);
    // the arena's config now gives it a ball of its own, and is re-read
    let conf = h.dir.0.join("arenas/harbour/arena.conf");
    let mut text = std::fs::read_to_string(&conf).expect("the arena's config");
    text.push_str("\n[Soccer]\nBallCount = 1\n");
    std::fs::write(&conf, text).expect("written");
    let warnings = h.warned(|h| {
        oss_server::modules::arenaman::reload_config(&mut h.zone);
        h.tick(2);
    });
    assert!(
        warnings.iter().any(|w| w.contains("let go")),
        "{warnings:?}"
    );
    assert_eq!(h.balls(a).len(), 1);
    // a reset game respawns it as the game's ball, not at the mooring
    balls::end_game(&mut h.zone, a);
    h.tick(3500);
    let now = h.balls(a);
    assert_eq!(now.len(), 1, "{now:?}");
    assert_eq!(now[0].0, BallState::OnMap, "{now:?}");
    assert_ne!(now[0], AT_MOOR, "not pulled back: {now:?}");
    // the attempt's end leaves it
    h.talk(p, "Warden", "hi");
    h.talk(p, "Warden", "5");
    assert_eq!(h.status(p).running, 0, "failed");
    h.tick(2);
    assert_eq!(h.balls(a).len(), 1, "{:?}", h.balls(a));
}

// ---- clean-ups carried from review

impl H {
    /// Where NPC `n` of `p`'s arena is, in pixels.
    fn npc_at(&self, p: PlayerId, n: usize) -> (i16, i16) {
        let a = self.arena_of(p);
        npc::with(&self.zone, |w| {
            w.arenas.get(&a).and_then(|st| {
                st.world
                    .run(|eng| eng.summary())
                    .expect("the world is free")
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|x| x["npc"].as_u64() == Some(n as u64))
                    .and_then(|x| Some((x["x"].as_i64()?, x["y"].as_i64()?)))
            })
        })
        .flatten()
        .map(|(x, y)| {
            (
                i16::try_from(x).expect("on the map"),
                i16::try_from(y).expect("on the map"),
            )
        })
        .expect("the NPC")
    }
}

#[test]
fn a_moving_near_npc_is_not_sent_while_idle_and_a_starting_quest_has_where_it_is() {
    let mut h = H::new();
    let p = h.join("tow-hand", false, "canal");
    let a = h.arena_of(p);
    let barge = h.npcs(p, "barge")[0];
    let home = h.npc_at(p, barge);
    // the barge patrols its lane while nothing runs: none of its moves goes
    // to the engine
    let fed = h.status(p).fed;
    h.tick(100);
    assert_eq!(h.status(p).fed, fed, "not sent while idle");
    let now = h.npc_at(p, barge);
    assert!((now.0 - home.0).abs() > 150, "it moved: {home:?} {now:?}");
    // a quest started there and then centres on where it is now, not
    // where it was last sent (its spawn)
    h.at(p, home);
    h.got(p);
    h.start(a, p, "towline");
    assert_eq!(h.status(p).running, 1);
    assert!(h.chats(p).iter().all(|l| !l.contains("done")), "not near");
    let now = h.npc_at(p, barge);
    h.at(p, now);
    let said = h.chats(p);
    assert!(has(&said, "Towline: Reach the barge: done."), "{said:?}");
}

#[test]
fn a_near_npc_spawned_again_after_its_death_is_centred_on_where_it_is() {
    let mut h = H::new();
    let p = h.join("buoy-tender", false, "shoal");
    let a = h.arena_of(p);
    let buoy = h.npcs(p, "buoy")[0];
    h.sink(p, buoy, None);
    // a buoy again, elsewhere; the engine held the id dead after the death
    npc::with(&h.zone, |w| {
        let world = &mut w.arenas.get_mut(&a).expect("a world").world;
        world
            .run(|eng| eng.spawn("buoy", (8800, 8300), BTreeMap::new()))
            .flatten()
    })
    .expect("loaded")
    .expect("spawned");
    h.tick(5);
    h.at(p, (8300, 8300));
    h.got(p);
    h.start(a, p, "beacon");
    assert_eq!(h.status(p).running, 1);
    assert!(
        h.chats(p).iter().all(|l| !l.contains("done")),
        "not near the old place"
    );
    h.at(p, (8820, 8320));
    let said = h.chats(p);
    assert!(has(&said, "Beacon: Reach the buoy: done."), "{said:?}");
}

#[test]
fn a_death_counts_after_another_npc_of_the_id_brings_it_back_by_its_health() {
    let mut h = H::new();
    let p = h.join("hull-diver", false, "yard");
    let a = h.arena_of(p);
    let hulks = h.npcs(p, "hulk");
    assert_eq!(hulks.len(), 2);
    h.got(p);
    h.sink(p, hulks[0], None);
    let said = h.chats(p);
    assert_eq!(count(&said, "Salvage: complete."), 1, "{said:?}");
    // the other is hit: its health, above 0, brings the id back before its
    // own death
    npc::with(&h.zone, |w| {
        let world = &mut w.arenas.get_mut(&a).expect("a world").world;
        world.run(|eng| eng.hit(hulks[1], i64::from(p.0), None, "bullet", 1_000_000));
    })
    .expect("loaded");
    h.tick(5);
    h.got(p);
    h.sink(p, hulks[1], None);
    let said = h.chats(p);
    assert_eq!(
        count(&said, "Salvage: complete."),
        1,
        "counted once: {said:?}"
    );
}

#[test]
fn a_quest_text_to_one_attempt_is_not_held_back_by_another_attempts_rule() {
    let mut h = H::new();
    let p = h.join("gull-watcher", false, "shoal");
    let q = h.join("harbour-master", false, "shoal");
    let a = h.arena_of(p);
    h.start(a, p, "chatter");
    while h.t % 100 != 99 {
        h.tick(1);
    }
    h.got(p);
    h.got(q);
    // the chatter's rule uses up its participants' texts for this second
    for t in 0..10 {
        let x = h.zone.players.get_mut(p).expect("the player");
        (x.pos.x, x.pos.y) = if t % 2 == 0 {
            (8050, 8050)
        } else {
            (8200, 8200)
        };
        h.tick(1);
    }
    assert_eq!(h.chats(p).len(), quest::TEXTS_PER_SECOND as usize);
    // in the same second, another attempt's message still goes
    h.start(a, q, "hail");
    assert!(h.t % 100 < 50, "the same second");
    let said = h.chats(q);
    assert!(has(&said, "Hail."), "{said:?}");
}

#[test]
fn a_member_whose_pid_is_given_back_in_the_tick_is_never_unwatched_on_the_new_player() {
    let mut h = H::new();
    let p = h.join("deck-hand", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "untouched");
    assert_eq!(watchdamage::module_watch_count(&h.zone, p), 1, "watched");
    // the member leaves, and the pid is another player's in the same tick,
    // whom another module watches
    quest::leave(&mut h.zone, a, p);
    watchdamage::module_watch(&mut h.zone, p, false);
    h.zone.players.get_mut(p).expect("the player").name = "rope-maker".into();
    watchdamage::module_watch(&mut h.zone, p, true);
    quest::enter(&mut h.zone, a, p);
    h.tick(1);
    assert_eq!(
        watchdamage::module_watch_count(&h.zone, p),
        1,
        "the other module's watch is left"
    );
}

#[test]
fn quest_bricks_go_when_an_attempt_fails_or_its_engine_is_rebuilt_or_unloaded() {
    let mut h = H::new();
    let p = h.join("brick-layer", false, "quay");
    let a = h.arena_of(p);
    // failed
    h.start(a, p, "slipway");
    assert!(h.solid(p, 518, 518), "up");
    h.got(p);
    h.talk(p, "Warden", "hi");
    h.talk(p, "Warden", "5");
    assert_eq!(h.status(p).running, 0, "failed");
    let packets = h.brick_packets(p);
    assert_eq!(packets.last(), Some(&Vec::new()), "lifted: {packets:?}");
    assert!(!h.solid(p, 518, 518), "after a fail");
    // rebuilt
    h.start(a, p, "brickwall");
    assert!(h.solid(p, 518, 518), "up");
    quest::drop_arena(&mut h.zone, a);
    quest::build(&mut h.zone, a);
    h.tick(2);
    assert!(!h.solid(p, 518, 518), "after a rebuild");
    // unloaded
    h.start(a, p, "brickwall");
    assert!(h.solid(p, 518, 518), "up");
    quest::unregister(&mut h.zone);
    assert!(!h.solid(p, 518, 518), "after an unload");
}

#[test]
fn an_arena_keeps_at_most_max_quest_bricks() {
    let mut h = H::new();
    let names = ["mason-1", "mason-2", "mason-3", "mason-4", "mason-5"];
    let ps: Vec<PlayerId> = names.iter().map(|n| h.join(n, false, "quay")).collect();
    let a = h.arena_of(ps[0]);
    // four whole sets, two attempts each of two quests (the engine runs
    // at most two of one quest at once)
    assert_eq!(quest::MAX_QUEST_BRICKS, 4 * npc::encounter::MAX_BRICKS);
    for (&p, quest) in ps.iter().zip(["stairs", "stairs", "ramp", "ramp"]) {
        h.got(p);
        h.start(a, p, quest);
        assert_eq!(
            h.dropped_bricks(p).len(),
            npc::encounter::MAX_BRICKS,
            "a whole set"
        );
    }
    assert_eq!(h.status(ps[0]).running, 4);
    // the lane's two bricks more would pass the arena's cap: refused, whole
    let last = ps[4];
    h.got(last);
    let warnings = h.warned(|h| h.start(a, last, "brickwall"));
    assert!(
        warnings.iter().any(|w| w.contains("MAX_QUEST_BRICKS")),
        "{warnings:?}"
    );
    assert!(h.dropped_bricks(last).is_empty(), "none dropped");
    assert!(!h.solid(last, 518, 518), "no lane");
    assert_eq!(h.status(last).running, 5, "the attempt runs");
}

#[test]
fn quest_bricks_are_dropped_again_before_the_shortest_brick_time_is_up() {
    let mut h = H::new();
    let p = h.join("brick-layer", false, "slip");
    let a = h.arena_of(p);
    // BrickTime 0: a brick lasts the 10 ticks added for lag
    h.got(p);
    h.start(a, p, "brickwall");
    assert_eq!(h.dropped_bricks(p), LANE.to_vec(), "dropped");
    let mut again = Vec::new();
    for t in 1..=30 {
        h.tick(1);
        if !h.dropped_bricks(p).is_empty() {
            again.push(t);
        }
        assert!(h.solid(p, 518, 518), "up at tick {t}");
    }
    // every 7 ticks (three quarters of 10): before the last drop's go
    assert_eq!(again, vec![6, 13, 20, 27], "{again:?}");
}

#[test]
fn a_ball_count_raised_in_the_tick_the_last_quest_ball_goes_is_left_to_the_zone() {
    let mut h = H::new();
    let p = h.join("crate-runner", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "crate");
    assert_eq!(h.balls(a), vec![AT_MOOR]);
    h.talk(p, "Warden", "hi");
    // ?ballcount 3, and the attempt fails in the same tick
    balls::set_ball_count(&mut h.zone, a, 3);
    h.talk(p, "Warden", "5");
    assert_eq!(h.status(p).running, 0, "failed");
    h.tick(2);
    assert_eq!(h.balls(a).len(), 3, "{:?}", h.balls(a));
}

#[test]
fn a_near_quest_the_engine_starts_on_entering_has_where_a_moving_npc_is() {
    let mut h = H::new();
    let p = h.join("lock-keeper", false, "lock");
    let barge = h.npcs(p, "barge")[0];
    let home = h.npc_at(p, barge);
    // the engine starts this pack's quest by itself, so the barge's moves
    // go every step, also while nothing runs
    let fed = h.status(p).fed;
    h.tick(100);
    assert!(h.status(p).fed > fed, "sent while idle");
    let now = h.npc_at(p, barge);
    assert!((now.0 - home.0).abs() > 150, "it moved: {home:?} {now:?}");
    // into the gate, where the barge started: the engine starts the quest
    // in that step, and its near centres on where the barge is now
    h.got(p);
    h.at(p, home);
    let said = h.chats(p);
    assert!(has(&said, "Lock Gate: started."), "{said:?}");
    assert!(
        said.iter().all(|l| !l.contains("done")),
        "not near: {said:?}"
    );
    let now = h.npc_at(p, barge);
    h.at(p, now);
    let said = h.chats(p);
    assert!(has(&said, "Lock Gate: Reach the barge: done."), "{said:?}");
}

#[test]
fn an_attempt_failed_and_started_again_shares_its_players_text_budget() {
    let mut h = H::new();
    let p = h.join("storm-chaser", false, "shoal");
    let a = h.arena_of(p);
    while h.t % 100 != 99 {
        h.tick(1);
    }
    h.got(p);
    // five attempts in one second, each a message and a fail
    for _ in 0..5 {
        h.start(a, p, "squall");
        assert_eq!(h.status(p).running, 0, "failed at once");
    }
    assert!(h.t % 100 < 50, "the same second");
    let said = h.chats(p);
    assert_eq!(
        count(&said, "Squall."),
        quest::TEXTS_PER_SECOND as usize,
        "{said:?}"
    );
}

// ---- rewards (Q7)

/// The `mint` pack's id, which keys its standing.
const MINT: &str = "mint.npcs";

impl H {
    fn prog(&self) -> Arc<dyn Progression> {
        self.zone
            .iface::<dyn Progression>()
            .expect("the rpg module provides it")
    }

    fn xp(&self, p: PlayerId) -> u64 {
        self.prog().xp(&self.zone, p).expect("an arena with a pack")
    }

    fn money(&self, p: PlayerId) -> u32 {
        items::money(&self.zone, p).expect("a wallet")
    }

    /// `p`'s `key` in the ledger, over every hull.
    fn held(&self, p: PlayerId, key: &str) -> u16 {
        items::accounts(&self.zone)
            .and_then(|a| a.borrow().purse(p.0))
            .map_or(0, |purse| {
                purse.hulls.iter().filter_map(|h| h.get(key)).sum()
            })
    }

    fn standing_of(&self, p: PlayerId, faction: &str) -> i64 {
        let id = format!("{MINT}/{faction}");
        let all = self.prog().standing(&self.zone, p).unwrap_or_default();
        all.get(&id).copied().unwrap_or(0)
    }

    fn flags_of(&self, p: PlayerId) -> Vec<String> {
        self.prog().flags(&self.zone, p, MINT).into_iter().collect()
    }

    fn points(&self, p: PlayerId) -> i32 {
        self.zone
            .iface::<dyn Stats>()
            .expect("stats")
            .get(&self.zone, p, stat::FLAG_POINTS)
    }

    /// `p` in the `mint` arena, its quests' starts dealt to them.
    fn mint(&mut self, name: &str) -> (PlayerId, ArenaId) {
        let p = self.join(name, false, "mint");
        let a = self.arena_of(p);
        self.tick(2);
        self.got(p);
        (p, a)
    }
}

#[test]
fn quest_experience_goes_to_the_rpg_layer_and_lasts_across_a_restart() {
    let mut h = H::new();
    let (p, a) = h.mint("coin-pilot");
    assert_eq!(h.xp(p), 0);
    h.start(a, p, "wages");
    assert!(has(&h.chats(p), "Wages: complete."));
    assert_eq!(h.xp(p), 40);
    h.start(a, p, "wages");
    assert_eq!(h.xp(p), 80);
    let mut h = h.restart();
    let (p, _) = h.mint("coin-pilot");
    assert_eq!(h.xp(p), 80, "after a restart");
}

#[test]
fn quest_credits_go_into_the_wallet_and_last_across_a_restart() {
    let mut h = H::new();
    let (p, a) = h.mint("coin-pilot");
    let before = h.money(p);
    h.start(a, p, "purse");
    assert_eq!(h.money(p), before + 75);
    let mut h = h.restart();
    let (p, _) = h.mint("coin-pilot");
    assert_eq!(h.money(p), before + 75, "after a restart");
}

#[test]
fn quest_items_are_given_and_taken_in_the_ledger_and_last_across_a_restart() {
    let mut h = H::new();
    let (p, a) = h.mint("coin-pilot");
    assert_eq!(h.held(p, "old_coin"), 0);
    // the engine reads the ledger's items: no coins, no dues
    h.start(a, p, "dues");
    assert!(has(
        &h.chats(p),
        "Dues: not started: you don't meet its requirements."
    ));
    h.start(a, p, "coins");
    assert_eq!(h.held(p, "old_coin"), 3);
    let mut h = h.restart();
    let (p, a) = h.mint("coin-pilot");
    assert_eq!(h.held(p, "old_coin"), 3, "after a restart");
    h.start(a, p, "dues");
    assert!(has(&h.chats(p), "Dues: complete."));
    assert_eq!(h.held(p, "old_coin"), 1);
    // one coin left: the engine is given the ledger's count again
    h.start(a, p, "dues");
    assert!(has(
        &h.chats(p),
        "Dues: not started: you don't meet its requirements."
    ));
    assert_eq!(h.held(p, "old_coin"), 1);
}

#[test]
fn quest_standing_is_kept_within_its_bounds_and_lasts_across_a_restart() {
    let mut h = H::new();
    let (p, a) = h.mint("coin-pilot");
    h.start(a, p, "guild");
    assert_eq!(h.standing_of(p, "guild"), 400);
    h.start(a, p, "guild");
    assert_eq!(h.standing_of(p, "guild"), 800);
    h.start(a, p, "guild");
    assert_eq!(h.standing_of(p, "guild"), 1000);
    let mut h = h.restart();
    let (p, _) = h.mint("coin-pilot");
    assert_eq!(h.standing_of(p, "guild"), 1000, "after a restart");
}

#[test]
fn a_quest_flag_lasts_across_a_restart_and_meets_another_quests_requirement() {
    let mut h = H::new();
    let (p, a) = h.mint("coin-pilot");
    h.start(a, p, "gate");
    assert!(has(
        &h.chats(p),
        "Gate: not started: you don't meet its requirements."
    ));
    h.start(a, p, "pass");
    assert_eq!(h.flags_of(p), vec!["pass".to_owned()]);
    let mut h = h.restart();
    let (p, a) = h.mint("coin-pilot");
    assert_eq!(h.flags_of(p), vec!["pass".to_owned()], "after a restart");
    // the engine has it from the zone's records
    h.start(a, p, "gate");
    assert!(has(&h.chats(p), "Gate: complete."));
}

#[test]
fn quest_loot_is_rolled_for_each_participant_and_paid_once() {
    let mut h = H::new();
    let (p, a) = h.mint("coin-pilot");
    let (q, _) = h.mint("brass-pilot");
    let (money, points) = (h.money(p), h.points(p));
    h.start(a, p, "strongbox");
    // the sure drops, each paid once; the coin never won isn't
    assert_eq!(h.points(p), points + 30);
    assert_eq!(h.money(p), money + 20);
    assert_eq!(h.held(p, "old_coin"), 1);
    // another player's start is theirs
    assert_eq!(h.held(q, "old_coin"), 0);
    h.start(a, q, "strongbox");
    assert_eq!(h.held(q, "old_coin"), 1);
    assert_eq!(h.held(p, "old_coin"), 1);
    // scores are stored as a player leaves the arena
    h.go(p, "harbour");
    let mut h = h.restart();
    let (p, _) = h.mint("coin-pilot");
    assert_eq!(h.money(p), money + 20, "after a restart");
    assert_eq!(h.held(p, "old_coin"), 1, "after a restart");
    assert_eq!(h.points(p), points + 30, "after a restart");
}

#[test]
fn a_participant_who_becomes_a_bot_earns_nothing() {
    let mut h = H::new();
    let (p, a) = h.mint("coin-pilot");
    let money = h.money(p);
    h.start(a, p, "shift");
    h.zone
        .players
        .get_mut(p)
        .expect("there")
        .ext
        .insert(BotMark);
    h.tick(5 * 100 + 10);
    assert!(has(&h.chats(p), "Shift: complete."));
    // the layer keeps nothing for a bot
    assert_eq!(h.prog().xp(&h.zone, p).unwrap_or(0), 0);
    assert_eq!(h.money(p), money);
}

#[test]
fn dialogue_conditions_and_quest_cmd_see_quest_rewards() {
    let mut h = H::new();
    let (p, a) = h.mint("coin-pilot");
    h.talk(p, "Minter", "hi");
    let said = h.privates(p);
    h.talk(p, "Minter", "bye");
    for locked in [
        "1. Guild hall. (no standing)",
        "2. Through the gate. (no pass)",
        "3. Count the coins. (no coins)",
    ] {
        assert!(has(&said, locked), "{locked}: {said:?}");
    }
    for quest in ["guild", "pass", "coins"] {
        h.start(a, p, quest);
    }
    h.talk(p, "Minter", "hi");
    let said = h.privates(p);
    h.talk(p, "Minter", "bye");
    for open in [
        "1. Guild hall.",
        "2. Through the gate.",
        "3. Count the coins.",
    ] {
        assert!(has(&said, open), "{open}: {said:?}");
    }
    // a running attempt is listed, its rewards still to come
    h.start(a, p, "shift");
    let listed = h.quest_cmd(p);
    assert!(listed.iter().any(|l| l.contains("Shift")), "{listed:?}");
}

#[test]
fn the_engine_is_given_what_the_ledger_kept_of_a_reward() {
    let mut h = H::new();
    let (p, a) = h.mint("coin-pilot");
    // twelve coins given, nine kept: a hull holds at most nine
    for _ in 0..4 {
        h.start(a, p, "coins");
    }
    assert_eq!(h.held(p, "old_coin"), 9);
    h.start(a, p, "vault");
    assert!(has(
        &h.chats(p),
        "Vault: not started: you don't meet its requirements."
    ));
}

#[test]
fn without_the_rpg_layer_a_quest_flag_is_kept_by_the_engine() {
    let mut h = H::without_rpg();
    let (p, a) = h.mint("coin-pilot");
    h.start(a, p, "pass");
    assert!(has(&h.chats(p), "Pass: complete."));
    // past the next ledger update
    h.tick(150);
    h.start(a, p, "gate");
    assert!(has(&h.chats(p), "Gate: complete."));
}

#[test]
fn the_engine_is_given_the_wallet_after_a_quest_pays_into_it() {
    let mut h = H::new();
    let (p, a) = h.mint("coin-pilot");
    let money = h.money(p);
    let sent = |h: &H| quest::sent_ledger(&h.zone, a, p).expect("a member")["credits"].clone();
    assert_eq!(sent(&h), money);
    h.start(a, p, "purse");
    h.tick(2);
    assert_eq!(sent(&h), money + 75);
}

#[test]
fn a_participant_who_becomes_a_fake_player_earns_nothing() {
    let mut h = H::new();
    let (p, a) = h.mint("coin-pilot");
    let money = h.money(p);
    h.start(a, p, "shift");
    h.zone.players.get_mut(p).expect("there").kind = ClientKind::Fake;
    h.tick(5 * 100 + 10);
    assert_eq!(h.prog().xp(&h.zone, p).unwrap_or(0), 0);
    assert_eq!(h.money(p), money);
}

/// Starts `quest` for `p` in `arena` without a tick: its step, and so its
/// rewards, come in the next tick, with whatever else that tick has.
fn start_quietly(h: &mut H, arena: ArenaId, p: PlayerId, quest: &str) {
    let pid = i64::from(p.0);
    let quest = quest.to_owned();
    quest::fire(&mut h.zone, arena, Trigger::StartQuest { pid, quest });
}

#[test]
fn a_reward_earned_in_the_tick_its_member_disconnects_is_kept_for_their_name() {
    let mut h = H::new();
    let (p, a) = h.mint("parting-pilot");
    assert_eq!(h.xp(p), 0);
    let before = h.money(p);
    // the quests complete in the step of the tick they leave in
    start_quietly(&mut h, a, p, "wages");
    start_quietly(&mut h, a, p, "pass");
    start_quietly(&mut h, a, p, "purse");
    oss_server::modules::core::kick(&mut h.zone, p);
    h.tick(5);
    assert!(
        h.zone
            .players
            .get(p)
            .is_none_or(|x| x.name != "parting-pilot")
    );
    // stored under their name: there when they log in again
    let (p, _) = h.mint("parting-pilot");
    assert_eq!(h.xp(p), 40, "the experience");
    assert_eq!(h.flags_of(p), vec!["pass".to_owned()], "the flag");
    assert_eq!(h.money(p), before + 75, "the credits, in the wallet");
}

#[test]
fn a_reward_earned_in_the_tick_its_member_moves_on_goes_to_the_earning_pack() {
    let mut h = H::new();
    let (p, a) = h.mint("passing-pilot");
    start_quietly(&mut h, a, p, "wages");
    start_quietly(&mut h, a, p, "pass");
    // to an arena running another pack, in the same tick
    let mut buf = Vec::new();
    GoArena {
        ship: 0,
        x_res: 1024,
        y_res: 768,
        arena_type: -3,
        arena: FixedStr::new(b"harbour"),
        ..Default::default()
    }
    .encode(&mut buf);
    h.send(p, &buf);
    h.tick(20);
    let harbour = h.arena_of(p);
    assert_eq!(h.name_of(harbour), "harbour");
    // the experience is the zone's, one total wherever they are
    assert_eq!(h.xp(p), 40, "the zone's experience");
    // nothing went to the harbour pack's record
    let prog = h.prog();
    assert!(
        prog.flags(&h.zone, p, "harbour.npcs").is_empty(),
        "the harbour pack's flags"
    );
    // the mint pack's record has them
    assert_eq!(
        h.flags_of(p),
        vec!["pass".to_owned()],
        "the mint pack's flag"
    );
    h.go(p, "mint");
    h.tick(2);
    assert_eq!(h.xp(p), 40, "the same total in the mint");
}

#[test]
fn a_reward_is_not_given_to_another_player_holding_the_members_pid() {
    let mut h = H::new();
    let (p, a) = h.mint("coin-pilot");
    let money = h.money(p);
    h.start(a, p, "shift");
    // the pid is another player's now, as one given back within the tick
    h.zone.players.get_mut(p).expect("there").name = "brass-pilot".into();
    h.tick(5 * 100 + 10);
    assert_eq!(h.prog().xp(&h.zone, p).unwrap_or(0), 0);
    assert_eq!(h.money(p), money);
}

#[test]
fn without_the_rpg_layer_quest_experience_is_not_sent_back_over_the_engines() {
    let mut h = H::without_rpg();
    let (p, a) = h.mint("coin-pilot");
    let before = h.status(p).ledger_sends;
    h.start(a, p, "wages");
    assert!(has(&h.chats(p), "Wages: complete."));
    // past the next ledger update: nothing the zone keeps changed
    h.tick(150);
    assert_eq!(h.status(p).ledger_sends, before);
}

impl H {
    /// `p`'s best times on each board, as the zone stores them (one a
    /// board, whatever pack's quest kept it).
    fn records(&self, p: PlayerId) -> serde_json::Value {
        let name = self.zone.players.get(p).expect("there").name.clone();
        let key = npc::store::player_key(&name);
        let times = persist::with_db(&self.zone, |db| {
            npc::store::quest_init(db)?;
            npc::store::load_records(db, &key)
        })
        .expect("persist")
        .expect("read");
        serde_json::json!(times)
    }
}

#[test]
fn a_record_is_kept_only_when_it_beats_the_stored_one_and_lasts_across_a_restart() {
    let mut h = H::new();
    let (p, a) = h.mint("coin-pilot");
    h.start(a, p, "sprint");
    h.tick(400);
    assert!(has(&h.chats(p), "Sprint: complete."));
    let first = h.records(p)["sprint"].as_i64().expect("kept");
    assert!((3000..3100).contains(&first), "{first}");
    // a faster time beats it
    h.start(a, p, "dash");
    h.tick(200);
    let best = h.records(p)["sprint"].as_i64().expect("kept");
    assert!(best < first && (1000..1100).contains(&best), "{best}");
    // a slower one doesn't
    h.start(a, p, "sprint");
    h.tick(400);
    assert_eq!(h.records(p)["sprint"].as_i64(), Some(best));
    let mut h = h.restart();
    let (p, a) = h.mint("coin-pilot");
    assert_eq!(
        h.records(p)["sprint"].as_i64(),
        Some(best),
        "after a restart"
    );
    // a slower time after the restart keeps the stored best
    h.start(a, p, "sprint");
    h.tick(400);
    assert_eq!(h.records(p)["sprint"].as_i64(), Some(best));
}

#[test]
fn a_quests_title_look_and_banner_are_granted_by_name_and_last_across_a_restart() {
    let mut h = H::new();
    packrewards::register_pack_rewards(&mut h.zone, MINT, MINT_REWARDS).expect("registered");
    let (p, a) = h.mint("coin-pilot");
    let ids: Vec<(&str, u32)> = [
        ("title", "champion"),
        ("skin", "gilded"),
        ("banner", "laurel"),
    ]
    .into_iter()
    .map(|(kind, local)| {
        let id = packrewards::id(&h.zone, MINT, kind, local).expect("registered");
        (kind, u32::from(id))
    })
    .collect();
    for &(kind, _) in &ids {
        assert!(grants::held(&h.zone, p, kind).is_empty(), "{kind}");
    }
    h.start(a, p, "crown");
    assert!(has(&h.chats(p), "Crown: complete."));
    for &(kind, id) in &ids {
        assert_eq!(grants::held(&h.zone, p, kind), vec![id], "{kind}");
    }
    // again: nothing more
    h.start(a, p, "crown");
    for &(kind, id) in &ids {
        assert_eq!(grants::held(&h.zone, p, kind), vec![id], "{kind}");
    }
    let mut h = h.restart();
    packrewards::register_pack_rewards(&mut h.zone, MINT, MINT_REWARDS).expect("registered");
    let (p, a) = h.mint("coin-pilot");
    for &(kind, id) in &ids {
        assert_eq!(
            grants::held(&h.zone, p, kind),
            vec![id],
            "{kind} after a restart"
        );
    }
    // the engine is given the title the zone holds
    h.start(a, p, "herald");
    assert!(has(&h.chats(p), "Herald: complete."));
}

#[test]
fn a_quest_grant_no_pack_registered_is_not_given_and_a_bot_gets_none() {
    let mut h = H::new();
    let (p, a) = h.mint("coin-pilot");
    h.start(a, p, "crown");
    assert!(has(&h.chats(p), "Crown: complete."));
    for kind in ["title", "skin", "banner"] {
        assert!(grants::held(&h.zone, p, kind).is_empty(), "{kind}");
    }
    // the engine counted the title, but the zone gave none: it is told so
    h.start(a, p, "herald");
    assert!(has(
        &h.chats(p),
        "Herald: not started: you don't meet its requirements."
    ));
    packrewards::register_pack_rewards(&mut h.zone, MINT, MINT_REWARDS).expect("registered");
    let q = h.join("brass-pilot", false, "mint");
    h.tick(2);
    h.zone
        .players
        .get_mut(q)
        .expect("there")
        .ext
        .insert(BotMark);
    h.start(a, q, "crown");
    for kind in ["title", "skin", "banner"] {
        assert!(grants::held(&h.zone, q, kind).is_empty(), "{kind}");
    }
}

#[test]
fn an_npc_that_kills_a_quest_flags_carrier_does_not_carry_it_off() {
    let mut h = H::new();
    let p = h.join("flag-bearer", false, "harbour");
    let r = h.join("flag-thief", false, "harbour");
    let q = h.join("flag-wrecker", false, "harbour");
    let a = h.arena_of(p);
    h.start(a, p, "standard");
    assert!(
        flagcore::is_held(&h.zone, a, 0),
        "held with no flag game too"
    );
    // someone outside the attempt has it: the attempt runs on
    flagcore::set_flag(&mut h.zone, a, 0, flagcore::FlagInfo::carried(r));
    h.tick(2);
    assert_eq!(h.status(p).running, 1);
    // the killer is an NPC's body
    h.zone.players.get_mut(q).expect("there").kind = ClientKind::Fake;
    h.zone.fire(&KillAnnounced {
        arena: a,
        killer: q,
        killed: r,
        points: 0,
        flags: 0,
        green: 0,
    });
    h.tick(2);
    let f = flagcore::get_flag(&h.zone, a, 0).expect("flag 0");
    assert_ne!(f.carrier, Some(q), "not the NPC's");
    assert_eq!(f.state, FlagState::OnMap, "dropped on the map");
    assert_eq!(h.status(p).running, 1);
}

/// The banner pack of the banner tests: one banner, `laurel`, two frames.
const BANNER_PACK: &str = "regalia.banners";
const BANNER_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 24, 0, 0, 0, 8, 8, 3, 0,
    0, 0, 212, 127, 207, 81, 0, 0, 0, 9, 80, 76, 84, 69, 0, 0, 0, 0, 0, 0, 0, 0, 0, 131, 99, 233,
    192, 0, 0, 0, 18, 73, 68, 65, 84, 120, 156, 99, 96, 68, 2, 76, 72, 128, 97, 104, 73, 0, 0, 111,
    8, 1, 33, 95, 237, 235, 225, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

impl H {
    /// A zone with the `regalia.banners` banner pack installed and the
    /// `mint` pack's rewards registered, with `last` of `banners` and
    /// `titles` (both register the `banner` grant kind) loaded last.
    fn with_banners(last: &'static str) -> Self {
        let dir = zone("");
        let conf = dir.0.join("conf/global.conf");
        let global = std::fs::read_to_string(&conf).expect("global.conf");
        let from = format!("Optional = {HUD_PACK} 1.0.0\n");
        assert!(global.contains(&from));
        let global = global.replace(
            &from,
            &format!(
                "Optional = {HUD_PACK} 1.0.0, {BANNER_PACK} 1.0.0\n[Banners]\nPacks = {BANNER_PACK}\n"
            ),
        );
        std::fs::write(&conf, global).expect("global.conf");
        let zip = pack_archive::build_archive(
            BANNER_PACK,
            "1.0.0",
            "cosmetic = true\n[[banner]]\nid = 1\nkey = \"laurel\"\nname = \"Laurel\"\n\
             frames = \"assets/laurel.png\"\nhold = 12\n",
            &[("assets/laurel.png", BANNER_PNG)],
        );
        std::fs::write(dir.0.join(format!("packs/{BANNER_PACK}-1.0.0.zip")), zip).expect("zip");
        let mut m = modules();
        assert!(m.contains(&"banners") && m.contains(&"titles"));
        // grants before both, as a zone loads it: a kind needs it
        m.retain(|&x| x != "grants" && x != last);
        let at = m.iter().position(|&x| x == "persist").expect("persist");
        m.insert(at + 1, "grants");
        m.push(last);
        let mut h = Self::open_with(dir, WALL, m);
        packrewards::register_pack_rewards(&mut h.zone, MINT, MINT_REWARDS).expect("registered");
        h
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

/// A rewards.toml banner and a banner pack's, granted and given the engine,
/// whichever of `banners` and `titles` loaded `last`.
fn both_kinds_of_banner(last: &'static str) {
    let mut h = H::with_banners(last);
    let (p, a) = h.mint("coin-pilot");
    let reward = u32::from(packrewards::id(&h.zone, MINT, "banner", "laurel").expect("reward"));
    let packed = grants::find(&h.zone, "banner", "regalia.banners/laurel").expect("banner pack");
    assert_ne!(reward, packed);
    assert_eq!(
        grants::find(&h.zone, "banner", "Laurel"),
        Some(packed),
        "{last}"
    );
    // the reward's banner is kept, not worn: the player's choice of banner
    // (none made yet) is left alone
    assert_eq!(h.worn(p), None, "{last}");
    h.start(a, p, "crown");
    assert!(has(&h.chats(p), "Crown: complete."), "{last}");
    assert_eq!(grants::held(&h.zone, p, "banner"), vec![reward], "{last}");
    assert_eq!(h.worn(p), None, "{last}: the choice changed");
    // the banner pack's is worn, being the first
    h.start(a, p, "regalia");
    assert!(has(&h.chats(p), "Regalia: complete."), "{last}");
    let mut held = grants::held(&h.zone, p, "banner");
    held.sort_unstable();
    let mut want = vec![reward, packed];
    want.sort_unstable();
    assert_eq!(held, want, "{last}");
    assert_eq!(h.worn(p), Some(i64::from(packed)), "{last}");
    // the engine is given both, as it names them
    h.tick(150);
    let sent = npc::quest::sent_ledger(&h.zone, a, p).expect("in the engine");
    let mut banners: Vec<&str> = sent["banners"]
        .as_array()
        .expect("banners")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    banners.sort_unstable();
    assert_eq!(banners, ["laurel", "regalia.banners/laurel"], "{last}");
}

#[test]
fn both_kinds_of_banner_are_granted_with_titles_loaded_last() {
    both_kinds_of_banner("titles");
}

#[test]
fn both_kinds_of_banner_are_granted_with_banners_loaded_last() {
    both_kinds_of_banner("banners");
}

/// Far from where players come in, and from the till.
const FAR: (i16, i16) = (12000, 12000);

impl H {
    fn freq(&self, p: PlayerId) -> u16 {
        self.zone.players.get(p).expect("there").freq
    }
}

#[test]
fn a_solo_quest_credits_its_starter_alone() {
    let mut h = H::new();
    let (p, a) = h.mint("errand-runner");
    let (q, _) = h.mint("errand-watcher");
    h.start(a, p, "errand");
    h.tick(150);
    assert!(has(&h.chats(p), "Errand: complete."));
    assert!(!has(&h.chats(q), "Errand: complete."));
    assert_eq!((h.xp(p), h.xp(q)), (10, 0));
}

#[test]
fn a_party_quest_credits_up_to_party_max_teammates_near_the_starter() {
    let mut h = H::new();
    let ps: Vec<(PlayerId, ArenaId)> = (0..8).map(|i| h.mint(&format!("crewman-{i}"))).collect();
    let (p, a) = ps[0];
    let (mates, others): (Vec<PlayerId>, Vec<PlayerId>) = ps[1..]
        .iter()
        .map(|&(x, _)| x)
        .partition(|&x| h.freq(x) == h.freq(p));
    assert!(
        mates.len() >= 3 && !others.is_empty(),
        "teams {mates:?} {others:?}"
    );
    // two teammates near, one far; another team near
    let (near, far) = (&mates[..2], mates[2]);
    for &x in mates[3..].iter().chain(&[far]) {
        h.at(x, FAR);
    }
    h.start(a, p, "crew");
    h.tick(150);
    assert!(has(&h.chats(p), "Crew: complete."));
    let credited: Vec<PlayerId> = near
        .iter()
        .copied()
        .filter(|&x| has(&h.chats(x), "Crew: complete."))
        .collect();
    assert_eq!(credited.len(), 1, "party_max 2: the starter and one");
    assert_eq!(h.xp(credited[0]), 10);
    assert_eq!(h.xp(p), 10);
    for &x in near.iter().filter(|&&x| x != credited[0]) {
        assert_eq!(h.xp(x), 0, "past party_max");
    }
    assert_eq!(h.xp(far), 0, "out of join_range");
    for &x in &others {
        assert!(!has(&h.chats(x), "Crew: complete."), "another team");
        assert_eq!(h.xp(x), 0);
    }
}

#[test]
fn a_nearby_event_credits_those_at_its_area_and_those_who_come_while_it_runs() {
    let mut h = H::new();
    let (q, _) = h.mint("muster-first");
    let (p, _) = h.mint("muster-late");
    let (r, _) = h.mint("muster-away");
    h.at(q, (9100, 9100));
    // the event starts ten minutes after the engine was built
    h.tick(60_000);
    assert!(has(&h.chats(q), "Till Muster: started."));
    assert!(
        !has(&h.chats(p), "Till Muster: started."),
        "not near at the start"
    );
    // p comes while it runs; r never does
    h.at(p, (9050, 9150));
    h.tick(400);
    assert!(has(&h.chats(q), "Till Muster: complete."));
    assert!(
        has(&h.chats(p), "Till Muster: complete."),
        "joined while it ran"
    );
    assert!(!has(&h.chats(r), "Till Muster: complete."));
    assert_eq!((h.xp(q), h.xp(p), h.xp(r)), (10, 10, 0));
}

#[test]
fn an_arena_quest_credits_everyone_in_the_arena_but_its_bots() {
    let mut h = H::new();
    let (p, a) = h.mint("levy-caller");
    let (q, _) = h.mint("levy-far");
    h.at(q, FAR);
    let b = h.login("levy-bot", false);
    h.zone
        .players
        .get_mut(b)
        .expect("there")
        .ext
        .insert(BotMark);
    h.go(b, "mint");
    h.got(b);
    h.start(a, p, "levy");
    h.tick(150);
    assert!(has(&h.chats(p), "Levy: complete."));
    assert!(has(&h.chats(q), "Levy: complete."), "far, but in the arena");
    assert!(!has(&h.chats(b), "Levy: complete."), "a bot takes no part");
    assert_eq!((h.xp(p), h.xp(q)), (10, 10));
    assert_eq!(h.prog().xp(&h.zone, b), None, "a bot keeps no progress");
}

#[test]
fn a_start_past_the_instance_limit_waits_and_begins_when_an_attempt_ends() {
    let mut h = H::new();
    let (p, a) = h.mint("tally-one");
    let (q, _) = h.mint("tally-two");
    let (r, _) = h.mint("tally-three");
    h.start(a, p, "tally");
    h.start(a, q, "tally");
    assert_eq!(h.status(p).running, 2);
    h.start(a, r, "tally");
    let said = h.chats(r);
    assert!(
        !said.iter().any(|l| l.starts_with("Tally:")),
        "queued, quietly: {said:?}"
    );
    assert_eq!(h.status(p).running, 2);
    // the first two end after two seconds: r's begins then
    h.tick(250);
    assert!(has(&h.chats(p), "Tally: complete."));
    let said = h.chats(r);
    assert!(has(&said, "Tally: started."), "{said:?}");
    assert!(!has(&said, "Tally: complete."));
    h.tick(250);
    assert!(has(&h.chats(r), "Tally: complete."));
}

#[test]
fn with_quest_queue_0_a_start_past_the_instance_limit_is_refused() {
    let mut h = H::new();
    let p = h.join("counter-one", false, "counter");
    let q = h.join("counter-two", false, "counter");
    let r = h.join("counter-three", false, "counter");
    let a = h.arena_of(p);
    h.start(a, p, "tally");
    h.start(a, q, "tally");
    h.start(a, r, "tally");
    assert!(has(
        &h.chats(r),
        "Tally: not started: too many are running."
    ));
    h.tick(500);
    assert!(!has(&h.chats(r), "Tally: started."), "nothing waited");
}

#[test]
fn entry_flag_sends_back_a_player_without_it_and_admits_one_with_it() {
    let mut h = H::new();
    let (p, a) = h.mint("vault-hopeful");
    let back = h.go_refused(p, "strongroom");
    assert_eq!(back, a, "sent back to the mint");
    assert!(has(&h.chats(p), "You can't enter strongroom yet."));
    // being sent out of the strongroom doesn't make it where they came from
    let again = h.go_refused(p, "strongroom");
    assert_eq!(again, a, "sent back to the mint again");
    assert!(has(&h.chats(p), "You can't enter strongroom yet."));
    // the pass flag, from a quest of the strongroom's pack
    h.start(a, p, "pass");
    assert!(h.flags_of(p).contains(&"pass".to_owned()));
    let inside = h.go_refused(p, "strongroom");
    let name = h.zone.arenas.get(inside).expect("arena").name.clone();
    assert_eq!(name, "strongroom");
    assert!(!has(&h.chats(p), "You can't enter strongroom yet."));
    // after leaving, the mint again is where they came from
    h.go(p, "mint");
    assert_eq!(h.arena_of(p), a);
}

#[test]
fn entry_flag_sends_a_player_entering_their_first_arena_to_a_public_one() {
    let mut h = H::new();
    let p = h.login("vault-newcomer", false);
    let first = h.go_refused(p, "strongroom");
    let name = h.zone.arenas.get(first).expect("arena").name.clone();
    assert_eq!(name, "0");
    assert!(has(&h.chats(p), "You can't enter strongroom yet."));
    // the public arena is where they came from now: the strongroom sends
    // them back there
    let again = h.go_refused(p, "strongroom");
    assert_eq!(again, first);
}

impl H {
    fn arena_named(&self, name: &str) -> ArenaId {
        self.zone.arenas.find(name).expect("the arena")
    }

    fn name_of(&self, a: ArenaId) -> String {
        self.zone.arenas.get(a).expect("the arena").name.clone()
    }

    fn set_freq(&mut self, p: PlayerId, freq: i16) {
        let mut buf = Vec::new();
        c2s::SetFreq { freq }.encode(&mut buf);
        self.send(p, &buf);
        self.tick(5);
    }

    fn re_read_conf(&mut self, arena: &str, extra: &str) {
        let conf = self.dir.0.join(format!("arenas/{arena}/arena.conf"));
        let mut text = std::fs::read_to_string(&conf).expect("the arena's config");
        text.push_str(extra);
        std::fs::write(&conf, text).expect("written");
        oss_server::modules::arenaman::reload_config(&mut self.zone);
        self.tick(2);
    }
}

/// The zone of [`zone`], with `files` added (path, text).
fn zone_with(files: &[(&str, String)]) -> H {
    let dir = zone("");
    for (path, text) in files {
        let at = dir.0.join(path);
        std::fs::create_dir_all(at.parent().expect("a folder")).expect("made");
        std::fs::write(at, text).expect("written");
    }
    H::open(dir)
}

/// The mint's arena config, as `zone` writes it.
fn mint_conf() -> String {
    "[General]\nMap = quest.lvl\n[Modules]\nAttachModules = items\n\
     [Npc]\nPacks = packs/mint.npcs\nSpawn1 = minter 8100 8100\n"
        .to_owned()
}

#[test]
fn queued_starts_begin_first_in_first_out() {
    let mut h = H::new();
    let (p, a) = h.mint("fifo-one");
    let (q, _) = h.mint("fifo-two");
    let (r, _) = h.mint("fifo-three");
    let (s, _) = h.mint("fifo-four");
    h.start(a, p, "tally");
    h.tick(100);
    h.start(a, q, "tally");
    // r then s wait
    h.start(a, r, "tally");
    h.start(a, s, "tally");
    assert_eq!(h.status(p).running, 2);
    // p's ends first: r's begins, s still waits
    h.tick(110);
    assert!(has(&h.chats(p), "Tally: complete."));
    assert!(has(&h.chats(r), "Tally: started."), "first in");
    assert!(!has(&h.chats(s), "Tally: started."), "still waiting");
    // then q's: s's begins
    h.tick(100);
    assert!(has(&h.chats(q), "Tally: complete."));
    assert!(has(&h.chats(s), "Tally: started."));
}

#[test]
fn a_queued_start_is_dropped_when_its_player_leaves_or_disconnects() {
    let mut h = H::new();
    let (p, a) = h.mint("drop-one");
    let (q, _) = h.mint("drop-two");
    let (r, _) = h.mint("drop-leaver");
    let (d, _) = h.mint("drop-gone");
    let (s, _) = h.mint("drop-waiter");
    h.start(a, p, "tally");
    h.start(a, q, "tally");
    h.start(a, r, "tally");
    h.start(a, d, "tally");
    h.start(a, s, "tally");
    // r goes to another arena and d disconnects while queued
    h.go(r, "counter");
    oss_server::modules::core::kick(&mut h.zone, d);
    h.tick(5);
    h.chats(r);
    // both of the first end: of the queue only s is left to begin
    h.tick(250);
    assert!(has(&h.chats(s), "Tally: started."), "the next in line");
    assert!(
        !h.chats(r).iter().any(|l| l.starts_with("Tally:")),
        "dropped"
    );
    assert_eq!(h.status(p).running, 1, "s's alone");
}

#[test]
fn quest_queue_is_kept_within_0_to_64_and_warned_of() {
    let mut h = H::new();
    let w = h.warned(|h| {
        h.join("bounds-low", false, "booth");
    });
    assert!(
        w.iter()
            .any(|l| l.contains("Npc:QuestQueue = -3 is outside 0-64; 0 used")),
        "{w:?}"
    );
    let w = h.warned(|h| {
        h.join("bounds-high", false, "hall");
    });
    assert!(
        w.iter()
            .any(|l| l.contains("Npc:QuestQueue = 100 is outside 0-64; 64 used")),
        "{w:?}"
    );
    // below the range: none queue
    let p = h.join("booth-one", false, "booth");
    let q = h.join("booth-two", false, "booth");
    let r = h.join("booth-three", false, "booth");
    let a = h.arena_of(p);
    h.start(a, p, "tally");
    h.start(a, q, "tally");
    h.start(a, r, "tally");
    assert!(has(
        &h.chats(r),
        "Tally: not started: too many are running."
    ));
    // above it: 64 do, the 65th is refused
    let ps: Vec<PlayerId> = (0..67)
        .map(|i| h.join(&format!("hall-{i}"), false, "hall"))
        .collect();
    let a = h.arena_of(ps[0]);
    for &x in &ps {
        h.start(a, x, "tally");
    }
    let refused = |h: &mut H, x| has(&h.chats(x), "Tally: not started: too many are running.");
    assert!(
        ps[..66].iter().all(|&x| !refused(&mut h, x)),
        "two running, 64 queued"
    );
    assert!(refused(&mut h, ps[66]), "past 64");
}

#[test]
fn a_quest_queue_changed_in_the_config_applies_without_a_rebuild() {
    let mut h = H::new();
    let (p, a) = h.mint("conf-one");
    let (q, _) = h.mint("conf-two");
    let (r, _) = h.mint("conf-three");
    h.start(a, p, "tally");
    let w = h.warned(|h| h.re_read_conf("mint", "[Npc]\nQuestQueue = 0\n"));
    assert!(
        !w.iter().any(|l| l.contains("rebuilt")),
        "no rebuild: {w:?}"
    );
    assert_eq!(h.status(p).running, 1, "the attempt runs on");
    h.start(a, q, "tally");
    h.start(a, r, "tally");
    assert!(has(
        &h.chats(r),
        "Tally: not started: too many are running."
    ));
    // and back up
    h.re_read_conf("mint", "[Npc]\nQuestQueue = 4\n");
    h.chats(r);
    h.start(a, r, "tally");
    assert!(
        !has(&h.chats(r), "Tally: not started: too many are running."),
        "queued"
    );
    // lowered again: the start already queued is refused at the next step
    h.re_read_conf("mint", "[Npc]\nQuestQueue = 0\n");
    h.tick(2);
    assert!(has(
        &h.chats(r),
        "Tally: not started: too many are running."
    ));
}

#[test]
fn a_party_is_matched_on_the_team_a_player_has_when_it_starts() {
    // npc 0.17.0: a team change after entering is fed to the engine
    // (oss-core#166), so the teammate who left is not picked
    let mut h = H::new();
    let ps: Vec<(PlayerId, ArenaId)> = (0..6).map(|i| h.mint(&format!("turncoat-{i}"))).collect();
    let (p, a) = ps[0];
    let pf = h.freq(p);
    let mate = ps[1..]
        .iter()
        .map(|&(x, _)| x)
        .find(|&x| h.freq(x) == pf)
        .expect("a teammate");
    for &(x, _) in &ps[1..] {
        if x != mate {
            h.at(x, FAR);
        }
    }
    let other = if pf == 0 { 1 } else { 0 };
    h.set_freq(mate, other);
    assert_eq!(h.freq(mate), other as u16, "changed team");
    h.start(a, p, "crew");
    h.tick(150);
    assert!(has(&h.chats(p), "Crew: complete."), "the starter's run");
    assert!(
        !has(&h.chats(mate), "Crew: complete."),
        "not matched on the old team"
    );
    assert_eq!(h.xp(mate), 0);
    // and back on the starter's team, they are picked again
    h.set_freq(mate, pf as i16);
    h.start(a, p, "crew");
    h.tick(150);
    assert!(
        has(&h.chats(mate), "Crew: complete."),
        "matched on the team now"
    );
    assert_eq!(h.xp(mate), 10);
}

#[test]
fn a_spectating_starter_takes_part_alone() {
    // npc 0.17.0: a spectator is never a party mate, on the zone's
    // spectator frequency (the default, 8025)
    // two teammates, so only the spectating keeps the mate out
    let mut h = H::new();
    let ps: Vec<(PlayerId, ArenaId)> = (0..6).map(|i| h.mint(&format!("watcher-{i}"))).collect();
    let (p, a) = ps[0];
    let pf = h.freq(p);
    let mate = ps[1..]
        .iter()
        .map(|&(x, _)| x)
        .find(|&x| h.freq(x) == pf)
        .expect("a teammate");
    for &(x, _) in &ps[1..] {
        if x != mate {
            h.at(x, FAR);
        }
    }
    h.ship(p, 8);
    h.ship(mate, 8);
    assert_eq!((h.freq(p), h.freq(mate)), (8025, 8025), "both spectating");
    h.start(a, p, "crew");
    h.tick(150);
    assert!(has(&h.chats(p), "Crew: complete."));
    assert!(!has(&h.chats(mate), "Crew: complete."), "not picked");
    assert_eq!(h.xp(mate), 0);
}

#[test]
fn the_arena_spectator_frequency_is_the_one_its_settings_give() {
    // npc 0.17.0: Team:SpectatorFrequency, as the zone reads it when the
    // arena is made; frequency 8025 is then a team like any other
    let mut h = H::new();
    // before the arena is made
    let conf = h.dir.0.join("arenas/mint/arena.conf");
    let mut text = std::fs::read_to_string(&conf).expect("the arena's config");
    text.push_str("[Team]\nSpectatorFrequency = 7\n");
    std::fs::write(&conf, text).expect("written");
    let (p, a) = h.mint("seven-1");
    let (mate, _) = h.mint("seven-2");
    h.ship(p, 8);
    h.ship(mate, 8);
    assert_eq!((h.freq(p), h.freq(mate)), (7, 7), "both spectating on 7");
    h.start(a, p, "crew");
    h.tick(150);
    assert!(!has(&h.chats(mate), "Crew: complete."), "a spectator on 7");
    // a team on 8025
    h.ship(p, 0);
    h.ship(mate, 0);
    h.set_freq(p, 8025);
    h.set_freq(mate, 8025);
    assert_eq!((h.freq(p), h.freq(mate)), (8025, 8025));
    h.start(a, p, "crew");
    h.tick(150);
    assert!(
        has(&h.chats(mate), "Crew: complete."),
        "8025 is a team here"
    );
}

#[test]
fn the_step_after_the_last_attempt_ends_has_the_centres_for_a_queued_start() {
    let mut h = H::new();
    let p = h.join("haul-one", false, "canal");
    let q = h.join("haul-two", false, "canal");
    let r = h.join("haul-three", false, "canal");
    let a = h.arena_of(p);
    // p's and q's in the same step, so they end in the same step
    for x in [p, q] {
        let pid = i64::from(x.0);
        let quest = "haul".to_owned();
        quest::fire(&mut h.zone, a, Trigger::StartQuest { pid, quest });
    }
    h.tick(2);
    h.start(a, r, "haul");
    assert_eq!(h.status(p).running, 2);
    // to the step where both end
    let mut n = 0;
    while h.status(p).running > 0 {
        h.tick(1);
        n += 1;
        assert!(n < 200, "they end");
    }
    // the next step begins r's, and sends where the barge is now
    let fed = h.status(p).fed;
    h.tick(1);
    assert_eq!(h.status(p).running, 1, "r's began");
    assert!(h.status(p).fed > fed, "the barge's place went with it");
}

#[test]
fn entry_flag_keeps_a_refused_player_out_of_the_arenas_quests() {
    let mut h = H::new();
    let (p, _) = h.mint("vault-outsider");
    let mut buf = Vec::new();
    GoArena {
        ship: 0,
        x_res: 1024,
        y_res: 768,
        arena_type: -3,
        arena: FixedStr::new(b"strongroom"),
        ..Default::default()
    }
    .encode(&mut buf);
    h.send(p, &buf);
    let mut inside = 0;
    for _ in 0..20 {
        h.tick(1);
        let Some(a) = h.zone.players.get(p).and_then(|x| x.arena) else {
            continue;
        };
        if h.name_of(a) == "strongroom" {
            inside += 1;
            assert!(quest::sent_ledger(&h.zone, a, p).is_none(), "not joined");
        }
    }
    assert!(inside > 0, "they were in it a while");
    assert_eq!(h.name_of(h.arena_of(p)), "mint");
    // one let in is joined, as usual
    let k = h.login("vault-holder", false);
    h.go(k, "mint");
    h.got(k);
    let pack = MINT;
    let prog = h.prog();
    prog.set_flag(&mut h.zone, k, pack, "pass", true);
    h.go(k, "strongroom");
    h.tick(5);
    let s = h.arena_named("strongroom");
    assert_eq!(h.arena_of(k), s);
    assert!(quest::sent_ledger(&h.zone, s, k).is_some(), "joined");
}

#[test]
fn entry_flag_lets_in_staff_by_level_for_the_arena_entered() {
    // the owner and co-moderator by the staff list, standing in for an
    // owned arena's record: capman counts both among the arena's groups
    let staff = "[(global)]\nvault-sysop = sysop\nvault-sysop-2 = sysop\nvault-smod = smod\nvault-mod = mod\n\
                 [strongroom]\nvault-owner = arenaowner\nvault-comod = arenacomod\n\
                 vault-local = mod\n\
                 [cellar]\nvault-elsewhere = arenaowner\n";
    let mut h = zone_with(&[("conf/staff.conf", staff.to_owned())]);
    let enter = |h: &mut H, name: &str, logged_in: bool| {
        let (p, a) = h.mint(name);
        // logged in with their password, as staff are
        h.zone.players.get_mut(p).expect("there").authenticated = logged_in;
        (h.go_refused(p, "strongroom") != a, p)
    };
    // zone-wide smod and above; this arena's owner, co-moderator and mod
    for name in [
        "vault-sysop",
        "vault-smod",
        "vault-owner",
        "vault-comod",
        "vault-local",
    ] {
        let (inside, p) = enter(&mut h, name, true);
        assert!(inside, "{name} let in");
        assert!(!has(&h.chats(p), "You can't enter strongroom yet."));
    }
    // a zone-wide mod, another arena's owner, a sysop not logged in with
    // their password, and anyone else
    for (name, logged_in) in [
        ("vault-mod", true),
        ("vault-elsewhere", true),
        ("vault-sysop-2", false),
        ("vault-visitor", true),
    ] {
        let (inside, p) = enter(&mut h, name, logged_in);
        assert!(!inside, "{name} sent back");
        assert!(has(&h.chats(p), "You can't enter strongroom yet."));
    }
}

#[test]
fn send_to_arena_marks_only_a_move_it_made() {
    let mut h = H::new();
    // connected, not logged in: no arena request is taken
    let p = core_mod::new_connection(&mut h.zone, ClientKind::Vie, None).expect("slot");
    oss_server::modules::arenaman::send_to_arena(&mut h.zone, p, "mint", (0, 0));
    assert!(!oss_server::modules::arenaman::sent_by_server(&h.zone, p));
    // one in the zone is moved, and marked
    let (q, _) = h.mint("moved-on");
    oss_server::modules::arenaman::send_to_arena(&mut h.zone, q, "counter", (0, 0));
    assert!(oss_server::modules::arenaman::sent_by_server(&h.zone, q));
}

#[test]
fn entry_flag_in_the_public_arenas_never_sends_a_player_between_them() {
    let gated = format!("{}[Rpg]\nEntryFlag = pass\n", mint_conf());
    let mut h = zone_with(&[("arenas/(public)/arena.conf", gated)]);
    let p = h.login("public-newcomer", false);
    let w = h.warned(|h| {
        let a = h.go_refused(p, "0");
        assert_eq!(h.name_of(a), "0");
    });
    assert!(w.iter().any(|l| l.contains("only a public arena")), "{w:?}");
    let a = h.go_refused(p, "1");
    assert_eq!(h.name_of(a), "1");
    h.tick(300);
    assert_eq!(h.name_of(h.arena_of(p)), "1", "settled");
    assert!(!h.chats(p).iter().any(|l| l.starts_with("You can't enter")));
}

#[test]
fn a_player_refused_into_a_gated_public_arena_is_let_in_there_not_bounced() {
    let gated = format!("{}[Rpg]\nEntryFlag = pass\n", mint_conf());
    let mut h = zone_with(&[("arenas/(public)/arena.conf", gated)]);
    let p = h.login("public-bouncer", false);
    let zero = h.go_refused(p, "0");
    assert_eq!(h.name_of(zero), "0");
    let w = h.warned(|h| {
        let back = h.go_refused(p, "strongroom");
        assert_eq!(back, zero, "sent back to 0, and let in there");
    });
    assert!(w.iter().any(|l| l.contains("refused here too")), "{w:?}");
    h.tick(300);
    assert_eq!(h.arena_of(p), zero, "settled");
    let said = h.chats(p);
    assert_eq!(
        count(&said, "You can't enter strongroom yet."),
        1,
        "{said:?}"
    );
    assert!(!has(&said, "You can't enter 0 yet."), "{said:?}");
}

#[test]
fn a_player_whose_flag_was_taken_is_let_back_into_the_arena_they_were_sent_to() {
    let mut h = H::new();
    let (p, _) = h.mint("vault-regular");
    let prog = h.prog();
    prog.set_flag(&mut h.zone, p, MINT, "pass", true);
    let s = h.go_refused(p, "strongroom");
    assert_eq!(h.name_of(s), "strongroom");
    // the flag goes while they are in; the cellar wants another
    prog.set_flag(&mut h.zone, p, MINT, "pass", false);
    let back = h.go_refused(p, "cellar");
    assert_eq!(back, s, "sent back to the strongroom and let in there");
    h.tick(300);
    assert_eq!(h.arena_of(p), s, "settled");
    let said = h.chats(p);
    assert_eq!(count(&said, "You can't enter cellar yet."), 1, "{said:?}");
    assert!(!has(&said, "You can't enter strongroom yet."), "{said:?}");
}

#[test]
fn entry_flag_refuses_a_player_who_asks_again_before_the_move_back_lands() {
    let mut h = H::new();
    let (p, a) = h.mint("vault-insistent");
    let go = |h: &mut H, name: &str| {
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: -3,
            arena: FixedStr::new(name.as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        h.send(p, &buf);
    };
    go(&mut h, "strongroom");
    // to the tick they are in it, refused, and on their way back
    let mut n = 0;
    while !h
        .chats(p)
        .iter()
        .any(|l| l == "You can't enter strongroom yet.")
    {
        h.tick(1);
        n += 1;
        assert!(n < 50, "refused");
    }
    // they ask for it again before reaching the mint
    go(&mut h, "strongroom");
    h.tick(40);
    assert_eq!(h.arena_of(p), a, "refused again, back in the mint");
    assert!(
        has(&h.chats(p), "You can't enter strongroom yet."),
        "told again"
    );
    // and the strongroom wasn't remembered as let in: a refusal elsewhere
    // doesn't send them there
    let back = h.go_refused(p, "cellar");
    assert_eq!(back, a);
}

// ------------------------------------------------- #304's five families
//
// The proving ground: one pack with a quest for each of #304's example
// families, flown by scripted clients. A classic client (no HUD pack)
// starts quests by private messages to the marshal and is told its
// progress in messages; a HUD client is sent `HUD_QUEST` instead.

const NO_WATCH: &str = "Night Watch: not started: you don't meet its requirements.";

const PROVING_DIR: &str = "packs/proving.npcs/server";

const PROVING_PLACES: &str = r#"[rect]
gate1 = { x = 8400, y = 8000, w = 100, h = 100 }
gate2 = { x = 8700, y = 8000, w = 100, h = 100 }
gate3 = { x = 9000, y = 8000, w = 100, h = 100 }
shortcut = { x = 8550, y = 8250, w = 100, h = 100 }
dock = { x = 9400, y = 8600, w = 200, h = 200 }
[point]
slipway = [8200, 8700]
berth = [9500, 8700]
cargo_spot = [8300, 8400]
[path]
tow = [[8200, 8700], [9500, 8700]]
"#;

/// The marshal hands out the proving quests, and asks about the cargo.
const MARSHAL: &str = r#"format = 1
id = "marshal"
name = "Marshal"
attitude = "neutral"
faction = "dockers"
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
text = "The proving ground is open."
options = [
  { text = "Run the gauntlet.", do = "start_quest", arg = "gauntlet", go = "s" },
  { text = "Take the tow.", do = "start_quest", arg = "convoy", go = "s" },
  { text = "Fly clean.", do = "start_quest", arg = "clean", go = "s" },
  { text = "Salvage the cargo.", do = "start_quest", arg = "cargo", go = "s" },
  { text = "Keep the night watch.", do = "start_quest", arg = "nightwatch", go = "s" },
  { text = "About the cargo.", go = "deal" },
]
[[dialogue.node]]
id = "deal"
text = "What of the cargo?"
options = [
  { text = "Hand it over.", go = "s" },
  { text = "Keep it.", go = "s" },
  { text = "Dock work.", if = "standing:dockers >= 300", else_text = "(not trusted)", go = "s" },
]
"#;

/// The tug: tows once along the tow path from where it is spawned.
const TUG: &str = r#"format = 1
id = "tug"
name = "Tug"
attitude = "friendly"
flight = "drone"
[stats]
hp = 200
ship = 4
speed = 200
[behaviour]
initial = "t"
states = [ { id = "t", kind = "patrol", path = "tow", loop = "once" } ]
"#;

/// An escort with a hold stage: meet the tug, see it in, hold the dock.
const CONVOY: &str = r#"format = 1
id = "convoy"
name = "Convoy"
repeat = "always"
start = { on = "signal", name = "convoy" }
[[stage]]
id = "meet"
text = "Meet the tug at the slipway."
on_enter = [ { do = "spawn", npc = "tug", at = "slipway", ref = "tug" } ]
goals = [ { id = "meet", on = "near", npc = "@tug", radius = 150, text = "Reach the tug" } ]
next = "tow"
[[stage]]
id = "tow"
text = "See the tug in to the berth."
goals = [ { id = "in", on = "npc_arrive", npc = "@tug", at = "berth", text = "Tug berthed" } ]
next = "hold"
[[stage]]
id = "hold"
text = "Hold the dock."
goals = [ { id = "hold", on = "hold", region = "dock", seconds = 3, text = "Dock held" } ]
[rewards]
on_complete = [ { do = "give_xp", amount = 20 } ]
"#;

/// An ordered gate race, with a hidden goal for the shortcut.
const GAUNTLET: &str = r#"format = 1
id = "gauntlet"
name = "Gauntlet"
repeat = "always"
start = { on = "signal", name = "gauntlet" }
[[stage]]
id = "race"
text = "Fly the gates in order."
goals = [
  { id = "gates", on = "gate", gates = ["gate1", "gate2", "gate3"], text = "Gates flown" },
  { id = "secret", on = "enter", region = "shortcut", hidden = true, optional = true, text = "Shortcut found" },
]
[rewards]
on_complete = [ { do = "give_xp", amount = 15 } ]
"#;

/// A no-hit goal: five seconds untouched; a damage report fails it.
const CLEAN: &str = r#"format = 1
id = "clean"
name = "Clean Run"
repeat = "always"
start = { on = "signal", name = "clean" }
[[stage]]
id = "run"
text = "Fly five seconds untouched."
rules = [ { on = "hit_taken", do = [ { do = "fail", text = "You were hit." } ] } ]
goals = [ { id = "ok", on = "elapsed", seconds = 5, text = "Untouched" } ]
[rewards]
on_complete = [ { do = "give_xp", amount = 10 } ]
"#;

/// A ball carry, then a dialogue branch: handing the cargo over raises
/// standing with the dockers to the marshal's threshold (his dock work
/// opens at 300) and turns him friendly; keeping it lowers it.
const CARGO_RUN: &str = r#"format = 1
id = "cargo"
name = "Cargo Run"
repeat = "always"
start = { on = "signal", name = "cargo" }
[[stage]]
id = "haul"
text = "Pick up the cargo."
on_enter = [ { do = "spawn_ball", at = "cargo_spot", ref = "cargo" } ]
goals = [ { id = "carry", on = "ball_carry", ball = "@cargo", text = "Cargo carried" } ]
next = "deal"
[[stage]]
id = "deal"
text = "Tell the marshal about the cargo."
need = "any"
goals = [
  { id = "hand", on = "choice", npc = "marshal", node = "deal", option = 0, text = "Handed over" },
  { id = "keep", on = "choice", npc = "marshal", node = "deal", option = 1, text = "Kept" },
]
branch = { hand = "honest", keep = "greedy" }
[[stage]]
id = "honest"
on_enter = [
  { do = "standing", faction = "dockers", amount = 300 },
  { do = "npc_attitude", npc = "marshal", attitude = "friendly" },
  { do = "complete" },
]
[[stage]]
id = "greedy"
on_enter = [ { do = "standing", faction = "dockers", amount = -300 }, { do = "complete" } ]
"#;

/// A scheduled event, every ten minutes, that sets a curfew for 30 seconds.
const CURFEW: &str = r#"format = 1
id = "curfew"
name = "Curfew"
kind = "event"
start = { on = "schedule", every_s = 600 }
[[stage]]
id = "call"
on_enter = [ { do = "world_flag", flag = "curfew", for = 30 }, { do = "complete" } ]
"#;

/// Starts only while the curfew is on.
const NIGHTWATCH: &str = r#"format = 1
id = "nightwatch"
name = "Night Watch"
repeat = "always"
requires = "world:curfew"
start = { on = "signal", name = "nightwatch" }
[[stage]]
id = "s"
on_enter = [ { do = "complete" } ]
"#;

/// Where the marshal stands, for talking to him.
const AT_MARSHAL: (i16, i16) = (8120, 8110);

const GATE1: (i16, i16) = (8450, 8050);
const GATE2: (i16, i16) = (8750, 8050);
const GATE3: (i16, i16) = (9050, 8050);
const SHORTCUT: (i16, i16) = (8600, 8300);
const AT_SLIPWAY: (i16, i16) = (8200, 8700);
const DOCK: (i16, i16) = (9500, 8700);
const CARGO: (i16, i16) = (8300, 8400);
const OPEN: (i16, i16) = (8600, 8600);

impl H {
    /// `p` enters the proving ground, a HUD client when `hud`.
    fn prove(&mut self, name: &str, hud: bool) -> PlayerId {
        let p = self.join(name, hud, "proving");
        self.at(p, AT_MARSHAL);
        self.got(p);
        p
    }

    /// `p` asks the marshal for quest `n` (his option, from 1), by private
    /// messages.
    fn ask_marshal(&mut self, p: PlayerId, n: usize) {
        self.at(p, AT_MARSHAL);
        self.pick(p, "Marshal", n);
    }

    fn quest_state(&self, p: PlayerId, quest: &str) -> Option<String> {
        quest::states(&self.zone, p).get(quest).cloned()
    }

    fn standing_in(&self, p: PlayerId, pack: &str, faction: &str) -> i64 {
        let id = format!("{pack}/{faction}");
        let all = self.prog().standing(&self.zone, p).unwrap_or_default();
        all.get(&id).copied().unwrap_or(0)
    }

    /// The chat lines among `got`.
    fn lines(got: &[Got]) -> Vec<String> {
        got.iter()
            .filter_map(|g| match g {
                Got::Chat(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    }

    /// What the marshal says of the cargo to `p`.
    fn cargo_talk(&mut self, p: PlayerId) -> Vec<String> {
        self.at(p, AT_MARSHAL);
        self.talk(p, "Marshal", "hi");
        self.talk(p, "Marshal", "6");
        let said = self.privates(p);
        self.talk(p, "Marshal", "bye");
        said
    }

    /// `p`'s client reports a hit from `by`.
    fn report_hit(&mut self, p: PlayerId, by: PlayerId) {
        let mut buf = Vec::new();
        c2s::C2SDamage {
            time: self.t as u32,
            entries: vec![oss_proto::common::DamageData {
                attacker: by.0 as i16,
                weapon: Default::default(),
                energy: 1000,
                damage: 120,
                time_offset: 0,
            }],
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(5);
    }

    /// Flies `p` through the escort: meets the tug, follows it to the
    /// berth, and holds the dock.
    fn fly_convoy(&mut self, p: PlayerId) {
        self.at(p, AT_SLIPWAY);
        // follow it in, as it tows along
        for _ in 0..12 {
            self.tick(60);
            if let Some(&n) = self.npcs(p, "tug").first() {
                let at = self.npc_at(p, n);
                self.at(p, at);
            }
        }
        self.at(p, DOCK);
        self.tick(400);
    }

    /// Flies `p` through the gates in order, out of order first.
    fn fly_gauntlet(&mut self, p: PlayerId) {
        for at in [GATE2, OPEN, GATE1, OPEN, GATE2, OPEN, GATE3] {
            self.at(p, at);
        }
        self.tick(5);
    }
}

#[test]
fn the_escort_meets_the_tug_sees_it_berthed_and_holds_the_dock() {
    let mut h = H::new();
    let p = h.prove("tow-pilot", true);
    h.ask_marshal(p, 2);
    assert_eq!(h.quest_state(p, "convoy").as_deref(), Some("active"));
    assert_eq!(h.npcs(p, "tug").len(), 1, "the tug is spawned");
    // not near it yet: the stage waits, and the tracker sent since the
    // quest's start, the last of them, still names it
    h.tick(100);
    let last = h.trackers(p).pop().flatten().expect("a tracker");
    assert_eq!(
        String::from_utf8_lossy(&last.stage),
        "Meet the tug at the slipway.",
        "still meeting the tug"
    );
    assert_eq!(h.quest_state(p, "convoy").as_deref(), Some("active"));
    h.fly_convoy(p);
    assert_eq!(h.quest_state(p, "convoy").as_deref(), Some("done"));
    assert_eq!(h.xp(p), 20);
}

#[test]
fn the_hold_stage_needs_the_whole_hold() {
    let mut h = H::new();
    let p = h.prove("tow-quitter", false);
    h.ask_marshal(p, 2);
    h.at(p, AT_SLIPWAY);
    for _ in 0..12 {
        h.tick(60);
        if let Some(&n) = h.npcs(p, "tug").first() {
            let at = h.npc_at(p, n);
            h.at(p, at);
        }
    }
    let said = h.chats(p);
    assert!(has(&said, "Convoy: Tug berthed: done."), "{said:?}");
    // the berth is in the dock: out first
    h.at(p, OPEN);
    // two seconds in the dock, out, and two more: not three together
    h.at(p, DOCK);
    h.tick(200);
    h.at(p, OPEN);
    h.tick(150);
    h.at(p, DOCK);
    h.tick(200);
    assert!(
        !has(&h.chats(p), "Convoy: complete."),
        "not held three seconds"
    );
    h.tick(150);
    assert!(has(&h.chats(p), "Convoy: complete."));
}

#[test]
fn the_gate_race_counts_the_gates_in_order_and_its_hidden_goal_shows_once_found() {
    let mut h = H::new();
    let p = h.prove("gate-runner", false);
    h.ask_marshal(p, 1);
    // every line from the start on
    let mut said = h.chats(p);
    // all three, backwards: only gate1 counts, as the first
    for at in [GATE3, OPEN, GATE2, OPEN, GATE1, OPEN] {
        h.at(p, at);
    }
    let backwards = h.chats(p);
    assert!(!has(&backwards, "Gauntlet: complete."), "out of order");
    said.extend(backwards);
    // then gate2 and gate3, in order
    for at in [GATE2, OPEN, GATE3] {
        h.at(p, at);
    }
    h.tick(5);
    said.extend(h.chats(p));
    assert!(has(&said, "Gauntlet: started."), "{said:?}");
    assert!(has(&said, "Gauntlet: Gates flown: done."), "{said:?}");
    assert!(has(&said, "Gauntlet: complete."), "{said:?}");
    // the hidden goal was never mentioned
    assert!(said.iter().all(|l| !l.contains("Shortcut")), "{said:?}");
    assert_eq!(h.xp(p), 15);
    // flown again through the shortcut: it shows once found
    h.ask_marshal(p, 1);
    h.got(p);
    h.at(p, SHORTCUT);
    assert!(has(&h.chats(p), "Gauntlet: Shortcut found: done."));
    h.fly_gauntlet(p);
    assert!(has(&h.chats(p), "Gauntlet: complete."));
}

#[test]
fn the_hud_lists_the_race_s_hidden_goal_without_its_text_until_it_is_found() {
    let mut h = H::new();
    let p = h.prove("gate-watcher", true);
    h.ask_marshal(p, 1);
    h.tick(15);
    let shown = h.trackers(p);
    let q = shown.last().cloned().flatten().expect("a tracker");
    assert_eq!(q.goals[0].text, Some(b"Gates flown".to_vec()));
    assert!(q.goals[1].hidden);
    assert_eq!(q.goals[1].text, None, "hidden until found");
    h.at(p, SHORTCUT);
    h.tick(15);
    let shown = h.trackers(p);
    let q = shown.last().cloned().flatten().expect("an updated tracker");
    assert!(q.goals[1].done);
    assert_eq!(q.goals[1].text, Some(b"Shortcut found".to_vec()), "found");
}

#[test]
fn the_no_hit_run_is_done_untouched_and_failed_by_a_damage_report() {
    let mut h = H::new();
    // a Continuum client: the one kind watchdamage asks for reports
    let p = h.login_as("clean-flyer", false, ClientKind::Continuum);
    h.go(p, "proving");
    h.got(p);
    h.ask_marshal(p, 3);
    assert_eq!(h.quest_state(p, "clean").as_deref(), Some("active"));
    assert!(
        h.got(p).contains(&Got::ReportDamage(true)),
        "asked to report"
    );
    h.tick(520);
    assert_eq!(h.quest_state(p, "clean").as_deref(), Some("done"));
    assert!(h.got(p).contains(&Got::ReportDamage(false)), "and to stop");
    assert_eq!(h.xp(p), 10);
    // again, and this time the client reports a hit
    let q = h.prove("clean-shooter", false);
    h.ask_marshal(p, 3);
    assert!(h.got(p).contains(&Got::ReportDamage(true)));
    h.tick(100);
    h.report_hit(p, q);
    assert_eq!(h.quest_state(p, "clean").as_deref(), Some("failed"));
    h.tick(500);
    assert_eq!(h.xp(p), 10, "nothing more");
}

#[test]
fn the_cargo_carried_and_handed_over_raises_standing_to_the_marshals_threshold() {
    let mut h = H::new();
    let p = h.prove("salvager", false);
    let said = h.cargo_talk(p);
    assert!(has(&said, "3. Dock work. (not trusted)"), "{said:?}");
    h.ask_marshal(p, 4);
    let a = h.arena_of(p);
    assert_eq!(h.balls(a).len(), 1, "the cargo is out");
    h.at(p, CARGO);
    h.pick_up(p, 0);
    let said = h.chats(p);
    assert!(has(&said, "Cargo Run: Cargo carried: done."), "{said:?}");
    // the branch: about the cargo, then hand it over
    h.at(p, AT_MARSHAL);
    h.talk(p, "Marshal", "hi");
    h.talk(p, "Marshal", "6");
    h.talk(p, "Marshal", "1");
    h.talk(p, "Marshal", "bye");
    let said = h.chats(p);
    assert!(has(&said, "Cargo Run: complete."), "{said:?}");
    // standing reached the marshal's threshold: his dock work opens. The
    // attitude itself waits on the host's npc_attitude (oss-core#160).
    assert_eq!(h.standing_in(p, "proving.npcs", "dockers"), 300);
    let said = h.cargo_talk(p);
    assert!(has(&said, "3. Dock work."), "{said:?}");
}

#[test]
fn the_cargo_kept_takes_the_other_branch_and_lowers_standing() {
    let mut h = H::new();
    let p = h.prove("wrecker", false);
    h.ask_marshal(p, 4);
    h.at(p, CARGO);
    h.pick_up(p, 0);
    h.at(p, AT_MARSHAL);
    h.talk(p, "Marshal", "hi");
    h.talk(p, "Marshal", "6");
    h.talk(p, "Marshal", "2");
    h.talk(p, "Marshal", "bye");
    assert!(has(&h.chats(p), "Cargo Run: complete."));
    assert_eq!(h.standing_in(p, "proving.npcs", "dockers"), -300);
    let said = h.cargo_talk(p);
    assert!(has(&said, "3. Dock work. (not trusted)"), "{said:?}");
}

#[test]
fn the_scheduled_curfew_sets_its_world_flag_for_thirty_seconds() {
    let mut h = H::new();
    let p = h.prove("night-owl", false);
    // no curfew yet: the night watch can't start
    h.ask_marshal(p, 5);
    assert!(has(&h.chats(p), NO_WATCH));
    // ten minutes after the engine was built, the curfew is called
    h.tick(60_000);
    h.ask_marshal(p, 5);
    assert!(
        has(&h.chats(p), "Night Watch: complete."),
        "the flag is set"
    );
    // and 30 seconds after, it is gone
    h.tick(31 * 100);
    h.got(p);
    h.ask_marshal(p, 5);
    assert!(has(&h.chats(p), NO_WATCH));
}

#[test]
fn a_classic_client_completes_the_race_through_private_messages_alone() {
    let mut h = H::new();
    let p = h.prove("classic-racer", false);
    // started by private messages to the marshal; his answers come back
    // the same way
    h.at(p, AT_MARSHAL);
    h.talk(p, "Marshal", "hi");
    let privates = h.privates(p);
    assert!(
        privates
            .iter()
            .any(|l| l.contains("The proving ground is open.")),
        "{privates:?}"
    );
    // everything they are sent from the start on
    h.talk(p, "Marshal", "1");
    h.talk(p, "Marshal", "bye");
    let mut got = h.got(p);
    h.fly_gauntlet(p);
    got.extend(h.got(p));
    let said = H::lines(&got);
    assert!(has(&said, "Gauntlet: started."), "{said:?}");
    assert!(has(&said, "Gauntlet: Gates flown: done."), "{said:?}");
    assert!(has(&said, "Gauntlet: complete."), "{said:?}");
    assert_eq!(h.xp(p), 15);
    assert!(got.iter().all(|g| !matches!(g, Got::Quest(_))), "no HUD");
    // a HUD client flying the same is sent the tracker
    let w = h.prove("hud-racer", true);
    h.ask_marshal(w, 1);
    h.fly_gauntlet(w);
    assert!(
        h.got(w).iter().any(|g| matches!(g, Got::Quest(_))),
        "the HUD's tracker"
    );
}

#[test]
fn a_classic_client_completes_the_escort_through_private_messages_alone() {
    let mut h = H::new();
    let p = h.prove("classic-tower", false);
    h.at(p, AT_MARSHAL);
    h.talk(p, "Marshal", "hi");
    h.talk(p, "Marshal", "2");
    h.talk(p, "Marshal", "bye");
    // everything they are sent from the start on
    let mut got = h.got(p);
    h.fly_convoy(p);
    got.extend(h.got(p));
    assert!(got.iter().all(|g| !matches!(g, Got::Quest(_))), "no HUD");
    let said = H::lines(&got);
    for line in [
        "Convoy: started.",
        "Convoy: Reach the tug: done.",
        "Convoy: Tug berthed: done.",
        "Convoy: Dock held: done.",
        "Convoy: complete.",
    ] {
        assert!(has(&said, line), "{line}: {said:?}");
    }
    assert_eq!(h.xp(p), 20);
}

#[test]
fn without_watchdamage_a_no_hit_quest_is_warned_of_and_staff_are_told() {
    let staff = "[proving]\nproving-owner = arenaowner\n";
    let line = "Quest warning: the watchdamage module isn't loaded, so only NPCs' estimated hits reach these quests: Clean Run.";
    let open = |watchdamage: bool| {
        let dir = zone("");
        let at = dir.0.join("conf/staff.conf");
        std::fs::write(at, staff).expect("written");
        let mut m = modules();
        if !watchdamage {
            m.retain(|&x| x != "watchdamage");
        }
        H::open_with(dir, WALL, m)
    };
    let enter = |h: &mut H, name: &str| {
        let p = h.login(name, false);
        // logged in with their password, as staff are
        h.zone.players.get_mut(p).expect("there").authenticated = true;
        h.go(p, "proving");
        p
    };
    let mut h = open(false);
    let sink = Arc::new(Mutex::new(Vec::new()));
    let sub = tracing_subscriber::registry().with(NpcWarn(Arc::clone(&sink)));
    let owner = tracing::subscriber::with_default(sub, || enter(&mut h, "proving-owner"));
    let warnings = sink.lock().map(|g| g.clone()).unwrap_or_default();
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("the watchdamage module isn't loaded")),
        "warned at load: {warnings:?}"
    );
    assert!(has(&h.chats(owner), line), "the owner is told");
    let visitor = enter(&mut h, "proving-visitor");
    assert!(!has(&h.chats(visitor), line), "others are not");
    // with it loaded, nobody is told
    let mut h = open(true);
    let owner = enter(&mut h, "proving-owner");
    assert!(!has(&h.chats(owner), line));
}

#[test]
fn staff_are_told_once_watchdamage_is_removed_and_not_once_it_is_back() {
    // the check is made on entering, so ?rmmod and ?insmod count at once
    let line = "Quest warning: the watchdamage module isn't loaded, so only NPCs' estimated hits reach these quests: Clean Run.";
    let dir = zone("");
    let staff = "[(global)]\nproving-sysop = sysop\n[proving]\nowner-1 = arenaowner\n\
                 owner-2 = arenaowner\nowner-3 = arenaowner\n";
    std::fs::write(dir.0.join("conf/staff.conf"), staff).expect("written");
    let groups =
        "[default]\n#include groupdef.dir/default\n[sysop]\ncmd_rmmod = 1\ncmd_insmod = 1\n";
    std::fs::write(dir.0.join("conf/groupdef.conf"), groups).expect("written");
    let mut h = H::open_with(dir, WALL, modules());
    let enter = |h: &mut H, name: &str| {
        let p = h.login(name, false);
        h.zone.players.get_mut(p).expect("there").authenticated = true;
        h.go(p, "proving");
        (p, h.chats(p))
    };
    let (sysop, _) = enter(&mut h, "proving-sysop");
    let (_, told) = enter(&mut h, "owner-1");
    assert!(!has(&told, line), "loaded: {told:?}");
    h.typed(sysop, "?rmmod watchdamage");
    assert!(!h.zone.modules.is_loaded("watchdamage"), "removed");
    let (_, told) = enter(&mut h, "owner-2");
    assert!(has(&told, line), "removed: {told:?}");
    h.typed(sysop, "?insmod watchdamage");
    assert!(h.zone.modules.is_loaded("watchdamage"), "back");
    let (_, told) = enter(&mut h, "owner-3");
    assert!(!has(&told, line), "back: {told:?}");
}
