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

## Tests

`crates/oss-server/tests/lua_vectors.rs` runs the spec's conformance vectors
for the server API. `crates/oss-server/tests/lua_zone.rs` runs modules in a
test zone.
