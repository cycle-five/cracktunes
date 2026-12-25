pub use crack_music::music::{
    audit, audit_view, autoplay, connected, disconnect, lease, ops, perms, remote, search, surface,
    MusicData, PlaybackOwner, QueueGuard,
};
pub mod context;
pub mod core_surface;
mod data_impl;
pub use data_impl::{effective_play_mode, effective_queue_form};
pub mod from_ctx;
pub mod query_modes;
pub(crate) mod queue_logged;
pub mod resume;
pub use context::QueryContext;
pub mod queue {
    pub use super::queue_logged::{
        label_of, list_reply_line, queue_into, queue_keyword_list_back, queue_keyword_list_next,
        queue_resolved_list_back, queue_resolved_list_next, queue_track_back, queue_track_front,
        reserve_and_resolve, reserve_track, settle, truncate_label, ListOutcome, PlayTrace,
        PlayedInto, LABEL_MAX,
    };
    pub use crack_music::music::queue::{
        _queue_track_ready_back, build_anonymous_track, build_track, enqueue_input_back,
        enqueue_playing_back, enqueue_resolved_tracks_at, enqueue_resolved_tracks_back,
        enqueue_resolved_tracks_into, enqueue_saved_runs, force_skip_top_track, get_mode, get_msg,
        new_track, pause_queue, play_theme_beside_queue, preload_from_metadata, preload_time,
        query_is_blank, queue_resolved_track_back, queue_track_ready_front, remove_at,
        remove_by_id, seek_current, set_current_volume, stop_queue, ListLoad, QueuedTrack,
        SavedRun, TrackReadyData,
    };
}
pub mod query {
    pub use super::query_modes::query_type_from_url;
    pub use crack_music::music::query::{
        play_all_plan, spotify_query, ListingCap, ListingShortfall, NewQueryType, PlayAll, Queries,
        ResolvedQuery, SpotifyQuery, DEFAULT_PLAYLIST_LIMIT,
    };
}
pub(crate) use query::NewQueryType;
