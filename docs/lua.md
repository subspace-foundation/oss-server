# Lua server modules

A zone can run game modes and other arena logic as Lua modules, without
changing or rebuilding the server. The `lua` module hosts them, following
the [server API](https://github.com/subspace-foundation/subspace-extensions/blob/main/spec/lua-server-api.md)
and the [sandbox](https://github.com/subspace-foundation/subspace-extensions/blob/main/spec/lua-sandbox.md)
pages of the extension spec. The sandbox is oss-client's `oss-sandbox`
crate, which client packs also run in.

## Setting up

Each module is a folder holding a `main.lua`, plus any files under `scripts/`
for `require`, and optionally a manifest, `module.toml` (see
[Settings](#settings)):

```
lua/
  greeting/
    main.lua
    module.toml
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
HudPack = foundation.round-hud  ; the pack hud.* messages go to, for every module
WithholdMatchmaking =           ; modules that get no mm; unset: none (see Matchmaking modes)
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
- `?luastatus` lists each module with its state, its last error and its
  settings' warnings, then the arena's owner scripts with their state and
  last error ([Stopping them](arenaown.md#stopping-them)).

Both commands are for staff: a player needs the capability
`cmd_luareload` or `cmd_luastatus` (`privcmd_…` when sent privately), as for
every server command.

Each handler and timer call has an instruction and memory budget: about
100 000 instructions a call, 1 000 000 a second across a module's calls, and
8 MiB of Lua data. The budgets count work, not time, so a module gets the same
room on a busy or slow machine as on a quiet one. Wall-clock time is only a
backstop for a module that holds the zone's thread far longer than any healthy
one does: a call may take 50 ms, and a second's calls 200 ms. A module's
main chunk, run when it is loaded or reloaded, may take 1 s, since it does
one-off setup and the zone may be busy when an arena starts it; it doesn't
count toward the second's 200 ms. A main chunk that runs past that fails the
load. A module that overruns its budget three times within a minute is
stopped until it is reloaded. Other modules, and the zone itself, keep running. When a call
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
- Since API 0.6.0 every player table (in events, `server.players()` and
  `server.player(pid)`) has `bot`: `true` for a fake player the zone drives,
  `false` for a client. A mode that rewards kills or counts players can
  leave bots out.
- `config.get(key)` reads the arena's configuration section named after the
  module, such as `[ctf]` for the module `ctf`.
- `command.add(name, help, fn)` adds `?name` in the module's arena. Like any
  server command, a player needs the capability `cmd_<name>` (or
  `privcmd_<name>`) to use it, so grant it in `groupdef.conf`, for example
  `cmd_join = 1` under `[default]`. A name the server already has, such as
  `go`, can't be added. A reload that drops a command removes it.
- Staff levels (lua-server-api 0.13.0 "Staff levels"; the manifest `api`
  stays 0.9.0, since this server has only part of 0.10.0's NPCs, see
  [NPCs and progress](#npcs-and-progress)):
  - `player.level(pid)` is the player's staff level in the module's arena,
    `"default"`, `"mod"`, `"smod"` or `"sysop"`: the highest level among the
    groups that count for their capabilities there, as the game counts them:
    - their zone-wide group;
    - the staff list's group for the arena's base name (`[duel]` covers
      `duel2`; public arenas take `[(public)]`);
    - the group the `active` record of the arena, or of its base name, gives
      them: `arenaowner` (ranked `smod`) for its owner and `arenacomod`
      (ranked `mod`) for a co-mod, so a record covers its numbered copies;
    - or, after `?grplogin` or `?setgroup -t`, that session group alone,
      which replaces all the others until it ends.

    The record's place also counts on its own: its owner is at least
    `smod` and a co-mod at least `mod`, under a session group too.

    `mod`, `smod` and `sysop` rank as named. A zone's own group ranks by its
    `higher_than_*` capabilities, as zone-link's `my_rights` ranks it.
  - `player.has(pid, cap)` is `true` when any of those groups has `cap` in
    `groupdef.conf`, or the record grants it (the eight smod arena
    capabilities to the owner, the three mod ones to a co-mod, whatever the
    group definitions say). This is the game's own capability check, so
    the grant goes with the player, not a group: it holds under a session
    group, and `?rmgroup` on an owner or co-mod drops the record's group
    but not its grant, which lasts while the record makes them owner or
    co-mod. `zonelink_zone`, `zonelink_link`, `zonelink_features` and
    `zonelink_arenas` count only from the zone-wide (or session) group.
  - Both answer `nil` for a pid not in the arena.
  - A player who logged in without a password the zone knows is in the
    `default` group alone: `default` level, with the `[default]` group's
    capabilities.
  - `command.add(name, help, fn, level)` with a level of `"mod"`, `"smod"` or
    `"sysop"` runs `fn` only for players at that level or above. Others are
    answered as for a server command they may not run (with nothing).
    Command discovery lists the command, and `?help name` describes it, only
    to players at the level. The player still needs `cmd_<name>` as well.
    Adding the name again replaces its level, and leaving the level out sets
    it back to every player.
- `flags.take(count)` makes the module the arena's flag game in place of the
  one the configuration gives. Players may carry any number of flags. When the
  module stops, its flags are removed and the configured flag game returns.
- When a carrier is killed, the killer takes the flags, as the game's
  clients expect: the module hears `flag.drop` with reason `death` and then
  `flag.pickup` for the killer. For every other reason, the flag lands where
  the carrier was, as the spec says.
- `hud.*` sends the [game HUD](https://github.com/subspace-foundation/subspace-extensions/blob/main/spec/game-hud.md)
  messages to the arena's players who hold the module's HUD pack: the one
  `[Lua] HudPack` names, for every module in the arena; else the one the
  module's manifest names (`hud = "..."` in `module.toml`); else the pack
  of the feature bundle installed to run the module in that arena (one
  installed in the arena before one installed zone-wide); else
  `foundation.round-hud`. Each module's messages go to its own HUD pack, so
  in an arena where two modules name different packs, each pack's holders
  get only that module's state, banners, points, markers and track. Two
  modules with the same pack share its feed. Banners and points go
  at once. The state goes when it changes (at most 10 times a second), every
  5 seconds, and to a player who enters the arena or loads the pack, each
  time with a running clock as it stands then. It ends when its module stops
  or reloads, and the new version sets its own; a `hud.state` call in a
  `module.unload` handler is ignored. Banner and objective text must be
  UTF-8.
  Since API 0.4.0 `hud.marker` and `hud.track` set up to 16 markers (an
  object, a zone or a waypoint on the map) and a progress track with stops.
  Each marker and the track go when they change, at most 10 times a second
  (the latest value replacing one not yet sent), and to a player who enters
  the arena or loads the pack. They go when their module stops or reloads;
  calls in a `module.unload` handler are ignored. The markers are the HUD
  pack's in the arena, not each module's: two modules with the same pack
  setting the same id share it, and it shows (and goes with) whichever set
  it last. The same holds for the state.
  Players without the pack see none of it, so a mode should also say what
  happens in arena messages.
- The game HUD's 0.3.0 messages (units, hits, telegraphs, experience,
  loot, dialogue, quests and titles) come from native modules, through the
  Rust API in `oss_server::lua::hud` (`unit_set`, `hit`, `dialog`, `quest`
  and the rest), which the `lua` module runs. They go only to a player
  holding a pack whose manifest declares `game_hud = "0.3.0"` or a later
  0.x version: the arena's `[Lua] HudPack` if it does, else the first such
  pack they hold. A `boss` or `quest` banner shows as `info` on an older
  pack. A player's `DIALOG_PICK` goes to the handler a module registers
  with `hud::on_dialog_pick`, at most 5 a second, and only for an option
  the dialogue node last sent them offered enabled (or an open, or a close
  of that node); other picks are dropped without an answer.

## Matchmaking modes

Since API 0.8.0 a module can be a [matchmaking](matchmaking.md) game mode: a
queue's `Mode` names a match type, and the module plays it with
`mm.play(type, handlers)`. The zone still gathers the players, runs the
ready check, lag-outs, substitutes and ratings; the module scores the match
and says how it ends.

- `mm` is there only for a module whose manifest asks for it,
  `uses = ["matchmaking"]`, in a zone that loads `matchmaking`. An arena can
  withhold it with `[Lua] WithholdMatchmaking`, a list of module names, or
  `*` for every module; it is unset by default, so every module that asks
  gets `mm`. Elsewhere `mm` is `nil`.
- A reload of `matchmaking` itself ends the modules' matches for them
  (`on_end` with `cancelled`) and registers their types again; an id from
  before it never reaches a match that starts after.
- The callbacks are `on_start(match)`, `on_lagout`, `on_return`,
  `on_slot_open`, `on_sub`, `on_tick` (once a second), `on_time_up`,
  `decided` and `on_end(id, winner, reason)`. `mm.score`, `mm.lives` and
  `mm.finish` report back, and count against the 100 actions a second.
- A type the zone already has (`team_versus`, or another module's) can't
  be played. A match type is zone-wide, so a module that runs in two arenas
  plays a type in the first one only.
- A broken mode can't keep players in a match. A callback that fails, a
  reload, or the module stopping or being disabled ends its matches as
  draws that aren't rated; so does a time limit the module doesn't finish.
  The zone frees the players as for any match end.

```lua
-- module.toml: uses = ["matchmaking"]; global.conf: [Queue.duel] Mode = timed_duel
-- the first team scores once a second and wins at 60
local score = {}
mm.play('timed_duel', {
  on_start = function(m) score[m.id] = { freq = m.teams[1].freq, n = 0 } end,
  on_tick = function(id)
    local s = score[id]
    s.n = s.n + 1
    mm.score(id, s.freq, s.n)
    if s.n == 60 then mm.finish(id, s.freq, 'decided') end
  end,
  on_end = function(id) score[id] = nil end,
})
```

## Settings

Since API 0.4.0 a module may have a manifest, `module.toml`, that names it
and declares its settings with their types: whole numbers and numbers with
ranges, switches, choices, text, teams, and map-bound values (regions, lists
of regions, staged regions, points, paths and stops along a path). The
server reads them from the arena's `[<module>]` section before the module
runs, and the module gets them, typed, in `settings`:

- A value the server can't read, or that is out of range, takes the
  setting's default, and `?luastatus` shows a warning. So does a key in the
  section that the manifest doesn't declare (a typo, say).
- A map-bound setting with no default must be given and must fit the
  arena's map (a region the map has, say); otherwise the module doesn't
  load, and `?luastatus` says which setting.
- A manifest is refused, and the module doesn't load, when it is not valid
  TOML, breaks a rule of the spec, has an `id` other than the module's
  folder name, or needs a newer API than the server's (0.9).
- The manifest's `pack` is the module's pack when `[Lua] Modules` names
  none.

Since API 0.9.0 a zone may also give a module regions of its own: an arena
owner's rectangle settings (`rect:x1,y1,x2,y2`, in tiles, from an owner
feature, see [Owner features](arenaown.md#owner-features)) are regions named
`<module id>:<key>`, which `map.region` and the other `map` calls know in
that arena beside the map's own.

`config.get` and `config.int` keep working, with or without a manifest. See
[`examples/lua/flag-announcer/module.toml`](../examples/lua/flag-announcer/module.toml)
for a manifest.

The map's named regions (eLVL `REGN` chunks) are there too: `map.regions()`
lists them, `map.region(name)` gives a region's bounding box in pixels and
its tile count, `map.pick(name)` a random tile's centre (a spawn point), and
`map.contains(name, x, y)` whether a point is in it.

`flag.win(freq, points)` runs when a team wins the arena's classic flag game
(`fg_wz`), after the server has rewarded it. A flag reset with no winner is
not a win, and a flag game a module runs with `flags.take` decides its own.
`server.arena_message(text, sound)` plays a sound with the message on
classic clients.

## Money, items and per-player data

Since API 0.5.0 a module can pay and charge players and give and take their
items through the zone's ledger, the `items` module (see
[ADR 0001](adr/0001-native-ledger.md)). It never writes a balance: it calls
`wallet.credit`, `wallet.debit`, `items.give` and `items.take` (and reads
with `wallet.get` and `items.count`), and the ledger checks each call, stores
it as a ledger row with the module's name and reason, and tells the player
(a pack holder gets `REWARD` and `INVENTORY`). A refused call returns `nil`
and a code such as `short` or `rate`, and changes nothing. Since API 0.6.0
every call on a bot is refused (`not_allowed`), whatever the module's access.

A module has no access until the arena's configuration gives it some:

```ini
; arena.conf
[Modules]
AttachModules = items        ; the ledger runs here
[Ledger]
MoneyPerCall = 1000000       ; the most one call may move (defaults shown)
ExpPerCall = 1000000
ItemsPerCall = 1000
[Ledger.streaks]             ; one section per module
EarnPerPlayerHour = 500      ; money, and separately exp, per player per hour; 0 = no credits
SpendPerPlayerHour = 0       ; 0 = no debits
Items = gate-badge fuel      ; the item keys it may count, give and take
ItemsPerPlayerHour = 3       ; items given per player per hour; 0 = no gives
```

These are the four values of a feature bundle's `[uses] ledger`. A module
installed from a feature bundle takes its access from the bundle's
[`[uses] ledger`](https://github.com/subspace-foundation/subspace-extensions/blob/main/spec/feature-bundle.md#uses)
instead: those four values take the place of the arena's `[Ledger.<module>]`
section, so the zone's configuration can't widen what the bundle declared,
and a bundle without `[uses] ledger` gives no access at all. The zone's
per-call caps (`[Ledger] MoneyPerCall`, `ExpPerCall`, `ItemsPerCall`) still
apply on top. Every refused call is logged at info level (target `lua`) with
the module, the player and the code, so a zone owner can see what a module
tried and couldn't do.

Items are named by their key in the catalogue:

```ini
; global.conf
[Item7]
Name = Gate Badge
Key = gate-badge             ; 1-32 of a-z, 0-9, _ and -
```

An item without a `Key` can't be reached from Lua. The hourly limits are
rolling windows taken from the ledger rows, so they hold across reloads,
reconnects and restarts. A module's changing calls are also limited to 20 a
second. A change is stored before the call returns, in one transaction
with its ledger row, so every later call sees it, including one made from
an event the module's own action set off. If it can't be stored, the call
answers `failed` and nothing changes. The player is told when the module's
run is over (its top level, one handler, timer or command, whether it
returns or fails): a `REWARD` for each change with a notice, in order, then,
since API 0.7.0, one `INVENTORY` with the totals, however many changes the
run made. Online staff who see
moderator chat are told of a change that couldn't be stored, and when a
module that has changed a balance is stopped (unloaded, or disabled for
overruns), at most once a minute per module.

Since API 0.7.0, `ledger.transact(steps, reason[, notice])` makes several
changes as one, all of them or none: a purchase (debit the money, give the
item), a sale, or a trade between two players. Each step is
`{ op = "credit" | "debit", pid = p, amounts = { money = m, exp = e } }` or
`{ op = "give" | "take", pid = p, key = k, count = n, ship = s }` (`ship`
optional), 1 to 16 of them:

```lua
local ok, code, step = ledger.transact({
  { op = "debit", pid = pid, amounts = { money = 300 } },
  { op = "give", pid = pid, key = "gate-badge", count = 1 },
}, "buy")
```

The ledger checks each step as it would the single call, against what the
earlier steps leave, and refuses the whole transaction at the first step
that fails, returning `nil`, the code and the step's number. It can't do
more than single calls could: the per-call caps hold for each player's steps
added up, per direction (credits, debits, gives, takes), and every step that
changes something counts against the 20 a second (`busy`). The steps are
stored in one database transaction, one ledger row each, the rows sharing a
`txn` id (`items_ledger.txn`, empty for single calls), so every part of a
trade can be traced. `items.info(key)` gives an item's number in the
catalogue (`id`, the one shop messages and `INVENTORY` carry) and the most a
hull holds (`most`).

`server.send_large(to, payload)` (API 0.7.0) sends a payload of up to 256
KiB, such as a shop's `CATALOG`, as `DATA` on the module's pack; past the
frame limit it goes in a sized transfer. Each player may be sent 512 KiB of
large sends in any second, by every module together; a send that would take
any recipient past that sends nothing and returns `false, "busy"`, and so
does one past `server.send`'s 100 a second, which it counts against. A large
send isn't ordered with the packets around it: `DATA` and `INVENTORY` sent
after it may arrive first.

To run a shop as a Lua module on the shop pack, turn the native shop off in
the arena but keep the ledger:

```ini
; arena.conf
[Modules]
AttachModules = items
[Items]
Shop = 0          ; default 1
```

With `Shop = 0` the arena keeps wallets, `INVENTORY`, `REWARD`, item effects
and `?money`, but `items` sends no `CATALOG` or cooldowns, answers no
`CATALOG_REQ`, `BUY`, `SELL` or `USE`, and adds none of `?buy`, `?sell`,
`?use`, `?shop`, `?iteminfo` and `?shipitems`, so a module may add them. It
follows the arena's settings live: a reload that changes `Shop` turns the
native shop's commands and requests off or on at once.
[`examples/lua/shop`](../examples/lua/shop/README.md) is such a module.

`pstore.get(pid, key)` and `pstore.set(pid, key, value)` keep up to 4 KiB of
strings (any bytes) per player and module, keyed by the player's name, in the persist
database (`lua_pstore`), so a streak or a chosen look follows the player
into any arena the module runs in.

## Grants

Since API 0.11.0 a module can give players things the zone hands out by
name, such as a banner of one of the zone's banner packs, through the
zone's grant store (the `grants` module, which keeps grants under the
player's name, so they last past the session and the arena):

- `grants.give(pid, kind, item[, reason])` gives it: `true`, or `false` when
  they held it already;
- `grants.take(pid, kind, item[, reason])` takes it back: `true`, or `false`
  when they didn't hold it;
- `grants.has(pid, kind, item)` answers whether they hold it.

A module may use only the kinds the zone lists in global.conf, which lists
none by default:

```ini
; global.conf
[Grants]
ScriptKinds = banner         ; grant kinds, separated by spaces
```

An arena's configuration can't list a kind, and a zone that lists one
trusts every module it runs with it. Load `persist`, then `grants`, then
the module that registers the kind (`banners` for `banner`, `skins` for
`skin`, `nameeffects` for `name-effect`, `titles` for `title`).

`item` names the item, case ignored:

- what a pack brings is named `<pack_id>/<local id>`: a banner of a banner
  pack (`example.banners/lanternkeeper`), and the titles, looks (`skin`) and
  banners of a pack's rewards (`example.quest/win`);
- a banner pack's banner may also be named by its bare key where no other
  banner pack has that key; nothing else is named by a bare key;
- a skin of the zone's `[Skins]` settings and a name effect are named by
  their name.

A name two items of the kind share names neither. `reason`, up to 64 bytes,
goes to the zone's log with the change. A refused call answers `nil` and a
code and changes nothing: `not_allowed` (the kind isn't listed; `has` too),
`unknown` (no such player in the arena, or no such item), `bot` (`give` to
a bot; `has` answers `false` for one), `quota`, or `failed` (the grant store
couldn't write the change). `give` and `take` share the 100 a second of the
other actions (`score.add`, `player.*`, ...), and cost one each once the
kind is allowed, whatever they answer; `has` costs nothing.

A change is written to the grant store before the call answers, so a module
that charges for an item can give it first and charge only on `true`, or
refund on a refusal, as the shop example does. The kind's module hears of
the change when the call ends (the module's top level, a handler, timer or
command), even if the call then fails, and before any event the call set
off reaches the arena's modules; so a player granted a banner while wearing
only a still banner wears it at once. Every change is logged at info level
(target `lua`) with the module, the player, the item and the reason; one
that can't be written is logged as a warning.

## NPCs and progress

Since API 0.10.0 (in part) a module the zone admits can spawn and drive the
NPCs of the zone's NPC packs, and read and give players' progress. This
server has `npc` and `rpg`; the rest of 0.10.0 is still to come, and until
then it is absent (`nil`), so a module can test for it:

| Not yet | Waits on |
|---|---|
| `quest` | oss-server#550 |
| `npc.on`, `npc.on_group_cleared`, spawns that wait for room (`queue = true`) | oss-server#561 |

Until those land this server still reports API 0.9.0, so a manifest that
names `api = "0.10.0"` doesn't load; write `api = "0.9.0"` with the NPC
fields below.

**Who gets them.** `npc` and `rpg` are tables only for a module that

- has `npc = true` (it is the server half of an NPC pack) or a non-empty
  `npcs` (the other packs it uses) in its manifest,
- runs in a zone with the `npc` module loaded, and
- is admitted by global.conf's `[Lua] NpcModules`.

```ini
; global.conf
[Lua]
NpcModules = bundles riftmode  ; module ids, and `bundles` for every module
                               ; a feature bundle installed (the default);
                               ; empty admits none
```

Every other module sees `nil`, and an arena owner's script never has them.
`npc_access` in the manifest lists what the module may change: `spawn`
(spawning and the handle actions; the default) and `rewards` (everything
that pays a player: `npc.roll_loot`, `rpg.grant`, `rpg.set_flag` and
`h:damage` with a `pid`). Reads need nothing.

**Packs.** The module's own pack has the id of the feature bundle that
installed it, or else its own `id`. It may also use the packs `npcs`
names. Its NPCs and places are those of the arena's `[Npc] Packs`
directories that name one of those ids (a directory's last part, or `<id>`
for an installed bundle's `features/<id>/<version>`), read when the module
starts or reloads. An NPC, a place or a flag is named by its bare id in the
own pack, or `<pack_id>/<id>` in any pack the module may use.

**`npc`:**

- `npc.spawn(id, { at, params, queue })` spawns an NPC through the same
  path as `?npc spawn`, and returns its handle. `at` is `{ x, y }` in
  pixels, a place of a pack, or a map region (its centre). `params` gives
  the NPC's spawn parameters. A refusal answers `nil` and a code:
  `not_allowed` (no `spawn` access, or a pack the module may not use),
  `unknown` (no such NPC or place), `missing_param`, `full` (the arena has
  no room) or `quota`. Until oss-server#561, `queue = true` changes
  nothing: a spawn at the limit is `nil, "full"` either way.
- `npc.spawn_group(id, { count, at, params })` spawns `count` NPCs (1 to
  16) as one group, the engine's spawn group, and returns a list of their
  handles and the group's number (1, 2, 3 … for the module). It never
  spawns part of a group: with no room for all of them it answers `nil,
  "full"`, and the server checks the room for all of them again before it
  spawns any. It costs 5 plus 1 per NPC.
- `npc.spawner(id, { region, max_alive, respawn_s, group_size, params })`
  starts a spawner, the engine's module spawner: it spawns the NPC at
  random points of `region` (a circle, rectangle or polygon place, or a
  map region), up to `max_alive` (1 to 64) at a time in groups of
  `group_size` (1 to 16, default 1), each `respawn_s` seconds (0 to
  86400) after one dies. It returns a handle whose `stop()` ends it; its
  NPCs stay until they die. A region that is a point, or no area, is `nil,
  "unknown"`, and so is a rectangle the arena's owner gave the module (a
  region setting's `rect:` value), which is the module's alone and no area
  of the world. A spawn parameter left out is `nil, "missing_param"`, and
  with 32 spawners running in the arena (of all its modules) `nil,
  "limit"`. A spawner that can't spawn for lack of room waits in the
  zone's spawn queue (`?npcstatus` shows it as a module spawner), and
  leaves it when stopped. A module that stops, is reloaded or is disabled
  for overruns has its spawners stopped; `stop()` works in `module.unload`
  too. A spawner asked for in a call that then fails on its budget or
  memory never starts, and takes none of the 32. A reload's new
  version can start as many as the old one had, since the old one's stop
  before the new one's start. An NPC world dropped or built anew has
  none, so the module's spawners are gone with it. It costs 10. A stop is
  made even if the call that asked for it then fails.
- `npc.find({ id, alive, group })` returns the module's own NPCs that match,
  in the order they spawned.
- A handle reads `h:id()` (also after death), `h:alive()`, `h:pending()`
  (always `false` for now), `h:pid()`, `h:hp()`, `h:hp_max()`, `h:pos()`,
  `h:state()`, `h:phase()` and `h:group()` (its group's number, or `nil`).
  Its actions are `h:signal(name)`, `h:heal(amount)`, `h:despawn()`,
  `h:set_state(state)`, `h:say(text)` (1 to 200 bytes), `h:use_skill(skill,
  pid)` (`pid` optional, the target), `h:move_to(x, y)` (it flies there and
  holds), `h:set_encounter_open(open)` and `h:damage(amount, pid)`. They
  need `spawn`, cost 1 and
  answer `true`, or `nil, "dead"`, or `nil, "unknown"` for a state or skill
  the NPC hasn't got, a skill a phase of it runs in the background, a
  `pid` that is not a living player in the arena, or `set_encounter_open`
  on an NPC with no `[encounter]`. They answer when called, from the NPC's
  file and the arena as the module sees them; a refusal the engine makes
  later (a `use_skill` or `move_to` it is too busy for) is not told.
- `h:damage(amount, pid)` hurts the NPC by `amount`, a whole number from 1
  (more than 1,000,000 is capped by the engine). With a `pid` it is that
  player's hit, crediting their share of the kill's experience and loot, so
  it also needs `rewards` (`nil, "not_allowed"` without); a bot's `pid` is
  `nil, "bot"`, and one that is not a living player in the arena `nil,
  "unknown"`. With no `pid` it needs only `spawn`, and its kill is no one's.
- `npc.roll_loot(table, { pid = n })` rolls a loot table of a pack the
  module may use (a bare id for its own pack, else `<pack_id>/<id>`) for
  player `n` with the whole share, as a kill's loot is rolled, and returns
  the rows at once, each `{ kind, amount, item, won, roll, need }` (`kind`
  `points`, `credits` or `item`). It needs `rewards` and costs 2. A bot is
  `nil, "bot"`; a player not in the arena, a table the arena's packs
  haven't got, or an arena with no NPC world is `nil, "unknown"`. A dead
  or spectating player may be paid. What is won is paid at the next tick
  as a kill's loot is, shown in the loot window (or a chat line) under the
  table's id. It rolls from inside any handler, a kill's level-up
  included, in the order the rolls are made.
- An NPC flies as a player: its player table has `bot = true` and `npc`,
  its id as `<pack_id>/<id>`; every other player's `npc` is `nil`.

A spawn, a handle action, a grant, a flag or a loot roll's pay is made at the server's next
tick (10 ms) after the call that asked for it, in the order they were
asked for, so in that same call a new handle's `h:pid()`, `h:hp()`,
`h:hp_max()`, `h:state()` and `h:phase()` are `nil`, and `h:pos()` is the
point asked for; `h:pid()` stays `nil` until the NPC's player has joined.
An action on a handle not spawned yet answers `true` and is made after its
spawn. Once a spawn is made, later calls read the NPC. If the world still
has no room when the spawn is made, the handle is dead, and so is every
handle whose world is dropped (an arena left with no NPCs for a while drops
it) or built anew (when the arena's NPC packs or limits change). A grant,
flag or loot pay for a player who left the arena before it is made (or
whose id another player took) is not made.

A reload starts the module with no handles: the NPCs its old version
spawned stay in the world, owned by no module, until they die or the world
is dropped. The old version's `module.unload` handlers see its own handles,
not the new version's, brought up to date first as before any call, so
they read the NPCs and progress as they are now. They spawn and change no
NPCs, nor does a version that fails to load (a failed reload keeps the old
version and its handles). A spawn or action asked for just before a reload
or a stop is not made.

**`rpg`**, the `rpg` module's records:

- `rpg.xp(pid)` and `rpg.level(pid)` read a player's experience and level;
- `rpg.grant(pid, xp, reason)` adds 1–1000000 experience, kept as kills and
  quests keep it, and returns the new total; a bot is `nil, "bot"`, and a
  player not in the module's arena `nil, "unknown"` (so is `set_flag`'s).
  The zone keeps nothing for a player whose stored experience doesn't read,
  and logs the grant as not kept, though the call still returns the total:
  after a database error reading it, until they disconnect; for a stored
  value that isn't a whole number from 0, until it is fixed and they
  reconnect;
- `rpg.flag(pid, name)` reads a flag of a pack the module may use;
  `rpg.set_flag(pid, name, on)` sets or clears one of the own pack;
- `rpg.on("level_up", fn)` calls `fn(pid, level)` when a player in the
  module's arena reaches a new level, by any gain.

`npc.spawn` costs 5 of the 100 actions a second the module shares with
`score.add`, `grants.give` and the rest; `npc.roll_loot` costs 2, and every
other action and `rpg.grant` or `rpg.set_flag` costs 1. Reads cost nothing. A call that refuses for its
arguments raises a `runtime` error.

## Owner scripts

An arena owner's [script](arenaown.md#owner-scripts) runs in the same host
as a module, with less. It has no `require`, `timer`, `settings`, `wallet`,
`items`, `ledger`, `pstore`, `mm`, `npc`, `rpg`, `quest` or `grants`, no
`server.send` or `server.send_large`, and no `player.level` or `player.has`.
What it does have works as for a module, except:

- `on("ext.data", fn)` is a `runtime` error, as for an unknown event, and
  `chat.message` reaches it only for public chat, never team or frequency
  messages.
- `config.get(section, key)` and `config.int(section, key, default)` read
  any setting of the arena, after its includes; the one-key form is a
  `runtime` error. A section or key is 1–64 of `A–Z a–z 0–9 _ -`, in any
  case. zone-link's locked settings read as missing (`nil`, or
  `default`), whatever the arena holds: see
  [docs/arenaown.md](arenaown.md#running) for which they are.
- `server.message` and `server.arena_message` return `true` when sent. An
  arena's scripts send at most 5 messages a second together, counted in
  whole seconds of host time; a message over that, or one to a player not
  in the arena, returns `false` and sends nothing. An arena message's sound
  plays only when no script message of the arena played one in the last
  10 seconds; otherwise the message goes without it.
- `score.add` returns `false` and adds nothing in an arena whose points
  other arenas share: one whose `General:ScoreGroup` is set to anything but
  its own base name (`duel` for `duel2`), whether or not another arena of
  that group is running, and one whose group another arena also has (an
  arena whose `ScoreGroup` is `duel`, for `duel`). An arena's group is its
  `ScoreGroup`, or its base name without one. The server keeps shared
  points under that group, so a script's points never reach past its
  arena. Other arenas count whether they run or not: every running arena;
  every arena folder an arena reads (not one named for a numbered arena,
  such as `duel2`), `(default)` and `(public)` included; and the arenas
  with no folder of their own, when the settings they fall back to
  (`conf/arena.conf`, `arena.conf` or `arenas/(default)/arena.conf`) set a
  `ScoreGroup`. Folders are resolved as the zone resolves an arena's
  settings, includes and all, when a script starts and once a second
  after, so a change is seen within a second. If a file on the way can't
  be read (anything but one that isn't there), every arena's points count
  as shared until it can. An arena with no other arena in its group shares
  points only with its numbered copies (`duel`, `duel2`), which are the
  same arena and owner, so a script adds them there.

## Example

[`examples/lua/flag-announcer`](../examples/lua/flag-announcer/README.md)
announces an arena's classic flag game (pickups, drops, carrier kills and
round wins) in arena messages and on the game HUD. The bundled zone's `ctf`
arena is set up for it, with its `[Lua]` lines commented out: write the zone
out with `--init-zone`, uncomment them, and run it with `--zone`.

[`examples/lua/escort`](../examples/lua/escort/README.md) is a whole game
mode: one team escorts a beacon along a route through checkpoints while the
other holds it off. It declares its settings in a manifest, reads the map's
regions for its spawns, and draws the beacon and its progress with
`hud.marker` and `hud.track`. The bundled zone's `escort` arena is set up for
it like `ctf` is for the announcer, but `--init-zone` writes the module to
`examples/lua/escort`: copy it into `lua/` first, or install the
Foundation's Escort feature instead.

[`examples/lua/ctf`](../examples/lua/ctf/README.md) is capture the flag: two
teams, a flag each in its base, run with `flags.take`. Its bases are `region`
settings, so they can be the map's regions or rectangles an arena's owner
draws.

[`examples/lua/hold-base`](../examples/lua/hold-base/README.md) is hold the
base: any number of teams fight over one region, and a second counts for a
team only while its ships alone are in it. It finds who is inside each second
with `server.players()` and `map.contains`.

[`examples/lua/duel`](../examples/lua/duel/README.md) is Duel, a
[matchmaking](matchmaking.md) game mode: it plays the match type `duel` with
`mm.play`, a one against one where every death costs a life (`mm.lives`) and
the last player alive wins (`mm.finish`). Duels are rated, and matchmaking
keeps each player's duel record (`?duelstats`). Its spawns are `region`
settings too. It was called `lives-duel`; that name still works as a
queue's `Mode` and in `mm.play`.

[`examples/lua/base-duel`](../examples/lua/base-duel/README.md) is base
duel: two teams start in their own bases, and a team wins the round by
reaching its win point at the other base (or touching the defenders' flag
there) or, with respawn off, by wiping the other team out. Its spawns and
win points are `region` settings, so a map's regions, flag spots or an
owner's rectangles all work.

No arena runs `ctf`, `hold-base`, `duel` or `base-duel` by default; name one
in an arena's `[Lua] Modules`. These four and `escort` are the modules of the
Foundation's official game modes, so `--init-zone` writes them to
`examples/lua/`, outside `[Lua] Directory`. A folder `lua/<id>/` would be a
module the zone already runs, and installing that feature from the site would
be refused with `module_taken`. To run one by hand, copy its folder into
`lua/`.

[`examples/lua/streaks`](../examples/lua/streaks/README.md) announces kill
streaks and pays a bonus through the ledger (`wallet.credit`, API 0.6): the
smallest example of a module that pays players. It needs the arena's shop
(`items`) and a `[Ledger.streaks]` section giving it access.

[`examples/lua/shop`](../examples/lua/shop/README.md) runs the `example.shop`
pack's shop on the ledger (API 0.7) in an arena with `[Items] Shop = 0`: it
sends the catalogue with `server.send_large`, checks `BUY` and `SELL` in the
shop page's order and applies each as one `ledger.transact`, and adds `?shop`,
`?buy` and `?sell` for players without the pack. Its catalogue is a Lua file
(`scripts/catalog.lua`) naming the zone's items by key, and the banners it
sells by chat command with `grants.give` (API 0.11) where the zone lists
`banner` in `[Grants] ScriptKinds`. The init zone has it in `lua/shop`,
switched off.

## Tests

`crates/oss-server/tests/lua_vectors.rs` runs the spec's conformance vectors
for the server API (`settings/api-newer-patch`, written for a 0.13 host, is
checked at this server's API version instead), and `crates/oss-server/tests/gamehud_vectors.rs` those of
the game HUD messages. `crates/oss-server/tests/lua_zone.rs` runs modules in a
test zone, and `crates/oss-server/tests/lua_ledger.rs` a module using the
ledger and per-player data. `crates/oss-server/tests/lua_shop.rs` runs the
shop example against the shop pack's messages, and
`crates/oss-server/tests/lua_grants.rs` runs `grants` against the zone's
grant store, the shop selling a banner with it. `lua_vectors.rs` also runs
the NPC vectors this server supports, skipping the rest by name with the
issue each waits on, and `crates/oss-server/tests/lua_npc.rs` runs `npc`
and `rpg` against the zone's NPC and `rpg` modules.
