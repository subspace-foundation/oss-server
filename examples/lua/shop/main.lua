-- shop: the shop pack's shop (spec page `shop` 0.2) run on the zone's ledger
-- (lua-server-api 0.7), for the `example.shop` pack.
--
-- The arena turns the native shop off and keeps the ledger:
--
--   [Modules]
--   AttachModules = items
--   [Items]
--   Shop = 0
--   [Lua]
--   Modules = shop:example.shop
--
-- and gives the module its access, in [Ledger.shop] or a feature bundle's
-- [uses] ledger: the catalogue's keys in Items, and the hourly limits on
-- spending (SpendPerPlayerHour), selling (EarnPerPlayerHour) and items
-- bought (ItemsPerPlayerHour).
--
-- A pack holder is sent the catalogue (CATALOG) on entering the arena and
-- when the pack asks (CATALOG_REQ, at most once in 10 seconds). BUY and SELL
-- are checked in the page's order and applied as one ledger transaction
-- each, answered with RESULT; the ledger then sends INVENTORY. USE is
-- answered not_usable: abilities stay with the native shop for now. Players
-- without the pack use ?shop, ?buy and ?sell.
--
-- It sells one banner too, `example.banners/lanternkeeper`, with `grants`
-- (lua-server-api 0.11): a banner is a grant, not an item, so the zone says
-- in [Grants] ScriptKinds whether a module may give it.

local catalog = require('catalog')
local bytes = require('bytes')

local STORE = settings.StoreRegion
local BURST = settings.Burst
local WINDOW_MS = settings.WindowSecs * 1000
local CATALOG_GAP_MS = 10000

-- RESULT statuses (shop page)
local OK, UNKNOWN_ITEM, NOT_FOR_SALE, WRONG_SHIP, NOT_HERE, MAX_COUNT,
  NO_MONEY, NOT_OWNED, NOT_USABLE, BUSY, REFUSED = 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 11
local BUY, SELL, USE = 1, 2, 3
local SPECTATOR = 8

local MAX_MESSAGE = 200 -- server.message's limit, in bytes

-- s cut to at most n bytes, not inside a UTF-8 sequence.
local function clip(s, n)
  if #s <= n then
    return s
  end
  local cut = n
  -- back off continuation bytes (0x80-0xBF) to the start of a sequence
  while cut > 0 and (s:byte(cut + 1) or 0) >= 0x80 and (s:byte(cut + 1) or 0) < 0xC0 do
    cut = cut - 1
  end
  return s:sub(1, cut)
end

-- A chat line to one player, cut to what server.message takes.
local function say(pid, text)
  server.message(pid, clip(text, MAX_MESSAGE))
end

-- ---- the catalogue --------------------------------------------------------

local function category_names()
  local out = {}
  for name in (settings.Categories or ''):gmatch('[^,]+') do
    name = name:match('^%s*(.-)%s*$')
    if name ~= '' then
      out[#out + 1] = name:sub(1, 32)
    end
  end
  return out
end

-- The catalogue's items with their numbers and limits from the zone: a key
-- the zone doesn't have, or a category that isn't in Categories, stops the
-- module with an error saying which.
local MAX_U32 = 4294967295

local function whole(n, lo, hi)
  return type(n) == 'number' and n == math.floor(n) and n >= lo and n <= hi
end

-- Stops the module unless catalogue entry e (number i) is one the shop
-- page's CATALOG can carry as written: what the window shows is what is
-- charged.
local function check_entry(i, e)
  local function bad(why)
    error('catalogue item ' .. i .. " ('" .. tostring(e.key) .. "'): " .. why, 0)
  end
  if type(e.name) ~= 'string' or #e.name < 1 or #e.name > 32 then
    bad('the name must be 1 to 32 bytes')
  end
  if e.description ~= nil and (type(e.description) ~= 'string' or #e.description > 255) then
    bad('the description must be at most 255 bytes')
  end
  for _, k in ipairs({ 'buy', 'sell' }) do
    if e[k] ~= nil and not whole(e[k], 0, MAX_U32) then
      bad('the ' .. k .. ' price must be a whole number from 0 to ' .. MAX_U32)
    end
  end
  if e.ships ~= 'all' then
    if type(e.ships) ~= 'table' or #e.ships == 0 then
      bad("ships must be 'all' or a list of ships 1 to 8")
    end
    local seen = {}
    for _, s in ipairs(e.ships) do
      if not whole(s, 1, 8) or seen[s] then
        bad('ships must be 1 to 8, each once')
      end
      seen[s] = true
    end
  end
  local props = e.props or {}
  if type(props) ~= 'table' or #props > 32 then
    bad('at most 32 props')
  end
  for _, p in ipairs(props) do
    local k, d = p[1], p[2]
    if type(k) ~= 'string' or #k < 1 or #k > 24 or k:find('[^\33-\126]') then
      bad('a prop key is 1 to 24 printable characters without spaces')
    end
    if not whole(d, -2147483648, 2147483647) then
      bad("prop '" .. k .. "' needs a whole change that fits 32 bits")
    end
  end
end

local function load_items(categories)
  local list, by_id, by_key = {}, {}, {}
  if #catalog > 4096 then
    error('the catalogue has more than 4096 items', 0)
  end
  for i, e in ipairs(catalog) do
    check_entry(i, e)
    local info, code = items.info(e.key)
    if not info then
      local why = tostring(code)
      if code == 'not_allowed' then
        why = 'the module has no access to it: list it in [Ledger.shop] Items'
          .. " (or the feature bundle's [uses] ledger)"
      elseif code == 'unknown_item' then
        why = 'no item in the zone has this Key'
      end
      error('catalogue item ' .. i .. " ('" .. tostring(e.key) .. "'): " .. why, 0)
    end
    if by_id[info.id] then
      error('catalogue item ' .. i .. " ('" .. e.key .. "') is listed twice", 0)
    end
    if not categories[e.category] then
      error('catalogue item ' .. i .. " ('" .. e.key .. "'): no category " .. tostring(e.category)
        .. ' in Categories', 0)
    end
    local mask = 0
    if e.ships == 'all' then
      mask = 255
    else
      for _, s in ipairs(e.ships) do
        mask = mask + 2 ^ (s - 1)
      end
    end
    local item = {
      key = e.key, id = info.id, most = info.most, category = e.category,
      name = e.name, description = e.description or '',
      buy = e.buy or 0, sell = e.sell or 0, mask = mask, props = e.props or {},
    }
    list[#list + 1] = item
    by_id[item.id] = item
    by_key[item.key] = item
  end
  return list, by_id, by_key
end

local CATEGORIES = category_names()
local ITEMS, BY_ID, BY_KEY = load_items(CATEGORIES)

-- CATALOG (0x11), its id a checksum of the rest, so it changes whenever the
-- catalogue does.
local function encode_catalog()
  local w = bytes.writer()
  w:u8(#CATEGORIES)
  for i, name in ipairs(CATEGORIES) do
    w:u8(i):str8(name, 32)
  end
  w:u16(#ITEMS)
  for _, it in ipairs(ITEMS) do
    w:u16(it.id):u8(it.category):str8(it.name, 32):str8(it.description, 255)
    w:u32(it.buy):u32(it.sell):u8(it.mask):u16(it.most)
    w:u8(0):u32(0) -- not usable, no cooldown
    w:u8(#it.props)
    for _, p in ipairs(it.props) do
      w:str8(p[1], 24):i32(p[2])
    end
  end
  local body = w:done()
  return bytes.writer():u8(0x11):u32(bytes.hash(body)):raw(body):done()
end

local CATALOG = encode_catalog()

-- ---- per-player state ------------------------------------------------------

-- Kept by player name, so leaving and coming back doesn't reset them.
local asked = {} -- name -> when the catalogue was last sent on request
local recent = {} -- name -> times of recent requests
local hushed = {} -- name -> when the player was last told the shop is busy
local seen = 0 -- requests since the last sweep of old entries
local BUSY_GAP_MS = 1000

local function send_catalog(pid)
  server.send_large(pid, CATALOG)
end

-- Drops what no longer matters, now and then, so the tables don't grow
-- with every name that ever traded.
local function sweep(now)
  seen = seen + 1
  if seen < 256 then
    return
  end
  seen = 0
  for name, times in pairs(recent) do
    if now - times[#times] >= WINDOW_MS then
      recent[name] = nil
    end
  end
  for name, t in pairs(hushed) do
    if now - t >= BUSY_GAP_MS then
      hushed[name] = nil
    end
  end
  for name, t in pairs(asked) do
    if now - t >= CATALOG_GAP_MS then
      asked[name] = nil
    end
  end
end

-- Whether the player is over Burst requests in the window; counts this one.
local function busy(p, now)
  sweep(now)
  local kept = {}
  for _, t in ipairs(recent[p.name] or {}) do
    if now - t < WINDOW_MS then
      kept[#kept + 1] = t
    end
  end
  if #kept >= BURST then
    recent[p.name] = kept
    return true
  end
  kept[#kept + 1] = now
  recent[p.name] = kept
  return false
end

-- Whether to tell a busy player so: at most once a second, so a flood of
-- requests can't spend the module's sends.
local function tell_busy(p, now)
  if hushed[p.name] and now - hushed[p.name] < BUSY_GAP_MS then
    return false
  end
  hushed[p.name] = now
  return true
end

local function in_store(pid)
  if STORE == '' then
    return true
  end
  local p = server.player(pid)
  return p ~= nil and map.contains(STORE, p.x, p.y)
end

local function ships_include(item, ship)
  return ship < SPECTATOR and math.floor(item.mask / 2 ^ ship) % 2 == 1
end

-- ---- buying and selling ----------------------------------------------------

-- What a ledger refusal tells the player.
local function refusal(action, code)
  if code == 'short' then
    if action == BUY then
      return NO_MONEY, "You don't have enough money."
    end
    return NOT_OWNED, "You don't have that many."
  elseif code == 'full' then
    if action == BUY then
      return MAX_COUNT, "Your ship can't hold that many."
    end
    return REFUSED, "You can't hold any more money."
  elseif code == 'busy' then
    return BUSY, 'The shop is busy. Try again in a moment.'
  elseif code == 'rate' then
    if action == BUY then
      return REFUSED, "That's more than you may buy this hour."
    end
    return REFUSED, "That's more than you may sell this hour."
  elseif code == 'cap' then
    return REFUSED, "That's more than one trade may move. Try fewer."
  elseif code == 'failed' then
    return REFUSED, "The trade couldn't be saved. Nothing changed."
  elseif code == 'no_wallet' then
    return REFUSED, 'You have no wallet in this arena yet. Try again in a moment.'
  end
  return REFUSED, 'The shop is closed to you here (' .. tostring(code) .. ').'
end

-- Checks and applies a buy or a sell in the page's order. Returns the
-- status, a message for the player and the item, if any.
local function trade(p, action, item_id, count)
  local pid = p.pid
  if p.bot then
    return REFUSED, "Bots can't trade."
  end
  local it = BY_ID[item_id]
  if not it then
    return UNKNOWN_ITEM, "There's no such item."
  end
  local price = action == BUY and it.buy or it.sell
  if price == 0 then
    return NOT_FOR_SALE, action == BUY and (it.name .. " isn't for sale.")
      or (it.name .. " can't be sold."), it
  end
  local ship = p.ship
  if ship >= SPECTATOR then
    return WRONG_SHIP, 'You need to be in a ship.', it
  end
  if action == BUY and not ships_include(it, ship) then
    return WRONG_SHIP, "Your ship can't carry " .. it.name .. '.', it
  end
  if not in_store(pid) then
    return NOT_HERE, 'You need to be at the store to trade.', it
  end
  local held, why = items.count(pid, it.key)
  if not held then
    local status, message = refusal(action, why)
    return status, message, it
  end
  local total = price * count
  local steps
  if action == BUY then
    if held + count > it.most then
      return MAX_COUNT, 'Your ship holds at most ' .. it.most .. ' ' .. it.name .. '.', it
    end
    local money, code = wallet.get(pid)
    if not money then
      local status, message = refusal(action, code)
      return status, message, it
    end
    if total > money then
      return NO_MONEY, 'That costs ' .. total .. '; you have ' .. money .. '.', it
    end
    steps = {
      { op = 'debit', pid = pid, amounts = { money = total } },
      { op = 'give', pid = pid, key = it.key, count = count },
    }
  else
    if held < count then
      return NOT_OWNED, 'You have ' .. held .. ' ' .. it.name .. '.', it
    end
    steps = {
      { op = 'take', pid = pid, key = it.key, count = count },
      { op = 'credit', pid = pid, amounts = { money = math.min(total, 4294967295) } },
    }
  end
  local ok, code = ledger.transact(steps, action == BUY and 'buy' or 'sell')
  if not ok then
    local status, why = refusal(action, code)
    return status, why, it
  end
  if action == BUY then
    return OK, 'Bought ' .. count .. ' ' .. it.name .. ' for ' .. total .. '.', it
  end
  return OK, 'Sold ' .. count .. ' ' .. it.name .. ' for ' .. total .. '.', it
end

-- ---- banners ---------------------------------------------------------------

-- A banner is a grant, not an item: it has no number in the item catalogue,
-- so the window's CATALOG doesn't carry it. The shop sells it with
-- `grants.give` (lua-server-api 0.11), and the zone says whether a module may
-- give it at all: `[Grants] ScriptKinds` in global.conf. `?shop` lists it
-- where the zone does, and `?buy` and `?sell` reach it by key or by the start
-- of its name.
local BANNERS = {
  {
    key = 'lanternkeeper',
    name = 'Lanternkeeper',
    description = 'A lantern keeper\'s banner, lit.',
    buy = 5000,
    sell = 2500,
    grant = 'example.banners/lanternkeeper',
  },
}

for i, b in ipairs(BANNERS) do
  local why
  if type(b.key) ~= 'string' or b.key == '' or type(b.grant) ~= 'string' or b.grant == '' then
    why = 'it needs a key and a grant ref'
  elseif type(b.name) ~= 'string' or #b.name < 1 or #b.name > 32 then
    why = 'the name must be 1 to 32 bytes'
  elseif b.description ~= nil and (type(b.description) ~= 'string' or #b.description > 255) then
    why = 'the description must be at most 255 bytes'
  elseif not whole(b.buy or 0, 0, MAX_U32) or not whole(b.sell or 0, 0, MAX_U32) then
    why = 'the prices must be whole numbers from 0 to ' .. MAX_U32
  end
  if why then
    error('banner ' .. i .. " ('" .. tostring(b.key) .. "'): " .. why, 0)
  end
end

-- A banner by key or by (the start of) its name, case ignored.
local function find_banner(text)
  text = text:lower()
  for _, b in ipairs(BANNERS) do
    if b.key == text or b.name:lower():sub(1, #text) == text then
      return b
    end
  end
  return nil
end

-- Buys or sells a banner: the money moves through the ledger as for an item,
-- the grant is the zone's to give. The two aren't one transaction, so a
-- ledger that refuses puts the grant back.
local function grant_trade(p, action, ban)
  local pid = p.pid
  if p.bot then
    return "Bots can't trade."
  end
  local price = action == BUY and ban.buy or ban.sell
  if price == 0 then
    return ban.name .. (action == BUY and " isn't for sale." or " can't be sold.")
  end
  if not in_store(pid) then
    return 'You need to be at the store to trade.'
  end
  if action == BUY then
    if grants.has(pid, 'banner', ban.grant) then
      return 'You already have ' .. ban.name .. '.'
    end
    local money, code = wallet.get(pid)
    if not money then
      return select(2, refusal(BUY, code))
    end
    if price > money then
      return 'That costs ' .. price .. '; you have ' .. money .. '.'
    end
    local ok, why = grants.give(pid, 'banner', ban.grant, 'shop')
    if not ok then
      return "The shop can't give that here (" .. tostring(why) .. ').'
    end
    local ok, code = ledger.transact({
      { op = 'debit', pid = pid, amounts = { money = price } },
    }, 'buy')
    if not ok then
      grants.take(pid, 'banner', ban.grant)
      return select(2, refusal(BUY, code))
    end
    return 'Bought ' .. ban.name .. ' for ' .. price .. '.'
  end
  if not grants.has(pid, 'banner', ban.grant) then
    return "You don't have " .. ban.name .. '.'
  end
  local ok, why = grants.take(pid, 'banner', ban.grant)
  if not ok then
    return "You don't have " .. ban.name .. '.'
  end
  local ok, code = ledger.transact({
    { op = 'credit', pid = pid, amounts = { money = price } },
  }, 'sell')
  if not ok then
    grants.give(pid, 'banner', ban.grant)
    return select(2, refusal(SELL, code))
  end
  return 'Sold ' .. ban.name .. ' for ' .. price .. '.'
end

local function result(pid, req, action, status, item_id, message)
  server.send(pid, bytes.writer():u8(0x13):u16(req):u8(action):u8(status):u16(item_id)
    :str8(message or '', 255):done())
end

-- ---- the pack --------------------------------------------------------------

on('player.enter', function(p)
  if not p.bot then
    send_catalog(p.pid)
  end
end)

on('ext.data', function(p, payload)
  local kind = payload:byte(1)
  local now = server.now()
  if kind == 0x01 then
    if not asked[p.name] or now - asked[p.name] >= CATALOG_GAP_MS then
      asked[p.name] = now
      send_catalog(p.pid)
    end
    return
  end
  local req, item_id = bytes.u16(payload, 2), bytes.u16(payload, 4)
  if not item_id or item_id == 0 then
    return -- malformed
  end
  local action = ({ [0x02] = BUY, [0x03] = SELL, [0x04] = USE })[kind]
  if not action then
    return
  end
  local count = 1
  if action ~= USE then
    count = bytes.u16(payload, 6)
    if not count or count == 0 then
      return
    end
  end
  if busy(p, now) then
    if tell_busy(p, now) then
      result(p.pid, req, action, BUSY, item_id, 'Too many requests. Try again in a moment.')
    end
    return
  end
  if action ~= USE then
    local status, message = trade(p, action, item_id, count)
    result(p.pid, req, action, status, item_id, message)
  else
    if not BY_ID[item_id] then
      result(p.pid, req, USE, UNKNOWN_ITEM, item_id, "There's no such item.")
    else
      result(p.pid, req, USE, NOT_USABLE, item_id, BY_ID[item_id].name .. " can't be used.")
    end
  end
end)

-- ---- chat commands, for players without the pack -------------------------

-- An item by key or by (the start of) its name, case ignored.
local function find(text)
  text = text:lower()
  if BY_KEY[text] then
    return BY_KEY[text]
  end
  for _, it in ipairs(ITEMS) do
    if it.name:lower():sub(1, #text) == text then
      return it
    end
  end
  return nil
end

-- "?buy cell 2": the item and the count (1 if none given).
local function chat_trade(p, args, action)
  args = args or ''
  if #args > 64 then
    -- longer than any item name and count; also kept short of the
    -- sandbox's limit on matching patterns against long strings
    say(p.pid, "There's no item called " .. clip(args, 32) .. '... ?shop lists the items.')
    return
  end
  local what, n = args:match('^%s*(.-)%s+(%d+)%s*$')
  if not what then
    what, n = args:match('^%s*(.-)%s*$'), '1'
  end
  local verb = action == BUY and 'buy' or 'sell'
  if what == '' then
    say(p.pid, 'Usage: ?' .. verb .. ' <item> [count]. ?shop lists the items.')
    return
  end
  local it = find(what)
  local ban = it == nil and find_banner(what) or nil
  if it == nil and ban == nil then
    say(p.pid, "There's no item called " .. clip(what, 32) .. '. ?shop lists the items.')
    return
  end
  local count = math.floor(tonumber(n) or 1)
  if count < 1 or count > 65535 then
    say(p.pid, 'The count is 1 to 65535.')
    return
  end
  local now = server.now()
  if busy(p, now) then
    if tell_busy(p, now) then
      say(p.pid, 'Too many requests. Try again in a moment.')
    end
    return
  end
  if ban then
    say(p.pid, grant_trade(p, action, ban))
    return
  end
  local _, message = trade(p, action, it.id, count)
  say(p.pid, message)
end

command.add('shop', 'Lists what the shop sells', function(p)
  for _, it in ipairs(ITEMS) do
    local price = it.buy > 0 and ('buy ' .. it.buy) or 'not for sale'
    if it.sell > 0 then
      price = price .. ', sell ' .. it.sell
    end
    say(p.pid, string.format('%s (%s): %s. %s', it.name, it.key, price, it.description))
  end
  for _, b in ipairs(BANNERS) do
    -- only where the zone lets the shop give it: a kind ScriptKinds doesn't
    -- list, or a banner the zone doesn't have, is not on sale
    if grants.has(p.pid, 'banner', b.grant) ~= nil then
      local price = b.buy > 0 and ('buy ' .. b.buy) or 'not for sale'
      if b.sell > 0 then
        price = price .. ', sell ' .. b.sell
      end
      say(p.pid, string.format('%s (%s): %s. %s', b.name, b.key, price, b.description))
    end
  end
end)

command.add('buy', 'Buys an item: ?buy <item> [count]', function(p, args)
  chat_trade(p, args, BUY)
end)

command.add('sell', 'Sells an item: ?sell <item> [count]', function(p, args)
  chat_trade(p, args, SELL)
end)
