pub use crack_music::music::{
    audit, audit_view, autoplay, connected, disconnect, lease, ops, perms, remote, search, surface,
    MusicData, PlaybackOwner, QueueGuard,
};
pub mod core_surface;
mod data_impl;
pub use data_impl::{effective_play_mode, effective_queue_form};
pub mod from_ctx;
pub mod query_modes;
pub(crate) mod queue_logged;
pub mod resume;
pub mod queue {
    pub use super::queue_logged::{
        label_of, list_reply_line, queue_into, queue_keyword_list, queue_resolved_list,
        reserve_and_resolve, reserve_track, say_list_end, settle, tell_privately, truncate_label,
        ListOutcome, Notes, PlayTrace, PlayedInto, LABEL_MAX,
    };
    pub use crack_music::music::queue::{
        build_anonymous_track, build_track, enqueue_playing_back, enqueue_resolved_tracks_back,
        enqueue_resolved_tracks_into, enqueue_saved_runs, enqueue_track_back, force_skip_top_track,
        new_track, pause_queue, play_clip_beside_queue, play_theme_beside_queue,
        preload_from_metadata, preload_time, remove_at, remove_by_id, seek_current,
        set_current_volume, stop_queue, stop_queue_saved, ListLoad, QueuedTrack, SavedRun,
    };
}
pub mod query {
    pub use super::query_modes::query_type_from_url;
    pub use crack_music::music::query::{
        spotify_query, ListOrder, ListingCap, ListingShortfall, NewQueryType, ResolvedQuery,
        SpotifyQuery, DEFAULT_PLAYLIST_LIMIT,
    };
}
pub(crate) use query::NewQueryType;
