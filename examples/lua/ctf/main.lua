-- Capture the flag: two teams, a flag each, standing in the team's base.
-- A player picks up the other team's flag by touching it and scores a
-- capture by carrying it into their own base while their own flag is at
-- home. A carrier who dies, changes ship or team, or leaves drops the flag
-- where they were; touching your own dropped flag sends it home, and so
-- does the clock after ReturnSecs. The first team to CapturesToWin wins the
-- round, or the team ahead when RoundSecs runs out (level is a draw); the
-- next round starts after OverSecs.
--
-- Written from the Lua server API (lua-server-api.md) alone. The bases are
-- `region` settings: a map region the arena's map has, or, on a zone that
-- lets an arena's owner draw one (API 0.9.0), the owner's rectangle, which
-- reaches the module as the region "ctf:BaseA" or "ctf:BaseB". Either way
-- the module only ever uses the name `settings` gives it.

local S = {
  base = { settings.BaseA, settings.BaseB },
  freq = { settings.TeamA, settings.TeamB },
  name = { settings.NameA, settings.NameB },
  to_win = settings.CapturesToWin,
  round_ms = settings.RoundSecs * 1000,
  return_ms = settings.ReturnSecs * 1000,
  points = settings.CapturePoints,
  over_ms = settings.OverSecs * 1000,
}

local STEP_MS = 200

if S.freq[1] == S.freq[2] then
  error('ctf: TeamA and TeamB are the same frequency, ' .. S.freq[1])
end
if S.base[1] == S.base[2] then
  error('ctf: BaseA and BaseB are the same region, ' .. S.base[1])
end

-- Each flag's home: the centre of its base's bounding box, in world pixels.
local home = {}
for i = 1, 2 do
  local b = map.region(S.base[i])
  if not b then
    error('ctf: the map has no region ' .. S.base[i])
  end
  home[i] = { x = (b.left + b.right) // 2, y = (b.top + b.bottom) // 2 }
end

if not flags.take(2) then
  error('ctf: another module runs this arena\'s flags')
end

-- Flag id i - 1 is team i's flag.
local G = {
  round = 0,
  phase = 'playing', -- 'playing' or 'over'
  ends = 0, -- server.now() when the round's clock or the pause ends
  caps = { 0, 0 },
  at_home = { true, true },
  returns = {}, -- team -> the timer sending its dropped flag home
}

-- The team (1 or 2) a frequency plays for, or nil.
local function side(freq)
  if freq == S.freq[1] then
    return 1
  elseif freq == S.freq[2] then
    return 2
  end
  return nil
end

local function other(t)
  return 3 - t
end

local function show(now)
  local scores = { [S.freq[1]] = G.caps[1], [S.freq[2]] = G.caps[2] }
  local left = math.max(0, G.ends - now)
  hud.state({
    phase = G.phase,
    round = G.round,
    timer = G.phase == 'playing' and left / 1000 or nil,
    objective = 'Capture the flag: first to ' .. S.to_win,
    scores = scores,
  })
end

local function mark(t)
  local f = flags.list()[t]
  if not f then
    return
  end
  local x, y = f.x, f.y
  local state = 'idle'
  if f.carrier then
    local c = server.player(f.carrier)
    x, y = c and c.x or home[t].x, c and c.y or home[t].y
    state = 'moving'
  elseif not G.at_home[t] then
    state = 'returning'
  end
  hud.marker(t - 1, { kind = 'object', x = x or home[t].x, y = y or home[t].y, freq = S.freq[t], state = state })
end

-- `freq` is the team a banner is about: a round's winner, so a HUD pack can
-- tell a win from a loss. Other banners, a capture's included, have none.
local function tell(text, style, freq)
  server.arena_message(text)
  hud.banner(text, { style = style or 'info', freq = freq })
end

local function stop_return(t)
  if G.returns[t] then
    timer.cancel(G.returns[t])
    G.returns[t] = nil
  end
end

-- Team t's flag goes back to its base.
local function send_home(t)
  stop_return(t)
  flags.place(t - 1, home[t].x, home[t].y, S.freq[t])
  G.at_home[t] = true
  mark(t)
end

local function new_round(now)
  G.round = G.round + 1
  G.phase = 'playing'
  G.ends = now + S.round_ms
  G.caps = { 0, 0 }
  for t = 1, 2 do
    send_home(t)
  end
  tell('Round ' .. G.round .. ': capture the flag, first to ' .. S.to_win .. '.')
  show(now)
end

local function end_round(winner, why, now)
  G.phase = 'over'
  G.ends = now + S.over_ms
  for t = 1, 2 do
    stop_return(t)
    flags.remove(t - 1)
  end
  if winner then
    tell(S.name[winner] .. ' wins round ' .. G.round .. ' (' .. why .. '), '
      .. G.caps[winner] .. ' to ' .. G.caps[other(winner)] .. '.', 'win', S.freq[winner])
  else
    tell('Round ' .. G.round .. ' is a draw (' .. why .. '), ' .. G.caps[1] .. ' to ' .. G.caps[2] .. '.')
  end
  show(now)
end

-- Whether world pixel x, y is in team t's base.
local function in_base(t, x, y)
  return x ~= nil and y ~= nil and map.contains(S.base[t], x, y)
end

-- A carrier of the other team's flag, standing in their own base with
-- their own flag at home, captures it.
local function try_capture(pid, now)
  if G.phase ~= 'playing' then
    return
  end
  local p = server.player(pid)
  if not p or not p.alive then
    return
  end
  local t = side(p.freq)
  if not t or not G.at_home[t] or not in_base(t, p.x, p.y) then
    return
  end
  local theirs = flags.list()[other(t)]
  if not theirs or theirs.carrier ~= pid then
    return
  end
  G.caps[t] = G.caps[t] + 1
  send_home(other(t))
  if S.points > 0 then
    score.add(pid, S.points)
  end
  hud.point(S.freq[t], 1, pid)
  if G.caps[t] >= S.to_win then
    end_round(t, p.name .. ' made the winning capture', now)
    return
  end
  tell(p.name .. ' captured ' .. S.name[other(t)] .. '\'s flag: ' .. S.name[1] .. ' '
    .. G.caps[1] .. ', ' .. S.name[2] .. ' ' .. G.caps[2] .. '.', 'win', nil)
  show(now)
end

local function step()
  local now = server.now()
  if G.phase == 'over' then
    if now >= G.ends then
      new_round(now)
    end
    return
  end
  if now >= G.ends then
    if G.caps[1] > G.caps[2] then
      end_round(1, 'time is up', now)
    elseif G.caps[2] > G.caps[1] then
      end_round(2, 'time is up', now)
    else
      end_round(nil, 'time is up', now)
    end
    return
  end
  for t = 1, 2 do
    local f = flags.list()[t]
    if f and f.carrier then
      try_capture(f.carrier, now)
      if G.phase ~= 'playing' then
        return
      end
    end
    mark(t)
  end
end

-- Only the two teams touch flags, and only in play. Your own flag at home
-- stays; your own dropped flag goes home; the other team's is picked up.
on('flag.touch', function(p, f)
  local t = side(p.freq)
  if G.phase ~= 'playing' or not t then
    return false
  end
  local owner = f.id + 1
  if owner == t then
    if not G.at_home[t] then
      send_home(t)
      tell(p.name .. ' returned ' .. S.name[t] .. '\'s flag.', 'info', nil)
    end
    return false
  end
  return true
end)

on('flag.pickup', function(p, f)
  local owner = f.id + 1
  stop_return(owner)
  G.at_home[owner] = false
  if side(p.freq) == owner then
    -- a kill passes the flags a carrier had to the killer: one of the
    -- flag's own team sends it home
    send_home(owner)
    tell(p.name .. ' returned ' .. S.name[owner] .. '\'s flag.', 'info', nil)
    return
  end
  tell(p.name .. ' has ' .. S.name[owner] .. '\'s flag.', 'alert', nil)
  mark(owner)
  try_capture(p.pid, server.now())
end)

on('flag.drop', function(p, f, reason)
  local owner = f.id + 1
  if G.phase ~= 'playing' then
    return
  end
  G.at_home[owner] = false
  if f.x == nil then
    -- not on the map (it went to a killer, who picks it up next)
    return
  end
  tell(p.name .. ' dropped ' .. S.name[owner] .. '\'s flag.', 'alert', nil)
  stop_return(owner)
  if S.return_ms > 0 then
    G.returns[owner] = timer.after(S.return_ms, function()
      G.returns[owner] = nil
      local now = flags.list()[owner]
      if G.phase == 'playing' and now and not now.carrier and not G.at_home[owner] then
        send_home(owner)
        tell(S.name[owner] .. '\'s flag is back in its base.', 'info', nil)
      end
    end)
  end
  mark(owner)
end)

on('region.enter', function(p, region)
  local t = side(p.freq)
  if t and region == S.base[t] then
    try_capture(p.pid, server.now())
  end
end)

on('player.enter', function(p)
  server.message(p.pid, 'Capture the flag: ' .. S.name[1] .. ' (freq ' .. S.freq[1] .. ') against '
    .. S.name[2] .. ' (freq ' .. S.freq[2] .. '). Bring the other flag to your base. ?ctf for the score.')
end)

command.add('ctf', 'The capture the flag score', function(p)
  local now = server.now()
  local secs = math.max(0, G.ends - now) // 1000
  local where = {}
  for t = 1, 2 do
    local f = flags.list()[t]
    local at
    if G.phase ~= 'playing' then
      at = 'off the map'
    elseif f and f.carrier then
      local c = server.player(f.carrier)
      at = 'carried by ' .. (c and c.name or '?')
    elseif G.at_home[t] then
      at = 'at home'
    else
      at = 'dropped'
    end
    where[t] = S.name[t] .. ' ' .. G.caps[t] .. ' (flag ' .. at .. ')'
  end
  local clock = G.phase == 'playing' and string.format('%d:%02d left', secs // 60, secs % 60) or 'round over'
  server.message(p.pid, string.format('Round %d: %s, %s; %s', G.round, where[1], where[2], clock))
end)

new_round(server.now())
timer.every(STEP_MS, step)
