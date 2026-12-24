# Hold the base

A server Lua module (Lua server API 0.8.0, and 0.9.0 as it is): every team fights over one base,
and a team scores for each second its ships alone are in it.

## How it plays

- **Teams.** A team is a frequency; any number of them can play. Spectators and dead ships don't
  count.
- **Holding.** Once a second the module looks at the ships alive in `Base`. When they are all of
  one team, that team holds the base and the second counts for it. When ships of two or more teams
  are there, the base is **contested**, and when no ship is, it is **empty**: either way the second
  counts for nobody. A team's seconds add up over the round; they need not be in one stretch.
- **Winning.** The first team to `HoldSecs` seconds wins the round. When `RoundSecs` runs out, the
  team that held the base longest wins; level teams, or a round nobody held, are a draw. After
  `OverSecs` the next round starts with every team at 0.
- **Asking.** `?hold` says the round, each team's seconds, who has the base now and the time left.
  The module announces each new holder and each time the base becomes contested, as an arena
  message and a banner for players with a HUD pack; `hud.state` carries the round, the clock and
  the seconds of up to 8 teams, the longest holders first.
- **For HUD packs.** Marker 0 is the base: a `zone` marker at the centre of `Base`'s bounding box,
  its radius half the box's larger side, set at each round's start and on each change: held is
  `moving` with the holder's freq, contested is `contested`, and empty is `idle` with no freq. A
  round's win banner carries the winner's freq; a draw's has none.

A reload (`?luareload`) starts the game afresh at round 1.

## Settings

The `[hold-base]` section of the arena's configuration (`module.toml` declares each):

| Key | Type | Default | What |
|---|---|---|---|
| `Base` | region | required | The base the teams fight over. |
| `HoldSecs` | int 5–3600 | 120 | Seconds of holding that win the round. |
| `RoundSecs` | int 10–3600 | 600 | The round's clock. |
| `OverSecs` | int 1–60 | 10 | The pause between rounds. |

The module does not start, and `?luastatus` says why, when `Base` names a region the map lacks.

## A base an arena's owner draws

The base is a plain `region` setting, so it works with the map's own regions (the eLVL `REGN`
chunks). On a zone that lets an arena's owner set a bundle's `region` settings (Lua server API
0.9.0 with zone-link 0.5.0's owner features), an owner may draw the base as a rectangle of tiles:
the zone gives it to the module as the region `hold-base:Base`, and the module uses it by that name
like any other. It never assumes a map's region names.

## Tests

`crates/oss-server/tests/lua_hold_base.rs` runs the module in a zone on an invented map: a sole
holder scoring, a contested and an empty base scoring nothing, dead ships and spectators not
counting, the win, the clock with its leader and its draw, a reload starting afresh, a base given as
`hold-base:Base`, and a base the map lacks keeping it from starting.

## Versions

- **0.2.2**: no change to the module. The Hub's Hold the base bundle 0.2.2 says "bundle" in its
  README (website#368), and a bundle's version is its module's.
- **0.2.1**: the manifest names its HUD pack, `hud = "foundation.hold-base-hud"`, so the round's
  HUD messages reach the Hold Base HUD its feature bundle ships. Before, with no `[Lua] HudPack` in
  the arena, they went to `foundation.round-hud`, and the Hold Base HUD drew nothing
  (oss-server#264).
- **0.2.0**: no change to the module. It pairs with the Hold Base HUD 1.1.0 and its three layouts
  (oss-client#357), so the Hub's Hold the base bundle can carry that HUD as 0.2.0: a bundle's
  version is its module's.
- **0.1.0**: the first version.
