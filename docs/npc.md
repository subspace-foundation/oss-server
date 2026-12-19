# NPCs on the wire: positions and hit tests

The `npc` module runs each arena's NPC engine (`oss-npc`, npc 0.16.0) and
shows every NPC to players as fake players. This page covers what players see
of an NPC's motion and how their shots at it are tested. The module docs in
`crates/oss-server/src/modules/npc/` have the rest.

## Flight

NPCs fly as ships by default: they turn, accelerate and brake with their
ship's settings in the arena (`InitialRotation`, `MaximumRotation`,
`InitialThrust`, `MaximumThrust`, `InitialSpeed`, `MaximumSpeed`), capped by
their own `stats.turn` and `stats.speed`. The server reads them from the
arena's client settings when it builds the world, and an NPC reads its ship's
when it spawns. A setting the arena leaves at 0 takes the engine's default,
so an NPC in a ship the arena does not set up still flies. NPCs with
`flight = "drone"` move instantly, as before 0.16.0.

## Positions

Every tick the module reads each living NPC's motion from the engine
(`World::motion`): its position, its velocity for that tick and its facing.
A position packet carries exactly those, with velocity in the classic unit
(pixels per 10 seconds, which is the engine's milli-pixels a tick). A drone
has no velocity of its own, so its packet carries its movement over the
tick.

A packet goes out **at once** whenever a client could not extrapolate the NPC
from the last one: it stopped (velocity 0), started, spawned or warped.
Otherwise packets go out at most at the arena's `[Npc] PositionHz` and the
NPC's own `stats.position_hz`. Clients extrapolate between packets with the
velocity sent, so a stop arrives as a stop instead of the NPC sliding on and
snapping back.

A new facing or direction of travel also goes out early, but at most once
every 4 ticks (`TURN_GAP`), counted from the last packet: a change held back
goes out as soon as the gap is over. An NPC turning or jittering every tick
then sends at most 25 positions a second, not 100, and what players see of
its facing is never more than 40 ms behind the engine's. The floor is in
time rather than in size of turn (sending only turns of two or more steps)
because shots leave the nose: a drawn nose a step or more off would show
shots leaving the side.

A dead NPC sends nothing. The engine keeps its last velocity, so the module
checks `alive` before it sends, and its fakes leave with the death.

## Hit tests

A player's shot near a living NPC is recreated on the server in a copy of the
arena. The module allows for the shooter's latency the way clients do for
each other's shots: the shot is flown on by its packet's age (the zone's time
less the packet's timestamp, at most one second), so it is where it is on the
shooter's screen now. It is then tested against where the engine has the
NPCs on this tick, which is where clients draw them, because positions carry
the engine's own velocity and every stop and turn goes out at once. A shot
aimed at a moving NPC as the shooter saw it hits.

The alternative, rewinding NPCs to where the shooter last saw them, would
test against a picture clients have already moved past by extrapolating, and
would let a slow connection hit NPCs that everyone else saw had left.
