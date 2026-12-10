# Owned arenas

The `arenaown` module lets players own an arena: they ask for one on a
linked creator site, the zone makes it from a template, and the owner gets
the group `arenaowner` in that arena, and only there. Staff decide on
requests, suspend, archive, revive and transfer arenas from the site. It
implements the arena ownership part of the `zone-link` 0.3.1 spec of
[subspace-extensions](https://github.com/subspace-foundation/subspace-extensions)
(`spec/zone-link.md`, "Arena ownership"); why the policy is what it is is in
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
   may manage bots in their own arena ([Bots](bots.md)).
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
```

| Key | Meaning |
|---|---|
| `Mode` | `auto`: a request that passes every check is approved at once. `approve`: every request waits for staff. Any other value is `approve`, with a warning. |
| `PerPlayer` | How many arenas one player may own, archived and suspended ones included (declined requests don't count). |
| `PerDay` | How many requests the whole zone accepts in any 24 hours. |
| `Templates` | Template folders in `arena-templates/`, comma-separated; the first is used when a request names none. |
| `ArchiveAfterDays` | An active arena that nobody has entered for this many days, and that is empty, is archived. `0` never archives. |
| `Reserved` | Names nobody may request, comma-separated, besides `admin`, `help`, `mod`, `pub`, `public`, `staff`, `sysop` and `zone`. |

Numbers are 0 to 65535. A value that isn't valid is replaced by its default,
and the zone logs a warning under `arenaown` when it starts. The policy is
read again for each request, so a changed `global.conf` applies once the zone
reloads it.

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
| `suspended` | Staff closed it, with a public reason. Players in it are sent to arena `0`, and nobody may enter. The files are kept. |
| `archived` | Closed because nobody used it (or staff archived it). Nobody may enter; the files are kept; the owner or staff can revive it. An arena with players in it is never archived. |

Staff may suspend an active or archived arena, archive an active one, revive
a suspended or archived one, and transfer one that is active, suspended or
archived to a player the zone knows (one who has logged in) and who owns
fewer than `PerPlayer` arenas. The owner of an archived arena may revive it
themselves; a suspended arena only staff can revive.

The owner's group applies only while the record is active, and only in that
arena. A line for the owner in that arena's section of `conf/staff.conf`
comes first.

## Where it is kept

`data/arenas.json` holds the records and the whole arena log. It is written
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

## Known limits

- **The arena of a suspended or archived record still loads** for a moment
  when someone asks for it by name: nobody is let in, and the empty arena
  closes as any empty arena does.
- **Owner writes** (settings, map, level files) are reserved by the spec and
  not offered yet: an owner changes their arena through staff, or through
  the features the operator lists for owners (`[Features] OwnerMay = listed`
  and `OwnerList`; see [docs/zone-link.md](zone-link.md#feature-bundles)).
