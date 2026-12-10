-- Base duel: two teams, each starting in its own base. A team wins the
-- round when one of its pilots reaches its win point, at the other team's
-- base: being anywhere in it (WinBy touch), or touching the defending
-- team's flag standing at its centre (WinBy flag). With Respawn off, a dead
-- pilot sits out the round in spectator mode, and a team with no pilot left
-- loses it; with Respawn on, the dead come back at their spawn and only the
-- win point decides. When RoundSecs runs out, the round is a draw, or with
-- TimeUp ground the team with a pilot closest to its win point wins it.
-- The first team to WinsNeeded rounds wins the match, and the score starts
-- again.
--
-- A round: both teams need a pilot; a countdown of CountdownSecs puts every
-- pilot at their team's spawn; the round starts (everyone at their spawn
-- again, ships reset); it ends on a win point or an elimination; the result
-- is announced; OverSecs later the next countdown starts.
--
-- Written from the Lua server API (lua-server-api.md) alone. The spawns and
-- win points are `region` settings: a map region the arena's map has (a
-- base, a safe zone, a flag spot from the map editor), or, on a zone that
-- lets an arena's owner draw one (API 0.9.0), the owner's rectangle, which
-- reaches the module as the region "base-duel:SpawnA" and so on. A one-tile
-- rectangle is a win point at those coordinates. The win points default to
-- the other team's spawn as an owner draws it. Either way the module only
-- ever uses the names `settings` gives it.

local S = {
  spawn = { settings.SpawnA, settings.SpawnB },
  goal = { settings.GoalA, settings.GoalB },
  by_flag = settings.WinBy == 'flag',
  freq = { settings.TeamA, settings.TeamB },
  name = { settings.NameA, settings.NameB },
  respawn = settings.Respawn,
  to_win = settings.WinsNeeded,
  round_ms = settings.RoundSecs * 1000,
  ground = settings.TimeUp == 'ground',
  count_ms = settings.CountdownSecs * 1000,
  over_ms = settings.OverSecs * 1000,
}

local STEP_MS = 200
local SPECTATOR = 8 -- the ship number of spectator mode

local function refuse(why)
  error('base-duel: ' .. why)
end

if S.freq[1] == S.freq[2] then
  refuse('TeamA and TeamB are the same frequency, ' .. S.freq[1])
end
if S.spawn[1] == S.spawn[2] then
  refuse('SpawnA and SpawnB are the same region, ' .. S.spawn[1])
end
if S.goal[1] == S.goal[2] then
  refuse('GoalA and GoalB are the same region, ' .. S.goal[1])
end
for i = 1, 2 do
  local key = i == 1 and 'A' or 'B'
  if S.goal[i] == S.spawn[i] then
    refuse('Goal' .. key .. ' is the team\'s own spawn, ' .. S.goal[i])
  end
  for _, r in ipairs({ S.spawn[i], S.goal[i] }) do
    if not map.region(r) then
      refuse('the map has no region ' .. r)
    end
  end
end

-- Each win point's centre, in world pixels: where its flag stands, and
-- what TimeUp ground measures from.
local centre = {}
for i = 1, 2 do
  local b = map.region(S.goal[i])
  centre[i] = { x = (b.left + b.right) // 2, y = (b.top + b.bottom) // 2 }
end

-- With WinBy flag, flag id i - 1 stands at team i's win point, owned by
-- the other team: team i wins by touching it.
if S.by_flag and not flags.take(2) then
  refuse('another module runs this arena\'s flags')
end

local G = {
  phase = 'start', -- then 'waiting', 'countdown', 'playing' or 'over'
  round = 0,
  ends = 0, -- server.now() when the countdown, the round or the pause ends
  wins = { 0, 0 },
  out = {}, -- pid -> { ship, freq }: sitting out the round (Respawn off)
  match_over = false,
}

local function other(t)
  return 3 - t
end

-- The team (1 or 2) a frequency plays for, or nil.
local function side(freq)
  if freq == S.freq[1] then
    return 1
  elseif freq == S.freq[2] then
    return 2
  end
  return nil
end

-- Each team's pilots in play: on its freq, in a ship, not sitting out.
-- Returns two lists of player tables (from server.player, with x and y).
local function pilots()
  local in_play = { {}, {} }
  for _, q in ipairs(server.players()) do
    local t = side(q.freq)
    if t and q.ship ~= SPECTATOR and not G.out[q.pid] then
      local p = server.player(q.pid)
      if p then
        table.insert(in_play[t], p)
      end
    end
  end
  return in_play
end

local function objective(in_play)
  if not S.respawn and (G.phase == 'playing' or G.phase == 'countdown') then
    return S.name[1] .. ' ' .. #in_play[1] .. ' alive, ' .. S.name[2] .. ' ' .. #in_play[2] .. ' alive'
  end
  return 'Base duel: reach the other base, first to ' .. S.to_win
end

local function show(now)
  local in_play = pilots()
  local timer = nil
  if G.phase == 'playing' or G.phase == 'countdown' then
    timer = math.max(0, G.ends - now) / 1000
  end
  hud.state({
    phase = G.phase == 'playing' and 'playing' or G.phase == 'over' and 'over'
      or G.phase == 'countdown' and 'warmup' or 'none',
    round = G.round,
    timer = timer,
    objective = objective(in_play),
    scores = { [S.freq[1]] = G.wins[1], [S.freq[2]] = G.wins[2] },
  })
end

-- Marks each win point on the map, as the defending team's.
local function mark()
  for i = 1, 2 do
    local b = map.region(S.goal[i])
    local r = math.max(b.right - b.left, b.bottom - b.top) // 2
    hud.marker(i - 1, {
      kind = S.by_flag and 'object' or 'zone',
      x = centre[i].x,
      y = centre[i].y,
      freq = S.freq[other(i)],
      radius = S.by_flag and 0 or r,
      state = G.phase == 'playing' and 'idle' or 'returning',
    })
  end
end

-- An arena message, and `banner` (at most 64 bytes, so a short one) for
-- players with a HUD pack. `freq` is the team a banner is about: a round's
-- or a match's winner, so a HUD pack can tell a win from a loss. Other
-- banners have none.
local function tell(text, banner, style, freq)
  server.arena_message(text)
  hud.banner(banner, { style = style or 'info', freq = freq })
end

-- Puts the pilot at a random tile of team t's spawn, ship reset.
local function to_spawn(pid, t)
  local x, y = map.pick(S.spawn[t])
  player.warp(pid, x, y)
  player.reset(pid)
end

local function all_to_spawn()
  local in_play = pilots()
  for t = 1, 2 do
    for _, p in ipairs(in_play[t]) do
      to_spawn(p.pid, t)
    end
  end
end

-- Pilots who sat out the round go back in, in the ship and on the team
-- they had.
local function bring_back()
  for pid, was in pairs(G.out) do
    G.out[pid] = nil
    if server.player(pid) then
      player.set_ship(pid, was.ship)
      player.set_freq(pid, was.freq)
    end
  end
end

local function place_flags()
  if not S.by_flag then
    return
  end
  for i = 1, 2 do
    flags.place(i - 1, centre[i].x, centre[i].y, S.freq[other(i)])
  end
end

local function lift_flags()
  if not S.by_flag then
    return
  end
  for i = 1, 2 do
    flags.remove(i - 1)
  end
end

local function wait_for_teams(now)
  G.phase = 'waiting'
  show(now)
  mark()
end

-- Starts the countdown if both teams have a pilot, else waits.
local function countdown(now)
  local in_play = pilots()
  if #in_play[1] == 0 or #in_play[2] == 0 then
    if G.phase == 'over' then
      tell('Base duel: waiting for a pilot on each team (freq ' .. S.freq[1] .. ' and ' .. S.freq[2] .. ').',
        'Waiting for both teams')
    end
    if G.phase ~= 'waiting' then
      wait_for_teams(now)
    end
    return
  end
  if G.match_over then
    G.match_over = false
    G.wins = { 0, 0 }
  end
  G.round = G.round + 1
  G.phase = 'countdown'
  G.ends = now + S.count_ms
  all_to_spawn()
  local secs = S.count_ms // 1000
  tell('Round ' .. G.round .. ' starts in ' .. secs .. 's: ' .. S.name[1] .. ' ' .. G.wins[1] .. ', '
    .. S.name[2] .. ' ' .. G.wins[2] .. '.', 'Round ' .. G.round .. ' in ' .. secs .. 's')
  show(now)
  mark()
end

local function start(now)
  G.phase = 'playing'
  G.ends = now + S.round_ms
  all_to_spawn()
  place_flags()
  local how = S.respawn and 'reach the other base' or 'reach the other base or wipe out the other team'
  tell('Round ' .. G.round .. ': go! ' .. how .. '.', 'Round ' .. G.round .. ': go!', 'alert')
  show(now)
  mark()
end

-- Ends the round: `winner` (1 or 2) or nil for a draw, and why.
local function end_round(winner, why, now)
  G.phase = 'over'
  G.ends = now + S.over_ms
  lift_flags()
  bring_back()
  if winner then
    G.wins[winner] = G.wins[winner] + 1
    hud.point(S.freq[winner], 1)
    tell(S.name[winner] .. ' wins round ' .. G.round .. ' (' .. why .. '): ' .. S.name[1] .. ' '
      .. G.wins[1] .. ', ' .. S.name[2] .. ' ' .. G.wins[2] .. '.', S.name[winner] .. ' wins round ' .. G.round,
      'win', S.freq[winner])
    if G.wins[winner] >= S.to_win then
      G.match_over = true
      tell(S.name[winner] .. ' wins the match, ' .. G.wins[winner] .. ' to ' .. G.wins[other(winner)] .. '.',
        S.name[winner] .. ' wins the match', 'win', S.freq[winner])
    end
  else
    tell('Round ' .. G.round .. ' is a draw (' .. why .. ').', 'Round ' .. G.round .. ' is a draw')
  end
  show(now)
  mark()
end

-- A pilot of team t in play, with a position.
local function playing(p, t)
  return p and p.alive and side(p.freq) == t and not G.out[p.pid] and p.x ~= nil and p.y ~= nil
end

-- Whether pilot p of team t has reached its win point by touch.
local function at_goal(p, t)
  return not S.by_flag and playing(p, t) and map.contains(S.goal[t], p.x, p.y)
end

local function reached(p, t, now)
  end_round(t, p.name .. ' reached ' .. S.name[other(t)] .. '\'s base', now)
end

-- With Respawn off, a team with no pilot left in play loses the round.
local function eliminated(now)
  if S.respawn or G.phase ~= 'playing' then
    return false
  end
  local in_play = pilots()
  local a, b = #in_play[1] == 0, #in_play[2] == 0
  if a and b then
    end_round(nil, 'both teams are out', now)
  elseif a then
    end_round(2, S.name[1] .. ' is wiped out', now)
  elseif b then
    end_round(1, S.name[2] .. ' is wiped out', now)
  else
    return false
  end
  return true
end

local function time_up(now)
  if not S.ground then
    end_round(nil, 'time is up', now)
    return
  end
  -- the team with a pilot closest to its win point holds more of the map
  local best = {}
  local in_play = pilots()
  for t = 1, 2 do
    for _, p in ipairs(in_play[t]) do
      if playing(p, t) then
        local dx, dy = p.x - centre[t].x, p.y - centre[t].y
        local d = dx * dx + dy * dy
        if not best[t] or d < best[t] then
          best[t] = d
        end
      end
    end
  end
  if best[1] and (not best[2] or best[1] < best[2]) then
    end_round(1, 'time is up, ' .. S.name[1] .. ' got closest', now)
  elseif best[2] and (not best[1] or best[2] < best[1]) then
    end_round(2, 'time is up, ' .. S.name[2] .. ' got closest', now)
  else
    end_round(nil, 'time is up', now)
  end
end

local function step()
  local now = server.now()
  if G.phase == 'waiting' then
    countdown(now)
    return
  end
  if G.phase == 'over' then
    if now >= G.ends then
      countdown(now)
    end
    return
  end
  if G.phase == 'countdown' then
    if now >= G.ends then
      start(now)
    else
      show(now)
    end
    return
  end
  -- playing
  local in_play = pilots()
  for t = 1, 2 do
    for _, p in ipairs(in_play[t]) do
      if at_goal(p, t) then
        reached(p, t, now)
        return
      end
    end
  end
  if eliminated(now) then
    return
  end
  if now >= G.ends then
    time_up(now)
    return
  end
  show(now)
end

on('region.enter', function(q, region)
  local t = side(q.freq)
  if G.phase ~= 'playing' or not t or region ~= S.goal[t] then
    return
  end
  local p = server.player(q.pid)
  if at_goal(p, t) then
    reached(p, t, server.now())
  end
end)

-- WinBy flag: only the attacking team touches a flag, and touching it wins
-- the round; nobody picks one up.
on('flag.touch', function(q, f)
  local t = side(q.freq)
  local p = server.player(q.pid)
  if G.phase == 'playing' and t and f.id == t - 1 and playing(p, t) then
    end_round(t, p.name .. ' touched ' .. S.name[other(t)] .. '\'s flag', server.now())
  end
  return false
end)

on('player.kill', function(killer, killed)
  local t = side(killed.freq)
  if S.respawn or G.phase ~= 'playing' or not t then
    return
  end
  G.out[killed.pid] = { ship = killed.ship, freq = killed.freq }
  server.message(killed.pid, 'You are out until the round ends.')
  local now = server.now()
  if not eliminated(now) then
    show(now)
  end
end)

-- Back in a ship: at their spawn, or, sitting out, back to spectating.
on('player.spawn', function(q)
  local t = side(q.freq)
  if not t then
    return
  end
  if G.out[q.pid] then
    player.set_ship(q.pid, SPECTATOR)
  elseif G.phase == 'playing' or G.phase == 'countdown' then
    to_spawn(q.pid, t)
  end
end)

on('player.leave', function(q)
  G.out[q.pid] = nil
end)

on('player.enter', function(q)
  server.message(q.pid, 'Base duel: ' .. S.name[1] .. ' (freq ' .. S.freq[1] .. ') against ' .. S.name[2]
    .. ' (freq ' .. S.freq[2] .. '). Reach the other team\'s base to win the round. ?baseduel for the score.')
end)

command.add('baseduel', 'The base duel score', function(q)
  local now = server.now()
  local in_play = pilots()
  local secs = math.max(0, G.ends - now) // 1000
  local state
  if G.phase == 'playing' then
    state = string.format('%d:%02d left', secs // 60, secs % 60)
  elseif G.phase == 'countdown' then
    state = 'starting in ' .. secs .. 's'
  elseif G.phase == 'over' then
    state = 'round over'
  else
    state = 'waiting for both teams'
  end
  local alive = ''
  if not S.respawn and G.phase == 'playing' then
    alive = string.format(' (%d and %d alive)', #in_play[1], #in_play[2])
  end
  server.message(q.pid, string.format('Round %d: %s %d, %s %d, first to %d%s; %s', G.round, S.name[1], G.wins[1],
    S.name[2], G.wins[2], S.to_win, alive, state))
end)

on('module.unload', function()
  bring_back()
end)

countdown(server.now())
timer.every(STEP_MS, step)
