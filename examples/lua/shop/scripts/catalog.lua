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
return {
  {
    key = 'cell', category = 1, name = 'Power Cell',
    description = 'More energy for the hull it is fitted to.',
    buy = 300, sell = 150, ships = 'all',
    props = { { 'energy', 200 } },
  },
  {
    key = 'plating', category = 1, name = 'Hull Plating',
    description = 'A heavier hull. Warbird and Javelin only.',
    buy = 800, sell = 0, ships = { 1, 2 },
    props = { { 'energy', 400 }, { 'speed', -200 } },
  },
}
