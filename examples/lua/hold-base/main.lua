-- Hold the base: every team, a frequency, fights over one base. Each second
-- the module looks at who is in it: when the ships alive in the base are all
-- of one team, that team holds it and the second counts for it; when two or
-- more teams have ships there the base is contested, and when nobody is
-- there it is empty, and then the second counts for nobody. The first team
-- to HoldSecs seconds wins the round, or the team that held the base longest
-- when RoundSecs runs out (level is a draw, and so is a round nobody held);
-- the next round starts after OverSecs.
--
-- Written from the Lua server API (lua-server-api.md) alone. The base is a
-- `region` setting: a map region the arena's map has, or, on a zone that
-- lets an arena's owner draw one (API 0.9.0), the owner's rectangle, which
-- reaches the module as the region "hold-base:Base". Either way the module
-- only ever uses the name `settings` gives it.

local S = {
  base = settings.Base,
  to_win = settings.HoldSecs,
  round_ms = settings.RoundSecs * 1000,
  over_ms = settings.OverSecs * 1000,
}

local STEP_MS = 1000
local MAX_SCORES = 8 -- what hud.state shows

local BOX = map.region(S.base)
if not BOX then
  error('hold-base: the map has no region ' .. S.base)
end
-- The base's marker: a zone at the centre of the base's bounding box, as wide
-- as its larger side.
local CENTRE = { x = (BOX.left + BOX.right) // 2, y = (BOX.top + BOX.bottom) // 2 }
local RADIUS = math.max(BOX.right - BOX.left, BOX.bottom - BOX.top) // 2

local G = {
  round = 0,
  phase = 'playing', -- 'playing' or 'over'
  ends = 0, -- server.now() when the round's clock or the pause ends
  held = {}, -- freq -> seconds held this round
  holder = nil, -- the freq holding the base, false when contested, nil when empty
}

local function secs(freq)
  return G.held[freq] or 0
end

-- The teams that have held the base this round, most seconds first, then by freq.
local function ranking()
  local r = {}
  for freq in pairs(G.held) do
    r[#r + 1] = freq
  end
  table.sort(r, function(a, b)
    if G.held[a] ~= G.held[b] then
      return G.held[a] > G.held[b]
    end
    return a < b
  end)
  return r
end

local function show(now)
  local scores = {}
  for i, freq in ipairs(ranking()) do
    if i > MAX_SCORES then
      break
    end
    scores[freq] = G.held[freq]
  end
  hud.state({
    phase = G.phase,
    round = G.round,
    timer = G.phase == 'playing' and math.max(0, G.ends - now) / 1000 or nil,
    objective = 'Hold the base: ' .. S.to_win .. ' seconds to win',
    scores = scores,
  })
end

-- `freq` is the team a banner is about: a round's winner, so a HUD pack can
-- tell a win from a loss. A draw has none.
local function tell(text, style, freq)
  server.arena_message(text)
  hud.banner(text, { style = style or 'info', freq = freq })
end

-- Marker 0 is the base, for HUD packs: held ('moving', with the holder's
-- freq), contested, or empty ('idle', no freq).
local function mark()
  local t = { kind = 'zone', x = CENTRE.x, y = CENTRE.y, radius = RADIUS, state = 'idle' }
  if G.holder then
    t.freq, t.state = G.holder, 'moving'
  elseif G.holder == false then
    t.state = 'contested'
  end
  hud.marker(0, t)
end

local function new_round(now)
  G.round = G.round + 1
  G.phase = 'playing'
  G.ends = now + S.round_ms
  G.held = {}
  G.holder = nil
  mark()
  tell('Round ' .. G.round .. ': hold the base for ' .. S.to_win .. ' seconds to win.')
  show(now)
end

local function end_round(winner, why, now)
  G.phase = 'over'
  G.ends = now + S.over_ms
  if winner then
    tell('Freq ' .. winner .. ' wins round ' .. G.round .. ' (' .. why .. ').', 'win', winner)
  else
    tell('Round ' .. G.round .. ' is a draw (' .. why .. ').')
  end
  show(now)
end

-- Who is in the base now: the freq of the one team there, false when two or
-- more teams are, nil when no ship alive is.
local function occupant()
  local found = nil
  for _, q in ipairs(server.players()) do
    local p = server.player(q.pid)
    if p and p.alive and p.x and p.y and map.contains(S.base, p.x, p.y) then
      if found == nil then
        found = p.freq
      elseif found ~= p.freq then
        return false
      end
    end
  end
  return found
end

local function step()
  local now = server.now()
  if G.phase == 'over' then
    if now >= G.ends then
      new_round(now)
    end
    return
  end

  local who = occupant()
  if who ~= G.holder then
    if who then
      tell('Freq ' .. who .. ' holds the base.', 'alert')
    elseif who == false then
      tell('The base is contested.', 'alert')
    end
    G.holder = who
    mark()
  end
  if who then
    G.held[who] = secs(who) + 1
    if G.held[who] >= S.to_win then
      end_round(who, 'held the base ' .. S.to_win .. ' seconds', now)
      return
    end
  end

  if now >= G.ends then
    local r = ranking()
    if r[1] and secs(r[1]) > secs(r[2]) then
      end_round(r[1], 'time is up, ' .. secs(r[1]) .. ' seconds held', now)
    else
      end_round(nil, 'time is up', now)
    end
    return
  end
  show(now)
end

on('player.enter', function(p)
  server.message(p.pid, 'Hold the base: a second counts for your team while your team alone is in '
    .. S.base .. '. First to ' .. S.to_win .. ' seconds wins. ?hold for the score.')
end)

command.add('hold', 'The hold the base score', function(p)
  local now = server.now()
  local parts = {}
  for _, freq in ipairs(ranking()) do
    parts[#parts + 1] = 'freq ' .. freq .. ' ' .. G.held[freq] .. 's'
  end
  local score = #parts > 0 and table.concat(parts, ', ') or 'nobody has held the base'
  local base
  if G.holder then
    base = 'held by freq ' .. G.holder
  elseif G.holder == false then
    base = 'contested'
  else
    base = 'empty'
  end
  local left = math.max(0, G.ends - now) // 1000
  local clock = G.phase == 'playing' and string.format('%d:%02d left', left // 60, left % 60) or 'round over'
  server.message(p.pid, string.format('Round %d, %d to win: %s; the base is %s; %s',
    G.round, S.to_win, score, base, clock))
end)

new_round(server.now())
timer.every(STEP_MS, step)
