# shop

An example [Lua server module](../../../docs/lua.md) that runs the shop of the
`example.shop` client pack (spec page `shop` 0.2) on the zone's ledger,
instead of the native shop in `items`. It's the shop as an optional feature:
the module decides what is sold and for how much, and the ledger keeps the
money and the items (lua-server-api 0.7).

- **Catalogue.** `scripts/catalog.lua` lists the items by their `Key` in the
  zone's item catalogue, each with a category, a name, a description, buy and
  sell prices, the ships that may own it and the props the shop window shows.
  An item's number and the most a hull holds come from the zone
  (`items.info`), so they match `INVENTORY`. A key the zone doesn't have, or
  one the module has no ledger access to, stops the module with an error
  naming it and saying which.
- **The pack.** A pack holder is sent `CATALOG` (by `server.send_large`) on
  entering the arena, and again when the pack asks (`CATALOG_REQ`, at most
  once in 10 seconds). `INVENTORY` comes from the ledger: on entry and after
  every change. A `CATALOG_REQ` is answered with `CATALOG` only, not the
  page's `CATALOG` then `INVENTORY`, as the Lua API has no call that sends an
  `INVENTORY`; the pack keeps the one it was last sent.
- **Buying and selling.** `BUY` and `SELL` are checked in the page's order
  (`unknown_item`, `not_for_sale`, `wrong_ship`, `not_here`, then `max_count`
  and `no_money` for a buy, `not_owned` for a sale), then applied as one
  `ledger.transact` each: a buy debits the money and gives the items, a sale
  takes the items and credits the money, all or nothing. Each is answered
  with `RESULT`, then the ledger sends one `INVENTORY`. No `REWARD` is sent
  for a request. Where the ledger refuses, the player is told why:
  - `short` is `no_money` (buy) or `not_owned` (sell), `full` is
    `max_count`;
  - `busy` is `busy`;
  - over an hourly limit (`rate`), over the zone's per-call cap (`cap`) or
    not stored (`failed`) is `refused`, with a message saying which.
- **Limits.** More than `Burst` requests (`BUY`, `SELL`, `USE` and the chat
  commands) in `WindowSecs` seconds are answered `busy`, before any other
  check, and at most one `busy` answer a second is sent; the rest are
  dropped. The counts are kept by player name, so leaving and coming back
  doesn't reset them. Bots are refused.
- **The catalogue is checked** when the module starts: names of 1 to 32
  bytes, descriptions up to 255, prices whole numbers from 0 to 4294967295,
  ships 1 to 8 each once, up to 32 props each with a key of 1 to 24
  printable characters and a whole 32-bit change, and no item twice. Anything
  else stops the module with an error naming the item, so the window never
  shows a price other than the one charged.
- **Abilities.** `USE` is answered `not_usable`: abilities stay with the
  native shop for now.
- **Banners.** A banner is a grant, not an item: it has no number in the item
  catalogue, so the window's `CATALOG` doesn't carry it. The shop sells
  `example.banners/lanternkeeper` with `grants.give` / `grants.take`
  (lua-server-api 0.11), the money moving through the ledger as for an item.
  The zone says whether a module may give it at all, in `[Grants]
  ScriptKinds`; `?shop` lists the banner only where it may, and `?buy` and
  `?sell` reach it by key or by the start of its name. The two halves aren't
  one transaction, so a ledger that refuses puts the grant back.
- **Commands.** Players without the pack use `?shop` (the list), `?buy <item>
  [count]` and `?sell <item> [count]`, naming an item by its key or the start
  of its name.

## Setting up

Copy this folder into the zone's `lua/` folder (the init zone, `--init-zone`,
has it there already, switched off). Every item in the catalogue needs a
`Key` in the zone's item catalogue; the init zone's sample items
(`conf/items.conf`) have `cell` and `frame`, the two the example sells. Then
add to the arena:

```ini
; arena.conf
[Modules]
AttachModules = items      ; the ledger
[Items]
Shop = 0                   ; the native shop off; wallets and INVENTORY stay
[Lua]
Modules = shop:example.shop
[Ledger.shop]
Items = cell frame         ; the catalogue's keys
SpendPerPlayerHour = 5000  ; money a player may spend in an hour
ItemsPerPlayerHour = 10    ; items a player may buy in an hour
EarnPerPlayerHour = 2500   ; money a player may be paid for selling in an hour
[shop]
StoreRegion = store        ; optional: trade only inside this map region
Categories = Hull          ; the window's categories
```

A feature bundle declares the same four values in its `[uses] ledger`, and
they take the place of `[Ledger.shop]`. The zone's per-call caps (`[Ledger]
MoneyPerCall`, `ItemsPerCall`) still apply to each trade.

Grant the commands in `groupdef.conf`:

```ini
[default]
cmd_shop = 1
cmd_buy = 1
cmd_sell = 1
```

To sell the banner, the zone needs the `example.banners` pack and must let
modules give banners:

```ini
; global.conf
[Grants]
ScriptKinds = banner
```

## Settings

| Key | Default | Meaning |
|---|---|---|
| `StoreRegion` | empty | The map region players must be in to buy and sell; empty is anywhere. |
| `Categories` | `Equipment` | The window's categories, separated by commas; an item's `category` is its number in this list. |
| `Burst` | 5 | Requests (buy, sell, use, by the pack or by command) a player may make in each window. |
| `WindowSecs` | 2 | The window, in seconds. |
