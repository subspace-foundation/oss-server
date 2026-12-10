# Matchmaking

The `matchmaking` module puts players in queues and runs team matches from them, zone-wide. Players search alone or as a premade group. When a queue can fill every team, the module makes a match in the queue's arena and runs it from "found" to the result. A game mode plays the match; the module owns everything around it: who plays whom, the ready check, lag-outs, substitutes, holds and ratings.

It is not loaded by default. Add `matchmaking` to `conf/modules.conf` to use it.

Players use the commands below. A matchmaking pack, which speaks the `matchmaking` DATA messages of the subspace-extensions spec, can show the same thing in a window; it runs every request through the same handling as the commands.

## Phases of a match

1. **Arriving.** Each player is told the match was found. A player who isn't in the queue's arena is told to `?go` there. As each player arrives, they're put on their team's frequency, in their ship (a Warbird if they were spectating). Players have `ArriveSeconds`.
2. **Ready check.** Every player types `?ready` within `ReadySeconds`.
3. **Countdown** of `CountdownSeconds`.
4. **Playing.** The queue's game mode runs the match.
5. **End.**
   - The mode reports the winner, and the result is rated.
   - If the queue's `TimeLimitSeconds` runs out first, the match ends as a draw that isn't rated.

**If the match falls through before play** (a player didn't arrive, didn't ready, or left), those players are held. Everyone else goes back to their old place in the queue.

**During play, a player lags out** when they leave the arena, go to spectator, change frequency or disconnect.
- They have `ReturnSeconds` to type `?return`, which puts them back on their team in their ship.
- After that their slot is open: anyone in the arena may type `?sub` to take it, and the player who left is held.
- A player who types `?requestsub` opens their own slot at once, with no hold.

## Configuration

In `conf/global.conf`:

```ini
[Matchmaking]
Queues = 2v2, 3v3        ; up to 8 queues, in the order players see them
ArriveSeconds = 30       ; to get to the arena
ReadySeconds = 30        ; for the ready check
CountdownSeconds = 5
ReturnSeconds = 30       ; for a lagged-out player to ?return
InviteSeconds = 60       ; until a group invite lapses
MaxGroupSize = 8         ; 1–8

[Queue.2v2]
Description = Two on two.   ; up to 32 bytes
Teams = 2                   ; 2–4
TeamSize = 2                ; 1–8, at most 16 players in all
Arena = 2v2                 ; default: the queue's name
Mode = team_versus          ; the game mode that plays it (the default)
Solo = 1                    ; players may search alone
Groups = 1                  ; groups may search
RatingGroup = 2v2           ; results count here (default: the queue's name)
TimeLimitSeconds = 0        ; 0 for none
FreqBase = 100              ; the first frequency its matches use
```

A queue name is 1–16 bytes. A queue with a bad setting is skipped, with a warning in the log.

**Matches at once:** several matches may run in one arena at the same time. Each match takes its own block of frequencies from `FreqBase` up.

**Teams:** for now teams are picked first come, first served. Each group is kept on one team, and solo players fill the rest. Rating-balanced matching, holds and ratings are added separately; until then nobody is held and everyone counts as 500.

**Game modes:** the built-in `team_versus` is the default. A Lua mode plays a queue through `mm.play`. If a queue's `Mode` isn't loaded, joins are refused, with a message saying so.

## Commands

| Command | What it does |
|---|---|
| `?next [<queue>[,<queue>...]]` | Searches for a match in the queues named, or in the queue played in this arena. A player may search in several queues at once; being matched in one ends the others. A group's member searches for the whole group. |
| `?cancel [<queue>]` | Stops searching in one queue, or in all of them. |
| `?group` | Shows your group and any invite waiting for you. |
| `?group invite <name>` | Invites a player, starting a group if you have none. Only the leader invites. |
| `?group accept <name>` / `?group decline <name>` | Answers an invite. |
| `?group leave` | Leaves your group; the next member leads. A group left with one player ends. |
| `?group disband` | Ends the group (leader only). |
| `?ready [on\|off]` | Says you're ready in your match's ready check; with no argument it toggles. |
| `?return` | Takes your slot back after lagging out. |
| `?sub [<match>]` | Takes an open slot in a match being played in this arena. |
| `?requestsub` | Opens your own slot for a substitute. |
| `?mm [queues]` | Staff: each queue's size, arena, mode, searchers and matches. |
| `?mm cancel <match>` | Staff: ends a match, unrated. |

**Permissions:** like any command, each needs its `cmd_<name>` permission in `conf/groupdef.conf`. The zone's default groups give players everything but `?mm`.

**Groups searching:** when a group's members change, its searches stop and its members are told. A group can search only in a queue that takes groups, and only if it isn't larger than one team.

## For game modes and other modules

The module's interfaces live in `oss_server::modules::matchmaking`. Each one can be replaced on its own:
- **`Mode`** plays matches. Register one with `register_mode`. It gets `start` with the teams, then `returned`, `subbed`, `tick` once a second, and `ended`.
- **Reporting from a mode:** `lifecycle::set_score`, `lifecycle::set_lives` and `lifecycle::finish`.
- **`Ratings`, `Holds` and `Matcher`** supply ratings, holds and how teams are picked. Set them with `set_ratings`, `set_holds` and `set_matcher`.
- **`Events`** is told what a client should see: queue, group and match changes, ends and open slots. Add a listener with `add_events`.
