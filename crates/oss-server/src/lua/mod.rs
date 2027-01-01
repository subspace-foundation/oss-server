//! Lua server modules (spec page `lua-server-api`): game logic a zone adds
//! as Lua scripts, run in the shared Lua sandbox (`oss-sandbox`, the same
//! sandbox client packs run in) with the `server` profile.
//!
//! * [`api`]: the globals a module gets (`on`, `server`, `store`).
//! * [`ledger`]: `wallet`, `items` and `pstore` (0.5.0), through the zone's
//!   native ledger.
//! * [`engine`]: one module running: events, requests, timers, reloads.
//! * [`host`]: the `lua` zone module that runs each arena's modules, and
//!   its owners' scripts; [`owner`]: what an arena's owner scripts share.
//! * [`matchmaking`]: `mm` (0.8.0), a module as a matchmaking game mode.
//! * [`grants`]: `grants` (0.11.0), the zone's grant store.
//! * [`settings`]: a module's manifest and typed settings; [`map`]: the
//!   `map` and `settings` globals.

pub mod api;
pub mod engine;
pub mod game;
pub mod grants;
pub mod host;
pub mod hud;
pub mod ledger;
pub mod map;
pub mod matchmaking;
pub mod npc;
pub mod owner;
pub mod settings;
