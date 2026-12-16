//! `assistant`: the core of an arena settings assistant (oss-server#323,
//! part of #319). An arena's owner asks in plain words ("make bombs bounce
//! twice"); a language model proposes exact changes to the arena's owner
//! settings; the owner sees each change before and after and applies it only
//! on `yes`; `undo` puts it back exactly.
//!
//! [`bot`] is the zone side: the bot players talk to, the rights and the
//! writes. The rest has no zone in it, so every guard is tested on its own:
//!
//! - [`catalogue`]: what may change, from the zone's own `[Arenas]
//!   OwnerSettings` and `[OwnerSettingText]`, never more;
//! - [`prompt`]: what is sent to the provider, and reading its answer;
//! - [`validate`]: the provider's changes checked against the catalogue;
//! - [`scrub`]: player, squad and staff names replaced before anything is
//!   sent;
//! - [`ledger`]: spend caps per UTC day and month, written before each call
//!   so a restart doesn't reset them, and the per-owner limits;
//! - [`provider`]: the hosted provider, an OpenAI-style endpoint over HTTPS,
//!   with the zone's key;
//! - [`service`]: one request, from the owner's words to checked changes;
//! - [`state`]: the per-sender, per-arena and per-conversation limits of the
//!   private-message conversation;
//! - [`words`] and [`text`]: the replies' words;
//! - [`undo`]: the last change sets of each arena, with the owner values they
//!   replaced.
//!
//! Only [`bot`], the zone side, applies a change: it writes through
//! `arenaown::set_settings`, which checks every change again.

pub mod bot;
pub mod catalogue;
pub mod hiding;
pub mod ledger;
pub mod prompt;
pub mod provider;
pub mod scrub;
pub mod service;
pub mod state;
pub mod text;
pub mod undo;
pub mod validate;
pub mod words;
