# flag-announcer

An example [Lua server module](../../../docs/lua.md) for an arena that runs
the classic flag game. The flag rules stay with the server: the arena's
`[Flag]` settings and its flag game module (`fg_wz`, the warzone game).
This module only watches the game and tells players about it:

- **Announcements** of flag pickups, drops, carrier kills and round wins.
  They go to everyone as arena messages, and as banners to players whose
  client holds the game HUD pack.
- **A game HUD**: the round number, a clock counting up from the round's
  start, the objective, and each team's round wins. When a team wins a
  round, its score shows a "+1".
- **Games of rounds**: with `WinsToEnd` set, the first team to win that
  many rounds wins the game. The HUD shows the game as over for 10 seconds,
  then a new game starts.

It is also the runtime's end-to-end benchmark. `tests/lua_zone.rs`
(`the_flag_announcer_tells_a_classic_flag_game`) runs this file over the
warzone flag game, with one client holding the pack and one classic client.

## Setting up

The bundled zone's `ctf` arena (`zone/arenas/ctf/arena.conf`) is set up for
it, with the `[Lua]` lines commented out. Lua modules are read from disk,
so write the zone out first:

```
oss-server --init-zone myzone   # the module lands in myzone/lua/flag-announcer
```

Uncomment the `[Lua]` and `[flag-announcer]` lines in
`myzone/arenas/ctf/arena.conf`, then run `oss-server --zone myzone`. To use
it in another arena, copy this folder into the zone's `lua/` folder and add:

```ini
[Lua]
Modules = flag-announcer
HudPack = foundation.round-hud
```

The HUD reaches players whose client holds the pack named by `HudPack`,
which the zone offers under `[Packs]` in `global.conf`. Players without it
still get every announcement as an arena message.

## Settings

From the arena's `[flag-announcer]` section, declared with their types in
`module.toml`, so the server checks them before the module runs: a value
it can't read (say `BannerSecs = 90`) falls back to the default, and
`?luastatus` shows a warning for it. Switches take `1`/`0`, `yes`/`no`,
`true`/`false` or `on`/`off`.

| Setting | Default | Meaning |
|---|---|---|
| `AnnouncePickup` | on | Announce flag pickups and carrier kills. |
| `AnnounceDrop` | on | Announce flag drops. A carrier's death is announced as the kill instead. |
| `AnnounceWin` | on | Announce round and game wins. |
| `ShowCarrier` | on | Name the carrier and the killer, rather than only their teams. |
| `BannerSecs` | 3 | How long a banner shows, in seconds (1–60). |
| `ScoreWins` | on | Show each team's round wins on the HUD (the 8 teams with the most). |
| `WinsToEnd` | 0 | Round wins that end the game (0–1000); 0 means it never ends. |

## How it sees a win

The server tells it: `flag.win` runs when a team wins the arena's flag
game. A staff flag reset is no win, and a flag game a module runs itself
decides its own wins, so neither is announced. While a finished game shows
its result (the 10 seconds after `WinsToEnd` is reached), round wins are
not counted by the announcer, though the flag game still rewards them.
