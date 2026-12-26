//! Every metric name in one place. No other crate writes a metric name string.

// Process and gateway state.
pub const BUILD_INFO: &str = "cracktunes_build_info";
pub const GATEWAY_CONNECTED: &str = "cracktunes_gateway_connected";
pub const GATEWAY_LAST_EVENT: &str = "cracktunes_gateway_last_event_timestamp_seconds";
pub const GATEWAY_LATENCY: &str = "cracktunes_gateway_latency_seconds";
pub const GATEWAY_EVENTS: &str = "cracktunes_gateway_events_total";
pub const GUILDS: &str = "cracktunes_guilds";
pub const VOICE_CONNECTIONS: &str = "cracktunes_voice_connections";
pub const TRACKS_PLAYING: &str = "cracktunes_tracks_playing";
pub const QUEUED_TRACKS: &str = "cracktunes_queued_tracks";

// Commands.
pub const COMMANDS: &str = "cracktunes_commands_total";
pub const COMMAND_ERRORS: &str = "cracktunes_command_errors_total";
pub const COMMAND_DURATION: &str = "cracktunes_command_duration_seconds";
pub const AUTOCOMPLETE_DURATION: &str = "cracktunes_autocomplete_duration_seconds";

// Tracks.
pub const TRACK_RESOLVES: &str = "cracktunes_track_resolves_total";
pub const TRACK_RESOLVE_DURATION: &str = "cracktunes_track_resolve_duration_seconds";
pub const TRACK_FAILURES: &str = "cracktunes_track_failures_total";
pub const TRACKS_STARTED: &str = "cracktunes_tracks_started_total";
pub const TRACKS_ENDED: &str = "cracktunes_tracks_ended_total";

// The lookup scheduler.
pub const RESOLVER_WAITING: &str = "cracktunes_resolver_waiting";
pub const RESOLVER_RUNNING: &str = "cracktunes_resolver_running";
pub const RESOLVER_WAIT: &str = "cracktunes_resolver_wait_seconds";
pub const RESOLVER_RUN: &str = "cracktunes_resolver_run_seconds";

// Per guild (the only metrics that carry `guild_id`).
pub const GUILD_INFO: &str = "cracktunes_guild_info";
pub const GUILD_COMMANDS: &str = "cracktunes_guild_commands_total";
pub const GUILD_TRACKS_STARTED: &str = "cracktunes_guild_tracks_started_total";
pub const GUILD_PLAYBACK_SECONDS: &str = "cracktunes_guild_playback_seconds_total";
pub const GUILD_VOICE_CONNECTED_SECONDS: &str = "cracktunes_guild_voice_connected_seconds_total";

// Fallbacks and upstream services.
pub const PROXY_FALLBACK: &str = "cracktunes_proxy_fallback_total";
pub const PROXY_FALLBACK_ATTEMPTS: &str = "cracktunes_proxy_fallback_attempts_total";
pub const SEARCH_FALLBACK: &str = "cracktunes_search_fallback_total";
pub const SLEEVENOTE_REQUESTS: &str = "cracktunes_sleevenote_requests_total";
pub const SLEEVENOTE_REQUEST_DURATION: &str = "cracktunes_sleevenote_request_duration_seconds";
pub const EXPAND_DURATION: &str = "cracktunes_expand_duration_seconds";
pub const LOOKUP_STEP_DURATION: &str = "cracktunes_lookup_step_duration_seconds";
pub const MATCHED_SONGS: &str = "cracktunes_matched_songs_total";
pub const MATCH_CACHE: &str = "cracktunes_match_cache_total";
pub const MATCH_SCORE: &str = "cracktunes_match_score";
pub const FIRST_AUDIO: &str = "cracktunes_first_audio_seconds";
pub const SUGGESTION_LABEL: &str = "cracktunes_suggestion_label_total";

/// Histogram buckets, in seconds.
pub const COMMAND_BUCKETS: [f64; 9] = [0.1, 0.25, 0.5, 1.0, 2.0, 3.0, 5.0, 10.0, 30.0];
pub const AUTOCOMPLETE_BUCKETS: [f64; 7] = [0.1, 0.25, 0.5, 1.0, 2.0, 3.0, 5.0];
/// From 0.1 s: sleevenote's direct path answers in 0.2 to 1 s, which the old
/// first bucket (0.5 s) could not tell apart from a cache hit.
pub const SLEEVENOTE_BUCKETS: [f64; 9] = [0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0];
pub const FIRST_AUDIO_BUCKETS: [f64; 11] =
    [0.5, 1.0, 2.0, 3.0, 5.0, 8.0, 13.0, 20.0, 30.0, 60.0, 120.0];
/// Not seconds: a match scores from 0.5 (barely taken) to 1.
pub const MATCH_SCORE_BUCKETS: [f64; 8] = [0.55, 0.6, 0.65, 0.7, 0.75, 0.8, 0.9, 1.0];
pub const RESOLVER_BUCKETS: [f64; 10] = [0.1, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0];

/// Every metric name above, for the docs test and the completeness test below.
pub const ALL: &[&str] = &[
    BUILD_INFO,
    GATEWAY_CONNECTED,
    GATEWAY_LAST_EVENT,
    GATEWAY_LATENCY,
    GATEWAY_EVENTS,
    GUILDS,
    VOICE_CONNECTIONS,
    TRACKS_PLAYING,
    QUEUED_TRACKS,
    COMMANDS,
    COMMAND_ERRORS,
    COMMAND_DURATION,
    AUTOCOMPLETE_DURATION,
    TRACK_RESOLVES,
    TRACK_RESOLVE_DURATION,
    TRACK_FAILURES,
    TRACKS_STARTED,
    TRACKS_ENDED,
    RESOLVER_WAITING,
    RESOLVER_RUNNING,
    RESOLVER_WAIT,
    RESOLVER_RUN,
    GUILD_INFO,
    GUILD_COMMANDS,
    GUILD_TRACKS_STARTED,
    GUILD_PLAYBACK_SECONDS,
    GUILD_VOICE_CONNECTED_SECONDS,
    PROXY_FALLBACK,
    PROXY_FALLBACK_ATTEMPTS,
    SEARCH_FALLBACK,
    SLEEVENOTE_REQUESTS,
    SLEEVENOTE_REQUEST_DURATION,
    EXPAND_DURATION,
    LOOKUP_STEP_DURATION,
    MATCHED_SONGS,
    MATCH_CACHE,
    MATCH_SCORE,
    FIRST_AUDIO,
    SUGGESTION_LABEL,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_lists_every_name_constant_once() {
        let mut found = Vec::new();
        for line in include_str!("names.rs").lines() {
            let Some(rest) = line.strip_prefix("pub const ") else {
                continue;
            };
            let Some((_, value)) = rest.split_once(": &str = \"") else {
                continue;
            };
            let value = value.trim_end_matches(';').trim_end_matches('"');
            if value.starts_with("cracktunes_") || value.starts_with("process_") {
                found.push(value.to_owned());
            }
        }
        assert!(found.len() >= 20, "parsed only {} names", found.len());
        for name in &found {
            assert!(ALL.contains(&name.as_str()), "{name} is missing from ALL");
        }
        assert_eq!(
            found.len(),
            ALL.len(),
            "ALL and the constants differ in count"
        );
        let unique: std::collections::BTreeSet<&&str> = ALL.iter().collect();
        assert_eq!(unique.len(), ALL.len(), "ALL has duplicates");
    }
}
