# Skilled, responsive bots: design

Status: proposal (oss-server#222). Scope: the zone's bots (the `bots` module and `oss-bot`, bots
0.2.0). This is a design and research document; it changes no code. It is written from our own
code and the subspace-extensions specs only.

## Goal

Bots that are hard to beat and feel like good players: they see a shot coming and get out of its
way, lead their targets, manage their energy, use the map, and come at you again. They should be
**fair**, so that beating one means something:

- **What a client knows, and no more.** A bot knows what a client in its seat would know: the
  position packets, weapon packets, kills and settings the zone sends it, and its own ship. It
  knows nothing the server keeps to itself, and nothing about players the zone does not send it.
- **No faster than a person can be.** A bot launched by the zone runs on the zone's own host, so
  its network delay is close to zero. That advantage is taken away on purpose (see
  [Perception](#1-perception-and-latency)), and the reaction time is a difficulty setting.
- **The same rules.** A bot flies its ship in `oss-sim` by the arena's settings, as every client
  does, and its positions pass the server's checks (`oss_sim::validate`) like anyone's.
- **Many levels.** Easy bots for new players, expert bots that a strong player has to work to beat,
  and the level is set per arena.

Play styles (aggressive, cautious, …) and ship roles (bots with different jobs for their team)
come in later phases. This design leaves room for them, and its last sections sketch them.

## Where things stand

Updated 2026-12-16. This design's first phase has landed; the table is what the code does today.

| Piece | Where | What it does today |
|---|---|---|
| `bots` module | oss-server `crates/oss-server/src/modules/bots.rs`, `docs/bots.md` | Adds, places and removes bots per arena (bots 0.4.0: skill and senses), with match sizes, priorities and limits. Each bot is its own `oss-bot` process, started with a behaviour flag, `--skill`, `--senses`, and `--no-packs` (the movement extensions, so the zone grants it a player's position rate, but none of the zone's packs) or, for an older `oss-bot`, `--no-extensions`. |
| Perception | oss-client `crates/oss-bot/src/perception.rs` | The brain's only view of the other players: reports delayed and blurred by the skill level, ships beyond `aware_px` unseen, enemy energy estimated from the hits it sees. Beyond awareness, a radar as a player's Alt radar shows it: every enemy at its last reported place, but none cloaked or stealthed. |
| Behaviours and goals | oss-client `crates/oss-bot/src/behave.rs` (`Brain`), `goals.rs` | `idle`, `roam`, `chase`, `patrol`, `guard`; a few times a second the brain scores its goals (engage, retreat, recharge, …) by utility and turns the chosen one into `ShipInput`. A chasing bot with no enemy in view hunts by its radar; targets are chosen by how far it would fly to them, round the walls. Safe zones (`safety.rs`): no enemy in one is a target, a bot in one with an enemy to fight flies out (a patrol keeps its route), and it never fires in one. A bot stuck on a wall backs off and routes again. |
| Aim | oss-client `crates/oss-bot/src/aim.rs` | Lead aim from the target's velocity and the shot's speed, fire discipline, weapon choice, and an aim error set by the skill. |
| Dodging and walls | oss-client `crates/oss-bot/src/dodge.rs`, `path.rs` | About every 50 ms it flies the chosen controls ahead in the simulation against the shots it knows of and the walls, and picks a safer move; A* on a coarse grid routes it round walls. |
| Skill | oss-client `crates/oss-bot/src/skill.rs` | `easy`, `normal`, `hard`, `expert`, each a set of the knobs above, tuned so each beats the one below about three times in four. |
| The bot's loop | oss-client `crates/oss-bot/src/main.rs` (`fly`) | Steps an `oss_sim::World` at 100 Hz with the other ships and their shots in it, takes hits, dies and reports its death as a client does, and sends positions at its granted rate. |
| Measuring | oss-client `oss-bot bench` (`crates/oss-bot/src/bench/`) | Offline fights on built-in maps or a level file against scripted pilots (straight, circle, jink, stand, probe manoeuvres) and other skill levels, with a ladder and a CI baseline, and scenario maps: `safe` (time and fire in safe zones) and `find` (time to find an enemy far beyond awareness). `--trace` records positions for netcode measurements. |
| Simulation | oss-core `crates/oss-sim` | Deterministic integer simulation of ships, weapons, walls and prizes, with remote ships and weapons. |

### Fixed since the first phase (measured on a local zone)

- **Safe zones** (oss-client#425): bots chased a player resting in one, fired inside (which stops
  the ship dead) and stayed stuck. Now none fires in one or rests there.
- **Finding a fight** (oss-client#426): with no enemy within `aware_px`, a chasing bot random-walked;
  on the sample zone's map, about 3300 px from a player, it made contact in 1 of 10 runs of 60 s.
  Hunting by radar, it made contact in 10 of 10, within about 8 to 12 s.
- **Smooth movement for others** (oss-client#424, oss-server#314): `--no-packs` gets a bot a
  player's position rate; with `--no-extensions` it sent at the classic `SendPositionDelay` and
  looked laggy.

### What is still missing

- **Catching a runner.** A bot closes on its target at cruise speed and rarely catches a ship
  running at full speed: on the bench `find` map, `normal` finds a weaving probe in 15 s but kills
  it in none of 10 fights. oss-client#460.

The gaps below are the ones this design started from, kept for its reasoning; 1 to 7 are
addressed by the pieces above.

## Gaps (at the start of this design)

1. **Bots can't die and can't dodge**, because they don't see shots. This is the first thing to
   fix: no amount of aim makes a fight against an invulnerable opponent fair or fun.
2. **Aim is at the past.** No use of velocity, report age or shot speed, so a moving target is
   rarely hit at range.
3. **No sense of danger or energy.** No reserve, retreat, recharge, or choice of when to engage.
4. **No map sense.** Bots fly into walls, can't path around them, and never use a bounce.
5. **Reaction is inhumanly fast at close range and blind at long range**, at the same time.
6. **No way to say a bot is better**: there is no repeatable benchmark.
7. **One skill level.** Nothing in bots 0.2.0, the module or `oss-bot` sets how good a bot is.

## Design

The bot is split into three layers. Each is testable on its own, and the difficulty settings
apply between them.

```
  session (packets) ──▶ Perception ──▶ Belief ──▶ Brain ──▶ ShipInput ──▶ oss-sim (own ship)
                         delay, noise    world model   decide         reaction gate
```

- **Perception** turns what the session decoded into what the bot is allowed to know, when it is
  allowed to know it.
- **Belief** is the bot's model of the arena: an `oss-sim` world with every ship and shot it knows
  of, plus estimates (enemy energy, enemy intent) with their uncertainty.
- **Brain** decides: what to do (goal) and how (inputs), using the belief and short look-aheads in
  the simulation.

### 1. Perception and latency

**Fair data.** Perception reads only `Session` (players, positions, weapon packets, kills, ship
and team changes, settings, map). The brain never reads the session directly, so the rule "what a
client knows" is enforced by a type: `Perception` is the brain's only input. A test checks that
the brain can be built and run from a recorded perception stream alone.

**Remote ships and shots, as the client does.** The bot's world gets every enemy and teammate as a
remote ship (`World::add_remote_ship`), placed from each report with its age
(`set_remote_state(.., age)`), and every weapon packet recreated (`fire_remote`), killed ships
marked (`kill_ship`). The client's `playout` jitter buffer is moved (or shared) so the bot uses the
same code: one model of the arena, not a second, simpler one.

**Taking damage.** With enemy shots in its world, the bot's own ship takes hits through
`Event::ShipHit`, loses energy, and dies when energy runs out. On death it reports it with
`send_death(killer, bounty)` (killer: the `shooter` of the fatal hit), waits `EnterDelay`, and
respawns, exactly as a client does. This also gives the server's anti-cheat a real stream of
deaths from bots to check.

**Synthetic latency.** A zone-launched bot is on loopback: its round trip is about 0 ms against a
player's 40–150 ms. Perception therefore holds what it learns for a **perceived delay** before the
belief sees it:

- the delay is a difficulty setting (`perceive_ms`, see [Difficulty](#5-difficulty));
- it applies to everything learned from the network (positions, shots, kills), not to the bot's
  own ship, which a player also knows at once;
- position reports keep their true age plus the delay, so `set_remote_state` carries them forward
  correctly: the bot sees the past, as a lagged player does, and has to predict like one.

The outgoing side needs no added delay: a player's own packets also leave at once.

**Reaction time.** Separate from perceived delay: how long after something becomes visible the
brain may *act* on it. The brain decides every tick, but a new event (a shot fired at it, a new
enemy in range, a target changing direction) only changes the plan after `react_ms` (with a small
random spread), per event. This is what makes an easy bot late to dodge and an expert one quick,
without making the expert see the future.

**Send rate.** The module starts bots with `--no-extensions`, so they never get the
`position_rate` grant that a modern client may get: they send at `SendPositionDelay`. That is fair
(it is what a classic client sends), and other players see bots as smoothly as anyone. Keep it, and
say so in `docs/bots.md`.

**Awareness.** A client is sent the positions of players near it, and draws what is on its
screen and radar. Perception drops anything outside `aware_px` (a difficulty setting, at most the
range the zone sends) and anything cloaked or stealthed that a client would not show, so a bot
can be snuck up on.

### 2. Belief: the arena as the bot thinks it is

- **Ships and shots** are the `oss-sim` world above, stepped every tick like the client's.
- **Enemy velocity and acceleration**: velocity comes in each report; acceleration is estimated
  from the last few reports (a short, damped fit), and is what makes lead work against a
  manoeuvring target.
- **Enemy energy.** A client is told another player's energy only in some cases (the energy field
  in a report, which a zone may send to spectators, teammates or everyone, by its settings). When
  it is there, use it. When it is not, **estimate it**: start full on spawn; subtract the cost of
  every weapon the enemy is seen to fire (`oss_sim::fire_cost`) and the damage of every hit the
  bot sees land; add recharge by the ship's settings; clamp at the ship's maximum. Keep an
  uncertainty band, which grows while the enemy is out of view.
- **Own energy** is exact (its own ship in the simulation).
- **Threats**: every enemy shot in the world, flown forward a short horizon (`oss-sim` already
  flies projectiles against walls), with its time to closest approach and its damage.

### 3. Brain: deciding

Two levels, so each stays simple: a **goal** chosen a few times a second, and **inputs** chosen
every tick for that goal.

#### Goals (utility, chosen every ~100 ms)

| Goal | When it scores high |
|---|---|
| Engage *target* | an enemy in awareness, own energy above the reserve, the target's estimated energy low or the target alone |
| Evade | a threat will reach the bot within the dodge horizon |
| Retreat and recharge | own energy below the reserve, or outnumbered near the bot |
| Reposition | no target in a good spot: get line of sight, high ground (away from walls), or cover |
| Behaviour goal | what the bot was added to do: patrol route, guard region, roam |

Each goal has a score from the belief and the difficulty settings; the best wins, with a little
hysteresis so the bot does not flap between two. `patrol` and `guard` keep their meaning: the
behaviour goal is always a candidate, and `guard` limits Engage to enemies in its region as today.

Target choice: the enemy with the best mix of nearness, estimated energy (lowest first), being
alone, and threat to the bot (who is shooting at it).

#### Inputs (every tick)

**Steering** keeps today's `fly_at` (thrust along the difference between the velocity wanted and
the one it has), which already brakes and arrives without circling. Goals set the velocity
wanted; the afterburner is used when the goal is urgent (Evade, Retreat) and energy allows.

**Dodging: a short look-ahead in the simulation.** For Evade (and as a check on every other
goal's inputs), the brain tries a handful of candidate input sequences (hold, thrust, reverse,
turn left/right and thrust, afterburner) for the next 300–600 ms in a **copy of its world**, and
scores each by damage taken, then by how well it keeps the goal. `oss-sim` is integer-only and
fast (a tick for a few ships and shots is microseconds), so 8–16 candidates of 30–60 ticks each,
re-planned every 50 ms, cost well under a millisecond a tick. Because the copy contains the walls
and the real projectile flight, the same search avoids flying into walls and finds dodges along
them. This is the main source of "responsive": the bot moves out of a shot's path as soon as its
reaction time allows, and no sooner.

**Aiming with lead.** A gun shot leaves with the ship's velocity plus the weapon's speed along one
of 40 headings (`oss-sim` `weapons.rs`). For a target at relative position `p` with relative
velocity `v` (target velocity minus the bot's) and shot speed `s`, the time to hit `t` solves
`|p + v·t| = s·t`; the aim point is `p + v·t` plus the acceleration term. The bot turns to the
nearest of the 40 headings and fires when the predicted miss distance at that heading is under the
target's radius plus a tolerance. Bombs use their own speed, and the same check against the
bomb's blast radius.

**Bounce shots.** Where the arena has bouncing bullets (or for bombs with bounces), the brain
also tries the headings whose reflected path (cast on the tile map, one bounce, two at expert)
passes within the hit tolerance. The simulation copy can confirm a candidate by flying the actual
shot.

**Fire discipline.** Fire only when the predicted hit chance is above a threshold, and own energy
after the shot stays above the reserve (with a lower reserve when the target is about to die).
Choose the weapon by expected damage per energy at that range.

**Pathing.** Once per map, build a coarse grid (4×4 tiles a cell) of cells a ship of the bot's
radius can pass, and precompute nothing more: A* on that grid is fast enough on demand for
Reposition, Retreat, Patrol and Guard's way home. Steering follows the path's next visible cell
(line of sight on the tile map), so paths are smooth. Doors and bricks are solid for the
look-ahead (the world copy has them) but ignored by the coarse grid, which only routes.

### 4. Measuring "good": the benchmark

A skill change is only an improvement if it wins more, so the benchmark comes before most of the
brain work.

**`oss-bot bench`**: runs fights offline in one process, no network, no server:

- One `oss-sim` world, a map file (a few small benchmark maps checked in: open space, pillars,
  corridors, bouncing walls), the arena settings from a `.conf`, and N ships.
- Each ship is driven by a brain at a difficulty level, or by a **scripted pilot**: fixed
  manoeuvres (straight line, circle strafe, jink at random, stand and fire, the `probe`
  manoeuvres already in oss-bot), or a **replay** of a recorded human session (oss-client
  `replay.rs` traces), so bots are also measured against human movement.
- Perception runs as it does live: the brains see each other through the same delay and
  reaction gate, with a configurable simulated network (delay, jitter, loss) between them.
- Seeded and deterministic: the same seed gives the same fight, so a change is compared on
  the same fights.

**Metrics**, per brain and level: kills and deaths (K/D), damage dealt and taken, accuracy (hits
per shot and per energy spent), survival time, time to first hit, dodge rate (shots that passed
within range and missed), reaction time as measured (event to first input change), wall hits.

**Ladder.** Every level plays every other level many times; the result is a rating per level
(Elo or similar) and a win-rate table. The targets: each level beats the one below about 70–80%
of the time, and the spread between levels is even.

**CI.** A short fixed-seed suite (a few hundred fights, seconds) runs in oss-client's CI and
fails if a level's rating drops by more than a set margin from the stored baseline. The full
ladder runs on demand and its report is kept with the change that moved it.

**Live check.** The same brains in real `oss-bot` processes against a local `oss-server`, through
a delay-and-loss proxy, confirm that perception and reaction behave the same over a real network.
This also measures the bots against the server's own motion checks: a bot must never be flagged.

### 5. Difficulty

| Knob | What it changes | Easy | Normal | Hard | Expert |
|---|---|---|---|---|---|
| `perceive_ms` | delay added to everything learned from the network | 150 | 100 | 70 | 50 |
| `react_ms` (± spread) | delay before acting on a new event | 450 ± 120 | 300 ± 80 | 200 ± 50 | 140 ± 30 |
| `aim_error` | angular error added to each shot's aim, in headings (1 = 9°) | 1.5 | 0.8 | 0.4 | 0.15 |
| `lead` | how much of the computed lead is used | 0.3 | 0.7 | 1.0 | 1.0 + acceleration |
| `dodge` | look-ahead horizon / candidates | none | 300 ms / 6 | 450 ms / 10 | 600 ms / 16 |
| `reserve` | energy kept back, as a share of maximum | 0.1 | 0.3 | 0.4 | 0.45, lowered to finish a kill |
| `aware_px` | awareness radius | 600 | 900 | 1200 | the zone's send range |
| `bounces` | bounce shots tried | 0 | 0 | 1 | 2 |
| `weapons` | weapons it uses | gun | gun, bombs | all it has | all, chosen by value |
| `pathing` | uses the path grid | no | yes | yes | yes, and wall use |

These are starting values for the benchmark to tune, not fixed numbers. The levels differ mostly
in **reaction and aim**, which players read as fair, rather than in raw information.

**Per arena.** Difficulty is a property of each bot, set when it is added, with an arena default:

- **bots spec (0.3.0):** `ADD_REQ` and `LIST` gain a `skill` byte (1 easy, 2 normal, 3 hard,
  4 expert; 0 means the arena's default), and `SET_REQ` may change it. A server speaking 0.2.0 to a
  pack ignores it, and an older pack sends 0. The zone-link `set_bots` / `list_bots` entries gain
  `skill` the same way.
- **oss-server:** `Bots:Skill` (arena or global, default `normal`) and `Bots:MaxSkill` (arena or
  global, default `expert`), so an owner can cap their arena's bots. The module passes
  `--skill <level>` to `oss-bot`.
- **oss-bot:** `--skill easy|normal|hard|expert`, and for tuning, `--skill-file <toml>` with the
  knobs above (not offered by the module).
- **Bots pack:** a skill picker in the add form and the bot list.

A changed skill takes effect by re-launching the bot, as a bot that steps aside and comes back
is launched today. A way to change a running bot's level without a restart can come later if
re-launching proves disruptive.

## Approaches considered

| Approach | For | Against | Verdict |
|---|---|---|---|
| Rules on today's brain (more `if`s) | small steps | grows tangled; dodging and walls stay weak | not alone |
| **Utility goals + look-ahead in `oss-sim`** | uses the exact simulation we have; dodges and wall avoidance come from one mechanism; easy to scale by horizon and reaction | CPU per bot (bounded, measured in the benchmark) | **recommended** |
| Full search (MCTS over inputs) | strongest in theory | expensive per bot; hard to make human-like | later, maybe for expert only |
| Learned policy (reinforcement learning) | could find tactics we don't | training setup, opaque, hard to tune per level, models to ship | not now; the benchmark makes it possible later |
| Server-side bots (no client process) | cheaper | would read server state, breaking the fairness rule, and bypass the motion checks | rejected |

## Plan

Each step is measured with the benchmark from step 2 onwards.

1. **Bots see shots and can die.** Remote ships and weapons in the bot's world, damage, death
   reports and respawn. Behaviour otherwise unchanged. (Fixes the worst gap alone.)
2. **Benchmark.** `oss-bot bench`, maps, scripted pilots, metrics, ladder, CI baseline.
3. **Perception layer.** Perceived delay, reaction gate, awareness; the brain reads only
   `Perception`.
4. **Aim.** Lead with velocity and acceleration, fire discipline, weapon choice.
5. **Dodge and walls.** Look-ahead in the simulation copy.
6. **Energy and goals.** Belief of enemy energy, utility goals, retreat and recharge.
7. **Pathing and bounces.**
8. **Difficulty end to end.** Spec, module settings, `--skill`, pack picker, tuned values.

## Issue split

| # | Repo | Issue | Depends on |
|---|---|---|---|
| 1 | oss-client | oss-bot: remote ships and weapons in the bot's world; take damage, report deaths, respawn | — |
| 2 | oss-client | oss-bot: `bench` offline fights (maps, scripted pilots, replays, metrics, seeded) | 1 |
| 3 | oss-client | oss-bot: bench ladder and CI rating baseline | 2 |
| 4 | oss-client | oss-bot: perception layer (perceived delay, reaction gate, awareness); brain reads only perception | 1 |
| 5 | oss-client | oss-bot: lead aim, fire discipline, weapon choice | 2, 4 |
| 6 | oss-client | oss-bot: dodging and wall avoidance by look-ahead in the simulation | 2, 4 |
| 7 | oss-client | oss-bot: enemy energy estimate, utility goals, retreat and recharge | 5, 6 |
| 8 | oss-client | oss-bot: path grid, pathing for patrol/guard/reposition, bounce shots | 6 |
| 9 | subspace-extensions | bots 0.3.0: `skill` in ADD_REQ, LIST and SET_REQ; zone-link `skill` in bot entries | — |
| 10 | oss-client | oss-bot `--skill` and `--skill-file`, with the tuned levels | 3, 7 |
| 11 | oss-server | bots module: bots 0.3.0 `skill`, `Bots:Skill`, `Bots:MaxSkill`, `--skill`; zone-link `skill` | 9, 10 |
| 12 | oss-client | Bots pack: skill picker | 9 |
| 13 | oss-server | docs/bots.md: what bots know, how they're fair, the send rate, skill levels | 11 |

Issues 1, 9 and the oss-core needs of 1 (if `playout` moves from oss-client to oss-session) can
start at once. Issues 5 and 6 can run in parallel.

Each oss-client issue needs oss-core only if a simulation helper turns out to be missing (for
example a cheap world copy for look-ahead); that would be filed in oss-core when found.

## Later phases

**Play styles.** A style is a set of weights on the goal scores and a few knob offsets, kept apart
from skill so any style comes at any level:

- *aggressive*: Engage scores high, small reserve, short preferred range, chases far;
- *cautious*: large reserve, long range, retreats early, prefers bounce and long shots;
- *ambusher*: holds near cover or a choke on the path grid and waits;
- *wingman*: stays near a teammate and engages who they engage.

bots 0.4.0 would add a `style` byte the same way as `skill`.

**Ship roles.** A role is a team job that adds goals: *flag carrier* and *escort* (capture the
flag), *base defender* (guard with a region and a stronger Engage inside it), *bomber* (goes for
the enemy base or turrets), *support* (stays behind, repels shots off teammates, places portals).
Roles need the bot to know the game's objectives, which come from the game-hud markers a mode
sends (spec game-hud: objects, zones, waypoints): a role reads the same markers a player's HUD
does, which keeps it fair. Roles need their own design once skill and styles have landed.

## Open questions

- **Where the jitter buffer lives.** Moving `playout` from oss-client's game into oss-session lets
  oss-bot share it; the alternative is a copy in oss-bot. Moving it is cleaner and is the plan
  unless the move is large.
- **Enemy energy in reports.** Which zones send the energy field to whom (settings), and whether
  bots should use it when sent, or always estimate, so a bot's strength doesn't change with a zone
  setting players can't see. Proposal: use it when sent; a player's client would show it too.
- **CPU per bot at expert.** The benchmark will measure it; `Bots:Max` (8 per arena) and
  `Bots:MaxTotal` (32) bound the total. If expert look-ahead is too costly at 32 bots, cap
  candidates by the number of bots running.
- **Telling players.** Should a bot's skill show in the player list or `?bot` info? Proposal: the
  Bots pack shows it; nothing on the wire changes for players without the pack.
