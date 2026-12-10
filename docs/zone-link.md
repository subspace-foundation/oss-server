# The zone link

The `zonelink` module links a zone to a creator site: a website where owners
look at, and in later versions change, their arenas without logging in to the
server. It implements the `zone-link` 0.2.1 spec of
[subspace-extensions](https://github.com/subspace-foundation/subspace-extensions)
(`spec/zone-link.md`).

- **The zone dials out.** It opens a WebSocket (`wss://`) to the site and keeps
  it open. The zone opens no port and works behind NAT.
- **The zone decides.** The site acts only for players who typed a code from
  the site in this zone (a *binding*), and every request is checked against
  this zone's own groups at that moment.
- **Read, and with the scope `features`, feature bundles.** The site can list
  arenas and read an arena's settings, its map and its level files (LVZ). With
  `Scopes = read, features` it can also install, configure, update and remove
  signed feature bundles (see [Feature bundles](#feature-bundles)).

## Setting it up

1. Add `zonelink` to `conf/modules.conf`.
2. In `conf/global.conf`:

   ```ini
   [ZoneLink]
   Site = wss://site.example/link/v1
   Scopes = read
   ```

3. Give the capabilities in `conf/groupdef.dir/` (the example zone does):
   - `cmd_link` to `default`, so players can bind themselves with `?link`;
   - `zonelink_link`, `zonelink_zone` and `cmd_unlink` to `sysop`;
   - `zonelink_arena` to the group you make arena owners, given per arena in
     `conf/staff.conf` (`[duel]` / `SomeOwner = arenaowner`).
4. Link the zone, one of two ways:
   - **in game:** on the site choose to add a zone and copy the code, then, logged
     in as a sysop, type `?link 7KQ2-M9XD`. That links the zone and you;
   - **in configuration:** put the code in `[ZoneLink] Claim` and restart. That
     links the zone with nobody bound yet.

   Once linked, **remove the `Claim` line** from `global.conf`. A used code is
   worthless to anyone else, but a stale line misleads the next operator, and
   if the link is ever revoked the zone would try the dead code again.

`?link` alone says how the link stands.

## Feature bundles

With `Scopes = read, features`, a player whose global group has
`zonelink_features` can manage feature bundles from the site. The zone
installs only bundles that are:

- fetched from `[Features] Sources` (https origins; default
  `https://subspacefoundation.com`), and
- signed by a key in `[Features] Keys`.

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

## Players

A player gets a code on the site ("link me in this zone") and types `?link
<code>` in the zone. Only players logged in with a verified password can do
this, since anyone can type an unverified name. A binding by itself gives no
rights:

| The player's group has | They may open |
|---|---|
| `zonelink_zone` (globally) | every arena |
| `zonelink_arena` (in that arena) | that arena |
| neither | the arena list only |

Taking someone out of a group takes effect on their next request.

## What the site sees

| Operation | Gives |
|---|---|
| `zone_info` | the zone's `[Directory] Name`, software, player count |
| `list_arenas` | arenas with a folder under `arenas/` plus running ones (not template folders such as `(default)`), players, whether you may open each, map name, size and SHA-256 |
| `get_settings` | an arena's settings after includes, except all of `[Modules]` and `General:Map`, `General:LevelFiles`, `General:ScoreGroup`, `General:NeedCap` and `Misc:LevelFiles` |
| `get_map` | the arena's map file, up to 2 MiB |
| `list_files` | the arena's level files with size and SHA-256 |

Keep passwords and tokens out of arena configuration: `get_settings` sends it.

## Unlinking

- `?unlink`: the zone tells the site and forgets the link (deletes the state file).
- `?unlink <name>`: removes that player's bindings.
- The site can revoke the link, or reject the zone's proof (`unauthorized`,
  for example after the site lost or reset its records). Either way the zone
  forgets the link, logs an error under `zonelink`, and stops dialling until it
  is linked again with a new code.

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
  with many large arenas will feel a hitch on each `list_arenas`. Moving reads
  off the game thread, with a cache, is planned with the write operations.
- **The state file** is written to a temporary file, flushed and renamed over
  the old one, but the folder itself is not flushed, so a power cut right after
  linking can lose the new link (link again with a new code). On Windows the
  file gets the folder's default permissions, not owner-only: keep the zone
  folder private there.
