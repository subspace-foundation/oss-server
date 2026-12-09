-- escort: attackers escort a beacon along a route through checkpoints;
-- defenders hold it off until the clock runs out. See README.md for the
-- rules and module.toml for the settings.
--
-- The server decides everything here. Players with the HUD pack see the
-- beacon on the map, a progress bar with the checkpoints, the clock and
-- banners; every announcement also goes out as an arena message, with a
-- sound, so players without it can follow.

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
  checkpoint_points = settings.CheckpointPoints,
  win_points = settings.WinPoints,
  sound_checkpoint = settings.SoundCheckpoint,
  sound_alert = settings.SoundAlert,
  sound_win = settings.SoundWin,
}

-- how often the beacon moves
local STEP_MS = 100
-- the HUD marker that is the beacon; the checkpoints follow it
local BEACON = 0
local SPECTATOR = 8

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
-- the end of the route is the last checkpoint; the HUD track shows at most
-- 16, so a 16th before it gives way to it
if #marks == 16 then
  marks[16] = nil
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
  phase = 'setup', -- setup, playing, overtime, over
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

local OBJECTIVE = {
  setup = 'Take your positions',
  playing = 'Escort the beacon to the end of the route',
  overtime = 'Overtime: keep an attacker at the beacon',
  over = 'Round over',
}

local function show(now)
  local scores = {}
  scores[S.team_a] = G.wins[S.team_a] or 0
  scores[S.team_b] = G.wins[S.team_b] or 0
  local phase = ({ setup = 'warmup', playing = 'playing', overtime = 'playing', over = 'over' })[G.phase]
  hud.state({
    phase = phase,
    round = G.round,
    timer = G.phase ~= 'overtime' and left_ms(now) / 1000 or nil,
    running = G.phase ~= 'over',
    objective = OBJECTIVE[G.phase],
    scores = scores,
  })
end

local function show_beacon()
  local x, y = point_at(G.d)
  hud.marker(BEACON, { kind = 'object', x = x, y = y, freq = G.attack, state = G.state, radius = S.radius })
  local stops = {}
  for i, d in ipairs(marks) do
    stops[i] = d / length
  end
  hud.track({
    progress = G.d / length,
    stops = stops,
    reached = G.reached,
    pushers = G.pushers,
    freq = G.attack,
    state = G.state,
  })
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

local function spawn(pid, freq)
  local stage = stage_of(freq)
  if not stage then
    return
  end
  local x, y = map.pick(stage[math.random(#stage)])
  if x then
    player.warp(pid, x, y)
  end
end

-- Players in ships on the two teams, and how many of each side are at the
-- beacon.
local function at_beacon()
  local bx, by = point_at(G.d)
  local r2 = S.radius * S.radius
  local attackers, defenders = {}, 0
  for _, p in ipairs(server.players()) do
    if p.ship ~= SPECTATOR then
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

local function end_round(winner, why, now)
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
  if G.round > 1 and S.swap then
    G.attack, G.defend = G.defend, G.attack
  end
  G.phase = 'setup'
  G.phase_ends = now + S.setup_ms
  G.d, G.reached, G.state, G.pushers = 0, 0, 'idle', 0
  G.last_attacker = now
  for _, freq in ipairs({ G.attack, G.defend }) do
    for _, pid in ipairs(in_ships(freq)) do
      player.reset(pid)
      spawn(pid, freq)
    end
  end
  tell('Round ' .. G.round .. ': ' .. team(G.attack) .. ' escorts the beacon, ' .. team(G.defend) .. ' holds it off',
    S.sound_alert)
  show(now)
  show_beacon()
  show_checkpoints()
end

local function checkpoint(attackers, now)
  G.reached = G.reached + 1
  for _, pid in ipairs(attackers) do
    if S.checkpoint_points > 0 then
      score.add(pid, S.checkpoint_points)
    end
  end
  show_checkpoints()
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

local function step()
  local now = server.now()
  local dt = (now - G.last_step) / 1000
  G.last_step = now
  if G.phase == 'setup' then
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
      new_round(now)
    end
    return
  end

  local attackers, defenders = at_beacon()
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
  if G.state ~= was then
    if G.state == 'contested' then
      tell('The beacon is held!', S.sound_alert, 'alert', G.defend)
    elseif G.state == 'returning' then
      tell('The beacon is going back', S.sound_alert, 'alert', G.defend)
    end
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
  if G.phase ~= 'over' then
    spawn(p.pid, p.freq)
  end
end)

on('player.enter', function(p)
  server.message(p.pid, 'Escort: ' .. team(G.attack) .. ' escorts the beacon along the route, '
    .. team(G.defend) .. ' holds it off. ?escort for the state of play.')
end)

command.add('escort', 'The state of the Escort round', function(p)
  local now = server.now()
  local pct = math.floor(G.d / length * 100)
  local clock = G.phase == 'overtime' and 'overtime' or (clock_text(left_ms(now)) .. ' left')
  server.message(p.pid, string.format('Round %d (%s): %s attacks, checkpoint %d of %d, %d%% along, %s',
    G.round, G.phase, team(G.attack), G.reached, #marks, pct, clock))
end)

-- for staff: grant cmd_escortrestart in groupdef.conf
command.add('escortrestart', 'Restarts the Escort round', function(p)
  G.round = G.round - 1
  if S.swap and G.round >= 1 then
    -- restarting keeps the sides as they were
    G.attack, G.defend = G.defend, G.attack
  end
  new_round(server.now())
end)

new_round(server.now())
timer.every(STEP_MS, step)
