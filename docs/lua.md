# Lua server modules

A zone can run game modes and other arena logic as Lua modules, without
changing or rebuilding the server. The `lua` module hosts them, following
the [server API](https://github.com/subspace-foundation/subspace-extensions/blob/main/spec/lua-server-api.md)
and the [sandbox](https://github.com/subspace-foundation/subspace-extensions/blob/main/spec/lua-sandbox.md)
pages of the extension spec. The sandbox is oss-client's `oss-sandbox`
crate, which client packs also run in.

## Setting up

Each module is a folder holding a `main.lua`, plus any files under `scripts/`
for `require`:

```
lua/
  greeting/
    main.lua
```

Name the modules an arena runs in its configuration:

```ini
; arena.conf
[Lua]
Modules = greeting ctf:example.ctf-hud
```

`name:pack` ties a module to a client pack. Its `server.send` then reaches
the players who hold that pack, and the pack's `DATA` reaches the module's
`ext.data` handlers. A module that isn't tied to a pack sends nothing.

Optional zone-wide settings, with their defaults:

```ini
; global.conf
[Lua]
Directory = lua            ; where module folders live
StoreDirectory = data/lua  ; saved data, <StoreDirectory>/<arena>/<name>.json
```

and for an arena:

```ini
; arena.conf
[Lua]
HudPack = foundation.round-hud  ; the pack hud.* messages go to
```

Paths are relative to the zone directory. Saved data is kept only for
arena and module names made of letters, digits, `_` and `-` (up to 64
bytes); any other name runs without saved data.

## Running

- Modules start when their arena is created and stop when it is destroyed.
- When the arena's configuration changes, every module reloads from disk,
  new names start and removed names stop.
- A reload that fails to load keeps the version that was running.
- `?luareload [name]` reloads the arena's modules, or just the named one.
- `?luastatus` lists each module with its state and last error.

Both commands are for staff: a player needs the capability
`cmd_luareload` or `cmd_luastatus` (`privcmd_…` when sent privately), as for
every server command.

Each handler and timer call has an instruction and memory budget. A module
that overruns its budget three times within a minute is stopped until it is
reloaded. Other modules, and the zone itself, keep running. When a call
overruns, anything it asked the zone to do is dropped; its prints are kept.

Modules see public, team and frequency chat, but not private messages or
commands. They can deny ship and frequency changes through the
`ship_change.request` and `freq_change.request` events. The server asks those after its
own frequency rules, so a module can only narrow what the zone already
allows.

## Game modes

Since API 0.3.0 a module can run a game mode: it sees players' positions,
ships, flags and points, and can set teams and ships, warp, prize and
reset players, add points, run the arena's flags and balls, add commands and
read its own settings.

- Positions are in world pixels (a tile is 16 pixels); warps land on the
  tile that holds the point.
- `config.get(key)` reads the arena's configuration section named after the
  module, such as `[ctf]` for the module `ctf`.
- `command.add(name, help, fn)` adds `?name` in the module's arena. Like any
  server command, a player needs the capability `cmd_<name>` (or
  `privcmd_<name>`) to use it, so grant it in `groupdef.conf`, for example
  `cmd_join = 1` under `[default]`. A name the server already has, such as
  `go`, can't be added. A reload that drops a command removes it.
- `flags.take(count)` makes the module the arena's flag game in place of the
  one the configuration gives. Players may carry any number of flags. When the
  module stops, its flags are removed and the configured flag game returns.
- When a carrier is killed, the killer takes the flags, as the game's
  clients expect: the module hears `flag.drop` with reason `death` and then
  `flag.pickup` for the killer. For every other reason, the flag lands where
  the carrier was, as the spec says.
- `hud.*` sends the [game HUD](https://github.com/subspace-foundation/subspace-extensions/blob/main/spec/game-hud.md)
  messages to the arena's players who hold the HUD pack, named by
  `[Lua] HudPack` (default `foundation.round-hud`). Banners and points go
  at once. The state goes when it changes (at most 10 times a second), every
  5 seconds, and to a player who enters the arena or loads the pack, each
  time with a running clock as it stands then. It ends when its module stops
  or reloads, and the new version sets its own; a `hud.state` call in a
  `module.unload` handler is ignored. Banner and objective text must be
  UTF-8.
  Players without the pack see none of it, so a mode should also say what
  happens in arena messages.

## Example

[`examples/lua/flag-announcer`](../examples/lua/flag-announcer/README.md)
announces an arena's classic flag game (pickups, drops, carrier kills and
round wins) in arena messages and on the game HUD. The bundled zone's `ctf`
arena is set up for it, with its `[Lua]` lines commented out: write the zone
out with `--init-zone`, uncomment them, and run it with `--zone`.

## Tests

`crates/oss-server/tests/lua_vectors.rs` runs the spec's conformance vectors
for the server API, and `crates/oss-server/tests/gamehud_vectors.rs` those of
the game HUD messages. `crates/oss-server/tests/lua_zone.rs` runs modules in a
test zone.
