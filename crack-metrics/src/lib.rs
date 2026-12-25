//! Prometheus metrics for Crack Tunes.
//!
//! This is the only crate that writes a metric name or calls a `metrics` macro.
//! The rest of the bot calls the event functions in [`events`] with typed labels
//! from [`labels`]; [`spawn_if_configured`] starts the `/metrics` listener when
//! `METRICS_BIND` is set.

pub mod events;
pub mod labels;
pub mod names;
mod serve;
#[cfg(feature = "testing")]
pub mod testing;

pub use events::{
    autocomplete_finished, command_failed, command_finished, command_started, first_audio,
    gateway_event, gateway_event_received, guild_playback_seconds, guild_voice_connected_seconds,
    link_expanded, lookup_step, match_cache, match_scored, matched_song_ended, proxy_fallback,
    resolver_ran, resolver_waited, search_fallback, set_gateway_connected, set_gateway_latency,
    set_guild_info, set_guilds, set_queued_tracks, set_resolver_running, set_resolver_waiting,
    set_tracks_playing, set_voice_connections, sleevenote_request, suggestion_label, track_ended,
    track_failed, track_resolved, track_started,
};
pub use labels::{
    CacheOutcome, CommandKind, EndOutcome, ExpandSource, FailureReason, FirstAudioSince,
    GatewayEvent, LookupKind, LookupStep, MatchFate, MatchGrade, MatchVia, ProxyOutcome,
    RequestOutcome, ResolveOutcome, SearchFallbackOutcome, SearchFallbackReason, SleevenoteServed,
    Source, StepOutcome, SuggestionLabelOutcome,
};
pub use serve::{serve, spawn_if_configured, ServeError, BIND_ENV};
