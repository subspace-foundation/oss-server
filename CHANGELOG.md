# Changelog

Changes that zone operators should know about, newest first. Each release's
notes on GitHub cover what is listed under its version here.

## Unreleased

### Added

- **`OwnerSettings = all`: every setting that is not locked**
  (oss-server#698, zone-link 0.27.0 "Every setting"). `OwnerSettings` may
  begin with `all`, alone or followed by typed entries. Then an owner may
  set any setting of their arena that is not locked: one a typed entry
  names keeps its type, and any other is text of at most 1024 characters.
  `arena_content` lists the typed entries, then the arena's other settings
  in the order its configuration has them, and `zone_info` reports
  `owner_settings_all`. The locked settings are zone-link's: the ones the
  link never sends, the sections `Packs`, `Modules`, `Lua`, `Npc`,
  `Grants`, `Security`, `Features`, `ZoneLink`, `OwnerSettingText` and
  `Arenas`, a section named after a module the arena runs (the zone's own
  modules included, so `[Chat]` in a zone that loads `chat`), and any key
  holding `password`, `passwd`, `secret` or `token`. An owner holds at most
  1024 values this way (then `limit_reached`, `limit` `"settings"`), and a
  `Section:Key` longer than 62 characters is refused. `?ownerset` lists
  the owner's other values and says any other setting may be set. `all` is
  off unless the operator writes it. See docs/arenaown.md#every-setting.

- **Adding a module to an arena clears its section there first**
  (oss-server#714, zone-link 0.27.0 "Applying" and "Locked settings"). A
  module's section is locked only while the arena runs the module, so with
  `OwnerSettings = all` an owner could write keys into it beforehand.
  `install_feature` (in each of its arenas, or for scope `"zone"` each
  arena the zone has that will run the module, with `(public)` whenever it
  has a configuration of its own, running public arena or not; an arena
  that neither sets its own `[Lua] Modules` nor includes the zone's
  defaults' keeps its section),
  `install_arena_feature` and an `update_feature` that takes a feature from
  a version without a module to one with a module now take every key of
  the module's section out of the arena's own configuration, and out of
  its owner's values, in the same transaction as the op's own settings, so
  the module reads only what its installer wrote. A rollback puts them
  back. So that a rollback loses no other write, while an op that cleared
  an owner's values is under way nothing else writes that owner's files:
  an owner write that changes them (settings, map, files or pack, from a
  site, `?ownerset` or the assistant) is refused `busy`, and a pending map
  waits for the next check; after a failed rollback they stay held,
  restarts included, until `?features unblock` (docs/arenaown.md, Known
  limits). Each arena that lost keys is logged as a warning for the
  operator, naming them. A module whose id is a settings section the
  server reads itself (a ship's, `Flag`, `Soccer`, `General`,
  `PrizeWeight`, a native module's and the rest) is refused `unmet` with
  `module_taken`, so that clearing never takes the staff's own settings;
  a feature installed before with such a module still updates, but no
  owner can add it to another arena. An owner's settings write that
  began while the section was open and comes to its turn after the op is
  refused (`forbidden`), as it would be if it began then. A module named
  in an owned arena by hand starts with a warning naming any keys its
  owner wrote into its section (a way for staff to clear them is
  oss-server#725). An update that
  keeps its module, `configure_feature` and `set_arena_feature_settings`
  clear nothing. The test-zone kit now writes `OwnerSettings = all`,
  followed by its three typed entries.

- **Owners may discard their arena** (oss-server#699, zone-link 0.40.0).
  A new `OwnerControls` kind, `discard`, lets the owner of an arena whose
  record is active archive it themselves from the site, and revive it
  later. It is off by default: in a zone that doesn't list `discard`,
  only staff archive, as before. Co-moderators never may. `archive_arena`
  now takes `move_players`: an arena with players in it is still refused
  as `occupied` unless it is `true`, which sends them to arena `0`, for
  staff as for the owner. An owner's discard and an owner's revive count
  towards the arena's `WritesPerMinute` with the owner writes, and one past
  it is refused with `limit_reached`; staff's are neither checked nor
  counted. See docs/arenaown.md#the-owners-discard.

- **Owner scripts run** (oss-server#312, zone-link 0.27.0 "Owner
  scripts"). A zone that loads `lua` runs an arena's enabled owner scripts
  while owner scripts are on, its record is active (or it is a zone arena)
  and the arena is running, each in its own sandbox, reading no locked
  setting. Script writes take effect at once; suspending the arena or
  turning owner scripts off stops them without a restart. An arena's
  scripts share one store and one budget a second, hold 2 MiB each (at
  most eight run), and fail alone after 3 overruns in a minute; a zone
  that loses 10 ticks in a second stops the costliest arena's owner
  scripts first (oss-server#675). An owner script adds no points in an
  arena whose score group another arena also has, running or not
  (oss-server#682). Staff stop every owner script, or one arena's, with
  `?ownerscripts off [arena]` until `?ownerscripts on [arena]` or a
  restart, and list them with `?ownerscripts`; `?luastatus` lists an
  arena's. The bundled zone gives `cmd_ownerscripts` to `smod` and
  above; the zone-wide forms need a zone-wide group, and an arena's own
  staff stop only the arena they are in, never lifting a zone-wide
  staff's stop.
  `OwnerScripts` stays `off` by default; to keep owner scripts off for
  good, leave it `off`. See docs/arenaown.md#running and
  docs/arenaown.md#stopping-them.

- **NPCs play their `[music]`** (oss-server#674, npc 0.40.0). An NPC's
  encounter now plays its `engage`, `phase`, `enrage` and `victory` tracks
  as music cues to the players in the fight who hold its pack and were
  granted `pack_cues`: a loop on the engage, each phase and the soft
  enrage, the victory once on the defeat, and a stop on a reset, or on a
  defeat with no victory track. Dying keeps the music; leaving the arena
  or spectating stops it until the player is back in a ship. Each player
  gets at most two music cues a second for a pack; a later one waits and
  replaces any still waiting.

- **Lua modules can hurt NPCs and roll loot tables** (oss-server#649,
  lua-server-api 0.18.0). `h:damage(amount, pid)` hurts a module's NPC, as
  that player's hit with a `pid` (which needs `rewards`); it is not made if
  that player left, or another took their id, before the next tick.
  `npc.roll_loot(table, { pid })` rolls one of the arena's NPC packs' loot
  tables for a player and answers the rows at once, also from a handler
  run during the NPC step. What is won is paid at the next tick, as a
  kill's loot is (loot window or chat line), each roll on its own, and not
  to a player who left meanwhile.

- **A quest's `music` action plays its track** (oss-server#663, pack-cues
  0.1.0, npc 0.37.2). The zone now grants `pack_cues` to a client that
  offers it, and a quest's `music` action is sent as a `CUE` (play, music)
  on the `pack_idx` of the pack whose quest it is, to the players its `to`
  names who hold that pack and were granted `pack_cues`, at most two a
  second to a player for one pack. Other clients hear nothing, as before.

- **Feature installs keep the pack's signature beside the archive**
  (oss-server#577). A bundle that carries its pack's signature, when it
  verifies, now has it written as `packs/<pack id>-<version>.pack.sig` in
  the install's or update's transaction, so clients that ask for signatures
  get that pack's entry signed (zone-link 0.42.0 to 0.42.2). One that fails
  is a warning in the log and the install still succeeds. An install or
  update that brings none removes the file there, one you placed by hand
  included, unless another installed feature using the same archive
  vouches for it. Removing a feature, or updating it to another pack,
  leaves the file until restart, as it leaves the archive; at the next
  start the file goes with its archive when nothing names it. A rollback
  puts the file back as it was. A pack the zone had already loaded keeps
  its signature until restart, and so does a `.pack.sig` put beside a pack
  by hand.

### Changed

- **A typed owner setting that is now locked is ignored** (oss-server#698,
  zone-link 0.27.0). An `OwnerSettings` entry for a locked setting, such
  as one in a section of the zone's own modules (`[Chat]`, say) or a key
  holding `password`, is ignored at startup with a warning, and no longer
  offered in `zone_info`; one for a section of a Lua module that only some
  arenas run is refused in those arenas. `all` at the start of
  `OwnerSettings2` or later, even with `OwnerSettings` empty, is ignored
  with a warning, and so is a typed entry whose `Section:Key` is longer
  than 62 characters, which never took effect.

- **An owner's value may not end in a backslash** (oss-server#698). The
  configuration reader joins a line ending in `\` to the next, so such a
  value swallowed the next line of the arena's `owner.conf`. It is now
  `bad_value`, for a typed `text` entry as for `all`; a value kept from
  before is left out of `owner.conf`, with a warning in the log.

- **`Brick:BrickSpan` and `Brick:BrickTime` are read within bounds**
  (oss-server#698). `BrickSpan` is read as 0 to 2048 tiles, which drops
  the same bricks as any longer span on a 1024-tile map, and `BrickTime`,
  with the 10 ticks kept for lag, as at most 2^30 ticks (about 124 days),
  so bricks drop and expire as they should for any value. Both are
  settings an arena's owner may write under `OwnerSettings = all`.

- `?setgroup -a`, `?setgroup -t` and `?rmgroup` of a zone-wide or session
  group now need the capability in a zone-wide group; an arena's staff
  give and take away groups for their own arena only. A zone whose groups
  have `rprivcmd_setgroup` or `rprivcmd_rmgroup` gets rights over a player
  in another arena judged in that arena (oss-server#707). See docs/staff.md.

- NPCs: a spectator reaches the NPC world on ship 9 with `alive` as their
  death state says, instead of as dead, following npc 0.35.0. A spectator
  is still out of the world (no NPC targets them, and their hits do
  nothing) (oss-server#654).

- **Built against oss-core f6248ef: a second NPC pack's quest grants its
  own banner by a bare key** (oss-server#671 and oss-server#673, npc 0.38.0
  and 0.39.0). In an arena running several NPC packs, a banner that a
  second pack's quest grants by a bare key is found among the banner packs
  that pack's own `rewards.toml` lists in `uses_banners`, not the first
  pack's. It is granted only when exactly one of them has the key. When
  none has it, or several do, nothing is granted, with a debug line in the
  log, and there is no fallback to the pack's own reward of that key. A
  player who was wearing a banner keeps wearing it. A merged arena holds
  one `server/rewards.toml`, so only the `uses_banners` of the pack that
  file came from apply there; for every other pack, a bare banner key
  grants nothing.
- **NPC shots see brick tiles that other modules set** (oss-server#672).
  The copy of the map that NPCs estimate their hits on now takes a tile a
  module sets to the brick tile in the server's map when no brick in the
  bricks list covers it, so that tile blocks an NPC's shot. Setting the
  tile changes only the server's map, not what clients show. Listed bricks
  still come from the list, by team, and a brick's lift leaves no wall
  behind in the copy.
- **Built against oss-core d9d551d** (oss-server#653). The new oss-core brings:
  - in an arena running several NPC packs, a title or look that a second
    pack's quest grants is now that pack's reward of the id, not the first
    pack's (npc 0.36.0). A banner named by a bare key still came from the
    first pack's rewards (subspace-extensions#497), until oss-core f6248ef
    above;
  - spectators (ship 9) are out of the NPC world (npc 0.35.0);
  - the damage host call and host loot rolls (npc 0.37.0), which Lua
    modules make since oss-server#649 above;
  - the `CUE` message and the `pack_cues` capability (extension-packet
    0.20.0), which the server didn't grant until oss-server#663 above.

  No server code change was needed.
- **Graphics files: one plan for every folder, and the public arenas'
  folder counts while no public arena runs** (oss-server#589). After a
  feature change settles, the zone works out every arena folder's graphics
  files in one pass instead of one pass a folder. A public arena made while
  a change is under way now gets the public arenas' graphics files as they
  were before the change began, even when no public arena ran then. When
  the `features` module unloads, an arena that loads its level files from
  then on serves no graphics files, as before live swap.

- **Built against oss-core b58b6bb** (oss-server#645). The new oss-core brings:
  - NPC host calls at run time (npc 0.29.0–0.32.0), which no module can make yet;
  - spawn points bound to the map;
  - point and path values that are malformed or off the map give no place instead of a panic;
  - the quest engine's `record` event naming its quest.
  
  No server change was needed.
- **NPC pack settings: a key spelled twice keeps the first spelling's value**
  (oss-server#645). An arena section with `HpScale = 2` and `hpscale = 3`
  now uses 2 and reports `hpscale` as unknown; before, both were dropped
  and the default applied. The log no longer says a default applies to a
  value that wasn't used, since a map-bound setting may have none, and an
  `invalid` warning always names the setting as the pack declares it.

### Added

- **Owners set their arena's look for the zone's own packs** (oss-server#589,
  zone-link 0.41.0). With `look` on `[Arenas] OwnerWrites`,
  `arena_zone_packs` lists the zone's packs that declare a look, with the
  zone's and the arena's values, and `set_arena_zone_pack` sets the arena's
  values for one of them, checked as `configure_zone_pack` checks an
  arena's, with a dry run. `zone_info` lists both ops and `look`. See
  [Zone pack looks](docs/arenaown.md#zone-pack-looks).
- **Live swap of graphics files** (oss-server#608, zone-link 0.45.0). A
  client that offers `level_file_swap` gets a change to its arena's
  graphics files at once, without entering again, once the change can no
  longer be rolled back: at most one send a second per arena, the latest
  of each file. Until a change settles, players entering an arena get its
  graphics files as they were before it. Other clients keep the files they
  got on entry until they next enter.

- **`[Rpg] EntryFlag` can name any of the arena's NPC packs' flags**
  (oss-server#630). In an arena running several NPC packs,
  `EntryFlag = <pack>/<flag>` admits players holding that pack's flag, kept
  at that pack's own progress scope, for any pack the arena runs, the first
  included. A bare name still reads the first pack's flag. A `<pack>/` the
  arena doesn't run is read whole as the first pack's flag, and the zone
  warns of it. The HUD progress
  track stays the first pack's: experience is one total in the zone, so it
  shows the same under any pack's name. A second pack's quest grants
  (titles, looks, banners) still go by the first pack until oss-server#653.
- **Lua NPC modules: groups, spawners and the NPC actions** (oss-server#579,
  lua-server-api 0.17.1). An admitted module can now use these calls:
  - `npc.spawn_group(id, { count, at, params })`: 1 to 16 NPCs as one
    group, spawned whole or not at all. `h:group()` and `npc.find({ group })`
    find them.
  - `npc.spawner(id, { region, max_alive, respawn_s, group_size, params })`:
    keeps NPCs coming in an area, up to 32 spawners per arena. Its handle's
    `stop()` ends it.
  - The handle actions `set_state`, `say`, `use_skill`, `move_to` and
    `set_encounter_open`. They answer `nil, "unknown"` at once for a state
    or skill the NPC hasn't got, a background skill, a target that isn't a
    living player, or an NPC with no `[encounter]`.

  The spawner's region must be an area of the world: a circle, rectangle or
  polygon place of the module's packs, or a map region. A rectangle the
  arena's owner gave the module is `nil, "unknown"`. When a module stops or
  reloads, its spawners stop; its NPCs stay until they die. A module spawner
  without room waits in the spawn queue like a pack's spawner, and
  `?npcstatus` lists it as a module spawner (oss-server#643).

  This server still reports API 0.9.0.
- **NPC packs: an arena's map-bound settings reach the NPCs** (oss-server#385,
  npc spec "Setting references"). A place field that refers to a pack's
  `region`, `point` or `path` setting (`{ setting = "Route" }`) now takes the
  arena's value, read from the map as the module API reads it. Each tile
  becomes the pixel at its centre (`16 × t + 8`), so an NPC patrols the
  arena's route. A value not valid for its setting or the map falls back to
  the setting's own default. With neither, the field is as if not given,
  where before every such reference resolved as having no value. A pack
  whose place field refers to a `regions`, `staged_regions` or `stops`
  setting now fails its check (`setting_type`) instead of passing with a
  warning.
- **oss-biller: drop a connected zone by its key** (oss-server#596).
  `Biller::drop_zone` and `BillerHandle::drop_zone` end a zone's link the
  way a disconnect does: its sessions end with play time saved, and the zone
  reconnects by itself and is checked again. To withdraw a zone's trust,
  first make `zone_for` give its password an untrusted key (or refuse it),
  then drop it by the old key. The handle answers `Some(n)`, or `None` if
  the biller has stopped or didn't answer within 1 s, in which case the zone
  may still be connected.
- **A flag game's reset ends quest carries** (oss-server#533, npc 0.26.0
  `flag_lost`). A flag game's reset or victory ends the quest carry of
  each flag still carried that no module holds, and so does any other
  take-back with no drop: a standalone reset, or a quest flag taken back
  as its attempt ends. A `ball_carry` with `to`, a `sustain` or a
  `carried` stops counting the flag, and the loss meets no `flag_drop`
  goal. It reaches the quests even while no quest runs, so a later quest
  never counts a flag its player no longer has. The zone builds against
  oss-core with npc 0.27.0 (oss-core#194).
- Token logins through a biller: `[Billing] TrustedLogins` (off by default)
  sends chat-token logins as zone-link 0.38.0 trusted logins, which may only
  read; oss-biller honours them only from a zone holding a non-empty
  password or key alone, and never changes the account from one.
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
  client drops, by hand or by its drop timer, is a `flag_drop`; one a
  flag game's reset takes back is a `flag_lost` (npc 0.26.0,
  oss-server#533), which ends the carry.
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

- **The `Ledger` sections are locked settings** (oss-server#731): `[Ledger]`
  and every `[Ledger.<module>]` section join the sections that are never an
  owner setting, with `OwnerSettings = all` or a typed entry (which is
  ignored at startup with a warning), and that owner scripts read as
  missing. See docs/arenaown.md#locked-settings.
- **An owned arena's level files always fit the line the zone reads**
  (oss-server#715). `owner.conf` lists the arena's own level files and its
  owner's on one line, and the zone reads a line only up to 4,095 bytes.
  An `add_arena_file` whose file wouldn't fit on it with the others is now
  refused as the `files` limit (`limit_reached`), as the write begins and
  again in its turn; an owner file kept from before that no longer fits is
  left out of `owner.conf`, with a warning. docs/arenaown.md gives the real
  limit under `FilesMax`: about 94 files with the longest names, more with
  shorter ones.
- **Arena settings an owner may write read sensibly at any value**
  (oss-server#719). With `OwnerSettings = all` an arena's owner can write
  any unlocked setting, so each reader now gives a sensible result for any
  value, from the smallest integer to the largest:
  - `TurfReward:MaxPoints` below 0 is read as 0.
  - `Soccer:CapturePoints`, `Soccer:WinBy`, `Kill:FixedKillReward`,
    `Kill:PointsPerKilledFlag`, `Kill:PointsPerCarriedFlag`,
    `Kill:PointsPerTeamFlag`, `Kill:JackpotBountyPercent`, `[Cost]`,
    `Lag:PingToStartIgnoringWeapons`, `Lag:PingToIgnoreAllWeapons`,
    `Periodic:RewardPoints`, `TurfReward:RewardModifier`, `Flag:SpawnX`,
    `Flag:SpawnY`, `Flag:SpawnRadius`, `Flag:DropRadius` and the
    `Soccer:SpawnX`, `SpawnY` and `SpawnRadius` settings are worked out
    with wider or saturating arithmetic, and points are held to the range
    a stat can hold. A soccer score is held there too.
  - `Soccer:Reward` pays the winners' points stat the reward the goal
    message shows, and a stat stops at either end of its range instead of
    wrapping round.
  - `Flag:CarryFlags` is read from the same low 8 bits the client settings
    send, so server and client agree on how many flags a player may carry.
  - `Team:SpectatorFrequency` outside 0–9999 is the default frequency.
  - `Kill:EnterDelay` is counted as the client counts it, from the same
    16 bits the client settings send, in abilities, hills, NPCs and Lua's
    `player.spawn`.

  Values inside each setting's meaningful range read as before. A brick
  request for a point outside the map drops no brick.
- **A player refused an arena is sent only where they may stay**
  (oss-server#729). Where both `arenaperm` and arena ownership run, a
  player kept out by one is no longer sent to an arena the other refuses
  them: not to an invite-only arena they are not invited to, and not to an
  arena whose `General:NeedCap` they lack. Before, such a player could be
  sent back and forth between two arenas without end.
- **A player entering an arena as it becomes invite only ends up outside
  it** (oss-server#724). When an arena becomes invite only, or a player is
  taken off its invite list, one who was partway into it, past the check
  that keeps the uninvited out, is now sent to arena `0` as soon as they
  are in, told it is invite only. Before, they stayed in it.
- **A player entering an arena as it closes ends up outside it**
  (oss-server#706). Suspending or archiving an arena, by staff or by its
  owner's discard, now also counts the players on their way into it: one
  who asked to go there and is waiting to go in, or is partway in, is
  counted for `occupied`, so an archive without `move_players` is refused
  for them too. Such a player is kept out, or, if they were already past
  the check that keeps players out, sent to arena `0` as soon as they are
  in, told that it closed. Before, they were neither counted nor sent out,
  and could end up in the closed arena.
- **`get_settings` no longer sends keys named for a password, secret or
  token** (oss-server#710, zone-link 0.27.0 "Locked settings"). A key
  whose name holds `password`, `passwd`, `secret` or `token`, in any case
  and in any section, is a denied setting, and the site is no longer sent
  one when it reads an arena's settings. Before, only `[Modules]` and a
  few `[General]` and `[Misc]` keys (the map, the level files, the score
  group and the capability needed) were left out. A section named for
  one of the words is still sent; only the key counts.
- **A declined record grants no owner capabilities** (oss-server#589). On
  an arena that exists, a record that was declined no longer gives its
  owner any of an owner's capabilities there: the arena is a zone arena,
  which only staff run.
- **Quests see a player go into spectator mode** (oss-server#574, npc
  0.27.0). Going into spectator mode is now a `ship_change` to ship 9, the
  spectator ship, so it ends the player's quest carries even when they keep
  their frequency. A player who enters an arena already spectating, or is
  spectating when its quest engine is built, is added as on a ship and
  then changes to ship 9 at the engine's next step (oss-server#633), so a
  condition such as `ship >= 9` holds for every spectator, however they
  came to spectate. The NPC world sees a spectator as ship 9 too, for a
  dialogue condition on `ship`, where before it saw ship 8, the Shark.
  Before, going into spectator mode was not reported to quests at all.
  Ships 1–8 are unchanged.
- **NPC hit estimates see the arena's bricks as they stand**
  (oss-server#621). With `Brick:CountBricksAsWalls`, an NPC's shots in the
  estimate are now stopped by the arena's live bricks, and no longer by
  bricks long gone. Before, the first estimate for a map kept the walls of
  that moment, bricks included, for every arena with that map until the
  zone restarted.
- **Feature bundles: a module's settings check uses the zone's own load
  limits** (oss-server#600). The throwaway load that checks a bundle's
  settings now gives the main chunk the same 1 s backstop as the zone's real
  load, so a busy server no longer refuses a bundle's settings for a module
  it would run.
- **Owner timers: idle arenas skipped, loading arenas served, public arenas
  share (public)** (oss-server#602). An arena with no timers and nothing
  shown is skipped; a player present when timers are set is synced first, so
  the 10-a-second rate holds; an arena still loading gets its timers on
  release; every all-digit (public) arena keeps its timers in
  arenas/(public)/, as arenaman reads its config.
- **Quests: a ball the zone hands straight to another carrier is theirs**
  (oss-server#595). The handover counts as their carry (`ball_carry`, after
  the previous carrier's `ball_lost`), so a `ball_carry` goal with `to`
  counts it, and their throw is a `ball_drop`: no lost mark from the
  previous carrier is left on the ball.
- **Lua: a module's load gets a 1 s wall-clock backstop** (oss-server#553).
  A module's main chunk, when it is loaded or reloaded, may take 1 s of wall
  time in place of a call's 50 ms, so a module loaded while the zone is
  briefly starved of CPU no longer fails and stays disabled. oss-sandbox is
  pinned to oss-client b0f1096 (`Limits::load_time`).
- Soccer scoring reads `Soccer:Mode` as the client settings do: a number
  from 0 to 6 (`Mode=1` is left/right goals for both), read again when the
  arena's config changes, and still the `GOAL_*` names, which are now
  warned. Its help says to write a number (#572).
- **Quests: a zone ball's carry ends however the zone takes it**
  (oss-server#517, npc 0.27.0). A ball thrown with no quest running, a
  game's end, a lower ball count and a ball placed anew are each fed as a
  `ball_lost`. Each ends the carry and meets no goal, so a later quest's
  `ball_carry` with `to`, a `sustain` or `carried` no longer counts the
  ball. A loss during the engine's own step is still no `ball_drop`.
- Quest host: a flag dropped while no quest runs still ends the carry the
  engine saw begin, so a later quest's `ball_carry` with `to`, `sustain` or
  `carried` no longer counts a flag the player has put down (#575).
- Quest host: a `despawn` by NPC id also drops that attempt's spawns of the
  id still waiting for room (spawns already made stay: #556).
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

- **Soccer: a mid-game switch between two and four teams starts the scores
  again** (oss-server#598). A `Soccer:Mode` change read on a config change
  no longer carries four-team scores into a two-team game, where capture
  points could take a team below 0 and the game could never end. This holds
  when the switch goes through `GOAL_ALL`, which keeps the scores as they
  are until the next mode, and the balls stay in play. A switch that keeps
  the number of teams keeps the scores. Reading the mode again on a config
  change is documented as a departure from ASSS.
- **The bundled zone loads fg_turf** (oss-server#534). New zones load the
  turf flag game module, as the bundled arena.conf already suggested; it
  does nothing until an arena attaches it. An existing zone adds `fg_turf`
  to its own conf/modules.conf.
- **Capture the flag 0.2.3 and Hold the base 0.2.2** (oss-server#551): the
  example modules change only their version, for the bundles whose READMEs
  say "bundle" (website#368).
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
