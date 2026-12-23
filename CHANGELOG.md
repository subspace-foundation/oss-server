# Changelog

Changes that zone operators should know about, newest first. Each release's
notes on GitHub cover what is listed under its version here.

## Unreleased

### Changed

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
