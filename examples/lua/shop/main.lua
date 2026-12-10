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
local function load_items(categories)
  local list, by_id, by_key = {}, {}, {}
  for i, e in ipairs(catalog) do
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

local asked = {} -- pid -> when the catalogue was last sent on request
local recent = {} -- pid -> times of recent buys and sells

local function send_catalog(pid)
  server.send_large(pid, CATALOG)
end

-- Whether the player is over Burst requests in the window; counts this one.
local function busy(pid, now)
  local kept = {}
  for _, t in ipairs(recent[pid] or {}) do
    if now - t < WINDOW_MS then
      kept[#kept + 1] = t
    end
  end
  if #kept >= BURST then
    recent[pid] = kept
    return true
  end
  kept[#kept + 1] = now
  recent[pid] = kept
  return false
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
  local held = items.count(pid, it.key) or 0
  local total = price * count
  local steps
  if action == BUY then
    if held + count > it.most then
      return MAX_COUNT, 'Your ship holds at most ' .. it.most .. ' ' .. it.name .. '.', it
    end
    local money = wallet.get(pid) or 0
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

on('player.leave', function(p)
  asked[p.pid], recent[p.pid] = nil, nil
end)

on('ext.data', function(p, payload)
  local kind = payload:byte(1)
  local now = server.now()
  if kind == 0x01 then
    if not asked[p.pid] or now - asked[p.pid] >= CATALOG_GAP_MS then
      asked[p.pid] = now
      send_catalog(p.pid)
    end
    return
  end
  local req, item_id = bytes.u16(payload, 2), bytes.u16(payload, 4)
  if not item_id or item_id == 0 then
    return -- malformed
  end
  if kind == 0x02 or kind == 0x03 then
    local count = bytes.u16(payload, 6)
    if not count or count == 0 then
      return
    end
    local action = kind == 0x02 and BUY or SELL
    if busy(p.pid, now) then
      result(p.pid, req, action, BUSY, item_id, 'Too many requests. Try again in a moment.')
      return
    end
    local status, message = trade(p, action, item_id, count)
    result(p.pid, req, action, status, item_id, message)
  elseif kind == 0x04 then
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
  local what, n = (args or ''):match('^%s*(.-)%s+(%d+)%s*$')
  if not what then
    what, n = (args or ''):match('^%s*(.-)%s*$'), '1'
  end
  local verb = action == BUY and 'buy' or 'sell'
  if what == '' then
    server.message(p.pid, 'Usage: ?' .. verb .. ' <item> [count]. ?shop lists the items.')
    return
  end
  local it = find(what)
  local count = math.floor(tonumber(n) or 1)
  if not it then
    server.message(p.pid, "There's no item called " .. what .. '. ?shop lists the items.')
    return
  end
  if count < 1 or count > 65535 then
    server.message(p.pid, 'The count is 1 to 65535.')
    return
  end
  if busy(p.pid, server.now()) then
    server.message(p.pid, 'Too many requests. Try again in a moment.')
    return
  end
  local _, message = trade(p, action, it.id, count)
  server.message(p.pid, message)
end

command.add('shop', 'Lists what the shop sells', function(p)
  for _, it in ipairs(ITEMS) do
    local price = it.buy > 0 and ('buy ' .. it.buy) or 'not for sale'
    if it.sell > 0 then
      price = price .. ', sell ' .. it.sell
    end
    server.message(p.pid, string.format('%s (%s): %s. %s', it.name, it.key, price, it.description))
  end
end)

command.add('buy', 'Buys an item: ?buy <item> [count]', function(p, args)
  chat_trade(p, args, BUY)
end)

command.add('sell', 'Sells an item: ?sell <item> [count]', function(p, args)
  chat_trade(p, args, SELL)
end)
