# Looks and achievements: design

Status: proposal (oss-server#252). Scope: an umbrella for the personal looks players earn or buy (name effects
first), the achievements that earn them, and the stats layer those achievements are read from.
This is a design document; it changes no code. It is written from our own code and the
subspace-extensions specs only.

Mockups: [marks and name effects](../images/looks-marks.png),
[afterburner colour and trail](../images/looks-ships.png), and the deferred
[plate](../images/looks-plates.png). Ship art in them is a placeholder.

## Goal

A player who plays well should be seen to. The zone notices what they did, gives them a
**look**, and every other player sees it:

- a 2:1 kill/death ratio over 1000 public kills gives a **flame name effect**, kept only while
  the ratio holds;
- a kill from extreme range puts a small **sniper mark** before their name;
- a Duel rating of 1500 gives an **afterburner colour**;
- five wins of a match type in a row gives a **ship trail**.

The zone gives these on its own when a player earns them; staff can give and take them, and a
shop can sell some. Looks change only drawing, never play: a look never hides a ship, a name or
which team someone is on.

Three layers, each usable without the ones above it:

```
  looks           what is drawn: name effects, marks, titles, trails, exhaust colours
    ▲ grants (kind per slot)       ▲ shop scripts, staff, site
  achievements    rules over stats and game events → grant or revoke a look
    ▲ reads
  stats           what the server records per player, per arena kind
```

## Where things stand

| Piece | Where | What it does today |
|---|---|---|
| `grants` | oss-server `modules/grants.rs` | Stores what players own, by kind and id, per player name, in `persist`'s SQLite. Staff `?grant`, `?revoke`, `?grants`; modules call `grant` and `revoke`. |
| `nameeffects` | `modules/nameeffects.rs`, spec `name-effects` 0.1.0 | One effect per player (u8 id), drawn by the `foundation.name-fx` pack round the name label. Free, staff and squad effects, and earned ones as grants of kind `name-effect`. `?nameeffect` to choose. |
| `skins` | `modules/skins.rs`, spec `ship-visual` 0.3.0 | Ship skins as grants of kind `skin`, sent through `shipvisual`. |
| `stats` | `modules/stats.rs` | ASSS stat codes (kills, deaths, flag and ball counts), per arena, in forever, reset and game intervals through `persist`. |
| Ratings | `modules/matchmaking/matcher.rs` | OpenSkill ratings per match type, stored when a rated match ends; Duel stats shown by command. |
| Ledger | ADR [0001](../adr/0001-native-ledger.md), `items` | Money, experience and items are native; features that pay or give are server pack scripts calling a checked, recorded API. |
| Lua server API | spec `lua-server-api` | `player.kill` (killer, killed, bounty, flags), game events, `pstore`, the ledger calls. No grants call, and no kill detail (distance, weapon). |
| Pack drawing | spec `lua-client-api` API 2 | `visible_players()` with each name `label` box, shapes that `follow` a ship, the under layer (drawn below ships and names), particles. Packs never see another player's velocity, energy or thrust. |

So looks already exist in two kinds (name effects, skins) on one storage (grants). What is
missing is: more kinds, looks that differ for friend and enemy, an automatic way to earn them,
and the stats to earn them from.

## 1. Kinds of looks

A **look** is one drawable thing a player can own. Looks come in **slots**; a player wears at
most one look per slot, chosen from the ones they own (or the zone's default when they choose
none). Each slot is a grants kind.

| Slot (grants kind) | What it is | Drawn by | New drawing needed |
|---|---|---|---|
| `name-effect` | Animated effect round the name: sparkles, flames, frost, orbit | the name-fx pack (today) | none |
| `name-mark` | A small glyph before or after the name: sniper scope, multi-kill pips, Thor bolt, star | a looks pack, beside `label` | pack art only |
| `title` | A short word under the name or on the player card: "Marksman", "Duelist" | a looks pack, and the player card | pack art only |
| `trail` | A thin ribbon behind the ship that fades within a second | the client, from a style the zone gives | **client drawing** (see below) |
| `exhaust` | The afterburner and thrust exhaust colour | the client, from a colour the zone gives | **client drawing** |
| `skin` | A ship sheet (today) | the client (`ship_visual`) | none |
| `kill-burst` | A short burst where a player's victim explodes | a looks pack, on a kill the client announces | pack art only |

### Friend and enemy

The name colour tells friend from foe (spec `name-effects`, Compatibility), so a look must never
hide which side a player is on. A look may come in **two tones**, drawn by the viewer's side:

- the **friend tone** for players on the viewer's frequency (yellow names), and
- the **enemy tone** for the others (blue names).

A sniper mark, for example, can be gold for the viewer's own team and steel blue for the others.
The pack decides which to draw from the player's `freq` and the viewer's own, both of
which it already sees. The server sends one look id; it never sends different looks to different
viewers. A look that has only one tone keeps that tone's lightness and saturation low enough not
to read as the other side's colour, which the pack review checks (see [Budgets](#budgets)).

Marks and name effects sit **beside or round** the label, which the client draws in its usual
colour over them.

### Why trails and exhaust are client drawing

A pack sees only what the client shows, and never another player's velocity or thrust. Exhaust
*is* shown, so `visible_players()` could add `thrusting` and `afterburner` flags without breaking
that rule, but drawing a trail from a pack costs a followed shape per ship per frame and particle
bursts capped at 8 a second, which is not enough for a ribbon behind every ship in a busy arena.
The client already draws exhaust, so the cheaper and fairer route is:

- spec `ship-visual` gains an **exhaust tint** (an RGB colour, 0 meaning stock) and a **trail
  style** (an id from a short list the client knows: none, thin, dotted, ribbon; plus an RGB
  colour) in the visual state the server already sends;
- the client draws them, under its own cost limits, and only for ships it draws;
- "Show cosmetics" off turns them off, as for skins.

Trail and exhaust colours are checked like a one-tone look: never the friend or enemy name hue at
full strength.

### What the wire carries

`name-effects` 0.1.0 sends one effect per player. The looks a pack draws (`name-effect`,
`name-mark`, `title`) go in a new spec page, **`looks`** 0.1.0, shaped the same way:
`HELLO`, `ALL`, `SET`, but each entry is `(pid, slot, look)` so one message carries every slot.
A pack that speaks only `name-effects` keeps working: the server goes on sending `name-effects` to
the name-fx pack, and the looks module sends `looks` to the looks pack. Later the name-fx pack can
move to `looks` and `name-effects` is kept for older packs.

A look id is a u16 per slot, named in the zone's config, like effect ids today.

## 2. The stats layer

Achievements need far more than kills and deaths. The stats layer records, for each player name:

### What is recorded

| Stat | How the server knows it |
|---|---|
| kills, deaths, team kills | the death packet, as today |
| kills by ship, deaths by ship | the killer's and victim's ships at the kill |
| kill distance (longest, and a count over each distance band) | both players' last positions at the kill |
| multi-kills (double to quintuple) | kills by one player within `MultiKillWindow` (default 3 s) of each other, without dying |
| kills by weapon class (gun, bomb, Thor, burst, mine, shrapnel) | the server relays every weapon; a kill is put down to the killer's last weapon whose flight time and path could have reached the victim. When it can't tell, the kill has no weapon class. It is never guessed. |
| kills per Thor | kills put down to one Thor shot |
| repels and players repelled | a repel the server relays; players are counted whose ships the server places within the repel's radius at that moment |
| flag and ball counts | as today (ASSS stat codes) |
| match wins, losses, streaks per match type | matchmaking, when a match ends |
| rating per match type | matchmaking, as today |
| time played, by ship | the server's clock while a player is in a ship |

A stat counted from relayed weapons and positions is the server's estimate, made only from what
it already relays to clients. Rules that use it say so, and use conservative thresholds.

### Arena kinds

Every count is kept **per arena kind**, not per arena:

| Kind | Which arenas |
|---|---|
| `public` | the zone's public arenas (`0`, `1`, … and those the zone names in `[Stats] Public`) |
| `match` | matches made by matchmaking, in any arena |
| `owned` | owner arenas ([arenaown](../arenaown.md)) |
| `private` | every other arena (`#name`, staff and event arenas) |

Achievements that mean something to everyone (two for one) read `public` (and maybe `match`)
only. An owner arena can never earn a zone-wide look, because its owner controls who plays there.

### Periods

Each stat is kept as:

- **forever** (since the name was first seen), and
- **weekly buckets** for the last 26 weeks.

A "sustained" rule (2:1 over the last 1000 public kills) reads the most recent buckets until it
has enough kills. A bucket is cheap: one row per name, stat, kind and week.

### Storage and cost

- One table in `persist`'s SQLite: `(name, stat, kind, week, value)`, with `week` 0 for forever.
  The `stats` module keeps today's ASSS stats as they are; this is a second, separate table
  (`player_records`) so old intervals and resets are untouched.
- Counts are kept in memory per online player and written in one transaction every
  `[Stats] FlushSeconds` (default 60), at logout, and at shutdown. A crash loses at most that
  window, which is acceptable for counts (unlike the ledger).
- Recording is O(1) per event. Weapon attribution keeps, per player, the last few weapons fired
  (at most 8), so a kill costs a short scan.
- Bots are never recorded, and kills of bots are not counted (they have `BotMark`).
- Old weekly buckets past 26 weeks are deleted at the weekly roll-over, in batches.
- Size: about 30 stats × 4 kinds × 27 periods for an active name, in practice far fewer rows
  because most are zero and not stored.

### Who can read stats

- The achievements module (native).
- Server pack scripts, through a read-only `records.get(pid, stat, kind, period)` call (new in
  `lua-server-api`), so a feature can show or use them. Scripts never write a record.
- The player card can show a few, per the player's privacy choice.
- `?records <name>` for staff, and `?records` for the player's own.

## 3. Achievements

An **achievement** is a rule that, when it holds, grants a look (and optionally money or a title
through the ledger). Achievements are content: every zone wants its own. In line with ADR 0001
(features are pack scripts, state that must not be wrong stays native), they come in two forms.

### Rules as data (most achievements)

Declared in a server pack's manifest or a zone's config, evaluated by a small native
`achievements` module that reads the stats layer. No code runs per kill for these.

```toml
[[achievement]]
id = "two-for-one"
name = "Two for one"
look = "name-effect:flames"       # slot:look
kind = ["public"]
when = { ratio = ["kills", "deaths"], at_least = 2.0, sample = { stat = "kills", min = 1000 } }
hold = "while"                    # kept only while the rule holds
lose_below = 1.8                  # hysteresis, so it doesn't flap at 2.0
review = true                     # staff confirm the first time

[[achievement]]
id = "duelist"
look = "exhaust:nebula"
when = { rating = "duel", at_least = 1500 }
hold = "kept"

[[achievement]]
id = "repel-1000"
look = "name-effect:frost"
kind = ["public", "match"]
when = { stat = "players_repelled", at_least = 1000 }
hold = "kept"

[[achievement]]
id = "thor-five"
look = "name-mark:thor"
when = { event = "thor_kills", at_least = 5 }
hold = "kept"
```

The rule language is small on purpose: a stat at least N, a ratio with a minimum sample, a rating
at least N, a streak at least N, an event count at least N. Each rule names the arena kinds it
reads. The module evaluates a player's rules when a stat it reads changes (after the flush, not
per kill) and at login.

### Rules as pack scripts (moments)

Some achievements are a moment, not a total: a quintuple kill, a sniper kill, a kill during the
last second of a match. These are server pack scripts (Lua), since they are game content and
each zone will want its own. They need:

- **richer events** in `lua-server-api`: `player.kill` gains `distance` (pixels), `weapon` (the
  class above, or `nil`), and `multi` (how many kills in the current window); a new
  `player.repel` event (player, repelled pids);
- a **checked grants call**, built like the ledger calls: `looks.grant(pid, slot, look, reason)`
  and `looks.revoke(pid, slot, look, reason)`, allowed only for the looks the module's manifest
  declares, with a per-module rate limit, a row in the grants table naming the module and reason,
  and an error code for every refusal. A script never grants a look another pack owns.

A moment can also be written as a data rule (`event = "multi_kill", at_least = 5`) when the
native recorder already counts it; scripts are for what it doesn't.

### Examples from the maintainer

| Achievement | Rule | Look | Hold |
|---|---|---|---|
| 2:1 over a large sample | ratio kills/deaths ≥ 2.0, kills ≥ 1000, `public` | flame name effect | while held, lose below 1.8 |
| Duel rating 1500 | rating `duel` ≥ 1500 | exhaust colour | while held (rating can fall) or kept: the zone chooses |
| Five wins in a row | streak `wins:<type>` ≥ 5 | trail | kept |
| Quadruple / quintuple kill | event `multi_kill` ≥ 4 / 5 | multi-kill mark (4 or 5 pips) | kept, or shown for a week then a title |
| Extreme-range kill | event kill with `distance` ≥ `SniperPixels` (default 1500) | sniper mark | kept |
| Five kills with one Thor | event `thor_kills` ≥ 5 | Thor mark | kept |
| 1000 players repelled | stat `players_repelled` ≥ 1000 | name effect | kept |

## 4. Granting

All looks go through `grants`, with the slot as the kind. Two things are added:

- **Hold.** A grant is `kept` (stays once given, like today) or `while` (the achievements module
  re-checks it and revokes it when the rule stops holding, with the rule's hysteresis). A `while`
  grant is re-checked at login, after each stats flush that touches its stats, and weekly. When
  it is revoked the player is told, and the look comes off (the module puts their next owned look
  in that slot on, or none).
- **Expiry.** A grant may have an end time (a look rented from the shop for a week, a mark shown
  for seven days after a multi-kill). Expired grants are dropped at login and by a daily sweep.

Every grant row already holds who gave it and why. For achievements, "who" is `achievement:<id>`;
for scripts, `module:<id>`; for the shop, `shop:<item>`.

### From the shop

The shop stays a server pack script calling the native ledger (ADR 0001). A look for sale is an
item the script sells for money: on purchase the script debits the wallet and calls
`looks.grant(pid, slot, look, "shop:<item>")` with an optional expiry. One look can be both earned
and sold, or the zone can mark it `earned_only` so Two for one's flames can't be bought. The looks
config says which.

## 5. Fairness

An achievement is only worth something if it can't be farmed.

- **Public arenas only** for zone-wide looks (arena kinds above). Owner and private arenas never
  count towards them.
- **A real game.** A kill counts only when the arena has at least `[Achievements] MinPlayers`
  (default 6) non-bot players in ships, on at least two frequencies.
- **No alts.** A kill does not count when killer and victim share a machine id or an IP address
  (the server sees both at login), or when the victim's name is younger than
  `[Achievements] MinNameAge` (default 7 days) or has fewer than 100 public kills and deaths.
- **No feeding.** Kills of the same victim count at most `SameVictimPerHour` (default 3) times an
  hour. A victim who dies more than 10 times in 10 minutes without a kill of their own counts as
  feeding, and their deaths stop counting for anyone for an hour.
- **Ratios need a sample.** The minimum sample is in every ratio rule: 4 kills and 2 deaths is
  never 2:1.
- **Anticheat.** A player whose anticheat trust is below `KickTrust` earns nothing until it
  recovers.
- **Staff review.** A rule with `review = true` grants into a **pending** state: staff see
  `?achievements pending`, with the evidence (the stats and the arenas they came from), and
  `?achievements approve|deny <name> <id>`. The look is not drawn while pending. Denied grants
  are recorded and not offered again for that rule for 30 days.
- **Revoking.** `?revoke` works for every look. A revoke of an achievement look records why, and
  staff can freeze a name's achievements (`?achievements freeze <name>`).
- **Bots** never earn looks, and kills of bots never count.

## 6. What other players see

- **Clients with the looks pack** see name effects, marks and titles; clients granted
  `ship_visual` see trails and exhaust colours. "Show cosmetics" off turns all of them off for
  that viewer.
- **Classic clients**, Continuum included, and clients without the pack see plain names and stock
  ships. Nothing in the core protocol changes. Optionally the zone announces an achievement in
  chat (`[Achievements] Announce = arena|zone|none`), which every client sees as an ordinary
  arena message.
- **The player card** shows titles and achievements, per the player's privacy choice.

### Budgets

- **Wire:** `looks` messages fit the default frame limit (at most 120 entries of 5 bytes). A
  player's looks are sent on arena entry and on change only, never per frame.
- **Drawing:** looks pack art passes the cosmetic pack review: a mark no larger than 12 × 12 at 1×, no flashing faster than 3 Hz, never a
  full-strength friend or enemy hue in a one-tone look. Trails are at most 64 world pixels of
  ribbon, drawn by the client within its own cost limit.
- **Server:** stats recording is O(1) per event; rules run after the flush, not per kill;
  `while` re-checks are batched.
- **Per arena**, an owner can cap what is drawn: `[Looks] Show = all|names|none` (below).

## 7. Zone owners and the site

- **Zone operators** choose which looks exist (the looks pack and its ids in `[Looks]`), which
  achievements are on (data rules from a feature bundle, or their own), and which can be bought.
  A look is a pack asset, so adding one is a pack update, installed like any feature.
- **Arena owners** choose, per owned arena, whether looks are shown there
  (`[Looks] Show = all|names|none`, an owner control as in zone-link 0.16.0). They cannot grant
  zone looks; an owner arena may have its own arena-only looks pack, granted only there.
- **A name tag creator in the Hub suite** (future): a player designs a mark or title on the site,
  the site renders it to a small signed asset, and it reaches the client as a **personal look**
  through the personal packs of subspace-extensions#165. The zone decides whether personal looks
  are shown at all (the `personal_packs` capability), and they never replace an earned look: a
  zone's earned looks are authoritative, personal looks fill only slots the player hasn't filled
  with one. Personal looks follow the same art rules.
- **Per-player looks from the account** (subspace-extensions#165) are the same route: what the
  account wears is a personal pack; what the zone gives is a grant. The client draws both through
  the same looks pack, so one pack draws all of them.

## 8. More achievement ideas (proposals)

These are proposals, not decisions:

- **Bounty hunter:** kill a player with bounty ≥ 500 ten times (public). Mark: a small coin.
- **Comeback:** win a match after being two rounds down. Title "Comeback".
- **Untouchable:** a public life of 15 kills without dying. Name effect for a week.
- **Turret breaker:** 100 kills of players in a Terrier or Shark (support ships). Mark.
- **Flag runner:** carry flags for 10 minutes in winning flag games. Trail.
- **Ball wizard:** 50 goals in public ball games. Exhaust colour.
- **Saviour:** kill an enemy within 2 seconds of them hitting a teammate who is below a
  quarter of their energy, 50 times. Mark. (Needs damage reports, which a classic client sends only while the server asks: `watchdamage`. Costly to ask of everyone; may not be worth it.)
- **Veteran:** 100 hours played. Title, kept.
- **Seasonal look:** top 10 by rating in a season, a name effect for the next season only (`while`, with
  expiry at season end).
- **Squad looks:** a squad whose members together win 50 matches gets a squad mark (needs squad
  grants; later).

## 9. Issue split

Phase 1 demonstrates the whole system end to end with **a handful of looks**, and no new
drawing: the name-fx pack's effects become earnable from the stats layer. Three to five
achievements are enough to show earning, holding, losing and review, for example:

- **Repel 1000 players** (a stat total, kept): a frost name effect;
- **Quadruple kill** (an event count, kept): a sparkle name effect;
- **Two for one**, 2:1 over 1000 public kills (a ratio with a sample, held while it holds, staff
  review): a flame name effect;
- **Duel rating 1500**, once ratings are recorded (#8): an orbit name effect.

The rest of the maintainer's examples (the marks, the exhaust colour and the trail) follow in
later phases. The plate is [deferred](#deferred-the-engraved-plate) and is in no phase.

| # | Repo | Issue | Depends on |
|---|---|---|---|
| 1 | oss-server | `records`: the stats layer (per name, stat, arena kind, weekly buckets), first stats: kills, deaths, team kills, multi-kills, kill distance, repels; flush, bots excluded; `?records` | — |
| 2 | oss-server | `grants`: `hold` (`kept`/`while`), expiry, pending state for review | — |
| 3 | oss-server | `achievements`: data rules (stat, ratio with sample, event count), arena kinds, fairness filters, staff review commands; grants `name-effect` | 1, 2 |
| 4 | a feature bundle | Phase 1 set: three to five achievements with the name-fx pack's effects (above) | 3 |
| 5 | subspace-extensions | `looks` 0.1.0 spec page: slots, `(pid, slot, look)` entries, friend and enemy tones, art rules | — |
| 6 | oss-server | `looks` module: slots as grants kinds, `?look` to choose, sends `looks` | 2, 5 |
| 7 | oss-client | Looks pack: marks and titles, in two tones | 5 |
| 8 | oss-server | Records: weapon class, kills per Thor, ratings and match streaks | 1 |
| 9 | subspace-extensions | `lua-server-api`: kill detail (`distance`, `weapon`, `multi`), `player.repel`, `records.get`, checked `looks.grant`/`looks.revoke` | 5 |
| 10 | oss-server | Lua host: the calls of #9 | 8, 9 |
| 11 | subspace-extensions | `ship-visual`: exhaust tint and trail style | — |
| 12 | oss-client | Client draws exhaust tint and trails | 11 |
| 13 | oss-server | `shipvisual`/`looks`: send exhaust and trail from grants | 6, 11 |
| 14 | oss-server | Owner control `[Looks] Show` per arena (zone-link) | 6 |
| 15 | subspace-extensions | Personal looks through personal packs (with #165) | 5, #165 |

Issues 1, 2, 5 and 11 can start at once. Phase 1 is 1 to 4. Marks (the maintainer's sniper,
multi-kill and Thor marks) are 5 to 8. Trails and exhaust are 11 to 13.

## Deferred: the engraved plate

The maintainer has deferred the plate: it is not planned, and no phase or issue above includes it,
nor the client API it would need (`oss.replace_label`). This section keeps the design so it can be
picked up later. Until then, 2:1 earns a name effect.

![Deferred: the name engraved in a slim gold plate as the player's own team would see it and in steel blue as the enemy would, at game size and enlarged](../images/looks-plates.png)

A plate would be **slim**: it is barely larger than the name's own letters, one pixel above and below
the letters' height and two pixels each side, with corners rounded by a pixel or two. It is not a
frame round the name. The name looks **engraved**, pressed into the plate: its letters are in a
darker ink of the plate's own metal, with a light edge of a fraction of a pixel below each stroke,
where light would catch the cut. See the [mockup](../images/looks-plates.png) at game size and
enlarged pixel for pixel.

Because the letters are cut into the plate, a plate would **replace** the client's label for that
player instead of sitting behind it, and its tone does the job the label's colour did: gold for the
viewer's own team, steel blue for the other teams. It would be the one look allowed to replace the
name's colour, and only under these rules, which the looks spec and the pack review would enforce:

- the plate draws exactly the name the client would draw, at the client's font size, in the
  client's label box (`label` in `visible_players()`), never moved, shortened or restyled beyond
  the engraving;
- the friend tone is a warm yellow metal and the enemy tone a cool blue one, so friend and foe
  read as they do today;
- the client would draw its own label again whenever the pack doesn't draw the plate (pack off,
  "Show cosmetics" off, the player not on screen, the pack's draw failing), so a name is never
  missing;
- it would need a small client API addition: a pack may ask the client not to draw the label of a
  player it draws a plate for (`oss.replace_label(pid)`, valid for one draw), only on the
  under layer's slot for that `label` box. The client would keep drawing the label if the pack drew
  nothing there.

It would be a `name-plate` slot (grants kind) in the `looks` spec, drawn by the looks pack, with
an art rule of at most 1 px above and below the letters' height and 2 px each side. A seasonal
plate (top 10 by rating, for the next season) is one idea that could use it.

## Open questions

- **Weapon attribution accuracy.** How often the server can't tell which weapon made a kill. The
  first version of #8 should measure it in a busy public arena before any rule depends on it.
- **Ratings and `while`.** Does a Duel look stay when the rating drops back below 1500? Proposal:
  the zone chooses per rule; the example zone uses `kept` for ratings reached once.
- **Name-based grants.** Grants are per name; a zone that doesn't authenticate names can't keep an
  earned look for the player who earned it (see `grants`). Achievements should be off by default
  unless the zone authenticates names.
- **Announcing.** Is a zone-wide chat line for an achievement welcome or noise? Proposal: arena
  only, and only for rare ones.
