# Game-logic performance: the soak harness

Harness: `crates/oss-server/examples/soak.rs`.

The project's budget is **500 players in one arena using under 20% of one CPU core**. oss-core's transport harness (`oss-net/examples/soak.rs`, documented in oss-core's `docs/performance.md`) measures the transport's share with a stand-in relay. This harness measures the other part: the zone itself, meaning every module of the bundled default zone running real game logic, without the network transport. The two figures add up to the whole server.

## Running it

```sh
cargo run --release -p oss-server --example soak -- --peers 500 --seconds 60
cargo run --release -p oss-server --example soak -- --peers 500 --seconds 60 --json
cargo run --release -p oss-server --example soak -- --help
```

Always build with `--release`. With `--max-cpu PCT` the harness exits with status 1 if the zone needs more than that share of a core. CI's `soak` job runs `--peers 500 --seconds 30 --max-playing 500 --max-cpu 15 --compare`.

**`--max-playing` is needed for the budget scenario, and this is the trap.** ASSS's `fm_normal` caps a single arena at `General:MaxPlaying` players, default **100**, and the bundled sample zone does not raise it. A spectator's position is never relayed (`relay()` runs only for players in a ship), so a plain `--peers 500` run measures 100 players relaying and 400 spectators who send positions that go nowhere: 105,125 packets out per second and 1.6% of a core, about a quarter of the real load. `--max-playing 500` raises the cap for the soak arena so all 500 are in ships, which is what the PRD's "500 players in one arena" means. The zone's own `[Misc] MaxPlaying=75` is not that setting; `fm_normal` reads `General:MaxPlaying`, and ASSS ignores the `[Misc]` line too.

## The scenario

Everything runs in one thread on a simulated clock (100 ticks a second, as in the real game loop). Simulated players are game-protocol clients without a network connection. Their packets go straight to `Zone::handle_packet`, and what the zone queues for them is drained each tick the way a transport would drain it.

| Option | Default | Meaning |
|---|---|---|
| `--peers` | 500 | players; they log in over the first 2 s, enter one arena and take a random ship |
| `--seconds` / `--warmup` | 60 / 5 | measured period, after an unmeasured warm-up |
| `--position-ms` | 100 | each player sends a 22-byte position this often, moving in a straight line and bouncing off the edges of the area |
| `--weapon-every` | 5 | every 5th position carries a bullet |
| `--chat-interval` | 60000 | each player sends a public chat this often |
| `--death-interval` | 30000 | each player is killed by another this often (kill points, bounty, prizes) |
| `--churn-ms` | 1000 | every interval one player is kicked and a new one joins |
| `--spread` | 16384 | players move within a square this many pixels wide (16384 is the whole map) |
| `--seed` | 1 | random seed for the simulated players |
| `--max-playing` | unset | raises `General:MaxPlaying` for the soak arena; unset leaves ASSS's default of 100 |
| `--batch-positions` | off | every player advertises batched positions (`client_features` `BATCH_POSITIONS`), so plain updates go out as S2C `0x39`/`0x3A` |
| `--pos-ext` | off | players send an extension `CAPS` offering `positions_ext` right after login, so the zone relays positions to them as `POS_EXT` frames |
| `--pos-ext-share` | 100 | with `--pos-ext`, the percentage of players that offer it; the rest stay on the original packets |
| `--compare` | off | runs three times: the original packets, `--batch-positions` and `--pos-ext`, and prints the position traffic, allocations and CPU side by side; `--max-cpu` applies to every run. With `--position-rate`, a fourth run has `--pos-ext` and `--position-rate` together |
| `--position-rate` | off | players offer `position_rate` with this delay in ticks; those the zone grants it send a position every granted delay (at least `Extensions:PositionDelay`, default 5) instead of every `--position-ms` |
| `--position-rate-recipients` | the zone's (32) | `Extensions:PositionRateRecipients` for the run: at most this many fast recipients get a fast sender's not-due update; 0 = no cap |
| `--position-rate-share` | 100 | with `--position-rate`, the percentage of players that offer it |
| `--compare-rate` | off | runs twice, without and with `--position-rate` (2 if not given), and prints CPU, packets in and out and position traffic side by side |
| `--position-age` | off | records how old each player's view of the players on its screen is (see [A crowded arena](#a-crowded-arena-40)); read outside the zone's time and allocations, so the zone's figures do not change |

The simulated players log in with the zone's open login (`allow_any_login`). The bundled zone generates a zone password at start, and before the harness asked for the open login every simulated login was refused: runs from then until 2026-12-02 measured an empty zone (0 packets, 0 players at the end) and the CI gate passed on nothing. A run that ends with nobody in a ship now fails.

Unlike the transport harness, relay fan-out is not a parameter. The zone decides who receives each position, as ASSS does:
- players within the recipient's screen size;
- a distance-weighted random share of radar updates out to `Net:PositionExtraPixels`;
- weapons within `Net:BulletPixels` or `Net:WeaponPixels`.

The fan-out therefore follows from how crowded the arena is, which `--spread` controls.

## What is measured

**Zone CPU.** This is the wall-clock time spent in the zone, divided by the simulated duration: the fraction of one core the game logic needs. The timed work is:
- `Zone::handle_packet` for every incoming game packet, which runs the module handlers;
- `timers::run_due` every tick (lagaction, security checks, flag and ball timers, score updates, persistence, ...);
- draining the outbox.

The simulated clients are not timed.

**Cost per game packet.** Zone time divided by game packets in plus out.

**Longest tick.** The slowest single tick's timers plus drain, and how many ticks went over the 10 ms tick length.

**Allocations and heap.** How many allocations the zone makes per second, and how much heap it is holding at the end, per player. See [Allocations](#allocations).

Packet counts vary by a few hundred per second between runs because the zone's own random number generator (radar sampling, prizes) isn't seeded by the harness.

## Results

Measured on 2026-11-08: Intel Core i9-7980XE at 2.6 GHz, Windows 11, Rust 1.99.1, release build, default options. This is the same machine model as oss-core's transport figures. Repeated runs vary by about 10% in CPU time.

| Players | Zone CPU (% of one core) | ns per game packet | Packets in / out per s | Out (Mbit/s, before framing) | Longest tick |
|---|---|---|---|---|---|
| 100 | 0.4 | 236 | 1,006 / 16,695 | 2.3 | 0.5 ms |
| 250 | 1.9 | 183 | 2,513 / 101,938 | 14.0 | 0.6 ms |
| **500** | **6.8** | 163 | 5,026 / 412,516 | 63.8 | 1.6 ms |
| 1,000 | 25.3 | 154 | 10,051 / 1,638,198 | 267 | 3.6 ms |

Every player was still playing at the end, apart from the one in the middle of churn, and no tick came near 10 ms.

**These rows need `--max-playing` to reproduce today.** They were taken before `General:MaxPlaying` was implemented (`Complete the freq manager against fm_normal.c`), when every player got a ship whatever the cap said. Re-measured on 2026-11-12 on the same machine with `--max-playing 500`, the traffic matches to within a handful of packets — 412,514 against 412,516 packets out per second at 500 players — which is what confirms the two runs describe the same scenario. CPU came out at 6.7% against 6.8%, i.e. unchanged, once the measurement was paired with a control and taken on the quieter machine (see [Measuring under load](#measuring-under-load)). Earlier unpaired runs in this session read 7.4–8.3%; that was the machine, not the zone. A plain `--peers 500` today gives 1.6% and 105,125 packets out: 100 in ships, 400 in spectator mode.

**Crowding** (500 players), 2026-11-08 figures with the 2026-11-12 `--max-playing 500` re-measurement beside them:

| Area | Zone CPU (2026-11-08) | Zone CPU (2026-11-12) | busy / quiet | Packets out per s | Recipients per position |
|---|---|---|---|---|---|
| whole map (16384 px) | 6.8% | 6.7% | 7.00 / 6.71 | 412,514 | about 82 |
| half the map (8192 px) | 6.6% | 6.4% | 6.90 / 6.36 | 1,061,253 | about 210 |
| a quarter (4096 px) | 8.1% | 7.5% | 8.05 / 7.51 | 1,776,405 | about 350 |

Each 2026-11-12 figure is the median of three runs paired with controls, taken twice: with the machine at 99% busy and again at 51% (see [Measuring under load](#measuring-under-load)). The quiet set is the one quoted, and it is remarkably tight — the three whole-map runs spanned 6.69 to 6.74. They reproduce the 2026-11-08 figures: **the zone has not got more expensive** since, despite the modules added in between.

The zone's own cost hardly changes with crowding. The number of packets it hands the transport does.

## Batched positions

Measured on 2026-12-02 with `--peers 500 --seconds 30 --max-playing 500 --compare` (release build on a different machine from the table above; the CPU column is not comparable with it). Position packets are S2C `0x28`/`0x05` plus `0x39`/`0x3A`.

| Run | Position packets out per s | Position bytes out per s | Game packets out per s | Zone CPU |
|---|---|---|---|---|
| unbatched | 388,642 | 7,230,033 | 417,423 | 3.2% |
| batched | 266,462 (218,704 full + 48,085 batches) | 6,249,381 | 295,243 | 3.9% |
| change | **−31%** | −14% | −29% | +0.7 points |
| unbatched, `--weapon-every 0` | 470,467 | 8,716,606 | 499,248 | 3.3% |
| batched, `--weapon-every 0` | 304,677 (255,646 full + 49,137 batches) | 7,478,675 | 333,458 | 4.2% |
| change | **−35%** | −14% | −33% | +0.9 points |

What stays a full packet even for a batching client:
- weapons (every 5th position by default);
- updates to teammates, who see energy under the bundled zone's `Misc:SeeEnergy = 2`, because an entry has no room for energy;
- the first update of each player's bounty, and one every 3 seconds after it (`BOUNTY_REFRESH_TICKS`). Positions are unreliable, so a lost full packet must not leave a recipient with a stale bounty for long. Recipients that hear about a player only through the occasional radar update get almost all of them in full. Refreshing every second instead cut the saving to −26%.

Bytes fall less than packets. An entry is 10 or 11 bytes against 16 for a plain `0x28`, but a batch for a recipient that hears from few players in one tick holds only one or two entries. The saving that matters to the transport is the packet count: one batch replaces up to 47 positions.

## Extended positions (`POS_EXT`)

Measured on 2026-12-03 with `--peers 500 --seconds 60 --spread 4096 --max-playing 500 --compare`, a quarter of the map, which gives about 350 recipients per position. Release build on an Apple M5 Max. This is the same machine and scenario as oss-core's `POS_EXT` transport figures, so the two halves can be added. It is not the machine of the tables above. Each figure is the median of six runs. The traffic counts varied by under 0.3% between runs. CPU varied by under 5%. Load average from other work on the machine was 3.5–7 throughout.

| Run | Position packets out per s | Position bytes out per s | Game packets out per s | Zone allocations per s | Heap per player | Zone CPU |
|---|---|---|---|---|---|---|
| original `0x28`/`0x05` | 1,747,800 | 32,712,000 | 1,777,000 | 2,122 | 8.7 KB | 3.0% (2.93–3.08) |
| batched `0x39`/`0x3A` | 1,027,700 | 28,140,000 | 1,057,000 | 2,133 | 15.0 KB | 6.3% (6.18–6.54) |
| `POS_EXT` | 100,100 | 36,520,000 | 129,400 | 2,136 | 14.6 KB | **6.7%** (6.62–7.25) |
| `POS_EXT` against original | **−94.3%** | +11.6% | −92.7% | +0.6% | | +3.7 points |

The `POS_EXT` row was re-measured after the flush stopped allocating ([#29](https://github.com/subspace-foundation/oss-server/issues/29)): three runs of the same `--compare` on the same machine, medians, load average 3–4.7. The original and batched runs alongside it measured 3.2% (3.18–3.28) and 6.5% (6.49–6.63), within a few tenths of the figures above. The traffic counts did not change.

A `POS_EXT` frame carried 17.4 records in 365 bytes on average. That is 20.2 bytes a record: the 19-byte record, the latency byte that every record carries, and a weapon word on every fifth. Frames are cut at 480 bytes, so a recipient's tick becomes one full frame and one partial frame.

**The packet count is what the design predicted.** oss-core modelled 104,751 frames per second for this scenario with 20-byte entries. The zone sent 100,100, about 4% fewer.

**The zone's half took two steps.** oss-core estimated it at 2.8–6.1%, the range between the original and the batched relay. It first measured 8.8%, because the flush allocated about 8 times per frame, 794,000 times a second:
- `PosExt::batch` returned a new `Vec` of messages, each holding its own record `Vec`.
- `Frame::encode` returned a new byte `Vec`.

The flush now encodes every frame with oss-core's `PosExtWriter` into one buffer it keeps, and reuses one record list, as the original relay reuses its scratch lists (see [Allocations](#allocations)). The zone's allocations fell to 2,136 a second, the same as the other two encodings, and its CPU to 6.7%, level with the batched relay. `tests/alloc_free_relay.rs` holds it there: a warm arena whose granted players are flushed every round allocates nothing.

What was left was not allocation. It was the per-recipient queue that `POS_EXT`, like batching, kept for each tick: every relayed position was turned into a record and queued once per recipient, then copied and encoded again per recipient at the flush. The original relay encodes a position once and hands the same bytes to every recipient.

### The per-recipient queue ([#32](https://github.com/subspace-foundation/oss-server/issues/32))

A profile of the `POS_EXT` run (macOS `sample`, symbols kept) put about 60% of the zone's time in `relay`, with the queueing inlined. That was a 70-byte record clone, an `ext` lookup and a push for each of 1.75 million records a second. Another 18% went to encoding each record once per recipient, and 11% to the flush. The batched relay's extra cost was `Batch::unqueue`. It ran `retain` over the recipient's whole queue for every entry it queued, which is quadratic in a tick's updates.

Three changes, none of which changes a byte on the wire:
- **`POS_EXT` is queued once per update, not per recipient.** A tick-wide table (`PosTick`) holds each update once. A recipient's share is one `(recipient, update, tail)` entry. The flush groups the entries by recipient with a counting sort, which keeps each recipient's records in relay order.
- **Each update is encoded once per tail.** oss-core's `EncodedRecords` and `PosExtWriter::write_all_encoded` ([oss-core#25](https://github.com/subspace-foundation/oss-core/pull/25)) encode the plain, energy and extra variants once, and each recipient's frames are copies of those bytes. The frames are identical to what encoding per recipient gave.
- **Batching scans only when it must.** `Batch` keeps a per-sender "queued" flag, so `unqueue` runs `retain` only when that sender really has an entry waiting. Entry order is unchanged.

Measured on 2026-12-03 with the same `--compare` scenario on the same machine. These are six interleaved pairs of the previous build and this one, medians, with load average 4.6–5.7 from other work:

| Run | Zone CPU before | Zone CPU after | Heap per player before → after |
|---|---|---|---|
| original `0x28`/`0x05` | 3.09% (3.07–3.11) | 3.10% (3.08–3.22) | 8.7 → 8.7 KB |
| batched `0x39`/`0x3A` | 6.55% (6.51–6.69) | **4.63%** (4.62–4.69) | 15.0 → 15.4 KB |
| `POS_EXT` | 6.76% (6.71–6.87) | **4.37%** (4.35–4.41) | 14.6 → 10.3 KB |

Packets, bytes and allocations out are unchanged, within the usual 0.3% run-to-run spread: `POS_EXT` sends 100,100 frames and 36.5 MB a second, and allocates about 2,130 times a second, in every encoding. `tests/alloc_free_relay.rs` still passes.

`POS_EXT` now costs 1.3 points more than the original relay, down from 3.7. What remains is the flush, which groups and copies about 20 bytes per record for each recipient, and the per-frame send. The original relay hands one buffer to `send_many` and avoids both. Batched positions still look up each recipient's `Batch` and write each entry for each recipient. Encoding entries once, as `POS_EXT` now does, is the next step if they matter. No client in use advertises batching today.

**The whole server, POS_EXT now cheapest.** This adds the zone figures above to oss-core's transport figures for the same scenario on the same machine (oss-core `docs/performance.md`, Extended positions). Transport is the re-run medians where there are any: original 4.44% VIE and 10.78% OpenSec, `POS_EXT` 2.83% and 10.34%. Batched uses its modelled 4.19% and 9.27%.

| Encoding | Zone | Transport, VIE | Whole server, VIE | Transport, OpenSec | Whole server, OpenSec |
|---|---|---|---|---|---|
| original `0x28`/`0x05` | 3.10% | 4.44% | about 7.5% | 10.78% | about 13.9% |
| batched `0x39`/`0x3A` | 4.63% | 4.19% | about 8.8% | 9.27% | about 13.9% |
| `POS_EXT` | 4.37% | 2.83% | **about 7.2%** | 10.34% | about 14.7% |

With VIE, `POS_EXT` now costs the whole server slightly less than the original packets: about 7.2% against 7.5%. Before #32 it was about 9.5%. With OpenSec it is still about 0.8 points dearer, because the transport saves only 4% there.

The sums carry the same caveat as the earlier ones. They are on a fast machine, so only the ratios carry over to the machine the 20% budget was measured on. oss-core's own whole-server table still shows the zone's `POS_EXT` figure from before #32.

## Position rate ([#11](https://github.com/subspace-foundation/oss-server/issues/11))

A client granted `position_rate` sends its position every granted delay (5 ticks, 20 a second, by default) instead of the arena's `Misc:SendPositionDelay`. The zone passes every one of those updates only to recipients that also hold the grant and have the sender on screen. Everyone else, classic clients and radar-only recipients alike, gets one plain update per `SendPositionDelay` (spec page `position-rate`; see the `game` module). Continuum is not affected: its settings packet, and so its delay, is the arena's.

Measured on 2026-12-03 with `--peers 500 --seconds 60 --max-playing 600 --position-ms 200 --compare-rate --position-rate 2`. `--position-ms 200` matches the bundled zone's `SendPositionDelay=20`, so the classic run sends what Continuum would. Release build on an Apple M5 Max, load average 4.2–5.5 from other work, medians of three runs. Traffic counts varied by under 0.5% between runs, and CPU by under 4%.

| Run | Game packets in per s | Game packets out per s | Position packets out per s | Position bytes out per s | Zone CPU |
|---|---|---|---|---|---|
| classic, every 20 ticks | 2,527 | 220,100 | 190,800 | 3,545,000 | 1.09% (1.08–1.09) |
| everyone granted, every 5 ticks | 10,025 | 358,100 (+63%) | 328,800 (+72%) | 6,171,000 (+74%) | **4.20%** (4.10–4.21) |
| half granted (`--position-rate-share 50`) | 6,488 | 265,500 (+21%) | 236,200 (+24%) | 4,423,000 (+25%) | 2.77% (2.75–2.79) |

The full map spreads 500 players thinly, so most recipients of an update see the sender only on radar, and thinning keeps those at the classic cadence. Four times the updates in therefore cost 1.6 times the position packets out, not four times. Thinning is what makes this possible: without it, every recipient would get every update. A run with the default `--position-ms 100` shows it from the other side. There the classic clients already send twice as often as the zone's setting, so thinning radar to the zone's 20 ticks makes the "after" run send **13% fewer** packets out (357,000 against 411,600), while CPU goes from 2.09% to 4.09%.

The CPU grows with packets **in**, not out. Each incoming update is checked against every player in the arena, whether or not it is sent, and four times the updates is about four times that loop. Even with all 500 players granted the faster rate, the zone stays at about a fifth of the 20% budget. A crowded arena (`--spread 4096`) sends more of each update on screen, so its packets out grow closer to the rate: see the next section.

### A crowded arena ([#40](https://github.com/subspace-foundation/oss-server/issues/40))

Measured on 2026-12-03 with `--peers 500 --seconds 60 --max-playing 600 --position-ms 200 --spread 4096 --position-age`, a quarter of the map, about 350 recipients per position. Four encodings come from `--compare --position-rate 2`. The classic-packet rows come from `--compare-rate --position-rate 2`, and from the same with `--position-rate-share 50`. Release build on an Apple M5 Max, load average 3–3.6 from other work, medians of three runs. Traffic counts varied by under 0.3% between runs, and CPU by under 3%.

**Position age** is how old a recipient's view of a player on its screen is. The harness has no network, so that view is as old as the last update the recipient got from that player. "On its screen" is the relay's own test: closer than width + height, 1,792 pixels for the 1024×768 the players ask for. A gap between updates counts only if the pair was in view at both ends. The age is averaged over time, which is (sum of gap²) / (2 × sum of gap). A real client adds the network's latency to every row alike. The first three rows send at the same 20-tick cadence, so they show the same age. The mean gap sits above the 95th percentile because of a tail of longer gaps. A position carrying a weapon goes only to recipients within weapon range, not to the whole screen, so a recipient at the edge of the screen misses every fifth update. Reading the outbox for the age does not change the zone's figures. Three runs of the same `--compare` without `--position-age`, at a load average of 4.3–4.7, gave 1.81%, 2.59%, 2.37% and 8.46%.

| Run | Packets in per s | Game packets out per s | Game bytes out per s | Position age in view (update gap, 95% within) | Zone CPU |
|---|---|---|---|---|---|
| original `0x28`/`0x05` | 2,527 | 901,600 | 16.8 MB | 109 ms (209 ms, 200 ms) | 1.80% (1.79–1.81) |
| batched `0x39`/`0x3A` | 2,527 | 581,300 | 14.6 MB | 109 ms (209 ms, 200 ms) | 2.58% (2.56–2.61) |
| `POS_EXT` | 2,528 | 83,100 | 18.8 MB | 109 ms (209 ms, 200 ms) | 2.33% (2.32–2.38) |
| `POS_EXT` + `position_rate` | 10,025 | 157,900 | 50.0 MB | **27 ms** (53 ms, 100 ms) | **8.25%** (8.21–8.34) |
| original + `position_rate` | 10,025 | 2,419,900 | 45.7 MB | **27 ms** (53 ms, 100 ms) | 6.87% (6.76–6.93) |
| original + `position_rate`, half granted | 6,488 | 1,384,100 | 26.2 MB | 81 ms over everyone (107 ms, 200 ms) | 4.39% (4.35–4.46) |

565 players were granted the rate in a run (500 at a time, the rest churn). In a crowded arena **the cost follows the rate**. Four times the updates in gives 2.7 times the position packets out with the original encoding: 2,390,600 against 871,800 a second, where the full map gave 1.6 times. `POS_EXT` turns that into 2.7 times the frames, 128,600 against 53,900 a second, and the same 2.7 times the bytes. The age of what a player sees on screen falls by three quarters, from 109 ms to 27 ms.

**The transport's half.** oss-core's transport harness (`oss-net/examples/soak.rs`), same machine, three runs each, medians, was set up to send what the zone sent. Fan-out is the zone's positions out divided by its positions in: 349 at `--position-ms 200`, and 236 to 239 at `--position-ms 50`, since thinned recipients get a quarter of the updates. Batched is `--batch 10:1:480 --batch-full 58`, because the zone sent 58% of positions in full. `POS_EXT` is `--batch 20:13:480`. The model sent 58,600 frames against the zone's 53,900 without the rate, and 128,100 against 128,600 with it. Every run delivered every reliable packet.

| Encoding | Zone | Transport, VIE | **Whole server, VIE** | Transport, OpenSec | **Whole server, OpenSec** | Transport out (VIE) |
|---|---|---|---|---|---|---|
| original | 1.80% | 2.16% | **about 4.0%** | 5.78% | **about 7.6%** | 118 Mbit/s |
| batched | 2.58% | 2.20% | about 4.8% | 5.47% | about 8.1% | 99 Mbit/s |
| `POS_EXT` | 2.33% | 1.51% | **about 3.8%** | 5.83% | about 8.2% | 144 Mbit/s |
| `POS_EXT` + `position_rate` | 8.25% | 3.62% | **about 11.9%** | 14.48% | **about 22.7%** | 384 Mbit/s |
| original + `position_rate` | 6.87% | 5.99% | about 12.9% | 15.30% | about 22.2% | 321 Mbit/s |

**Against the 20% budget.** At the bundled zone's 20-tick cadence, `POS_EXT` is the cheapest whole server with VIE, about 3.8% against 4.0%, as at `--position-ms 100`. With the faster rate granted to everyone, the whole server costs about three times as much: about 11.9% with VIE and 22.7% with OpenSec. On this machine VIE fits and OpenSec does not. On the machine the budget was measured against, the original encoding alone needs about 27% for a quarter-map arena with VIE (see [Against the 20% budget](#against-the-20-budget)), so the faster rate does not fit there with either cipher. Only the ratios carry over.

Two things make the faster rate dear, and both suggest fixes:
- **The transport.** Granted recipients get every update from every player on their screen, which in a crowded arena is most of them. The bytes out grow with the rate (384 against 144 Mbit/s with `POS_EXT`), and OpenSec pays for every byte.
- **The zone's `POS_EXT` flush.** With the rate, `POS_EXT` costs the zone more than the original packets (8.25% against 6.87%), the reverse of the classic cadence. It copies 2.4 million records a second into frames.

**Proposed fix: a cap on fast recipients per update.** Give the faster rate to at most the N nearest recipients that have the sender on screen (for example 32), and send the rest the arena's cadence, as radar-only recipients already get. A player rarely watches more than a few dozen ships closely. This cuts the extra bytes in proportion to the crowd and leaves the uncrowded case unchanged. A lower default `Extensions:PositionDelay`, 10 ticks instead of 5, halves the cost everywhere but also halves the gain where it matters. The cap is the better trade. It is now in place, measured in the next section. The half-granted row shows the cost scales with the share of players who hold the grant: zone CPU 4.39% against 6.87% for everyone.

### Capping fast recipients ([#43](https://github.com/subspace-foundation/oss-server/issues/43))

`Extensions:PositionRateRecipients`, default **32**, caps how many fast recipients a fast sender's not-due update goes to. The cap keeps the nearest recipients that have the sender on screen, with ties going to the lower player id. Spectators of the sender and players attached to it are not counted and get every update. Recipients over the cap get the sender's due updates, one per classic interval, as classic and radar-only recipients already do. `0` turns the cap off. Due updates, weapons and packets to everyone are unchanged, so classic clients and players without the grant receive exactly what they did before. The relay sets the capped recipients aside in the same pass that chooses everyone else, and picks the nearest with a partial sort, so the cap adds no second scan of the arena.

Measured on 2026-12-03 with the crowded-arena scenario above, `--pos-ext --position-rate 2 --position-age`, and `--position-rate-recipients 0` or the default 32. Same machine. Zone CPU is from five interleaved pairs, medians, at a load average of 4–8 from other work. Traffic and age are deterministic to under 0.1%. The transport is oss-core's harness set to the same traffic, as above: `--position-ms 50 --batch 20:13:480` with `--fanout 236` uncapped and `--fanout 128` capped (1,278,700 records out for 10,025 positions in). Three runs each, medians. The model sent 86,300 frames against the zone's 81,500.

| `POS_EXT` + `position_rate` | Frames out per s | Game bytes out per s | Position age in view (gap, 95% within) | Zone | Transport, VIE | **Whole, VIE** | Transport, OpenSec | **Whole, OpenSec** |
|---|---|---|---|---|---|---|---|---|
| no cap (`0`) | 128,600 | 50.0 MB | 27 ms (53 ms, 100 ms) | 8.84% (8.82–8.98) | 3.84% | **about 12.7%** | 15.03% | **about 23.9%** |
| cap 32 (default) | 81,500 | 27.7 MB | 81 ms (110 ms, 200 ms) | **8.15%** (8.10–8.28) | **2.30%** | **about 10.5%** | **9.00%** | **about 17.2%** |
| change | −37% | −45% | | −0.7 points | −40% | −2.2 points | −40% | **−6.7 points** |

For context, the same run with the original packets and no rate costs about 4.0% with VIE and 7.6% with OpenSec (previous section).

**With OpenSec the cap brings the fast rate back under 20% on this machine**, from about 23.9% to about 17.2%. With VIE it saves about a sixth. The transport's half falls by 40% with either cipher, and the zone's falls a little as well, because its flush copies 46% fewer records.

**What the zone's half still pays for is the four times as many positions in.** Each one is checked against every player in the arena whether or not it is sent, and that loop is most of the 8.2%. The cap cannot reduce it. Only granting fewer players the rate does, or a longer `Extensions:PositionDelay`. The half-granted row in the previous section shows that cost scales with the share of players who hold the grant.

**Position age.** The age column is averaged over every pair of players in view of each other, about 350 per player here. A sender's nearest 32 recipients still get every update, about 53 ms apart. The rest get one per classic interval, about 210 ms apart. The average over all pairs is therefore 81 ms instead of 27 ms, still below the 109 ms of the classic cadence. Other caps, one run each:

| Cap | Frames out per s | Game bytes out per s | Age in view | Zone |
|---|---|---|---|---|
| 16 | 81,300 | 25.8 MB | 86 ms | 9.4%* |
| 32 | 81,500 | 27.7 MB | 81 ms | 8.2% |
| 64 | 85,200 | 31.6 MB | 73 ms | 8.5%* |
| 128 | 105,500 | 39.4 MB | 55 ms | 8.8%* |
| none | 128,600 | 50.0 MB | 27 ms | 8.8% |

\* Single runs at a load average up to 9; only the traffic columns are exact.

Bytes grow with the cap, but frames barely change below 64. A recipient's frame for the tick is sent anyway, and the cap only makes it shorter. 32 keeps most of the saving, and a player rarely follows more ships closely than that. Classic clients are unaffected. With the cap, the classic run of `--compare-rate` sent 901,800 packets a second at 1.89% zone CPU, the same as without it. With every player granted the rate on the original packets, the cap cuts packets out from 2,419,900 to 1,315,600 a second (−46%), at 7.2% zone CPU.

### Sending `POS_EXT` before the tick: measured, not adopted ([#48](https://github.com/subspace-foundation/oss-server/issues/48))

A `POS_EXT` record waits for the tick's flush, up to 10 ms. The original `0x28` and `0x05` leave as soon as the zone has handled the packet. The movement and combat latency audit measured that wait (`zone receives → zone sends`) as 5–6 ms p50 and 13–14 ms p95 for `POS_EXT`, against 0 ms for `0x28`. Two ways of removing it were built and measured. Neither was adopted: **`POS_EXT` stays flushed once per tick**, because both cost more than they gain.

**1. Flush after each inbound batch.** The zone sent every queued record when it had handled a batch of input, as well as at the tick. A zone that is not saturated reads its datagrams about one at a time, so nearly every record went out in a frame of its own. Measured on 2026-12-03 with `--peers 500 --seconds 30 --max-playing 600 --position-ms 200 --spread 4096 --pos-ext --position-rate 2`, the capped crowded arena above, one run each, load average 5–6:

| Flush | Zone | Frames out per s | Position bytes out per s |
|---|---|---|---|
| at the tick (kept) | 8.13% | 81,600 | 27.4 MB |
| after every inbound packet | 10.89% | 1,286,000 (×16) | 43.1 MB |
| after every 8 inbound packets | 8.49% | 442,000 | 32.1 MB |

The transport pays for every frame, and OpenSec for every byte. Its latency was not measured: the cost alone ruled it out. Sixteen times the frames is far more than the 5 ms average wait on movement is worth.

**2. Weapons at once, movement at the tick.** An update carrying a weapon was encoded once and sent at once, one record to a frame per recipient. Movement kept the tick. A client drops a movement record older than one it already holds, so movement queued before a shot and delivered after it was harmless. Same scenario, which fires a bullet on every fifth position, a heavy fight. The zone figures are three interleaved pairs, medians, load average 3.5–4.5. The transport figures come from oss-core's harness at the same traffic: `--position-ms 50 --fanout 128 --batch 20:13:480`, plus `--batch-full 23` for the weapon records, which were 23% of the records. Three runs of 30 s each, medians.

| `POS_EXT` + `position_rate`, cap 32 | Frames out per s | Position bytes out per s | Zone | Transport, VIE | Transport, OpenSec |
|---|---|---|---|---|---|
| at the tick (kept) | 81,700 | 27.4 MB | 8.19% | 2.23% | 8.29% |
| weapons at once | 377,000 (×4.6) | 31.3 MB (+14%) | 8.18% | 2.98% (+0.75 points) | 9.07% (+0.78 points) |

The transport figures are a lower bound. The model packs the extra frames into datagrams with the tick's other traffic (83,500 → 99,000 datagrams a second). A real zone sends what an inbound packet produced once it has handled it, so more of those frames would go in datagrams of their own.

The gain, from the oss-client latency audit harness (`scripts/latency-audit.sh`, `POS_EXT` encoding, one 75 s run of each build), in ms p50/p95/p99:

| Profile | Stage | At the tick | Weapons at once |
|---|---|---|---|
| 0 ms | zone hold, weapon update | 9/11/12 | 0/0/0 |
| 0 ms | weapon: fired → drawn | 24/26/26 | 19/20/34 |
| 100 ms ±20, 1% loss | zone hold, weapon update | 6/14/16 | 0/0/13 |
| 100 ms ±20, 1% loss | weapon: fired → drawn | 133/151/155 | 133/152/166 |

The zone hold is the audit's `zone receives → zone sends`, split by whether the update carried a weapon. A weapon left the zone 6–9 ms sooner at the median. End to end, that showed at 0 ms but not at 100 ms, where the client's frame pickup and its 17 ms jitter buffer absorb a change this size. Each cell is one run of about 250 shots, so the p99s rest on two or three shots each. Those p99s were worse, not better (26 → 34 ms and 155 → 166 ms), and the movement hold at 0 ms moved from 5/7/7 to 7/8/9 with the tick's phase. None of these settles a direction either way.

**Decision.** 4.6 times the frames and at least +0.75 points of transport CPU, for a gain that showed only on a 0 ms link in one run, is not worth it. The code is on the branch of the closed [#51](https://github.com/subspace-foundation/oss-server/pull/51). A gain on the client side, such as a shorter jitter buffer for weapon updates, would have to come first before the zone's few milliseconds could show.

## Against the 20% budget

Measured, not computed, on 2026-11-12. The transport half comes from oss-core's harness run at the fan-outs this harness produces (`--fanout 82`, `210`, `350`), the zone half from this one at the matching `--spread` with `--max-playing 500`. Both halves on the same machine, VIE, 500 players, each figure the median of three runs paired with a control (see [Measuring under load](#measuring-under-load)).

| Arena | Zone | Transport (VIE) | **Whole server** | Fits 20%? |
|---|---|---|---|---|
| whole map, fan-out 82 | 6.7% | 5.3% | **about 12%** | yes |
| half the map, fan-out 210 | 6.4% | 11.6% | **about 18%** | only just |
| a quarter, fan-out 350 | 7.5% | 19.6% | **about 27%** | **no** |

With OpenSec rather than VIE the transport costs 8.5%, 16.0% and 27.5%, giving about 15%, 22% and 35% for the whole server: the budget then fails from half a map onward.

Every figure was taken under two load conditions, 99% busy and 51%, and the two agree to within 2%, so these totals are not artefacts of a shared machine.

**The earlier estimate of ~32% for the transport alone was pessimistic.** It multiplied 1.8M packets/s by the fan-out-30 cost of 178 ns per packet. Measured, per-packet cost *falls* with volume — about 180 ns at fan-out 30, 125 ns at 82, 110 ns at 210 — because clustering packs more packets into each datagram: from fan-out 30 to 82 the packet rate rises 2.7 times while the datagram rate rises 4%. Clustering saturates near 20 packets per datagram, so beyond fan-out 210 the cost per packet stops falling. The real transport figure for a quarter-map arena is 19.6%, not 32% — which is still the whole budget on its own.

**The budget still does not close.** Being wrong about the magnitude does not change the verdict: a crowded arena of 500 players in ships needs about 27% of a core with VIE and about 35% with OpenSec. Half a map sits at about 18%, inside 20% but with less margin than the difference between the two ciphers. Only the uncrowded whole-map case has real margin.

These volumes are what the ASSS relay rules produce. ASSS would send the same packets, so reducing them would mean changing relay behaviour, for example a smaller radar share in crowded arenas. That is a design decision, not an optimisation.

Two things that would move the number before any such decision, both located but not acted on here:

- ~~**The transport allocates on the hot path at these volumes**~~ — **both halves have since been measured and fixed, and the "part of the 20% is that allocation traffic" guess was wrong.** oss-core cut the transport from 28,348 allocations/s at fan-out 350 to 189/s (`CONN_REFILL`, not the shared pool everyone suspected) and measured no CPU change outside the noise. The zone half is below under [Allocations](#allocations): 75,045/s to 2,071/s, again with the CPU change inside the run-to-run spread. **The 20% budget verdict above is unchanged by either fix.**
- **Tick headroom is fine; an earlier claim here that it was not was wrong.** Unpaired runs recorded a 9.9 ms tick and a single 10.9 ms one against a 10 ms budget. On the quieter machine, nine paired runs across all three crowding levels peaked at 1.5–1.7 ms with no tick over 10 ms at all. Those long ticks were the loaded machine descheduling the harness, not zone work. The longest tick is about a sixth of the budget at 500 players in ships, with the transport's share still to be added.

## Allocations

The harness counts every allocation made while the zone is running: a thread-local flag is set around `Zone::handle_packet` and around the timer-and-drain part of each tick, and the global allocator counts only what happens inside it. The simulated clients and the harness's own bookkeeping are outside it. `--json` reports `zone_allocs_per_s`, `zone_heap_bytes` and `heap_per_peer`; the table prints the same. This is the same shape as oss-core's transport harness, so the two sets of figures mean the same thing and can be added.

Unlike oss-core's, these counts are **not** exactly deterministic — the zone's own RNG is unseeded, so repeated runs differ by about 0.1% (57,264 / 57,224 / 57,211 for the same arguments). That is far below any difference worth reporting, but a 1% claim would need repeats.

Measured 2026-11-13, 500 players, `--max-playing 500`, 10 s:

| Arena | before | after |
|---|---|---|
| whole map (16384 px) | 57,211 /s | 2,071 /s |
| half the map (8192 px) | 67,443 /s | 2,071 /s |
| a quarter (4096 px) | 75,045 /s | 2,071 /s |
| an eighth (2048 px) | 79,281 /s | 2,071 /s |
| a sixteenth (1024 px) | 80,173 /s | 2,071 /s |

**The zone did not have the transport's defect.** oss-core's was a per-tick demand that scales with fan-out met from a constant-sized reserve, so its rate rose 190-fold from fan-out 30 to 350. The zone's rate rose 1.4-fold across the same crowding while the packets it relayed rose six-fold: it was flat in fan-out and linear in **inbound** packets — about 12 to 15 allocations for every position that arrived, whoever it was relayed to. Halving `--position-ms` doubled it (40,134 / 75,053 / 144,853 at 200, 100 and 50 ms); crowding barely moved it.

Sampled stacks (one allocation in 997) put 92.5% of it in two places, both in `game::relay`, which runs once per position or weapon packet:

- **66.2%** — the three recipient lists, one per position tail, built from nothing for every packet and dropped again. The size histogram is the giveaway: a doubling series 8, 16, 32 ... 512 bytes with monotonically falling counts, which is one `Vec` growing by `push` from empty.
- **26.3%** — `net_cfg` reading four `Net:` settings per packet through a `ConfigFile::get` that built its `Section:Key` lookup string on the heap. `Net:PositionExtraPixels` is 23 characters, and 23-byte allocations were 13.6% of the total on their own.

Both are fixed: the lists and the packet buffer live in a `RelayScratch` taken from the registry for the call and put back emptied, so each keeps the capacity its arena's fan-out has needed, and `ConfigFile::get` builds the key in a stack buffer, falling back to the heap only for keys over 96 bytes. `tests/alloc_free_relay.rs` guards it, and it separates the two: for 4,000 relayed positions through 40 players it counts **47,600** allocations on the parent, **31,600** with only the config fix, **16,000** with only the scratch fix, and **0** with both. The 4.0 per packet the config fix removes is exactly the four `Net:` lookups.

CPU, three interleaved pairs at a quarter-map spread, since allocation counts need no control but CPU does: 7.81 / 7.68 / 7.65% before against 7.69 / 7.08 / 7.14% after. The medians differ by about 5% but the ranges overlap, so **the honest reading is that removing 73,000 allocations a second changed CPU by less than this machine's run-to-run spread** — the same result oss-core got. Heap per player went from 8,908 to 8,910 bytes, so the reuse costs nothing to hold.

What is left, 2,071/s, is almost all the arena-entry path: `send_arena_response` builds a latin1 copy of every name for the player list, so a join into a 500-player arena costs about 500 allocations. The default `--churn-ms 1000` makes one join a second. It scales with joins, not with traffic, which is why the figure is identical at every crowding and every position rate — and it is the reason the number is 2,071 rather than nearly zero.

## Measuring under load

The 2026-11-12 figures were taken on a shared desktop running an unrelated six-thread job (about 5.85 of 8 logical cores) plus two other build-and-test sessions, with the machine reporting 99% busy. That is disclosed rather than hidden because it changes how to read them.

Each measurement was paired with an immediately preceding `oss-net` soak run at its default `--fanout 30`, used as a load probe: that harness is deterministic, so its traffic is fixed and only its timing moves, and its clean value (2.8%) is recorded in oss-core's `docs/performance.md`. The medians above are of three such runs each.

This mattered. In one interleaved sequence a control returned 5.55% against neighbours at 2.92–2.96%, a burst landing inside a single 60-second run — and both claims this session had to withdraw (a zone cost of 7.4–8.3%, and a near-overrunning tick) came from unpaired runs. A single control at the start of a session does not protect a measurement taken twenty minutes later.

The whole set was then repeated after two competing jobs stopped, with the machine at 51% busy instead of 99%. Every figure moved by under 8%, the transport figures by under 2%, and the control itself by 0.03 points. The load does not apply a steady tax to a single-threaded harness; it occasionally swallows a whole run, which is what pairing catches. Memory deserves a glance as well as CPU: this box has 18 GB, and a sibling job earlier in the day reached a 9.8 GB working set, which would contend for bandwidth in a way a CI runner never does.

**Figures to rely on should still come from CI**, where the runner is clean; that is what the `soak` jobs in both repos now produce on every push. The numbers here are good to a few percent — enough to locate the cliff and set a gate, not enough to argue about a point either way.

## What is gated

CI runs `--peers 500 --seconds 30 --max-playing 500 --max-cpu 15 --compare` as the `soak` job (the CPU gate applies to the original, the batched and the `POS_EXT` run): the PRD scenario, with the threshold set from the measured 7.0% (8.3% worst observed under load) plus headroom for a shared CI runner, and still comfortably under the 20% whole-server budget. oss-core gates its half at `--fanout 30` (the old smoke test) and `--fanout 82 --max-cpu 12` (the whole-map case). The crowded case is deliberately left ungated in both repos, because it does not pass; see the table above.

## Reporting, not fixed here

- **The PRD states the budget at 100 Hz** (`SRV-N2`, with the tick rate in `SRV-N1`, which cites decision `D6`). The server ticks at **100 Hz** (`crates/oss-server/src/runtime.rs:190`), which all three repos' `CLAUDE.md` give as SubSpace's timebase, and every figure here is measured there. An earlier draft of the PRD said 60 Hz, which would have made the budget 1.67 times easier; that reading is gone, so the numbers above answer the requirement as it now stands. **Settled, nothing outstanding.**
- **The requirement has had a parity row since 2026-11-12** — zone and transport measured separately by the two soak harnesses, gated in CI by `oss-server` `soak` (`--max-playing 500 --max-cpu 15`) and `oss-core` `soak` (`--fanout 82 --max-cpu 12`), and still `partial` because a crowded arena (fan-out 350) measures about 27%. **It has no entry in the verification plan**, which is the gap that remains.

## Change found by the harness

The first 500-player run measured 15.3% of a core for the zone.

**Cause.** Module data per player and per arena lives in maps keyed by type (`Resources` and `Extensions`), and those maps used Rust's default SipHash. The position relay looks up the recipient's game data for every candidate recipient of every position, about 2.5 million lookups a second at 500 players.

**Fix.** A `TypeId` is already a hash, so the maps now pass it straight through. The zone dropped to 6.8% (163 ns per packet instead of 364) with identical traffic. The change applies to every module's type-keyed data lookups.
