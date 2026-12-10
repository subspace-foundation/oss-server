-- Lives duel: a matchmade one against one. Matchmaking gathers the two
-- players and puts them in ships; the module plays the match type
-- "lives-duel" (a queue whose Mode is lives-duel). Each player has Lives
-- lives, and every death in the match costs one, wherever it happens and
-- whoever made it: the player left with lives wins. The first team's player
-- starts in SpawnA and the second's in SpawnB, and each comes back there
-- after every death.
--
-- A player who leaves the match has the queue's ReturnSeconds to come back
-- with ?return, keeping their lives; once their slot is opened for a
-- substitute, the other player wins by forfeit. When the queue's time limit
-- runs out, the player with more lives wins, and level lives is a draw.
--
-- Written from the Lua server API (lua-server-api.md) alone. The spawns are
-- `region` settings: a map region the arena's map has, or an owner's
-- rectangle, which reaches the module as the region "lives-duel:SpawnA" or
-- "lives-duel:SpawnB". Either way the module only ever uses the name
-- `settings` gives it.

local TYPE = 'lives-duel'

if not mm then
  error('lives-duel: this zone gives the module no matchmaking')
end

local S = {
  lives = settings.Lives,
  spawn = { settings.SpawnA, settings.SpawnB },
}

for i = 1, 2 do
  if not map.region(S.spawn[i]) then
    error('lives-duel: the map has no region ' .. S.spawn[i])
  end
end

-- The match being played here, or nil: { id, freq = {..}, pid = {..},
-- name = {..}, lives = {..}, result = { winner, reason } once it is decided }.
local M = nil

-- The match's side (1 or 2) of the player pid, or nil.
local function side(pid)
  if M then
    for i = 1, 2 do
      if M.pid[i] == pid then
        return i
      end
    end
  end
  return nil
end

local function show()
  if not M then
    hud.state({ phase = 'none', objective = 'Lives duel: waiting for a match' })
    return
  end
  hud.state({
    phase = M.result and 'over' or 'playing',
    objective = 'Lives duel: the last one alive wins',
    scores = { [M.freq[1]] = M.lives[1], [M.freq[2]] = M.lives[2] },
  })
end

local function tell(text, style)
  server.arena_message(text)
  hud.banner(text, { style = style or 'info' })
end

-- Puts side i's player at a random tile of their spawn.
local function spawn(i)
  local x, y = map.pick(S.spawn[i])
  player.warp(M.pid[i], x, y)
end

-- Ends the match, now or, if the quota refuses, at the next tick. Once
-- mm.finish takes it the match is over here: the module waits for the next
-- one without counting on on_end, which is for matches the zone ends.
local function finish(winner, reason)
  M.result = { winner = winner, reason = reason }
  if mm.finish(M.id, winner, reason) then
    M = nil
  end
  show()
end

local function on_start(m)
  -- an error ends the match at once, as a draw that isn't rated
  if m.arena ~= server.arena() then
    error('lives-duel: the match is in ' .. m.arena .. ', not here')
  elseif #m.teams ~= 2 or #m.teams[1].players ~= 1 or #m.teams[2].players ~= 1 then
    error('lives-duel: a match is two teams of one player')
  elseif M then
    error('lives-duel: a duel is being played here already')
  end
  M = { id = m.id, freq = {}, pid = {}, name = {}, lives = {} }
  for i = 1, 2 do
    local pid = m.teams[i].players[1]
    local p = server.player(pid)
    M.freq[i] = m.teams[i].freq
    M.pid[i] = pid
    M.name[i] = p and p.name or '?'
    M.lives[i] = S.lives
    mm.lives(M.id, pid, S.lives)
    spawn(i)
  end
  tell('Lives duel: ' .. M.name[1] .. ' against ' .. M.name[2] .. ', ' .. S.lives .. ' lives each.')
  show()
end

on('player.kill', function(killer, killed)
  local i = side(killed.pid)
  if not i or M.result then
    return
  end
  M.lives[i] = M.lives[i] - 1
  mm.lives(M.id, killed.pid, M.lives[i])
  local j = 3 - i
  if M.lives[i] <= 0 then
    tell(M.name[i] .. ' is out of lives: ' .. M.name[j] .. ' wins the duel.', 'win')
    finish(M.freq[j], 'decided')
    return
  end
  local left = M.lives[i] == 1 and '1 life' or (M.lives[i] .. ' lives')
  tell(M.name[i] .. ' died: ' .. left .. ' left.')
  show()
end)

-- back in play after a death (or from spectator mode): at their own spawn
on('player.spawn', function(p)
  local i = side(p.pid)
  if i and not M.result then
    spawn(i)
  end
end)

local function ours(id)
  return M and M.id == id
end

local matched = mm.play(TYPE, {
  on_start = on_start,
  -- a player who left came back, perhaps as a new pid: their side by freq
  on_return = function(id, pid)
    local p = server.player(pid)
    if not ours(id) or not p then
      return
    end
    for i = 1, 2 do
      if M.freq[i] == p.freq then
        M.pid[i] = pid
      end
    end
  end,
  on_lagout = function(id, freq, name)
    if ours(id) and not M.result then
      tell(name .. ' left the duel: ?return to come back.', 'alert')
    end
  end,
  -- they did not come back in time: the other player wins
  on_slot_open = function(id, freq, name)
    if not ours(id) or M.result then
      return
    end
    local j = M.freq[1] == freq and 2 or 1
    tell(name .. ' did not come back: ' .. M.name[j] .. ' wins by forfeit.', 'win')
    finish(M.freq[j], 'forfeit')
  end,
  on_tick = function(id)
    if ours(id) and M.result then
      finish(M.result.winner, M.result.reason)
    end
  end,
  on_time_up = function(id)
    if not ours(id) or M.result then
      return
    end
    if M.lives[1] == M.lives[2] then
      tell('Time is up: the duel is a draw, ' .. M.lives[1] .. ' lives each.')
      finish(nil, 'time_limit')
    else
      local w = M.lives[1] > M.lives[2] and 1 or 2
      tell('Time is up: ' .. M.name[w] .. ' wins the duel, ' .. M.lives[w] .. ' lives to '
        .. M.lives[3 - w] .. '.', 'win')
      finish(M.freq[w], 'time_limit')
    end
  end,
  decided = function(id)
    return ours(id) and M.result ~= nil
  end,
  -- the zone ended it (a forfeit of its own, staff), or a result the module
  -- was still trying to send
  on_end = function(id, winner, reason)
    if not ours(id) then
      return
    end
    M = nil
    server.arena_message('Lives duel over (' .. reason .. ').')
    show()
  end,
})
assert(matched)

command.add('duel', 'The lives duel score', function(p)
  if not M then
    server.message(p.pid, 'Lives duel: waiting for a match.')
    return
  end
  server.message(p.pid, string.format('Lives duel: %s %d, %s %d', M.name[1], M.lives[1], M.name[2], M.lives[2]))
end)

show()
