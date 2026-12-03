# Anti-cheat: what the server enforces

Open SubSpace has an open client: anyone can build it, change it and connect. A client
checksum (the "exe checksum" of the original security handshake) proves nothing about a
client whose source is public, so this server does not try to decide which clients may
connect. There is no client allow-list and no plan for one. The server stays
authoritative instead: it decides what each client is told, and it checks what each
client claims against the same physics the client runs.

This page says where that line falls. The details, and every setting, are in the module
documentation of `oss_server::modules::anticheat` (`cargo doc --open`).

## What a client cannot fake

These are decided by the server, whatever the client sends.

| What | How |
|---|---|
| Who sees whom | Positions are relayed only to players whose screen could show them, plus a share of radar updates (`game`). `Misc:MaxViewWidth`/`MaxViewHeight` cap that screen, so a bigger window or a modified client sees no more than the cap. |
| Weapons in no-weapon regions | Stripped before relaying (`game`), so other players never see them. |
| Energy and extra data of others | Appended per recipient by `Misc:SeeEnergy`, `SpecSeeEnergy` and `SpecSeeExtra`. A client that was not sent a value cannot show it. |
| Greens, doors and the prize seed | Sent by the server (`security`); every client in an arena generates the same ones. |
| Flag and ball ownership, scores and points | Kept by the server modules that own them. A kill is reported by the ship that died, so a client can only give away its own death. |
| Ship, frequency and arena changes | Granted by the server, whatever the client asks; spectator locks and frequency rules hold. |
| Lag | Measured by the server from its own clocks and counters (`lagdata`). With `lagaction`, a player who goes `Lag:SpikeToSpec` (default 3000 ms) without sending anything, or is over the ping or loss limits, is moved to spectator mode. That is a lag rule, separate from the anti-cheat score. |

Packs are under the same rule. A client pack's scripts run inside the client and see
only what the client already has: the pack API's game-state functions return copies of
the client's own state (spec page `lua-client-api`). A pack therefore cannot reveal
anything the server did not send, and the server sends nothing extra to clients with
packs. Hidden state stays on the server.

## What a client can fake, and what catches it

A client controls its own ship. It reports its own position, speed, energy, weapons and
status bits, so a modified client can lie about all of them. The `anticheat` module
checks those claims for plausibility, but only when a zone enables it.

- **Off by default.** `[AntiCheat] Enabled = 1` turns it on.
- **Log only when on.** At the default `Action = 0`, a finding is logged and lowers the
  player's trust score; nothing happens to the player. `Action = 1` moves a player whose
  trust falls below `SpecTrust` to spectator mode, and `Action = 2` also kicks below
  `KickTrust`.
- **Cautious by design.** A false auto-spec is worse than a missed cheat. Every check
  allows for latency and jitter, each counts at most once per `Cooldown`, and trust
  recovers by `RecoverPerMinute`.

| Claim | Check |
|---|---|
| Moving faster or further than the ship can, turning too fast, or crossing walls | Motion, with oss-sim's validation between consecutive position packets (`MotionMargin`) |
| More energy than the ship can have after the shots it fired | Energy (`EnergyMargin`) |
| Stealth, cloak, X-radar or antiwarp without having it | Status |
| Firing faster than the ship's fire delays | Fire rate (`FireDelaySlack`) |
| Guns or bombs above the ship's maximum | Weapon level |
| Repels, bursts, decoys, thors or bricks the ship cannot hold | Items |
| A client clock running fast (timer speed hacks) | Clock (`ClockDrift` over `ClockWindow`), plus the motion check's per-packet time budget for short bursts |
| Too many position packets | Flood (`MaxPositionsPerSecond`) |

**What no check can catch.** Anything an honest player could also do. Aim assistance,
reflexes, macros of legal inputs, and a client that draws what it was legitimately sent
differently (for example, louder sounds or a clearer radar) all look like good play.
The only defence the server has there is not sending what a player should not see.

**Lag is not cheating.** Packets that arrive late, in a bunch or out of order after a
lag spike are judged on the client's timestamps, capped by how the client's clock has
been seen to run plus `MotionClockSlack`. Claimed time beyond the server's own clock is
spent from `MotionClockBudget`, which a backlog spends once and a fast clock spends on
every packet. The tests show both sides with the defaults:

- `a_speed_hacked_position_is_logged_when_enabled`: a ship covering three times its top
  speed is found.
- `a_lag_spike_at_default_slacks_is_not_auto_specced`: a ship at top speed whose
  connection stalls for three seconds three times, each backlog arriving at once, is not
  found and keeps flying even with `Action = 1`.

## Checking a packet yourself

The per-packet judgements are public functions in `oss_server::modules::anticheat`.
They hold no state, so another module, a tool replaying a log, or a test can use them.

- `sample(&C2SPosition)` turns a position packet (`0x03`) into oss-sim's `Sample`.
- `fired(&C2SPosition)` says what the packet fired (bullet, bomb or mine, with level), for
  energy accounting.
- `validate_position(limits, map, prev, next, context)` judges two consecutive samples of
  one ship with `oss_sim::check_motion` and returns the verdict and its findings. The
  client's flash bit is cleared first, so it cannot excuse a jump on its own.

The caller supplies the ship's `oss_sim::Limits` (from the arena's settings), the
arena's `MotionMap` and a `Context`. The context says what the server excused (respawns,
warps, repels, refills), the energy spent on shots, and the most ticks the client may
claim between the two packets. The caller also decides what a finding is worth.
