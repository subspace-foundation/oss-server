# 0002: Arena ownership: one arena per player, approved automatically within limits

**Status:** accepted.

## Context

Players want a place of their own in a zone: an arena with their map, their
look and their pick of game modes, without waiting for staff to set it up
for them. Staff want that without giving away the zone: no player should be
able to change what other arenas do, put code on the server, or fill the
zone with empty or abusive arenas.

The zone link ([zone-link 0.3.0](https://github.com/subspace-foundation/subspace-extensions/blob/main/spec/zone-link.md#arena-ownership))
gives a site a way to ask for an arena on a player's behalf and to show
every decision. That page specifies the ops; this record says why the
policy is what it is.

## Decision

1. **Ownership is per arena.** A player owns an arena, never the zone. The
   owner gets the group `arenaowner` in that arena only, and that group never
   carries `zonelink_features` or `zonelink_arenas`. Being an owner gives no
   right over any other arena or record.
2. **Requests are approved automatically, within limits.** The default mode
   is `auto`: a request that passes every check is made at once from a
   template. The limits are what keep that safe:
   - **one arena per player** (`PerPlayer = 1`), counting archived and
     suspended ones, so a player cannot collect arenas by letting them lapse;
   - **five new arenas a day for the whole zone** (`PerDay = 5`), so a burst
     of new accounts cannot flood it;
   - **names checked** against reserved names and look-alikes, and never
     ending in a digit, so an owned arena cannot pass for a public or
     staff one;
   - **staff can suspend at once**, with a public reason, and transfer or
     archive any owned arena.

   A zone that wants every request checked first sets `Mode = approve`.
3. **Arenas no one uses are archived after 30 days.** An active owned arena
   that no player has entered for `ArchiveAfterDays` (30) is archived: it
   stops running, its files are kept, and its owner can revive it. It is
   never archived automatically while someone is in it.
4. **Everything is in a public log.** Every request, approval, decline,
   suspension, archive, revival and transfer is an event with who did it
   and, for declines and suspensions, why. The log is never edited through
   the link.
5. **Owner content is cosmetic only; no owner Lua in this phase.** What an
   owner puts in their arena is art, sounds and the HUD's layout. An owner
   changes game rules only by choosing among signed features the zone's
   operator has listed for owners (`[Features] OwnerMay = listed`), checked
   exactly as a sysop's install is. Owners cannot upload scripts.

## Alternatives considered

- **Staff approve every request.** Safer against bad names, but staff become
  the bottleneck and players wait days. Limits plus suspension give most of
  the safety; zones that want review keep `Mode = approve`.
- **Several arenas per player.** More freedom, but empty arenas pile up and
  one player can hold many good names. One arena per player is enough to
  find out whether a player wants a zone of their own, which is the next
  step up.
- **Owner Lua now.** The most powerful option, and the riskiest: scripts
  from any player would run on the zone's server. A sandboxed owner-script
  tier may come later, through its own decision record. Until then owners
  configure modes that a trusted publisher signed.
- **Deleting unused arenas.** Frees names sooner, but loses an owner's work
  for good. Archiving keeps the files and lets the owner come back.

## Consequences

- oss-server implements the `arenas` scope: records, the log, the policy
  in `[Arenas]`, templates, the `arenaowner` group and the automatic
  archive.
- Operators get safe defaults with nothing to configure, and one switch
  (`Mode`) for review first.
- The owner writes (settings, map, level files) and co-moderators are
  specified later; until then an owner changes their arena only through
  staff or listed features.
- A later decision record is needed before any owner-supplied script runs.
