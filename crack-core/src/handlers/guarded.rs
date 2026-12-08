//! Songbird event handlers that survive their own panics.
//!
//! The guard itself lives in `crack_music::music::playing` (see the 🔑 note
//! there); this is crack-core's way to register a global handler through it (a track's own
//! go through `PlayingTrack::watch`).
//! `clippy.toml` bans songbird's own registration methods everywhere else.

use crack_music::music::playing::add_guarded_global;
use songbird::{Call, Event, EventHandler};

/// Register `handler` for `event` across `call`, guarded against its panics.
pub fn add_global_handler<H: EventHandler + 'static>(call: &mut Call, event: Event, handler: H) {
    add_guarded_global(call, event, handler);
}
