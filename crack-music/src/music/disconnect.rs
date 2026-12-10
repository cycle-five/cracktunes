//! Leaving voice discards the queue, and it does so without the queue lease:
//! `/leave` must work even during a `/gp` game. This is the one way out, so
//! the discard is recorded like any other queue change. See `music::audit`.
//!
//! The implementation lives with the voice owner: see `music::voice`.

pub use super::voice::disconnect;
