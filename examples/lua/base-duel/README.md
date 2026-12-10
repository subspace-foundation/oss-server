# Base duel

A server Lua module (Lua server API 0.9.0): two teams, each starting in its own base. A team wins
the round when one of its pilots breaks into the other team's base and reaches its win point, or,
with respawn off, when the other team has no pilot left.

## How it plays

- **Rounds.** When both teams have a pilot in a ship, a countdown of `CountdownSecs` puts every
  pilot at a random tile of their team's spawn. Then the round starts: everyone goes back to their
  spawn with a fresh ship, and the clock runs `RoundSecs`.
- **Win point.** Each team has one, at or near the other team's start: `GoalA` for the first team,
  `GoalB` for the second. With `WinBy` `touch`, a pilot of the team anywhere in it wins the round.
  With `WinBy` `flag`, the module runs the arena's flags (`flags.take(2)`): a flag of the defending
  team stands at the centre of each win point, and an attacking pilot touching it wins the round.
  Nobody picks up a flag.
- **Respawn.** On, dead pilots come back at their own spawn and only a win point ends a round. Off,
  a dead pilot sits out the rest of the round as a spectator, and a team with no pilot left loses
  it (both at once is a draw). The sitters-out come back in their ship and on their team when the
  round ends.
- **Time.** When `RoundSecs` runs out, `TimeUp` `draw` makes the round a draw, and `ground` gives it
  to the team with a pilot closest to its win point (level is a draw).
- **Match.** The first team to `WinsNeeded` rounds wins the match, and the next round starts the
  score again from 0 to 0. Rounds are `OverSecs` apart.
- **Asking.** `?baseduel` says the round, the score, the pilots left on each side with respawn off,
  and the time left. Every announcement is an arena message and a banner for players with a HUD
  pack: a round's or the match's win banner carries the winner's freq, so a HUD pack can tell a win
  from a loss. `hud.state` carries the round, the clock, the round wins and, with respawn off, how
  many pilots each side has left; a marker shows each win point.

## Settings

The `[base-duel]` section of the arena's configuration (`module.toml` declares each):

| Key | Type | Default | What |
|---|---|---|---|
| `SpawnA`, `SpawnB` | region | required | Where each team starts, and comes back with respawn on. |
| `GoalA`, `GoalB` | region | the other team's spawn as an owner draws it | Each team's win point. |
| `WinBy` | choice `touch`, `flag` | touch | Reaching a win point is being in it, or touching the flag at its centre. |
| `TeamA`, `TeamB` | freq | 0, 1 | The two teams' frequencies. |
| `NameA`, `NameB` | text | Red, Blue | Their names in messages. |
| `Respawn` | bool | on | Whether dead pilots come back in the same round. |
| `WinsNeeded` | int 1–9 | 2 | Round wins that win the match (2 is best of three). |
| `RoundSecs` | int 30–3600 | 300 | The round's clock. |
| `TimeUp` | choice `draw`, `ground` | draw | What a round that runs out of time is. |
| `CountdownSecs` | int 1–30 | 5 | The wait at the spawns before a round. |
| `OverSecs` | int 1–60 | 8 | The pause between rounds. |

The module refuses to start, and its status says why, when a spawn or win point names a region the
map lacks, the two spawns or the two win points are the same region, a team's win point is its own
spawn, or both teams are the same frequency; with `WinBy` `flag`, also when another module runs the
arena's flags.

## Spawns and win points on the map

All four are plain `region` settings, so each can be any of:

- **A map region**, an eLVL `REGN` chunk of the arena's map: a base drawn in a map editor, a safe
  zone kept as a region, or a flag spot. The map editor's game labels are such regions.
- **A rectangle an arena's owner draws.** On a zone that lets an arena's owner set a feature's
  `region` settings (Lua server API 0.9.0 with zone-link 0.5.0's owner features), the zone gives
  the module the rectangle as the region `base-duel:SpawnA` (and so on for each key), which it uses
  by that name like any other.
- **A tile by its coordinates**, as a one-tile rectangle or a one-tile region (a flag spot is one).
  With `WinBy` `flag`, a flag spot's tile is where the defending team's flag stands, so a map's own
  flag tiles make the win points.

The win points default to `base-duel:SpawnB` and `base-duel:SpawnA`: the other team's spawn, when an
owner drew the spawns. On a map whose spawns are its own regions, set `GoalA` and `GoalB` too. The
module never assumes a map's region names.

## Tests

`crates/oss-server/tests/lua_base_duel.rs` runs the module in a zone on an invented map: the
countdown and the spawns, a win point reached by touch, by a one-tile point and by the flag, the
default win point from an owner's spawn, eliminations with respawn off and on, the match, the clock,
and the settings that keep it from starting.

## Versions

- **0.1.0**: the first version (oss-server#241).
