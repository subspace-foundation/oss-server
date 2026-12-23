# NPC arena load

Run from the workspace root with dependencies cached.

```sh
CARGO_NET_OFFLINE=true cargo test -p oss-server --release --test npc_bench -- --ignored --nocapture
```

The ignored test prints target verdicts. It fails if the workload or sampling
checks fail, or if a per-player bandwidth total is over its target: the bytes
come from simulated ticks, so they are the same on any machine. A failed tick
time target is a finding, printed but not failed, since wall time depends on
the machine. CI does not run the ignored test.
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

Ten scripted Loopback clients use the server's login and arena packet path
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
players. Five clients negotiate SHIP_VISUAL and game-hud and five are classic.
Each client's rolling 100-tick sums are pooled within its group. Packet kinds
follow wire opcodes. Login and initial visual snapshots precede measurement.
Percentiles use nearest rank. Each row summarizes three run statistics, with
the largest as worst except for minimum throughput. Differences subtract
paired run statistics. Targets use decimal KB.

## Bandwidth targets

The maintainer's decision of 2026-12-18 (#428): player counts are small, so the
aim is that NPC arenas work, not that they are tightly culled. NPC arenas are
sized for about 5-10 players, and the benchmark runs 10. The bandwidth targets
are the 10-player reference run's per-player totals, the higher of the two
groups, rounded up to the next 5 KB/s:

| Per-player total | Measured (granted / classic) | Target |
|---|---:|---:|
| p50 B/s | 16344 / 14465 | ≤ 20000 |
| Worst second B/s | 17047 / 14483 | ≤ 20000 |

That leaves at least 15% headroom for granted clients and 28% for classic
ones. The design's earlier targets (3–6 KB/s at p50, at most 12 KB/s in the
worst second) assumed culling and rate scaling that the server does not do;
more players, or tighter targets, are later work. No production limits or
defaults were changed.

## Reference results

Run on 2026-12-23 on a local Apple M5 Max (18 cores, macOS 26.3.2, arm64),
not a CI runner, with the release build and the command above. Bytes are the
same on every machine; tick times are this machine's.

| Measure | Median run | Worst run | Target | Verdict |
|---|---:|---:|---|---|
| NPC + tracking p99 | — | — | ≤ 0.5 ms | Missing counter |
| Tracking p99 | — | — | ≤ 0.3 ms | Missing counter |
| Baseline tick max | 0.080 ms | 0.130 ms | < 5 ms | Pass |
| Loaded tick max | 0.330 ms | 0.571 ms | < 5 ms | Pass |
| Granted p50 B/s | 16344 | 16344 | ≤ 20000 | Pass |
| Granted max B/s | 17047 | 17047 | ≤ 20000 | Pass |
| Classic p50 B/s | 14465 | 14465 | ≤ 20000 | Pass |
| Classic max B/s | 14483 | 14483 | ≤ 20000 | Pass |
| Projectiles/s, min–max | 160–160 | 160–160 | ≤ 160 | Pass |
| Empty world and tap | absent | absent | absent | Pass |
| Empty NPC tick time | — | — | 0 | Missing counter |

| Elapsed ns per tick | Median run p50 / p99 / max | Worst run p50 / p99 / max |
|---|---:|---:|
| Baseline | 458 / 875 / 80125 | 709 / 1416 / 130125 |
| Loaded | 103750 / 274125 / 330041 | 103792 / 276500 / 570542 |
| Paired difference | 103041 / 272709 / 249916 | 103334 / 275625 / 492875 |

Both median and worst runs gave the following per-player rates.

| Payload B/s | Granted p50 / max | Classic p50 / max |
|---|---:|---:|
| Position | 10160 / 10160 | 10160 / 10160 |
| Weapon | 4305 / 4305 | 4305 / 4305 |
| SHIP_VISUAL | 0 / 0 | 0 / 0 |
| game-hud | 1879 / 2581 | 0 / 0 |
| Other | 0 / 18 | 0 / 18 |

Position traffic is still most of it: every NPC's and player's position at its
update rate, to every player, with no distance culling or rate scaling. The
emit cap bounds projectiles but leaves position traffic and HUD updates outside
that budget. Totals are computed per window before ranking, so individual
percentiles need not add up.
