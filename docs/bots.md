# Bots

The `bots` module lets staff add headless bots to an arena from the Bots pack's window: to fill a team that is short of players, to practise against, or to keep a quiet arena moving. It speaks the `bots` DATA messages of the subspace-extensions spec, version 0.4.0. Every bot is its own `oss-bot` process, a headless client from oss-client, logged in to this zone.

It is not loaded by default. Add `bots` to `conf/modules.conf`, after `extension`. It may sit before or after the auth module: the zone asks `bots` about a bot's name before any auth module, whichever is loaded.

## The pack

The window is the Bots pack, `foundation.bots`. Its source lives in oss-client, in `packs/bots`. The module speaks bots 0.4.0. The pack speaks 0.2.0 or later from version 2.0.0, and the versions read each other (an older pack's requests have no skill or senses), so offer a 2.x version of it:

```ini
[Packs]
Optional = foundation.bots 2.0.0
```

The module warns at load when `[Packs]` offers the pack at another major version. Players without the pack see bots as ordinary players; nothing else changes for them.

## Who may manage bots

Every player in the arena holding the pack sees the arena's bots. Adding, changing and removing them, and setting match sizes, needs the `managebots` capability. Give it to a staff group in `conf/groupdef.conf`:

```ini
[mod]
managebots = 1
```

On a zone with owned arenas ([arenaown](arenaown.md)), the example zone also gives `managebots` to the `arenaowner` group, which an owner has only in their own arena: they manage bots there and nowhere else. The `arenacomod` group, which the arena's co-moderators have there, gets it too. Every bot they add counts against their `PerPlayer` limit.

A player manages bots only in the arena they are in.

## What a bot does

Each bot has a ship, a team, a priority from 1 to 9 and a behaviour:

| Behaviour | What it does | `oss-bot` flags |
|---|---|---|
| idle | sits still | `--manoeuvre stationary` |
| roam | flies about | `--fly` |
| chase | goes after the nearest enemy | `--chase` |
| patrol | flies a route of up to 16 waypoints (tiles in the pack; each tile's centre in pixels, 16 × tile + 8, for oss-bot) | `--patrol x,y;x,y` |
| guard | stays in a map region | `--guard <region>` |

A guard bot's region must be one of the arena map's regions. A bot can't join the spectators' frequency.

## Making room for pilots

A team can have a **match size**: the number of players it fields. Pilots (players who aren't bots, in a ship, on that team) come first. The team's bots fill the seats that are left, highest priority first, and the earliest added among equals. A team without a match size takes every bot. Up to 8 teams in an arena can have one. Match sizes belong to the arena and stay when its bots are removed.

The bots are placed again whenever a pilot takes a ship, changes team or leaves, and after every change to the bots or the match sizes. A bot that loses its seat steps aside: it spectates at once, and 20 to 60 seconds later it leaves the arena and waits. When a seat opens again, a waiting bot comes back 3 to 15 seconds later if the seat is still open then. A bot that is still spectating goes straight back into its ship.

## Filling teams

By default a match size only caps a team: the zone never adds bots on its own. Turn on `Bots:FillTeams` and it does: a team with a match size that is short of players gets **fill bots**, bots of the zone's own, up to its size. A team wants its size less its pilots and the bots players added to it that play; an arena with no pilot wants none. Teams are filled in increasing team order, within the room the arena's and the zone's limits leave.

| Setting | Where | Default | What |
|---|---|---|---|
| `Bots:FillTeams` | arena or global | off | on, off, yes, no, true, false, 1 or 0 |
| `Bots:FillShip` | arena or global | 1 | the ship fill bots fly, 1 to 8 |
| `Bots:FillBehaviour` | arena or global | roam | roam or chase |

A fill bot takes the first free name of the zone's list of sixteen (none is added when they are all taken), plays at the arena's skill and senses, ranks below every bot a player added, and never changes team. A new one joins 3 to 15 seconds later, and only if the arena still wants it then; the window lists it as joining meanwhile. A fill bot no longer wanted goes, the latest added first: one that plays steps aside and is removed 20 to 60 seconds later (fill bots never wait), one still joining is removed at once, and one stepping aside that is wanted again goes straight back in.

Fill bots count against `Max` and `MaxTotal`, never against a player's `PerPlayer`, and they give way: adding a bot is refused as full only when the bots players added fill the limit by themselves. Otherwise a fill bot makes room at once (one stepping aside if there is one, else the latest added). The window's limit leaves fill bots out. Players can't change or remove a fill bot, and removing every bot leaves them; the window marks them and lists them last. The creator site sees and changes only the bots players added.

A waiting bot is still listed, and still counts against the limits below.

## Limits

| Setting | Where | Default | Meaning |
|---|---|---|---|
| `Bots:MaxTotal` | global | 32 | bots in the zone; 0 turns bots off |
| `Bots:Max` | arena or global | 8 (at most 16) | bots in one arena |
| `Bots:PerPlayer` | global | the arena's `Max` or half of `MaxTotal` rounded up, whichever is smaller | bots one player has added; 0 for no limit |
| `Bots:Burst`, `Bots:Window`, `Bots:Pause` | arena or global | 5, 10, 10 | at most `Burst` requests in `Window` seconds; the next one pauses the player for `Pause` seconds |
| `Bots:IdleLeave` | arena or global | 60 (at most 600) | seconds an arena keeps its bots with no pilot in it |

An arena with no pilot for `IdleLeave` seconds loses every bot, waiting ones too. The time counts from when the last pilot left, or from the first bot added. Spectators don't keep bots, so a manager who adds bots and watches from the spectators loses them; the arena is told so ("The bots left: nobody has flown here for 60 seconds, and spectators don't keep bots.").

A recycled arena (`?recyclearena`, or an owner's restart from a site) keeps its bots: their programs run on, and they enter the arena again with everyone else, playing or stepping aside as before. Once the arena runs again with its settings re-read (after `?reloadconf`, the reload timer or an owner's change), each bot follows them: a bot whose program was started with another skill, senses or radar range than the arena now gives it starts again with the new values, as a changed skill does, so `LIST` and the program agree. A lowered `Max` never removes bots players added: they stay, and adding another is refused as full until the arena is under the new limit. Fill bots over it go at once.

## Skill and senses

Each bot plays at a **skill**, `easy`, `normal`, `hard` or `expert`, and has **senses**, `human` (it learns what happens a little late, reacts after a moment and sees about a screen around it, as a player does) or `machine` (the bot at its fastest). Either way it never knows what a client in its place wouldn't be sent or shown. A bot has its own skill and senses, or follows its arena's.

| Setting | Where | Default | Meaning |
|---|---|---|---|
| `Bots:Skill` | arena or global | `normal` | the skill of a bot without its own |
| `Bots:MaxSkill` | arena or global | `expert` | the highest skill a bot gets in the arena; a bot asked for more gets this, which is not an error |
| `Bots:Senses` | arena or global | `human` | the senses of a bot without its own |
| `Bots:AllowMachine` | arena or global | `on` | `off`: every bot in the arena has human senses, and the default is `human` whatever `Senses` says |

A value the module can't read is the default, with a warning when it loads. The settings are read each time a bot starts, so a changed arena default applies to its bots when they next start. A bot gets its own skill and senses from the pack (`ADD_REQ` and `SET_REQ` carry them from bots 0.3.0 and 0.4.0) or from the [creator site](#from-the-creator-site); a bot without them follows the arena's. The pack's `LIST` shows each bot's own skill (`default` when it follows the arena's), the senses it has now, and the arena's default senses and whether it allows machine ones. A changed skill or senses takes effect by starting the bot's program again: a playing bot steps out and comes back 3 to 15 seconds later.

### What a bot knows

A bot is a client. It logs in over the network like a player and knows only what the zone sends a player in its seat:

- the positions the zone sends it, the weapons it sees fired, kills, ship and team changes, the arena's settings and its map;
- its own ship, which it flies in the same simulation and by the same arena settings as any client.

It knows nothing the zone keeps to itself, and nothing about a player the zone doesn't send it. It never sees a cloaked enemy, nor a stealthed one off its screen. Its world holds the other ships and their shots, so it is hit, loses energy and dies as a player does. It reports its own death, as a client does, and comes back after the arena's `EnterDelay`. The zone checks its positions as it checks anyone's. Nothing in the module tells a bot anything a client isn't sent.

### Delay and reaction time

A bot the zone starts runs on the zone's own host, so its round trip is close to nothing, against a player's tens of milliseconds or more. With `human` senses that advantage is taken away. The bot learns what the network tells it late, by a **perceived delay**, and sees a report as older by that much, so it has to predict where a ship has gone, as a lagged player does. Its own ship is never delayed. It acts on something new (a ship coming into view or changing course) only after a **reaction time**, which varies a little each time. Its **view** is about a screen around it.

| | `human` | `machine` |
|---|---|---|
| perceived delay | 100 ms | none |
| reaction time | 300 ms, give or take up to 80 ms | none |
| view | 900 pixels | everything the zone sends |

These are the current `oss-bot`'s figures; `oss-bot --help` lists the ones a program has. `machine` senses are for practice against the bot at its fastest, and for testing. They still show it nothing a client wouldn't show. An arena that wants every bot to play like a person sets `AllowMachine = off`.

### Skill levels

The four skills, from `easy` to `expert`, set how well a bot plays with what it knows. They change how good it is, not what it may know: a better bot reacts sooner, aims closer and leads its target more, keeps more energy back, dodges further ahead, and uses more of its weapons and the walls. They never let it see more than a client would. The starting values for each level are in the [skilled bots design](design/bots-skill.md#5-difficulty). `oss-bot` tunes the levels by playing them against each other; the aim is that each beats the one below it about three times in four.

`Skill` is the arena's default and `MaxSkill` its cap: an owner who wants gentle bots in their arena sets `MaxSkill = normal`, and a bot added as `expert` there plays at `normal`. The module passes the level to the program as `--skill`. A program whose `--help` doesn't list `--skill` plays every bot the same way, whatever its level.

### Send rate

The module starts every bot with `--no-packs`: the bot offers the movement extensions, as the game client does, but downloads and runs none of the zone's packs. The zone grants it `position_rate` like any client, so the players near it get its position as often as a player's (`Extensions:PositionDelay`, 20 times a second by default) and see it move smoothly. Players further away get it at the arena's `SendPositionDelay`, as they get everyone's. It offers no packs, so pack DATA never comes from a bot the module started. An arena that requires a pack refuses such a bot once it hasn't asked for the pack within `Extensions:PackAskSeconds` (3 seconds by default) and moves it to an arena that requires nothing, as it does a classic client; the bot also gives up after 5 seconds on its own. Keep `Required` empty in arenas with bots.

The module reads the program's `--help` once: an older `oss-bot` without `--no-packs` is started with `--no-extensions` instead, and sends its position at the arena's `SendPositionDelay`.

## From the creator site

With the [zone link](zone-link.md#bots) connected and scope `arenas` allowed, the site can list and manage an arena's bots too (`list_bots`, `set_bots`): staff whose global group has `zonelink_arenas` in any arena, and an arena's owner and co-moderators in that arena when `[Arenas] OwnerWrites` has `bots`. The site's requests go by the same limits and rules as the pack's, all of one request or none of it, and count towards the arena's `[Arenas] WritesPerMinute` instead of a burst. Bots added from the site count against the player the site acts for. A suspended or archived arena doesn't run, so `set_bots` for it is `not_running`, even while its players are still being sent out. `set_bots` answers each bot in the state it is really in: a bot whose program couldn't start is `waiting`, and comes back as a waiting bot does. Since zone-link 0.11.0 and 0.12.0 the site gives a bot its own skill and senses with `add` and `set`, and `list_bots` shows each arena's `skills` and `senses`.

## Starting the program

| Setting | Default | Meaning |
|---|---|---|
| `Bots:Program` | `oss-bot` beside the server's executable | the bot program |
| `Bots:Server` | 127.0.0.1 and the zone's first port | where bots connect |
| `Bots:PassSeconds` | 30 | how long a bot has to log in |
| `Bots:Packs` | `foundation.bots` | the packs whose messages the module answers |

Each time a bot is to play, the module starts the program with a new one-time pass, with `--skill` and `--senses` for what the bot plays at, and with `--no-packs` (see [Send rate](#send-rate)). The first time, the module runs the program's `--help` and passes each of those three flags only when the help lists it (an older program gets `--no-extensions` in place of `--no-packs`), so an older `oss-bot`, which refuses a flag it doesn't know, still starts; restart the zone after updating the program. The pass goes in the `OSS_BOT_PASSWORD` environment variable, never on the command line. The module takes it once, within `PassSeconds`, and never as an authenticated login, so a bot never gets a staff group. While a bot exists, nobody else can log in under its name. A bot also goes when its program ends, when it never logs in, and when it leaves the arena on its own (its connection dropped). Each of those is told to the arena as an arena message, which every client shows (for example "Bot Kestrel stopped (exit status: 101) and was removed."), and logged at warn. The module keeps the last 8 lines the program writes to its standard error, where `oss-bot` logs, and a program that ends on its own is logged with its exit status and those lines, so a crash leaves its reason in the zone's log. A program whose bot left the arena gets 3 seconds to end before the module stops it, and one that never logged in is stopped at once; how either ended is logged the same way. Unloading the module (`?rmmod bots`, the zone stopping) stops every program, those still in their 3 seconds too. Each line is cut to 240 characters, however long the program writes it, and the log escapes the lines (they may quote players' chat). Bots are not counted in the zone's population.
