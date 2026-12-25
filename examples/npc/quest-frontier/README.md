# Quest Frontier: the road to the mine

An example NPC pack: one arena, one generated map, and six quests that tell
one story in order. Each quest is taken from the Foreman and ends by coming
back to the Foreman; each unlocks the next. It needs no Lua and no HUD pack:
a classic client plays the whole line in private messages.

## The story

The Colony at the west end of the field lives on what comes down the road
from the Frontier mine at the east end. Raiders have cut the road. The
Foreman, in the Colony's yard where you spawn, sends you out to open it
again, one job at a time.

| # | Quest | What you do | What it teaches |
|---|---|---|---|
| 1 | Report for Duty | Fly to Beacon One (J11), then report back | Taking a job, finding a place, reporting |
| 2 | Light the Beacons | Fly through Beacon Two (K11); that opens the bricked gate; then fly through Beacon Three (K11) | Places in order, and bricks |
| 3 | Clear the Road | Sink the two raiders the quest puts on the road; they shoot back | Fighting NPCs |
| 4 | Hold the Depot | Hold the walled depot (K9) for 15 s while raiders come at its door; three hits lose it | Holding ground, and taking hits |
| 5 | The Supply Run | A hauler rolls from the yard to the mine (L11); raiders wait for it at Beacon Three: sink them before it gets there | Escorting an NPC, against the clock |
| 6 | Open the Frontier | Break the raider chief in the mine, then fly into it | A tougher foe, and the ending |

Every job ends with "fly back to the Foreman and hail them": that is when
the Foreman moves the story on and opens the next job. **After each report,
hail the Foreman again** to take the next job; a banner reminds you.

Going down fails quests 3, 4 and 6, and quest 5 until its ambush is
sunk: the Foreman gives the job again. Quests 1 and 2 can't be failed.

## Talking to the Foreman

You arrive as a spectator: press Esc, then a ship's number (1 to 8), to
enter a ship. Then fly up to the Foreman in the yard. When you come near,
the Foreman says how to talk: type `?talk`, or send the Foreman a private message
(`:Foreman:hi`). The Foreman answers in private messages with numbered
options; answer with a number, and `0` or `bye` to leave. Jobs you can't
take yet are shown `(locked)`. A game HUD that reads NPC dialogue shows the
same thing in its dialogue window. `?quest` lists your running quest and
what it asks of you now.

## Finding the places

The squares in brackets, such as (K9), are the squares of the grid the
radar and the map show: a letter for the column, a number for the row.
Every place is drawn on the map, not only named. The road runs straight
east from the yard:

- **the Colony** (I11): a walled yard at the west end with a door to the
  east, where you spawn beside the Foreman;
- **Beacon One** (J11), **Beacon Two** (K11) and **Beacon Three** (K11):
  each a pair of posts across the road, one north of it and one south; fly
  between them;
- **the gate** at Beacon Three: a wall from the north edge of the field to
  the south edge, open only where the road goes through, just west of
  Beacon Three;
- **the depot** (K9): a walled compound north of Beacon Two, its door on
  the side facing the road;
- **the Frontier** (L11): the walled mine at the east end, with a door to
  the west.

## Install

From the repository root, with a zone in `myzone` (the first line writes
the bundled zone there; skip it for a zone you already have):

```sh
cargo run --release -p oss-server -- --init-zone myzone
mkdir -p myzone/packs/quest-frontier.npcs myzone/arenas/frontier
cp -R examples/npc/quest-frontier/server myzone/packs/quest-frontier.npcs/
cp examples/npc/quest-frontier/arena.conf myzone/arenas/frontier/arena.conf
cargo run -p oss-server --example make_quest_frontier_map -- myzone/arenas/frontier/frontier.lvl
printf 'npc\nrpg\nwatchdamage\n' >> myzone/conf/modules.conf
cargo run --release -p oss-server -- --zone myzone
```

On its first start the zone prints a zone password (it also keeps it in
`myzone/conf/passwd.conf` as `ZonePassword`). Log in to `127.0.0.1:5000`
with any name and that password, then type `?go frontier`.

What each step is for:

- **The modules.** `npc` runs NPCs and quests (it needs `fake`, which the
  bundled zone loads), `rpg` keeps players' levels and experience, and
  `watchdamage` passes on the hits a client reports, which "Hold the Depot"
  counts. Each goes on its own line of `conf/modules.conf`. A zone that
  already loads one doesn't need it twice.
- **`arena.conf`** includes `arenas/(default)/arena.conf`, so the arena has
  the usual ships and weapons, and then sets what the line needs: the map,
  a spawn in the Colony's yard for every team, the pack, and the Foreman's
  spawn line. Every other NPC is spawned by the quest that needs it.
- **The map** is generated rather than shipped. The generator writes the
  same bytes every time.

## What is here

```text
arena.conf                     the arena, to copy to arenas/frontier/
server/places.toml             points and paths the quests use
server/npcs/foreman.npc.toml   the Foreman, who gives every job
server/npcs/raider.npc.toml    the raiders of quests 3, 4 and 5
server/npcs/hauler.npc.toml    the hauler of quest 5
server/npcs/chief.npc.toml     the raider chief of quest 6
server/quests/*.quest.toml     the six quests
README.md                      this file
```

The map's generator is
`crates/oss-server/examples/make_quest_frontier_map.rs`. Its regions are
`colony`, `beacon_1`, `beacon_2`, `beacon_3`, `frontier` and `depot`; a
pack's place names are checked against the arena map's regions, and
`places.toml` adds the points and paths: where each quest's raiders wait,
the gate's gap that quest 2 bricks shut, and the hauler's road.

## How it is built

- **One way in.** Every quest starts from the Foreman's dialogue
  (`start_quest`) and is gated by `requires = "quest:<previous> = done"`;
  the Foreman's option for it shows `(locked)` until then.
- **Reporting back.** Each quest's last stage is a `talk` goal on the
  Foreman's first node, so hailing the Foreman ends it, and the Foreman's
  reply moves the story on.
- **Nothing shared.** The raiders, the hauler and the chief are spawned by
  the quest that needs them, with a `ref`, so each player gets their own
  foes. Their goals are `npc_death` on those refs, not `kill`: a `kill`
  counts only for the player who did the most damage, so another player
  finishing a raider would leave the goal open for ever, while `npc_death`
  counts whoever sank it. A quest that fails despawns what it spawned, so
  the next try starts clean. A failed quest can be taken again.
- **Something in the way.** The raiders and the chief chase and shoot. The
  depot's raiders come in two waves, and a `hit_taken` rule fails the hold
  at the third hit (`hits_taken >= 3`). A hit is the client's damage report
  over `watchdamage`, or, for one it doesn't report, the server's own
  estimate of the raiders' shots, so a pilot standing in the door's line of
  fire loses the depot either way; the walls are cover. The hauler rolls its road once
  (`patrol`); a stage-scoped `npc_arrive` rule fails the run if it reaches
  Beacon Three while the ambush is still alive.
- **Bricks.** Quest 2 bricks the gate's gap (`bricks` on a path place) and
  lifts the bricks when Beacon Two is lit (`clear_bricks`). Bricks block
  everyone in the arena, not only the player on the quest, so a timer also
  lifts them after 20 seconds: a player who takes the job and wanders off
  can't shut the road for others. The order still holds, as Beacon Three
  counts only once Beacon Two is lit.

Only actions the server carries out are used: `spawn`, `despawn`,
`message`, `banner`, `bricks`, `clear_bricks` and `timer`.

## Known limits

- **Leaving mid-quest.** A player who leaves the arena fails their quest,
  but a pack has no hook for that, so the NPCs the quest spawned stay
  behind: raiders and the chief until someone sinks them, and a hauler
  parked wherever it stopped for as long as the arena is up, since it
  can't be sunk. Taking the quest again spawns fresh ones
  (subspace-foundation/oss-server#480).

## The test

`crates/oss-server/tests/example_quest_frontier.rs` installs a zone by the
steps above (the bundled zone, the modules, the pack, `arena.conf` and the
map), checks the README still lists exactly those steps, and plays the line
on it as a classic client: every quest is taken and reported through the
Foreman's dialogue, and after each quest the next is offered and the ones
after it are still refused. It also checks the pack against its map with no
problem at all, that the generator is deterministic, that every place named
is a region or a place and none sits in a wall, that the grid squares in the
texts are right, that the raiders shoot back and a death fails their quest
cleanly, that the third reported hit loses the depot, that a guard in the
door's line of fire loses it with no hit reported (the line itself holds it
from a corner), and that the ambush takes the hauler when it is left alone.
