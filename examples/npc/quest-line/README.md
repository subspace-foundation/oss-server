# Quest line: the lamp at Harrow Cove

An example NPC pack: one arena, one generated map, and six quests that tell
one story in order. Each quest is taken from the Keeper and ends by coming
back to the Keeper; each unlocks the next. It needs no Lua and no HUD pack:
a classic client plays the whole line in private messages.

## The story

The lamp at Harrow Cove has been dark since the swell came, and wreckers
burn false lights to bring ships onto the rocks. The Keeper, on the jetty
where you spawn, asks for your help one job at a time.

| # | Quest | What you do | What it teaches |
|---|---|---|---|
| 1 | The Dark Lamp | Fly into the lamp house (L10), then report back | Taking a job, finding a place, reporting |
| 2 | Oil for the Lamp | Carry the oil drum, the arena's ball, from the storehouse pen (I9) into the lamp house and fire it into the lamp | Picking up, carrying and firing the ball |
| 3 | The Cove's Colour | Take a flag from the galley pen (I12) and be inside the shoal's ring (K12) when it drops, 15 s later | Flags, and a race against the clock |
| 4 | Wreckers at Gull Rock | Sink the three wreckers the quest puts at Gull Rock (J9); they shoot back | Fighting NPCs |
| 5 | Hold the Lamp | Hold the lamp house for 20 s while raiders come at its west door; the east door is bricked up for you | Holding ground under attack |
| 6 | The Captain's Run | Sink the wreck captain before he runs from Gull Rock to the bar (L9) | A chase against a moving NPC |

Every job ends with "fly back to the Keeper and hail them": that is when the
Keeper moves the story on and opens the next job. **After each report, hail
the Keeper again** to take the next job; a banner reminds you.

Two things the arena does by itself: a carried ball fires itself after 12
seconds (fly over it again, or fire it ahead and follow it), and a dropped
flag belongs to your team, so you can't take it again: take the other one.
Once your team owns both flags, they go back to the galley after 10
seconds. To fire a ball you carry, press your gun key (Ctrl).

## Talking to the Keeper

You arrive as a spectator: press Esc, then a ship's number (1 to 8), to
enter a ship. Then fly up to the Keeper on the jetty. When you come near,
the Keeper says how
to talk: type `?talk`, or send the Keeper a private message (`:Keeper:hi`).
The Keeper answers in private messages with numbered options; answer with a
number, and `0` or `bye` to leave. Jobs you can't take yet are shown
`(locked)`. A game HUD that reads NPC dialogue shows the same thing in its
dialogue window. `?quest` lists your running quest and what it asks of you
now.

## Finding the places

The squares in brackets, such as (L10), are the squares of the grid the
radar and the map show: a letter for the column, a number for the row.
Every place is drawn on the map, not only named:

- **the jetty** (H11): two long walls at the west end, where you spawn
  beside the Keeper;
- **the storehouse** (I9) and **the galley** (I12): walled pens with a gate,
  north-east and south-east of the jetty, holding the ball and the flags;
- **the lamp house** (L10): a walled hut at the east end with a door on its
  west and east sides and the lamp inside, a square of goal tiles: a ball
  fired into it scores;
- **Gull Rock** (J9), **the channel shoal** (K12) and **the bar** (L9):
  rings of single rocks you can fly through.

## Install

From the repository root, with a zone in `myzone` (the first line writes
the bundled zone there; skip it for a zone you already have):

```sh
cargo run --release -p oss-server -- --init-zone myzone
mkdir -p myzone/packs/quest-line.npcs myzone/arenas/cove
cp -R examples/npc/quest-line/server myzone/packs/quest-line.npcs/
cp examples/npc/quest-line/arena.conf myzone/arenas/cove/arena.conf
cargo run -p oss-server --example make_quest_line_map -- myzone/arenas/cove/cove.lvl
printf 'npc\nrpg\n' >> myzone/conf/modules.conf
cargo run --release -p oss-server -- --zone myzone
```

On its first start the zone prints a zone password (it also keeps it in
`myzone/conf/passwd.conf` as `ZonePassword`). Log in to `127.0.0.1:5000`
with any name and that password, then type `?go cove`.

What each step is for:

- **The modules.** `npc` runs NPCs and quests (it needs `fake`, which the
  bundled zone loads) and `rpg` keeps players' levels and experience.
  Each goes on its own line of `conf/modules.conf`. The flag game that puts
  flags in the arena, `fg_wz`, is already loaded by the bundled zone; a
  zone made before it was (or not from `--init-zone`) adds `fg_wz` too.
- **`arena.conf`** includes `arenas/(default)/arena.conf`, so the arena has
  the usual ships, weapons, ball and flag settings, and then sets what the
  line needs: the map; `fg_wz` among the attached modules; a spawn on the
  jetty for every team; one ball in the storehouse; two flags in the galley
  that drop 15 seconds after they are taken (`FlagDropDelay = 1500`, in
  hundredths of a second) and go back to the galley when one team has held
  both on the map for 10 seconds; the pack; and the Keeper's spawn line.
- **The map** is generated rather than shipped. The generator writes the
  same bytes every time.

## What is here

```text
arena.conf                     the arena, to copy to arenas/cove/
server/places.toml             points and paths the quests use
server/npcs/keeper.npc.toml    the Keeper, who gives every job
server/npcs/wrecker.npc.toml   the wreckers of quests 4 and 5
server/npcs/captain.npc.toml   the captain of quest 6
server/quests/*.quest.toml     the six quests
README.md                      this file
```

The map's generator is `crates/oss-server/examples/make_quest_line_map.rs`.
Its regions are `dock`, `storehouse`, `galley`, `lamp_room`, `gull_rock`,
`channel_shoal` and `the_bar`; a pack's place names are checked against the
arena map's regions, and `places.toml` adds the points and paths inside
them: where the wreckers put in, the east door the Keeper bricks up and the
captain's run.

## How it is built

- **One way in.** Every quest starts from the Keeper's dialogue
  (`start_quest`) and is gated by `requires = "quest:<previous> = done"`;
  the Keeper's option for it shows `(locked)` until then.
- **Reporting back.** Each quest's last stage is a `talk` goal on the
  Keeper's first node, so hailing the Keeper ends it, and the Keeper's
  reply moves the story on.
- **Nothing shared.** The wreckers and the captain are spawned by the
  quest that needs them, with a `ref`, so each player gets their own foes.
  Their goals are `npc_death` on those refs, not `kill`: a `kill`
  counts only for the player who did the most damage, so another player
  finishing the captain would leave the goal open for ever, while
  `npc_death` counts whoever sank him. A quest that fails (the player goes
  down, or the captain gets away) despawns what it spawned, so the next try
  starts clean. A failed quest can be taken again.
- **Something in the way.** The wreckers chase and shoot; the raiders of
  quest 5 come in two waves; the captain runs a path (`patrol`, once) and
  the quest fails when he arrives (`npc_arrive`).
- **Bricks.** Quest 5 bricks up the lamp house's east door (`bricks` on a
  path place) and clears it when the hold is over (`clear_bricks`).

Only actions the server carries out are used: `spawn`, `despawn`,
`message`, `banner`, `bricks`, `clear_bricks` and `timer`.

## Known limits

- **Leaving mid-quest.** A player who leaves the arena fails their quest,
  but a pack has no hook for that, so the NPCs the quest spawned stay until
  someone sinks them; taking the quest again spawns fresh ones
  (subspace-foundation/oss-server#480).
- **Anyone's goal fills the lamp.** `ball_goal` names no player, so while
  someone's oil stage is open, a ball any player fires into the lamp
  completes it. `ball_carry` with `to` would name the carrier, but the
  engine tracks that only for a ball the quest spawns itself
  (subspace-foundation/oss-core#165).

## The test

`crates/oss-server/tests/example_quest_line.rs` installs a zone by the steps
above (the bundled zone, the modules, the pack, `arena.conf` and the map),
checks the README still lists exactly those steps, and plays the line on it
as a classic client: every quest is taken and reported through the Keeper's
dialogue, the ball and the flags are the arena's own, and after each quest
the next is offered and the ones after it are still refused. It also checks
the pack against its map with no problem at all, that the generator is
deterministic, that every place named is a region or a place and none sits
in a wall, that the grid squares in the texts are right, that the wreckers
shoot back and a death fails their quest cleanly, and that the captain runs
for the bar and escapes when left alone.
