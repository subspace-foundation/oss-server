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

From the arena's `[flag-announcer]` section. Each one is a whole number; the
switches are 1 (on) or 0 (off).

| Setting | Default | Meaning |
|---|---|---|
| `AnnouncePickup` | 1 | Announce flag pickups and carrier kills. |
| `AnnounceDrop` | 1 | Announce flag drops. A carrier's death is announced as the kill instead. |
| `AnnounceWin` | 1 | Announce round and game wins. |
| `ShowCarrier` | 1 | Name the carrier and the killer, rather than only their teams. |
| `BannerSecs` | 3 | How long a banner shows, in seconds (1–60). |
| `ScoreWins` | 1 | Show each team's round wins on the HUD (the 8 teams with the most). |
| `WinsToEnd` | 0 | Round wins that end the game; 0 means it never ends. |

## How it sees a win

Version 0.3.0 of the server API doesn't tell modules when a team wins the
flag game; that comes with `flag.win` in 0.4.0. Until then the module looks
at the flags ten times a second. When every flag in play is on the map and
owned by one team, and then none is owned by that team and none is carried,
the flag game has reset them for that team's win. Flags that respawn after a
win are neutral, so the win is seen even if they come back before the next
look. A `FlagCount` range works too: slots not in play are left out.

Two limits until `flag.win`: the arena's `Flag:WinDelay` must be longer than
a tenth of a second (its default is two seconds), and a staff flag reset
while one team owns every flag counts as that team's win.
