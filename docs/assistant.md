# Arena settings assistant

An optional assistant for owned arenas ([Owned arenas](arenaown.md)). An arena's owner
asks in plain words, by private message to the **Assistant** bot or with
`?ai <words>`: for example `make the starting speed faster`. A language model
proposes exact changes to the arena's owner settings. The bot shows each change
before and after, and applies nothing until the owner replies `yes`; `undo` puts
the last change back exactly.

An arena with no owner record — `(public)`, for one — has no owner to ask, so
there only staff may change it, and the change goes to that arena's own settings
file, as `?seta` writes it. See [The bot](#the-bot).

The module is `assistant`. It needs `arenaown` and `fake`, loaded before it in
`modules.conf`.

## It is off unless the operator turns it on

With no key, the assistant is off and nothing is ever sent anywhere. To turn it on,
the operator puts a provider key in a file that only the server's user can read,
and names that file in `global.conf`:

```text
[Assistant]
KeyFile = conf/assistant.key       ; one line: the key alone
Model = gpt-4.1-mini               ; default
Provider = https://api.openai.com/v1/responses   ; default; https only
```

The key is read once at start. It is never logged, printed, or put in an error
message. A key file that other users can read gets a warning in the log. Keep the
key file out of any repository.

## The bot

While the assistant is on, each arena with a player in it has a bot named
**Assistant**. It spectates on the arena's spectator frequency and never plays: if
anything puts it in a ship, it goes back to spectating. It leaves when the last
player does. Nobody can log in with its name. Fake players such as the bot are left
out of player counts: the web status pages, the zone link's player count and arena
list, the zone list's population and `?arena`.

Players reach it with a private message (`/` in its arena, or `:Assistant:` from
anywhere) or `?ai <words>` (give `cmd_ai` to the groups that may use it; `?ai`
alone shows help). It answers these words:

| Word | Who | What it does |
|---|---|---|
| `help` | anyone | What the bot does. It asks owners not to type players' names. |
| `log` | anyone | The arena's recent changes and undos, newest first. |
| `more` | anyone | The rest of a long reply. |
| anything else | askers | A request: the bot shows the changes it proposes. |
| `yes` | askers | Applies the proposal waiting for this player. |
| `no` | askers | Drops it. |
| `undo` | askers | Puts the arena's last applied change back. A message beginning with the word `undo` also works. |

The askers are the arena's active owner, staff (who have `zonelink_arenas`), and,
when the operator turns it on, the arena's active co-moderators:

```text
[Assistant]
CoModsMayAsk = 1      ; default 0: co-moderators may not ask
```

An asker must be logged in with a password. The rights are checked when a request
arrives and again right before each write, on `yes` and on `undo`: an owner whose
arena was suspended or given to someone else since, or a co-moderator removed since,
changes nothing. Anyone else who asks gets a short note at most every ten minutes.

In an arena with no owner record there is no owner to ask, and no co-moderators
either: only staff may, and what the bot says names the arena, as its change does
not go to an owner's settings.

Changes are written as the owner's own, through the same path as `?ownerset` and
the site, so the zone checks them again and they show in the arena's log with who
asked. An undo shows there too. In an arena with no owner record the change goes
to the arena's own settings file, as `?seta` writes it, checked against the same
`[Arenas] OwnerSettings`, and the arena picks it up at once. The public arenas
read the default arena's `arenas/(default)/arena.conf` until they have a file of
their own, so the first change gives them `arenas/(public)/arena.conf`, which
includes what they read before (as a staff write over the zone link does). Other
arenas that read the default file are not changed.

## What it may change

Only the zone's owner settings: the settings in `[Arenas] OwnerSettings`, and only
while `OwnerWrites` includes `settings`. For each allowed ship key, the assistant looks up
the shared `All` entry in cfghelp. List each ship explicitly in `OwnerSettings`.
For example, `Warbird:BombBounceCount int 0 3` allows up to three bounces.
`PrizeWeight:BouncingBullets` changes prize odds across ships. There is no
per-ship bullet bounce switch in cfghelp. The assistant is instructed to decline
unsupported changes and name a known unavailable key when applicable.

Every proposed change is checked against the setting's type before the owner
sees it. The write goes through the
same checks as the owner's own `?ownerset` and site writes, so the assistant can
never change more than the owner could by hand.

The provider decides nothing on its own: its answer is only a proposal, which is
checked, shown, and applied on the owner's `yes`.

## What is sent to the provider

- Fixed instructions, and the list of owner settings with their allowed types and
  limits, any label, help and group from `[OwnerSettingText]`, and the arena
  description, type and range from cfghelp when available.
- The arena's current values of those settings.
- The owner's words, and up to six earlier turns of the same conversation from the
  last ten minutes.

Before anything is sent, the names of players in the zone, squads, arena owners and
co-moderators, staff, the bot, the asker and the arena are replaced with `[pilot]`,
in the words and in every earlier turn. Nothing else about the zone, its players or
the asker is sent.

How names are found:

- first, the words, each earlier turn and each name are folded with NFKC, so
  compatibility forms become their plain letters: fullwidth (`Ｎｏｖａ`),
  mathematical (`𝐍𝐨𝐯𝐚`), circled (`Ⓝⓞⓥⓐ`), superscript and modifier letters
  (`ⁿova`), ligatures, and accents typed as combining marks (`cafe` and U+0301 become
  `café`). Every run of spaces, tabs and line breaks counts as one space, so a name of
  two words matches however it is spaced;
- then text that could still hide a name is refused outright, and nothing is sent:
  - invisible format characters (zero-width spaces and joiners, the soft hyphen,
    direction marks) and every other default-ignorable code point;
  - unassigned and private-use code points, and control characters other than tab
    and line breaks;
  - combining or enclosing marks left after folding;
  - blank fillers (the Hangul fillers, the blank braille pattern, the object
    replacement character, the null notehead);
  - any space other than a plain space, tab or line break;
  - letter blocks that folding leaves alone: small capitals (`ɴᴏᴠᴀ`), IPA and phonetic
    letters, and squared or negative-circled letters and regional indicators
    (`🅝🅞🅥🅐`, which also refuses flag emoji). These are rare in chat;
- names are then matched as whole words, letter by letter with case and accents
  ignored (`İ` as `i`, `Nóva` as `Nova`). They also match with `'s`, `s` or `es`
  after them and inside punctuation (`Nova's`, `Novas`, `(Nova)`); `_` ends a word
  (`Nova_`);
- a second check looks for each name again with every letter fully expanded (`ß` as
  `SS`). If a name might still be there, for example `STRAUSS` for a player called
  `Strauß`, the request is refused and nothing is sent.

What it does not catch:

- look-alike letters from another script (Cyrillic `о` in `Nоva`);
- letters with a stroke or hook that are not accents (`Nøva`);
- a name run into other letters or digits (`Nova2`, `Novaish`). A name inside a
  longer word (`nova` in `novak`) is left alone on purpose;
- a name misspelled or abbreviated, or written with spaces or visible symbols between
  its letters (`N o v a`, `N.o.v.a`).

The table of those code points (`hiding.rs`) is made from the Unicode 17
character data by `tools/gen-assistant-hiding.py`, whose `--check` says whether the
file still matches it.

So the assistant should not be told anything that must stay private, and owners are
asked in `help` not to type players' names. Requests ask the provider not to store
them (`store: false`).

## Limits

| Setting in `[Assistant]` | Default | What it limits |
|---|---|---|
| `DailyCapUsd` | `2` | The zone's spending per UTC day. |
| `MonthlyCapUsd` | `20` | The zone's spending per UTC month. |
| `PerOwnerPerHour` | `20` | One asker's requests in the last hour. |
| `PerOwnerPerDay` | `60` | One asker's requests since 00:00 UTC. |
| `InFlightPerOwner` | `1` | One asker's requests at once. |
| `InFlightZone` | `2` | The zone's requests at once. |
| `MaxOutputTokens` | `500` | The longest answer, 64 to 2000. |
| `InputUsdPerMTok`, `OutputUsdPerMTok` | the model's | Prices per million tokens, for a model the server doesn't know. |

A cap of `0` turns the assistant off, as does a model whose price is neither known
nor set (`gpt-4.1-mini`, `gpt-4.1-nano` and `gpt-4o-mini` are known). Replies to
players never mention amounts of money.

Spending is counted in `assistant-ledger.jsonl` in the zone's folder, one JSON line
per event. A line is written and synced **before** each call, at the most that call
could cost; a second line records the actual cost when the provider reports it. So
a restart doesn't reset the caps, and a call that never reported its cost, or a
retry after a timeout, counts at its most.

The conversation has limits of its own, kept in memory:

- six private messages a minute from one player, then one "slow down" and silence
  until the minute is over;
- 240 characters a request;
- 30 requests an hour per arena;
- a proposal waits two minutes for `yes`.

## Undo

Each arena keeps its last ten change sets in `arenas/<name>/assistant.json`. Each
change keeps the owner value it replaced. When the owner had no value of their own,
undo removes the value, so the arena takes its template's again. Undo never
overwrites a newer change: a setting changed since is left alone and named.

In an arena with no owner record the change replaced what the arena's settings file
had, and such a file only gains a value: undo writes back what the file read before,
and names a setting the file had no value of, leaving it as it is.
