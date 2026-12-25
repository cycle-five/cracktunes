//! The audited primitives of a guild's queue: each changes the guild's
//! [`GuildQueue`](crate::music::guild_queue::GuildQueue) under a
//! [`QueueGuard`] and records what it did.
//!
//! 🔑 The primitives edit the list and record; they never wait on the player.
use crate::music::{
    audit::{track_ref_of, Action, AddAt},
    guild_queue::{GuildQueue, NewBlock, NewEntry, Place},
    ops::add_at,
    player::PlaySource,
    playing::PlayingTrack,
    view::{QueueEntry, QueueView, Requester, SeekOutcome, TrackGone},
    QueueGuard,
};
use crack_common::errors::CrackedError;
use crack_testing::ResolvedTrack;
use crack_types::{ytdl_for_url, Mode, NewAuxMetadata};
use serenity::{
    all::{ChannelId, UserId},
    small_fixed_array::FixedString,
};
use songbird::input::AuxMetadata;
use std::str::FromStr;
use std::time::Duration;

pub use crate::music::songbird_player::play_theme_beside_queue;

fn view_in(channel: Option<ChannelId>, entries: Vec<QueueEntry>) -> QueueView {
    QueueView { channel, entries }
}

/// Record one `Add` for everything a single entry-point call queued. Nothing
/// queued, nothing recorded.
async fn record_add(guard: &QueueGuard, added: &[QueueEntry], at: AddAt) {
    if added.is_empty() {
        return;
    }
    guard
        .record(Action::Add {
            tracks: added.iter().map(track_ref_of).collect(),
            at,
        })
        .await;
}

/// Takes a resolved track and queues it to the back of the queue.
/// Returns a snapshot of the new queue.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
/// # Errors
/// Returns a [`CrackedError`] if the track cannot be queued: its link is not
/// one yt-dlp may be given.
pub async fn queue_resolved_track_back(
    guard: &QueueGuard,
    track_resolved: ResolvedTrack<'static>,
    http_client: reqwest::Client,
) -> Result<QueueView, CrackedError> {
    // Through `build_track`, not a second copy of it: fixing the source there
    // fixes every path.
    let track = build_track(&track_resolved, &http_client)?;
    let queue = guard.queue();
    let added = push_one(queue, track.0);
    record_add(guard, &added, AddAt::Back).await;
    Ok(view_in(guard.voice().channel().await, queue.entries()))
}

/// Queue one entry at the back, as a block of its own.
fn push_one(queue: &GuildQueue, new: NewEntry) -> Vec<QueueEntry> {
    let new = vec![new];
    queue.push_back(NewBlock::of(&new), new).1
}

/// Queue one entry at index 1, as a block of its own.
fn insert_one_next(queue: &GuildQueue, new: NewEntry) -> Vec<QueueEntry> {
    let new = vec![new];
    queue.insert_at(1, NewBlock::of(&new), new).1
}

/// Check that `resolved` has a link yt-dlp may be given, and say what to play.
///
/// This performs no I/O and starts nothing: the player makes the input, and
/// yt-dlp is not run, when the track is played (or prepared, as the next
/// one).
///
/// Every playback path goes through here. Two of them used to build their own
/// source inline instead, which is how `/play` stayed broken after `/gp` was
/// fixed -- keep it that way.
///
/// # Errors
/// The link is not an http(s) URL yt-dlp may be given.
pub fn build_track(
    resolved: &ResolvedTrack<'static>,
    http_client: &reqwest::Client,
) -> Result<QueuedTrack, CrackedError> {
    build_resolved_track(
        resolved,
        http_client,
        resolved.metadata.clone(),
        Some(resolved.user_id),
    )
}

/// Build a game clip that exposes only its label to queue and audit readers.
pub fn build_anonymous_track(
    resolved: &ResolvedTrack<'static>,
    http_client: &reqwest::Client,
    label: String,
) -> Result<QueuedTrack, CrackedError> {
    let metadata = AuxMetadata {
        title: Some(label),
        ..AuxMetadata::default()
    };
    build_resolved_track(resolved, http_client, Some(metadata), None)
}

fn build_resolved_track(
    resolved: &ResolvedTrack<'static>,
    http_client: &reqwest::Client,
    metadata: Option<AuxMetadata>,
    requester: Option<UserId>,
) -> Result<QueuedTrack, CrackedError> {
    // yt-dlp, not rusty_ytdl. rusty_ytdl resolves fine but the googlevideo URL
    // it hands back is rejected: `c=ANDROID` fetches 403, songbird gets an empty
    // stream, and symphonia reports it as "no suitable format reader found",
    // which reads like a codec problem and is not one. yt-dlp negotiates a
    // client whose URL actually serves and keeps up with YouTube's changes.
    //
    // The result is dropped: the player makes the input from the link when it
    // plays it, and the check here is only that it can.
    let url = resolved.get_url();
    drop(ytdl_for_url(http_client.clone(), &url)?);
    Ok(new_track(PlaySource::url(url), metadata, requester))
}

/// How long before a track ends the next one starts loading.
///
/// songbird's own queue used five seconds (`TrackQueue::get_preload_time`).
/// On TuneTitan a YouTube track took 3.6 to 5.3 s to become playable, so five
/// was not always enough: one of the first two song changes on v0.51.0 had
/// 0.7 s of silence. Ten leaves room for the slow case.
pub const PRELOAD_LEAD: Duration = Duration::from_secs(10);

/// When to start loading the *next* track, given what we already know about this
/// one: its duration minus [`PRELOAD_LEAD`].
///
/// The queue derives this itself from an entry's metadata; this stays for the
/// callers that hold a [`ResolvedTrack`].
///
/// `None` (no metadata, or metadata with no duration) disables preload for that
/// track: it is readied when the previous one ends instead of ahead of time.
/// That is a small gap, not a failure.
pub fn preload_time(resolved: &ResolvedTrack<'_>) -> Option<Duration> {
    preload_from_metadata(resolved.metadata.as_ref())
}

/// [`preload_time`] for the paths that hold [`AuxMetadata`] rather than a
/// [`ResolvedTrack`]. A track shorter than the lead loads the next one at once.
pub fn preload_from_metadata(meta: Option<&AuxMetadata>) -> Option<Duration> {
    meta.and_then(|meta| meta.duration)
        .map(|d| d.saturating_sub(PRELOAD_LEAD))
}

/// What one enqueue call put into the queue.
///
/// 🔑 Deliberately NOT the whole queue. `enqueue_resolved_tracks_back` used to
/// return the queue *after* enqueueing, so two concurrent `/play` calls both
/// read the post-both state and both replies listed both sets of songs -- #333,
/// reported as "one of the songs got queued twice". A reply built from what
/// *this* call inserted cannot be corrupted by a concurrent one.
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
/// Returns only what THIS call inserted -- see [`Inserted`]. Callers that also
/// want a whole-queue snapshot (to redraw a queue message, say) take it
/// explicitly and separately; see #333.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
pub async fn enqueue_resolved_tracks_back(
    guard: &QueueGuard,
    tracks: Vec<ResolvedTrack<'static>>,
    http_client: reqwest::Client,
) -> Result<Inserted, CrackedError> {
    let mut built = Vec::with_capacity(tracks.len());
    for resolved in &tracks {
        match build_track(resolved, &http_client) {
            Ok(track) => built.push(track.0),
            Err(e) => tracing::warn!("Failed to enqueue {}: {e}", resolved.get_url()),
        }
    }
    let entries = guard.queue().push_back(NewBlock::of(&built), built).1;
    record_add(guard, &entries, AddAt::Back).await;
    Ok(Inserted { entries })
}

/// Queue one chunk of a playlist at `at`, in the playlist's block.
///
/// `block` is `None` for the first chunk, which makes the block at `at`
/// (labelled `label`, owned by the first track's requester, `loading`); later chunks
/// pass the id this returned and land after the block's last track, however
/// much was queued in between. The block stays `loading` until
/// [`ListLoad`] ends it.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. Takes no ctx and so cannot log; its caller sends the play-log
/// messages.
pub async fn enqueue_resolved_tracks_into(
    guard: &QueueGuard,
    block: Option<uuid::Uuid>,
    label: &str,
    tracks: Vec<ResolvedTrack<'static>>,
    http_client: reqwest::Client,
    at: Place,
) -> Result<(uuid::Uuid, Inserted), CrackedError> {
    let mut built = Vec::with_capacity(tracks.len());
    for resolved in &tracks {
        match build_track(resolved, &http_client) {
            Ok(track) => built.push(track.0),
            Err(e) => tracing::warn!("Failed to enqueue {}: {e}", resolved.get_url()),
        }
    }
    let queue = guard.queue();
    let (block, entries) = match block {
        Some(block) => (block, queue.append_to(block, built)),
        None => {
            let mut new = NewBlock::of(&built);
            new.label = label.to_owned();
            new.loading = true;
            match at {
                Place::Back => queue.push_back(new, built),
                Place::Next => queue.insert_at(1, new, built),
            }
        },
    };
    record_add(guard, &entries, add_at(at)).await;
    Ok((block, Inserted { entries }))
}

/// A run of tracks that belong in one block, as a saved queue is rebuilt.
pub struct SavedRun {
    /// The block's id in the saved queue. Runs sharing one join one block,
    /// adjacent or not; `None` is a block of its own.
    pub saved_block: Option<uuid::Uuid>,
    pub owner: Requester,
    pub label: String,
    pub tracks: Vec<ResolvedTrack<'static>>,
}

/// Queue `runs` at the back in the order given, each in its block: the first
/// run of a saved block makes it, later ones join it where the list ends.
/// `live` maps saved block ids to the blocks made here; pass the same map to
/// every call of one rebuild. Recorded as one add.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild.
pub async fn enqueue_saved_runs(
    guard: &QueueGuard,
    runs: Vec<SavedRun>,
    live: &mut std::collections::HashMap<uuid::Uuid, uuid::Uuid>,
    http_client: reqwest::Client,
) -> Inserted {
    let queue = guard.queue();
    let mut added = Vec::new();
    for run in runs {
        let mut built = Vec::with_capacity(run.tracks.len());
        for resolved in &run.tracks {
            match build_track(resolved, &http_client) {
                Ok(track) => built.push(track.0),
                Err(e) => tracing::warn!("Failed to enqueue {}: {e}", resolved.get_url()),
            }
        }
        if built.is_empty() {
            continue;
        }
        match run.saved_block.and_then(|saved| live.get(&saved).copied()) {
            Some(block) => added.extend(queue.push_back_into(block, built)),
            None => {
                let new = NewBlock {
                    owner: run.owner,
                    label: run.label,
                    loading: false,
                };
                let (block, entries) = queue.push_back(new, built);
                if let Some(saved) = run.saved_block {
                    live.insert(saved, block);
                }
                added.extend(entries);
            },
        }
    }
    record_add(guard, &added, AddAt::Back).await;
    Inserted { entries: added }
}

/// A playlist's block while its chunks come in: the first chunk makes it, the
/// rest join it, and it stops `loading` when this is dropped -- after the last
/// chunk, on an error, or when the command is cancelled.
pub struct ListLoad {
    queue: std::sync::Arc<GuildQueue>,
    label: String,
    at: Place,
    block: Option<uuid::Uuid>,
}

impl ListLoad {
    /// A playlist about to load into `queue` at `at`, shown as `label`.
    #[must_use]
    pub fn new(queue: std::sync::Arc<GuildQueue>, label: impl Into<String>, at: Place) -> Self {
        Self {
            queue,
            label: label.into(),
            at,
            block: None,
        }
    }

    /// Queue the next chunk. See [`enqueue_resolved_tracks_into`].
    ///
    /// # Errors
    /// As [`enqueue_resolved_tracks_into`].
    pub async fn add(
        &mut self,
        guard: &QueueGuard,
        tracks: Vec<ResolvedTrack<'static>>,
        http_client: reqwest::Client,
    ) -> Result<Inserted, CrackedError> {
        let (block, inserted) = enqueue_resolved_tracks_into(
            guard,
            self.block,
            &self.label,
            tracks,
            http_client,
            self.at,
        )
        .await?;
        self.block = Some(block);
        Ok(inserted)
    }
}

impl Drop for ListLoad {
    fn drop(&mut self) {
        if let Some(block) = self.block {
            self.queue.finish_block(block);
        }
    }
}

/// Queue a batch of resolved tracks so the first lands at `offset` in the
/// queue and the rest follow it: the i-th lands at `(i + offset).min(len)`.
/// The playing track stays first. The audit row is [`AddAt::Index`]`(offset)`.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild.
pub async fn enqueue_resolved_tracks_at(
    guard: &QueueGuard,
    tracks: Vec<ResolvedTrack<'static>>,
    http_client: reqwest::Client,
    offset: usize,
) -> Inserted {
    let queue = guard.queue();
    let mut built = Vec::with_capacity(tracks.len());
    for resolved in &tracks {
        match build_track(resolved, &http_client) {
            Ok(track) => built.push(track.0),
            Err(e) => tracing::warn!("Failed to build track {}: {e}", resolved.get_url()),
        }
    }
    // One block for the whole call, its tracks consecutive from `offset`.
    let entries = queue.insert_at(offset, NewBlock::of(&built), built).1;
    record_add(guard, &entries, AddAt::Index(offset)).await;
    Inserted { entries }
}

/// Queue one resolved track to play next: behind the playing track, ahead of
/// everything else. Returns its entry.
///
/// With nothing after the playing track (or nothing playing) the new track is
/// already next, and stays where it went in, as `/playnext` does.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. Takes no ctx and so cannot log; its caller, `ops::add`, sends its
/// own play-log message.
pub async fn enqueue_resolved_track_next(
    guard: &QueueGuard,
    track: ResolvedTrack<'static>,
    http_client: reqwest::Client,
) -> Result<QueueEntry, CrackedError> {
    let built = build_track(&track, &http_client)?;
    let queue = guard.queue();
    // Three or more entries once added: the new one goes to index 1.
    let mut added = if queue.len() >= 2 {
        insert_one_next(queue, built.0)
    } else {
        push_one(queue, built.0)
    };
    record_add(guard, &added, AddAt::Front).await;
    added
        .pop()
        .ok_or_else(|| CrackedError::Other("the track was not queued"))
}

/// Data needed to queue a track.
/// TODO: This is mostly become redundant with ResolvedTrack, need to clean this up.
pub struct TrackReadyData {
    pub source: PlaySource,
    pub metadata: NewAuxMetadata,
    pub user_id: Option<UserId>,
    pub username: Option<String>,
}

/// One track to queue, with how to play it. Made by [`new_track`].
pub struct QueuedTrack(NewEntry);

impl QueuedTrack {
    /// The entry readers will see, and how it is played.
    pub(crate) fn into_new_entry(self) -> NewEntry {
        self.0
    }

    /// The id the track will have in the queue.
    #[must_use]
    pub fn id(&self) -> uuid::Uuid {
        self.0.entry.id
    }
}

/// Build a [`QueuedTrack`]: a fresh id, the metadata and requester readers
/// will see, and what to play. A missing requester is autoplay's
/// ([`Requester::Auto`]).
///
/// Nothing is started or resolved here.
#[must_use]
pub fn new_track(
    source: PlaySource,
    metadata: Option<AuxMetadata>,
    requester: Option<UserId>,
) -> QueuedTrack {
    QueuedTrack(NewEntry {
        entry: QueueEntry::new(
            uuid::Uuid::new_v4(),
            metadata,
            Some(requester.map_or(Requester::Auto, Requester::from_stored)),
        ),
        source,
    })
}

/// Pushes a track to the front of the queue (next up), after readying it.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
pub async fn queue_track_ready_front(
    guard: &QueueGuard,
    ready_track: TrackReadyData,
) -> Result<QueueView, CrackedError> {
    let TrackReadyData {
        source,
        metadata,
        user_id,
        ..
    } = ready_track;
    let track = new_track(source, Some(metadata.into()), user_id);
    let queue = guard.queue();
    // Zeroth index: the playing track. First index: the next track. With
    // three or more entries once added, the new one goes to index 1; otherwise
    // it is already there or last.
    let added = if queue.len() >= 2 {
        insert_one_next(queue, track.0)
    } else {
        push_one(queue, track.0)
    };
    record_add(guard, &added, AddAt::Front).await;
    // The snapshot from before the move, as this has always returned: the new
    // track last.
    let mut entries = queue.entries();
    if let Some(new) = added.first() {
        if let Some(at) = entries.iter().position(|e| e.id == new.id) {
            let moved = entries.remove(at);
            entries.push(moved);
        }
    }
    Ok(view_in(guard.voice().channel().await, entries))
}

/// Pushes a track to the back of the queue, after readying it.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
pub async fn _queue_track_ready_back(
    guard: &QueueGuard,
    ready_track: TrackReadyData,
) -> Result<QueueView, CrackedError> {
    let TrackReadyData {
        source,
        metadata,
        user_id,
        ..
    } = ready_track;
    let track = new_track(source, Some(metadata.into()), user_id);
    let queue = guard.queue();
    let added = push_one(queue, track.0);
    record_add(guard, &added, AddAt::Back).await;
    Ok(view_in(guard.voice().channel().await, queue.entries()))
}

/// Drop everything from `from` onward, stopping each track. Used by `/clear`.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
pub async fn clear_from(guard: &QueueGuard, from: usize) {
    let removed = guard.queue().drain(from..usize::MAX);
    if removed > 0 {
        guard.record(Action::Clear { removed }).await;
    }
}

/// Drop `count` tracks after the currently-playing one. Used by `/skip`.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
pub async fn drain_after_current(guard: &QueueGuard, count: usize) {
    let removed = guard.queue().drain(1..count.saturating_add(1));
    if removed > 0 {
        guard.record(Action::Clear { removed }).await;
    }
}

/// Reorder the queue behind the currently-playing track. Used by `/shuffle`.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
pub async fn shuffle_behind_current(guard: &QueueGuard) {
    // Fewer than two upcoming tracks cannot be reordered, and are not recorded.
    let count = guard.queue().shuffle_upcoming();
    if count >= 2 {
        guard.record(Action::Shuffle { count }).await;
    }
}

/// Move a track from one queue index to another. Used by `/movesong`.
///
/// The caller verifies both indices are in range (and not the playing track's)
/// before calling.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
pub async fn move_track(guard: &QueueGuard, at: usize, to: usize) {
    if at == to {
        return;
    }
    if let Some(moved) = guard.queue().move_entry(at, to) {
        guard
            .record(Action::Move {
                track: track_ref_of(&moved),
                from: at,
                to,
            })
            .await;
    }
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
pub async fn move_track_by_id(
    guard: &QueueGuard,
    id: uuid::Uuid,
    to_upcoming: usize,
) -> Result<usize, crate::music::remote::MoveRefused> {
    use crate::music::remote::MoveRefused;
    let queue = guard.queue();
    let entries = queue.entries();
    let at = entries
        .iter()
        .position(|e| e.id == id)
        .ok_or(MoveRefused::Absent)?;
    if at == 0 {
        return Err(MoveRefused::NowPlaying);
    }
    // `at >= 1` means at least two tracks, so the range is never empty.
    let to = to_upcoming.saturating_add(1).clamp(1, entries.len() - 1);
    let moved = queue.move_entry(at, to).ok_or(MoveRefused::Absent)?;
    if at != to {
        guard
            .record(Action::Move {
                track: track_ref_of(&moved),
                from: at - 1,
                to: to - 1,
            })
            .await;
    }
    Ok(to - 1)
}

/// Remove one track by queue index. Used by `/remove`.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
pub async fn remove_at(guard: &QueueGuard, index: usize) {
    if let Some(removed) = guard.queue().remove_at(index) {
        guard
            .record(Action::Remove {
                track: track_ref_of(&removed),
                index,
            })
            .await;
    }
}

/// Remove the track with `id`, wherever it is (the playing one included), if it
/// is still queued. Returns whether anything was removed.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild.
pub async fn remove_by_id(guard: &QueueGuard, id: uuid::Uuid) -> bool {
    match guard.queue().remove_by_id(id) {
        Some((removed, index)) => {
            guard
                .record(Action::Remove {
                    track: track_ref_of(&removed),
                    index,
                })
                .await;
            true
        },
        None => false,
    }
}

/// Stop everything in the queue. Used by `/gp start`, `/gp end` and the abort
/// path.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
///
/// The playing track is stopped by the queue's own task, after this returns.
pub async fn stop_queue(guard: &QueueGuard) {
    let removed = guard.queue().stop_all();
    if removed > 0 {
        guard.record(Action::Stop { removed }).await;
    }
}

/// Pause the queue. Used by `/pause` and by autopause in the global track-end
/// handler.
///
/// Always `Ok` today; it stays a `Result` so its callers keep their shape.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
///
/// # Errors
/// Never, as yet.
pub async fn pause_queue(guard: &QueueGuard) -> Result<(), TrackGone> {
    // Nothing current: nothing paused, so nothing to record. Autopause lands
    // here after every session.
    if guard.queue().set_paused(true) {
        guard.record(Action::Pause).await;
    }
    Ok(())
}

/// Resume the queue. Used by `/resume`.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. 🔴 That is not belt-and-braces here: `/resume` was in neither
/// `GP_BLOCKED_COMMANDS` nor the funnel, so it was the one queue mutation a
/// user could still land on a running `/gp` round. The guard is what closes it;
/// the blocklist entry added alongside only makes the refusal arrive earlier.
///
/// # Errors
/// Never, as yet.
pub async fn resume_queue(guard: &QueueGuard) -> Result<(), TrackGone> {
    if guard.queue().set_paused(false) {
        guard.record(Action::Resume).await;
    }
    Ok(())
}

/// Enqueue an already-built [`QueuedTrack`] at the back of the queue, returning
/// the [`PlayingTrack`] to arm event handlers on. Used by `/gp` to play a
/// round's song.
///
/// `preload` is ignored: the queue derives it from the track's metadata.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
pub async fn enqueue_playing_back(
    guard: &QueueGuard,
    track: QueuedTrack,
    _preload: Option<Duration>,
) -> PlayingTrack {
    let id = track.id();
    let queue = guard.queue();
    let added = push_one(queue, track.0);
    record_add(guard, &added, AddAt::Back).await;
    PlayingTrack::of_queue_entry(queue.clone(), id)
}

/// Enqueue an already-resolved source at the back of the queue. Used by
/// autoplay in the global track-end handler.
///
/// `preload` is ignored (it stays in the signature for the callers): the queue
/// derives it from `metadata`.
///
/// `metadata` goes into the entry as it is built, not afterwards: see
/// [`new_track`]. An autoplayed track has no requester.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
pub async fn enqueue_input_back(
    guard: &QueueGuard,
    source: PlaySource,
    metadata: Option<AuxMetadata>,
    _preload: Option<Duration>,
) -> QueueEntry {
    let track = new_track(source, metadata, None);
    let entry = track.0.entry.clone();
    let added = push_one(guard.queue(), track.0);
    record_add(guard, &added, AddAt::Back).await;
    entry
}

/// Do the actual skipping of the top track.
///
/// Does not wait on the player: the view is read from the list and the
/// voice connection, never from the player.
///
/// Requires a [`QueueGuard`]: the caller must hold playback exclusion for this
/// guild. That is what makes forgetting a `GP_BLOCKED_COMMANDS` entry a worse
/// error message rather than a corrupted `/gp` round.
///
/// # Errors
/// Never, as yet.
pub async fn force_skip_top_track(guard: &QueueGuard) -> Result<QueueView, CrackedError> {
    // #480: the caller saw something playing, but a track that ends on its own
    // in between empties the queue first. Nothing left to skip is already
    // skipped; everything below is safe on an empty queue.
    let queue = guard.queue();
    if let Some(skipped) = queue.skip_current() {
        guard
            .record(Action::Skip {
                track: Some(track_ref_of(&skipped)),
            })
            .await;
    }
    Ok(view_in(guard.voice().channel().await, queue.entries()))
}

/// Seek the current track, bounded by [`SEEK_TIMEOUT`](crate::music::ops::SEEK_TIMEOUT).
/// `id` must still be current, else [`SeekOutcome::Failed`].
pub async fn seek_current(
    queue: &crate::music::guild_queue::GuildQueue,
    id: uuid::Uuid,
    to: Duration,
) -> SeekOutcome {
    queue
        .seek(id, to, Some(crate::music::ops::SEEK_TIMEOUT))
        .await
}

/// Set the volume: stored, and applied to the current track.
pub fn set_current_volume(queue: &crate::music::guild_queue::GuildQueue, volume: f32) {
    queue.set_volume(volume);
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

/// Whether a play command was given no query: none at all, or only blanks.
///
/// Ask this, not whether [`get_msg`] returned `None`: for a prefix command
/// `get_msg` includes the mode word, so its answer is not empty when the
/// query is.
#[must_use]
pub fn query_is_blank(query_or_url: Option<&str>) -> bool {
    query_or_url.is_none_or(|q| q.replace("query_or_url:", "").trim().is_empty())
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
    use crate::music::guild_queue::Queues;
    use crate::music::ops::test_support::*;
    use crate::music::player::{FakeCall, PlayLink, Player, PlayerFactory};
    use crate::music::{MusicData, PlaybackOwner};
    use std::sync::Arc;

    #[test]
    fn the_next_track_loads_ten_seconds_before_the_end() {
        let lasting = |secs| AuxMetadata {
            duration: Some(Duration::from_secs(secs)),
            ..AuxMetadata::default()
        };
        assert_eq!(
            preload_from_metadata(Some(&lasting(200))),
            Some(Duration::from_secs(190))
        );
        // Shorter than the lead: load the next one at once.
        assert_eq!(
            preload_from_metadata(Some(&lasting(4))),
            Some(Duration::ZERO)
        );
        // No duration known: no preload mark.
        assert_eq!(preload_from_metadata(Some(&AuxMetadata::default())), None);
        assert_eq!(preload_from_metadata(None), None);
    }

    #[test]
    fn a_built_track_carries_its_link_and_no_warm_input() {
        let url = "https://example.invalid/v";
        let resolved = ResolvedTrack::new(QueryType::VideoLink(url.to_owned()))
            .with_metadata(AuxMetadata {
                source_url: Some(url.to_owned()),
                ..titled("Built")
            })
            .with_user_id(UserId::new(5));
        let built = build_track(&resolved, &reqwest::Client::new())
            .expect("an https link is playable")
            .into_new_entry();
        assert_eq!(built.source.link, PlayLink::Url(url.to_owned()));
        assert!(built.source.warm.is_none(), "nothing was resolved");
        assert_eq!(built.entry.title(), Some("Built"));
        assert_eq!(built.entry.requester, Some(Requester::User(UserId::new(5))));
    }

    /// The same refusal as when the track was built from the `YoutubeDl`
    /// itself: a link yt-dlp must not be given never reaches the queue.
    #[test]
    fn a_refused_link_is_refused_at_build_time() {
        // `ResolvedTrack::get_url` wraps a bare id (so `--evil` becomes a
        // YouTube URL); a link that starts with http but is not a URL is what
        // reaches yt-dlp's check.
        for link in ["http://[not a host", "https://"] {
            let resolved = ResolvedTrack::new(QueryType::VideoLink(link.to_owned())).with_metadata(
                AuxMetadata {
                    source_url: Some(link.to_owned()),
                    ..AuxMetadata::default()
                },
            );
            let Err(refused) = build_track(&resolved, &reqwest::Client::new()) else {
                panic!("{link} must be refused");
            };
            assert_eq!(
                refused.to_string(),
                CrackedError::from(crack_types::NotAYtdlUrl).to_string(),
                "{link}"
            );
        }
    }

    #[test]
    fn a_track_with_no_requester_is_autoplays() {
        let source = || PlaySource::url("https://example.invalid/a");
        let auto = new_track(source(), None, None).into_new_entry();
        assert_eq!(auto.entry.requester, Some(Requester::Auto));
        let user = new_track(source(), None, Some(UserId::new(8))).into_new_entry();
        assert_eq!(user.entry.requester, Some(Requester::User(UserId::new(8))));
        assert_ne!(auto.entry.id, user.entry.id, "each track has its own id");
    }

    /// A player that never answers: every call to it pends forever.
    struct NeverAnswers;

    #[serenity::async_trait]
    impl Player for NeverAnswers {
        async fn play(&self, _req: crate::music::player::PlayRequest) {
            std::future::pending().await
        }
        async fn prepare(&self, _req: crate::music::player::PlayRequest) {
            std::future::pending().await
        }
        async fn forget_prepared(&self) {
            std::future::pending().await
        }
        async fn stop(&self, _id: uuid::Uuid) {
            std::future::pending().await
        }
        async fn pause(&self) {
            std::future::pending().await
        }
        async fn resume(&self) {
            std::future::pending().await
        }
        async fn set_volume(&self, _volume: f32) {
            std::future::pending().await
        }
        async fn set_looping(&self, _on: bool) {
            std::future::pending().await
        }
        async fn seek(
            &self,
            _id: uuid::Uuid,
            _to: Duration,
        ) -> Result<(), crate::music::view::TrackGone> {
            std::future::pending().await
        }
        async fn progress(&self, _id: uuid::Uuid) -> Option<crate::music::player::Progress> {
            std::future::pending().await
        }
    }

    /// The primitives change the queue and tell the player afterwards: a
    /// primitive that waited on the player would hang the bot. (Until the
    /// voice owner this was proved with the guild's `Call` locked; no
    /// primitive touches a call now, so the player that never answers is
    /// what is left to prove it with.)
    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "test fixture")]
    async fn a_primitive_does_not_wait_on_a_player_that_never_answers() {
        let factory: PlayerFactory = Arc::new(|_guild, _events| Arc::new(NeverAnswers));
        let base = test_music_data();
        let data = MusicData {
            queues: Queues::new(base.voices.clone(), factory),
            ..base
        };
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let queue = guard.queue().clone();
        let new: Vec<NewEntry> = (0..3)
            .map(|i| {
                new_track(
                    PlaySource::url(format!("https://example.invalid/{i}")),
                    Some(titled(&format!("t{i}"))),
                    None,
                )
                .into_new_entry()
            })
            .collect();
        queue.push_back(NewBlock::of(&new), new);
        tokio::time::timeout(Duration::from_secs(1), async {
            move_track(&guard, 2, 1).await;
            pause_queue(&guard).await.unwrap();
            resume_queue(&guard).await.unwrap();
            drain_after_current(&guard, 1).await;
            clear_from(&guard, 1).await;
            force_skip_top_track(&guard).await.unwrap();
            stop_queue(&guard).await;
        })
        .await
        .expect("a primitive waited on a player that never answers");
        assert!(queue.is_empty());
    }

    /// What the player is told for a primitive's change, in order.
    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "test fixture")]
    async fn the_player_is_told_what_a_primitive_did() {
        let (data, ids, _rx) = queue_of(3).await;
        let fake = fake_player(&data);
        data.queues.get(GUILD).settled().await;
        fake.clear_calls();
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        {
            force_skip_top_track(&guard).await.unwrap();
        }
        data.queues.get(GUILD).settled().await;
        let calls = fake.calls();
        assert!(calls.contains(&FakeCall::Stop(ids[0])), "{calls:?}");
        assert!(
            calls
                .iter()
                .any(|c| matches!(c, FakeCall::Play { id, .. } if *id == ids[1])),
            "{calls:?}"
        );
    }

    /// Autopause runs after a track ends. When the next track is still
    /// loading, the pause is armed and the track starts paused once filled.
    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "test fixture")]
    async fn autopause_holds_a_track_that_was_still_loading() {
        let (data, ids, _rx) = queue_of(1).await;
        let fake = fake_player(&data);
        let queue = data.queues.get(GUILD);
        queue.settled().await;
        let reserved = queue.reserve(
            crate::music::remote::Requester::Auto,
            "x".into(),
            crate::music::guild_queue::Place::Back,
        );
        fake.finish(ids[0], Duration::from_secs(1));
        queue.settled().await;
        fake.clear_calls();
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        pause_queue(&guard).await.unwrap();
        drop(guard);
        let new = new_track(
            PlaySource::url("https://example.invalid/x".to_owned()),
            Some(titled("x")),
            None,
        )
        .into_new_entry();
        assert!(queue.fill(reserved.id(), new));
        queue.settled().await;
        let calls = fake.calls();
        let play = calls
            .iter()
            .position(|c| matches!(c, FakeCall::Play { .. }))
            .expect("the filled track played");
        assert_eq!(calls.get(play + 1), Some(&FakeCall::Pause), "{calls:?}");
        assert!(queue.paused());
    }

    /// `queue_track_ready_front`: three or more once added, the new track goes
    /// to index 1, and the view returned is the one from before the move.
    #[tokio::test]
    async fn a_track_ready_front_goes_next_and_returns_the_view_from_before() {
        let (data, ids, _rx) = queue_of(3).await;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let view = queue_track_ready_front(
            &guard,
            TrackReadyData {
                source: PlaySource::url("https://example.invalid/front"),
                metadata: NewAuxMetadata(titled("front")),
                user_id: None,
                username: None,
            },
        )
        .await
        .unwrap();
        let now = order(&data).await;
        assert_eq!(
            (now.len(), now[0], now[2], now[3]),
            (4, ids[0], ids[1], ids[2])
        );
        assert_eq!(view.entries.last().map(|e| e.id), Some(now[1]));
        assert_eq!(
            view.entries
                .iter()
                .take(3)
                .map(|e| e.id)
                .collect::<Vec<_>>(),
            ids
        );
    }

    /// The i-th track lands at `(i + offset).min(len)`.
    #[tokio::test]
    async fn tracks_enqueued_at_a_far_offset_land_last_in_order() {
        let (data, ids, _rx) = queue_of(2).await;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let tracks = (0..2)
            .map(|i| {
                ResolvedTrack::new(QueryType::VideoLink("https://example.invalid/x".to_owned()))
                    .with_metadata(titled(&format!("n{i}")))
            })
            .collect::<Vec<_>>();
        enqueue_resolved_tracks_at(&guard, tracks, reqwest::Client::new(), 9).await;
        let titles = data
            .queues
            .get(GUILD)
            .entries()
            .iter()
            .map(|e| e.title().map(str::to_owned))
            .collect::<Vec<_>>();
        assert_eq!(titles, ["t0", "t1", "n0", "n1"].map(|t| Some(t.to_owned())));
        assert_eq!(order(&data).await[..2], ids[..]);
    }

    /// The `/play` track a request refused at build time is not queued, and
    /// the others are.
    #[tokio::test]
    async fn a_batch_skips_a_refused_link_and_queues_the_rest() {
        let (data, _ids, mut rx) = queue_of(0).await;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let tracks = ["https://example.invalid/ok", "http://[not a host"]
            .map(|u| {
                ResolvedTrack::new(QueryType::VideoLink(u.to_owned())).with_metadata(AuxMetadata {
                    source_url: Some(u.to_owned()),
                    ..titled(u)
                })
            })
            .to_vec();
        let inserted = enqueue_resolved_tracks_back(&guard, tracks, reqwest::Client::new())
            .await
            .unwrap();
        assert_eq!(inserted.count(), 1);
        assert!(matches!(
            rx.try_recv().expect("one record").action,
            Action::Add {
                at: AddAt::Back,
                ..
            }
        ));
    }

    fn actor() -> Actor {
        Actor::bot(BotReason::Autopause)
    }

    /// The channel a change is recorded in, and the one a view names, are the
    /// ones the lease's own voice connection reports.
    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "test fixture")]
    async fn a_change_is_recorded_with_the_channel_the_lease_read() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let data = MusicData {
            audit_tx: Some(tx),
            ..test_music_data_in(ChannelId::new(9))
        };
        let ids = queue_on(&data, 2).await;
        let g = guard(&data).await;
        remove_at(&g, 1).await;
        let events: Vec<AuditEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(events
            .iter()
            .all(|e| e.voice_channel == Some(ChannelId::new(9))));
        assert!(matches!(
            events.last().unwrap().action,
            Action::Remove { .. }
        ));
        assert_eq!(g.queue().view().await.channel, Some(ChannelId::new(9)));
        let _ = ids;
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
        let (data, ids, mut rx) = queue_of(5).await;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        {
            move_track(&guard, 3, 1).await;
            assert_eq!(
                next(&mut rx),
                Action::Move {
                    track: t(3),
                    from: 3,
                    to: 1
                }
            );
            remove_at(&guard, 1).await;
            assert_eq!(
                next(&mut rx),
                Action::Remove {
                    track: t(3),
                    index: 1
                }
            );
            shuffle_behind_current(&guard).await;
            assert_eq!(next(&mut rx), Action::Shuffle { count: 3 });
            pause_queue(&guard).await.ok();
            assert_eq!(next(&mut rx), Action::Pause);
            resume_queue(&guard).await.ok();
            assert_eq!(next(&mut rx), Action::Resume);
            clear_from(&guard, 2).await;
            assert_eq!(next(&mut rx), Action::Clear { removed: 2 });
            stop_queue(&guard).await;
            assert_eq!(next(&mut rx), Action::Stop { removed: 2 });
        }
        let _ = ids;
        assert!(rx.try_recv().is_err(), "nothing extra");
    }

    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "test fixture")]
    async fn draining_after_the_current_track_records_a_clear() {
        let (data, _ids, mut rx) = queue_of(4).await;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        drain_after_current(&guard, 2).await;
        assert_eq!(next(&mut rx), Action::Clear { removed: 2 });
    }

    #[tokio::test]
    async fn a_dashboard_move_records_upcoming_positions() {
        let (data, ids, mut rx) = queue_of(4).await;
        assert_eq!(move_in(&data, ids[3], 0).await, Ok(0));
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
        let inserted = enqueue_resolved_tracks_back(&guard, tracks, reqwest::Client::new())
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

    fn playlist_tracks(names: &[&str]) -> Vec<ResolvedTrack<'static>> {
        names
            .iter()
            .map(|n| {
                ResolvedTrack::new(QueryType::VideoLink("https://example.invalid/x".to_owned()))
                    .with_metadata(titled(n))
            })
            .collect()
    }

    fn titles_of(data: &MusicData) -> Vec<String> {
        data.queues
            .get(GUILD)
            .entries()
            .iter()
            .map(|e| e.title().unwrap_or_default().to_owned())
            .collect()
    }

    /// A playlist loads in chunks while other people queue: its tracks stay
    /// together, ahead of what arrived between the chunks.
    #[tokio::test]
    async fn playlist_chunks_stay_together_when_another_track_arrives() {
        let (data, _ids, _rx) = queue_of(0).await;
        let mut load = ListLoad::new(data.queues.get(GUILD), "my playlist", Place::Back);
        let http = reqwest::Client::new();
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        load.add(&guard, playlist_tracks(&["c1a", "c1b"]), http.clone())
            .await
            .unwrap();
        drop(guard);
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        enqueue_resolved_tracks_back(&guard, playlist_tracks(&["foreign"]), http.clone())
            .await
            .unwrap();
        drop(guard);
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        load.add(&guard, playlist_tracks(&["c2a"]), http)
            .await
            .unwrap();
        drop(guard);
        assert_eq!(titles_of(&data), ["c1a", "c1b", "c2a", "foreign"]);
        let blocks = data.queues.get(GUILD).blocks();
        assert_eq!(blocks.len(), 2, "the playlist is one block");
        assert_eq!(blocks[0].label, "my playlist");
        assert_eq!(blocks[0].remaining.len(), 3);
        assert!(blocks[0].loading);
    }

    /// However the load ends -- the last chunk, an error, a cancelled command
    /// -- dropping the load stops the block loading.
    #[tokio::test]
    async fn the_playlist_block_stops_loading_after_an_error() {
        let (data, _ids, _rx) = queue_of(0).await;
        let mut load = ListLoad::new(data.queues.get(GUILD), "pl", Place::Back);
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        load.add(&guard, playlist_tracks(&["a", "b"]), reqwest::Client::new())
            .await
            .unwrap();
        drop(guard);
        assert!(data.queues.get(GUILD).blocks()[0].loading);
        // The next chunk's resolve failed: the command returns its error.
        drop(load);
        let blocks = data.queues.get(GUILD).blocks();
        assert_eq!(blocks.len(), 1);
        assert!(!blocks[0].loading);
        assert_eq!(titles_of(&data), ["a", "b"]);
    }

    /// An error before the first chunk made no block, so there is nothing to
    /// end and nothing left behind.
    #[tokio::test]
    async fn a_load_that_never_queued_leaves_no_block() {
        let (data, _ids, _rx) = queue_of(0).await;
        drop(ListLoad::new(data.queues.get(GUILD), "pl", Place::Back));
        assert!(data.queues.get(GUILD).blocks().is_empty());
    }

    /// Load `titles` at `at` as one playlist.
    async fn load_playlist(data: &MusicData, titles: &[&str], at: Place) {
        let mut load = ListLoad::new(data.queues.get(GUILD), "pl", at);
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        load.add(&guard, playlist_tracks(titles), reqwest::Client::new())
            .await
            .unwrap();
    }

    /// `/playnext` with a playlist: whole, in order, right after the current
    /// track, and one row in the audit log however long it is.
    #[tokio::test]
    async fn a_play_next_playlist_goes_in_whole_after_the_current_track() {
        let (data, _ids, mut rx) = queue_of(2).await;
        load_playlist(&data, &["n0", "n1"], Place::Next).await;
        assert_eq!(titles_of(&data), ["t0", "n0", "n1", "t1"]);
        let Action::Add { tracks, at } = next(&mut rx) else {
            panic!("expected an add");
        };
        assert_eq!(tracks.len(), 2);
        assert_eq!(at, AddAt::Front);
        assert!(rx.try_recv().is_err(), "one row for the whole playlist");
    }

    /// Into an empty queue there is nothing to go after: the first one plays.
    #[tokio::test]
    async fn a_play_next_playlist_into_an_empty_queue_keeps_its_order() {
        let (data, _ids, _rx) = queue_of(0).await;
        load_playlist(&data, &["n0", "n1"], Place::Next).await;
        assert_eq!(titles_of(&data), ["n0", "n1"]);
    }

    /// The tracks land at the offset, in the order given, and the audit log
    /// gets one `Add` naming the index.
    #[tokio::test]
    async fn enqueueing_at_an_offset_inserts_in_order_and_records_one_add() {
        let (data, _ids, mut rx) = queue_of(3).await;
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
        let inserted = enqueue_resolved_tracks_at(&guard, tracks, reqwest::Client::new(), 1).await;
        assert_eq!(inserted.entries.len(), 2);
        let titles = data
            .queues
            .get(GUILD)
            .entries()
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
        let (data, ids, mut rx) = queue_of(3).await;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        assert!(remove_by_id(&guard, ids[1]).await);
        assert_eq!(
            next(&mut rx),
            Action::Remove {
                track: t(1),
                index: 1
            }
        );
        assert!(!remove_by_id(&guard, uuid::Uuid::new_v4()).await);
        assert!(rx.try_recv().is_err(), "an unknown id records nothing");
        assert_eq!(data.queues.get(GUILD).len(), 2);
    }

    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "test fixture")]
    async fn no_ops_record_nothing() {
        let (data, _ids, mut rx) = queue_of(1).await;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        {
            move_track(&guard, 0, 0).await;
            clear_from(&guard, 1).await;
            drain_after_current(&guard, 3).await;
            shuffle_behind_current(&guard).await;
            remove_at(&guard, 7).await;
        }
        assert!(rx.try_recv().is_err());
        drop(guard);
        // An empty guild, as its own data: nothing to stop, skip or pause.
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let empty_data = MusicData {
            audit_tx: Some(tx),
            ..test_music_data()
        };
        let guard = empty_data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        stop_queue(&guard).await;
        force_skip_top_track(&guard).await.unwrap();
        // Pause and resume on an empty queue are Ok (autopause does this after
        // every session); that is not a change.
        pause_queue(&guard).await.unwrap();
        resume_queue(&guard).await.unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "test fixture")]
    async fn skipping_records_the_track_that_was_playing() {
        let (data, _ids, mut rx) = queue_of(2).await;
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        force_skip_top_track(&guard).await.unwrap();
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

        let remaining = force_skip_top_track(&guard)
            .await
            .expect("an empty queue is already skipped");

        assert!(remaining.is_empty());
    }

    async fn order(data: &MusicData) -> Vec<uuid::Uuid> {
        ids_of(data).await
    }

    #[expect(clippy::disallowed_methods, reason = "test fixture")]
    async fn move_in(
        data: &MusicData,
        id: uuid::Uuid,
        to: usize,
    ) -> Result<usize, crate::music::remote::MoveRefused> {
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        move_track_by_id(&guard, id, to).await
    }

    #[tokio::test]
    async fn a_track_moves_by_id_to_an_upcoming_position() {
        let (data, ids, _rx) = queue_of(4).await;
        assert_eq!(move_in(&data, ids[3], 0).await, Ok(0));
        assert_eq!(order(&data).await, vec![ids[0], ids[3], ids[1], ids[2]]);
    }

    #[tokio::test]
    async fn a_target_past_the_end_lands_last() {
        let (data, ids, _rx) = queue_of(4).await;
        assert_eq!(move_in(&data, ids[1], 99).await, Ok(2));
        assert_eq!(order(&data).await, vec![ids[0], ids[2], ids[3], ids[1]]);
    }

    #[tokio::test]
    async fn a_target_of_usize_max_lands_last() {
        let (data, ids, _rx) = queue_of(4).await;
        assert_eq!(move_in(&data, ids[1], usize::MAX).await, Ok(2));
        assert_eq!(order(&data).await, vec![ids[0], ids[2], ids[3], ids[1]]);
    }

    #[tokio::test]
    async fn the_playing_track_does_not_move() {
        use crate::music::remote::MoveRefused;
        let (data, ids, _rx) = queue_of(3).await;
        assert_eq!(
            move_in(&data, ids[0], 1).await,
            Err(MoveRefused::NowPlaying)
        );
        assert_eq!(order(&data).await, ids);
    }

    #[tokio::test]
    async fn an_id_no_longer_queued_moves_nothing() {
        use crate::music::remote::MoveRefused;
        let (data, ids, _rx) = queue_of(3).await;
        let gone = uuid::Uuid::from_u128(42);
        assert_eq!(move_in(&data, gone, 0).await, Err(MoveRefused::Absent));
        assert_eq!(order(&data).await, ids);
    }

    #[tokio::test]
    async fn a_summary_carries_the_id_title_and_who_asked() {
        use crate::music::remote::{Requester, TrackSummary};
        let data = test_music_data();
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let auto = enqueue_input_back(
            &guard,
            PlaySource::url("https://example.invalid/a"),
            Some(titled("Auto Pick")),
            None,
        )
        .await;
        let asked = queue_track_ready_front(
            &guard,
            TrackReadyData {
                source: PlaySource::url("https://example.invalid/b"),
                metadata: NewAuxMetadata(titled("Asked For")),
                user_id: Some(UserId::new(7)),
                username: None,
            },
        )
        .await
        .unwrap();
        drop(guard);

        let entries = data.queues.get(GUILD).entries();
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
        use crate::music::remote::{state_of_queue, QueueState};
        let (data, _ids, _rx) = queue_of(2).await;
        // No voice connection means no channel, and a dashboard cannot say
        // who may control a queue with no channel.
        assert!(matches!(
            state_of_queue(&data.queues.get(GUILD)).await,
            QueueState::Idle
        ));
    }

    /// `/queue` and `/nowplaying` read a queued track's title and requester:
    /// a track queued next carries both.
    #[tokio::test]
    async fn a_track_queued_next_carries_what_queue_and_nowplaying_read() {
        let data = test_music_data();
        let guard = data
            .lock_queue(GUILD, PlaybackOwner::Free, actor())
            .await
            .unwrap();
        let ready = TrackReadyData {
            source: PlaySource::url("https://example.invalid/next"),
            metadata: NewAuxMetadata(titled("Hit That")),
            user_id: Some(UserId::new(7)),
            username: None,
        };

        let queue = queue_track_ready_front(&guard, ready)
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

        let titled_track = enqueue_input_back(
            &guard,
            PlaySource::url("https://example.invalid/a"),
            Some(titled("Want You Bad")),
            None,
        )
        .await;
        let untitled_track = enqueue_input_back(
            &guard,
            PlaySource::url("https://example.invalid/b"),
            None,
            None,
        )
        .await;

        assert_eq!(titled_track.title(), Some("Want You Bad"));
        assert_eq!(titled_track.requester_id(), Some(UserId::new(1)));
        assert!(untitled_track.meta.is_none());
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
    fn a_query_is_blank_when_absent_or_only_spaces() {
        assert!(query_is_blank(None));
        assert!(query_is_blank(Some("")));
        assert!(query_is_blank(Some("   ")));
        assert!(query_is_blank(Some("query_or_url:")));
        assert!(!query_is_blank(Some("next")));
        assert!(!query_is_blank(Some(" a song ")));
    }

    /// The trap `query_is_blank` exists for: a prefix command with a mode and
    /// no query still gets a message, the mode word alone.
    #[test]
    fn a_prefix_mode_with_no_query_still_yields_a_message() {
        let msg = get_msg(Some("next".to_string()), None, true);
        assert_eq!(msg, Some("next".to_string()));
        assert!(query_is_blank(None));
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
}
