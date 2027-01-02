# The zone link

The `zonelink` module links a zone to a creator site: a website where owners
look at, and change, their arenas without logging in to the server. It
implements the `zone-link` 0.5.0 spec of
[subspace-extensions](https://github.com/subspace-foundation/subspace-extensions)
(`spec/zone-link.md`), with the bot ops of 0.6.0 (`list_bots`, `set_bots`),
with bots' skill from 0.11.0 and senses from 0.12.0,
`zone_info`'s `play_url` from 0.7.0, owner pack ids from 0.8.0,
arena co-moderators from 0.10.0, arena controls from 0.16.0,
`adopt_arena` from 0.20.1, arena limits from 0.21.0, and staff levels and
`my_rights` from 0.28.0, with each arena's staff line from 0.34.0 (see
[Who may use the link](#who-may-use-the-link)), and the feature settings
dry run from 0.30.0.

- **The zone dials out.** It opens a WebSocket (`wss://`) to the site and keeps
  it open. The zone opens no port and works behind NAT.
- **The zone decides.** The site acts only for players who typed a code from
  the site in this zone (a *binding*), and every request is checked against
  this zone's own groups at that moment.
- **Read, and with the scope `features`, feature bundles.** The site can list
  arenas and read an arena's settings, its map and its level files (LVZ). With
  `Scopes = read, features` it can also install, configure, update and remove
  signed feature bundles (see [Feature bundles](#feature-bundles)).
- **With the scope `arenas`, owned arenas.** Players ask for an arena of their
  own on the site, and staff decide on them there; the `arenaown` module keeps
  the records, and owners may change some of their arena from the site when
  the operator allows it (see [docs/arenaown.md](arenaown.md)).

## Setting it up

1. Add `zonelink` to `conf/modules.conf`. To manage feature bundles
   (`features` in `Scopes`, below), also add `features`, before `lua`.
2. In `conf/global.conf`:

   ```ini
   [ZoneLink]
   Site = wss://site.example/link/v1
   Scopes = read
   ```

3. Give the capabilities in `conf/groupdef.dir/` (the example zone does):
   - `cmd_link` to `default`, so players can bind themselves with `?link`;
   - `zonelink_link`, `zonelink_zone` and `cmd_unlink` to `sysop`;
   - `zonelink_arena` to a group you give per arena in `conf/staff.conf`
     (`[duel]` / `SomeOwner = duelstaff`), for players who may read that
     arena over the link. The owner of an owned arena gets the group
     `arenaowner` there without a staff line (see [arenaown](arenaown.md));
   - the eight arena capabilities (`arena_settings`, `arena_bots`,
     `arena_controls` to `mod`; also `arena_upload`, `arena_features`,
     `arena_privacy`, `arena_comods`, `arena_scripts` to `smod`), which let
     staff use the owner ops at their level (see
     [Who may use the link](#who-may-use-the-link)).
4. Link the zone, one of two ways:
   - **in game:** on the site choose to add a zone and copy the code, then, logged
     in as a sysop, type `?link 7KQ2-M9XD`. That links the zone and you;
   - **in configuration:** put the code in `[ZoneLink] Claim` and restart. That
     links the zone with nobody bound yet.

   Once linked, **remove the `Claim` line** from `global.conf`. A used code is
   worthless to anyone else, but a stale line misleads the next operator, and
   if the link is ever revoked the zone would try the dead code again.

`?link` alone says how the link stands.

## Who may use the link

Since zone-link 0.28.0 every link op that changes or reads one arena needs a
named capability in that arena's scope, and the zone checks it at each
request. A capability holds in an arena when **any** of the player's groups
that count there has it: their zone-wide group (`staff.conf` `[(global)]`,
or `default`), the staff list's group for that arena (`[<arena>]`), and in
an owned arena `arenaowner` for its owner or `arenacomod` for a co-mod while
its record is active. On top of their groups, the record grants its owner
the `smod` arena capabilities (for an inactive record only far enough to
get the op's own state answer) and an active record's co-mods the `mod`
ones.

| Capability | Level | Ops |
|---|---|---|
| `arena_settings` | mod | `set_arena_settings`, `arena_content`, `set_arena_feature_settings`; and the read ops in that arena |
| `arena_bots` | mod | `list_bots`, `set_bots` |
| `arena_controls` | mod | `arena_controls`, `restart_arena`, `cancel_restart`, `set_arena_messages` |
| `arena_upload` | smod | `set_arena_map`, `add_arena_file`, `remove_arena_file`, `set_arena_pack` |
| `arena_features` | smod | `install_arena_feature`, `remove_arena_feature` |
| `arena_privacy` | smod | `set_arena_privacy` |
| `arena_comods` | smod | `add_arena_comod`, `remove_arena_comod` |
| `arena_scripts` | smod | `set_arena_script`, `remove_arena_script`, `set_arena_script_enabled`, `wipe_arena_script_data` (a co-mod never has it) |

`zonelink_zone`, `zonelink_link`, `zonelink_features` and `zonelink_arenas`
count **only in the zone-wide group**: a staff list line for one arena never
gives them. Zone-wide `zonelink_arenas` still allows every owner op in every
arena, and since zone-link 0.43.0 the read ops (`get_settings`, `get_map`,
`list_files`) in every arena too, and `list_arenas` reports `may_edit`
for it on every arena: staff who may write an arena may read it.
`zonelink_features` allows the owner feature ops. The operator's
switches (`OwnerWrites`, `OwnerControls`, `[Features] OwnerMay` and
`OwnerList`) still apply as before, to staff too, with two exceptions:
`set_bots` skips `OwnerWrites` for a player whose zone-wide group has
`arena_bots` or `zonelink_arenas`, and `OwnerControls`' `discard`
(zone-link 0.40.0) is for the owner alone, since staff archive and revive
whatever it says.

So with the shipped groups a zone mod may change any arena's settings, bots
and controls over the link, and a player the staff list makes `smod` for
`duel` may do everything an owner does in `duel` and in its numbered copies
such as `duel2`, and nothing elsewhere. The staff list counts by the
arena's base name (zone-link 0.28.1), as in the game:

- a staff list section names a base name and covers its numbered copies:
  `[duel]` covers `duel`, `duel2` and so on;
- public arenas, whose names are all digits (`0`, `1`, ...), take the
  `[(public)]` section;
- a section under a name that ends in a digit (`[duel2]`, `[0]`) never
  counts, over the link or in `my_rights`.

Only records stop at the exact arena: over the link, an owner or co-mod
acts only in the arena their record names, never in its numbered copies
(in the game numbered copies still share the base name's owner and
co-moderators).

`my_rights` (scope `read`) tells the site what the binding's player may do:
their zone-wide group with its level and capabilities, and each arena where
they have a staff list group or own a record that is not declined, with
the group they are reported in there, its level, where it comes from
(`zone`, `staff`, `owner` or `comod`), the record's state, and the
capabilities that hold there. Since zone-link 0.34.0 each arena also gives
the staff list's line for the player there on its own, in `staff` (its
group, level and arena capabilities, or `null` when there is none): the
other members merge every group that counts there, a record's included,
while a staff line also covers the arena's numbered copies, where a record
does not count, so in a numbered copy that has no entry of its own the
capabilities that hold are the zone-wide group's and `staff`'s. A group's level is `default`, `mod`, `smod`
or `sysop`: the built-in groups as named (`god` ranks as `sysop`),
`arenaowner` as `smod` and `arenacomod` as `mod`. A group of the zone's own
ranks one level above the highest built-in group it has a
`higher_than_<group>` line for (`higher_than_default` makes it a `mod`,
`higher_than_mod` an `smod`, `higher_than_smod` a `sysop`), and `default`
with none.

## Feature bundles

With `Scopes = read, features`, a player whose global group has
`zonelink_features` can manage feature bundles from the site. The zone must
load the `features` module, listed before `lua` in `conf/modules.conf` (the
example zone's file has it commented out); without it every install fails
with `internal`, and the link warns at start. The zone installs only bundles
that are:

- fetched from `[Features] Sources` (https origins; default
  `https://subspacefoundation.com`; the zone dials a listed host at whatever
  address its name resolves to, so list only public hosts you trust), and
- signed by a key in `[Features] Keys`.

An install's arena scope names config folders: a feature goes in
`arenas/<name>/arena.conf` for each arena it names, and an arena reads its
config from its base name's folder, its name without trailing digits. So
`install_feature` names `duel` to reach `duel`, `duel1`, `duel2` and every
other `duelN` arena; a name whose base name differs from it, such as `duel1`
or the public arena `0`, is refused (`bad_request`, before the fetch, naming
the folder that arena reads). Public arenas read `arenas/(public)/` and take
these features only zone-wide. An `update_feature` of a feature installed
for such a name before this check is refused too: remove it and install it
again under the base name. `install_arena_feature` (zone-link 0.44.0,
Numbered arenas) is `name_refused`, before the fetch, in an arena whose
name ends in a digit, other than the public arena `0`: such an arena
(`duel2`, `1`) loads its base name's configuration, so the feature would
run in every arena of that base name. In `0` it runs in every public arena.
An owner feature installed in such an arena before that can still be
configured, updated and removed. Every write to a public arena, `1` as
much as `0`, lands in `arenas/(public)/`, even when an `arenas/1/arena.conf`
exists, since the zone reads that folder for no arena.

An op that adds a feature's module to an arena it did not run in clears
the module's section there first (zone-link 0.27.0, Applying):
`install_feature` in each of its arenas, or for scope `"zone"` in each
arena the zone has (and `arenas/(public)/` whenever it has an
`arena.conf`, whether or not a public arena runs),
`install_arena_feature` in its arena, and an `update_feature` that takes a
feature from a version without a module (a pack-only one) to one with a
module, in each arena the feature runs in. An arena is cleared only if it
will run the module once the op's lines are written: for scope `"zone"`,
one that sets its own `[Lua] Modules`, or reads the zone's defaults' (it
includes `arenas/(default)/arena.conf`, directly or through another file,
or has no `arena.conf` of its own); an arena that does neither won't run
it, and its section is left as it is. Every key of the module's
section goes from the arena's own `arena.conf` (not from a file it
`#include`s) and from its owner's values, in the same transaction as the
op's own settings, so the module reads only what its installer wrote; a
rollback puts them back. The section was not
[locked](arenaown.md#locked-settings) while the module did not run there,
so an owner may have written keys into it with `OwnerSettings = all`; an
owner's settings write that began before the op and comes to its turn
after it is refused (`forbidden`). While an op that cleared an owner's
values is under way, nothing else writes that owner's files, since its
rollback would put them back as they were: an owner write that changes
them (settings, map, files or pack, from a site, `?ownerset` or the
assistant) is refused `busy`, and a pending map waits for the next check.
Each arena that lost keys is logged as
a warning naming them: staff who want a key they wrote there by hand set
it again after the op. An update that
keeps its module, `configure_feature` and `set_arena_feature_settings`
clear nothing. A module may not take the id of a settings section the
server reads itself (a ship's, `Flag`, `Soccer`, `General`, `PrizeWeight`
and the rest, or a native module's): clearing it would take out the
staff's own settings, so such an install is refused `unmet` with
`module_taken`, as for a native module, with no `have`. A feature
installed before this check whose module has such an id is still updated
(an update that keeps its module adds it nowhere), but an owner's
`install_arena_feature` of it is refused the same way. A failed rollback
keeps the owner's files held, across restarts, until `?features unblock`
([Known limits](arenaown.md#known-limits)). A module staff name in an owned arena by hand is not
cleared: when it starts, the log warns of any keys the arena's owner wrote
into its section, which the module reads until they are taken out of the
arena's `owner.json` and `owner.conf`.

`Sources` may also list a plain `http://` origin on the zone's own machine,
for testing against a Hub or site service running there: the host must be
written exactly `localhost`, `127.0.0.1` or `[::1]`, with an optional port
(`http://localhost:8080`), the same loopback rule as `[ZoneLink] Site`'s
`ws://`. The zone fetches it in plain TCP from that loopback address (it
never looks the name up), with the same redirect, time and size limits; a
redirect still goes only to a listed origin. Any other `http://` entry is
ignored with a warning. Being local earns a source no trust: its bundles must
still be signed by a key in `Keys`, so a local test lists its own scratch key
there:

```ini
[Features]
Sources = https://subspacefoundation.com, http://localhost:8080
Keys = <the scratch key's 64 hex digits>
```

`Keys` is a comma-separated list of Ed25519 public keys, 64 hex digits each.
When it is not set, the zone trusts the Foundation's feature-signing key, the
one the official bundles on subspacefoundation.com are signed with:

```ini
[Features]
Keys = acdb59af9c06a1dff83ebb60cc0e84ea889315a8454078b15c985de3b0d80aad
```

The example zone's `global.conf` lists it. To trust another publisher too,
add their key after a comma. To trust only your own, replace the list. An
empty `Keys =` trusts no one, so no bundle installs. An entry that is not a
key is ignored, with a warning in the log.

### Pack-only features

A bundle may be only a pack, with no module (feature-bundle 0.3.0): a
client-side feature such as a HUD. It goes through the same fetch, signature,
checks and journal as any bundle, but nothing runs on the server:

- **Installing** copies its pack into `packs/` and lists it in the chosen
  arenas, or zone-wide in the default arena, Required or Optional as the
  install asks. Players who are online hear of it at once.
- **It has no settings** but its [pack choices](#pack-choices) and its
  pack's [look](#a-packs-look): any other setting given to it is
  `bad_settings`.
- **Updating** lists the new pack where the old one was, Required or
  Optional as before. An update to a version with a module is checked as an
  install is. An update that drops an installed module is refused
  (`module_changed`).
- **Removing** takes the pack off every list. The archive stays in `packs/`
  until the next start, as for any feature.
- `list_features` reports each arena `running` or `stopped`, as the arena
  is, and `feature_log` has no lines.

### A pack's signature

A bundle may carry its pack's signature (feature-bundle 0.13.0, "The pack's
signature"). When it verifies against the pack's archive, the install or
update writes it beside the archive as
`packs/<pack id>-<version>.pack.sig`, in the same journaled transaction as
the archive, and the feature's record says the feature **vouches** for it
(zone-link 0.42.0). Players whose clients ask for signatures get that pack's
entry signed.

- **None, or one that fails:** the install or update still succeeds, and the
  pack is sent unsigned. A failing signature is a warning in the log, under
  `features`, with the reason. The file beside the archive is removed, unless
  another installed feature that uses the same archive vouches for it. That
  includes a file you placed there by hand, which a verified one also
  replaces.
- **Several features, one archive:** the file stays while any installed
  feature that uses the archive vouches for it.
- **Removing** a feature, or updating it to another pack or to none, ends
  its vouching but leaves the file, as it leaves the archive, while the zone
  runs (a connected player may still be fetching it). At the next start, an
  archive in `packs/` that no installed feature and no `[Packs]` entry names
  is deleted, and its signature file with it.
- **Rollback:** a failed install or update puts the file back as it was, or
  its absence, and the records with it, and so does a rollback at start.
- **Adding an owner's arena** to an installed feature fetches nothing and
  leaves the file alone.

A pack the zone loads after the op, such as a new install's, is sent with
the file as the op left it. A pack the zone had already loaded keeps the
signature it loaded with until the zone restarts.

### NPC packs

A bundle of kind `"npcs"` is an NPC pack (feature-bundle 0.9.0): NPCs,
places, spawners, quests, rewards and loot that the zone's NPC engine reads.
The zone must load the `npc` module, which gives it the native capability
`npc` 1 that an NPC pack's `[requires] server = ["npc>=1"]` names; without
it the install is `unmet`. A data-only NPC pack, one with no module, goes
through the same fetch, signature and journal as any bundle:

- **Checking** reads every NPC file. A pack whose files do not pass is
  refused with `invalid_bundle`, its `check` code `npc_pack_invalid`, with
  the file and the inner code (`wrong_type`, `unknown_key`, ...).
- **Installing** unpacks it under `features/<id>/<version>/` and adds that
  folder to `[Npc] Packs` of each arena it reaches, after the arena's own
  packs and after the features' folders already listed there, which keep
  their places. The arena's NPC world is built again from the new list with no
  restart, and the pack's `server/spawners.toml` fills it; its NPCs stay in
  that arena. Installed zone-wide, it goes in the default arena's list, and
  an arena that includes `arenas/(default)/arena.conf` with no `[Npc] Packs`
  of its own takes it from there, as it does a zone-wide module.
- **Its client half**, if it has a pack, is listed in `[Packs]` as any
  feature's pack is.
- **Several packs in one arena** combine into one world, the arena's own
  packs and every NPC pack feature that reaches it: their files are read
  together, as one pack. They may not share a file: two packs with the same
  `server/places.toml`, `server/spawners.toml`, `server/rewards.toml` or NPC
  file would leave the arena with no world. So **checking** builds, for each
  arena the install or update reaches, a throwaway world from the
  `[Npc] Packs` the store would write there: the arena's own packs, the
  features' folders in their order with this one in them (in place of an
  earlier version of it), and the zone-wide features' folders the store adds
  to an arena once a feature reaches it. An arena is read from its base
  name's folder, as it runs (`0` from `(public)`, `duel2` from `duel`), and
  a zone-wide pack is also checked against `arenas/(public)/arena.conf`,
  whether or not a public arena runs. The build uses the arena's map,
  limits, reserved ships and settings, as the arena's own build does. If it
  does not build, the install or update is refused (`load_failed`, at
  `checking`, with the arena and the problem) and nothing changes. An arena
  owner's `install_arena_feature` is checked the same way for the owner's
  arena, whether it installs the pack or adds the arena to one installed,
  and refuses an NPC pack with hooks. Places and spawners are not
  merged or renamed: give each pack its own files.
- **Results** (standings, flags and quest state) are kept by each NPC pack
  under its own pack id, whichever pack in the arena earned them: two packs
  with a faction of the same name keep two. Record times and experience are
  the zone's, not any pack's: a record is each player's best time on a named
  board, which every pack reads and adds to (the lower time wins), and
  experience is one zone-wide total per player. A feature's NPC pack id is
  its feature id: its folder `features/<id>/<version>` gives `<id>`, not the
  version, so results carry across updates, and two features keep theirs
  apart. Installing, removing or reordering an arena's packs moves no one's
  results: a pack removed and installed again finds them where it left
  them. The arena's first pack still names the arena's world and its HUD
  progress track: the track shows the zone's one experience total, so it
  would show the same under any pack's name. `[Rpg] EntryFlag` reads a
  bare name as the first pack's flag, and `<pack>/<flag>` as that pack's,
  for any pack the arena runs (at that pack's own scope), as quest
  conditions name it. A title or look a quest grants is its own pack's
  reward of that id, whichever pack the quest is in. A banner named by a
  bare key still resolves against the first pack's rewards
  (subspace-extensions#497); one named `<banner pack>/<key>` is that
  banner pack's, as before.
  Results the first pack kept for another pack's quests, before each pack
  kept its own, move to that pack only if it has none of its own there;
  record times kept in any pack's quest state are folded into the zone's
  records once, the lowest winning.
- **Updating** puts the new version's folder in place of the old in
  `[Npc] Packs`, and the world is built again from it. The rebuild ends the
  arena's live NPCs and quest runs, as any change to `[Npc] Packs` does: a
  quest under way ends as failed, and its players' record of it stays; the
  spawners fill the new world.
- **Removing** takes the folder off `[Npc] Packs`, and its client half off
  `[Packs]`. The world is built again from the packs left, ending live runs
  as an update does; an arena left with no NPC packs drops its world and its
  NPCs. Players' stored progress is kept, for a later install of the same
  feature.

An NPC pack with hooks, a module with `npc = true`, is refused for now
(`load_failed`, at `checking`): the Lua host cannot yet run NPC hooks
(oss-server#305).

A mode bundle's `arena/` map and level files are not written into its arenas
yet: once an install or update is done, the zone says so in the log
(target `features`), and the mode runs on the arena's own map.

### Pack choices

A bundle may name choices for its pack in `[pack_settings]`
(feature-bundle 0.5.0). In this version there is one, `layout`: one of the
ready-made HUD layouts its pack lists in `[[layout]]` (pack-format 0.4.0).
The zone checks it with the bundle: a `[pack_settings]` without a pack, a
pack that offers no valid layouts (`no_layouts`), a module setting of the
same name (`pack_setting_clash`), and `[owner] settings` that name `layout`
with `min`, `max` or a choice that is not one of the pack's layouts
(`owner_mismatch`) all refuse the bundle. `[owner] settings` of a pack-only
bundle may name only its pack choices.

The values are settings like any other in `install_feature`,
`configure_feature`, `update_feature` and the owner ops, but they never
reach the module's config: a value must be one of the pack's layout ids,
compared exactly (`invalid`), and the zone writes each arena's value (the
zone's, with the arena's own on top) into the pack's settings store as
`feature.layout` (zone-link 0.9.0). Those writes are part of the op: they
are in its journal, and a rollback puts the store's keys back as a new
revision, since a store's revision never goes back. Removing the feature,
or unsetting the value, deletes the key. Players in the arena get the new
`SETTINGS` at once. A player's own `SETTINGS_SET` that names a `feature.`
key is `denied`, staff included (pack-settings 0.2.0).

An update whose pack no longer lists a stored layout drops it (it shows in
`migrated` as dropped), so the pack falls back to its first layout, and the
feature's log gets `layout "<id>" is not in <pack id> <version>; using the
default.` for each arena of that target.

An arena created later, such as a newly owned one, gets its keys when it is
created, written and journaled as an op's are. If an op is applying at the
time, they are written once it finishes.

### A pack's look

A pack may declare a **look** (pack-format 0.5.0): knobs in `[[setting]]`
such as team colours, a banner style or a panel size, and art in
`[[variant]]` that a `variant` setting switches between. The zone reads the
look of a feature's pack when it checks the bundle, and each look setting
becomes a setting of the feature named `look.` and its key
(`look.team_colors`), in a bundle with a module or without one (zone-link
0.18.0). A `[[setting]]` or `[[variant]]` that breaks a rule leaves the pack
valid, with no look settings, or no variants.

- **Values** are the setting's text form: a colour `#F5D04A`, a number
  `1.25`, a `bool` `1` or `0`, an anchor `br` or `br,-16,8`, a choice's or
  variant's id, and for a `per_team` setting each team's value separated by
  `;` with no spaces. A value the setting doesn't read (outside its range,
  not in its palette, not one of its choices or of its set's variants, too
  long a text) is `invalid`, and `look.` with a key the pack doesn't declare
  is `unknown`. They are checked after the pack choices, in the order of the
  pack's `[[setting]]`.
- **In the store.** As for pack choices, the zone writes each arena's
  values, the zone's with the arena's own on top, to the pack's settings
  store as `look.<key>` in one form whatever form it was given in (colours
  upper-case, an anchor alone when both offsets are 0, no trailing zeros),
  and deletes the key when neither sets it, so the pack uses its default.
  The writes are part of the op, journaled and rolled back with it, and
  players in the arena get the new `SETTINGS` at once. A player's own
  `SETTINGS_SET` that names a `look.` key is `denied`, staff included, and
  the store keeps room for every look setting not yet set, so players'
  own keys can't crowd the look out (pack-settings 0.4.0).
- **Updates.** A value the new version's pack doesn't read (the setting is
  gone, or no longer takes it, such as a variant the pack dropped) is
  dropped, shown in `migrated` as dropped, and the feature's log gets
  `look.<key> "<value>" does not fit <pack id> <version>; using the zone's
  or the default.` for each arena of that target.
- **Owners** set a look setting only when the bundle's `[owner] settings`
  names it as `look.<key>`, within its `choices` (for a `choice` or
  `variant` setting) and its `min` and `max` (for an `int`, `number` or
  `scale` one), for every team of a `per_team` value. Anything else an
  owner gives is `not_owner` or `invalid`.
- **Text.** `[Features] OwnerLookText`, `on` by default, lets owners set the
  `text` look settings that `[owner]` names. With `off`, an owner's text
  look setting is `not_owner`; staff are not affected. Any other value is
  `on`, with a warning in the log.
- **The site** gets the pack's look in `list_features` and in an owner's
  feature entries, as `look` (`settings` and `variants`), so it can draw the
  controls without the pack.
- **Every accepted look write is logged**: the op, the feature, who (binding
  and player), the arena, the pack and the keys.

```ini
[Features]
OwnerLookText = on   ; off keeps owners from setting a pack's text
```

### The zone's own packs

The packs on the zone's own list (global `[Packs]`, without the entries the
features store adds for features' packs) have a look too, which staff see
and set with two ops in scope `features` (zone-link 0.23.0):
`list_zone_packs` (also with global `zonelink_zone`) reports each pack the
zone serves, sorted by id, with its look and the values set for the zone and
for each arena folder; `configure_zone_pack` sets values for `"zone"` or one
arena, with `preview`. Values are checked as a feature's look settings are,
and an op without `preview` changes features: `busy` and `blocked` apply, it
is journaled and rolled back like a feature op, and it goes in the audit log
under the pack's id and version.

- **Where they are kept.** In the configuration, in `[Look:<pack id>]`:
  the zone's in `arenas/(default)/arena.conf`, an arena's in its own
  `arena.conf` (arenas named alike, `duel` and `duel2`, share it, as they
  share their configuration; the public arenas' folder is listed as `0`).
  An operator may write them by hand. A value the file can't keep as given
  (spaces at either end, a `\` at the end) is `invalid`. The op
  writes the section at the end of the file and leaves the rest as it was;
  for an arena without a file of its own it makes one that starts with an
  `#include` of the file the arena read until then.

```ini
[Look:example.zone-hud]
look.credits = top_right
look.accent = #FF8800
```

- **In the store.** Each arena's store for the pack gets the zone's values
  with the arena's own on top, written as a feature's look settings are,
  except in an arena where a feature with the same pack id runs, or one
  sharing its store (`duel2` with `duel`): there the feature's look settings
  apply, so a feature installed in one arena changes the look of no other. The zone writes the stores at start (once the pack
  settings module is loaded), when an arena comes into existence, in
  `configure_zone_pack`, and in every feature op.
- **Another version.** A value the served version doesn't read is kept,
  left out of `list_zone_packs` and of the stores, and logged at start;
  `configure_zone_pack` removes it from the target it writes. A pack taken
  off the list keeps its values and its keys are deleted from the stores,
  until it is listed again.
- **Owners** have no way to set a zone pack's values in this version: only
  staff with `zonelink_features` do. A player without it is `forbidden`.

### Features for arena owners

By default (`[Features] OwnerMay = none`) only `zonelink_features` lets a
player change features. With `OwnerMay = listed`, the owner of an active
[owned arena](arenaown.md) may also install, configure and remove the
features whose ids are on `[Features] OwnerList` (comma-separated) and whose
manifests have an `[owner]` table, in that one arena, through the arena ops
`install_arena_feature`, `set_arena_feature_settings` and
`remove_arena_feature` ([Owner features](arenaown.md#owner-features)), and
since zone-link 0.29.0 picks the pictures of a feature's graphics slots
with `set_arena_feature_graphics` ([Feature
graphics](arenaown.md#feature-graphics)); staff with `zonelink_features`
may pick in any arena. Since
zone-link 0.5.0 an owner's use of the scope-`features` ops is refused with
`owner_route_removed`; staff use is unchanged. Since zone-link 0.30.0
`set_arena_feature_settings` takes `dry_run`: the zone checks the settings
as the write would and answers the `changes` it would make and every
problem as `refused`, without changing, logging or counting anything (a dry
run is not held against `WritesPerMinute`, and never keeps another feature
op waiting). List only features you would accept in any owner's arena. `any` is reserved for a later version and, like
any value the zone doesn't know, means `none`, with a warning in the log.

## Players

A player gets a code on the site ("link me in this zone") and types `?link
<code>` in the zone. Only players logged in with a verified password can do
this, since anyone can type an unverified name. A binding by itself gives no
rights:

| The player's group has | They may open |
|---|---|
| `zonelink_zone` (globally) | every arena |
| `zonelink_arenas` (globally, zone-link 0.43.0) | every arena |
| `zonelink_arena` (in that arena) | that arena |
| none of these | the arena list only |

Taking someone out of a group takes effect on their next request.

## What the site sees

| Operation | Gives |
|---|---|
| `zone_info` | the zone's `[Directory] Name`, software, player count, and `play_url` when `[ZoneLink] PlayUrl` is set ([Join links](#join-links)) |
| `list_arenas` | arenas with a folder under `arenas/` plus running ones (not template folders such as `(default)`), players, whether you may open each, map name, size and SHA-256 |
| `get_settings` | an arena's settings after includes, except all of `[Modules]` and `General:Map`, `General:LevelFiles`, `General:ScoreGroup`, `General:NeedCap` and `Misc:LevelFiles` |
| `get_map` | the arena's map file, up to 2 MiB |
| `list_files` | the arena's level files with size and SHA-256 |

Keep passwords and tokens out of arena configuration: `get_settings` sends it.

### Chat from the site

With `ChatTokens = 1` in `[ZoneLink]` (default 0), a page on the site can
log a signed-in account in to the zone's chat as its bound name, with a
short-lived chat token instead of the password (zone-link 0.26.0). It goes
through the `webstatus` chat bridge; see
[Logging in from a site account](webstatus.md#logging-in-from-a-site-account).
A token login is never a verified password (a MUST since zone-link 0.30.0):
it gets no staff group, and `?passwd` refuses it while
`RequireAuthenticationToSetPassword` is on (the default).

With a biller as the zone's authenticator, tokens log in only with
`[Billing] TrustedLogins = 1` (default 0): a token login then goes to the
biller as a trusted login (zone-link 0.38.0, "Token logins through a
biller"), never as a password. It may only read: for the rest of its session
the zone forwards to the biller `?find`, `?squad`, `?squadlist` and a bare
`?chat`, and none of its banner or demographics, and refuses `?password=`,
the squad commands that change a squad and `?chat=` with a message.
`oss-biller` honours a trusted login only from a zone that holds a non-empty
password or key alone, never makes an account for one, and refuses the same
commands itself. See
[Logging in from a site account](webstatus.md#logging-in-from-a-site-account).

### Join links

If players can play the zone from a web page, set where in `global.conf`:

```ini
[ZoneLink]
PlayUrl = https://play.example.org/zone
```

`zone_info` then has `play_url` in every scope (zone-link 0.7.0), and the
site links a player into an arena as `<PlayUrl>?arena=<name>` (`&arena=`
when it already has a `?`). It has no default. A `PlayUrl` must be
`https://` in lower case, with a host of letters, digits, `.` and `-`, and
optionally a port from 1 to 65535. It may have no credentials and no `#`,
and must be 9 to 512 characters of printable ASCII with no space (anything
else percent-encoded). A value that breaks these rules is left out of
`zone_info`, with a warning in the log when the link module loads.

## Unlinking

- `?unlink`: the zone tells the site and forgets the link (deletes the state file).
- `?unlink <name>`: removes that player's bindings.
- The site can revoke the link, or reject the zone's proof (`unauthorized`,
  for example after the site lost or reset its records). Either way the zone
  forgets the link, logs an error under `zonelink`, and stops dialling until it
  is linked again with a new code.

## Owned arenas

With `arenas` in `Scopes` and the `arenaown` module loaded, the site can ask
for arenas on players' behalf, and staff (global `zonelink_arenas`) can
approve, decline, suspend, archive, revive and transfer them.
[docs/arenaown.md](arenaown.md) has the policy and what each state means.

Since 0.21.0 the limits bind players, not staff: staff requests skip
`PerPlayer` and `PerDay`, and staff make an arena for anyone with
`create_arena`. Staff give one player a limit of their own with
`set_arena_limit` and list them with `list_arena_limits`;
`list_my_arenas` tells each player their limit (`per_player`, `null` for
staff). See [Limits](arenaown.md#limits-staff-and-players-own-limits).

With owner writes turned on (`[Arenas] OwnerWrites`), the owner of an active
arena may also change its listed settings (`[Arenas] OwnerSettings`,
which since zone-link 0.31.0 may go on in `OwnerSettings2` to
`OwnerSettings16`, see [Several keys](arenaown.md#several-keys), and since
0.27.0 may begin with `all`, every setting that is not locked, see [Every
setting](arenaown.md#every-setting)), its map
and its level files (`set_arena_settings`, `set_arena_map`, `add_arena_file`,
`remove_arena_file`), see what they set (`arena_content`),
and read their own arena's settings, map and level files as if they had
`zonelink_arena` there. `set_arena_pack` is refused for now: owner packs are
not offered yet. See [Owner writes](arenaown.md#owner-writes).

With owner scripts turned on (`[Arenas] OwnerScripts = on` and `scripts`
on `OwnerWrites`), the owner, and staff, may also keep up to 8 Lua scripts
in an arena (`set_arena_script`, `remove_arena_script`,
`set_arena_script_enabled`, `wipe_arena_script_data`); anyone with
`arena_settings` there, co-mods included, reads them (`list_arena_scripts`,
`get_arena_script`, `arena_script_log`). A zone that loads `lua` runs
them; a script's state is `off` while owner scripts are off, or while the
zone's staff have stopped them with `?ownerscripts`, which lasts until the
zone restarts. See [Owner scripts](arenaown.md#owner-scripts) and
[Stopping them](arenaown.md#stopping-them).

The owner, or staff, may also name co-moderators (`add_arena_comod`,
`remove_arena_comod`), who change the arena's settings, feature settings and
bots as the owner does, and nothing else. See
[Co-moderators](arenaown.md#co-moderators).

With `[Arenas] OwnerControls` set, the owner, co-moderators (all but the
privacy) and staff may also run the arena: `arena_controls` reads its
controls, `set_arena_privacy` makes it open, invite only or hidden,
`restart_arena` restarts it now or sets a restart for later
(`cancel_restart` drops it), and `set_arena_messages` sets a greeting and
timed messages. `list_arenas` leaves hidden and invite-only arenas out for
players who aren't shown them. See [Arena controls](arenaown.md#arena-controls).

### Bots

On a zone that runs the [bots](bots.md) module, the site can see and manage
an arena's bots: `list_bots` and `set_bots`, in scope `arenas`. They are the
Bots pack's requests carried over the link: the same limits, names, teams,
match sizes and placement, and the same bots, which players in the arena
holding the pack see at once. A zone without the module leaves them out of
`hello` and answers `unknown_op`.

- **Who may.** Since zone-link 0.28.0 a player with `arena_bots` in that
  arena's scope: the owner of an active arena and its co-moderators, staff
  whose group there has it (a zone mod, or one the staff list makes a mod
  for that arena), and staff whose zone-wide group has `zonelink_arenas`,
  in any arena that exists, owned or not. `set_bots` also needs `bots` in
  `[Arenas] OwnerWrites`, unless the zone-wide group has `arena_bots` or
  `zonelink_arenas`. `managebots` doesn't count: a right in the game is not
  a right over the link.
- **The per-minute limit.** Each `set_bots` that gets past the arena being
  live counts towards the arena's `[Arenas] WritesPerMinute`, shared with
  the owner writes and owner feature ops, from staff too. `list_bots` doesn't
  count. Over the link there is no burst of the player's own.
- **All or nothing.** A `set_bots` carries 1 to 16 changes (`add`, `remove`,
  `remove_all`, `set`, `match`). Each member is bounded before anything else
  (names, ships, teams, priorities, routes and regions); then every change is
  checked in order against the arena as the ones before it left it. The first
  that fails is the error, with its `index`, and nothing changes. Otherwise
  the zone makes them all and places the arena's bots again once: a new bot
  that is to play starts its program at once. When it can't (no
  `Bots:Program`, no address), the request is `bots_off` and nothing changes.
- **The log.** In an arena with a record, a `set_bots` is one `changed`
  event, `{"what": "bots", "added", "removed", "set", "matches"}`.
- **Names.** The site always names a new bot. A name a player the zone knows,
  an account or any bot has is `name_taken`.
- **Fill bots.** The ops see and change only the bots that players added.
  The zone's fill bots, which it adds itself under `Bots:FillTeams` (see
  [Filling teams](bots.md#filling-teams)), are left out of both ops'
  answers (the arena's `bots`, and the `zone_bots` and `your_bots` counts,
  after a `set_bots` too), and `set_bots`'s `remove` and `remove_all` never
  touch them.
  The limit checks count only added bots, as `LIST`'s `max` does; when a new
  bot is placed where the arena's or the zone's limit is already reached, a
  fill bot is taken out to make room for it, in that arena or another, and
  arenas whose fill bots made room are filled again once every change is
  in. A fill bot's name still counts as taken.

Every change is an event in the zone's public arena log, numbered from 1. The
zone sends each event to the site as an `arena_event` frame, right after the
`res` of the request that caused it, with the arena's record as it is when
sent. A site that keeps the log should:

- **send `arena_after` in `ready` when it reconnects**: the highest `seq` it
  holds. Before any other `arena_event` on that connection the zone sends
  the events after it, oldest first, at most 2000, and never one twice;
- **call `arena_log` with `after` when it receives 2000 at once**, to read the
  rest, 200 at a time.

Each owner write that succeeds is a `changed` event. Only a site that sends
`arena_changes: true` in `ready` is sent them, live and in the catch-up
(where the 2000 counts the frames sent), and `arena_log` includes them only
with `with_changes: true`.

A site that sends no `arena_after` gets only the events from then on. An
`arena_after` that is not a whole number from 0 to 2^53 − 1 (written without
a fraction or exponent) is a malformed frame, and the zone drops the
connection. The zone keeps the whole log; see
[Where it is kept](arenaown.md#where-it-is-kept).

## Where things are kept

`[ZoneLink] StateFile` (default `data/zonelink.json`) holds the zone id, the
secret the site gave it and the bindings, readable only by the server's user.
Anyone with the file can act as the zone towards the site, so back it up like
a password and never publish it. Every request is logged under the `zonelink`
target with the player, the operation, the arena and the outcome.

## Limits

Frames up to 4 MiB, maps up to 2 MiB, 8 requests in progress at once. When the
site can't be reached the zone tries again after 1 s, doubling to 5 minutes.

## Known limits

- **Reads run on the game thread.** Maps and level files are read, and hashed,
  inside the game loop; listing arenas reads every arena's map. That is fine
  for zones with tens of arenas and maps of a few hundred kilobytes, but a zone
  with many large arenas will feel a hitch on each `list_arenas`. Owner
  writes fetch and check their files off the game thread; moving the reads
  off it too, with a cache, is still to do.
- **The state file** is written to a temporary file, flushed and renamed over
  the old one, but the folder itself is not flushed, so a power cut right after
  linking can lose the new link (link again with a new code). On Windows the
  file gets the folder's default permissions, not owner-only: keep the zone
  folder private there.
