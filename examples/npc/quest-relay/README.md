# quest-relay

An example NPC/quest pack for the oss-server quest host: one arena, one
generated map, and a line of seven quests that tell one story. It shows what
the quest host can do today — quests that start from dialogue, unlock each
other, and progress through places, balls, flags, kills, gates and a timed
race — using only the triggers and actions the server runs (see
`crates/oss-server/tests/npc_quest.rs`).

## The story

The Belt Relay carried navigation signals across a quiet asteroid field, from
the Cradle out to the rim, until the network went dark. Controller Nyx, at the
Cradle, needs a pilot to re-light it station by station before the lanes close
for good. A rival pilot, Rive, is already warmed up and wants the run. When
the last relay is lit, the Belt glows again from the Cradle to the rim.

Each quest unlocks the next and uses what the one before it taught:

1. **First Light** (`light-alpha`) — fly to Relay Alpha and come within its
   ring. Teaches flying to a named place and reading the quest tracker.
2. **Carry the Signal** (`signal-run`) — pick up the signal ball at the depot.
   Teaches balls: the signal is a ball you carry.
3. **Relay the Flag** (`flag-relay`) — take the signal flag, then plant it on
   Relay Beta. Teaches flags and a two-stage quest.
4. **Clear the Belt** (`clear-the-belt`) — sink two scrap drones drifting
   across the lane. Teaches combat.
5. **Thread the Needle** (`thread-the-needle`) — pass through gates A, B and C
   in order. Teaches the gate route through the field.
6. **Race Rive** (`race-rive`) — beat the clock to the finish line before the
   time limit runs out. Teaches timed runs.
7. **Relight the Belt** (`relight-all`) — re-light Relay Gamma, then Relay
   Delta, to close the belt. Brings it all together in a two-stage finish.

## Install and play

1. Make the map. From the repository root:

   ```text
   cargo run --example make_quest_relay_map
   ```

   This writes `zone/arenas/quest-relay/quest-relay.lvl`.

2. Put the pack where the server reads it. Copy `examples/npc/quest-relay/`
   into the zone's `packs/` directory as `relay.npcs` (so it holds
   `server/`):

   ```text
   cp -R examples/npc/quest-relay packs/relay.npcs
   ```

3. Add an arena to the zone that uses the map and the pack, with the
   Controller at the Cradle:

   ```ini
   [General]
   Map = quest-relay.lvl

   [Npc]
   Packs = packs/relay.npcs
   Spawn1 = operator 1024 8192
   ```

4. The signal ball and flag come from the arena, not the pack (the server does
   not run the quests' `spawn_ball`/`spawn_flag` yet). Add them to the arena's
   config, for example a ball at the depot:

   ```ini
   [Soccer]
   BallCount = 1
   SpawnX = 224
   SpawnY = 512
   SpawnRadius = 2

   [Flag]
   FlagCount = 1
   ```

5. Fly to the Cradle and talk to Controller Nyx. Each option starts the next
   quest; later quests are locked until their predecessor is done.

Every place the quests use is a named region on the generated map and a name
in `server/places.toml`, and the map is produced deterministically by
`crates/oss-server/examples/make_quest_relay_map.rs`.
