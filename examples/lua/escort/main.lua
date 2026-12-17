-- escort: attackers escort a beacon along a route through checkpoints;
-- defenders hold it off until the clock runs out. See README.md for the
-- rules and module.toml for the settings.
--
-- The server decides everything here. Players with the HUD pack see the
-- beacon on the map, a progress bar with the checkpoints, the clock and
-- banners; every announcement also goes out as an arena message, with a
-- sound, so players without it can follow, and the beacon stands on the
-- map as a flag no one can pick up (CartAsFlag).

local S = {
  route = settings.Route,
  checkpoints = settings.Checkpoints,
  attacker_spawns = settings.AttackerSpawns,
  attacker_advance = settings.AttackerAdvance,
  defender_spawns = settings.DefenderSpawns,
  team_a = settings.TeamA,
  team_b = settings.TeamB,
  swap = settings.SwapSides,
  setup_ms = settings.SetupSecs * 1000,
  round_ms = settings.RoundSecs * 1000,
  checkpoint_ms = settings.CheckpointSecs * 1000,
  overtime = settings.Overtime,
  grace_ms = settings.OvertimeGraceSecs * 1000,
  over_ms = settings.OverSecs * 1000,
  radius = settings.PushRadius,
  speed = settings.Speed,
  bonus = settings.PusherBonus,
  max_pushers = settings.MaxPushers,
  rollback_ms = settings.RollbackDelaySecs * 1000,
  rollback_speed = settings.RollbackSpeed,
  cart_as_flag = settings.CartAsFlag,
  checkpoint_points = settings.CheckpointPoints,
  win_points = settings.WinPoints,
  sound_checkpoint = settings.SoundCheckpoint,
  sound_alert = settings.SoundAlert,
  sound_win = settings.SoundWin,
  match_type = settings.MatchType,
}

-- how often the beacon moves
local STEP_MS = 100
-- the HUD marker that is the beacon; the checkpoints follow it
local BEACON = 0
local SPECTATOR = 8
-- the checkpoints are HUD markers 1 to 15 (16 markers in all), so at most 15
-- of them, the end of the route included
local MAX_MARKS = 15
-- how often the beacon's flag moves to where the beacon is (CartAsFlag)
local FLAG_MS = 1000
-- the flag that is the beacon
local FLAG = 0
-- an alert (held, going back) is said at most once in this time
local ALERT_MS = 5000
-- the players a round start resets and warps each step: two actions each,
-- 60 a second, leaving room in the 100 a second a module may take for the
-- HUD and for respawns; one the quota refuses is tried again next step
local RESETS_PER_STEP = 3

-- ---- the route ---------------------------------------------------------

-- distance along the route to each of its points
local along = { 0 }
for i = 2, #S.route do
  local a, b = S.route[i - 1], S.route[i]
  along[i] = along[i - 1] + math.sqrt((b.x - a.x) ^ 2 + (b.y - a.y) ^ 2)
end
local length = along[#along]

-- distance to each checkpoint, in order, before the end of the route
local marks = {}
for _, stop in ipairs(S.checkpoints) do
  local d = along[stop + 1]
  if d > 0 and d < length and (#marks == 0 or d > marks[#marks]) then
    marks[#marks + 1] = d
  end
end
-- the end of the route is the last checkpoint; checkpoints past the
-- markers there are give way to it
while #marks >= MAX_MARKS do
  marks[#marks] = nil
end
marks[#marks + 1] = length

-- the point `d` along the route, in whole pixels
local function point_at(d)
  for i = 2, #along do
    if d <= along[i] or i == #along then
      local seg = along[i] - along[i - 1]
      local t = seg > 0 and (d - along[i - 1]) / seg or 0
      local a, b = S.route[i - 1], S.route[i]
      return math.floor(a.x + (b.x - a.x) * t + 0.5), math.floor(a.y + (b.y - a.y) * t + 0.5)
    end
  end
  return S.route[1].x, S.route[1].y
end

-- ---- the game ----------------------------------------------------------

local G = {
  round = 0,
  phase = 'setup', -- setup, playing, overtime, over; waiting between matches
  match = nil, -- with matchmaking, the match this round is played for
  finish = nil, -- the match's result, until mm.finish takes it: { winner, reason }
  attack = S.team_a,
  defend = S.team_b,
  wins = {},
  d = 0, -- how far along
  reached = 0, -- checkpoints reached, the end of the route included
  state = 'idle', -- the beacon's: idle, moving, contested, returning
  pushers = 0,
  phase_ends = 0, -- server.now() when setup, the clock or the pause ends
  last_attacker = 0, -- server.now() an attacker was last at the beacon
  last_step = server.now(),
  paused = false, -- a side has no one in a ship: everything waits
  alerted = {}, -- state -> server.now() it was last announced
  queue = {}, -- players still to reset and warp for the round's start
  warped = {}, -- pid -> server.now() it was last warped
}

local function team(freq)
  return 'Team ' .. freq
end

local function tell(text, sound, style, freq)
  server.arena_message(text, sound)
  hud.banner(text, { style = style or 'info', freq = freq })
end

local function left_ms(now)
  return math.max(0, G.phase_ends - now)
end

local function clock_text(ms)
  local s = math.ceil(ms / 1000)
  return string.format('%d:%02d', s // 60, s % 60)
end

-- whether Escort plays matches for matchmaking (set below)
local matched = false

local OBJECTIVE = {
  waiting = 'Waiting for a match',
  setup = 'Take your positions',
  playing = 'Escort the beacon to the end of the route',
  overtime = 'Overtime: keep an attacker at the beacon',
  over = 'Round over',
}

local function show(now)
  -- the two sides playing now: the settings' teams, or a match's
  local scores = {}
  scores[G.attack] = G.wins[G.attack] or 0
  scores[G.defend] = G.wins[G.defend] or 0
  local phase = ({ waiting = 'warmup', setup = 'warmup', playing = 'playing', overtime = 'playing',
    over = 'over' })[G.phase]
  hud.state({
    phase = phase,
    round = G.round,
    timer = G.phase ~= 'overtime' and left_ms(now) / 1000 or nil,
    running = G.phase ~= 'over' and G.phase ~= 'waiting' and not G.paused,
    objective = OBJECTIVE[G.phase],
    scores = scores,
  })
end

-- the checkpoints as the HUD track's stops
local STOPS = {}
for i, d in ipairs(marks) do
  STOPS[i] = d / length
end

-- what the beacon's marker and track last showed
local shown = {}

-- Shows the beacon and the track, if anything on them changed.
local function show_beacon()
  local x, y = point_at(G.d)
  if x == shown.x and y == shown.y and G.state == shown.state and G.pushers == shown.pushers
      and G.reached == shown.reached and G.attack == shown.attack then
    return
  end
  shown = { x = x, y = y, state = G.state, pushers = G.pushers, reached = G.reached, attack = G.attack }
  hud.marker(BEACON, { kind = 'object', x = x, y = y, freq = G.attack, state = G.state, radius = S.radius })
  hud.track({
    progress = G.d / length,
    stops = STOPS,
    reached = G.reached,
    pushers = G.pushers,
    freq = G.attack,
    state = G.state,
  })
end

-- The beacon as a flag, for players without the HUD pack: the module takes
-- one of the arena's flags and moves it with the beacon, about once a second,
-- in the attackers' colour. No one can pick it up (flag.touch below). If
-- another module runs the arena's flags, there is no flag.
local flag = S.cart_as_flag and flags.take(1)
if S.cart_as_flag and not flag then
  print('escort: another module runs the flags; the beacon is shown without one')
end
-- where the flag was last put, and when
local flag_at = {}

-- Moves the flag to the beacon, if it has moved and the last move was a
-- second ago (`force`: now, as at a round's start). Between matches there
-- is no beacon, and no flag.
local function show_flag(now, force)
  if not flag then
    return
  end
  if G.phase == 'waiting' then
    if flag_at.tx and flags.remove(FLAG) then
      flag_at = {}
    end
    return
  end
  local x, y = point_at(G.d)
  -- a flag stands on a tile
  local tx, ty = x // 16, y // 16
  if tx == flag_at.tx and ty == flag_at.ty and G.attack == flag_at.freq then
    return
  end
  if not force and flag_at.t and now - flag_at.t < FLAG_MS then
    return
  end
  -- one the action quota refuses is tried again next step
  if flags.place(FLAG, x, y, G.attack) then
    flag_at = { tx = tx, ty = ty, freq = G.attack, t = now }
  end
end

if flag then
  on('flag.touch', function()
    return false
  end)
end

local function show_checkpoints()
  for i = 1, #marks do
    local x, y = point_at(marks[i])
    if i > G.reached then
      hud.marker(BEACON + i, { kind = 'waypoint', x = x, y = y, freq = G.attack })
    else
      hud.marker(BEACON + i, nil)
    end
  end
end

-- The spawn stage for a side: attackers move on every `attacker_advance`
-- checkpoints, defenders at every checkpoint; neither past its last stage.
local function stage_of(freq)
  if freq == G.attack then
    local n = S.attacker_advance > 0 and G.reached // S.attacker_advance or 0
    return S.attacker_spawns[math.min(#S.attacker_spawns, n + 1)]
  elseif freq == G.defend then
    return S.defender_spawns[math.min(#S.defender_spawns, G.reached + 1)]
  end
end

-- Warps a player to their side's spawn: `false` only if the action quota
-- refused it.
local function spawn(pid, freq)
  local stage = stage_of(freq)
  if not stage then
    return true
  end
  -- one warp a moment: a ship change from spectator mode also spawns
  local now = server.now()
  if G.warped[pid] == now then
    return true
  end
  local x, y = map.pick(stage[math.random(#stage)])
  if not x then
    return true
  end
  if not player.warp(pid, x, y) then
    return false
  end
  G.warped[pid] = now
  return true
end

-- Resets and warps the next few players the round's start queued. A player
-- stays at the head of the queue until both went through, so one the quota
-- refuses is tried again next step, and none is done twice.
local function drain()
  local done = 0
  while done < RESETS_PER_STEP and #G.queue > 0 do
    local q = G.queue[1]
    local p = server.player(q.pid)
    if p and p.ship ~= SPECTATOR and p.freq == q.freq then
      if not q.reset then
        if not player.reset(q.pid) then
          return
        end
        q.reset = true
      end
      if not spawn(q.pid, q.freq) then
        return
      end
      done = done + 1
    end
    table.remove(G.queue, 1)
  end
end

-- The attackers at the beacon, and how many defenders are, from the
-- arena's player list `list`. Only the two sides' players in ships are
-- looked up for their positions.
local function at_beacon(list)
  local bx, by = point_at(G.d)
  local r2 = S.radius * S.radius
  local attackers, defenders = {}, 0
  for _, p in ipairs(list) do
    if p.ship ~= SPECTATOR and (p.freq == G.attack or p.freq == G.defend) then
      local q = server.player(p.pid)
      if q and q.alive and (q.x - bx) ^ 2 + (q.y - by) ^ 2 <= r2 then
        if q.freq == G.attack then
          attackers[#attackers + 1] = q.pid
        elseif q.freq == G.defend then
          defenders = defenders + 1
        end
      end
    end
  end
  return attackers, defenders
end

local function in_ships(freq)
  local out = {}
  for _, p in ipairs(server.players()) do
    if p.ship ~= SPECTATOR and p.freq == freq then
      out[#out + 1] = p.pid
    end
  end
  return out
end

-- Ends the match with its result, first thing, while the action quota has
-- room: a call it refuses (it returns false) is tried again each step until
-- one takes it, so no player is left in a match that has no round.
local function finish_match()
  if not G.finish then
    return
  end
  if mm.finish(G.match, G.finish.winner, G.finish.reason) then
    G.match, G.finish = nil, nil
  end
end

local function end_round(winner, why, now, reason)
  if G.match then
    -- the round is the match: matchmaking rates it and frees the players
    G.finish = { winner = winner, reason = reason or 'decided' }
    finish_match()
  end
  G.phase = 'over'
  G.phase_ends = now + S.over_ms
  G.state = 'idle'
  G.wins[winner] = (G.wins[winner] or 0) + 1
  hud.point(winner, 1)
  for _, pid in ipairs(in_ships(winner)) do
    if S.win_points > 0 then
      score.add(pid, S.win_points)
    end
  end
  tell(team(winner) .. ' wins round ' .. G.round .. ': ' .. why, S.sound_win, 'win', winner)
  show(now)
  show_beacon()
end

local function new_round(now)
  G.round = G.round + 1
  if G.round > 1 and S.swap and not matched then
    G.attack, G.defend = G.defend, G.attack
  end
  G.phase = 'setup'
  G.phase_ends = now + S.setup_ms
  G.d, G.reached, G.state, G.pushers = 0, 0, 'idle', 0
  G.last_attacker = now
  G.alerted = {}
  G.queue = {}
  for _, freq in ipairs({ G.attack, G.defend }) do
    for _, pid in ipairs(in_ships(freq)) do
      G.queue[#G.queue + 1] = { pid = pid, freq = freq }
    end
  end
  drain()
  tell('Round ' .. G.round .. ': ' .. team(G.attack) .. ' escorts the beacon, ' .. team(G.defend) .. ' holds it off',
    S.sound_alert)
  show(now)
  show_beacon()
  show_checkpoints()
  show_flag(now, true)
end

local function checkpoint(attackers, now)
  G.reached = G.reached + 1
  for _, pid in ipairs(attackers) do
    if S.checkpoint_points > 0 then
      score.add(pid, S.checkpoint_points)
    end
  end
  show_checkpoints()
  if G.match then
    mm.score(G.match, G.attack, G.reached)
  end
  if G.reached == #marks then
    end_round(G.attack, 'the beacon is through', now)
    return
  end
  G.phase_ends = math.max(G.phase_ends, now) + S.checkpoint_ms
  if G.phase == 'overtime' then
    G.phase = 'playing'
  end
  tell('Checkpoint ' .. G.reached .. ' of ' .. #marks .. ' reached: +' .. S.checkpoint_ms // 1000 .. ' s',
    S.sound_checkpoint, 'info', G.attack)
  show(now)
end

-- Whether a side has no one in a ship. While one hasn't, the round waits:
-- its clock stops, the beacon stays put, and no one wins.
local function pause(now, dt, list)
  local attack, defend = false, false
  for _, p in ipairs(list) do
    if p.ship ~= SPECTATOR then
      attack = attack or p.freq == G.attack
      defend = defend or p.freq == G.defend
    end
  end
  local empty = not (attack and defend)
  if empty ~= G.paused then
    G.paused = empty
    if empty then
      G.state, G.pushers = 'idle', 0
      server.arena_message('Escort waits for players on both teams')
    else
      server.arena_message('Both teams are here: play on')
    end
    show(now)
    show_beacon()
  end
  if G.paused then
    G.phase_ends = G.phase_ends + dt * 1000
    G.last_attacker = G.last_attacker + dt * 1000
  end
  return G.paused
end

local function step()
  local now = server.now()
  local dt = (now - G.last_step) / 1000
  G.last_step = now
  if G.finish then
    finish_match()
  end
  drain()
  show_flag(now)
  if G.phase == 'waiting' then
    return
  end
  -- one player list a step, for everything below
  local list = server.players()
  if pause(now, dt, list) then
    return
  end
  if G.phase == 'setup' then
    -- the setup lasts until everyone is at their spawn
    if #G.queue > 0 then
      G.phase_ends = math.max(G.phase_ends, now + STEP_MS)
    end
    if now >= G.phase_ends then
      G.phase = 'playing'
      G.phase_ends = now + S.round_ms
      G.last_attacker = now
      tell('Go! ' .. clock_text(S.round_ms) .. ' to the first checkpoint', S.sound_alert)
      show(now)
    end
    return
  elseif G.phase == 'over' then
    if now >= G.phase_ends then
      if matched then
        G.phase = 'waiting'
        show(now)
      else
        new_round(now)
      end
    end
    return
  end

  local attackers, defenders = at_beacon(list)
  local was = G.state
  G.pushers = math.min(#attackers, 255)
  if #attackers > 0 then
    G.last_attacker = now
  end
  if #attackers > 0 and defenders > 0 then
    G.state = 'contested'
  elseif #attackers > 0 then
    local n = math.min(#attackers, S.max_pushers)
    G.d = math.min(length, G.d + S.speed * (1 + S.bonus * (n - 1)) * dt)
    G.state = 'moving'
  else
    local floor = G.reached > 0 and marks[G.reached] or 0
    if now - G.last_attacker >= S.rollback_ms and G.d > floor and S.rollback_speed > 0 then
      G.d = math.max(floor, G.d - S.rollback_speed * dt)
      G.state = 'returning'
    else
      G.state = 'idle'
    end
  end
  local alert = ({ contested = 'The beacon is held!', returning = 'The beacon is going back' })[G.state]
  if G.state ~= was and alert and now - (G.alerted[G.state] or -ALERT_MS) >= ALERT_MS then
    G.alerted[G.state] = now
    tell(alert, S.sound_alert, 'alert', G.defend)
  end
  while G.reached < #marks and G.d >= marks[G.reached + 1] do
    checkpoint(attackers, now)
    if G.phase == 'over' then
      return
    end
  end

  if G.phase == 'playing' and now >= G.phase_ends then
    if S.overtime and #attackers > 0 then
      G.phase = 'overtime'
      tell('Overtime!', S.sound_alert, 'alert')
      show(now)
    else
      end_round(G.defend, 'time is up', now)
      return
    end
  elseif G.phase == 'overtime' and now - G.last_attacker >= S.grace_ms then
    end_round(G.defend, 'the beacon is stopped', now)
    return
  end
  show_beacon()
end

on('player.spawn', function(p)
  if G.phase ~= 'over' and G.phase ~= 'waiting' then
    spawn(p.pid, p.freq)
  end
end)

-- a ship or team change in play puts the player at their side's spawn
-- (one from spectator mode comes as player.spawn)
on('player.ship', function(p, old)
  if G.phase ~= 'over' and G.phase ~= 'waiting' and p.ship ~= SPECTATOR and old ~= SPECTATOR then
    spawn(p.pid, p.freq)
  end
end)

on('player.freq', function(p)
  if G.phase ~= 'over' and G.phase ~= 'waiting' and p.ship ~= SPECTATOR then
    spawn(p.pid, p.freq)
  end
end)

on('player.leave', function(p)
  G.warped[p.pid] = nil
end)

on('player.enter', function(p)
  if matched and G.phase == 'waiting' then
    server.message(p.pid, 'Escort: rounds are played as matches. Join the queue for one with ?next.')
    return
  end
  server.message(p.pid, 'Escort: ' .. team(G.attack) .. ' escorts the beacon along the route, '
    .. team(G.defend) .. ' holds it off. ?escort for the state of play.')
end)

command.add('escort', 'The state of the Escort round', function(p)
  local now = server.now()
  local pct = math.floor(G.d / length * 100)
  local clock = G.phase == 'overtime' and 'overtime' or (clock_text(left_ms(now)) .. ' left')
  if G.phase == 'waiting' then
    server.message(p.pid, string.format('Round %d (waiting for a match)', G.round))
    return
  end
  server.message(p.pid, string.format('Round %d (%s): %s attacks, checkpoint %d of %d, %d%% along, %s',
    G.round, G.paused and 'waiting for players' or G.phase, team(G.attack), G.reached, #marks, pct, clock))
end)

-- for staff: grant cmd_escortrestart in groupdef.conf
command.add('escortrestart', 'Restarts the Escort round', function(p)
  if G.phase == 'waiting' then
    server.message(p.pid, 'Escort is waiting for a match')
    return
  end
  if G.phase == 'over' then
    -- the round's win is counted: go on to the next one now
    new_round(server.now())
    return
  end
  G.round = G.round - 1
  if S.swap and G.round >= 1 then
    -- restarting keeps the sides as they were
    G.attack, G.defend = G.defend, G.attack
  end
  new_round(server.now())
end)

-- ---- matchmaking ------------------------------------------------------

-- Each match is one round, on the match's first two teams: the first
-- escorts, the second holds. Matchmaking has put them on their teams and in
-- ships; Escort reports checkpoints as the attackers' score and the round's
-- winner with mm.finish.
local function play_match(m)
  -- an error ends a match at once, as a draw that isn't rated: one Escort
  -- can't play (rather than a round that hands the defenders a win)
  if m.arena ~= server.arena() then
    error('escort: the match is in ' .. m.arena .. ', not here')
  elseif #m.teams ~= 2 then
    error('escort: a match needs two teams, not ' .. #m.teams)
  elseif G.match then
    -- one round at a time
    error('escort: a round is being played here already')
  end
  G.match = m.id
  G.round = 0
  G.attack, G.defend = m.teams[1].freq, m.teams[2].freq
  G.wins = {}
  new_round(server.now())
end

local function match_over(id, winner, reason)
  if id ~= G.match then
    return
  end
  -- the zone ended it (a forfeit, staff), or a result Escort was still
  -- trying to report: the round stops
  G.match, G.finish = nil, nil
  G.phase, G.state = 'waiting', 'idle'
  server.arena_message('Escort match over (' .. reason .. ')')
  show(server.now())
  show_beacon()
end

if mm and S.match_type ~= '' then
  matched = pcall(mm.play, S.match_type, {
    on_start = play_match,
    -- the queue's time limit: the defenders held out
    on_time_up = function(id)
      if id == G.match and not G.finish then
        end_round(G.defend, 'time is up', server.now(), 'time_limit')
      end
    end,
    on_end = match_over,
  })
  if not matched then
    -- another arena plays the type already
    print('escort: match type ' .. S.match_type .. ' is taken; rounds run on their own')
  end
end

if matched then
  G.phase = 'waiting'
  show(server.now())
else
  new_round(server.now())
end
timer.every(STEP_MS, step)
