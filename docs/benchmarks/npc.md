# NPC arena load

Run from the workspace root with dependencies cached.

```sh
CARGO_NET_OFFLINE=true cargo test -p oss-server --release --test npc_bench -- --ignored --nocapture
```

The ignored test prints target verdicts. A failed performance target is a finding,
so the test exits successfully if the workload and sampling checks pass.
`cargo test -p oss-server --test npc_bench` runs a short smoke test.

## Method

Reference machine reported by macOS 26.3.2 (arm64) was an Apple M5 Max with
18 cores. Three pairs of fresh in-process zones each ran a single arena at
100 simulated ticks/s, first without the pack and then with it. Each used
15 s of warm-up and 120 s of sampling after login. No sockets or sleep.

The fixture raises MaxPerArena to 50 and reserves one boss slot. A grid of
44 Flecks (prominence 1, 10 Hz), five elite Spars (2, 10 Hz) and one Keel
(4, 20 Hz, three parts and four emitters) guards the flight lanes. All use
aimed bullets on a 200 ms cooldown to saturate EmitsPerArena = 160.
The harness differences the server's cumulative sent projectile count
over every 100 ticks, advancing one tick at a time.

Twenty scripted Loopback clients use the server's login and arena packet path
in place of external oss-bot processes. Each flies back and forth at 10 updates/s
and fires north at 5 shots/s using real C2SPosition packets. A southbound NPC
bullet in the client's lane costs 200 energy on receipt, with 20 restored per
update. This scripts incoming hits without simulating a full client. The test
checks the weapon tap and NPC damage ledger. The tap uses the server's existing
shot reconstruction. No network latency is injected or lag correction verified.

Whole tick time is elapsed time from handling the prepared inputs through
running due timers, including server output generation. It excludes packet
preparation, loopback collection and analysis. This is a wall-time proxy for
server work and includes scheduling delays. Thread CPU time, separate NPC and
hit-tracking timings, and zero NPC time are **not measurable without a counter**.
The NPC timer still checks for worlds on an empty zone. The harness checks
world and tap presence every tick.

Bytes are server outbox payloads before transport overhead, including other
players. Ten clients negotiate SHIP_VISUAL and game-hud and ten are classic.
Each client's rolling 100-tick sums are pooled within its group, and the same
pooling applies to the no-pack runs, which the report prints as `no pack`
rows: what one player receives in an arena without the NPC pack. Packet kinds
follow wire opcodes. Login and initial visual snapshots precede measurement.
Percentiles use nearest rank. Each row summarizes three run statistics, with
the largest as worst except for minimum throughput. Differences subtract
paired run statistics. Targets use decimal KB.

## Reference results

| Measure | Median run | Worst run | Target | Verdict |
|---|---:|---:|---|---|
| NPC + tracking p99 | — | — | ≤ 0.5 ms | Missing counter |
| Tracking p99 | — | — | ≤ 0.3 ms | Missing counter |
| Baseline tick max | 0.221 ms | 0.224 ms | < 5 ms | Pass |
| Loaded tick max | 0.743 ms | 0.927 ms | < 5 ms | Pass |
| Granted p50 B/s | 19068 | 19068 | 3000–6000 | Fail |
| Granted max B/s | 19255 | 19255 | ≤ 12000 | Fail |
| Classic p50 B/s | 16315 | 16315 | 3000–6000 | Fail |
| Classic max B/s | 16333 | 16333 | ≤ 12000 | Fail |
| No pack total B/s | 3515 | 3533 | reference | — |
| Projectiles/s, min–max | 160–160 | 160–160 | ≤ 160 | Pass |
| Empty world and tap | absent | absent | absent | Pass |
| Empty NPC tick time | — | — | 0 | Missing counter |

| Elapsed ns per tick | Median run p50 / p99 / max | Worst run p50 / p99 / max |
|---|---:|---:|
| Baseline | 1000 / 8334 / 221250 | 1042 / 8958 / 223959 |
| Loaded | 124542 / 407958 / 742667 | 127542 / 416708 / 927333 |
| Paired difference | 123542 / 400125 / 521417 | 126542 / 408374 / 703374 |

Both median and worst runs gave the following per-player rates. The no-pack
column is what the same clients receive in the paired runs without the NPC
pack.

| Payload B/s | No pack p50 / max | Granted p50 / max | Classic p50 / max |
|---|---:|---:|---:|
| Position | 1520 / 1520 | 10960 / 10960 | 10960 / 10960 |
| Weapon | 1995 / 1995 | 5355 / 5355 | 5355 / 5355 |
| SHIP_VISUAL | 0 / 0 | 0 / 0 | 0 / 0 |
| game-hud | 0 / 0 | 2752 / 2922 | 0 / 0 |
| Other | 0 / 18 | 0 / 18 | 0 / 18 |

Position traffic alone exceeds the p50 ceiling. Together with weapon packets
it reaches 16315 B/s even for classic clients. The emit cap bounds projectiles
but leaves position traffic and HUD updates outside that budget. Totals are
computed per window before ranking, so individual percentiles need not add up.
No production limits were changed.

## Bandwidth (#428)

Against the no-pack reference the pack adds 15553 B/s to a granted player and
12800 B/s to a classic one: 9440 of position (the 54 fakes' 590 position
packets a second at 16 B, against the 1520 B/s the players' own positions
carry), 3360 of weapon (the cap's 160 emits a second at 21 B) and, for granted
clients only, 2752 of game-hud.

The three options the issue lists, evaluated against these numbers:

- **Distance and prominence.** The fixture packs 50 NPCs and 20 clients into
  some 400 by 400 pixels of a 1024 by 768 screen, and the measured position
  traffic matches a full broadcast: range culling saves almost nothing in this
  arena. It would bound arenas where NPCs are spread out, which this bench
  does not measure.
- **A per-arena position budget.** The one lever that bounds position traffic
  in this fixture. With NPC positions at zero a player would still receive
  9628 B/s granted and 6875 B/s classic: the baseline's 3515 B/s plus the emit
  cap's 3360 B/s of weapons, plus game-hud's 2752 B/s. The 3000–6000 p50 band
  is therefore unreachable for any configuration that saturates
  EmitsPerArena = 160; the ≤ 12000 max band would leave a granted player 2372
  B/s and a classic one 5125 B/s of NPC positions.
- **The §8.3 defaults.** At MaxPerArena 24 and PositionHz 10 the arena holds
  23 Flecks — the boss reserve keeps the last place — and no Keel: some 12400
  B/s granted and 9600 classic, holding the measured per-fake and per-emit
  rates and the game-hud rate. Both still miss the p50 band and granted still
  misses the max band.

So no setting of the defaults reaches the targets with this workload, and no
change to this bench or its docs can: bounding the traffic needs a server-side
change in the npc module — position rates scaled by distance and prominence,
and NPC position packets counted against a per-arena budget like the emit
budget — together with a decision on the emit cap or the targets themselves,
which the p50 arithmetic above shows the fixture cannot meet as they stand.
Until that lands the targets stand as recorded: a failed target is a finding.
No new targets are recorded here, none having been agreed, and the no-pack
rows above are the reference the "no NPC pack unchanged" criterion keeps:
these packets must stay byte for byte what they are.
