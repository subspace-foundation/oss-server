# Matchmaking

The `matchmaking` module puts players in queues and runs team matches from them, zone-wide. Players search alone or as a premade group. When a queue can fill every team, the module makes a match in the queue's arena and runs it from "found" to the result. A game mode plays the match; the module owns everything around it: who plays whom, the ready check, lag-outs, substitutes, holds and ratings.

It is not loaded by default. Add `matchmaking` to `conf/modules.conf` to use it.

Players use the commands below. A matchmaking pack, which speaks the `matchmaking` DATA messages of the subspace-extensions spec, can show the same thing in a window; it runs every request through the same handling as the commands.

## Phases of a match

1. **Arriving.** Each player is told the match was found. A player who isn't in the queue's arena is told to `?go` there. As each player arrives, they're put on their team's frequency, in their ship (a Warbird if they were spectating). Players have `ArriveSeconds`. A player who goes back to spectator counts as not arrived until they take a ship again.
2. **Ready check.** Every player types `?ready` within `ReadySeconds`.
3. **Countdown** of `CountdownSeconds`.
4. **Playing.** The queue's game mode runs the match.
5. **End.**
   - The mode reports the winner, and the result is rated.
   - If the queue's `TimeLimitSeconds` runs out first, the game mode may break the tie and name a winner (rated). Otherwise the match ends as a draw that isn't rated.
   - If every player has left and none comes back within `ReturnSeconds`, the match ends as a forfeit that isn't rated.

**If the match falls through before play** (a player didn't arrive, didn't ready, or left), those players are held. Everyone else goes back to their old place in the queue.

**During play, a player lags out** when they leave the arena, go to spectator, change frequency or disconnect. A player who changes frequency is also put in spectator, so no one stays on another team's frequency. While arriving, a player who changes frequency in a ship is put straight back on their team.
- They have `ReturnSeconds` to type `?return`, which puts them back on their team in their ship. Only `?return` does: a player who puts themselves back on the team's frequency is sent to spectator and told to type it.
- After that their slot is open, and the player who left is held. The arena, and everyone searching in the match's queue, is told.
- **Taking an open slot:** anyone in the arena may type `?sub`. For the first `SubPrioritySeconds`, only players searching in that queue may.
  - A held player can't take one.
  - Nor can someone who already played in that match, or who has a match of their own to `?return` to.
  - A sub keeps their place in every queue they are searching in. They are matched from it once their match is over.
- **`?requestsub`:** a player who types it offers their slot to a substitute, and plays on until one takes it. Then they go to spectator, with no hold. If they lag out in the meantime, it's an ordinary lag-out, and the hold applies when their time to return runs out. A player who has already lagged out can't use it.

**Frequencies:** no one outside a match can switch onto a frequency a match in the arena is using; they are put back in spectator.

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
SubPrioritySeconds = 10  ; an open slot goes to the queue's searchers first
Pack = example.matchmaking ; the matchmaking pack the module serves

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
Lives = 3                   ; team_versus: lives per player, 0 for no limit
FreqBase = 100              ; where its matches' frequencies start (1–9999)
```

A queue name is 1–16 bytes. A queue with a bad setting is skipped, with a warning in the log.

**Matches at once:** several matches may run in one arena at the same time. Each match takes its own block of frequencies, one per team, from `FreqBase` up.
- A block never holds one of the arena's public team frequencies (below `Team:DesiredTeams`), its spectator frequency (8025 unless the arena sets another) or any frequency from `Team:MaxFrequency` up.
- When no block is free, the match waits, and its players keep searching.
- A `FreqBase` whose first block would hold 8025, or run past 9999, is refused.
- The game's frequency balancer doesn't know about matches. With `Team:MaxPerTeam` set and every public team full, it puts new players on the frequencies just above the public teams. Keep `FreqBase` well above them (the default 100 is), or such a player lands on a match's frequency and is sent to spectator.

**Teams:** for now teams are picked first come, first served. A player in a match (a sub, say) keeps their place in other queues but isn't picked until they're free. Each group is kept on one team, and solo players fill the rest. Rating-balanced matching, holds and ratings are added separately; until then nobody is held and everyone counts as 500.

**Game modes:** the built-in `team_versus` is the default.
- **Lives:** each player starts with the queue's `Lives` (default 3; 0 for no limit), and each death in the match costs one.
- **Out:** a player with none left is out. They are put in spectator, which isn't a lag-out, and their slot isn't offered to a sub.
- **Score:** an enemy kill scores a point for the killer's team. A team kill costs a life but scores nothing. Kills from or of anyone outside the match don't count.
- **Winning:** the last team with a player still alive wins. If the time limit runs out first, the highest score wins. Level scores at the top are a draw that isn't rated.
- **Subs:** a sub takes over the lives left in the slot. A Lua mode plays a queue through `mm.play`. If a queue's `Mode` isn't loaded, joins are refused, with a message saying so.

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
| `?requestsub` | Offers your slot to a substitute; you play on until one takes it. |
| `?mm [queues]` | Staff: each queue's size, arena, mode, searchers and matches. |
| `?mm cancel <match>` | Staff: ends a match, unrated. |

Other modules may add `?mm` subcommands; `?mm` with an unknown one lists them all.

**Permissions:**
- Like any command, each needs its `cmd_<name>` permission in `conf/groupdef.conf`.
- `?mm` also needs the `matchmaking_admin` capability.
- The sample zone's `groupdef.dir/default` gives every player the player commands, and `groupdef.dir/mod` gives moderators and up `cmd_mm` and `matchmaking_admin`.

**Groups searching:** when a group's members change, its searches stop and its members are told. A group can search only in a queue that takes groups, and only if it isn't larger than one team.

## The matchmaking pack

Players holding the pack named by `Matchmaking:Pack` (offered in `[Packs]` like any pack) talk to the module with the `matchmaking` page's DATA messages, 0.2.0.
- **What they are sent:**
  - `QUEUES` when they ask, and when a queue changes while they're in a queue's arena or searching, or their own state changes;
  - `MATCH_STATE` for their match when they ask and when it changes;
  - `MATCH_END` when it ends;
  - `SUB_OFFER` when a slot opens in a match they could take it in (they search in its queue, or are in its arena and in no match);
  - `GROUP_STATE` when they ask and when their group or invite changes;
  - `RESULT` for each request.
- **Batching:** changes are gathered every quarter second, so a burst of them sends one message.
  - `MATCH_STATE` goes out at most 4 times a second.
  - `QUEUES` and `GROUP_STATE` go out at most 2 of each per whole second, replies to asking included. One held back is sent with the latest view when the next is allowed.
- **Requests:** `JOIN`, `LEAVE`, `SUB_ACCEPT`, `READY` and `GROUP` run through the same handling as `?next`, `?cancel`, `?sub`, `?ready` and `?group`, including their permissions (`cmd_next` and so on), and `RESULT` carries the line the command would print.
- **Limits:** a player may make 8 requests a second. More are answered `busy`, and past 16 dropped.
- **Names:** a `MATCH_STATE` too long for one frame has its names shortened.
- **Chat:** a pack holder doesn't get the chat lines the messages repeat (match found, ready check, lag-outs, open slots, group news). They still get the ones the page has no field for: which arena to go to, why a match was cancelled, and how to get back in. While an invite is already waiting, a new one goes to chat too, along with the earlier one, since the page shows only the latest.

## For game modes and other modules

The module's interfaces live in `oss_server::modules::matchmaking`. Each one can be replaced on its own:
- **`Mode`** plays matches. Register one with `register_mode`; `mode_names` lists those registered. Lua modules register theirs through `mm.play` ([Lua](lua.md#matchmaking-modes)).
  - It gets `start` with the teams.
  - During play: `lagged_out`, `returned`, `slot_opened`, `subbed`, and `tick` once a second.
  - `time_up` when the time limit runs out, where it may call `lifecycle::finish` to break a tie.
  - `ended` at the end.
- **Reporting from a mode:** `lifecycle::set_score`, `lifecycle::set_lives` and `lifecycle::finish`.
- **`Ratings` and `Holds`** supply ratings and holds. Set them with `set_ratings` and `set_holds`.
- **`Matcher`** picks the teams from a queue's free entries, given the queue's name, and may estimate the wait for `QueueView::est_wait`. Set it with `set_matcher`.
- **`Events`** is told what a client should see: queue, group and match changes, ends and open slots. Add a listener with `add_events`, or `add_events_once` to add one only once per load of the module. Its `quiet` leaves out the module's own chat lines for a player who sees the same another way, such as a matchmaking pack; replies to their commands are still sent.
- **`register_mm_command`** adds a `?mm` subcommand.
