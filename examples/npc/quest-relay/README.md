# Quest relay: lighting the Belt

An example NPC pack: one arena, one generated map, and six quests that tell
one story in order. Each quest is taken from Nyx and ends by coming back to
Nyx; each unlocks the next. It needs no Lua and no HUD pack: a classic
client plays the whole line in private messages.

## The story

The Belt Relay guided ships through a field of rock until it went dark.
Nyx, the relay controller in the Cradle where you spawn, asks you to light
it again, relay by relay. A rival pilot, Rive, thinks the run should be his.

| # | Quest | What you do | What it teaches |
|---|---|---|---|
| 1 | First Light | Fly into Relay Alpha's ring (I10), then report back | Taking a job, finding a place, reporting |
| 2 | Carry the Signal | Carry the signal, the arena's ball, from the depot pen (I11) into Relay Beta's hut (I11) and fire it into the receiver | Picking up, carrying and firing the ball |
| 3 | Relay the Flag | Take a flag from the depot and be inside Relay Gamma's ring (K10) when it drops, 20 s later | Flags, and a race against the clock |
| 4 | Clear the Belt | Sink the three scrap drones the quest puts in the debris field (J9); they shoot back | Fighting NPCs |
| 5 | Race Rive | From the start line (J11), fly through gates A, B and C in order and over the finish (M11) before Rive does | Places in order, against a rival who moves |
| 6 | Relight the Belt | Sink the two drones guarding Relay Delta (M10), then fly into its ring | Everything together, and the ending |

Every job ends with "fly back to Nyx and hail them": that is when Nyx moves
the story on and opens the next job. **After each report, hail Nyx again**
to take the next job; a banner reminds you.

To fire a ball you carry, press your gun key (Ctrl). Two things the arena
does by itself: a carried ball fires itself after 12 seconds (fly over it
again, or fire it ahead and follow it), and a dropped flag belongs to your
team, so you can't take it again: take the other one. Once your team owns
both flags, they go back to the depot after 10 seconds.

## Talking to Nyx

You arrive as a spectator: press Esc, then a ship's number (1 to 8), to
enter a ship. Then fly up to Nyx in the Cradle. When you come near, Nyx
says how to talk: type
`?talk`, or send Nyx a private message (`:Nyx:hi`). Nyx answers in private
messages with numbered options; answer with a number, and `0` or `bye` to
leave. Jobs you can't take yet are shown `(locked)`. A game HUD that reads
NPC dialogue shows the same thing in its dialogue window. `?quest` lists
your running quest and what it asks of you now.

## Finding the places

The squares in brackets, such as (K10), are the squares of the grid the
radar and the map show: a letter for the column, a number for the row.
Every place is drawn on the map, not only named:

- **the Cradle** (H11): a walled yard at the west end with a door to the
  east, where you spawn beside Nyx;
- **the depot** (I11): a walled pen south-east of the Cradle with a gate on
  its north side, holding the ball and the flags;
- **Relay Alpha** (I10), **Relay Gamma** (K10) and **Relay Delta** (M10):
  rings of single rocks you can fly through;
- **Relay Beta** (I11): a walled hut east of the Cradle with a door on its
  west side and the receiver inside, a square of goal tiles: a ball fired
  into it scores;
- **the debris field** (J9): a ring of rocks with more rocks inside;
- **the race course**: east of the depot, the start line (J11) and the
  finish (M11) are rows of rocks along their north and south edges, so you
  go in from the west or east end, and gates A (K11), B (L11)
  and C (L11) between them are each a pair of posts, one north of the
  course and one south.

## Install

From the repository root, with a zone in `myzone` (the first line writes
the bundled zone there; skip it for a zone you already have):

```sh
cargo run --release -p oss-server -- --init-zone myzone
mkdir -p myzone/packs/quest-relay.npcs myzone/arenas/belt
cp -R examples/npc/quest-relay/server myzone/packs/quest-relay.npcs/
cp examples/npc/quest-relay/arena.conf myzone/arenas/belt/arena.conf
cargo run -p oss-server --example make_quest_relay_map -- myzone/arenas/belt/belt.lvl
printf 'npc\nrpg\n' >> myzone/conf/modules.conf
cargo run --release -p oss-server -- --zone myzone
```

On its first start the zone prints a zone password (it also keeps it in
`myzone/conf/passwd.conf` as `ZonePassword`). Log in to `127.0.0.1:5000`
with any name and that password, then type `?go belt`.

What each step is for:

- **The modules.** `npc` runs NPCs and quests (it needs `fake`, which the
  bundled zone loads) and `rpg` keeps players' levels and experience.
  Each goes on its own line of `conf/modules.conf`. The flag game that puts
  flags in the arena, `fg_wz`, is already loaded by the bundled zone; a
  zone made before it was (or not from `--init-zone`) adds `fg_wz` too.
- **`arena.conf`** includes `arenas/(default)/arena.conf`, so the arena has
  the usual ships, weapons, ball and flag settings, and then sets what the
  line needs: the map; `fg_wz` among the attached modules; a spawn in the
  Cradle for every team; one ball in the depot; two flags in the depot that
  drop 20 seconds after they are taken (`FlagDropDelay = 2000`, in
  hundredths of a second) and go back to the depot when one team has held
  both on the map for 10 seconds; the pack; and Nyx's spawn line. Every
  other NPC is spawned by the quest that needs it.
- **The map** is generated rather than shipped. The generator writes the
  same bytes every time.

## What is here

```text
arena.conf                     the arena, to copy to arenas/belt/
server/places.toml             points and paths the quests use
server/npcs/nyx.npc.toml       Nyx, who gives every job
server/npcs/scrap.npc.toml     the scrap drones of quests 4 and 6
server/npcs/rive.npc.toml      Rive, the rival of quest 5
server/quests/*.quest.toml     the six quests
README.md                      this file
```

The map's generator is `crates/oss-server/examples/make_quest_relay_map.rs`.
Its regions are `cradle`, `signal_depot`, `relay_alpha`, `relay_beta`,
`relay_gamma`, `relay_delta`, `debris_field`, `pit` (the start line),
`gate_a`, `gate_b`, `gate_c` and `finish`; a pack's place names are checked
against the arena map's regions, and `places.toml` adds the points and
paths: where the drones wait, and Rive's race line.

## How it is built

- **One way in.** Every quest starts from Nyx's dialogue (`start_quest`)
  and is gated by `requires = "quest:<previous> = done"`; Nyx's option for
  it shows `(locked)` until then.
- **Reporting back.** Each quest's last stage is a `talk` goal on Nyx's
  first node, so hailing Nyx ends it, and Nyx's reply moves the story on.
- **Nothing shared.** The drones and Rive are spawned by the quest that
  needs them, with a `ref`, so each player gets their own foes. The
  fights' goals are `npc_death` on those refs, not `kill`: a `kill` counts
  only for the player who did the most damage, so another player finishing
  a drone would leave the goal open for ever, while `npc_death` counts
  whoever sank it. A quest that fails (the player goes down, or Rive wins)
  despawns what it spawned, so the next try starts clean. A failed quest
  can be taken again.
- **Something in the way.** The drones chase and shoot. Rive waits three
  seconds on the start line, then flies the race line through the gates
  once (`patrol`), and the race fails when he arrives at the finish
  (`npc_arrive`). The gates count only in order (a `gate` goal).

Only actions the server carries out are used: `spawn`, `despawn`,
`message` and `banner`.

## Known limits

- **Leaving mid-quest.** A player who leaves the arena fails their quest,
  but a pack has no hook for that, so the NPCs the quest spawned stay
  behind: drones until someone sinks them, and Rive, who can't be sunk,
  flies on to the finish and stays there for as long as the arena is up,
  one more Rive for every race left or dropped mid-way. Taking the quest
  again spawns fresh ones (subspace-foundation/oss-server#480).
- **Anyone's goal fills the receiver.** `ball_goal` names no player, so
  while someone's signal stage is open, a ball any player fires into the
  receiver completes it. `ball_carry` with `to` would name the carrier,
  but the engine tracks that only for a ball the quest spawns itself
  (subspace-foundation/oss-core#165).

## The test

`crates/oss-server/tests/example_quest_relay.rs` installs a zone by the
steps above (the bundled zone, the modules, the pack, `arena.conf` and the
map), checks the README still lists exactly those steps, and plays the line
on it as a classic client: every quest is taken and reported through Nyx's
dialogue, the ball and the flags are the arena's own, and after each quest
the next is offered and the ones after it are still refused. It also checks
the pack against its map with no problem at all, that the generator is
deterministic, that every place named is a region or a place and none sits
in a wall, that the grid squares in the texts are right, that the drones
shoot back and a death fails their quest cleanly, and that Rive flies the
race through the gates and wins when left alone.
