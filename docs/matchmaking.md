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
   - If the queue's `TimeLimitSeconds` runs out first (it counts from the countdown's end, so a game mode's own setup, such as Escort's, uses part of it), the game mode may break the tie and name a winner (rated). Otherwise the match ends as a draw that isn't rated.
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
RatingGap = 100          ; the widest gap between teams' average ratings, at first
RatingGapPerSecond = 2   ; how much that widens per second the match's longest-waiting entry has waited
PatienceSeconds = 120    ; seconds until an entry's wait outranks the gap (0–3600)
MonthlySeasons = 2v2     ; rating groups that start a new season each month (none by default)
Database = data/matchmaking.db ; ratings, matches and holds, relative to the zone (with -wal and -shm files beside it)

[Queue.2v2]
Description = Two on two.   ; up to 32 bytes
Teams = 2                   ; 2–4
TeamSize = 2                ; 1–8 (default 1), at most 16 players in all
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

**Teams:** see [Teams, ratings and holds](#teams-ratings-and-holds). A player in a match (a sub, say) keeps their place in other queues but isn't picked until they're free.

**Game modes:** the built-in `team_versus` is the default.
- **Lives:** each player starts with the queue's `Lives` (default 3; 0 for no limit), and each death in the match costs one.
- **Out:** a player with none left is out. They are put in spectator, which isn't a lag-out, and their slot isn't offered to a sub.
- **Score:** an enemy kill scores a point for the killer's team. A team kill costs a life but scores nothing. Kills from or of anyone outside the match don't count.
- **Winning:** the last team with a player still alive wins. If the time limit runs out first, the highest score wins. Level scores at the top are a draw that isn't rated.
- **Subs:** a sub takes over the lives left in the slot. A Lua mode plays a queue through `mm.play`. If a queue's `Mode` isn't loaded, joins are refused, with a message saying so.

## Teams, ratings and holds

**Picking teams:** the module chooses, from every entry waiting (solo players and groups), a set that fills every team exactly. See [How matches are picked](#how-matches-are-picked).
- It splits the set into teams so the gap between the strongest and weakest team's average rating is as small as it can be, keeping each group on one team.
- It makes the match only if that gap is within `RatingGap`, plus `RatingGapPerSecond` for each second the match's longest-waiting entry has waited. Until then they keep searching, and the allowed gap widens.
- A player with no rating to show yet counts as 500.
- **Wait estimate:** the average of the queue's last 10 waits; none until there is one.

### How matches are picked

Of the matches within their allowed gap, the module prefers, in order:

1. **More of the queue:** matches that use more players. Teams have a fixed size, so every match uses as many players, and this never decides between them.
2. **The longest wait:** the match whose longest-waiting entry has waited longest. An entry that can't be matched within the gap (it is far from everyone, say, or a group that doesn't fit) doesn't hold up the entries behind it.
3. **The smallest gap** between the teams. Of matches that are just as good, the one with the longer-waiting entries goes.

**Patience:** an entry that has waited `PatienceSeconds` (in `[Matchmaking]`; default 120, from 0 to 3600) is out of patience. Its wait then outranks every other preference: the match made holds every entry out of patience that it can, the longest-waiting first, even if a closer match leaves one out. It is never put in a match past the allowed gap. With 0, every entry's wait comes first.

**The budget:** the search is bounded. The module picks teams once a second. Each time, all queues together search for at most about a millisecond, and each queue gets an equal share of that, so a queue that never matches can't hold up the others. A search that runs out of its share goes on where it stopped a second later.
- It works on a snapshot of the queue. A player who joins waits for the search in progress to finish before it counts them. If the search has already taken about 10 seconds, it gives way to a new one with the newcomers. A player who leaves is forgotten by the search, which goes on without them.
- It goes through the matches by their longest-waiting entry, the longest first. The matches of one entry may take half of what is left of about 5 seconds of searching (about 2.5 seconds for the first); the last entry that can still fill the teams may take all of it. In practice a queue of 64 players for 10v10 is matched in a few seconds.
- An entry whose matches can't all be tried in that time is left for the next. So one hopeless entry in a large queue costs a few seconds, not the whole queue, even while players come and go. A search that finds nothing is only done again when the queue changes, or when the widening gap could change the answer.
- A search keeps the patience it started with: an entry that runs out of patience while one is under way counts from the next search, at most about 10 seconds later.

The way the search chooses entries (the preference order, patience, and going through the matches by their longest-waiting entry) uses ideas and code from Match Engine by Reclamation Labs, under the MIT License. See [THIRD-PARTY-NOTICES.md](../THIRD-PARTY-NOTICES.md).

**Ratings:** OpenSkill ratings, kept per rating group (a queue's `RatingGroup`).
- Updated when a match ends with a result from its game mode: a win, a draw, or a time limit the mode breaks. A time limit with no result, a forfeit (every player left) and a cancelled match aren't rated.
- A group is one group however queues spell it: `RatingGroup = Duel` and `duel` share ratings and seasons.
- **Displayed rating:** 500 + 20 × (mean − 3 × uncertainty), rounded, at least 100, so a new player shows about 500. It is shown once a player has played 5 matches in the season; until then, `?mm rating` shows how many of the 5 they've played.
- **Record:** each rating row keeps the season's rated wins, losses and draws, and the name the player last played under. They count from this version on: older matches can't be matched to a rating group's season.
- **Decay:** a player's uncertainty grows with the time since their last rated match, which lowers the displayed rating; their mean stays.
- **Seasons:** off unless the group is in `MonthlySeasons`, which starts a new season on the first of each month (UTC). Staff start one by hand with `?mm season new <group>`. A new season keeps each player's mean, raises their uncertainty and starts their 5 placement matches again.
- **Substitutes:** each slot counts once in its team's strength, as the time-weighted mix of the players who held it. A player who played a share of the match counts for that share of their mean and of their variance, so their rating changes by that share of a full match's change. Under 1% of the match, it doesn't change.

**Leaderboards and ranks:** each rating group has a leaderboard for its current season.
- **Who is ranked:** only players who have finished this season's 5 placement matches in the group. A player still placing has no rank.
- **Order:** by displayed rating, decay included, highest first.
- **Place:** counted from 1. Players with the same displayed rating share a place, and the next place skips as many: 1, 2, 2, 4. Within a tie, players are listed by name, case ignored.
- **Rank:** a player's place on their group's board, out of everyone ranked there. A player card's `rank` (subspace-foundation/subspace-extensions#516) is this place.
- **When it changes:** the board is worked out from the ratings in memory, never by a query to the store, and only when someone asks for it. It is worked out again at the next ask after a rated match ends or a season starts, and after a minute, so decay, which lowers displayed ratings slowly, shows within a minute.
- `?mm top <group> [<page>]` lists it, 10 lines a page: place, name, rating and the season's record. `?mm rating [<name>] [<group>]` shows a rank beside the rating, or how many placement matches are left. Its text is a name (which may hold spaces), a name then a group (the last word, when a queue uses it), or a group alone for your own. A rating group whose name has a space can't be typed in `?mm top` or `?mm rating`. A ranked player's rating and record there are the board's, from the same moment as the rank, so they match `?mm top`.

The leaderboard's order and shared places use ideas and code from Match Engine by Reclamation Labs, under the MIT License. See [THIRD-PARTY-NOTICES.md](../THIRD-PARTY-NOTICES.md).

**Duel records:** for the match type `duel` (the [Duel](../examples/lua/duel/README.md) mode), each player's record is kept with their ratings.
- Only rated duels count: played, wins, losses, draws, kills and deaths (the player's own, in the match's arena while they played in it), the best displayed rating after a duel, and the current and best run of wins. A loss or a draw ends a run.
- An unrated end (a reload, a stopped mode, a cancelled match, a team nobody played for) counts for nothing.
- After each rated duel, each player is told their rating, its change and their record: `Duel: rating 1520 (+14), 12-5` (draws, when there are any, as `12-5-2`). While placing, the line says how many rated duels are left before the rating shows.
- `?duelstats [<name>]` shows a record: also the rating's uncertainty (one standard deviation, in display points) and the streaks.
- The record keeps the rating group of the player's last duel, where its current rating is read.
- For a zone link to serve later, the record has a stable shape (`DuelStats`) and the op is to be called `duel_stats`; it is not in the zone-link spec yet.
- The mode was called `lives-duel`. A queue's `Mode` and a module's `mm.play` still take that name and play `duel`; ratings belong to the rating group, so they carry on.

**Holds:** a held player can't search, and `?next` tells them how long is left.
- **A match falling through before play** (not arriving or not readying in time, or leaving): 3 minutes.
- **Leaving during play** for good (not returning in time): 5 minutes, then 15, then 60 for each further leave within 24 hours.
- **No hold** for leaving once the match's outcome is decided, or for a player who used `?requestsub` and was replaced.
- Staff end a player's holds with `?mm hold clear <name>`. They stay on record and still count toward the next leave's hold.

**The store:** ratings, matches, holds and duel records are kept in `Database`, an SQLite file, so they last through a restart.
- It is read once when the module loads; after that the game loop works from memory, and a separate thread writes. A match and its players' ratings are written in one transaction.
- **If the store falls behind,** writes wait in memory and are handed over each second. At most 100,000 wait; past that the oldest are dropped. A warning is logged at most once a minute.
- **If it can't be opened or read,** ratings and holds are kept in memory only, with an error in the log, so a stored file is never overwritten with empty ratings.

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
| `?duelstats [<name>]` | A player's rated duel record, or yours. |
| `?mm top <group> [<page>]` | Everyone: a rating group's leaderboard this season, 10 lines a page. |
| `?mm rating [<name>] [<group>]` | Everyone: a player's rating, rank and record this season in one rating group, or in every queue's; for a player still placing, how many placement matches are left. Staff also see the mean, uncertainty and matches. |
| `?mm [queues]` | Staff: each queue's size, arena, mode, searchers and matches. |
| `?mm cancel <match>` | Staff: ends a match, unrated. |
| `?mm season new <group>` | Staff: starts a new season in a rating group. |
| `?mm hold clear <name>` | Staff: ends a player's holds. |

Other modules may add `?mm` subcommands; `?mm` with an unknown one lists them all.

**Permissions:**
- Like any command, each needs its `cmd_<name>` permission in `conf/groupdef.conf`.
- `?mm top` and `?mm rating` need only `cmd_mm`: reading the board needs no staff capability. The rest of `?mm` also needs the `matchmaking_admin` capability. A staff group from `conf/staff.conf` applies only to a player who logged in with their own password, not with a zone password (see [the test zone](test-zone.md#matchmaking)).
- The sample zone's `groupdef.dir/default` gives every player the player commands and `cmd_mm` (for `?mm top` and `?mm rating`), and `groupdef.dir/mod` gives moderators and up `matchmaking_admin`.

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
- **`Ratings` and `Holds`** supply ratings and holds; the defaults are the stored ones above. Replace them with `set_ratings` and `set_holds`.
- **`Matcher`** picks the teams from a queue's free entries, given the queue's name, and may estimate the wait for `QueueView::est_wait`. The default balances ratings, as above; `matcher::FirstCome` picks first come, first served. Set one with `set_matcher`.
- **`Events`** is told what a client should see: queue, group and match changes, ends and open slots. Add a listener with `add_events`, or `add_events_once` to add one only once per load of the module. Its `quiet` leaves out the module's own chat lines for a player who sees the same another way, such as a matchmaking pack; replies to their commands are still sent.
- **`register_mm_command`** adds a staff `?mm` subcommand (`queues`, `cancel`, `top` and `rating` are the module's own).
- **`board::leaderboard`** and **`board::rank`** give a rating group's board and a player's rank, as `?mm top` and `?mm rating` show them.
