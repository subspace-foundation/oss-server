# 0001: A native wallet and items ledger; game features as server pack scripts

**Status:** accepted.

## Context

A zone's economy has two kinds of code in it.

- **The ledger:** who holds how much money and experience, and which items
  are in each of a player's ship hulls. This is state that must never be
  wrong. A crash must lose nothing, a change must be all or nothing, and every
  change must be traceable.
- **The game features:** everything that decides *when* a player is paid or
  charged, and what an item does. Kill rewards, streaks, a ring the teams
  fight over, abilities, the shop's prices and rules, cosmetics. Every zone
  wants its own, and they change often.

Until now both have been Rust modules compiled into oss-server: `items` holds
the ledger and the shop, and `rewards`, `abilities` and others build on it.
That makes each new feature a server release, puts a zone's own content in
the shared server, and gives every feature full access to every balance.

oss-server already runs server-side Lua modules shipped in packs
(`lua-server-api`). They run under an instruction and memory budget, are
stopped when they misbehave without taking the zone down, and reload without
a restart. What they lack is a safe way to touch money and items.

## Decision

1. **The ledger stays native.** Money, experience and per-hull items are kept
   by one small, generic ledger in oss-server. It is stored in SQLite through
   `persist`, speaks the `shop` wire messages (`INVENTORY`, `REWARD` and the
   requests), and has a chat-command fallback for classic clients. It holds
   no game rules of its own beyond keeping balances valid.
2. **Game features are server pack scripts.** Every feature that pays, charges
   or gives items is a server-side Lua module that calls the ledger.
3. **Scripts never write a balance.** The only calls are:
   - `wallet.credit` and `wallet.debit`: money and experience;
   - `items.give`, `items.take` and `items.count`: items in a hull.

   No call sets a balance, reads another module's data, or bypasses the
   checks below.
4. **Every call is checked and recorded:**
   - **A per-call cap**, set by the zone: the most one call may move.
   - **Rate limits per module and per player**, set by the zone: how much
     a module may move for one player in any hour.
   - **One ledger row per change**, holding the module's id and the reason
     the script gave, beside the amounts as applied (after saturating at 0
     and the type's maximum).
   - **One SQLite transaction per call.** It changes everything or nothing,
     and a refused call leaves no row.
   - **An error code for every refusal** (over the cap, over the rate, no
     wallet, not here), so a script can tell its player why.
5. **Staff are told when an economy script stops.** If a module that has used
   the ledger is stopped (budget overruns, a load failure, or an unload),
   online staff holding a capability get an alert naming the module and the
   reason, and the log records it. A silent economy failure would look like
   players' money going missing.

### What stays native

These are protocol, security or hosting, not game content:

- `extension`: the extension frame and capability handshake.
- `packsettings`: the per-arena pack settings store.
- `grants`: what players own, by kind and id.
- `cmdlist`: command discovery.
- the Lua host itself.
- `zonelink`: links between zones.
- `webstatus`: the read-only status endpoint.
- `anticheat`: server-side checks.
- `bots`: the bot runner.
- the ledger: `items`, reduced to the ledger.

### What moves to scripts

Each item below says what the API still needs before the move.

- **streaks:** the wallet calls. It is the first example.
- **rewards** (kills, objectives, time online, staff adjustments): the
  wallet calls, and a staff command with capability checks.
- **hill:** the wallet calls for a prize. Its ring and scoring already fit
  the game API.
- **voice:** speaking as a player (a say-as-player action, with the same
  flood and filter rules as chat).
- **nameeffects** and **skins:** read access to grants, and a way to send a
  player's chosen look to the arena.
- **shipvisual:** a ship-visual action, through the same path the native
  module uses.
- **the shop's request rules** (prices, limits, what each item allows): the
  items calls, plus a hook to answer `BUY`, `SELL` and `USE` from a script.
  The ledger keeps the checks that protect balances.
- **abilities**, last: per-tick position and energy reads, warps and prizes.
  Most of these exist; they need the shop hook above.

## Consequences

- A zone's economy and game features ship in packs and change without a
  server release. The server keeps a small, audited core.
- A buggy or hostile script can move at most what the caps and rates allow,
  and every move it makes is a ledger row with its name on it.
- `lua-server-api` gains wallet and items calls, and a per-player store for
  data such as a streak or a cosmetic choice (version 0.5). Grants read
  access and say-as-player follow.
- `items` will be stripped down to the ledger in its own planned step, once
  the shop rules can run as a script. Until then it keeps its shop.
- The Rust streaks module (pull request #137) is replaced by a Lua example
  built on the 0.5 API. `rewards`, `hill` and the others move one at a time,
  each once the API has what it needs, and each keeps its behaviour and tests.
- Scripts cost more per call than native code. The budgets and the per-call
  caps keep that bounded, and the ledger calls are cheap compared with the
  game logic around them.
