-- The shop's catalogue: what it sells, in the order of the shop window.
--
-- Each item is named by its Key in the zone's item catalogue ([ItemN] in
-- global.conf), which gives its number and the most a hull holds. The rest is
-- the module's:
--   category     its number in the Categories setting, from 1
--   name         1-32 bytes; description 0-255 bytes
--   buy, sell    prices; 0 means it can't be bought (or sold)
--   ships        the ships that may own it, 1 (Warbird) to 8 (Shark), or 'all'
--   props        what the window shows it changes, { setting, change } pairs;
--                a description only: the item's effect is the zone's [ItemN]
--
-- `banners` lists the animated banners the shop sells, through `grants`
-- (lua-server-api 0.11), by chat command only (?shop, ?buy): the shop
-- window carries ledger items alone. Each is named by its ref,
-- <pack_id>/<key>, in one of the zone's banner packs ([Banners] Packs):
--   ref          the banner's ref; ?buy takes its key too
--   name         1-32 bytes
--   price        what it costs, 1 to 4294967295
-- They are sold only where global.conf's [Grants] ScriptKinds lists banner.
return {
  banners = {
    { ref = 'example.banners/lanternkeeper', name = 'Lanternkeeper', price = 500 },
  },
  -- the init zone's sample items (conf/items.conf), priced by the module
  {
    key = 'cell', category = 1, name = 'Capacitor Bank',
    description = 'A spare bank of cells: more energy.',
    buy = 300, sell = 150, ships = 'all',
    props = { { 'energy', 150 } },
  },
  {
    key = 'frame', category = 1, name = 'Stripped Frame',
    description = 'Faster, but holds less energy. Bought only, never sold back.',
    buy = 800, sell = 0, ships = { 1, 2, 3, 6 },
    props = { { 'speed', 400 }, { 'energy', -120 } },
  },
}
