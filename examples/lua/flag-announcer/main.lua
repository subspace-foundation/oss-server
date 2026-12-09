-- flag-announcer: announcements and a game HUD for an arena's classic flag
-- game. The flag rules stay with the server (the arena's [Flag] settings
-- and its flag game module); this module only watches and tells.
--
-- Players with the HUD pack see banners, a "+1" when a team wins a round,
-- the round, a round clock and the round wins per team. Every announcement
-- also goes out as an arena message, so players without the pack can follow.

-- Settings, from the arena's [flag-announcer] section, typed and checked by
-- the server as module.toml declares them.
local S = {
  announce_pickup = settings.AnnouncePickup,
  announce_drop = settings.AnnounceDrop,
  announce_win = settings.AnnounceWin,
  show_carrier = settings.ShowCarrier,
  banner_secs = settings.BannerSecs,
  score_wins = settings.ScoreWins,
  wins_to_end = settings.WinsToEnd,
}

local OBJECTIVE = 'Own every flag to win the round'
-- how long a finished game shows before the next one starts
local GAME_OVER_MS = 10000

local round = 1
local round_start = server.now()
local wins = {} -- freq -> rounds won
local over = false

local function team(freq)
  return 'Team ' .. freq
end

-- At most 64 bytes, not cutting a UTF-8 character in two.
local function fit(s)
  if #s <= 64 then
    return s
  end
  s = s:sub(1, 61)
  while #s > 0 and s:byte(#s) >= 0x80 and s:byte(#s) < 0xC0 do
    s = s:sub(1, -2)
  end
  if #s > 0 and s:byte(#s) >= 0xC0 then
    s = s:sub(1, -2)
  end
  return s .. '...'
end

local function announce(text, style, freq)
  server.arena_message(text)
  -- a name that isn't UTF-8 can't go in a banner; the arena message above
  -- has already told everyone
  pcall(hud.banner, fit(text), { style = style, freq = freq, secs = S.banner_secs })
end

-- The HUD state: phase, round, a clock counting up from the round's start,
-- and the round wins of up to 8 teams.
local function show()
  local scores = {}
  if S.score_wins then
    local rows = {}
    for freq, n in pairs(wins) do
      rows[#rows + 1] = { freq = freq, n = n }
    end
    table.sort(rows, function(a, b)
      if a.n ~= b.n then
        return a.n > b.n
      end
      return a.freq < b.freq
    end)
    for i = 1, math.min(8, #rows) do
      scores[rows[i].freq] = rows[i].n
    end
  end
  hud.state({
    phase = over and 'over' or 'playing',
    round = round,
    timer = (server.now() - round_start) / 1000,
    running = not over,
    up = true,
    objective = over and 'Game over' or OBJECTIVE,
    scores = scores,
  })
end

local function new_round()
  round_start = server.now()
  show()
end

local function won(freq)
  wins[freq] = (wins[freq] or 0) + 1
  hud.point(freq, 1)
  local done = S.wins_to_end > 0 and wins[freq] >= S.wins_to_end
  if S.announce_win then
    if done then
      announce(team(freq) .. ' wins the game', 'win', freq)
    else
      announce(team(freq) .. ' wins round ' .. round, 'win', freq)
    end
  end
  if done then
    over = true
    show()
    timer.after(GAME_OVER_MS, function()
      wins = {}
      round = 1
      over = false
      new_round()
    end)
  else
    round = round + 1
    new_round()
  end
end

on('flag.pickup', function(p, f)
  if not S.announce_pickup then
    return
  end
  if S.show_carrier then
    announce(p.name .. ' has a flag for ' .. team(p.freq), 'info', p.freq)
  else
    announce(team(p.freq) .. ' has a flag', 'info', p.freq)
  end
end)

on('flag.drop', function(p, f, why)
  -- a carrier's death is told by player.kill
  if not S.announce_drop or why == 'death' then
    return
  end
  announce(team(p.freq) .. ' dropped a flag', 'info', p.freq)
end)

on('player.kill', function(killer, killed, bounty, n)
  if n == 0 or not S.announce_pickup then
    return
  end
  local what = n == 1 and 'a flag' or (n .. ' flags')
  if S.show_carrier then
    announce(killer.name .. ' took ' .. what .. ' from ' .. killed.name, 'alert', killer.freq)
  else
    announce(team(killer.freq) .. ' took ' .. what .. ' from ' .. team(killed.freq), 'alert', killer.freq)
  end
end)

-- The server tells of a win of its flag game. While a finished game shows
-- (WinsToEnd), the next game's wins are not counted.
on('flag.win', function(freq)
  if not over then
    won(freq)
  end
end)

show()
