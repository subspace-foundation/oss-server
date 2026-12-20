# Quest line

An example NPC pack: one arena, one map, and six quests that tell one story
in order. It needs no Lua module and no HUD pack — a classic client plays
the whole line in private messages.

## What is here

```text
server/npcs/keeper.npc.toml    the Keeper, who offers the line
server/npcs/wrecker.npc.toml   the foe the last quest spawns
server/quests/*.quest.toml     the six quests, in the order they run
README.md                      this file
```

The map is not here. It is generated (below), so the pack ships as text.

## The line

Each quest is offered by the Keeper, and each but the first is gated on the
one before it: its option stays locked until that quest is done, and the
quest refuses to start by `requires` until then. The order is therefore kept
twice over, and a player who tries ahead sees the option locked and, when a
start is dealt from elsewhere, is told the requirements are not met.

1. **The Dark Beacon** — go down to the lamp room and see what is wrong.
   Its goal is an `enter` of the map's `lamp_room` region.
2. **Oil for the Flame** — take up an oil drum from the store: a
   `ball_carry`.
3. **The Colour Mounted** — take the cove's colour down from the mast: a
   `flag_pickup`.
4. **The Channel Marked** — plant the colour on the shoal that bars the
   channel: a `flag_drop` at the `channel_shoal` region.
5. **A Prize from the Deep** — raise the colour that came up from the deep:
   a `prize` of kind `thor`.
6. **Wreckers at the Bar** — the quest spawns its own foe at `the_bar` and
   asks for that foe's kill, matched by `ref` rather than by pack id.

Each is started by a `signal` named after itself, so a module, a script or a
staff command can start any of them without going through the Keeper.

The pack uses only the actions the server carries out for quests: `spawn`,
`message`. `bricks`, `clear_bricks`, `lvz`, `npc_state`, `npc_path` and
`npc_attitude` are logged as not carried out by this zone yet, and nothing
here depends on them.

## The map

`crates/oss-server/examples/make_quest_line_map.rs` generates Harrow Cove: a
walled cove in the middle of the grid, with eight blocks of two-by-two cover
and seven named eLVL regions. Run it from the repository root:

```text
cargo run --example make_quest_line_map
```

It writes `examples/npc/quest-line/quest-line.lvl`, and the same bytes every
time. The regions are `dock`, `galley`, `storehouse`, `gull_rock`,
`lamp_room`, `channel_shoal` and `the_bar`. A pack's place names are checked
against the arena map's regions, so those regions are the pack's places and
it needs no `places.toml`; a place is a region's centre, in pixels.

## Setting it up

Copy `server/` into `packs/quest-line.npcs/` in your zone, generate the map
above and put it in the zone as `maps/cove.lvl`, then in the arena's
`arena.conf`:

```ini
[General]
Map = cove.lvl

[Npc]
Packs = packs/quest-line.npcs
Spawn1 = keeper 6400 8192
```

Coordinates are pixels: 6400, 8192 is tile 400, 512, inside the cove's
`dock`, and within the Keeper's talk range of where players come alongside.
The pack declares no settings, so the arena needs nothing beyond `Packs`.

Run the zone with `oss-server --zone <dir>`, log in, and talk to the Keeper.

## The test

`crates/oss-server/tests/example_quest_line.rs` builds the map in memory,
runs a zone on the pack as it ships, and plays the line through: the pack is
put through the npc checker with no problem at all, errors or warnings; the
Keeper's options 2 to 6 are shown locked and do nothing when picked; the
engine refuses each of those quests while the one before it is undone; and
all six are then completed in order, the last by the kill of the foe it
spawned.