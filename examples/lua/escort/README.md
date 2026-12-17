# Escort

An example game mode for the server's [Lua modules](../../../docs/lua.md),
written against lua-server-api 0.8.0 and drawn by the game HUD pack
`foundation.escort-hud`. It runs on its own, round after round, or as a
[matchmaking](../../../docs/matchmaking.md) game mode (below).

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
  checkpoint reached in overtime puts time back on the clock. Overtime has no
  upper limit: it lasts as long as attackers keep coming back to the beacon.
- **Waiting for players.** While either side has no one in a ship, the
  round waits: the clock stops, the beacon stays where it is, and no one
  wins. It goes on when both sides have a player again.
- **Between rounds.** The winners get `WinPoints` each and a round win on the
  scoreboard. After `OverSecs` the next round starts.

The round goes through four phases: setup, playing, overtime and over. The
HUD shows setup as warm-up, and overtime as play with no clock. `?luareload`
starts the game afresh at round 1.

## Spawns

A player who comes into play (entering in a ship, leaving spectator mode,
after a death, or changing ship or team) is moved to a random tile of their
side's active spawn region:

- Attackers spawn in the first stage of `AttackerSpawns`, and move on to the
  next stage every `AttackerAdvance` checkpoints.
- Defenders spawn in the first stage of `DefenderSpawns` and move on one stage
  at every checkpoint.

A stage may list several regions; one is picked at random each time.
Neither side goes past its last stage.

At the start of a round every player in a ship is reset and moved to their
first spawn, three players every 100 ms. That is 60 of the 100 actions a
second a module may take, leaving room for the HUD and for respawns; a
player the limit still turns away is tried again a moment later. In a big
arena this takes a few seconds, and the setup doesn't end before everyone
has been moved, however short `SetupSecs` is.

## Matchmaking

In a zone that runs `matchmaking`, Escort can be a game mode: set
`MatchType` in its arena, and it plays that match type through `mm.play`, so
a queue whose `Mode` names it makes Escort rounds for its matches. It is
empty by default, so loading matchmaking for other queues changes nothing
here. Give the queue an arena of its own, and let it hold one match at a
time: with the queue's `FreqBase` at 100, `Team:MaxFrequency = 102` leaves
room for one match's two frequencies, and the next match waits.

```ini
; global.conf
[Matchmaking]
Queues = escort-5v5

[Queue.escort-5v5]
Teams = 2
TeamSize = 5
Arena = escort
Mode = escort
TimeLimitSeconds = 900
FreqBase = 100

; arenas/escort/arena.conf
[escort]
MatchType = escort

[Team]
MaxFrequency = 102
```

- Between matches Escort waits: no round runs, and `?escort` says so.
- A match is one round on the match's teams: the first team escorts, the
  second holds. Matchmaking has put everyone on their team and in a ship;
  the round starts with its setup as usual. `SwapSides` and `TeamA`/`TeamB`
  don't apply.
- Each checkpoint reached is the attackers' match score.
- The round's winner ends the match with `mm.finish`, so a rated queue
  rates it. It is the round's first action, and if the action quota turns
  it away it is tried again every step until it is taken. If the queue's
  time limit runs out first, the defenders win it, as `time_limit`.
- The HUD's scores are the two sides' round wins, by their match
  frequencies.
- A match the zone ends (a forfeit, staff cancelling it) stops the round.
- A match Escort can't play ends at once, unrated: one in another arena, one
  with other than two teams, or a second match while a round is played.
- A match type is zone-wide, so in a second arena running Escort, or with
  `MatchType` empty, rounds run on their own as without matchmaking.

## Commands

- `?escort`: the round, who attacks, checkpoints reached, how far along the
  beacon is, and the time left.
- `?escortrestart`: starts the round again, the sides as they were. After a
  round is won, it starts the next round at once instead. It is
  meant for staff: grant `cmd_escortrestart` only to staff groups in
  `groupdef.conf`, and `cmd_escort` to everyone.

## What players see

With the HUD pack, players see the beacon on the map (marker 0) in its state
(idle, moving, held or going back), a waypoint at each checkpoint still
ahead (markers 1 and up), a progress bar with the checkpoints, the number of
attackers with the beacon, the clock, the round wins, and banners.

Every announcement also goes out as an arena message, with a sound for
classic clients (`SoundCheckpoint`, `SoundAlert` and `SoundWin`; which sound
each number plays is the client's). Classic clients see the beacon as a flag
in the attackers' colour (`CartAsFlag`, on by default): the module takes one
of the arena's flags and moves it to the beacon about once a second, and no
one can pick it up. If another module runs the arena's flags, there is no
flag, and the module says so in its log. Whichever module takes the arena's
flags first keeps them, and an arena's modules start in the order of their
names, not the order `[Lua] Modules` lists them in. So in an arena that also
runs a Lua flag game, set `CartAsFlag = 0`: then the flag game has the flags
whatever its name.

## Setting it up

Every setting is in `module.toml`, typed, with a label and a help line.
Those without a default must be given in the arena's `[escort]` section: the
route, the checkpoints, and the two sides' spawns, which name regions of the
arena's map. The bundled zone's `escort` arena is set up for its own map
(`zone/arenas/escort`): write the zone out with `oss-server --init-zone
<dir>`, uncomment the `[Lua]` lines in `arenas/escort/arena.conf`, and run it
with `oss-server --zone <dir>`.

`crates/oss-server/tests/lua_escort.rs` plays rounds of it with test players.

## Versions

- **0.5.0**: classic clients see the beacon as a flag (`CartAsFlag`, on by default;
  oss-server#109).
- **0.4.0**: no change to the module. It pairs with the Escort HUD 1.1.0 and its three layouts
  (oss-client#356), so the Hub's Escort bundle can carry that HUD as 0.4.0: a bundle's version is
  its module's.
- **0.3.0**: the module's code is 0.2.0's. An arena's owner may now set the route, its checkpoints
  and both sides' spawns, each spawn stage made of regions or rectangles on the map (oss-server#237),
  when a feature bundle names them in its `[owner]` table.
- **0.2.0**: matchmaking: with a match type set, the arena plays queued, rated matches, one round
  per match (oss-server#170).
- **0.1.0**: the first version.
