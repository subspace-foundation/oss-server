# Escort

An example game mode for the server's [Lua modules](../../../docs/lua.md),
written against lua-server-api 0.4.0 and drawn by the game HUD pack
`foundation.escort-hud`.

One team escorts a **beacon** along a fixed route; the other team holds it
off. The beacon only moves while attackers stay with it, so the round is a
running fight around a slow-moving point.

## Rules

- **Sides.** Two teams play: the attackers escort, the defenders hold. With
  `SwapSides` on, they change roles every round.
- **Setup.** Each round starts with a short setup (`SetupSecs`): everyone is
  put back at their side's spawn and the beacon waits at the start of the
  route.
- **Moving the beacon.** While at least one living attacker is within
  `PushRadius` pixels of the beacon and no defender is, the beacon moves
  along the route at `Speed` pixels a second. Each attacker beyond the first
  adds `PusherBonus` of that speed, counting at most `MaxPushers` attackers.
- **Holding it.** While a defender is within the radius too, the beacon is
  held and doesn't move, however many attackers there are.
- **Going back.** Once no attacker has been with the beacon for
  `RollbackDelaySecs`, it starts back along the route at `RollbackSpeed`. It
  never goes back past the last checkpoint reached.
- **Checkpoints.** The route has checkpoints (`Checkpoints`); its end is
  always the last one. Reaching one adds `CheckpointSecs` to the clock, gives
  `CheckpointPoints` to each attacker with the beacon, and moves the spawns
  forward (below).
- **Winning.** The attackers win when the beacon reaches the end of the
  route. The defenders win when the clock runs out.
- **Overtime.** If the clock runs out while an attacker is with the beacon
  and `Overtime` is on, the round goes on. Overtime ends, and the defenders
  win, once no attacker has been with the beacon for `OvertimeGraceSecs`. A
  checkpoint reached in overtime puts time back on the clock.
- **Between rounds.** The winners get `WinPoints` each and a round win on the
  scoreboard. After `OverSecs` the next round starts.

The round goes through four phases: setup, playing, overtime and over. The
HUD shows setup as warm-up, and overtime as play with no clock.

## Spawns

A player who comes into play (entering in a ship, leaving spectator mode, or
after a death) is moved to a random tile of their side's active spawn region:

- Attackers spawn in the first stage of `AttackerSpawns`, and move on to the
  next stage every `AttackerAdvance` checkpoints.
- Defenders spawn in the first stage of `DefenderSpawns` and move on one stage
  at every checkpoint.

A stage may list several regions; one is picked at random each time.
Neither side goes past its last stage.

## Commands

- `?escort`: the round, who attacks, checkpoints reached, how far along the
  beacon is, and the time left.
- `?escortrestart`: starts the round again, the sides as they were. It is
  meant for staff: grant `cmd_escortrestart` only to staff groups in
  `groupdef.conf`, and `cmd_escort` to everyone.

## What players see

With the HUD pack, players see the beacon on the map (marker 0) in its state
(idle, moving, held or going back), a waypoint at each checkpoint still
ahead (markers 1 and up), a progress bar with the checkpoints, the number of
attackers with the beacon, the clock, the round wins, and banners.

Every announcement also goes out as an arena message, with a sound for
classic clients (`SoundCheckpoint`, `SoundAlert` and `SoundWin`; which sound
each number plays is the client's). Classic clients don't see the beacon
itself.

## Setting it up

Every setting is in `module.toml`, typed, with a label and a help line.
Those without a default must be given in the arena's `[escort]` section: the
route, the checkpoints, and the two sides' spawns, which name regions of the
arena's map. The bundled zone's `escort` arena is set up for its own map
(`zone/arenas/escort`): write the zone out with `oss-server --init-zone
<dir>`, uncomment the `[Lua]` lines in `arenas/escort/arena.conf`, and run it
with `oss-server --zone <dir>`.

`crates/oss-server/tests/lua_escort.rs` plays rounds of it with test players.
