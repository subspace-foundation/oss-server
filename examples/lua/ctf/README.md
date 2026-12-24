# Capture the flag

A server Lua module (Lua server API 0.8.0, and 0.9.0 as it is): two teams, a flag each standing in
the team's base. Carry the other team's flag into your own base while your own flag is at home to
score a capture.

## How it plays

- **Flags.** The module runs the arena's flags (`flags.take(2)`): flag 0 is the first team's, at
  the centre of `BaseA`, and flag 1 the second team's, at the centre of `BaseB`. Players of other
  frequencies and spectators can't touch them.
- **Taking a flag.** Touching the other team's flag picks it up. Touching your own flag does
  nothing while it is at home, and sends it home when it has been dropped.
- **Dropping.** A carrier who changes ship or team, or leaves, drops the flag where they were. One
  who dies passes it to the killer, as the server does with flags; a killer from the flag's own team
  sends it straight home. A dropped flag goes home by itself after `ReturnSecs`, unless someone
  picks it up first.
- **Capturing.** A carrier of the other flag who is in their own base, while their own flag is at
  home, captures: their team scores one, the carrier gets `CapturePoints` flag points, and the flag
  goes home.
- **Winning.** The first team to `CapturesToWin` wins the round. When `RoundSecs` runs out, the
  team ahead wins; level captures are a draw. The flags leave the map for `OverSecs`, then the next
  round starts with both flags home and the score at 0 to 0.
- **Asking.** `?ctf` says the round, each team's captures and where each flag is, and the time
  left. Every announcement is an arena message, and a banner for players with a HUD pack;
  `hud.state` carries the round, the clock and the captures, and a marker follows each flag. A
  round's win banner carries the winner's freq, so a HUD pack can tell a win from a loss; a capture
  or a draw has none.

A reload or a stopped module ends its flag game: the server takes the flags off the map and out of
every carrier's hands.

## Settings

The `[ctf]` section of the arena's configuration (`module.toml` declares each):

| Key | Type | Default | What |
|---|---|---|---|
| `BaseA`, `BaseB` | region | required | Each team's base: where its flag stands and where it scores. |
| `TeamA`, `TeamB` | freq | 0, 1 | The two teams' frequencies. |
| `NameA`, `NameB` | text | Red, Blue | Their names in messages. |
| `CapturesToWin` | int 1–20 | 3 | Captures that win the round. |
| `RoundSecs` | int 10–3600 | 600 | The round's clock. |
| `ReturnSecs` | int 0–300 | 30 | How long a dropped flag waits before going home; 0, until someone touches it. |
| `CapturePoints` | int 0–10000 | 100 | Flag points for the capturing player. |
| `OverSecs` | int 1–60 | 10 | The pause between rounds. |

The module refuses to start, and its status says why, when a base names a region the map lacks,
both bases are the same region, or both teams are the same frequency.

## Bases an arena's owner draws

The bases are plain `region` settings, so they work with the map's own regions (the eLVL `REGN`
chunks). On a zone that lets an arena's owner set a bundle's `region` settings (Lua server API
0.9.0 with zone-link 0.5.0's owner features), an owner may draw a base as a rectangle of tiles: the
zone gives it to the module as the region `ctf:BaseA` (or `ctf:BaseB`), and the module uses it by
that name like any other. It never assumes a map's region names.

## Tests

`crates/oss-server/tests/lua_ctf.rs` runs the module in a zone on an invented map: picking up,
dropping and returning flags, captures and the win, the clock and a draw, a reload handing the flags
back, a base given as `ctf:BaseA`, and the settings that keep it from starting.

## Versions

- **0.2.3**: no change to the module. The Hub's Capture the flag bundle 0.2.3 says "bundle" in its
  README (website#368), and a bundle's version is its module's.
- **0.2.2**: the manifest names its HUD pack, `hud = "foundation.ctf-hud"`, so the round's HUD
  messages reach the CTF HUD its feature bundle ships. Before, with no `[Lua] HudPack` in the
  arena, they went to `foundation.round-hud`, and the CTF HUD drew nothing (oss-server#264).
- **0.2.1**: no change to the module. It pairs with the CTF HUD 1.1.2 (oss-client#358), which
  draws the layout picked for the arena, so the Hub's Capture the flag bundle can carry that HUD as
  0.2.1: a bundle's version is its module's.
- **0.2.0**: each round's win banner carries the winning team's freq, so a HUD pack colours it as
  that team's and can tell a win from a loss (oss-server#208).
- **0.1.0**: the first version.
