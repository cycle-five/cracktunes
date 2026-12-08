#![expect(
    clippy::disallowed_types,
    reason = "the queue module is one of the few allowed to name songbird track types; everything else reads through music::playing and music::view"
)]
use crate::{
    music::playing::{entry_of, view_of, PlayingTrack},
    music::track_data::{track_data, TrackData},
    music::view::{QueueEntry, QueueView},
    music::{
        audit::{Action, AddAt, TrackRef},
        QueueGuard,
    },
};
use crack_common::errors::CrackedError;
use crack_testing::ResolvedTrack;
use crack_types::{Mode, NewAuxMetadata};
use rand::RngExt;
use serenity::{all::UserId, small_fixed_array::FixedString};
use songbird::{
    input::{AuxMetadata, Input as SongbirdInput},
    tracks::{Track, TrackHandle, TrackQueue, TrackResult},
    Call,
};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, MutexGuard};

/// songbird's own queue on a locked call, for the reads and audited primitives
/// of this crate only. Everything else reads through `music::playing`.
#[expect(
    clippy::disallowed_methods,
    reason = "the one accessor to songbird's queue; `Driver::queue` is banned so that no reader bypasses music::playing"
)]
pub(crate) fn songbird_queue(call: &Call) -> &TrackQueue {
    call.queue()
}

/// Takes a resolved track and queues it to the back of the queue.
/// Returns a snapshot of the new queue.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
/// # Errors
/// Returns a [`CrackedError`] if the track cannot be queued.
/// Can fail during the search itself, or when adding the metadata to the track,
/// or when adding the track to the internal queue.
pub async fn queue_resolved_track_back(
    guard: &QueueGuard,
    call: &Arc<Mutex<Call>>,
    track_resolved: ResolvedTrack<'static>,
    http_client: reqwest::Client,
) -> Result<QueueView, CrackedError> {
    // Through `build_track`, not a second copy of it. This function used to
    // construct its own `RustyYoutubeSearch` inline, which is why fixing the
    // source in `build_track` fixed `/gp` and left `/play` still silent.
    let track = build_track(&track_resolved, &http_client)?;
    let mut handler = call.lock().await;
    let track_handle = enqueue(&mut handler, track, preload_time(&track_resolved));
    record_add(guard, &handler, &[track_handle], AddAt::Back);
    // .enqueue_input(Into::<SongbirdInput>::into(track))
    let new_q = songbird_queue(&handler).current_queue();
    let channel = handler.current_channel();
    drop(handler);
    // if let Some(metadata) = track_resolved.metadata {
    //     set_track_handle_metadata(&mut track_handle, metadata.clone()).await?;
    // }
    // set_track_handle_requesting_user(&mut track_handle, track_resolved.user_id).await?;

    Ok(view_of(channel, &new_q).await)
}

/// Build the songbird [`Track`] for an already-resolved track.
///
/// This performs no I/O: [`YoutubeDl`] is a lazy [`Compose`], so yt-dlp is not
/// run and the stream is not opened until the track reaches the front of the
/// queue.
///
/// Every playback path goes through here. Two of them used to build their own
/// source inline instead, which is how `/play` stayed broken after `/gp` was
/// fixed -- keep it that way.
///
/// [`Compose`]: songbird::input::Compose
pub fn build_track(
    resolved: &ResolvedTrack<'static>,
    http_client: &reqwest::Client,
) -> Result<QueuedTrack, CrackedError> {
    // yt-dlp, not rusty_ytdl. rusty_ytdl resolves fine but the googlevideo URL
    // it hands back is rejected: `c=ANDROID` fetches 403, songbird gets an empty
    // stream, and symphonia reports it as "no suitable format reader found",
    // which reads like a codec problem and is not one. yt-dlp negotiates a
    // client whose URL actually serves (`c=VISIONOS` at the time of writing) and
    // keeps up with YouTube's changes, which is the whole reason it exists.
    //
    // Needs `yt-dlp` on PATH -- see the Dockerfile, and note it must be the musl
    // build on this Alpine base.
    let ytdl = crack_types::ytdl_for_url(http_client.clone(), &resolved.get_url())?;
    Ok(new_track(
        ytdl.into(),
        resolved.metadata.clone(),
        Some(resolved.user_id),
    ))
}

/// When to start loading the *next* track, given what we already know about this
/// one.
///
/// # 🪤 This exists to keep yt-dlp out of the guard
///
/// `Call::enqueue` (songbird `driver/mod.rs:301`) calls
/// `TrackQueue::get_preload_time`, which does
/// `Input::Lazy(rec).aux_metadata().await` purely to read the duration.
/// [`build_track`] hands songbird a `YoutubeDl` with `metadata: None`, so that
/// `aux_metadata` falls through to `query(1)` and **spawns yt-dlp** -- 1-3s, per
/// track, inside the enqueue, inside the [`QueueGuard`]. A 20-track playlist
/// paid it twenty times and made a second `/play` in the same guild wait out
/// every one of them.
///
/// songbird's `YoutubeDl::metadata` is private with no setter on the pinned rev
/// (`3fe7289`), so it cannot be primed; `enqueue_with_preload` is the way out.
/// This computes exactly what `get_preload_time` would have -- duration minus
/// five seconds -- from the [`ResolvedTrack`] metadata resolution already
/// produced, so preload is preserved rather than disabled.
///
/// `None` (no metadata, or metadata with no duration) disables preload for that
/// track: it is readied when the previous one ends instead of five seconds
/// early. That is a small gap, not a failure, and it is what songbird itself
/// falls back to when the query yields no duration.
pub fn preload_time(resolved: &ResolvedTrack<'_>) -> Option<Duration> {
    preload_from_metadata(resolved.metadata.as_ref())
}

/// [`preload_time`] for the paths that hold [`AuxMetadata`] rather than a
/// [`ResolvedTrack`]. The five seconds is songbird's own figure, from
/// `TrackQueue::get_preload_time`.
pub fn preload_from_metadata(meta: Option<&AuxMetadata>) -> Option<Duration> {
    meta.and_then(|meta| meta.duration)
        .map(|d| d.saturating_sub(Duration::from_secs(5)))
}

/// What one enqueue call put into the queue.
///
/// 🔑 Deliberately NOT the whole queue. `enqueue_resolved_tracks_back` used to
/// return `handler.queue().current_queue()` *after* enqueueing, so two
/// concurrent `/play` calls both read the post-both state and both replies
/// listed both sets of songs -- #333, reported as "one of the songs got queued
/// twice". A reply built from what *this* call inserted cannot be corrupted by
/// a concurrent one.
#[derive(Debug, Clone)]
pub struct Inserted {
    /// The entries this call added, in the order they were added.
    pub entries: Vec<QueueEntry>,
}

impl Inserted {
    /// How many tracks this call added.
    #[must_use]
    pub fn count(&self) -> usize {
        self.entries.len()
    }
}

/// Queue a batch of resolved tracks to the back of the queue.
///
/// Takes the call lock once for the whole batch instead of once per track,
/// which matters when a playlist adds tens of tracks at a time.
///
/// Returns only what THIS call inserted -- see [`Inserted`]. Callers that also
/// want a whole-queue snapshot (to redraw a queue message, say) take it
/// explicitly and separately; see #333.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
pub async fn enqueue_resolved_tracks_back(
    guard: &QueueGuard,
    call: &Arc<Mutex<Call>>,
    tracks: Vec<ResolvedTrack<'static>>,
    http_client: reqwest::Client,
) -> Result<Inserted, CrackedError> {
    let mut handler = call.lock().await;
    let mut handles = Vec::with_capacity(tracks.len());
    for resolved in &tracks {
        match build_track(resolved, &http_client) {
            // An explicit preload, not a derived one: see [`enqueue`]. This is
            // the loop that made it matter -- a 20-track playlist ran yt-dlp
            // twenty times here, under the guard, before this.
            Ok(track) => handles.push(enqueue(&mut handler, track, preload_time(resolved))),
            Err(e) => tracing::warn!("Failed to enqueue {}: {e}", resolved.get_url()),
        }
    }
    record_add(guard, &handler, &handles, AddAt::Back);
    let mut entries = Vec::with_capacity(handles.len());
    for handle in &handles {
        entries.push(entry_of(handle).await);
    }
    Ok(Inserted { entries })
}

/// Queue a batch of resolved tracks so the first lands at `offset` in the
/// queue and the rest follow it. As [`enqueue_resolved_tracks_back`], but each
/// track is moved from the back into place; the audit row is
/// [`AddAt::Index`]`(offset)`.
///
/// One call lock for the whole insert. The `Compose` per track is lazy, but
/// [`enqueue`] is not unless given the explicit preload from [`preload_time`].
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild.
#[expect(
    clippy::disallowed_methods,
    reason = "an audited primitive: records below; see clippy.toml"
)]
pub async fn enqueue_resolved_tracks_at(
    guard: &QueueGuard,
    call: &Arc<Mutex<Call>>,
    tracks: Vec<ResolvedTrack<'static>>,
    http_client: reqwest::Client,
    offset: usize,
) -> Inserted {
    let mut handler = call.lock().await;
    let mut handles = Vec::with_capacity(tracks.len());
    for (idx, resolved) in tracks.iter().enumerate() {
        let track = match build_track(resolved, &http_client) {
            Ok(track) => track,
            Err(e) => {
                tracing::warn!("Failed to build track {}: {e}", resolved.get_url());
                continue;
            },
        };
        handles.push(enqueue(&mut handler, track, preload_time(resolved)));
        handler.queue().modify_queue(|q| {
            if let Some(back) = q.pop_back() {
                q.insert((idx + offset).min(q.len()), back);
            }
        });
    }
    record_add(guard, &handler, &handles, AddAt::Index(offset));
    let mut entries = Vec::with_capacity(handles.len());
    for handle in &handles {
        entries.push(entry_of(handle).await);
    }
    Inserted { entries }
}

/// Queue one resolved track to play next: behind the playing track, ahead of
/// everything else. Returns its entry.
///
/// The move happens under the same call lock as the enqueue, so nothing can
/// land between them. With nothing after the playing track (or nothing
/// playing) the new track is already next, and stays where it went in, as
/// `/playnext` does.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. Takes no ctx and so cannot log; its caller, `ops::add`, sends its
/// own play-log message.
#[expect(
    clippy::disallowed_methods,
    reason = "an audited primitive: records below; see clippy.toml"
)]
pub async fn enqueue_resolved_track_next(
    guard: &QueueGuard,
    call: &Arc<Mutex<Call>>,
    track: ResolvedTrack<'static>,
    http_client: reqwest::Client,
) -> Result<QueueEntry, CrackedError> {
    let built = build_track(&track, &http_client)?;
    let mut handler = call.lock().await;
    let handle = enqueue(&mut handler, built, preload_time(&track));
    if handler.queue().len() >= 3 {
        handler.queue().modify_queue(|q| {
            if let Some(back) = q.pop_back() {
                q.insert(1, back);
            }
        });
    }
    record_add(guard, &handler, std::slice::from_ref(&handle), AddAt::Front);
    Ok(entry_of(&handle).await)
}

/// Data needed to queue a track.
/// TODO: This is mostly become redundant with ResolvedTrack, need to clean this up.
pub struct TrackReadyData {
    pub source: SongbirdInput,
    pub metadata: NewAuxMetadata,
    pub user_id: Option<UserId>,
    pub username: Option<String>,
}

/// A songbird [`Track`] that carries the [`TrackData`] every reader expects.
///
/// Only [`new_track`] makes one, and only [`enqueue`] queues one. `clippy.toml`
/// bans songbird's `Track` constructors and every songbird method that queues
/// or plays a bare `Track` or `Input`, so a track built any other way -- the
/// blanket `Track::from(input)` cannot be banned -- has nowhere to go.
pub struct QueuedTrack(Track);

/// Build a [`QueuedTrack`]: the crate's one songbird `Track` constructor.
///
/// 🪤 `/queue`, `/nowplaying`, `/lyrics` and autoplay's refill read every
/// queued track through `TrackHandle::data::<TrackData>()`, which panics on a
/// track built any other way: `Track::from(input)` attaches `()`. Writing the
/// data in after enqueueing reads it first and panics the same way. Until
/// v0.12.1 `/play mode:next` and autoplay each built their track like that, and
/// autoplay's panic took songbird's event task for the call down with it.
///
/// A track with no requester (autoplay's) is recorded as user 1, as it always
/// has been.
#[allow(clippy::disallowed_methods)]
pub fn new_track(
    source: SongbirdInput,
    metadata: Option<AuxMetadata>,
    requester: Option<UserId>,
) -> QueuedTrack {
    let data = TrackData::new().with_user_id(requester.unwrap_or(UserId::new(1)));
    let data = match metadata {
        Some(metadata) => data.with_metadata(metadata),
        None => data,
    };
    // Every queued track passes here, so this is where a refused stream URL
    // gets its second try: see `sources::retry`.
    QueuedTrack(Track::new_with_data(
        crate::sources::retry::retry_refused(source),
        data,
    ))
}

/// Put a [`QueuedTrack`] at the back of `call`'s queue.
///
/// **The crate's only way into a songbird queue**; `clippy.toml` bans the rest
/// (see [`QueuedTrack`]).
///
/// `preload` is explicit rather than left to songbird, which derives it by
/// reading the duration back off the input -- and for a lazy source that runs
/// yt-dlp, under the queue guard. See [`preload_time`].
#[allow(clippy::disallowed_methods)]
pub fn enqueue(call: &mut Call, track: QueuedTrack, preload: Option<Duration>) -> TrackHandle {
    call.enqueue_with_preload(track.0, preload)
}

/// The songbird track for [`play_beside_queue`]: `track` under the caller's
/// `uuid`, at `volume` (the guild's music volume).
fn beside_queue(track: QueuedTrack, uuid: uuid::Uuid, volume: f32) -> Track {
    track.0.uuid(uuid).volume(volume)
}

/// Play `track` over `call`'s queue rather than in it: a walk-on theme, mixed
/// with whatever the queue plays and gone when it ends. It is a
/// [`QueuedTrack`], so a reader that meets it finds its [`TrackData`], but it
/// is not queued: the queue's order, its audit log and `/queue` never see it.
/// `uuid` is the track's id, chosen by the caller so it can be marked before
/// the track exists (see `handlers::track_end::without_themes`). It plays at
/// `volume`, the guild's music volume.
#[expect(
    clippy::disallowed_methods,
    reason = "a walk-on theme is mixed beside the queue on purpose; it carries TrackData (new_track)"
)]
fn play_beside_queue(
    call: &mut Call,
    track: QueuedTrack,
    uuid: uuid::Uuid,
    volume: f32,
) -> TrackHandle {
    call.play(beside_queue(track, uuid, volume))
}

/// [`play_beside_queue`], returning the [`PlayingTrack`] and not songbird's
/// handle.
pub fn play_theme_beside_queue(
    call: &mut Call,
    track: QueuedTrack,
    uuid: uuid::Uuid,
    volume: f32,
) -> PlayingTrack {
    PlayingTrack::new(play_beside_queue(call, track, uuid, volume))
}

/// Title and URL of a queued track, read without waiting.
///
/// The primitives run inside `modify_queue`'s synchronous closure, so this
/// uses `try_read`. The metadata lock is written once, as the track is built,
/// so contention is not expected; if it happens, the track is recorded without
/// a title rather than the queue waiting.
#[must_use]
pub(crate) fn track_ref(track: &TrackHandle) -> TrackRef {
    let data = track_data(track);
    let (title, url) = match data.aux_metadata.try_read() {
        Ok(meta) => (
            meta.as_ref().and_then(|m| m.title.clone()),
            meta.as_ref().and_then(|m| m.source_url.clone()),
        ),
        Err(_) => (None, None),
    };
    TrackRef { title, url }
}

/// Record one `Add` for everything a single entry-point call queued. Nothing
/// queued, nothing recorded.
pub fn record_add(guard: &QueueGuard, handler: &Call, handles: &[TrackHandle], at: AddAt) {
    if handles.is_empty() {
        return;
    }
    guard.record(
        handler.current_channel(),
        Action::Add {
            tracks: handles.iter().map(track_ref).collect(),
            at,
        },
    );
}

/// Pushes a track to the front of the queue, after readying it.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
#[expect(
    clippy::disallowed_methods,
    reason = "an audited primitive: records below; see clippy.toml"
)]
pub async fn queue_track_ready_front(
    guard: &QueueGuard,
    call: &Arc<Mutex<Call>>,
    ready_track: TrackReadyData,
) -> Result<QueueView, CrackedError> {
    let TrackReadyData {
        source,
        metadata,
        user_id,
        ..
    } = ready_track;
    // An explicit preload: see [`enqueue`]. The readied metadata is right
    // here, so songbird never has to go and ask.
    let preload = preload_from_metadata(Some(&metadata.0));
    let track = new_track(source, Some(metadata.into()), user_id);
    let mut handler = call.lock().await;
    let track_handle = enqueue(&mut handler, track, preload);
    let new_q = handler.queue().current_queue();
    // Zeroth index: Currently playing track
    // First index: Current next track
    // Second index onward: Tracks to be played, we get in here most likely,
    // but if we're in one of the first two we don't want to do anything.
    if new_q.len() >= 3 {
        handler.queue().modify_queue(|queue| {
            let back = queue.pop_back().unwrap();
            queue.insert(1, back);
        });
    }

    record_add(guard, &handler, &[track_handle], AddAt::Front);
    // The snapshot from before the move, as this has always returned.
    let channel = handler.current_channel();
    drop(handler);
    Ok(view_of(channel, &new_q).await)
}

/// Pushes a track to the back of the queue, after readying it.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
pub async fn _queue_track_ready_back(
    guard: &QueueGuard,
    call: &Arc<Mutex<Call>>,
    ready_track: TrackReadyData,
) -> Result<QueueView, CrackedError> {
    let mut handler = call.lock().await;

    let TrackReadyData {
        source,
        metadata,
        user_id,
        ..
    } = ready_track;

    // Computed before `metadata` is moved into the track below.
    let preload = preload_from_metadata(Some(&metadata.0));
    let track = new_track(source, Some(metadata.into()), user_id);
    let track_handle = enqueue(&mut handler, track, preload);
    record_add(guard, &handler, &[track_handle], AddAt::Back);
    let new_q = songbird_queue(&handler).current_queue();
    let channel = handler.current_channel();
    drop(handler);

    Ok(view_of(channel, &new_q).await)
}

/// Drop everything from `from` onward, stopping each track. Used by `/clear`.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
#[expect(
    clippy::disallowed_methods,
    reason = "an audited primitive: records below; see clippy.toml"
)]
pub fn clear_from(guard: &QueueGuard, handler: &Call, from: usize) {
    let removed = handler.queue().modify_queue(|v| {
        let mut removed = 0;
        v.drain(from..).for_each(|x| {
            let _ = x.stop();
            drop(x);
            removed += 1;
        });
        removed
    });
    if removed > 0 {
        guard.record(handler.current_channel(), Action::Clear { removed });
    }
}

/// Drop `count` tracks after the currently-playing one. Used by `/skip`.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
#[expect(
    clippy::disallowed_methods,
    reason = "an audited primitive: records below; see clippy.toml"
)]
pub fn drain_after_current(guard: &QueueGuard, handler: &Call, count: usize) {
    let removed = handler.queue().modify_queue(|v| {
        let end = (1 + count).min(v.len());
        if end <= 1 {
            return 0;
        }
        v.drain(1..end).count()
    });
    if removed > 0 {
        guard.record(handler.current_channel(), Action::Clear { removed });
    }
}

/// Reorder the queue behind the currently-playing track. Used by `/shuffle`.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
#[expect(
    clippy::disallowed_methods,
    reason = "an audited primitive: records below; see clippy.toml"
)]
pub fn shuffle_behind_current(guard: &QueueGuard, handler: &Call) {
    let count = handler.queue().modify_queue(|queue| {
        // Fewer than two upcoming tracks cannot be reordered.
        let upcoming = queue.len().saturating_sub(1);
        if upcoming < 2 {
            return 0;
        }
        // skip the first track on queue because it's being played
        fisher_yates(queue.make_contiguous()[1..].as_mut(), &mut rand::rng());
        upcoming
    });
    if count >= 2 {
        guard.record(handler.current_channel(), Action::Shuffle { count });
    }
}

/// Move a track from one queue index to another. Used by `/movesong`.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
#[expect(
    clippy::disallowed_methods,
    reason = "an audited primitive: records below; see clippy.toml"
)]
pub fn move_track(guard: &QueueGuard, handler: &Call, at: usize, to: usize) {
    if at == to {
        return;
    }
    let track = handler.queue().modify_queue(|queue| {
        // The caller verifies both indices are in range before calling.
        let song = queue.remove(at).expect("index out of bounds");
        let moved = track_ref(&song.handle());
        queue.insert(to, song);
        moved
    });
    guard.record(
        handler.current_channel(),
        Action::Move {
            track,
            from: at,
            to,
        },
    );
}

/// Move a track, named by its id, to a position among the upcoming tracks.
/// Used by the web dashboard, whose view of the queue can be seconds old:
/// an index would move whichever track now sits there, an id cannot.
///
/// `to_upcoming` is 0-based among the tracks after the one playing and is
/// clamped into range; the position actually used is returned. The playing
/// track never moves, and an id no longer queued moves nothing.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
#[expect(
    clippy::disallowed_methods,
    reason = "an audited primitive: records below; see clippy.toml"
)]
pub fn move_track_by_id(
    guard: &QueueGuard,
    handler: &Call,
    id: uuid::Uuid,
    to_upcoming: usize,
) -> Result<usize, crate::music::remote::MoveRefused> {
    use crate::music::remote::MoveRefused;
    let (at, to, track) = handler.queue().modify_queue(|queue| {
        let at = queue
            .iter()
            .position(|q| q.uuid() == id)
            .ok_or(MoveRefused::Absent)?;
        if at == 0 {
            return Err(MoveRefused::NowPlaying);
        }
        // `at >= 1` means at least two tracks, so the range is never empty.
        let to = to_upcoming.saturating_add(1).clamp(1, queue.len() - 1);
        let track = queue.remove(at).expect("the position came from this queue");
        let moved = track_ref(&track.handle());
        queue.insert(to, track);
        Ok((at, to, moved))
    })?;
    if at != to {
        guard.record(
            handler.current_channel(),
            Action::Move {
                track,
                from: at - 1,
                to: to - 1,
            },
        );
    }
    Ok(to - 1)
}

/// Remove one track by queue index. Used by `/remove`.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
#[expect(
    clippy::disallowed_methods,
    reason = "an audited primitive: records below; see clippy.toml"
)]
pub fn remove_at(guard: &QueueGuard, handler: &Call, index: usize) {
    let removed = handler.queue().modify_queue(|v| {
        v.remove(index).map(|track| {
            let gone = track_ref(&track.handle());
            let _ = track.stop();
            gone
        })
    });
    if let Some(track) = removed {
        guard.record(handler.current_channel(), Action::Remove { track, index });
    }
}

/// Remove the track with `id`, wherever it is (the playing one included), if it
/// is still queued. Looks the index up and removes under one hold of the
/// queue, so a track songbird drops meanwhile cannot shift the removal onto a
/// neighbour. Returns whether anything was removed.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild.
#[expect(
    clippy::disallowed_methods,
    reason = "an audited primitive: records below; see clippy.toml"
)]
pub fn remove_by_id(guard: &QueueGuard, handler: &Call, id: uuid::Uuid) -> bool {
    let removed = handler.queue().modify_queue(|v| {
        let index = v.iter().position(|t| t.uuid() == id)?;
        v.remove(index).map(|track| {
            let gone = track_ref(&track.handle());
            let _ = track.stop();
            (gone, index)
        })
    });
    match removed {
        Some((track, index)) => {
            guard.record(handler.current_channel(), Action::Remove { track, index });
            true
        },
        None => false,
    }
}

/// Stop everything in the queue. Used by `/gp start`, `/gp end` and the abort
/// path.
///
/// Takes the already-locked `handler` rather than the `Arc<Mutex<Call>>`, like
/// the other synchronous helpers above: two of its three callers read
/// `queue().is_empty()` under the same lock to report what they cleared, and a
/// helper that re-locked internally would deadlock them.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
///
/// # 🪤 This fires `TrackEvent::End`
///
/// `stop()` queues the `End` rather than firing it inline, and songbird's event
/// task dispatches handlers inline. So a handler that awaits `lock_queue` parks
/// that task until this caller's guard drops -- release it before anything slow
/// (Discord HTTP, resolution, the database), never after.
#[expect(
    clippy::disallowed_methods,
    reason = "an audited primitive: records below; see clippy.toml"
)]
pub fn stop_queue(guard: &QueueGuard, handler: &Call) {
    let removed = handler.queue().len();
    handler.queue().stop();
    if removed > 0 {
        guard.record(handler.current_channel(), Action::Stop { removed });
    }
}

/// Pause the queue. Used by `/pause` and by autopause in the global track-end
/// handler.
///
/// Same `&Call` shape as [`stop_queue`]. The failure is handed back rather than
/// swallowed, because the two callers want opposite things with it: `/pause`
/// has a user to tell, autopause does not.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
#[expect(
    clippy::disallowed_methods,
    reason = "an audited primitive: records below; see clippy.toml"
)]
pub fn pause_queue(guard: &QueueGuard, handler: &Call) -> TrackResult<()> {
    // songbird answers Ok on an empty queue, and autopause lands here after
    // every session: nothing paused, so nothing to record.
    if handler.queue().current().is_none() {
        return Ok(());
    }
    handler.queue().pause()?;
    guard.record(handler.current_channel(), Action::Pause);
    Ok(())
}

/// Resume the queue. Used by `/resume`.
///
/// Same `&Call` shape as [`stop_queue`].
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. 🔴 That is not belt-and-braces here: `/resume` was in neither
/// `GP_BLOCKED_COMMANDS` nor the funnel, so it was the one queue mutation a
/// user could still land on a running `/gp` round. The guard is what closes it;
/// the blocklist entry added alongside only makes the refusal arrive earlier.
#[expect(
    clippy::disallowed_methods,
    reason = "an audited primitive: records below; see clippy.toml"
)]
pub fn resume_queue(guard: &QueueGuard, handler: &Call) -> TrackResult<()> {
    // As in `pause_queue`: nothing to resume is not a change.
    if handler.queue().current().is_none() {
        return Ok(());
    }
    handler.queue().resume()?;
    guard.record(handler.current_channel(), Action::Resume);
    Ok(())
}

/// Enqueue an already-built [`QueuedTrack`] at the back of the queue, returning
/// its handle. Used by `/gp` to play a round's song.
///
/// Returns the [`TrackHandle`] rather than a queue snapshot because the caller
/// arms per-track event handlers on it; [`queue_resolved_track_back`] is the
/// snapshot-returning shape.
///
/// `preload` is passed explicitly rather than letting songbird derive it,
/// because deriving it spawns yt-dlp inside the guard -- see [`preload_time`],
/// which is how the caller should compute this.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
async fn enqueue_track_back(
    guard: &QueueGuard,
    call: &Arc<Mutex<Call>>,
    track: QueuedTrack,
    preload: Option<Duration>,
) -> TrackHandle {
    let mut handler = call.lock().await;
    let handle = enqueue(&mut handler, track, preload);
    record_add(guard, &handler, std::slice::from_ref(&handle), AddAt::Back);
    handle
}

/// [`enqueue_track_back`], returning the [`PlayingTrack`] and not songbird's
/// handle. The same audit row.
pub async fn enqueue_playing_back(
    guard: &QueueGuard,
    call: &Arc<Mutex<Call>>,
    track: QueuedTrack,
    preload: Option<Duration>,
) -> PlayingTrack {
    PlayingTrack::new(enqueue_track_back(guard, call, track, preload).await)
}

/// Enqueue an already-resolved songbird [`Input`](SongbirdInput) at the back of
/// the queue, returning its handle. Used by autoplay in the global track-end
/// handler.
///
/// `preload` is passed explicitly for the same reason as
/// [`enqueue_track_back`]: `enqueue_input` would derive it by spawning yt-dlp
/// under the guard. The caller has the resolved metadata and can supply it.
///
/// `metadata` goes into the track as it is built, not afterwards: see
/// [`new_track`]. An autoplayed track has no requester.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
pub async fn enqueue_input_back(
    guard: &QueueGuard,
    call: &Arc<Mutex<Call>>,
    source: SongbirdInput,
    metadata: Option<AuxMetadata>,
    preload: Option<Duration>,
) -> QueueEntry {
    let mut handler = call.lock().await;
    let handle = enqueue(&mut handler, new_track(source, metadata, None), preload);
    record_add(guard, &handler, std::slice::from_ref(&handle), AddAt::Back);
    entry_of(&handle).await
}

/// Do the actual skipping of the top track.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
#[expect(
    clippy::disallowed_methods,
    reason = "an audited primitive: records below; see clippy.toml"
)]
pub async fn force_skip_top_track(
    guard: &QueueGuard,
    handler: &MutexGuard<'_, Call>,
) -> Result<QueueView, CrackedError> {
    // this is an odd sequence of commands to ensure the queue is properly updated
    // apparently, skipping/stopping a track takes a while to remove it from the queue
    // also, manually removing tracks doesn't trigger the next track to play
    // so first, stop the top song, manually remove it and then resume playback
    // #480: the caller saw something playing, but a track that ends on its own
    // in between empties the queue first. Nothing left to stop is already
    // skipped; everything below is safe on an empty queue.
    let skipped = handler.queue().current().map(|track| {
        // Named before the stop and the dequeue: it is the track that was playing.
        let named = track_ref(&track);
        track.stop().ok();
        named
    });
    let _ = handler.queue().dequeue(0);
    handler.queue().resume().ok();
    if let Some(track) = skipped {
        guard.record(
            handler.current_channel(),
            Action::Skip { track: Some(track) },
        );
    }

    // From the handles already in hand: the caller holds the `Call` lock.
    Ok(view_of(handler.current_channel(), &handler.queue().current_queue()).await)
}

/// Shuffle `values` in place using the Fisher-Yates algorithm.
fn fisher_yates<T, R>(values: &mut [T], mut rng: R)
where
    R: rand::Rng + Sized,
{
    let mut index = values.len();
    while index >= 2 {
        index -= 1;
        values.swap(index, rng.random_range(0..(index + 1)));
    }
}

/// Get the play mode and the message from the parameters to the play command.
// TODO: There is a lot of cruft in this from the older version of this. Clean it up.
#[tracing::instrument]
pub fn get_mode(
    is_prefix: bool,
    msg: Option<FixedString>,
    mode: Option<FixedString>,
) -> (Mode, FixedString) {
    let opt_mode = mode.clone();
    if is_prefix {
        let asdf2 = msg
            .clone()
            .map(|s| s.replace("query_or_url:", ""))
            .unwrap_or_default();
        let asdf = asdf2.split_whitespace().next().unwrap_or_default();
        let mode = if asdf.starts_with("next") {
            Mode::Next
        } else if asdf.starts_with("all") {
            Mode::All
        } else if asdf.starts_with("shuffle") {
            Mode::Shuffle
        } else if asdf.starts_with("reverse") {
            Mode::Reverse
        } else if asdf.starts_with("jump") {
            Mode::Jump
        } else if asdf.starts_with("downloadmkv") {
            Mode::DownloadMKV
        } else if asdf.starts_with("downloadmp3") {
            Mode::DownloadMP3
        } else if asdf.starts_with("search") {
            Mode::Search
        } else {
            Mode::End
        };
        if mode != Mode::End {
            let s = msg.clone().unwrap_or_default();
            let s2 = s.splitn(2, char::is_whitespace).last().unwrap();
            (mode, FixedString::from_str(s2).expect("wtf?"))
        } else {
            (
                Mode::End,
                FixedString::from_str(&msg.unwrap_or_default()).expect("wtf?"),
            )
        }
    } else {
        let mode = match opt_mode
            .clone()
            .map(|s| s.replace("query_or_url:", ""))
            .unwrap_or_default()
            .as_str()
        {
            "next" => Mode::Next,
            "all" => Mode::All,
            "reverse" => Mode::Reverse,
            "shuffle" => Mode::Shuffle,
            "jump" => Mode::Jump,
            "downloadmkv" => Mode::DownloadMKV,
            "downloadmp3" => Mode::DownloadMP3,
            "search" => Mode::Search,
            _ => Mode::End,
        };
        (
            mode,
            FixedString::from_str(&msg.unwrap_or_default()).expect("wtf?"),
        )
    }
}

/// Parses the msg variable from the parameters to the play command.
/// Due to the way that the way the poise library works with auto filling them
/// based on types, it could be kind of mangled if the prefix version of the
/// command is used.
// TODO: Old and crufty. Clean up.
#[tracing::instrument]
pub fn get_msg(
    mode: Option<String>,
    query_or_url: Option<String>,
    is_prefix: bool,
) -> Option<String> {
    let step1 = query_or_url.clone().map(|s| s.replace("query_or_url:", ""));
    if is_prefix {
        match (mode
            .clone()
            .map(|s| s.replace("query_or_url:", ""))
            .unwrap_or_default()
            + " "
            + &step1.unwrap_or("".to_string()))
            .trim()
        {
            "" => None,
            x => Some(x.to_string()),
        }
    } else {
        step1
    }
}

#[cfg(test)]
mod test {
    use crack_types::{to_fixed, QueryType};

    use super::*;
    use crate::music::audit::Actor;
    use crate::music::audit::{AuditEvent, BotReason, TrackRef};
    use crate::music::ops::test_support::*;
    use crate::music::playing::queued;
    use crate::music::track_data::get_requesting_user;
    use crate::music::{MusicData, PlaybackOwner};

    /// Every queued track gets a second try at a refused stream URL.
    #[tokio::test]
    async fn a_queued_track_retries_a_refused_stream() {
        let (inner, calls) = crate::sources::retry::refuses_once();
        let track = new_track(SongbirdInput::Lazy(inner), None, None);
        let SongbirdInput::Lazy(mut source) = track.0.input else {
            panic!("still lazy");
        };
        assert!(source.create_async().await.is_ok());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A walk-on theme plays beside the queue: not in it, under the id the
    /// caller chose, and with the track data every reader expects.
    #[tokio::test]
    async fn a_theme_plays_beside_the_queue_under_its_own_id() {
        let call = offline_call();
        let id = uuid::Uuid::from_u128(42);
        let source = songbird::input::File::new("/nonexistent/theme.opus");
        let handle = {
            let mut h = call.lock().await;
            play_beside_queue(
                &mut h,
                new_track(source.into(), None, Some(UserId::new(9))),
                id,
                1.0,
            )
        };
        assert_eq!(handle.uuid(), id);
        assert!(queued(&*call.lock().await) == 0, "not queued");
        // TrackData is there: a reader gets an answer, not a panic.
        assert_eq!(
            get_requesting_user(&handle).await.ok(),
            Some(UserId::new(9))
        );
    }

    /// It plays at the guild's music volume, not songbird's 1.0.
    #[test]
    fn a_theme_track_carries_its_id_and_the_guild_volume() {
        let id = uuid::Uuid::from_u128(43);
        let source = songbird::input::File::new("/nonexistent/theme.opus");
        let track = beside_queue(new_track(source.into(), None, None), id, 0.3);
        assert_eq!((track.uuid, track.volume), (id, 0.3));
    }

    fn actor() -> Actor {
        Actor::bot(BotReason::Autopause)
    }

    fn next(rx: &mut tokio::sync::mpsc::Receiver<AuditEvent>) -> Action {
        rx.try_recv().expect("one record").action
    }

    fn t(i: usize) -> TrackRef {
        TrackRef {
            title: Some(format!("t{i}")),
            url: None,
        }
    }

    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "test fixture")]
    async fn each_primitive_records_exactly_what_it_did() {
        let (data, call, ids, mut rx) = queue_of(5).await;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        {
            let h = call.lock().await;
            move_track(&guard, &h, 3, 1);
            assert_eq!(
                next(&mut rx),
                Action::Move {
                    track: t(3),
                    from: 3,
                    to: 1
                }
            );
            remove_at(&guard, &h, 1);
            assert_eq!(
                next(&mut rx),
                Action::Remove {
                    track: t(3),
                    index: 1
                }
            );
            shuffle_behind_current(&guard, &h);
            assert_eq!(next(&mut rx), Action::Shuffle { count: 3 });
            pause_queue(&guard, &h).ok();
            assert_eq!(next(&mut rx), Action::Pause);
            resume_queue(&guard, &h).ok();
            assert_eq!(next(&mut rx), Action::Resume);
            clear_from(&guard, &h, 2);
            assert_eq!(next(&mut rx), Action::Clear { removed: 2 });
            stop_queue(&guard, &h);
            assert_eq!(next(&mut rx), Action::Stop { removed: 2 });
        }
        let _ = ids;
        assert!(rx.try_recv().is_err(), "nothing extra");
    }

    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "test fixture")]
    async fn draining_after_the_current_track_records_a_clear() {
        let (data, call, _ids, mut rx) = queue_of(4).await;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let h = call.lock().await;
        drain_after_current(&guard, &h, 2);
        assert_eq!(next(&mut rx), Action::Clear { removed: 2 });
    }

    #[tokio::test]
    async fn a_dashboard_move_records_upcoming_positions() {
        let (data, call, ids, mut rx) = queue_of(4).await;
        assert_eq!(move_in(&data, &call, ids[3], 0).await, Ok(0));
        assert_eq!(
            next(&mut rx),
            Action::Move {
                track: t(3),
                from: 2,
                to: 0
            }
        );
    }

    #[tokio::test]
    async fn a_batch_add_is_one_record_listing_every_track() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let data = MusicData {
            audit_tx: Some(tx),
            ..test_music_data()
        };
        let call = offline_call();
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let tracks = (0..3)
            .map(|i| {
                ResolvedTrack::new(QueryType::VideoLink(
                    "http://127.0.0.1:9/unreachable".to_owned(),
                ))
                .with_metadata(titled(&format!("t{i}")))
            })
            .collect::<Vec<_>>();
        let inserted = enqueue_resolved_tracks_back(&guard, &call, tracks, reqwest::Client::new())
            .await
            .expect("queued");
        assert_eq!(inserted.entries.len(), 3);
        assert_eq!(
            next(&mut rx),
            Action::Add {
                tracks: vec![t(0), t(1), t(2)],
                at: AddAt::Back
            }
        );
        assert!(rx.try_recv().is_err(), "one record, not three");
    }

    /// The tracks land at the offset, in the order given, and the audit log
    /// gets one `Add` naming the index.
    #[tokio::test]
    async fn enqueueing_at_an_offset_inserts_in_order_and_records_one_add() {
        let (data, call, _ids, mut rx) = queue_of(3).await;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let tracks = (0..2)
            .map(|i| {
                ResolvedTrack::new(QueryType::VideoLink(
                    "http://127.0.0.1:9/unreachable".to_owned(),
                ))
                .with_metadata(titled(&format!("n{i}")))
            })
            .collect::<Vec<_>>();
        let inserted =
            enqueue_resolved_tracks_at(&guard, &call, tracks, reqwest::Client::new(), 1).await;
        assert_eq!(inserted.entries.len(), 2);
        let titles = crate::music::playing::queue_view(&call)
            .await
            .entries
            .iter()
            .map(|e| e.title().map(str::to_owned))
            .collect::<Vec<_>>();
        assert_eq!(
            titles,
            ["t0", "n0", "n1", "t1", "t2"].map(|t| Some(t.to_owned()))
        );
        assert_eq!(
            next(&mut rx),
            Action::Add {
                tracks: vec![
                    TrackRef {
                        title: Some("n0".into()),
                        url: None
                    },
                    TrackRef {
                        title: Some("n1".into()),
                        url: None
                    }
                ],
                at: AddAt::Index(1)
            }
        );
        assert!(rx.try_recv().is_err(), "one record, not two");
    }

    #[tokio::test]
    async fn removing_by_id_records_one_remove_and_an_unknown_id_records_nothing() {
        let (data, call, ids, mut rx) = queue_of(3).await;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let h = call.lock().await;
        assert!(remove_by_id(&guard, &h, ids[1]));
        assert_eq!(
            next(&mut rx),
            Action::Remove {
                track: t(1),
                index: 1
            }
        );
        assert!(!remove_by_id(&guard, &h, uuid::Uuid::new_v4()));
        assert!(rx.try_recv().is_err(), "an unknown id records nothing");
        assert_eq!(queued(&h), 2);
    }

    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "test fixture")]
    async fn no_ops_record_nothing() {
        let (data, call, _ids, mut rx) = queue_of(1).await;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        {
            let h = call.lock().await;
            move_track(&guard, &h, 0, 0);
            clear_from(&guard, &h, 1);
            drain_after_current(&guard, &h, 3);
            shuffle_behind_current(&guard, &h);
            remove_at(&guard, &h, 7);
        }
        assert!(rx.try_recv().is_err());
        let empty = offline_call();
        let h = empty.lock().await;
        stop_queue(&guard, &h);
        force_skip_top_track(&guard, &h).await.unwrap();
        // songbird answers Ok to pause/resume on an empty queue (autopause
        // does this after every session); that is not a change.
        pause_queue(&guard, &h).unwrap();
        resume_queue(&guard, &h).unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "test fixture")]
    async fn skipping_records_the_track_that_was_playing() {
        let (data, call, _ids, mut rx) = queue_of(2).await;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let h = call.lock().await;
        force_skip_top_track(&guard, &h).await.unwrap();
        assert_eq!(next(&mut rx), Action::Skip { track: Some(t(0)) });
    }

    /// #480. Every caller checks that something is playing before calling
    /// this, but a track that ends on its own in between empties the queue
    /// first. That race leaves exactly this state -- an empty queue -- so it is
    /// reproduced here without any timing. It used to panic a tokio worker on
    /// `current().unwrap()`, which the user never sees and the log records only
    /// as a backtrace.
    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "test fixture")]
    async fn skipping_an_already_empty_queue_is_a_no_op_not_a_panic() {
        let data = test_music_data();
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .expect("an uncontended guild grants the lease");
        let call = offline_call();
        let handler = call.lock().await;

        let remaining = force_skip_top_track(&guard, &handler)
            .await
            .expect("an empty queue is already skipped");

        assert!(remaining.is_empty());
    }

    async fn order(call: &Arc<Mutex<Call>>) -> Vec<uuid::Uuid> {
        songbird_queue(&*call.lock().await)
            .current_queue()
            .iter()
            .map(|h| h.uuid())
            .collect()
    }

    #[expect(clippy::disallowed_methods, reason = "test fixture")]
    async fn move_in(
        data: &MusicData,
        call: &Arc<Mutex<Call>>,
        id: uuid::Uuid,
        to: usize,
    ) -> Result<usize, crate::music::remote::MoveRefused> {
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let handler = call.lock().await;
        move_track_by_id(&guard, &handler, id, to)
    }

    #[tokio::test]
    async fn a_track_moves_by_id_to_an_upcoming_position() {
        let (data, call, ids, _rx) = queue_of(4).await;
        assert_eq!(move_in(&data, &call, ids[3], 0).await, Ok(0));
        assert_eq!(order(&call).await, vec![ids[0], ids[3], ids[1], ids[2]]);
    }

    #[tokio::test]
    async fn a_target_past_the_end_lands_last() {
        let (data, call, ids, _rx) = queue_of(4).await;
        assert_eq!(move_in(&data, &call, ids[1], 99).await, Ok(2));
        assert_eq!(order(&call).await, vec![ids[0], ids[2], ids[3], ids[1]]);
    }

    #[tokio::test]
    async fn a_target_of_usize_max_lands_last() {
        let (data, call, ids, _rx) = queue_of(4).await;
        assert_eq!(move_in(&data, &call, ids[1], usize::MAX).await, Ok(2));
        assert_eq!(order(&call).await, vec![ids[0], ids[2], ids[3], ids[1]]);
    }

    #[tokio::test]
    async fn the_playing_track_does_not_move() {
        use crate::music::remote::MoveRefused;
        let (data, call, ids, _rx) = queue_of(3).await;
        assert_eq!(
            move_in(&data, &call, ids[0], 1).await,
            Err(MoveRefused::NowPlaying)
        );
        assert_eq!(order(&call).await, ids);
    }

    #[tokio::test]
    async fn an_id_no_longer_queued_moves_nothing() {
        use crate::music::remote::MoveRefused;
        let (data, call, ids, _rx) = queue_of(3).await;
        let gone = uuid::Uuid::from_u128(42);
        assert_eq!(
            move_in(&data, &call, gone, 0).await,
            Err(MoveRefused::Absent)
        );
        assert_eq!(order(&call).await, ids);
    }

    #[tokio::test]
    async fn a_summary_carries_the_id_title_and_who_asked() {
        use crate::music::remote::{Requester, TrackSummary};
        let data = test_music_data();
        let call = offline_call();
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let auto = enqueue_input_back(
            &guard,
            &call,
            songbird::input::File::new("/nonexistent/a.opus").into(),
            Some(titled("Auto Pick")),
            None,
        )
        .await;
        let asked = queue_track_ready_front(
            &guard,
            &call,
            TrackReadyData {
                source: songbird::input::File::new("/nonexistent/b.opus").into(),
                metadata: NewAuxMetadata(titled("Asked For")),
                user_id: Some(UserId::new(7)),
                username: None,
            },
        )
        .await
        .unwrap();
        drop(guard);

        let entries = crate::music::playing::queue_view(&call).await.entries;
        let s: Vec<TrackSummary> = entries.iter().map(TrackSummary::from).collect();

        let by_id = |id| s.iter().find(|t| t.id == id).expect("summarized");
        assert_eq!(by_id(auto.id).title.as_deref(), Some("Auto Pick"));
        assert!(matches!(by_id(auto.id).requester, Some(Requester::Auto)));
        let asked = asked.entries.last().unwrap();
        assert_eq!(by_id(asked.id).title.as_deref(), Some("Asked For"));
        assert!(matches!(
            by_id(asked.id).requester,
            Some(Requester::User(u)) if u == UserId::new(7)
        ));
    }

    #[tokio::test]
    async fn an_offline_call_with_tracks_is_idle_not_playing() {
        use crate::music::remote::{state_of_call, QueueState};
        let (_data, call, _ids, _rx) = queue_of(2).await;
        // No voice connection means no channel, and a dashboard cannot say
        // who may control a queue with no channel.
        assert!(matches!(state_of_call(&call).await, QueueState::Idle));
    }

    /// `/queue` and `/nowplaying` read a queued track through
    /// `TrackHandle::data::<TrackData>()`, which panics on a track built
    /// without it -- as `/play mode:next` built its track until v0.12.1.
    #[tokio::test]
    async fn a_track_queued_next_carries_what_queue_and_nowplaying_read() {
        let data = test_music_data();
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let call = offline_call();
        let ready = TrackReadyData {
            source: songbird::input::File::new("/nonexistent/next.opus").into(),
            metadata: NewAuxMetadata(titled("Hit That")),
            user_id: Some(UserId::new(7)),
            username: None,
        };

        let queue = queue_track_ready_front(&guard, &call, ready)
            .await
            .expect("queued");

        let track = queue.entries.last().expect("the queued track");
        assert_eq!(track.title(), Some("Hit That"));
        assert_eq!(track.requester_id(), Some(UserId::new(7)));
    }

    /// Autoplay's own enqueue. A recommendation with metadata reads back the
    /// way `/queue` shows it; one without reads back as "no metadata", an error
    /// the embeds handle, rather than a panic.
    #[tokio::test]
    async fn an_autoplayed_track_carries_what_queue_and_nowplaying_read() {
        let data = test_music_data();
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let call = offline_call();

        let titled_track = enqueue_input_back(
            &guard,
            &call,
            songbird::input::File::new("/nonexistent/a.opus").into(),
            Some(titled("Want You Bad")),
            None,
        )
        .await;
        let untitled_track = enqueue_input_back(
            &guard,
            &call,
            songbird::input::File::new("/nonexistent/b.opus").into(),
            None,
            None,
        )
        .await;

        assert_eq!(titled_track.title(), Some("Want You Bad"));
        assert_eq!(titled_track.requester_id(), Some(UserId::new(1)));
        assert!(untitled_track.meta.is_none());
    }

    #[test]
    fn test_fisher_yates() {
        let mut values = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9];
        fisher_yates(&mut values, &mut rand::rng());
        assert_ne!(values, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn test_get_mode() {
        let is_prefix = true;
        let x = to_fixed("asdf");
        let msg = Some(x.clone());
        let mode = Some(to_fixed(""));

        assert_eq!(get_mode(is_prefix, msg, mode), (Mode::End, x.clone()));

        let x = to_fixed("");
        let is_prefix = true;
        let msg = None;
        let mode = Some(x.clone());

        assert_eq!(get_mode(is_prefix, msg, mode), (Mode::End, x.clone()));

        let is_prefix = true;
        let msg = None;
        let mode = None;

        assert_eq!(get_mode(is_prefix, msg, mode), (Mode::End, x.clone()));

        let is_prefix = false;
        let msg = Some(x.clone());
        let mode = Some(to_fixed("next"));

        assert_eq!(get_mode(is_prefix, msg, mode), (Mode::Next, x.clone()));

        let is_prefix = false;
        let msg = None;
        let mode = Some(to_fixed("downloadmkv"));

        assert_eq!(
            get_mode(is_prefix, msg, mode),
            (Mode::DownloadMKV, x.clone())
        );

        let is_prefix = false;
        let msg = None;
        let mode = Some(to_fixed("downloadmp3"));

        assert_eq!(
            get_mode(is_prefix, msg, mode),
            (Mode::DownloadMP3, x.clone())
        );

        let is_prefix = false;
        let msg = None;
        let mode = None;

        assert_eq!(get_mode(is_prefix, msg, mode), (Mode::End, x));
    }

    #[test]
    fn test_get_msg() {
        let mode = Some("".to_string());
        let query_or_url = Some("".to_string());
        let is_prefix = true;
        let res = get_msg(mode, query_or_url, is_prefix);
        assert_eq!(res, None);

        let mode = None;
        let query_or_url = Some("".to_string());
        let is_prefix = true;
        let res = get_msg(mode, query_or_url, is_prefix);
        assert_eq!(res, None);

        let mode = None;
        let query_or_url = None;
        let is_prefix = true;
        let res = get_msg(mode, query_or_url, is_prefix);
        assert_eq!(res, None);

        let mode = Some("".to_string());
        let query_or_url = Some("".to_string());
        let is_prefix = false;
        let res = get_msg(mode, query_or_url, is_prefix);
        assert_eq!(res, Some("".to_string()));

        let mode = None;
        let query_or_url = Some("".to_string());
        let is_prefix = false;
        let res = get_msg(mode, query_or_url, is_prefix);
        assert_eq!(res, Some("".to_string()));

        let mode = None;
        let query_or_url = None;
        let is_prefix = false;
        let res = get_msg(mode, query_or_url, is_prefix);
        assert_eq!(res, None);

        let mode = Some("".to_string());
        let query_or_url = None;
        let is_prefix = true;
        let res = get_msg(mode, query_or_url, is_prefix);
        assert_eq!(res, None);

        let mode = Some("".to_string());
        let query_or_url = None;
        let is_prefix = false;
        let res = get_msg(mode, query_or_url, is_prefix);
        assert_eq!(res, None);

        let mode: Option<String> = None;
        let query_or_url = Some("asdf asdf asdf asd f".to_string());
        let is_prefix = true;
        let res = get_msg(mode, query_or_url, is_prefix);
        assert_eq!(res, Some("asdf asdf asdf asd f".to_string()));
    }

    #[tokio::test]
    async fn track_ref_of_matches_track_ref() {
        use crate::music::{
            ops::test_support::{offline_call, titled},
            playing::entry_of,
            queue::{enqueue, new_track},
        };
        let call = offline_call();
        let h = enqueue(
            &mut *call.lock().await,
            new_track(
                songbird::input::File::new("/nonexistent/x.mp3").into(),
                Some(titled("T")),
                None,
            ),
            None,
        );
        assert_eq!(
            crate::music::audit::track_ref_of(&entry_of(&h).await),
            track_ref(&h)
        );
    }
}
