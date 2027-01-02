# Staff groups: zone-wide and per arena

A player's groups come from `conf/staff.conf` (see
[Groups in an owned arena](arenaown.md#groups-in-an-owned-arena) for how the
groups that count in an arena combine). A group comes from one of these:

- the zone-wide section, `[(global)]`: it counts in every arena;
- one arena's section, `[<arena>]`: it counts in arenas of that base name
  only;
- an owned arena's record (`arenaowner`, `arenacomod`): it counts in that
  arena only;
- the session (`?grplogin`, `?setgroup -t`): it replaces every other group
  until the player leaves the arena or logs off.

A sysop is a sysop everywhere; an arena's owner or an arena's staff have
power in that arena only. So the forms of `?setgroup` and `?rmgroup` below
whose effect reaches past the arena, and the zone-wide forms of
`?ownerscripts` ([Stopping them](arenaown.md#stopping-them)), need their
capability in a **zone-wide group** (the `[(global)]` group, or a session
group), not in a group that counts in one arena only. The same capability
in an arena's section is enough for what stays in that arena.

## `?setgroup` and `?rmgroup`

As before, in every form, `?setgroup <group>` needs `higher_than_<group>`
for the group being given, and both commands need `higher_than_<g>` for
every group `g` that counts for the target. On top of that:

| Form | Needs, in a zone-wide group |
| --- | --- |
| `?setgroup <group>`: writes the target's arena's section | nothing more |
| `?setgroup -a <group>`: writes `[(global)]` | `higher_than_<group>`, and `higher_than_<g>` for the target's zone-wide group `g` |
| `?setgroup -t <group>`: a group for the session | `higher_than_<group>`, and `higher_than_<g>` for every group of the target's |
| `?setgroup <group>` on a target in no arena yet, which has no section to write and so sets a group for the session | as `-t` |
| `?setgroup` in any form on a target in a session group | as `-t` |
| `?rmgroup` when the target's reported group is their zone-wide group or a session group | `higher_than_<that group>` |
| `?rmgroup` when it comes from the arena's section or record | nothing more |

So with the shipped `groupdef.conf`, a player listed as `smod` under
`[duel]` alone can give and take away `duel`'s groups in `duel`, and give a
zone-wide mod a group for `duel`, but can't give anyone `-a mod` or
`-t mod`, or take a zone-wide mod's group away. A player listed as `smod`
under `[(global)]` can do all of these.

### A target in another arena

The shipped groups can't send `?setgroup` or `?rmgroup` to a player in
another arena: that needs `rprivcmd_setgroup` or `rprivcmd_rmgroup`, judged
in the target's arena. A zone that adds them to a group gets the sender's
rights over the target judged there too: the `higher_than_<group>` checks
above count the groups the sender has in the target's arena, not in their
own. An arena's staff have no rights over players in another arena unless
their groups there give them. A session group of the sender's
(`?grplogin`, `?setgroup -t`) doesn't count there either, for the target-arena
checks (`higher_than_<group>` there, and `rprivcmd_<name>`): they count the
groups the staff list and the arena's record give the sender in that arena.
The zone-wide check for the `-a` and `-t` forms still counts the sender's
session group.

`?setgroup` still refuses `arenaowner` and `arenacomod` in a zone with owned
arenas, whoever asks: they come from the arenas' records (`?arenaowner`).
