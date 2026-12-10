//! Matchmaking ratings and their storage, for the server's `matchmaking`
//! module.
//!
//! - [`rating`]: OpenSkill's Plackett-Luce model (Weng and Lin, "A Bayesian
//!   Approximation Method for Online Ranking", 2011), for 2 or more teams of
//!   any size, with the displayed rating, placement, decay, seasons and
//!   substitutes' weighting.
//! - [`store`]: what is kept (ratings, matches, their players, holds) behind
//!   the [`store::Store`] trait, with a SQLite version, an in-memory one for
//!   tests, and a [`store::Writer`] that does the writing on a thread of its
//!   own so the game loop never waits on the disk.
//!
//! It has no dependency beyond `rusqlite`, which the server already uses.

pub mod rating;
pub mod store;
