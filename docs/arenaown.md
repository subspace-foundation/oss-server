# Owned arenas

The `arenaown` module lets players own an arena: they ask for one on a
linked creator site, the zone makes it from a template, and the owner gets
the group `arenaowner` in that arena, and only there, and may name a few
co-moderators who look after it with them. Staff decide on
requests, suspend, archive, revive and transfer arenas from the site, and
an owner may change some of their arena from there (owner writes). It
implements the arena ownership part of the `zone-link` 0.5.0 spec of
[subspace-extensions](https://github.com/subspace-foundation/subspace-extensions)
(`spec/zone-link.md`, "Arena ownership"), with co-moderators from 0.10.0 and
[arena controls](#arena-controls) from 0.16.0 and
[adopting](#giving-an-arena-from-the-configuration-an-owner) from 0.20.1; why the policy is what it is is in
[ADR 0002](adr/0002-arena-ownership.md).

## Setting it up

1. Link the zone ([docs/zone-link.md](zone-link.md)).
2. Add `arenaown` to `conf/modules.conf`, and `arenas` to the link's scopes:

   ```ini
   [ZoneLink]
   Scopes = read, arenas
   ```

3. Give `zonelink_arenas` to the groups whose members decide on owned arenas
   (the example zone gives it to `sysop`). It counts only in a player's
   **global** group.
4. Look at the `[arenaowner]` group in `conf/groupdef.conf`
   (`groupdef.dir/arenaowner`): it is what an owner may do in their arena,
   on top of the default group. Never give it `zonelink_features` or
   `zonelink_arenas`. The example zone gives it `managebots`, so an owner
   may manage bots in their own arena ([Bots](bots.md)). The
   `[arenacomod]` group (`groupdef.dir/arenacomod`) is the same for the
   arena's [co-moderators](#co-moderators); the example zone gives it
   `managebots` too.
5. Keep at least one template in `arena-templates/` (the example zone has
   `arena-templates/default/`). A template is an arena folder: the zone copies
   it whole to `arenas/<name>/` when an arena is made.

## The policy

In `conf/global.conf`; every key is optional and these are the defaults.

```ini
[Arenas]
Mode = auto
PerPlayer = 1
PerDay = 5
Templates = default
ArchiveAfterDays = 30
Reserved =
CoModsMax = 5
OwnerControls =
InvitesMax = 50
MessagesMax = 5
MessageMinSecs = 300
RestartsPerHour = 4
```

| Key | Meaning |
|---|---|
| `Mode` | `auto`: a request that passes every check is approved at once. `approve`: every request waits for staff. Any other value is `approve`, with a warning. |
| `PerPlayer` | How many arenas one player may own, archived and suspended ones included (declined requests don't count). Staff may give one player a [limit of their own](#limits-staff-and-players-own-limits) instead. |
| `PerDay` | How many requests from players the whole zone accepts in any 24 hours. |
| `Templates` | Template folders in `arena-templates/`, comma-separated; the first is used when a request names none. |
| `ArchiveAfterDays` | An active arena that nobody has entered for this many days, and that is empty, is archived. `0` never archives. |
| `Reserved` | Names nobody may request, comma-separated, besides `admin`, `help`, `mod`, `pub`, `public`, `staff`, `sysop` and `zone`. |
| `CoModsMax` | The most [co-moderators](#co-moderators) one arena may have, 0 to 16. `0`: owners name none. |
| `OwnerControls` | The [arena controls](#arena-controls) the zone allows, comma-separated, any of `privacy`, `restart`, `messages` and (since zone-link 0.40.0) `discard`. Empty: none. A kind not listed is refused for staff too, except `discard`, which only lets the owner [discard their own arena](#the-owners-discard): staff archive any active arena whatever it says. |
| `InvitesMax` | The most players one arena's invite list may hold, 0 to 1000. |
| `MessagesMax` | The most timed messages one arena may have, 0 to 16. |
| `MessageMinSecs` | The shortest time between two sendings of one timed message, 60 to 86400 seconds. |
| `RestartsPerHour` | The most restarts begun for one arena in any hour, 0 to 60. `0`: none. |

Numbers are 0 to 65535, and `CoModsMax` and the control keys as the table says. A value that isn't valid is replaced by its default,
and the zone logs a warning under `arenaown` when it starts. The policy is
read again for each request, so a changed `global.conf` applies once the zone
reloads it.

## Limits: staff, and players' own limits

Since zone-link 0.21.0 the limits are for players, not staff. Staff are
the players whose global group has `zonelink_arenas` (in the default
`groupdef.conf`, sysops):

- a staff request is not checked against `PerPlayer` or `PerDay`, and
  doesn't count towards `PerDay`. Whether a past request's player is staff
  is looked up each time, from the groups as they are then: a request made
  while someone was staff counts towards `PerDay` again once they no
  longer are (for what is left of its 24 hours);
- staff make an arena for themselves or for any player the zone knows with
  `create_arena` (from a linked site), past every limit and whatever
  `Mode` says: it is `active` at once, made from its template, and logged as
  a request in mode `auto`;
- staff give one player a limit of their own with `set_arena_limit`
  (0 to 65535, or `null` to go back to `PerPlayer`) and list them with
  `list_arena_limits`. A player's own limit replaces `PerPlayer` for them,
  higher or lower, and isn't applied while they are staff.

The players' own limits are kept with the records in `data/arenas.json`
(member `limits`), so they last across restarts. Lowering a limit, or
`PerPlayer`, takes no arena away: a player who owns more keeps them all and
can't ask for another until they own fewer. `list_my_arenas` tells each
player their limit (`per_player`, `null` for staff).

## Names

A requested name is 1 to 15 lower-case letters, digits and `-`, starts with a
letter, ends in neither a digit nor `-`, and has no `--`. So an owned arena
can never pass for a numbered public arena.

Names that look alike count as the same: the zone drops trailing digits and
every `-`, reads `0` as `o`, `1` and `i` as `l`, and `5` as `s`, and compares
what is left. A name is refused when it looks like a reserved name, and taken
when it looks like an arena that exists (a folder in `arenas/` or a running
arena) or like another record that wasn't declined.

## States

| State | What it means in the zone |
|---|---|
| `requested` | Waiting for staff (`Mode = approve`). Nothing is made yet. |
| `active` | The arena exists, from its template; the owner has `arenaowner` in it. |
| `declined` | Staff said no, with a public reason. A new request for the name replaces the record. |
| `suspended` | Staff closed it, with a public reason. Players in it, or on their way in, are sent to arena `0`, and nobody may enter. The files are kept. |
| `archived` | Closed because nobody used it, or staff or its owner archived it. Nobody may enter; the files are kept; the owner or staff can revive it. An arena with players in it is not archived, unless the archive asks for them to be moved (`move_players`). |

Staff may suspend an active or archived arena, archive an active one, revive
a suspended or archived one, and transfer one that is active, suspended or
archived to a player the zone knows (one who has logged in); since
zone-link 0.21.0 the new owner's limit is not checked. The owner of an archived arena may revive it
themselves; a suspended arena only staff can revive.

An `archive_arena` of an arena with players in it is refused as `occupied`,
unless it sets `move_players` to `true` (zone-link 0.40.0): then the arena
is archived and the players in it are sent to arena `0`, each told that it
has closed. `move_players` is a boolean and may be left out (meaning
`false`); any other value is `bad_request`.

A player on their way into the arena counts as in it, for `occupied` and
when it closes: one who asked to go there and is waiting to go in, or who
is partway in. When the arena is suspended or archived, such a player is
kept out, or, if they were already past the check that keeps players out,
sent to arena `0` as soon as they are in, told that it has closed.

## Giving an arena from the configuration an owner

An arena from the zone's own configuration (a folder under `arenas/`,
not asked for through a site) has no record, so nobody owns it: it is not
in anyone's `list_my_arenas`, and its owner writes are `not_found`, even
for players who are staff there. Staff give it an owner in one of two
ways, which run the same code (`adopt_arena`, zone-link 0.20.1) and log the
same `transferred` event as a transfer:

- from a linked site, with `adopt_arena` (staff with `zonelink_arenas`);
- in game, with `?arenaowner <arena> <player>`, which needs `cmd_arenaowner`
  (the default `groupdef.conf` gives it to sysops) as well as
  `zonelink_arenas`. On an arena that already has a record it transfers
  it instead, with the same checks as `transfer_arena`.

The adopted record is `active`, owned by the player (one who has logged
in), with the arena's own name as its template and, unless given, as its
pitch. `PerPlayer` is not checked. The public arenas (all digits), the
reserved names, and names that aren't requestable are refused, since
records and their frames carry only requestable names: to give an owner an
arena named, say, `duel2v2`, rename its folder to a requestable name while
nobody is in it, then adopt it. Staff there who are not the owner stay
staff, and keep what their staff group gives them.

`?setgroup` refuses `arenaowner` and `arenacomod` (permanent or `-t`)
wherever the zone runs this module, and says to use `?arenaowner`: those
groups come from the records, and one given by hand would make a player
an owner no record names, whom a site still shows as staff. An owner
names their own co-moderators. A line for either group typed into
`staff.conf` makes no record either; use `?arenaowner` instead.

A zone set up before these ops may have such entries already. On load the
module logs one warning for each `staff.conf` line that puts a player in
`arenaowner` or `arenacomod`, in an arena's section or in `(global)`, and
for each `[GroupPasswords]` entry for either group. A warning names the
section and the group, never the player or the password. To bring each
one into the book:

1. For an `arenaowner` line in an arena with no record, run
   `?arenaowner <arena> <player>` (or `adopt_arena` from a site).
2. For an `arenacomod` line, give the arena an owner first, then the owner
   (or staff with `zonelink_arenas`) names the co-moderator with
   `add_arena_comod`.
3. For a line in an arena that already has a record, change the record
   instead if needed (`transfer_arena`, `add_arena_comod`).
4. For a line in `(global)`, adopt each arena the player should own.
5. Remove the line from `staff.conf`, and remove any `[GroupPasswords]`
   entry for either group: a password for them gives the group to whoever
   types it. Restart the zone; no warnings remain.

A line in an arena's section has to go: while it is there, the player it
names has the group in that arena whoever the book names as owner.

An operator of a live zone should check their own `conf/staff.conf` for
such entries before relying on the site's owner tools: a player an entry
covers acts as an owner in game, but the site shows them as staff and
refuses their owner writes. The warnings name only the arenas and the
groups; no player name or password is ever logged or copied anywhere. The
example zone's `staff.conf` has none.

The owner's group applies only while the record is active, and only in that
arena. The same goes for co-moderators and `arenacomod`.

### Groups in an owned arena

Since oss-server#483 (zone-link 0.28.0, "Staff levels"), up to three groups
count for a player in an arena: their zone-wide group (`staff.conf`'s
`(global)`, or `default` without a line there), the staff list's group for that arena (its `[<arena>]`
section, which `?setgroup` writes), and `arenaowner` or `arenacomod` from
the arena's record. No group takes away what another gives: a player has a
capability there when any of those groups has it. A zone sysop who owns an
arena keeps every sysop capability in it and has the owner's too; an owner
whom the staff list makes a `mod` there keeps the record's rights.

The player is reported in one of them (`?listmod`, `my_rights` over the zone
link, what other modules see), though checks look at every group: the
zone-wide group when it ranks at least as high
as each of the others, else the staff list's when it ranks at least as high
as the record's, else the record's. A group ranks at least as high as
another when it is the same group or has `higher_than_<other>`. The
shipped `groupdef.conf` ranks an owner as an smod and a co-moderator as a
mod: smods (and so sysops) have `higher_than_arenaowner`, and mods (and so
smods and sysops) `higher_than_arenacomod`. So a mod who owns an arena is
reported as its owner, and a mod can't `?setgroup` or `?rmgroup` an owner.

To change another player's groups (`?setgroup`, `?rmgroup`), or to kick or
ban them, a player needs `higher_than_<group>` for every group that counts
for them, not only the one they are reported in. `?rmgroup` takes away the
reported group and says which of their other groups still count; a
permanent `?setgroup` replaces only the group from the same place
(zone-wide with `-a`, else the arena's line).

Two things change for existing zones (also in the
[changelog](../CHANGELOG.md)):

- A zone with its own `groupdef.conf` gets the ranking only once it adds
  those lines (`higher_than_arenaowner` to its smod group,
  `higher_than_arenacomod` to its mod group). Without them its zone staff
  who own an arena are reported as `arenaowner` there, though they keep
  their own capabilities.
- Over the zone link (oss-server#487) the owner ops need an arena
  capability in the arena's scope, which the shipped `mod` and `smod` groups
  have, so staff may use them at their level; see
  [Who may use the link](zone-link.md#who-may-use-the-link).
- A staff list line for one arena only adds, in every zone, owned arenas or
  not: it can no longer take a capability away. Demoting zone staff in one
  arena with a lower line there (say `[duel] name = default` for a zone mod)
  no longer works; their zone-wide group still counts. Change their
  zone-wide group instead.
  `?setgroup -t` still replaces every group for the session.

### Names with a space at either end

Login names are trimmed: `Nova ` logs in as `Nova` (oss-server#336). A record
saved before that may name an owner or a co-moderator with a space at the
start or end, and no login matches that name any more. On load the module
logs one warning for each such name, naming the arena and the role, never
the name. To fix the record:

1. For the owner, run `?arenaowner <arena> <player>` with the name as the
   player types it (or `transfer_arena` from a site).
2. For a co-moderator, the owner (or staff with `zonelink_arenas`) removes
   the name with `remove_arena_comod` and adds it again with
   `add_arena_comod`.

Restart the zone; no warnings remain.

## Co-moderators

An owner may name up to `CoModsMax` players the zone knows (ones who have
logged in) to look after their arena with them (`add_arena_comod`, from the
site). Staff with global `zonelink_arenas` may too. A co-moderator of an
active arena:

- has the group `arenacomod` in that arena, and only there;
- may change its owner settings (`set_arena_settings`), its owner features'
  settings (`set_arena_feature_settings`) and its bots (`list_bots`,
  `set_bots`), see `arena_content` and read the arena's settings, map and
  level files, under the same limits as the owner: `OwnerWrites`,
  `OwnerSettings`, `[Features] OwnerList` and the arena's
  `WritesPerMinute`;
- may not upload a map, level files or a pack, install or remove features,
  revive the arena, or name or remove other co-moderators.

In any other state they have none of this. Each change a co-moderator makes
is in the arena log with their name. The owner or staff remove a
co-moderator with `remove_arena_comod`, and a co-moderator may remove
themselves, in an active, suspended or archived arena; that is never held
back by `WritesPerMinute`, while each `add_arena_comod` counts towards it.
A transfer removes every co-moderator: the new owner names their own. Both
ops are `changed` events in the log, with `what` `comods`. Being a
co-moderator doesn't count towards `PerPlayer`.

## Arena controls

Since zone-link 0.16.0 an arena's owner can run the arena from the site:
who may enter it, a restart, and its greeting and timed messages. The
operator allows each kind with `OwnerControls`. The owner may use every
kind allowed; co-moderators of an active arena all but the privacy; since
zone-link 0.28.0 also anyone with `arena_controls` in that arena (every
kind but the privacy, which needs `arena_privacy`), as the shipped `mod`
and `smod` groups have, zone-wide or from the staff list's line for that
arena; and staff with global `zonelink_arenas` every kind allowed, on any
arena with a record. See
[Who may use the link](zone-link.md#who-may-use-the-link). Each change is a `changed` event in the arena log, and counts
towards the arena's `WritesPerMinute` with the owner writes.

- **Privacy** (`set_arena_privacy`). `open` is the default. A `hidden` arena
  is left out of `?arena` and of the site's arena list, but anyone who knows
  its name gets in. An `invite` arena lets in only its owner, its
  co-moderators, the players on its invite list (at most `InvitesMax`,
  players the zone knows), staff with global `zonelink_arenas` or
  `zonelink_zone`, and bots. Anyone else who asks to go there stays in the
  arena they were in and is told it is invite only. When an arena becomes
  invite only, or someone is taken off its list, the players who may no
  longer be there are sent to arena `0`; one who was partway in at that
  moment is sent there as soon as they are in. The log gives how many
  players are invited, never who.
- **Restarts** (`restart_arena`, `cancel_restart`). A restart now sends
  everyone out of the live arena and straight back in, as `?recyclearena`
  does: its game starts over from its configuration (scores, flags, balls,
  timers, module state), while its files, settings, features, bots and
  controls stay. A restart may also be set for up to seven days ahead: the
  arena is told a minute before and as it happens, and the log gets a
  `restarted` event by the zone. If the arena isn't running then, the
  restart is dropped. A record that stops being active loses its restart.
  `RestartsPerHour` counts every `restart_arena` begun, now or later.
- **Messages** (`set_arena_messages`). The greeting goes to each player who
  enters, as a message only they see. Each timed message (at most
  `MessagesMax`, each at most every `MessageMinSecs`) goes to the whole
  arena every `every` seconds from when it was set, while someone is in the
  arena; a time that passes with nobody there is skipped. Texts are 1–200
  characters and are sent as arena messages, not as chat from the owner.

The controls are kept in `data/arenas.json` with the records, through every
state and a transfer. What restarts were begun, and when each timed message
last came due, is not kept: after the zone restarts, the hourly count starts
again and a timed message next goes out at its next time.

### The owner's discard

Since zone-link 0.40.0, where `OwnerControls` lists `discard`, the owner
of an arena may archive it themselves (`archive_arena`, from the site's
Discard) while its record is active, and revive it later, as staff can. A
co-moderator never may, nor may anyone holding `arena_controls`; without
`discard` only staff archive. Players in the arena are handled as for any
archive: it is refused as `occupied` unless `move_players` is `true`, which
sends them to arena `0`. The owner's files are kept, as in every archive.

An owner's discard, and an owner's revive, count towards the arena's
`WritesPerMinute` with the owner writes: once the record's state allows it,
each one begun counts, and one past the limit is refused with
`limit_reached`. Staff's archives and revives are neither checked nor
counted. Each of the owner's is an `archived` or `revived` event in the
arena log, by the owner.

## Where it is kept

`data/arenas.json` holds the records, the whole arena log and (since
zone-link 0.16.0) the arena controls. It is written
after every change (a few a day): to a temporary file, flushed to disk,
renamed over the old one, and the folder flushed, so a power cut leaves
either the old file or the new one. If it can't be read, the zone does not
start, so no record is lost: fix or move the file.

`data/arenas-seen.json` holds what the zone has seen of players: when each
owned arena was last entered (for the automatic archive), and the players
who have logged in, with when they last did (so a transfer can check its
recipient). It keeps at most 100,000 names, dropping the ones not seen for
longest. It is written off the game thread, at most once a minute and only
when it changed. It holds no decisions: if it is damaged, the zone logs a
warning and starts it afresh.

Archived and suspended arenas keep their folders in `arenas/`, so reviving
one brings it back as it was. Removing an arena for good is up to the
operator: delete its folder, and its record stays in the log.

The log is never trimmed: every event since the first stays, so a site can
always catch up from any point. An event takes a few hundred bytes in the file,
so a zone with a few thousand events keeps about a megabyte.

Every request is also logged under the `zonelink` target with the player,
the operation, the arena and the outcome.

## Owner writes

Owner writes are off until the operator turns them on. With them, the owner
of an active arena (or staff, with global `zonelink_arenas`) changes from
the site some of the arena's settings, its map, its level files (LVZ), its
pack and its features ([Owner features](#owner-features)). In
`conf/global.conf`, with the defaults:

```ini
[Arenas]
OwnerWrites =
OwnerSettings =
WritesPerMinute = 20
FeaturesMax = 5
TimersMax = 8
MapMaxBytes = 2097152
FilesMax = 10
FileMaxBytes = 5242880
Sources = https://subspacefoundation.com
```

| Key | Meaning |
|---|---|
| `OwnerWrites` | Which kinds of write the zone takes, comma-separated: `settings`, `map`, `files`, `pack`, `bots`, `scripts` ([Owner scripts](#owner-scripts)), `timers` ([Owner timers](#owner-timers)), `look` ([Zone pack looks](#zone-pack-looks)). Empty takes none. A kind not listed is refused for staff too, except `bots`: staff with `zonelink_arenas` manage bots from the site whatever it says ([the zone link](zone-link.md#bots)). |
| `OwnerSettings` | The settings owners may change, comma-separated, each `Section:Key int <min> <max>`, `Section:Key text <max>`, and since zone-link 0.14.0 `Section:Key bool` (`0` or `1`) or `Section:Key choice <a|b|c>` (2–32 options of `A–Z a–z 0–9 _ - .`, matched exactly) (for example `Misc:GreetMessage text 40, Ship1:InitialSpeed int 0 5000, Flag:FlagDropOnDeath bool, Soccer:Mode choice 0|1|2|3`). Settings the link never sends (`[Modules]`, `General:Map`, `General:LevelFiles`, `General:ScoreGroup`, `General:NeedCap`, `Misc:LevelFiles`) and anything in `[Packs]` are ignored with a warning, and so is an entry for a [locked setting](#locked-settings). Since zone-link 0.27.0 it may begin with `all`: every setting that is not locked ([Every setting](#every-setting)). Since zone-link 0.31.0 the list may go on in `OwnerSettings2`, `OwnerSettings3` and so on up to `OwnerSettings16` ([Several keys](#several-keys)). |
| `WritesPerMinute` | Writes begun for one arena in any 60 seconds, refused ones and staff ones included (0–65535). Since zone-link 0.40.0 an owner's discard and an owner's revive count too, and are refused past it ([The owner's discard](#the-owners-discard)); staff's archives and revives don't. |
| `FeaturesMax` | Most owner features one arena may have (0–64). |
| `TimersMax` | Most [owner timers](#owner-timers) one arena may have (0–16). |
| `MapMaxBytes` | Largest map (at most 2 MiB). |
| `FilesMax` | Most level files an owner adds to one arena (0–65535). Whatever it allows, `owner.conf` lists the arena's level files on one line, and the zone reads a line only up to 4,095 bytes, so an add that wouldn't fit on it is refused as this limit (`limit_reached`, `files`): about 94 files with the longest names (32 characters before `.lvz`), about 315 with the shortest, fewer the longer the arena's own list. Players are sent at most 16 of an arena's level files. |
| `FileMaxBytes` | Largest level file (at most 8 MiB). |
| `Sources` | The `https` origins the zone fetches owners' files from, comma-separated, as for `[Features] Sources`. The zone dials a listed host at whatever address its name resolves to, so list only public hosts you trust. For testing, an `http://` origin on the zone's own machine (`localhost`, `127.0.0.1` or `[::1]`, with an optional port) is taken too, as for `[Features] Sources` ([the zone link](zone-link.md#feature-bundles)). |

### Several keys

A configuration line holds at most 4096 bytes, about 120 owner settings.
To offer more, go on in `OwnerSettings2`, then `OwnerSettings3`, and so on
up to `OwnerSettings16` (zone-link 0.31.0). The zone reads them in that
order as one list, as if they were one key with commas between:

```ini
[Arenas]
OwnerSettings = Misc:GreetMessage text 40, Ship1:InitialSpeed int 0 5000
OwnerSettings2 = Flag:FlagDropOnDeath bool, Soccer:Mode choice 0|1|2|3
```

- Reading stops at the first key that is absent, and the zone warns about
  any later key it skipped: with `OwnerSettings` absent, no key is read;
  with `OwnerSettings2` absent, `OwnerSettings3` is not read. An empty key
  (`OwnerSettings2 =`) is present: it adds nothing, and reading goes on.
- `OwnerSettings1`, any key above 16 (`OwnerSettings17`, `OwnerSettings100`)
  and a number written with a leading zero (`OwnerSettings02`) are never
  read; the zone warns about each one set.
- An entry for a setting an earlier entry already lists, in the same key
  or an earlier one, is ignored with a warning: the first, with its range,
  wins.
- `all` is read only as the first word of `OwnerSettings` itself
  ([Every setting](#every-setting)). Anywhere else, in `OwnerSettings2` or a
  later key included, and even when `OwnerSettings` is empty, it is an
  ignored entry, with a warning.

The site sees one list either way, in the same order.

### Locked settings

Some settings are never owner settings, whatever `OwnerSettings` says
(zone-link 0.27.0), because each loads or configures code, gives rights,
holds a secret or shapes the zone beyond the arena. Sections and keys are
compared without regard to case:

- the settings the link never sends (above);
- every key of the sections `Packs`, `Modules`, `Lua`, `Npc`, `Grants`,
  `Security`, `Features`, `ZoneLink`, `OwnerSettingText`, `Arenas` and
  `Ledger`, and of every `Ledger.<module>` section;
- every key of a section named after a module the arena runs: its Lua
  modules, the ones its `[Lua] Modules` and `NpcModules` name, and the
  zone's own modules (so `[Chat]` is locked in a zone that loads `chat`);
- every key whose name holds `password`, `passwd`, `secret` or `token`.

At startup the zone ignores, with a warning, a typed entry for a locked
setting it can tell from the entry alone, and one for a section of the
zone's own modules (locked in every arena), and drops owner setting text
for such a section too. A typed entry for a section of a Lua module that
only some arenas run is not warned about: it is refused in the arenas that
run the module and offered in the rest. These are the same settings an
[owner script](#running) never reads.

### Every setting

`OwnerSettings` may begin with the word `all`, in any case, alone or
followed by typed entries (zone-link 0.27.0). Before writing it, read the
[known limit](#known-limits) on a module that staff add to an arena by
hand:

```ini
[Arenas]
OwnerWrites = settings
OwnerSettings = all, Ship1:InitialSpeed int 0 5000
```

Then every setting of an owned arena that is not [locked](#locked-settings)
is an owner setting:

- a setting a typed entry names keeps that entry's type and range;
- any other is text of at most 1024 characters with no control character.
  Results write its section and key as the arena's own configuration
  writes them, and otherwise as the change wrote them. A setting the arena
  doesn't have yet is added after its others.

A section and key are still 1–64 of `A–Z a–z 0–9 _ -`, and together, with
the `:` between them, at most 62 characters: a longer one would be cut
short where the zone reads `owner.conf`, so it is refused (and a typed
entry that long is ignored at startup, with a warning).
`arena_content` lists the typed entries first, in `OwnerSettings` order,
and then each other setting the arena's configuration has that is not
locked, in the order the configuration has them; `zone_info` says
`owner_settings_all` `true`.

An owner holds at most 1024 values this way, not counting the ones typed
entries name or ones for settings locked since. A change that would take
them past that is refused with `limit_reached` and `limit` `"settings"`;
one that adds none (changing or removing one they already hold) never is,
even for an owner already past it because the operator dropped a typed
entry. The limit is checked when a write begins and again when it takes
effect, so writes in flight together can't pass it between them. A dry
run doesn't check it, as it doesn't check `WritesPerMinute`.

When the zone can't say which modules an arena runs, `all` opens nothing
there for that moment, so the arena's typed entries are all an owner may
set, and a locked setting stays refused either way.

`all` lets an owner change the game settings of their own arena. Writing it
accepts that, as listing each setting would. It gives no way to load or
configure a module, name files or packs, give anyone rights, read or change
a secret, change the zone's policy or change who may enter.

### Words for the settings

Since zone-link 0.14.0 the operator can give each owner setting a label,
help and a group, which the site shows in place of its section and key and
uses to put settings in panels (Teams, Scoring, Time, ...). They go in their
own section, each key `<Section>.<Key>.Label`, `.Help` or `.Group`:

```ini
[OwnerSettingText]
Ship1.InitialSpeed.Label = Starting speed
Ship1.InitialSpeed.Help = How fast a Warbird moves when it spawns.
Ship1.InitialSpeed.Group = Ships
```

A label is 1–40 characters, help 1–300 and a group 1–32, with no control
characters. A key for a setting not on `OwnerSettings`, or one ending in
anything else, is ignored with a warning, and so is a value too long. With
`all`, a key may name any setting that is not locked. They change nothing
in what an owner may set.

### Previewing settings

`set_arena_settings` with `dry_run: true` (zone-link 0.14.0) answers what
the changes would do and changes nothing: each change whose value differs
from the arena's (`from`, `to`), and each that would be refused
(`forbidden` for a setting owners may not change, `bad_value` for a value
that doesn't fit). It checks who asks and that the arena is active, but
isn't counted by `WritesPerMinute` and logs no event, so a site can show an
owner the difference before they save.

### In game: `?ownerset`

Anyone who may change the arena's owner settings from the site, and has
`cmd_ownerset`, can also list and change them in game, in the arena they
are in: its owner, an active co-moderator, since zone-link 0.28.0 anyone
with `arena_settings` in that arena (the shipped `mod` and `smod` groups,
zone-wide or from the staff list's line for it), and staff with
`zonelink_arenas`:

- `?ownerset` lists each setting on `OwnerSettings` with its value, marking
  the ones the owner set; with [`all`](#every-setting), then the other
  values the owner holds, and a line saying that any other setting that is
  not locked may be set too (or, while the zone can't say which modules
  the arena runs, that they can't be set just now);
- `?ownerset <section>:<key> <value>` sets one;
- `?ownerset <section>:<key> -` removes the owner's value, so the arena
  takes its template's value again.

The command and a site's `set_arena_settings` go through the same checks,
in the same order: who may, `OwnerWrites` including `settings`, the
setting being an owner setting, an active record, the arena's
`WritesPerMinute` (shared by site and game), and the value fitting its
type. A change from the game is logged as a `changed` event and sent to
subscribed sites like any other. Only logged-in players are ever owners or
co-moderators, so a borrowed name can't use it. Typing the command needs
`cmd_ownerset`, which the default `groupdef.conf` gives the `arenaowner`
and `arenacomod` groups (each applies only in its own arena) and sysops.

Modules that write owner settings for a player call
`arenaown::set_settings`, which runs the same checks and returns each
setting's earlier owner value (none when the owner had none). Writing those
values back undoes the write exactly.

### Where it goes

An owner write never changes `global.conf`, `arena.conf` or the template.
In the arena's folder the zone keeps:

- `owner.json`: what the owner set, with each file's size and SHA-256;
- `owner.conf`: made from `owner.json`. The zone adds `#include owner.conf`
  at the end of `arena.conf` once, so the owner's values win over the
  arena's own. Setting a value to null takes the owner's value away, and the
  arena's own value (if it has one) applies again. `owner.conf` also names
  the owner's map and lists the arena's own level files followed by the
  owner's, all on one line (see `FilesMax` for how many fit). An owner
  file that no longer fits, one added before that check or after the
  arena's own list grew, is left out, with a warning in the log. Edits to
  it are lost at the next owner write; change `arena.conf` instead;
- `owner/`: the owner's map and level files, and `owner/pending/` a new map
  waiting for the arena to empty;
- `scripts.json`: the arena's [owner scripts](#owner-scripts), their saved
  data and their log. It is no part of the configuration, so a script op
  reads nothing again. A damaged one is moved aside before a script write
  replaces it, to `scripts.json.damaged` (then `.damaged.2`, `.damaged.3`
  and so on, keeping earlier ones). `{}`, or an object of only fields this
  server doesn't know, is not damaged: it reads as no scripts and is
  replaced as before.
- `timers.json`: the arena's [owner timers](#owner-timers), likewise no
  part of the configuration.

### How a write is checked

A write is checked in the spec's order: the record is active, the
per-minute limit, then the write's own checks. A file is fetched only from
`Sources`, over HTTPS with the certificate checked, never from an IP
address (or, from a loopback `http://` source, in plain TCP from that
address on the zone's own machine), following redirects only to listed origins, within 30 seconds in
all, and never read past its limit; then its SHA-256 and size must be the
ones the request named. A map must be a map file (an optional tileset, then
whole tiles, each in the map); a level file must be one whose headers all
check out, unpacking to at most 16 MiB in all (checked before anything is
unpacked), each section exactly its stated length.

The fetch and the file checks run off the game thread, so a slow source
holds up nothing else: other requests, staff ones included, are answered
meanwhile. Staff's arena ops (approve, decline, suspend, archive, revive,
transfer) have 8 in-flight slots of their own on each connection, so
owners' fetches filling the usual 8 never make them busy. The checked file is written to a staging file in `owner/`; then,
in its turn on the game thread, the zone checks the record is still active
and still the player's (a write fetched before a transfer is refused,
unless the player is staff),
renames the file into place, writes `owner.json` and `owner.conf` (each to a
temporary file, flushed, then renamed), reads the arena's configuration
again, and only then removes what the write replaced. A refused write leaves
nothing behind.

A new map for an arena with players in it waits in `owner/pending/` (a newer
one replaces it) and goes in once the arena is empty; the zone looks every
second. Players on their way in count as in it, as they do for `occupied`:
one who asked to go there and is waiting to go in, or is partway in, holds
the map back too, and so do the players going back in after a restart. Each write that succeeds appends a `changed` event to the arena log,
which only sites that ask for them (`ready.arena_changes`) are sent.

### The owner's pack

`set_arena_pack` gives the arena a cosmetic pack with no scripts, listed as
Optional in the arena's `[Packs]` (in `owner.conf`). Pack ids that start
with `owner.` are kept for owner packs (zone-link 0.8.0, "Owner pack ids"):

- an owner pack's id starts with `owner.<arena>.`, the arena's name in
  lower case, and has more after it, such as `owner.duel.banner` for the
  arena `duel`; any other id is refused with `pack_conflict`;
- a feature whose pack id starts with `owner.` is refused with
  `pack_conflict` when it is checked (install, update, `check_feature`, and
  an owner's install of a feature not yet installed).

So an owner pack can never take a feature's pack id, installed or not, or
another arena's. Don't use the `owner.` prefix for any other pack, in
`[Packs]` or in a module's configuration.

### Arena-only packs

An owner arena's packs (the owner's pack and its owner features' packs)
that global `[Packs]` doesn't list are *arena-only*:

- they are not in the pack list a client gets at login;
- a client with `pack_list` is sent them in `PACK_LIST_ADD` when it asks to
  enter the arena, before it enters, and when one is added to the arena
  while it is there;
- they are always Optional, after an update too, even when another arena
  requires the same pack;
- a client is never offered one outside its arena: a `PACK_WANT` for it from
  elsewhere is answered `PACK_UNAVAILABLE`, as for any pack not offered.

A session's list never loses an entry, so a player who leaves the arena
keeps the pack in their list until they reconnect.

One pack per id (oss-server#265, zone-link 0.17.0): the zone never offers an
arena-only pack whose id global `[Packs]` already offers, at any version. A
session's list can't lose the zone-wide pack and clients run every pack on
their list, so a player would otherwise run both. Players in the arena keep
the zone-wide one, and the zone logs a warning. Once global `[Packs]` stops
listing that id, the arena's own copy is offered again. A feature whose pack
the zone's own global `[Packs]` lists at another version is refused with
`pack_conflict` when it is checked (install, update, `check_feature`, and an owner's
install of a feature not yet installed). The same version is no conflict, and
neither is the line the features store wrote for an installed feature's
earlier version, so an update goes through.

## Owner features

Owner features need the `features` module, listed before `lua` in
`conf/modules.conf`, as for any feature bundle ([the zone
link](zone-link.md#feature-bundles)). With `[Features] OwnerMay = listed`,
the owner of an active arena may
install, configure and remove the features on `[Features] OwnerList` in
their arena (`install_arena_feature`, `set_arena_feature_settings`,
`remove_arena_feature`, in scope `arenas`). A feature is installable only
when it is on `OwnerList` and its manifest has an `[owner]` table, which
says which settings an owner may set and within what bounds; the bundle's
signature is checked as for any install. Each arena holds at most
`FeaturesMax` owner features.

- A feature already installed elsewhere is shared: an owner install names
  the installed version, and any other is `wrong_version`.
- An owner's rectangle settings (`rect:x1,y1,x2,y2`, in tiles) become regions
  named `<module id>:<key>` for that module in that arena.
- A feature's pack's look settings that `[owner]` names as `look.<key>`
  are an owner's to set, within `[owner]`'s limits, `text` ones only while
  `[Features] OwnerLookText` is `on`, the default ([A pack's
  look](zone-link.md#a-packs-look)).
- Removing it from the last arena removes the feature, keeping its saved
  data.
- `arena_content` lists the arena's owner features, in the order they were
  first installed in it.
- Staff with global `zonelink_features` may do the same in any owner arena,
  and staff with `zonelink_arenas` or `zonelink_features` may remove one.

Since zone-link 0.5.0, an owner's use of the old route (the feature ops of
scope `features`) is refused with `owner_route_removed`. Staff use is
unchanged.

### Feature graphics

A feature whose bundle declares graphics slots (feature-bundle 0.12.0)
wears a picture for each slot in each arena it runs in: the arena's pick,
else the slot's own stock picture, else none. The arena's owner picks with
`set_arena_feature_graphics` (zone-link 0.29.0), with the same rights as
`set_arena_feature_settings`. Each picture is fetched only from an origin
on `[Arenas] Sources`, is at most 1 MiB, and is checked as the bundle's own
stock pictures are: a readable PNG or BMP that fits its slot.

The zone builds each feature's pictures in an arena into one level file,
the arena's **graphics file**, `zlgfx-` and 16 hex digits `.lvz`, in that
arena's folder. Players get it as they get any level file, listed after
the arena's other level files, the features' files in the order the
features were first installed there (a feature staff placed there comes
after the owner's, by id), all within the 16 level files an arena may
list. A `sheet` slot's picture replaces that stock
sheet for everyone in the arena; an `object` slot's picture is a map object
of the slot's number that the feature's module shows, hides and moves. The
file is rebuilt with every change to the feature's pictures there and
removed with the feature.

- **It is the zone's, not the owner's.** It doesn't count towards
  `FilesMax`, isn't in `arena_content`'s `files`, and `remove_arena_file`
  doesn't find it. Names beginning `zlgfx-` are refused in
  `add_arena_file`. `FileMaxBytes` limits only owner files: with it `0`, an
  owner adds no level file, and graphics files are built all the same.
- **Arenas that share a folder share the file.** An arena reads the folder
  of its base name, the name less any trailing digits: `turf2` reads
  `arenas/turf/` and gets `turf`'s graphics files, and every public arena
  (`0`, `1`, …) reads `arenas/(public)/`, where the zone puts their files
  even when that folder has no `arena.conf` of its own. Each feature has
  one graphics file there, listed once, for all of them. When more than one
  of those arenas has picks for the feature, the picks of the arena named
  for the folder win (`turf`'s, for `arenas/turf/`); without them, those of
  the first, in name order, of the arenas that read the folder and have
  picks for it (`0` before `1`, `turf2` before `turf3`).
- **A `zlgfx-*.lvz` file put by hand in the folder of an arena where a
  feature with graphics slots runs** is deleted the next time the zone
  builds that folder's graphics files: the names are the zone's. List a level file of your own under another name.
- **An older owner file with such a name** stays an owner file, and the
  owner may remove it. While it is there the zone builds no graphics file
  of that name, says so in the log, and refuses picks for that feature in
  that arena (`name_taken`).
- **Size.** A graphics file is at most 8 MiB, and its pictures may add up
  to at most 7 MiB. A pick or an install that would go over is refused with
  `file_too_large`; one the zone would build by itself is not built, and the
  log says so.
- **Clashes.** Two features running in one arena may not use the same
  object number or slots for the same stock sheet. An owner's install or
  pick that would is refused (`slot_clash`); when a sysop's installs make
  one anyway, the zone leaves that object or sheet out of both files until
  one feature goes. The arena's other level files aren't checked: a feature
  whose object number one of them also uses moves that object too.
- **Files a client can't tell apart.** When two features' graphics files
  in one arena would be listed under the same entry name, only the one
  listed first is built; an owner's install, or a pick, that would bring
  the other one in is refused (`name_taken`). When the first one goes, the
  other is built.
- **Removing a feature** is never refused for its graphics, even when the
  files left behind would be over a limit: those are left unbuilt, and the
  log says so.
- **Where the pictures are kept.** Each picked picture is kept once, by its
  SHA-256, under the features store's `graphics` folder
  (`data/features/graphics` by default), and the graphics files are built
  from those and the bundles' stock pictures with every feature change,
  journaled and rolled back with it. A picture no arena picks any more is
  deleted when the zone next starts. A zone whose features were installed
  before it built graphics files builds them at its first start, and an
  arena made later gets its files when the zone makes it; a player already
  in a running arena gets a new file when they next enter it, unless their
  client takes live swaps (below).
- **Only once it can't be rolled back.** Players entering an arena get its
  graphics files as the last feature change left them once that change
  could no longer be rolled back (after a restart, as the zone's recovery
  of an interrupted change left them), never a file a change still under
  way has written. A zone that starts blocked after a failed rollback keeps
  the change's journal, so until `?features unblock` its arenas serve no
  graphics files at all. The public arenas' folder counts even while no
  public arena runs: one made while a change is under way gets that
  folder's files as they were before the change began.
- **Without the `features` module** the zone builds no graphics files. When
  the module unloads, an arena that loads its level files from then on
  serves none; an arena already running keeps the files it loaded until it
  next loads them.
- **Live swap.** A client that offers `level_file_swap` (extension-packet
  0.19.0) is granted it and gets a change to its arena's graphics files at
  once, without entering again (zone-link 0.45.0, Live swap): the rebuilt
  file, or its removal, in `LEVEL_FILE`, once the change can no longer be
  rolled back. An arena gets at most one such send a second: changes made
  within it wait for it to end, and only the latest of each file goes, to
  each granted client that doesn't already hold it. A client whose entry
  was under way when a change settled is sent it as its entry completes.
  Every other client, Continuum included, keeps the files it got on entry
  until it next enters, and so does a granted client that took no level
  files on entry (optional graphics off).

### Zone pack looks

Since zone-link 0.41.0 the owner of an active arena sets their arena's
look for the zone's own packs, the packs on `[Packs]` that declare a look
([A pack's look](zone-link.md#a-packs-look)), within what the pack
declares. It is the value `configure_zone_pack` sets for that arena, and
it needs `look` on `[Arenas] OwnerWrites`, for staff too.

- `arena_zone_packs` lists those packs, by pack id, each with the zone's
  values, the arena's own and whether a feature of that pack runs in the
  arena. It only reads, so it is answered whatever `OwnerWrites` says.
- `set_arena_zone_pack` sets 1 to 64 of the arena's values for one pack
  (`null` takes one away, and two keys that differ only in case are
  refused). The values are checked as `configure_zone_pack` checks an
  arena's: a key the pack doesn't have is `unknown`, a value that doesn't
  fit is `invalid`, and a `text` setting is `not_owner` while `[Features]
  OwnerLookText` is `off`, unless the player's global group has
  `zonelink_arenas` or `zonelink_features`. With `dry_run` it answers the
  changes it would make and the values it would refuse, and writes
  nothing.
- Who may: anyone holding `arena_settings` in the arena, which is the
  owner, a co-moderator of an active arena (as for `set_arena_settings`),
  a zone-wide `smod` or `mod`, or staff listed for that arena; or staff
  with global `zonelink_arenas` or `zonelink_features`. On a zone arena
  (one with no owner record, or only a declined one) global
  `zonelink_arenas` is not enough: there it takes `zonelink_features`, or
  `arena_settings` in that arena.
- An arena whose name ends in a digit, other than the public arena `0`, is
  refused (`name_refused`): it reads its base name's configuration.
- A write is one config change, audited under the pack's id, counted
  towards `WritesPerMinute`, and refused while the zone is blocked.

## Owner scripts

Since zone-link 0.27.0 the owner of an active arena, and staff, may keep up
to 8 Lua scripts in it from the site. They are off until the operator
turns them on, in `conf/global.conf`:

```ini
[Arenas]
OwnerWrites = settings, scripts
OwnerScripts = on
ScriptStoreMaxBytes = 65536
```

| Key | Meaning |
|---|---|
| `OwnerScripts` | `on` lets owners keep scripts, when `OwnerWrites` also names `scripts`; `off` (the default) doesn't. Case and spaces around it don't matter; any other value is `off`, with a warning. |
| `ScriptStoreMaxBytes` | The most bytes of saved data one arena's scripts keep together (0–1048576). |

The script ops are in scope `arenas`. `set_arena_script`,
`remove_arena_script`, `set_arena_script_enabled` and
`wipe_arena_script_data` are owner writes: checked and counted as the
others ([How a write is checked](#how-a-write-is-checked)), each appending a
`changed` event (the event never holds a script's source), and refused to
co-moderators. `list_arena_scripts`, `get_arena_script` and
`arena_script_log` only read, and anyone who may read the arena's content
(co-moderators too) may use them in any state of its record.

- A script's name is `game`, or 1–32 of `a–z 0–9 _ -` starting with a
  letter, in any case. Its source is Lua text of at most 64 KiB; the zone
  compiles it, without running it, before keeping it, and a source that
  doesn't compile is refused with the line of its first error.
- While owner scripts are off, no script is added, changed or enabled,
  staff's included; an owner may still disable or remove scripts and wipe
  the data.
- `transfer_arena` disables every script of the arena, keeping its data, so
  the new owner sees what they do before enabling them again; when they
  can't be disabled, the transfer is refused.
- `wipe_arena_script_data` takes the arena's name as `confirm`.

This server keeps the scripts, their data and log in `scripts.json` ([Where
it goes](#where-it-goes)). While that file can't be read (other than being
missing, or damaged, which is logged and reads as no scripts), the script
ops answer `internal` and write nothing over it. A damaged file is not
lost: the next script write first moves it to `scripts.json.damaged`, or
`scripts.json.damaged.2` and so on when that is taken, and logs where it
went. If it can't be read again or moved, the write answers `internal` and
changes nothing.

To put it back, repair it and move it over `scripts.json`. That replaces
the file whole, so it drops every script write made since it was moved
aside. And it brings back the scripts as they were then: after a
`transfer_arena`, which disables every script, a repaired file from before
the transfer has its scripts marked enabled again, for the new owner. Set
them as they should be before putting it back.

### Running

A zone that loads the `lua` module runs owner scripts; one without it
keeps them, and every enabled one is `stopped`. A script runs while owner
scripts are on, it is enabled and has not failed, the arena's record is
`active` (or the arena is a zone arena) and the arena is running. Each
runs in a sandbox of its own, with the reduced API
[docs/lua.md](lua.md#owner-scripts) lists. At most eight run in an arena,
as the script ops allow (a file edited by hand to hold more runs the first
eight, `game` first, then by name), which keeps their memory bound below.
Each event reaches the arena's zone modules first, then its owner scripts,
`game` first, then by name. A command name a script added is not taken
for the arena's zone modules: when one adds it, the module's command
replaces the script's.

A script never reads a locked setting: `config.get` and `config.int` find
it missing. The locked settings are zone-link's: the denied settings, every
key of the sections `Packs`, `Modules`, `Lua`, `Npc`, `Grants`, `Security`,
`Features`, `ZoneLink`, `OwnerSettingText`, `Arenas` and `Ledger` and of
every `Ledger.<module>` section, every key of a
section named after a module the arena runs (its Lua modules, those its
`[Lua] Modules` and `NpcModules` name, and the zone's own modules), and
every key whose name holds `password`, `passwd`, `secret` or `token`.

- **When it starts and stops.** A script write takes effect at once: a new
  source replaces the running one, and a disabled or removed script stops.
  An arena's scripts start with it and stop with it. Suspending or
  archiving the arena, or turning owner scripts off (`OwnerScripts`, or
  `scripts` on `OwnerWrites`, read again when `global.conf` changes),
  stops them within 100 ms, without a restart, and keeps them as they are.
  To keep a script from running for good, the owner or staff disable or
  remove it, or staff suspend the arena. A script disabled, removed or
  replaced gets its `module.unload`; one the zone stops (failed, shed, its
  arena suspended or owner scripts turned off) gets no further call.
- **What they share.** An arena's scripts share one store, its script data
  (at most `ScriptStoreMaxBytes`; a `store.set` that grows it past that is
  a `limit` error, while a change that doesn't grow it is always made, so
  scripts can clean up a store over a lowered limit), and one budget a
  second, as one script would have it: a second in which they go over it
  together is an overrun of every script that ran in it, a call that runs
  nothing of a script not counting. A script's load counts against that
  second too, and is held to a call's time. Each script holds at most
  2 MiB, so eight of them hold no more than twice what one module may.
  They share the 100 actions a second of one module, and the message
  limits [docs/lua.md](lua.md#owner-scripts) gives.
- **Failing.** A script whose load fails, or with 3 overruns in a minute,
  counted together whatever their kind (each handler over its budget,
  memory or time, or a second over the arena's budget), stops and is
  `failed` until
  its source changes, it is enabled again or the arena starts again. The
  public arenas share their scripts, so a script failed in one stops in
  all, and is tried again when the first of them starts again. When the
  zone loses 10 game ticks (100 ms) within any one second, at once or a
  few at a time, it stops the owner scripts of the arena whose scripts
  cost the most, each `failed`, before anything else waits: of those that
  cost at least a tenth of their budget (100,000 instructions or 20 ms)
  in the last second. Scripts that cost less are never shed.
- **The log and the data.** A script's prints and errors, and the zone's
  lines about it (a failed load, a stop), go to the script log, which
  keeps the arena's last 50 lines of at most 200 bytes. The log and the
  data are written to `scripts.json` at most once a second, off the game
  thread, and before any script op that writes reads the file, so it
  never misses or overwrites them; an op that only reads (list, get, log)
  answers from what the zone holds and writes nothing. A write that fails
  is made again a second later, then after two, four and so on up to a
  minute while it keeps failing, logged the first time and then once a
  minute; an op that writes and finds the file can't be written first
  fails rather than read it.

### Stopping them

Staff stop owner scripts in the game, at once and without touching the
configuration:

- `?ownerscripts off` stops every owner script in the zone;
  `?ownerscripts off <arena>` stops one arena's.
- `?ownerscripts on` and `?ownerscripts on <arena>` undo those. The zone's
  `on` doesn't undo an arena's `off`: each is lifted on its own.
- `?ownerscripts` alone lists the configuration's switch, what the command
  has stopped, and each running arena's owner scripts with their state
  (`running`, `off`, `disabled`, `failed`, `stopped`) and last error.
  `?luastatus` lists the arena's own after its Lua modules.

**It lasts until the zone restarts.** The switch is not kept anywhere: a
restart goes back to the configuration. To keep owner scripts off, set
`[Arenas] OwnerScripts = off`; to keep one arena's off, suspend its record
or have its scripts disabled.

- **It only stops.** `on` lifts only an `off` the command set. It never
  runs a script that the configuration, the arena's record (suspended,
  archived or declined) or the script itself (disabled or failed) keeps
  from running.
- **Nothing is lost.** Scripts, their data and their `enabled` flags stay
  as they are, and script writes are still taken; `on` starts what may
  run. A stopped script gets no further call, as when owner scripts are
  turned off.
- **What the link sees.** A stopped script's state is `off` in the script
  ops' results, as when the configuration turns owner scripts off, so a
  site needs nothing new. `zone_info`'s `owner_scripts` still gives the
  configuration's value, since writes are still taken.
- **Who may.** It needs the capability `cmd_ownerscripts`, which the
  bundled zone gives `smod` and above (`conf/groupdef.dir/smod`). **The
  zone-wide forms need a zone-wide group:** `?ownerscripts off`, `on`, an
  arena other than the one the player is in, and the listing need the
  capability in the player's zone-wide group (or a group for this session
  alone). A group that counts only in one arena (the staff list's for
  it, or the owner's or a co-moderator's group its record gives, if the
  operator gave those the capability) covers only that arena: its staff
  may use `?ownerscripts off <arena>` and `?ownerscripts on <arena>` for
  the arena they are in. That never lifts a zone-wide stop, nor an arena's
  stop that zone-wide staff set or repeated: only zone-wide staff lift
  those. Each change is logged, with who made it.
- An arena is named as the game names it (`duel`, `duel2`, `0`), and a
  name that isn't one is refused. An arena may be stopped before it runs.
  It stops that arena only: the public arenas share their scripts, so
  `?ownerscripts off 0` leaves them running in `1`, `2` and the others;
  stop each, or the zone.
- Sent privately, the command needs `privcmd_ownerscripts`, as every
  command does ([docs/lua.md](lua.md)).
- `?luastatus` gives an owner script's state and last error; its prints and
  warnings are in the arena's script log.

## Owner timers

Since zone-link 0.32.0 an arena may have up to 16 named timers: countdowns
that start, stop and restart on what happens in the arena, and do something
when they run out. They are off until the operator lists `timers` on
`OwnerWrites`; `TimersMax` (default 8) caps how many one arena may have.

```ini
[Arenas]
OwnerWrites = settings, timers
TimersMax = 8
```

`get_arena_timers` and `set_arena_timers` are in scope `arenas` and need
`arena_settings` in the arena (its owner and co-moderators) or
`zonelink_arenas` zone-wide. `set_arena_timers` is an owner write, checked
and counted as the others ([How a write is checked](#how-a-write-is-checked)),
and refused to staff too while `timers` is not on `OwnerWrites`;
`get_arena_timers` is not, and answers for a record in any state. Both take
a zone arena as the other owner writes do.

A timer names its `id`, `label` and `seconds`, and may give where the HUD
draws it, its look, colour and team, the triggers that start, stop and
restart it (`set`, `occupied`, `empty`, `flag_win`, `ball_goal`,
`end:<id>`), and up to four actions when it runs out (`message`, `banner`,
`start`, `reset_flags`). The spec's [Owner
timers](https://github.com/subspace-foundation/subspace-extensions/blob/main/spec/zone-link.md#owner-timers)
gives every rule; a list that breaks one is refused with `bad_timer`, which
names the timer and the member.

In the zone:

- The timers run while the arena is live. They start from `set` when it
  loads, or restarts, and when `set_arena_timers` replaces them; the
  replacement first clears every timer that was running.
- An arena runs the timers kept for its own name, except that every
  public arena (`0`, `1`, ...) runs those of the public arenas' folder,
  so a `set_arena_timers` on `0` reaches every live public arena. That is
  where a public arena takes its configuration from too: a folder of its
  own, such as `arenas/1/`, is read for neither. An arena that is still
  loading when its timers are set starts with the new list.
- `occupied` is the first player in an empty arena and `empty` the last one
  out, in a ship or spectating; bots don't count.
- `flag_win` is a win of the arena's own flag game, the one its
  configuration attaches (`fg_wz`, say). When a module has taken the flags,
  its wins start nothing, and `reset_flags` leaves its flags alone.
  `reset_flags` ends the arena's own game with no winner, so it is never a
  `flag_win`.
- `ball_goal` is a goal with any ball.
- Players whose pack declares `game_hud` 0.4.0 or later see the timers
  drawn (`HUD_TIMER`): the arena's `[Lua] HudPack` when they hold it and it
  does, else the first such pack they hold. A team's timer goes only to
  that team. They get every timer they should see when they enter, take the
  pack, change team, or when another pack takes over drawing them (the
  first then has every row cleared); a timer that starts or stops reaches
  them at most 10 times in any one second, held and never dropped, the
  clears first.
- Everyone else hears a timer's end in an arena message, `<label>: time is
  up.`, and a `banner` action's text as an arena message.

This server keeps the timers in `timers.json` in the arena's folder ([Where
it goes](#where-it-goes)). A file that is damaged, or holds a timer that
breaks the rules (edited by hand, say), is logged and read as no timers, so
the arena runs none; the next `set_arena_timers` replaces it. While it
can't be read for another reason, the timer ops answer `internal` and
write nothing over it.

## Known limits

- **The arena of a suspended or archived record still loads** for a moment
  when someone asks for it by name: nobody is let in, and the empty arena
  closes as any empty arena does.
- **A text setting keeps no spaces at its ends**: the configuration reader
  trims them, as for any setting.
- **A setting opened by `all` has no check beyond its type**: this server
  has no per-setting checks of a value for staff either, so any text of at
  most 1024 characters is written as it is.
- **A module that staff add to an owned arena by hand doesn't clear its
  section.** A section named after a module is locked only while the arena
  runs the module, so with `all` an owner can write keys there while it
  doesn't. A feature op that adds the module clears the section first, in
  the arena's `arena.conf` and in the owner's values (zone-link 0.27.0,
  oss-server#714; see [Feature bundles](zone-link.md#feature-bundles)). A
  module named in the arena's configuration by hand is not a feature op:
  it starts with a warning in the log naming the keys its owner wrote in
  its section, and reads them until they are taken out (oss-server#725).
- **A feature op whose rollback fails keeps its arenas' owner files
  held.** While an op that cleared an owner's values in a module's section
  has its journal, an owner write to that owner's files is refused `busy`
  and a pending map waits ([Feature bundles](zone-link.md#feature-bundles)).
  The journal normally goes when the op ends, and one a crash left is
  rolled back, and goes, at the zone's next start. If the rollback itself
  fails, the features store is blocked and keeps the journal, restarts
  included, so those writes stay `busy` until the operator runs
  `?features unblock`, which rolls the op back again. If that fails too,
  its answer names the journal's file: put back the files the journal
  names (it holds each one's bytes from before the op), delete the
  journal, then run `?features unblock` again.
- **An owner's value is kept as Latin-1**, as every setting is: a
  character above U+00FF is written as `?`. A value may not end in `\`,
  which would join the next line of `owner.conf` to it; it is `bad_value`.
