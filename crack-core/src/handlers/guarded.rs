//! Songbird event handlers that survive their own panics.
//!
//! The guard itself lives in `crack_music::music::playing` (see the 🔑 note
//! there); these are crack-core's two ways to register a handler through it.
//! `clippy.toml` bans songbird's own registration methods everywhere else.

use crack_music::music::playing::{add_guarded_global, Guarded};
use songbird::{
    tracks::{TrackHandle, TrackResult},
    Call, Event, EventHandler,
};

/// Register `handler` for `event` across `call`, guarded against its panics.
pub fn add_global_handler<H: EventHandler + 'static>(call: &mut Call, event: Event, handler: H) {
    add_guarded_global(call, event, handler);
}

/// Register `handler` for `event` on one track, guarded against its panics.
///
/// # Errors
/// songbird's, when the track has already ended and cannot take the handler.
#[allow(clippy::disallowed_methods)]
pub fn add_track_handler<H: EventHandler + 'static>(
    track: &TrackHandle,
    event: Event,
    handler: H,
) -> TrackResult<()> {
    track.add_event(event, Guarded(handler))
}
