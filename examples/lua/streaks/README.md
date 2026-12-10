# streaks

An example [Lua server module](../../../docs/lua.md) that pays players. It
counts each player's kills in a row, announces streaks to the arena at set
counts, and pays a bonus into the player's wallet through the ledger
(`wallet.credit`, lua-server-api 0.5).

- **Counting.** A kill adds one to the killer's streak when the victim is
  on another team and at least `MinPlayers` players are in ships in the
  arena. A streak ends, back to 0, when its owner dies, leaves the arena or
  goes to spectator. Streaks are kept in memory only, so a reload or a
  reconnect starts from 0.
- **Bots count.** lua-server-api 0.5 doesn't say which players are bots
  (fake players), so this module counts bot kills, and bots in ships count
  toward `MinPlayers`, until lua-server-api 0.6 adds that
  (subspace-foundation/subspace-extensions#110).
- **Announcements.** Reaching a streak count announces "`<name>` is on a
  `<n>`-kill streak!" to the arena. Past the last count, with `Repeat` set,
  every `Repeat` more kills announce again. With `EndAnnounce` set, the
  arena hears who ended a streak of at least that many kills.
- **Bonus.** Each announced streak pays that count's `Money` and `Exp`: one
  ledger row with reason `streak`, naming the module. A player whose client
  holds the shop pack also sees a `REWARD` notice ("`<n>`-kill streak") before
  the new `INVENTORY`. A repeat pays the last count's bonus again. Where the
  ledger refuses a bonus (no access, over a limit or the per-call cap, or no
  shop in the arena), the streak is still announced and nothing is paid.

## Setting up

Copy this folder into the zone's `lua/` folder, then add to the arena:

```ini
[Modules]
AttachModules = items      ; the shop and its wallets

[Lua]
Modules = streaks

[Ledger.streaks]
EarnPerPlayerHour = 2000   ; the most it may pay one player in an hour

[streaks]
Thresholds = 5 10 15 25    ; kill counts that announce and pay; empty = off
Money = 50 100 150 250     ; the bonus at each count, in the same order
Exp = 5 10 15 25
Repeat = 5                 ; past the last count, again every this many kills
EndAnnounce = 10           ; announce who ends a streak of at least this many
MinPlayers = 2             ; players in ships needed for a kill to count
```

`Thresholds` may be in any order, and entries that aren't whole numbers
above 0 are skipped. The n-th `Money` and `Exp` entries go with the n-th
`Thresholds` entry, and a missing entry pays nothing. `Money` and `Exp`
entries are whole numbers of 0 or more: the ledger only pays, so taking
money or experience away isn't supported. A negative or non-numeric entry
stops the module when it loads, and `?luastatus` shows the error naming
the entry.

## Tests

`crates/oss-server/tests/lua_streaks.rs` runs this file in a zone. It covers
counts and repeats with their bonuses, the `REWARD` a pack holder sees,
every way a streak ends, kills that don't count, `MinPlayers`, nothing
happening without counts, an arena without a shop, and a bonus refused at
the per-call cap.
