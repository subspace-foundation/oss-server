# Changelog

Changes that zone operators should know about, newest first. Each release's
notes on GitHub cover what is listed under its version here.

## Unreleased

### Added

- **Owner timers** (oss-server#521, zone-link 0.32.0 "Owner timers",
  game-hud 0.4.0 `HUD_TIMER`). An arena may keep up to 16 named countdowns
  (`TimersMax`, default 8), set from the site with `set_arena_timers` and
  read with `get_arena_timers`. They start, stop and restart on what
  happens in the arena (when they are set, the first player in, the last
  one out, a win of the arena's own flag game, a goal, another timer's end)
  and, when they run out, send a message or banner, start another timer or
  reset the flags. Off until `timers` is on `[Arenas] OwnerWrites`. Players
  whose pack reads game_hud 0.4.0 see them drawn; everyone else hears when
  one runs out. They are kept in the arena's `timers.json`. See
  [docs/arenaown.md](docs/arenaown.md#owner-timers).
- **Signed pack entries** (oss-server#529, extension-packet 0.17.0 "Signed
  pack entries", pack-format 0.15.0 "Where a signature travels"). Put a
  publisher's `<pack_id>-<version>.pack.sig` beside the pack's archive in
  the zone's pack folder, and clients that offer `pack_signatures` get the
  signature with the pack's entry, so a client that only runs signed packs'
  scripts can check it against its own trusted keys. The zone verifies each
  signature file against its archive when the pack loads; one that doesn't
  verify is a warning in the log and is not sent. Clients without the
  capability see no change. Installed feature bundles don't carry a pack
  signature yet (subspace-extensions#420, oss-server#564).
- **Staff levels for extension clients' player lists** (oss-server#544,
  extension-packet 0.18.0 `STAFF_LEVELS`, zone-link 0.37.0 "Showing staff
  levels"). Off by default: `[Staff] ShowLevels` in global.conf names the
  lowest level shown, `none` (the default), `mod`, `smod` or `sysop`; any
  other value is `none`, with a warning. The `extension` module grants
  `staff_levels` to clients that offer it and, while it is on, sends each
  one the zone-wide level of the staff in its arena, which such a client
  tags `M`, `S` or `Z`. Arena-only staff, owners and co-mods never show.
  Turning it off sends one last empty list. oss-core is now at b4b41aa
  (signed pack entries and `STAFF_LEVELS`).
- **Lua modules give, take and check grants** (oss-server#309,
  lua-server-api 0.11.1 "Grants"). `grants.give`, `grants.take` and
  `grants.has` reach the zone's grant store for the kinds `[Grants]
  ScriptKinds` lists in global.conf, none by default. A change is stored
  before the call answers; one the store can't write answers `failed`. The
  shop example sells a banner with them. See
  [docs/lua.md](docs/lua.md#grants).
- **NPC timing counters** (oss-server#430). Each arena's NPC world keeps
  cumulative times for its npc tick and its hit tracking,
  `npc::world::timings(zone, arena)`; the NPC benchmark reports them
  (oss-server#524).
- **NPC benchmark rows for tick, tracking and empty arenas** (oss-server#524).
  `tests/npc_bench.rs` reports NPC + tracking and tracking time at p99, and
  fails if an arena with no NPC pack spends any time in the npc tick.
- **Owner settings over several keys** (oss-server#518, zone-link 0.31.0
  "Several keys"). `[Arenas] OwnerSettings` may go on in `OwnerSettings2`
  to `OwnerSettings16`, read in order as one list; reading stops at the
  first absent key, and the zone warns about keys it skips.
- **Damaged owner scripts are kept** (oss-server#526). Before a script
  write replaces a `scripts.json` that doesn't parse, the zone moves it to
  `scripts.json.damaged` (or `.damaged.2` and on) and logs where it went.
- **Staff list lines in `my_rights`** (oss-server#510, zone-link 0.34.0).
  `my_rights` gives each arena entry's staff list line on its own, in
  `staff`, so a site can tell a numbered copy's capabilities.
- **Quests tell several NPCs of one pack id apart** (oss-server#515,
  npc 0.20.0 and 0.24.0). The quest host gives each spawned NPC of a pack
  id its own instance number, so an `npc_hp` on the id reads the lowest health among
  the living ones, a `near` on the id is near any living one, and each
  death counts once. Before, the NPCs of an id were one NPC to the quests:
  a health threshold could cross back and forth as different ones were
  hit, and a `near` centred on whichever was reported last. Numbers run
  one after another from 0 for each id in an arena, a respawn taking the
  next. The death of a pack NPC whose id a `near` or an `npc_hp` reads
  reaches the quests even while no quest runs, and so does any change of
  its health (a heal, a reset or a rescale) once the quests hold its
  health. An NPC removed right as it spawns (no room for its fake players,
  or no free slot) is never told to the quests, and one despawned without
  a death leaves them as gone (npc 0.24.0 `npc_gone`): no death counted,
  and its health and place no longer read.
- **Quests see the zone's own flags again** (oss-server#515, npc 0.25.0).
  Since npc 0.23.0 the engine counted a flag report only for a flag a
  quest spawned, so a pickup or drop of the flag game's flags met no quest
  goal. The host now reports them as the engine's arena flags, so a
  `flag_pickup` or `flag_drop` goal with no `flag` meets them again, and
  `ball_carry` with `to` counts their carriers. A flag the carrier's
  client drops, by hand or by its drop timer, is a `flag_drop`. A flag
  game reset ends no quest carry yet: that waits for npc 0.26.0's
  `flag_lost` (oss-server#533).
- **Owner script ops** (oss-server#312, zone-link 0.27.0 "Owner scripts").
  With `[Arenas] OwnerScripts = on` and `scripts` on `OwnerWrites`, an
  arena's owner and staff keep up to 8 Lua scripts in it from the site
  (`set_arena_script`, `remove_arena_script`, `set_arena_script_enabled`,
  `wipe_arena_script_data`), and anyone with `arena_settings` there reads
  them (`list_arena_scripts`, `get_arena_script`, `arena_script_log`).
  Sources are compiled before they are kept; `transfer_arena` disables the
  arena's scripts. The zone keeps them in `arenas/<arena>/scripts.json` but
  does not run them yet. See [docs/arenaown.md](docs/arenaown.md#owner-scripts).
- **Lua modules see staff levels** (oss-server#489, oss-server#502,
  lua-server-api 0.13.0 "Staff levels"). `player.level(pid)` and
  `player.has(pid, cap)` answer from the groups the game counts for the
  player in the module's arena: their zone-wide group, the staff list's
  entry for the arena's base name, the group and the arena capabilities an
  `active` record gives its owner and co-mods (also in its numbered copies),
  or a `?grplogin` / `?setgroup -t` session group, which replaces their
  groups but not the record's place.
  `command.add(name, help, fn, level)` with `"mod"`, `"smod"` or `"sysop"`
  keeps a command, its listing and its `?help` to staff at that level. The
  manifest `api` stays 0.9.0. See [docs/lua.md](docs/lua.md).
- **In the game, an arena's record grants its arena capabilities**
  (oss-server#502). The owner of an `active` record has the `smod` arena
  capabilities (all eight `arena_*`) and its co-mods the three `mod` ones
  in the arena and its numbered copies (the same lists the zone link
  grants, though there only in the exact arena), even when `groupdef.conf`
  gives `arenaowner` and `arenacomod` none. The grant goes with the player:
  a `?grplogin` or `?setgroup -t` group adds to it, and `?rmgroup` drops the
  record's group but not the grant.

### Fixed

- **A bot program replaced on disk still starts** (oss-server#567). The
  `bots` module tries again for a moment when the system says the program
  is busy being written ("text file busy"), as it can be just after an
  update copies a new `oss-bot` into place, instead of failing that bot's
  start. Its `--help` is read while it runs, so a program that writes a long
  help can't stall the 3-second wait.
- **A quest attempt's NPCs go with it** (oss-server#480). When the last
  player leaves a quest's attempt, the NPCs it spawned are despawned
  (an event's stay: it goes on with nobody in it). A spawn with a `ref` that
  the arena's room refused is tried again once a second while its attempt
  runs, never taking the boss reserve, so a goal on `@ref` can still be met:
  one for each of the attempt's refs, at most 16 in an arena, and none once
  the arena's NPC world is dropped as idle. A spawn without a `ref` is not
  retried, so a goal counting NPCs by id needs others of the id.
- **An arena's record makes its owner and co-mods staff for `[Rpg] EntryFlag`
  and the quest host's notices** (oss-server#509): whatever group they are
  in, also after the arena's NPC world is rebuilt while they hold a
  `?grplogin` group.
- **Quests: a lost ball is no `ball_drop`** (oss-server#512, npc 0.19.0).
  A ball carrier who dies, changes ship or team, or leaves the arena no
  longer meets a `ball_drop` goal: only a thrown or dropped ball does, as
  for `flag_drop`. Quests now follow the arena's own balls: their
  carriers count for `ball_carry` with `to`, a `sustain` and `carried`,
  and losing one, or switching to spectating, ends the carry.
- **A recycled arena keeps its bots, and a bot that goes says why**
  (oss-server#499, oss-server#506). `?recyclearena` and an owner's restart
  no longer stop every bot in the arena: the bots stay and enter it again.
  A bot that goes on its own (no pilot for `Bots:IdleLeave`, its program
  ended, its connection dropped, it never logged in) is told to the arena
  as an arena message and logged at warn; an ended program's line has its
  exit status and the last 8 lines of its standard error. A program whose
  bot left the arena gets 3 seconds to end, and how it ended is logged; one
  that never logged in is stopped at once. Kept bots follow changed
  `[Bots]` skill, senses and radar settings after a reload or recycle
  (their programs start again), and bots over a lowered `Bots:Max` go.
  Unloading the `bots` module also stops programs still in their grace
  period.

### Changed

- **Bundled zone:** `conf/modules.conf` loads `fg_wz`, so the ctf arena of
  a new `--init-zone` zone has its flag game. An existing zone adds `fg_wz`
  to its own `conf/modules.conf` (#478).
- **Over the zone link, a staff list entry counts by the arena's base name**
  (oss-server#500, zone-link 0.28.1). A `[duel]` entry covers `duel2`, and
  a public arena (`0`, `1`, ...) takes the `[(public)]` entry, as in the game,
  also for an arena that isn't running but has a folder of its own. An entry
  under a name that ends in a digit (`[duel2]`, `[0]`) never counts over
  the link, and `my_rights` no longer lists it.
- **Staff use the owner ops over the zone link at their level**
  (oss-server#487, zone-link 0.28.0 "Staff levels"). Each owner op needs an
  arena capability in that arena's scope instead of being the owner, a
  co-mod or `zonelink_arenas` staff. The example zone's `groupdef.dir` gives
  `arena_settings`, `arena_bots` and `arena_controls` to `mod`, and also
  `arena_upload`, `arena_features`, `arena_privacy`, `arena_comods` and
  `arena_scripts` to `smod`; `arenacomod` has the mod set and `arenaowner`
  the smod set. Owners and co-mods keep what they had; zone mods and smods,
  and staff the staff list names for one arena, can now change that arena's
  settings, bots and controls (smods also its map, files, features, privacy
  and co-mods) from the site. See
  [docs/zone-link.md](docs/zone-link.md#who-may-use-the-link).
  - A zone with its own `groupdef.conf` adds those capabilities to its
    staff groups to get the same; without them only owners, co-mods and
    `zonelink_arenas` staff use the owner ops, as before.
  - `zonelink_zone`, `zonelink_link`, `zonelink_features` and
    `zonelink_arenas` count only in the zone-wide group: a staff list line
    for one arena that gives one of them no longer counts.
  - `set_bots` no longer needs `bots` in `OwnerWrites` for a player whose
    zone-wide group has `arena_bots`.
  - New read op `my_rights` tells the site what the player may do. It
    reports each group with a staff level: give a group of your own a
    `higher_than_<group>` line for the built-in group just below it
    (`higher_than_default` for a mod-level group, `higher_than_mod` for an
    smod-level one), or it is reported as `default`.
  - In an arena, a player with no `[(global)]` line now counts the `default`
    group as their zone-wide group alongside an arena line.
  - Over the link an arena's record gives its owner and co-mods their
    group in that arena only, not in its numbered copies (`duel2` for
    `duel`), as `my_rights` reports it; in the game numbered copies still
    share it. A staff list line for the base name covers its copies both
    ways (oss-server#496).
  - `?rmgroup` on a group an owned arena's record gives (`arenaowner`,
    `arenacomod`) now says it was dropped until the player next enters the
    arena, where it comes back; an `arenaowner` or `arenacomod` line in
    `staff.conf` is still removed for good, and says so (oss-server#496).

- **Groups in an arena add up instead of replacing each other** (oss-server#483,
  zone-link 0.28.0 "Staff levels"). In an arena, a player's zone-wide group
  (`staff.conf` `[(global)]`), the staff list's group for that arena
  (`[<arena>]`) and, in owned arenas, `arenaowner` or `arenacomod` from the
  arena's record all count. A capability holds when any of them has it, and
  the player is reported in the highest of them. Zone staff who own or
  co-moderate an arena keep their staff capabilities there. See
  [docs/arenaown.md](docs/arenaown.md#groups-in-an-owned-arena).
  - **A lower staff-list line for one arena no longer demotes zone-wide
    staff there**, in every zone, owned arenas or not. A line such as
    `[duel] name = default` for a zone mod used to take their mod
    capabilities away in that arena; now it only adds. Change their
    zone-wide group instead. `?setgroup -t` still replaces every group for
    the session.
  - `?setgroup` and `?rmgroup` (and anything else that asks whether one
    player outranks another, such as kicks and bans) need
    `higher_than_<group>` for **every** group that counts for the target,
    not only the one they are reported in.
  - `?rmgroup` takes away the group the player is reported in; any other
    group that counts for them stays, and the reply names them. A permanent
    `?setgroup` replaces only the group from the same place (zone-wide with
    `-a`, else the arena's line).
  - The example zone's `groupdef.conf` ranks an arena's owner as an smod and
    a co-moderator as a mod: `smod` gains `higher_than_arenaowner` and `mod`
    gains `higher_than_arenacomod`. A zone with its own `groupdef.conf` adds
    those two lines to get the same ranking.
