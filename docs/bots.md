# Bots

The `bots` module lets staff add headless bots to an arena from the Bots pack's window: to fill a team that is short of players, to practise against, or to keep a quiet arena moving. It speaks the `bots` DATA messages of the subspace-extensions spec, version 0.4.0. Every bot is its own `oss-bot` process, a headless client from oss-client, logged in to this zone.

It is not loaded by default. Add `bots` to `conf/modules.conf`, after the auth module (the module wraps it), and after `extension`.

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

A waiting bot is still listed, and still counts against the limits below.

## Limits

| Setting | Where | Default | Meaning |
|---|---|---|---|
| `Bots:MaxTotal` | global | 32 | bots in the zone; 0 turns bots off |
| `Bots:Max` | arena or global | 8 (at most 16) | bots in one arena |
| `Bots:PerPlayer` | global | the arena's `Max` or half of `MaxTotal` rounded up, whichever is smaller | bots one player has added; 0 for no limit |
| `Bots:Burst`, `Bots:Window`, `Bots:Pause` | arena or global | 5, 10, 10 | at most `Burst` requests in `Window` seconds; the next one pauses the player for `Pause` seconds |
| `Bots:IdleLeave` | arena or global | 60 (at most 600) | seconds an arena keeps its bots with no pilot in it |

An arena with no pilot for `IdleLeave` seconds loses every bot, waiting ones too. The time counts from when the last pilot left, or from the first bot added. Spectators don't keep bots.

## Skill and senses

Each bot plays at a **skill**, `easy`, `normal`, `hard` or `expert`, and has **senses**, `human` (it learns what happens a little late, reacts after a moment and sees about a screen around it, as a player does) or `machine` (the bot at its fastest). Either way it never knows what a client in its place wouldn't be sent or shown. A bot has its own skill and senses, or follows its arena's.

| Setting | Where | Default | Meaning |
|---|---|---|---|
| `Bots:Skill` | arena or global | `normal` | the skill of a bot without its own |
| `Bots:MaxSkill` | arena or global | `expert` | the highest skill a bot gets in the arena; a bot asked for more gets this, which is not an error |
| `Bots:Senses` | arena or global | `human` | the senses of a bot without its own |
| `Bots:AllowMachine` | arena or global | `on` | `off`: every bot in the arena has human senses, and the default is `human` whatever `Senses` says |

A value the module can't read is the default, with a warning when it loads. The settings are read each time a bot starts, so a changed arena default applies to its bots when they next start. A bot gets its own skill and senses from the pack (`ADD_REQ` and `SET_REQ` carry them from bots 0.3.0 and 0.4.0) or from the [creator site](#from-the-creator-site); a bot without them follows the arena's. The pack's `LIST` shows each bot's own skill (`default` when it follows the arena's), the senses it has now, and the arena's default senses and whether it allows machine ones. A changed skill or senses takes effect by starting the bot's program again: a playing bot steps out and comes back 3 to 15 seconds later.

## From the creator site

With the [zone link](zone-link.md#bots) connected and scope `arenas` allowed, the site can list and manage an arena's bots too (`list_bots`, `set_bots`): staff whose global group has `zonelink_arenas` in any arena, and an arena's owner and co-moderators in that arena when `[Arenas] OwnerWrites` has `bots`. The site's requests go by the same limits and rules as the pack's, all of one request or none of it, and count towards the arena's `[Arenas] WritesPerMinute` instead of a burst. Bots added from the site count against the player the site acts for. A suspended or archived arena doesn't run, so `set_bots` for it is `not_running`, even while its players are still being sent out. `set_bots` answers each bot in the state it is really in: a bot whose program couldn't start is `waiting`, and comes back as a waiting bot does. Since zone-link 0.11.0 and 0.12.0 the site gives a bot its own skill and senses with `add` and `set`, and `list_bots` shows each arena's `skills` and `senses`.

## Starting the program

| Setting | Default | Meaning |
|---|---|---|
| `Bots:Program` | `oss-bot` beside the server's executable | the bot program |
| `Bots:Server` | 127.0.0.1 and the zone's first port | where bots connect |
| `Bots:PassSeconds` | 30 | how long a bot has to log in |
| `Bots:Packs` | `foundation.bots` | the packs whose messages the module answers |

Each time a bot is to play, the module starts the program with a new one-time pass, and with `--skill` and `--senses` for what the bot plays at. The first time, the module runs the program's `--help` and passes each of those two flags only when the help lists it, so an older `oss-bot`, which refuses a flag it doesn't know, still starts; restart the zone after updating the program. The pass goes in the `OSS_BOT_PASSWORD` environment variable, never on the command line. The module takes it once, within `PassSeconds`, and never as an authenticated login, so a bot never gets a staff group. While a bot exists, nobody else can log in under its name. A bot also goes when its program ends or when it never logs in. Bots are not counted in the zone's population.
