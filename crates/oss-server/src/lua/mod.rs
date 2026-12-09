//! Lua server modules (spec page `lua-server-api`): game logic a zone adds
//! as Lua scripts, run in the shared Lua sandbox (`oss-sandbox`, the same
//! sandbox client packs run in) with the `server` profile.
//!
//! * [`api`]: the globals a module gets (`on`, `server`, `store`).
//! * [`engine`]: one module running: events, requests, timers, reloads.
//! * [`host`]: the `lua` zone module that runs each arena's modules.
//! * [`settings`]: a module's manifest and typed settings; [`map`]: the
//!   `map` and `settings` globals.

pub mod api;
pub mod engine;
pub mod game;
pub mod host;
pub mod hud;
pub mod map;
pub mod settings;
