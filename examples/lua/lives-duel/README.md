# Lives duel

A server Lua module (Lua server API 0.9.0) and a [matchmaking](../../../docs/matchmaking.md) game
mode: a one against one where each player has a few lives, and the last one alive wins.

## How it plays

- **The match.** The module plays the match type `lives-duel` (`mm.play`). Matchmaking gathers the
  two players from a queue whose `Mode` is `lives-duel`, checks they are ready, and puts them on
  their teams and in ships; then the duel starts. A match must be two teams of one player in this
  arena, or it ends at once as a draw that isn't rated.
- **Spawns.** The first team's player starts at a random tile of `SpawnA`, the second's in `SpawnB`,
  and each comes back to their own spawn after every death.
- **Lives.** Each player has `Lives`. Every death in the match costs one, wherever it happens and
  whoever made it: a kill in your own spawn counts too. The module reports the lives to the zone
  (`mm.lives`), which shows them in `MATCH_STATE`, and on the HUD as the teams' scores.
- **Winning.** A player out of lives loses: the other wins, `mm.finish(winner, "decided")`.
- **Leaving.** A player who leaves the match has the queue's `ReturnSeconds` to come back with
  `?return`, keeping their lives. Once matchmaking opens their slot for a substitute, the other
  player wins by forfeit (`"forfeit"`).
- **The time limit.** When the queue's time limit runs out, the player with more lives wins; level
  lives is a draw (`"time_limit"`, rated either way).
- **Asking.** `?duel` gives both players' lives, or says the module is waiting for a match.

A reload (`?luareload`) or a stopped module ends a running duel as a draw that isn't rated, as
matchmaking does for any game mode; the next match plays as usual. Between matches the module does
nothing: there are no rounds outside a match.

## Settings

The `[lives-duel]` section of the arena's configuration (`module.toml` declares each):

| Key | Type | Default | What |
|---|---|---|---|
| `Lives` | int 1–9 | 3 | Each player's lives. |
| `SpawnA` | region | required | The first team's player's spawn. |
| `SpawnB` | region | required | The second team's player's spawn. |

The module does not start, and `?luastatus` says why, when the zone gives it no matchmaking (the
manifest asks for it with `uses = ["matchmaking"]`), when another module plays `lives-duel`, or when
a spawn names a region the map lacks.

A queue for it, in the zone's global configuration:

```ini
[Matchmaking]
Queues = duel-1v1

[Queue.duel-1v1]
Teams = 2
TeamSize = 1
Arena = 0
Mode = lives-duel
TimeLimitSeconds = 600
```

## Spawns an arena's owner draws

The spawns are plain `region` settings, so they work with the map's own regions (the eLVL `REGN`
chunks). An arena's owner may instead set one to a rectangle of tiles (`rect:x1,y1,x2,y2`, Lua server
API 0.9.0 with zone-link's owner features): the zone gives it to the module as the region
`lives-duel:SpawnA` (or `lives-duel:SpawnB`), and the module uses it by that name like any other. It
never assumes a map's region names.

## Tests

`crates/oss-server/tests/lua_lives_duel.rs` runs the module in a zone with matchmaking, on an
invented map: lives counting down and the win through `mm.finish`, a kill in your own spawn, a
leaver losing by forfeit and one who returns in time keeping their lives, the time limit with a
winner and a draw, a spawn given as an owner rectangle, a reload, and a zone without matchmaking.
