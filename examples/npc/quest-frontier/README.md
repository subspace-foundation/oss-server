# Quest Frontier

An example NPC/quest pack for a single arena: the mining colony on the edge
of the map has been cut off, and one runner restores its supply line to the
Frontier. It is one arena, one generated map, and a quest line of six quests
that tell one story. Each quest unlocks the next and builds on what the one
before taught.

The story fits SubSpace: ships fly it, flags and balls are at home in the
arena, prizes and bricks are on the map, and the NPCs talk.

## The story

The Colony sits at the west edge of the field and the Frontier mines at the
east, joined by a single supply route that runs through three beacons and
past a depot. Raiders have cut the line and bricked up the gates. You are the
runner the Foreman sends to open it again, one task at a time.

Every place a quest names is drawn on the map: each beacon is a post beside
the road and the depot is a small building, so they are easy to find as you
fly.

| # | Quest | What you do | What it teaches |
|---|-------|-------------|-----------------|
| 1 | Report for Duty | Talk to the Foreman, then fly east to **Beacon One** | Starting a quest from dialogue; reading its goal; flying to a named place |
| 2 | The Supply Run | A hauler drone sets off from the Colony; follow it to the **Frontier** | Watching an NPC travel, and `npc_arrive` |
| 3 | Clear the Route | Sink two raiders on the road | Combat, and a `kill` goal with a count |
| 4 | Light the Beacons | Fly through **Beacon Two** and **Beacon Three** | A quest with two goals at once |
| 5 | Hold the Depot | Hold the **depot** for three seconds without being hit | Staying in a place, and the no-hit rule |
| 6 | Open the Frontier | Break the last raider and enter the **Frontier** | A quest-spawned foe, a closing stage, and the ending |

Every place a quest names — the Colony, the three Beacons, the depot and the
Frontier — is a labelled region on the map. The hauler's route is a path in
the pack.

## Files

```
server/
  places.toml        the hauler's route
  npcs/
    foreman.npc.toml the quest giver, with dialogue
    hauler.npc.toml  the supply drone
    raider.npc.toml  the raiders, and the final one
  quests/
    report.quest.toml   (1) Report for Duty
    supply.quest.toml   (2) The Supply Run
    clear.quest.toml    (3) Clear the Route
    beacons.quest.toml  (4) Light the Beacons
    hold.quest.toml     (5) Hold the Depot
    open.quest.toml     (6) Open the Frontier
```

## Install and play

1. Generate the map. From the repository root:

   ```text
   cargo run --example make_quest_frontier_map
   ```

   This writes `zone/arenas/frontier/frontier.lvl`.

2. Put the pack where the zone's `[Npc] Packs` looks for it, for example:

   ```text
   cp -R examples/npc/quest-frontier zone/packs/quest-frontier.npcs
   ```

   (the pack is the folder that holds `server/`; the `.npcs` suffix is the
   zone's convention for NPC packs).

3. Add an arena that runs it. A minimal `zone/arenas/frontier/arena.conf`:

   ```text
   [General]
   Map = frontier.lvl
   [Npc]
   Packs = packs/quest-frontier.npcs
   Spawn1 = foreman 7016 8200
   Spawn2 = raider 7700 8200
   Spawn3 = raider 8300 8200
   Spawn4 = raider 8900 8200
   ```

4. Fly in, talk to the Foreman, and pick "Report for duty." Each quest is
   locked until the one before it is done; the Foreman's list shows which is
   next. `?quest` lists what is running and what it asks of you now.

The map is deterministic: re-running the generator produces the same file
byte for byte.
