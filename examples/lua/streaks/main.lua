-- streaks: kills in a row, announced to the arena at set counts, with a
-- bonus paid into the player's wallet through the ledger (lua-server-api
-- 0.5).
--
-- A kill adds one to the killer's streak when the victim is on another
-- team and at least MinPlayers players are in ships in the arena. Bots
-- (fake players) count like anyone else until lua-server-api 0.6 says which
-- players are bots (subspace-foundation/subspace-extensions#110). A streak
-- ends, back to 0, when its owner dies, leaves the arena or goes to
-- spectator. Streaks are kept in memory only: a reload or a reconnect
-- starts from 0.
--
-- Reaching a streak count announces "<name> is on a <n>-kill streak!" and
-- pays that count's bonus with wallet.credit (reason "streak"); a shop pack
-- holder is also shown a REWARD notice. Past the last count, with Repeat
-- set, every Repeat kills more announce and pay the last bonus again. Where
-- the ledger refuses a bonus (the zone gives the module no access, it is
-- over a limit, the arena has no shop), the streak is still announced.

-- The entries of a list setting, split on spaces and commas.
local function entries(s)
  local out = {}
  for e in (s or ''):gmatch('[^%s,]+') do
    out[#out + 1] = e
  end
  return out
end

-- s as a whole number, or nil.
local function whole(s)
  local n = tonumber(s)
  if n and n == math.floor(n) and n < 2 ^ 31 then
    return n
  end
  return nil
end

-- The settings, read once: streak counts ascending, each with its bonus.
-- The n-th Money and Exp entries go with the n-th Thresholds entry, even
-- one that isn't a count; a missing entry pays nothing. A repeated count is
-- kept once (the first). A bonus entry that isn't a whole number of 0 or
-- more stops the module with an error saying which: the ledger only pays,
-- so taking money or experience away isn't supported.
local function read()
  local money, exp = entries(settings.Money), entries(settings.Exp)
  for key, list in pairs({ Money = money, Exp = exp }) do
    for i, e in ipairs(list) do
      local n = whole(e)
      if not n or n < 0 then
        error(key .. ' entry ' .. i .. ' is ' .. e .. ': a bonus is a whole number of 0 or more'
          .. ' (taking ' .. (key == 'Exp' and 'experience' or 'money') .. " away isn't supported)", 0)
      end
    end
  end
  local function amount(list, i)
    return whole(list[i]) or 0
  end
  local rows, seen = {}, {}
  for i, e in ipairs(entries(settings.Thresholds)) do
    local t = whole(e)
    if t and t > 0 and not seen[t] then
      seen[t] = true
      rows[#rows + 1] = { count = t, money = amount(money, i), exp = amount(exp, i) }
    end
  end
  table.sort(rows, function(a, b)
    return a.count < b.count
  end)
  return rows
end

local ROWS = read()
local REPEAT = settings.Repeat
local END_ANNOUNCE = settings.EndAnnounce
local MIN_PLAYERS = settings.MinPlayers

local streak = {} -- pid -> kills in a row

-- The bonus a streak of n kills reaches now, if any: a count itself, or a
-- repeat past the last one.
local function reached(n)
  for _, r in ipairs(ROWS) do
    if r.count == n then
      return r
    end
  end
  local last = ROWS[#ROWS]
  if last and REPEAT > 0 and n > last.count and (n - last.count) % REPEAT == 0 then
    return last
  end
  return nil
end

local function in_ships()
  local n = 0
  for _, p in ipairs(server.players()) do
    if p.ship < 8 then
      n = n + 1
    end
  end
  return n
end

local function pay(p, n, r)
  if r.money == 0 and r.exp == 0 then
    return
  end
  -- answers the amounts paid, or nil and why not
  local paid, why = wallet.credit(p.pid, { money = r.money, exp = r.exp }, 'streak',
    { kind = 'kill', text = n .. '-kill streak' })
  if paid == nil and why ~= 'not_here' and why ~= 'no_wallet' then
    print('no bonus for ' .. p.name .. ': ' .. why)
  end
end

on('player.kill', function(killer, killed)
  if #ROWS == 0 then
    return
  end
  -- the victim's streak ends, whether or not the kill counts
  local ended = streak[killed.pid] or 0
  streak[killed.pid] = nil
  if END_ANNOUNCE > 0 and ended >= END_ANNOUNCE and killer.pid ~= killed.pid then
    server.arena_message(killer.name .. ' ended ' .. killed.name .. "'s " .. ended .. '-kill streak.')
  end
  -- TODO(subspace-foundation/subspace-extensions#110): with lua-server-api
  -- 0.6, skip kills of or by bots (`killer.bot`, `killed.bot`) and leave
  -- bots out of in_ships().
  if killer.pid == killed.pid or killer.freq == killed.freq or in_ships() < MIN_PLAYERS then
    return
  end
  local n = (streak[killer.pid] or 0) + 1
  streak[killer.pid] = n
  local r = reached(n)
  if r then
    server.arena_message(killer.name .. ' is on a ' .. n .. '-kill streak!')
    pay(killer, n, r)
  end
end)

on('player.leave', function(p)
  streak[p.pid] = nil
end)

on('player.ship', function(p)
  if p.ship >= 8 then
    streak[p.pid] = nil
  end
end)
